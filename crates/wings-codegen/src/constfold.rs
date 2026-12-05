use wings_ir::{Comparison, Function, Operation, Operator};

/// In-place intraprocedural constant folding for pure scalar arithmetic and
/// comparisons.
///
/// Operations that would fault at runtime (integer overflow or division by
/// zero) are deliberately left untouched so runtime fault codes remain exact.
/// Instruction indices and total step counts are preserved identically.
pub(crate) fn fold_constants(function: &mut Function) {
    let mut known: Vec<Option<i64>> = vec![None; function.instructions.len()];
    for index in 0..function.instructions.len() {
        let folded = match function.instructions[index].operation {
            Operation::Constant(value) => {
                known[index] = Some(value);
                None
            }
            Operation::NullPid => {
                known[index] = Some(0);
                None
            }
            Operation::Negate(operand) => known[operand].and_then(i64::checked_neg),
            Operation::Binary(operator, left, right) => match (known[left], known[right]) {
                (Some(lv), Some(rv)) => match operator {
                    Operator::Add => lv.checked_add(rv),
                    Operator::Subtract => lv.checked_sub(rv),
                    Operator::Multiply => lv.checked_mul(rv),
                    Operator::Divide => {
                        if rv != 0 && !(lv == i64::MIN && rv == -1) {
                            lv.checked_div(rv)
                        } else {
                            None
                        }
                    }
                    Operator::Remainder => {
                        if rv != 0 && !(lv == i64::MIN && rv == -1) {
                            lv.checked_rem(rv)
                        } else {
                            None
                        }
                    }
                },
                _ => None,
            },
            Operation::Compare(comparison, left, right) => {
                if left == right {
                    let result = matches!(
                        comparison,
                        Comparison::Equal | Comparison::LessEqual | Comparison::GreaterEqual
                    );
                    Some(i64::from(result))
                } else {
                    match (known[left], known[right]) {
                        (Some(lv), Some(rv)) => {
                            let result = match comparison {
                                Comparison::Equal => lv == rv,
                                Comparison::NotEqual => lv != rv,
                                Comparison::Less => lv < rv,
                                Comparison::LessEqual => lv <= rv,
                                Comparison::Greater => lv > rv,
                                Comparison::GreaterEqual => lv >= rv,
                            };
                            Some(i64::from(result))
                        }
                        _ => None,
                    }
                }
            }
            Operation::IsEmptyInts(value) => match function.instructions[value].operation {
                Operation::EmptyInts => Some(1),
                Operation::PrependInt(_, _) => Some(0),
                _ => None,
            },
            _ => None,
        };
        if let Some(value) = folded {
            function.instructions[index].operation = Operation::Constant(value);
            known[index] = Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use wings_abi::ValueType;
    use wings_ir::{Comparison, Function, Instruction, Operation, Operator};

    use super::fold_constants;

    #[test]
    fn folds_safe_constants_and_preserves_overflow_and_div_by_zero_faults() {
        let mut function = Function {
            instructions: vec![
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(20),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(22),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Binary(Operator::Add, 0, 1),
                },
                Instruction {
                    ty: ValueType::Bool,
                    operation: Operation::Compare(Comparison::Equal, 2, 0),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Constant(0),
                },
                Instruction {
                    ty: ValueType::Int,
                    operation: Operation::Binary(Operator::Divide, 2, 4),
                },
            ],
            state: 2,
            reply: 3,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Constant(42)
        ));
        assert!(matches!(
            function.instructions[3].operation,
            Operation::Constant(0)
        ));
        assert!(matches!(
            function.instructions[5].operation,
            Operation::Binary(Operator::Divide, 2, 4)
        ));
    }

    fn inst(ty: ValueType, operation: Operation) -> Instruction {
        Instruction { ty, operation }
    }

    fn int(operation: Operation) -> Instruction {
        inst(ValueType::Int, operation)
    }

    #[test]
    fn folds_subtract_multiply_divide_remainder_and_negate_when_safe() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(10)),
                int(Operation::Constant(3)),
                int(Operation::Binary(Operator::Subtract, 0, 1)),
                int(Operation::Binary(Operator::Multiply, 0, 1)),
                int(Operation::Binary(Operator::Divide, 0, 1)),
                int(Operation::Binary(Operator::Remainder, 0, 1)),
                int(Operation::Negate(0)),
            ],
            state: 2,
            reply: 2,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Constant(7)
        ));
        assert!(matches!(
            function.instructions[3].operation,
            Operation::Constant(30)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Constant(3)
        ));
        assert!(matches!(
            function.instructions[5].operation,
            Operation::Constant(1)
        ));
        assert!(matches!(
            function.instructions[6].operation,
            Operation::Constant(-10)
        ));
    }

    #[test]
    fn never_folds_add_subtract_or_multiply_overflow() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(i64::MAX)),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Constant(i64::MIN)),
                int(Operation::Binary(Operator::Subtract, 3, 1)),
                int(Operation::Constant(i64::MAX)),
                int(Operation::Binary(Operator::Multiply, 5, 5)),
            ],
            state: 2,
            reply: 2,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Binary(Operator::Add, 0, 1)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Binary(Operator::Subtract, 3, 1)
        ));
        assert!(matches!(
            function.instructions[6].operation,
            Operation::Binary(Operator::Multiply, 5, 5)
        ));
    }

    #[test]
    fn never_folds_min_negation_or_min_divide_or_remainder_by_negative_one() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(i64::MIN)),
                int(Operation::Negate(0)),
                int(Operation::Constant(-1)),
                int(Operation::Binary(Operator::Divide, 0, 2)),
                int(Operation::Binary(Operator::Remainder, 0, 2)),
            ],
            state: 1,
            reply: 1,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[1].operation,
            Operation::Negate(0)
        ));
        assert!(matches!(
            function.instructions[3].operation,
            Operation::Binary(Operator::Divide, 0, 2)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Binary(Operator::Remainder, 0, 2)
        ));
    }

    #[test]
    fn never_folds_division_or_remainder_by_zero() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(10)),
                int(Operation::Constant(0)),
                int(Operation::Binary(Operator::Divide, 0, 1)),
                int(Operation::Binary(Operator::Remainder, 0, 1)),
            ],
            state: 2,
            reply: 2,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Binary(Operator::Divide, 0, 1)
        ));
        assert!(matches!(
            function.instructions[3].operation,
            Operation::Binary(Operator::Remainder, 0, 1)
        ));
    }

    #[test]
    fn folds_every_comparison_operator() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(5)),
                int(Operation::Constant(3)),
                inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 0)),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 0, 1),
                ),
                inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 1)),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::LessEqual, 0, 0),
                ),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 0, 1),
                ),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, 1, 0),
                ),
            ],
            state: 0,
            reply: 2,
        };
        fold_constants(&mut function);
        let expected = [1i64, 1, 0, 1, 1, 0];
        for (position, value) in expected.into_iter().enumerate() {
            assert!(
                matches!(
                    function.instructions[position + 2].operation,
                    Operation::Constant(v) if v == value
                ),
                "comparison {} should fold to {value}",
                position + 2
            );
        }
    }

    #[test]
    fn folding_propagates_through_chained_dependent_operations() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(2)),
                int(Operation::Constant(3)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Constant(4)),
                int(Operation::Binary(Operator::Multiply, 2, 3)),
                int(Operation::Negate(4)),
                inst(ValueType::Bool, Operation::Compare(Comparison::Less, 5, 0)),
            ],
            state: 5,
            reply: 6,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Constant(20)
        ));
        assert!(matches!(
            function.instructions[5].operation,
            Operation::Constant(-20)
        ));
        // -20 < 2 is true.
        assert!(matches!(
            function.instructions[6].operation,
            Operation::Constant(1)
        ));
    }

    #[test]
    fn folds_null_pid_and_comparisons_over_it() {
        let mut function = Function {
            instructions: vec![
                inst(ValueType::Pid, Operation::NullPid),
                inst(ValueType::Pid, Operation::NullPid),
                inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 1)),
            ],
            state: 2,
            reply: 2,
        };
        fold_constants(&mut function);
        // NullPid itself keeps its operation form; its zero value only
        // propagates into dependent folds.
        assert!(matches!(
            function.instructions[0].operation,
            Operation::NullPid
        ));
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Constant(1)
        ));
    }

    #[test]
    fn leaves_operations_with_unknown_operands_and_non_scalar_ops_untouched() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(2)),
                int(Operation::State),
                int(Operation::Binary(Operator::Add, 0, 1)),
                inst(ValueType::ListRef, Operation::EmptyInts),
                int(Operation::HeadInt(3)),
                int(Operation::Binary(Operator::Add, 0, 4)),
            ],
            state: 1,
            reply: 5,
        };
        let before = function.instructions.len();
        fold_constants(&mut function);
        assert_eq!(function.instructions.len(), before);
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Binary(Operator::Add, 0, 1)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::HeadInt(3)
        ));
        assert!(matches!(
            function.instructions[5].operation,
            Operation::Binary(Operator::Add, 0, 4)
        ));
    }

    #[test]
    fn preserves_instruction_count_and_positions() {
        let mut function = Function {
            instructions: vec![
                int(Operation::Constant(1)),
                int(Operation::Constant(2)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Constant(0)),
                int(Operation::Binary(Operator::Divide, 2, 3)),
            ],
            state: 2,
            reply: 4,
        };
        fold_constants(&mut function);
        assert_eq!(function.instructions.len(), 5);
        assert_eq!(function.state, 2);
        assert_eq!(function.reply, 4);
        // The folded add becomes a constant in place; the divide-by-zero stays
        // a binary operation at the same index so fault reporting is exact.
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Constant(3)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Binary(Operator::Divide, 2, 3)
        ));
    }

    #[test]
    fn folds_reflexive_comparisons_and_known_list_emptiness() {
        let mut function = Function {
            instructions: vec![
                int(Operation::State),
                inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 0)),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 0, 0),
                ),
                inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 0)),
                inst(
                    ValueType::Bool,
                    Operation::Compare(Comparison::LessEqual, 0, 0),
                ),
                inst(ValueType::ListRef, Operation::EmptyInts),
                inst(ValueType::Bool, Operation::IsEmptyInts(5)),
                inst(ValueType::ListRef, Operation::PrependInt(0, 5)),
                inst(ValueType::Bool, Operation::IsEmptyInts(7)),
            ],
            state: 0,
            reply: 1,
        };
        fold_constants(&mut function);
        assert!(matches!(
            function.instructions[1].operation,
            Operation::Constant(1)
        ));
        assert!(matches!(
            function.instructions[2].operation,
            Operation::Constant(0)
        ));
        assert!(matches!(
            function.instructions[3].operation,
            Operation::Constant(0)
        ));
        assert!(matches!(
            function.instructions[4].operation,
            Operation::Constant(1)
        ));
        assert!(matches!(
            function.instructions[6].operation,
            Operation::Constant(1)
        ));
        assert!(matches!(
            function.instructions[8].operation,
            Operation::Constant(0)
        ));
    }
}
