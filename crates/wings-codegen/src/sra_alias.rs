use wings_ir::{Function, Operation};

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        parent[ra.max(rb)] = ra.min(rb);
    }
}

fn union_slice(
    parent: &mut [usize],
    forwarded: &[Option<usize>],
    base: usize,
    values: &[usize],
    limit: usize,
) {
    let len = parent.len();
    for (slot, &input) in values.iter().enumerate().take(limit) {
        if base + slot < len && input < len {
            uf_union(parent, base + slot, resolve(forwarded, input));
        }
    }
}

/// Builds phi-copy alias classes: registers linked by merge copies may hold
/// the same heap object at runtime. `Loop`/`While`/`EndLoop` inputs and loop-exit
/// phis `endloop..endloop + arity` merge into the loop-header phi registers
/// `header..header + arity`; `Else`/`EndIf` inputs merge into
/// `endif..endif + arity`. Loop-exit registers must be merged because on zero
/// iterations (or unmodified iterations) the exit handle aliases the pre-loop
/// initial value, which may still be live after the loop.
pub(crate) fn compute_alias_classes(
    function: &Function,
    forwarded: &[Option<usize>],
) -> Vec<usize> {
    let len = function.instructions.len();
    let mut parent: Vec<usize> = (0..len).collect();
    enum Region {
        Loop {
            header: usize,
            arity: usize,
            exit_values: Option<Vec<usize>>,
        },
        Branch {
            else_values: Option<Vec<usize>>,
        },
    }
    let mut regions: Vec<Region> = Vec::new();
    for (index, instruction) in function.instructions.iter().enumerate() {
        match instruction.operation {
            Operation::Loop(ref initials) => {
                let arity = initials.len();
                union_slice(&mut parent, forwarded, index, initials, arity);
                regions.push(Region::Loop {
                    header: index,
                    arity,
                    exit_values: None,
                });
            }
            Operation::While(_, ref values) => {
                if let Some(Region::Loop { exit_values, .. }) = regions.last_mut() {
                    *exit_values = Some(values.clone());
                }
            }
            Operation::EndLoop(ref values) => {
                if let Some(Region::Loop {
                    header,
                    arity,
                    exit_values,
                }) = regions.pop()
                {
                    union_slice(&mut parent, forwarded, header, values, arity);
                    for slot in 0..arity.min(values.len()) {
                        if index + slot < len && header + slot < len {
                            uf_union(&mut parent, index + slot, header + slot);
                        }
                    }
                    if let Some(exit_values) = exit_values {
                        union_slice(&mut parent, forwarded, index, &exit_values, arity);
                    }
                }
            }
            Operation::If(_) => regions.push(Region::Branch { else_values: None }),
            Operation::Else(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.last_mut() {
                    *else_values = Some(values.clone());
                }
            }
            Operation::EndIf(ref values) => {
                if let Some(Region::Branch { else_values }) = regions.pop() {
                    union_slice(&mut parent, forwarded, index, values, values.len());
                    if let Some(else_values) = else_values {
                        union_slice(&mut parent, forwarded, index, &else_values, values.len());
                    }
                }
            }
            _ => {}
        }
    }
    for index in 0..len {
        uf_find(&mut parent, index);
    }
    parent
}

