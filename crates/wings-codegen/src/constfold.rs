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
            Operation::Compare(comparison, left, right) => match (known[left], known[right]) {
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
}
