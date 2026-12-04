use wings_abi::MAX_SHADOW_ROOTS;
use wings_ir::{Function, Instruction, Operation, Procedure, Register};

const MAX_INLINE_INSTRUCTIONS: usize = 32;
const MAX_INLINED_FUNCTION_LEN: usize = 1024;

/// Inlines small, straight-line leaf procedures into `caller` so downstream
/// `RecordAnalysis` (SRA) and `DirectSummary` can eliminate temporary structs
/// and managed call frames across helper boundaries.
pub(crate) fn inline_small_leaf_calls(caller: &Function, procedures: &[Procedure]) -> Function {
    if !caller
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    {
        return caller.clone();
    }

    let eligible: Vec<bool> = procedures
        .iter()
        .map(|proc| is_inlineable_leaf(&proc.function))
        .collect();
    if !eligible.iter().any(|&flag| flag) {
        return caller.clone();
    }

    let mut out = Vec::with_capacity(caller.instructions.len());
    let mut caller_map = vec![0usize; caller.instructions.len()];
    let mut inlined_any = false;

    for (index, instruction) in caller.instructions.iter().enumerate() {
        if let Operation::Call {
            function: callee_idx,
            ref arguments,
        } = instruction.operation
        {
            if eligible.get(callee_idx).copied().unwrap_or(false) {
                let callee = &procedures[callee_idx].function;
                if out.len() + callee.instructions.len() <= MAX_INLINED_FUNCTION_LEN {
                    let mut callee_map = vec![0usize; callee.instructions.len()];
                    for (c_idx, c_inst) in callee.instructions.iter().enumerate() {
                        if let Operation::Argument(arg_idx) = c_inst.operation {
                            callee_map[c_idx] = caller_map[arguments[arg_idx]];
                        } else {
                            let remapped = remap_operation(&c_inst.operation, &callee_map);
                            let new_idx = out.len();
                            out.push(Instruction {
                                ty: c_inst.ty,
                                operation: remapped,
                            });
                            callee_map[c_idx] = new_idx;
                        }
                    }
                    caller_map[index] = callee_map[callee.reply];
                    inlined_any = true;
                    continue;
                }
            }
        }
        let remapped = remap_operation(&instruction.operation, &caller_map);
        let new_idx = out.len();
        out.push(Instruction {
            ty: instruction.ty,
            operation: remapped,
        });
        caller_map[index] = new_idx;
    }

    if !inlined_any {
        return caller.clone();
    }

    let candidate = Function {
        instructions: out,
        state: caller_map[caller.state],
        reply: caller_map[caller.reply],
    };
    if candidate.root_plan().capacity > MAX_SHADOW_ROOTS {
        return caller.clone();
    }
    candidate
}

fn is_inlineable_leaf(function: &Function) -> bool {
    if function.instructions.is_empty() || function.instructions.len() > MAX_INLINE_INSTRUCTIONS {
        return false;
    }
    function.instructions.iter().all(|instruction| {
        !matches!(
            instruction.operation,
            Operation::Call { .. }
                | Operation::State
                | Operation::Loop(_)
                | Operation::While(_)
                | Operation::EndLoop(_)
        )
    })
}

fn remap_vec(values: &[Register], map: &[usize]) -> Vec<Register> {
    values.iter().map(|&reg| map[reg]).collect()
}