pub(crate) fn resolve(forwarded: &[Option<usize>], mut reg: usize) -> usize {
    while let Some(next) = forwarded[reg] {
        reg = next;
    }
    reg
}

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Comparison, Function, Instruction, Operation, Operator};

    use super::{compute_alias_classes, resolve};

    fn inst(ty: ValueType, operation: Operation) -> Instruction {
        Instruction { ty, operation }
    }

    fn int(operation: Operation) -> Instruction {
        inst(ValueType::Int, operation)
    }

    fn unit(operation: Operation) -> Instruction {
        inst(ValueType::Unit, operation)
    }

    fn no_forwarding(len: usize) -> Vec<Option<usize>> {
        vec![None; len]
    }

    fn same_class(alias: &[usize], a: usize, b: usize) -> bool {
        alias[a] == alias[b]
    }

    #[test]
    fn straight_line_function_has_no_cross_register_aliasing() {
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),
                int(Operation::Constant(2)),
                int(Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 2,
            reply: 2,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(3));
        assert_eq!(alias.len(), 3);
        for (index, &class) in alias.iter().enumerate() {
            assert_eq!(class, index);
        }
    }

    #[test]
    fn endif_merge_inputs_alias_their_output_registers() {
        // if cond { a } else { b } with two outputs: outputs live at the
        // EndIf register itself and the following PhiValue register.
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),                      // 0 a
                int(Operation::Constant(2)),                      // 1 b
                inst(ValueType::Bool, Operation::Constant(1)),    // 2 cond
                unit(Operation::If(2)),                           // 3
                int(Operation::Binary(Operator::Add, 0, 0)),      // 4 then0
                int(Operation::Binary(Operator::Add, 0, 1)),      // 5 then1
                unit(Operation::Else(vec![4, 5])),                // 6
                int(Operation::Binary(Operator::Subtract, 1, 0)), // 7 else0
                int(Operation::Binary(Operator::Subtract, 1, 1)), // 8 else1
                int(Operation::EndIf(vec![7, 8])),                // 9 out0
                int(Operation::PhiValue(1)),                      // 10 out1
            ],
            state: 9,
            reply: 9,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(11));
        // Then-arm values merge into the EndIf output registers.
        assert!(same_class(&alias, 4, 9));
        assert!(same_class(&alias, 5, 10));
        // Else-arm values merge into the same outputs.
        assert!(same_class(&alias, 7, 9));
        assert!(same_class(&alias, 8, 10));
        // Both arms therefore share one class per output slot.
        assert!(same_class(&alias, 4, 7));
        assert!(same_class(&alias, 5, 8));
        // Distinct output slots stay in distinct classes.
        assert!(!same_class(&alias, 9, 10));
        // Unrelated registers never join the merge classes.
        assert!(!same_class(&alias, 0, 9));
        assert!(!same_class(&alias, 2, 9));
    }

    #[test]
    fn loop_endloop_values_and_exit_registers_alias_loop_header_phis() {
        // Mirrors the countdown loop shape from programs.rs.
        let function = Function {
            instructions: vec![
                int(Operation::State),                            // 0
                int(Operation::Constant(10)),                     // 1
                int(Operation::Loop(vec![1, 0])),                 // 2 header slot0
                int(Operation::PhiValue(1)),                      // 3 header slot1
                int(Operation::Constant(1)),                      // 4
                int(Operation::Binary(Operator::Subtract, 2, 4)), // 5
                int(Operation::Constant(0)),                      // 6
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 2, 6),
                ), // 7
                unit(Operation::While(7, vec![2, 3])),            // 8
                int(Operation::EndLoop(vec![5, 3])),              // 9 exit slot0
                int(Operation::PhiValue(1)),                      // 10 exit slot1
            ],
            state: 0,
            reply: 9,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(11));
        // Initial values alias the loop-header phi registers.
        assert!(same_class(&alias, 1, 2));
        assert!(same_class(&alias, 0, 3));
        // Back-edge values alias the header phis too.
        assert!(same_class(&alias, 5, 2));
        assert!(!same_class(&alias, 5, 3));
        // Exit registers merge with the header phis because zero iterations
        // yield the pre-loop handle unchanged.
        assert!(same_class(&alias, 9, 2));
        assert!(same_class(&alias, 10, 3));
        // While exit values (zero-iteration results) also join the classes.
        assert!(same_class(&alias, 2, 9));
        // Everything reachable through slot0 collapses into one class.
        assert!(same_class(&alias, 1, 5));
        assert!(same_class(&alias, 1, 9));
    }

    #[test]
    fn nested_loops_keep_independent_alias_classes() {
        // Outer loop header at 2 (arity 1), inner loop header at 4 (arity 1).
        // The outer back-edge carries its header phi unchanged so no value
        // flows from the inner loop into the outer merge class.
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),                   // 0
                int(Operation::Constant(2)),                   // 1
                int(Operation::Loop(vec![0])),                 // 2 outer header
                int(Operation::Constant(3)),                   // 3
                int(Operation::Loop(vec![1])),                 // 4 inner header
                int(Operation::Binary(Operator::Add, 4, 3)),   // 5
                inst(ValueType::Bool, Operation::Constant(0)), // 6
                unit(Operation::While(6, vec![4])),            // 7
                int(Operation::EndLoop(vec![5])),              // 8 inner exit
                inst(ValueType::Bool, Operation::Constant(0)), // 9
                unit(Operation::While(9, vec![2])),            // 10
                int(Operation::EndLoop(vec![2])),              // 11 outer exit
            ],
            state: 11,
            reply: 11,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(12));
        assert!(same_class(&alias, 0, 2));
        assert!(same_class(&alias, 11, 2));
        assert!(same_class(&alias, 1, 4));
        assert!(same_class(&alias, 5, 4));
        assert!(same_class(&alias, 8, 4));
        // Inner header and outer header never share a class.
        assert!(!same_class(&alias, 2, 4));
        assert!(!same_class(&alias, 0, 1));
    }

    #[test]
    fn loop_exit_flowing_into_outer_back_edge_merges_both_classes() {
        // When the outer loop's back-edge value is the inner loop's exit
        // register, both classes must unify: the same object reaches the
        // outer header phi at runtime.
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),                   // 0
                int(Operation::Constant(2)),                   // 1
                int(Operation::Loop(vec![0])),                 // 2 outer header
                int(Operation::Constant(3)),                   // 3
                int(Operation::Loop(vec![1])),                 // 4 inner header
                int(Operation::Binary(Operator::Add, 4, 3)),   // 5
                inst(ValueType::Bool, Operation::Constant(0)), // 6
                unit(Operation::While(6, vec![4])),            // 7
                int(Operation::EndLoop(vec![5])),              // 8 inner exit
                inst(ValueType::Bool, Operation::Constant(0)), // 9
                unit(Operation::While(9, vec![2])),            // 10
                int(Operation::EndLoop(vec![8])),              // 11 outer exit
            ],
            state: 11,
            reply: 11,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(12));
        assert!(same_class(&alias, 2, 4));
        assert!(same_class(&alias, 0, 1));
        assert!(same_class(&alias, 8, 2));
    }

    #[test]
    fn unmatched_or_missing_merge_regions_leave_registers_self_aliased() {
        // No If/Loop regions at all: trailing PhiValue and EndIf-free inputs
        // must not alias anything.
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),
                int(Operation::Constant(2)),
                int(Operation::PhiValue(0)),
            ],
            state: 2,
            reply: 2,
        };
        let alias = compute_alias_classes(&function, &no_forwarding(3));
        assert!(!same_class(&alias, 0, 1));
        assert!(!same_class(&alias, 0, 2));
    }

    #[test]
    fn forwarded_inputs_union_through_their_resolution_target() {
        // EndIf consumes register 1, but 1 forwards to 0, so the merge class
        // must form on register 0, not on the dead forwarded register 1.
        let function = Function {
            instructions: vec![
                int(Operation::Constant(7)),                   // 0
                int(Operation::Constant(8)),                   // 1 forwarded to 0
                inst(ValueType::Bool, Operation::Constant(1)), // 2
                unit(Operation::If(2)),                        // 3
                int(Operation::Constant(9)),                   // 4 then0
                unit(Operation::Else(vec![4])),                // 5
                int(Operation::Constant(10)),                  // 6 else0
                int(Operation::EndIf(vec![6])),                // 7 out0
            ],
            state: 7,
            reply: 7,
        };
        let mut forwarded = no_forwarding(8);
        forwarded[1] = Some(0);
        let alias = compute_alias_classes(&function, &forwarded);
        // Register 1 never participates; its resolution target 0 does only if
        // it appears in merge inputs (it does not here), so it stays alone.
        assert!(!same_class(&alias, 0, 7));
        assert!(!same_class(&alias, 1, 7));
        // Both merge arms still collapse into the output class.
        assert!(same_class(&alias, 4, 7));
        assert!(same_class(&alias, 6, 7));
    }

    #[test]
    fn loop_initial_forwarded_to_source_aliases_through_resolution() {
        let function = Function {
            instructions: vec![
                int(Operation::Constant(1)),                   // 0
                int(Operation::Constant(2)),                   // 1 forwarded to 0
                int(Operation::Loop(vec![1])),                 // 2 header
                inst(ValueType::Bool, Operation::Constant(0)), // 3
                unit(Operation::While(3, vec![2])),            // 4
                int(Operation::EndLoop(vec![2])),              // 5 exit
            ],
            state: 5,
            reply: 5,
        };
        let mut forwarded = no_forwarding(6);
        forwarded[1] = Some(0);
        let alias = compute_alias_classes(&function, &forwarded);
        // The initial register 1 resolves to 0, so 0 joins the header class
        // while dead register 1 remains outside it.
        assert!(same_class(&alias, 0, 2));
        assert!(!same_class(&alias, 1, 2));
        assert!(same_class(&alias, 5, 2));
    }

    #[test]
    fn resolve_follows_forwarding_chains_to_the_end() {
        let forwarded = vec![Some(1), Some(2), Some(3), None];
        assert_eq!(resolve(&forwarded, 0), 3);
        assert_eq!(resolve(&forwarded, 1), 3);
        assert_eq!(resolve(&forwarded, 2), 3);
        assert_eq!(resolve(&forwarded, 3), 3);
    }

    #[test]
    fn resolve_returns_unforwarded_registers_unchanged() {
        let forwarded = no_forwarding(4);
        for reg in 0..4 {
            assert_eq!(resolve(&forwarded, reg), reg);
        }
    }
}
