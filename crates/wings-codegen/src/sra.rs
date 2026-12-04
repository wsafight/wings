use wings_ir::{Function, Operation, RootPlan, operands};

/// Intraprocedural record forwarding and non-escaping record scalar replacement.
///
/// Because all business values in Wings are immutable and IR registers are in
/// topological SSA order:
/// 1. Any `RecordField { value, field }` whose source resolves to a `RecordNew`
///    in the same function can be forwarded directly to `arguments[field]` with
///    no heap call.
/// 2. Any `RecordNew` that has at least one forwarded `RecordField` consumer
///    and never escapes (not returned as state/reply and not consumed by any
///    non-forwarded operation) can be elided completely without allocating a
///    heap slot.
pub(crate) struct RecordAnalysis {
    pub(crate) forwarded: Vec<Option<usize>>,
    pub(crate) elided: Vec<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HeapReadKey {
    RecordField(usize, usize),
    BytesLen(usize),
    StringLen(usize),
    IsEmptyInts(usize),
}

impl RecordAnalysis {
    pub(crate) fn analyze(function: &Function) -> Self {
        let len = function.instructions.len();
        let mut forwarded = vec![None; len];
        let mut forwarded_use = vec![false; len];
        let mut seen_reads: Vec<(HeapReadKey, usize)> = Vec::new();
        let mut scope_marks: Vec<usize> = Vec::new();

        for (index, instruction) in function.instructions.iter().enumerate() {
            match instruction.operation {
                Operation::If(_) | Operation::Loop(_) => {
                    scope_marks.push(seen_reads.len());
                }
                Operation::Else(_) => {
                    if let Some(&mark) = scope_marks.last() {
                        seen_reads.truncate(mark);
                    }
                }
                Operation::EndIf(_) | Operation::EndLoop(_) => {
                    if let Some(mark) = scope_marks.pop() {
                        seen_reads.truncate(mark);
                    }
                }
                Operation::RecordField { value, field } => {
                    let src = resolve(&forwarded, value);
                    if let Operation::RecordNew { ref arguments, .. } =
                        function.instructions[src].operation
                    {
                        if let Some(&arg) = arguments.get(field) {
                            forwarded[index] = Some(resolve(&forwarded, arg));
                            forwarded_use[src] = true;
                            continue;
                        }
                    }
                    let key = HeapReadKey::RecordField(src, field);
                    if let Some(&(_, prev)) = seen_reads.iter().find(|&&(k, _)| k == key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.push((key, index));
                    }
                }
                Operation::BytesLen(value) => {
                    let key = HeapReadKey::BytesLen(resolve(&forwarded, value));
                    if let Some(&(_, prev)) = seen_reads.iter().find(|&&(k, _)| k == key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.push((key, index));
                    }
                }
                Operation::StringLen(value) => {
                    let key = HeapReadKey::StringLen(resolve(&forwarded, value));
                    if let Some(&(_, prev)) = seen_reads.iter().find(|&&(k, _)| k == key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.push((key, index));
                    }
                }
                Operation::IsEmptyInts(value) => {
                    let key = HeapReadKey::IsEmptyInts(resolve(&forwarded, value));
                    if let Some(&(_, prev)) = seen_reads.iter().find(|&&(k, _)| k == key) {
                        forwarded[index] = Some(prev);
                    } else {
                        seen_reads.push((key, index));
                    }
                }
                _ => {}
            }
        }

        let mut escapes = vec![false; len];
        let mut elided = vec![false; len];
        if function.state < len {
            escapes[resolve(&forwarded, function.state)] = true;
        }
        if function.reply < len {
            escapes[resolve(&forwarded, function.reply)] = true;
        }

        for index in (0..len).rev() {
            if let Some(target) = forwarded[index] {
                if escapes[index] {
                    escapes[target] = true;
                }
                continue;
            }
            if matches!(
                function.instructions[index].operation,
                Operation::RecordNew { .. }
            ) && !escapes[index]
                && forwarded_use[index]
            {
                elided[index] = true;
                continue;
            }
            for operand in operands(&function.instructions[index].operation) {
                escapes[resolve(&forwarded, operand)] = true;
            }
        }

        Self { forwarded, elided }
    }