fn remap_operation(operation: &Operation, map: &[usize]) -> Operation {
    match *operation {
        Operation::Constant(value) => Operation::Constant(value),
        Operation::NullPid => Operation::NullPid,
        Operation::State => Operation::State,
        Operation::Argument(index) => Operation::Argument(index),
        Operation::Negate(value) => Operation::Negate(map[value]),
        Operation::Binary(op, left, right) => Operation::Binary(op, map[left], map[right]),
        Operation::Compare(cmp, left, right) => Operation::Compare(cmp, map[left], map[right]),
        Operation::If(cond) => Operation::If(map[cond]),
        Operation::Else(ref values) => Operation::Else(remap_vec(values, map)),
        Operation::EndIf(ref values) => Operation::EndIf(remap_vec(values, map)),
        Operation::Loop(ref values) => Operation::Loop(remap_vec(values, map)),
        Operation::While(cond) => Operation::While(map[cond]),
        Operation::EndLoop(ref values) => Operation::EndLoop(remap_vec(values, map)),
        Operation::PhiValue(index) => Operation::PhiValue(index),
        Operation::EmptyInts => Operation::EmptyInts,
        Operation::PrependInt(head, tail) => Operation::PrependInt(map[head], map[tail]),
        Operation::HeadInt(list) => Operation::HeadInt(map[list]),
        Operation::TailInts(list) => Operation::TailInts(map[list]),
        Operation::IsEmptyInts(list) => Operation::IsEmptyInts(map[list]),
        Operation::FillBytes(len, byte) => Operation::FillBytes(map[len], map[byte]),
        Operation::BytesLen(value) => Operation::BytesLen(map[value]),
        Operation::ByteAt(value, index) => Operation::ByteAt(map[value], map[index]),
        Operation::ReplaceByte([source, index, byte]) => {
            Operation::ReplaceByte([map[source], map[index], map[byte]])
        }
        Operation::ReadI64Be(value, index) => Operation::ReadI64Be(map[value], map[index]),
        Operation::ReplaceI64Be([source, index, value]) => {
            Operation::ReplaceI64Be([map[source], map[index], map[value]])
        }
        Operation::StringFromBytes(value) => Operation::StringFromBytes(map[value]),
        Operation::StringBytes(value) => Operation::StringBytes(map[value]),
        Operation::StringLen(value) => Operation::StringLen(map[value]),
        Operation::StringAt(value, index) => Operation::StringAt(map[value], map[index]),
        Operation::StringSlice([value, start, end]) => {
            Operation::StringSlice([map[value], map[start], map[end]])
        }
        Operation::ConcatStrings(left, right) => Operation::ConcatStrings(map[left], map[right]),
        Operation::EqualStrings(left, right) => Operation::EqualStrings(map[left], map[right]),
        Operation::StringLiteral(ref text) => Operation::StringLiteral(text.clone()),
        Operation::BytesLiteral(ref bytes) => Operation::BytesLiteral(bytes.clone()),
        Operation::IntToString(value) => Operation::IntToString(map[value]),
        Operation::BoolToString(value) => Operation::BoolToString(map[value]),
        Operation::Collect => Operation::Collect,
        Operation::RecordNew {
            schema,
            ref arguments,
        } => Operation::RecordNew {
            schema,
            arguments: remap_vec(arguments, map),
        },
        Operation::RecordField { value, field } => Operation::RecordField {
            value: map[value],
            field,
        },
        Operation::Call {
            function,
            ref arguments,
        } => Operation::Call {
            function,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendSelf {
            handler,
            ref arguments,
        } => Operation::SendSelf {
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfterSelf {
            delay,
            handler,
            ref arguments,
        } => Operation::SendAfterSelf {
            delay: map[delay],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::Send {
            target,
            handler,
            ref arguments,
        } => Operation::Send {
            target: map[target],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendActor {
            target,
            actor,
            handler,
            ref arguments,
        } => Operation::SendActor {
            target: map[target],
            actor,
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfter {
            target,
            delay,
            handler,
            ref arguments,
        } => Operation::SendAfter {
            target: map[target],
            delay: map[delay],
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::SendAfterActor {
            target,
            delay,
            actor,
            handler,
            ref arguments,
        } => Operation::SendAfterActor {
            target: map[target],
            delay: map[delay],
            actor,
            handler,
            arguments: remap_vec(arguments, map),
        },
        Operation::Monitor { target, handler } => Operation::Monitor {
            target: map[target],
            handler,
        },
        Operation::Hostcall {
            timeout,
            ref arguments,
        } => Operation::Hostcall {
            timeout: map[timeout],
            arguments: remap_vec(arguments, map),
        },
        Operation::SelfPid => Operation::SelfPid,
        Operation::SpawnSelf => Operation::SpawnSelf,
        Operation::SpawnActor(actor) => Operation::SpawnActor(actor),
        Operation::Request {
            target,
            timeout,
            handler,
            callback,
            ref arguments,
        } => Operation::Request {
            target: map[target],
            timeout: map[timeout],
            handler,
            callback,
            arguments: remap_vec(arguments, map),
        },
        Operation::RequestActor {
            target,
            timeout,
            actor,
            handler,
            callback,
            ref arguments,
        } => Operation::RequestActor {
            target: map[target],
            timeout: map[timeout],
            actor,
            handler,
            callback,
            arguments: remap_vec(arguments, map),
        },
        Operation::CancelRequest(id) => Operation::CancelRequest(map[id]),
    }
}

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Function, Instruction, Operation, Operator, Procedure};

    use super::inline_small_leaf_calls;
    use crate::sra::RecordAnalysis;

    #[test]
    fn inlining_record_constructor_helper_enables_full_sra() {
        let make_pair = Procedure {
            name: "make_pair".into(),
            parameters: vec![("a".into(), ValueType::Int), ("b".into(), ValueType::Int)],
            result: ValueType::RecordRef(0),
            function: Function {
                instructions: vec![
                    Instruction {
                        ty: ValueType::Int,
                        operation: Operation::Argument(0),
                    },
                    Instruction {
                        ty: ValueType::Int,
                        operation: Operation::Argument(1),
                    },
                    Instruction {
                        ty: ValueType::RecordRef(0),
                        operation: Operation::RecordNew {
                            schema: 0,
                            arguments: vec![0, 1],
                        },
                    },
                ],
                state: 2,
                reply: 2,
            },
        };
        let caller = Function {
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
                    operation: Operation::Call {
                        function: 0,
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

        let inlined = inline_small_leaf_calls(&caller, &[make_pair]);
        assert!(
            !inlined
                .instructions
                .iter()
                .any(|inst| matches!(inst.operation, Operation::Call { .. }))
        );
        let analysis = RecordAnalysis::analyze(&inlined);
        assert!(analysis.elided.iter().any(|&flag| flag));
        let mut plan = inlined.root_plan();
        analysis.rewrite_root_plan(&inlined, &mut plan);
        assert_eq!(plan.capacity, 0);
    }
}