    /// Rewrites a `RootPlan` so elided `RecordNew` registers are never
    /// published into `ShadowFrame`, while any reference-typed fields they
    /// captured remain rooted across safepoints.
    pub(crate) fn rewrite_root_plan(&self, function: &Function, plan: &mut RootPlan) {
        if !self.elided.iter().any(|&flag| flag) && !self.forwarded.iter().any(Option::is_some) {
            return;
        }
        let mut capacity = 0usize;
        for live in &mut plan.at {
            if live
                .iter()
                .all(|&reg| !self.elided[reg] && self.forwarded[reg].is_none())
            {
                capacity = capacity.max(live.len());
                continue;
            }
            let mut expanded = Vec::with_capacity(live.len());
            for &reg in live.iter() {
                self.expand_root(function, reg, &mut expanded);
            }
            expanded.sort_unstable();
            expanded.dedup();
            capacity = capacity.max(expanded.len());
            *live = expanded;
        }
        plan.capacity = capacity;
    }

    fn expand_root(&self, function: &Function, reg: usize, out: &mut Vec<usize>) {
        let resolved = resolve(&self.forwarded, reg);
        if self.elided[resolved] {
            if let Operation::RecordNew { ref arguments, .. } =
                function.instructions[resolved].operation
            {
                for &arg in arguments {
                    if function.instructions[arg].ty.is_reference() {
                        self.expand_root(function, arg, out);
                    }
                }
            }
        } else if function.instructions[resolved].ty.is_reference() {
            out.push(resolved);
        }
    }

    pub(crate) fn is_no_op_heap(&self, index: usize) -> bool {
        self.elided[index] || self.forwarded[index].is_some()
    }
}

fn resolve(forwarded: &[Option<usize>], mut reg: usize) -> usize {
    while let Some(next) = forwarded[reg] {
        reg = next;
    }
    reg
}

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Function, Instruction, Operation, Operator};

    use super::RecordAnalysis;

    #[test]
    fn elides_non_escaping_scalar_record_and_clears_root_plan() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(10),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(32),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 2, field: 0 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 2, field: 1 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Binary(Operator::Add, 3, 4),
                },
            ],
            state: 5,
            reply: 5,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[2]);
        assert_eq!(analysis.forwarded[3], Some(0));
        assert_eq!(analysis.forwarded[4], Some(1));

        let mut plan = function.root_plan();
        assert!(plan.capacity >= 1);
        analysis.rewrite_root_plan(&function, &mut plan);
        assert_eq!(plan.capacity, 0);
    }

    #[test]
    fn escaping_record_keeps_allocation_but_forwards_field_reads() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(7),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 1, field: 0 },
                },
            ],
            state: 1,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
        assert_eq!(analysis.forwarded[2], Some(0));
    }

    #[test]
    fn elided_record_keeps_captured_reference_fields_rooted() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::StringRef,
                    operation: Operation::StringLiteral("hi".into()),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Collect,
                },
                Instruction {
                    ty: ValueType::StringRef,
                    operation: Operation::RecordField { value: 1, field: 0 },
                },
            ],
            state: 3,
            reply: 2,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(analysis.elided[1]);
        assert_eq!(analysis.forwarded[3], Some(0));

        let mut plan = function.root_plan();
        analysis.rewrite_root_plan(&function, &mut plan);
        assert!(plan.at[2].contains(&0));
        assert!(!plan.at[2].contains(&1));
    }

    #[test]
    fn unused_record_new_is_not_elided() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(1),
                },
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0],
                    },
                },
            ],
            state: 0,
            reply: 0,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert!(!analysis.elided[1]);
    }

    #[test]
    fn cse_forwards_dominating_immutable_heap_reads_respecting_branch_scopes() {
        let function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::RecordRef(0),
                    operation: Operation::State,
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                Instruction {
                    ty: ValueType::Bool,
                    operation: Operation::Constant(1),
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::If(3),
                },
                // Dominated by outer read at reg 1 -> forwarded to 1.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
                // First read of field 1 inside `then` branch.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::Else(vec![5]),
                },
                // `then`-branch read of field 1 does NOT dominate `else` -> NOT forwarded.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                Instruction {
                    ty: ValueType::Unit,
                    operation: Operation::EndIf(vec![8]),
                },
                // Neither branch dominates after EndIf -> field 1 is NOT forwarded.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 1 },
                },
                // Outer read of field 0 STILL dominates after EndIf -> forwarded to 1.
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::RecordField { value: 0, field: 0 },
                },
            ],
            state: 0,
            reply: 11,
        };
        let analysis = RecordAnalysis::analyze(&function);
        assert_eq!(analysis.forwarded[1], None);
        assert_eq!(analysis.forwarded[2], Some(1));
        assert_eq!(analysis.forwarded[5], Some(1));
        assert_eq!(analysis.forwarded[6], None);
        assert_eq!(analysis.forwarded[8], None);
        assert_eq!(analysis.forwarded[10], None);
        assert_eq!(analysis.forwarded[11], Some(1));
    }
}
