//! Extended IR-lowering tests: each test lowers a small actor through the full
//! frontend pipeline and inspects the resulting `wings-ir` instruction stream.

use super::*;
use crate::check;

fn handler<'a>(program: &'a Program, name: &str) -> &'a Handler {
    program
        .handlers
        .iter()
        .find(|handler| handler.name == name)
        .unwrap_or_else(|| panic!("missing handler '{name}'"))
}

fn procedure<'a>(program: &'a Program, name: &str) -> &'a Procedure {
    program
        .functions
        .iter()
        .find(|function| function.name == name)
        .unwrap_or_else(|| panic!("missing function '{name}'"))
}

fn positions(function: &Function, predicate: impl Fn(&Operation) -> bool) -> Vec<usize> {
    function
        .instructions
        .iter()
        .enumerate()
        .filter(|(_, instruction)| predicate(&instruction.operation))
        .map(|(index, _)| index)
        .collect()
}

fn count(function: &Function, predicate: impl Fn(&Operation) -> bool) -> usize {
    positions(function, predicate).len()
}

fn op_at(function: &Function, index: usize) -> &Operation {
    &function.instructions[index].operation
}

fn lower_ok(source: &str) -> Program {
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}\nsource:\n{source}",
        analysis.diagnostics
    );
    lower(&analysis).expect("lowering failed")
}

// ---------------------------------------------------------------- literals

#[test]
fn integer_boolean_and_unit_literals_lower_to_typed_constants() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on ints -> int { 42 }
            on bools -> bool { true }
            on neg -> bool { false }
        }
        "#,
    );
    let ints = &handler(&program, "ints").function;
    assert!(ints.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(42)
    ) && instruction.ty == ValueType::Int));
    let bools = &handler(&program, "bools").function;
    assert!(bools.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(1)
    ) && instruction.ty == ValueType::Bool));
    let neg = &handler(&program, "neg").function;
    assert!(neg.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(0)
    ) && instruction.ty == ValueType::Bool));
}

#[test]
fn negative_integer_literals_fold_to_signed_constants() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { -7 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(-7)
    ) && instruction.ty == ValueType::Int));
    assert_eq!(count(function, |op| matches!(op, Operation::Negate(_))), 0);
}

#[test]
fn unary_minus_on_a_variable_lowers_to_negate_operation() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int { -v }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let negate = positions(function, |op| matches!(op, Operation::Negate(_)));
    assert_eq!(negate.len(), 1);
    let operand = match op_at(function, negate[0]) {
        Operation::Negate(register) => *register,
        _ => unreachable!(),
    };
    assert!(matches!(op_at(function, operand), Operation::Argument(_)));
}

#[test]
fn string_and_bytes_literals_lower_to_literal_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let s = "hello"
                let b = b"\x00\xffok"
                s.len() + b.len()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::StringLiteral(value) if value == "hello"
    ) && instruction.ty
        == ValueType::StringRef));
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::BytesLiteral(bytes) if bytes == &[0x00, 0xff, b'o', b'k']
    ) && instruction.ty
        == ValueType::BytesRef));
}

// ---------------------------------------------------------------- operators

#[test]
fn arithmetic_operators_lower_to_matching_binary_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on add(a: int, b: int) -> int { a + b }
            on sub(a: int, b: int) -> int { a - b }
            on mul(a: int, b: int) -> int { a * b }
            on div(a: int, b: int) -> int { a / b }
            on rem(a: int, b: int) -> int { a % b }
        }
        "#,
    );
    for (name, operator) in [
        ("add", Operator::Add),
        ("sub", Operator::Subtract),
        ("mul", Operator::Multiply),
        ("div", Operator::Divide),
        ("rem", Operator::Remainder),
    ] {
        let function = &handler(&program, name).function;
        let found: Vec<Operator> = function
            .instructions
            .iter()
            .filter_map(|instruction| match instruction.operation {
                Operation::Binary(op, _, _) if instruction.ty == ValueType::Int => Some(op),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&found[..], [single] if matches!(single, x if std::mem::discriminant(x) == std::mem::discriminant(&operator))),
            "{name}: expected exactly one matching binary op, found {found:?}"
        );
    }
}

#[test]
fn comparison_operators_lower_to_matching_compare_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on eq(a: int, b: int) -> bool { a == b }
            on ne(a: int, b: int) -> bool { a != b }
            on lt(a: int, b: int) -> bool { a < b }
            on le(a: int, b: int) -> bool { a <= b }
            on gt(a: int, b: int) -> bool { a > b }
            on ge(a: int, b: int) -> bool { a >= b }
        }
        "#,
    );
    for (name, comparison) in [
        ("eq", Comparison::Equal),
        ("ne", Comparison::NotEqual),
        ("lt", Comparison::Less),
        ("le", Comparison::LessEqual),
        ("gt", Comparison::Greater),
        ("ge", Comparison::GreaterEqual),
    ] {
        let function = &handler(&program, name).function;
        let found: Vec<Comparison> = function
            .instructions
            .iter()
            .filter_map(|instruction| match instruction.operation {
                Operation::Compare(op, _, _) => Some(op),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&found[..], [single] if std::mem::discriminant(single) == std::mem::discriminant(&comparison)),
            "{name}: expected exactly one compare op, found {found:?}"
        );
        let bool_results = function
            .instructions
            .iter()
            .filter(|instruction| matches!(instruction.operation, Operation::Compare(..)))
            .all(|instruction| instruction.ty == ValueType::Bool);
        assert!(bool_results, "{name}: compare results must be bool");
    }
}

#[test]
fn multiplication_binds_tighter_than_addition() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { 2 + 3 * 4 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let mul = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Multiply, _, _))
    });
    let add = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Add, _, _))
    });
    assert_eq!(mul.len(), 1);
    assert_eq!(add.len(), 1);
    let (Operation::Binary(_, mul_left, mul_right), Operation::Binary(_, add_left, add_right)) =
        (op_at(function, mul[0]), op_at(function, add[0]))
    else {
        unreachable!()
    };
    // The multiply consumes the constants 3 and 4; the add consumes 2 and the multiply.
    assert!(matches!(op_at(function, *mul_left), Operation::Constant(3)));
    assert!(matches!(
        op_at(function, *mul_right),
        Operation::Constant(4)
    ));
    assert!(matches!(op_at(function, *add_left), Operation::Constant(2)));
    assert_eq!(*add_right, mul[0]);
}

#[test]
fn subtraction_and_division_are_left_associative() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { 8 - 3 - 2 }
            on d -> int { 16 / 4 / 2 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let subs = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Subtract, _, _))
    });
    assert_eq!(subs.len(), 2);
    // Left-associative: the second subtraction consumes the result of the first.
    let Operation::Binary(_, second_left, second_right) = op_at(function, subs[1]) else {
        unreachable!()
    };
    assert_eq!(*second_left, subs[0]);
    assert!(matches!(
        op_at(function, *second_right),
        Operation::Constant(2)
    ));

    let function = &handler(&program, "d").function;
    let divs = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Divide, _, _))
    });
    assert_eq!(divs.len(), 2);
    let Operation::Binary(_, second_left, _) = op_at(function, divs[1]) else {
        unreachable!()
    };
    assert_eq!(*second_left, divs[0]);
}

#[test]
fn parentheses_override_multiplication_precedence() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { (2 + 3) * 4 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let mul = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Multiply, _, _))
    });
    let add = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Add, _, _))
    });
    assert_eq!(mul.len(), 1);
    assert_eq!(add.len(), 1);
    let Operation::Binary(_, mul_left, mul_right) = op_at(function, mul[0]) else {
        unreachable!()
    };
    assert_eq!(*mul_left, add[0]);
    assert!(matches!(
        op_at(function, *mul_right),
        Operation::Constant(4)
    ));
}

#[test]
fn boolean_not_lowers_to_equality_with_false() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> bool { !flag }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 1);
    let Operation::Compare(_, left, right) = op_at(function, compares[0]) else {
        unreachable!()
    };
    assert!(matches!(op_at(function, *left), Operation::Argument(_)));
    assert!(
        matches!(op_at(function, *right), Operation::Constant(0))
            && function.instructions[*right].ty == ValueType::Bool
    );
}

#[test]
fn logical_and_short_circuits_through_a_branch_region() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> bool { a && b }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    assert_eq!(count(function, |op| matches!(op, Operation::Else(_))), 1);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 1);
    // The else arm of `a && b` must produce constant false.
    let if_pos = positions(function, |op| matches!(op, Operation::If(_)))[0];
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert!(if_pos < end_pos);
    assert!(function.instructions[end_pos].ty == ValueType::Bool);
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(0)
    ) && instruction.ty == ValueType::Bool));
}

#[test]
fn logical_or_short_circuits_through_a_branch_region_with_true_first_arm() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> bool { a || b }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(1)
    ) && instruction.ty == ValueType::Bool));
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert!(function.instructions[end_pos].ty == ValueType::Bool);
}

#[test]
fn chained_logical_operators_produce_nested_branch_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool, c: bool) -> bool { a && b || c }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
    assert_eq!(
        count(function, |op| matches!(op, Operation::While(_, _))),
        0
    );
}

#[test]
fn compound_assignments_lower_to_plain_binary_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: int) {
                n += a
                n -= 1
                n *= 2
                n /= 3
                n %= 4
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    for operator in [
        Operator::Add,
        Operator::Subtract,
        Operator::Multiply,
        Operator::Divide,
        Operator::Remainder,
    ] {
        assert!(
            positions(function, |op| matches!(op, Operation::Binary(found, _, _) if std::mem::discriminant(found) == std::mem::discriminant(&operator)))
                .len() == 1,
            "missing compound assignment operator {operator:?}"
        );
    }
}

// ---------------------------------------------------------------- strings & bytes

#[test]
fn string_concat_and_equality_use_string_specific_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on cat(a: str, b: str) -> str { a + b }
            on same(a: str, b: str) -> bool { a == b }
            on different(a: str, b: str) -> bool { a != b }
        }
        "#,
    );
    let cat = &handler(&program, "cat").function;
    assert_eq!(
        count(cat, |op| matches!(op, Operation::ConcatStrings(..))),
        1
    );
    let same = &handler(&program, "same").function;
    assert_eq!(
        count(same, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
    let different = &handler(&program, "different").function;
    assert_eq!(
        count(different, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
    // `!=` inverts the string equality with a compare against false.
    assert_eq!(
        count(different, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn compound_string_assignment_uses_concat() {
    let program = lower_ok(
        r#"
        actor P {
            state text = "a"
            on t(s: str) {
                text += s
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::ConcatStrings(..))),
        1
    );
}

#[test]
fn interpolated_strings_fuse_parts_into_single_format_string() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int, flag: bool) -> str { f"n{v}b{flag}" }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::IntToString(_))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::BoolToString(_))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::ConcatStrings(..))),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::FormatString { .. })),
        1
    );
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::FormatString { blob, pieces, arguments }
            if blob == "nb"
                && arguments.len() == 2
                && pieces
                    == &[
                        FormatPiece::Literal { offset: 0, len: 1 },
                        FormatPiece::Int(0),
                        FormatPiece::Literal { offset: 1, len: 1 },
                        FormatPiece::Bool(1),
                    ]
    )));
}

#[test]
fn string_methods_lower_to_string_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on len(s: str) -> int { s.len() }
            on empty(s: str) -> bool { s.is_empty() }
            on at(s: str, i: int) -> int { s.at(i) }
            on slice(s: str, start: int, len: int) -> str { s.slice(start, len) }
            on bytes(s: str) -> bytes { s.bytes() }
            on roundtrip(b: bytes) -> str { b.to_str() }
        }
        "#,
    );
    let len = &handler(&program, "len").function;
    assert_eq!(count(len, |op| matches!(op, Operation::StringLen(_))), 1);
    let empty = &handler(&program, "empty").function;
    // is_empty lowers to a length read compared against zero.
    assert_eq!(count(empty, |op| matches!(op, Operation::StringLen(_))), 1);
    assert_eq!(
        count(empty, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
    let at = &handler(&program, "at").function;
    assert_eq!(count(at, |op| matches!(op, Operation::StringAt(..))), 1);
    let slice = &handler(&program, "slice").function;
    assert_eq!(
        count(slice, |op| matches!(op, Operation::StringSlice(_))),
        1
    );
    let bytes = &handler(&program, "bytes").function;
    assert_eq!(
        count(bytes, |op| matches!(op, Operation::StringBytes(_))),
        1
    );
    let roundtrip = &handler(&program, "roundtrip").function;
    assert_eq!(
        count(roundtrip, |op| matches!(op, Operation::StringFromBytes(_))),
        1
    );
}

#[test]
fn bytes_methods_and_fill_lower_to_bytes_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on make(len: int, byte: int) -> bytes { bytes::fill(len, byte) }
            on at(b: bytes, i: int) -> int { b.at(i) }
            on set(b: bytes, i: int, v: int) -> bytes { b.set(i, v) }
            on word(b: bytes, i: int) -> int { b.i64_at(i) }
            on set_word(b: bytes, i: int, v: int) -> bytes { b.set_i64(i, v) }
        }
        "#,
    );
    let make = &handler(&program, "make").function;
    assert_eq!(count(make, |op| matches!(op, Operation::FillBytes(..))), 1);
    let at = &handler(&program, "at").function;
    assert_eq!(count(at, |op| matches!(op, Operation::ByteAt(..))), 1);
    let set = &handler(&program, "set").function;
    assert_eq!(count(set, |op| matches!(op, Operation::ReplaceByte(_))), 1);
    let word = &handler(&program, "word").function;
    assert_eq!(count(word, |op| matches!(op, Operation::ReadI64Be(..))), 1);
    let set_word = &handler(&program, "set_word").function;
    assert_eq!(
        count(set_word, |op| matches!(op, Operation::ReplaceI64Be(_))),
        1
    );
}

// ---------------------------------------------------------------- lists

#[test]
fn list_literals_prepend_elements_in_reverse_order() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> [int] { [1, 2, 3] }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let prepends = positions(function, |op| matches!(op, Operation::PrependInt(..)));
    assert_eq!(prepends.len(), 3);
    let empty = positions(function, |op| matches!(op, Operation::EmptyInts));
    assert_eq!(empty.len(), 1);
    assert!(empty[0] < prepends[0]);
    // First prepended element is the last literal element (3), so reading the
    // chain backwards rebuilds [1, 2, 3].
    let Operation::PrependInt(first_elem, first_tail) = op_at(function, prepends[0]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *first_elem),
        Operation::Constant(3)
    ));
    assert_eq!(*first_tail, empty[0]);
    let Operation::PrependInt(last_elem, _) = op_at(function, prepends[2]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *last_elem),
        Operation::Constant(1)
    ));
}

#[test]
fn list_literals_with_spread_tail_start_from_the_tail() {
    let program = lower_ok(
        r#"
        actor P {
            state values: [int] = []
            on t -> [int] { [9, ..values] }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::PrependInt(..))),
        1
    );
    // No empty list is constructed when a spread tail is present.
    assert_eq!(count(function, |op| matches!(op, Operation::EmptyInts)), 0);
}

#[test]
fn list_methods_lower_to_list_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on head(xs: [int]) -> int { xs.head() }
            on tail(xs: [int]) -> [int] { xs.tail() }
            on empty(xs: [int]) -> bool { xs.is_empty() }
            on push(xs: [int], v: int) -> [int] { xs.push(v) }
        }
        "#,
    );
    let head = &handler(&program, "head").function;
    assert_eq!(count(head, |op| matches!(op, Operation::HeadInt(_))), 1);
    let tail = &handler(&program, "tail").function;
    assert_eq!(count(tail, |op| matches!(op, Operation::TailInts(_))), 1);
    let empty = &handler(&program, "empty").function;
    assert_eq!(
        count(empty, |op| matches!(op, Operation::IsEmptyInts(_))),
        1
    );
    let push = &handler(&program, "push").function;
    assert_eq!(count(push, |op| matches!(op, Operation::PrependInt(..))), 1);
}

// ---------------------------------------------------------------- structs

#[test]
fn positional_struct_construction_lowers_to_record_new_in_argument_order() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int, b: int) -> int {
                let pair = Pair(a, b)
                pair.first + pair.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { schema, arguments } = op_at(function, news[0]) else {
        unreachable!()
    };
    assert_eq!(arguments.len(), 2);
    assert_eq!(program.records[usize::from(*schema)].name, "Pair");
    assert_eq!(
        program.records[usize::from(*schema)].fields,
        vec![
            ("first".to_string(), ValueType::Int),
            ("second".to_string(), ValueType::Int),
        ]
    );
}

#[test]
fn named_struct_literal_orders_arguments_by_schema_not_source_order() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int, b: int) -> int {
                let pair = Pair { second: b, first: a }
                pair.first * 100 + pair.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { arguments, .. } = op_at(function, news[0]) else {
        unreachable!()
    };
    // Both arguments must be the parameter registers; the first must be the
    // register of `a` even though `second` was written first in the source.
    let param_a = positions(function, |op| matches!(op, Operation::Argument(0)))[0];
    let param_b = positions(function, |op| matches!(op, Operation::Argument(1)))[0];
    assert_eq!(
        arguments[0], param_a,
        "schema field 'first' must bind parameter a"
    );
    assert_eq!(
        arguments[1], param_b,
        "schema field 'second' must bind parameter b"
    );
}

#[test]
fn functional_update_copies_missing_fields_from_the_base_record() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { first: int, second: int }
            state n = 0
            on t(a: int) -> int {
                let base = Pair(1, 2)
                let updated = Pair { first: a, ..base }
                updated.first + updated.second
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 2);
    let Operation::RecordNew {
        schema: update_schema,
        arguments,
    } = op_at(function, news[1])
    else {
        unreachable!()
    };
    assert_eq!(program.records[usize::from(*update_schema)].name, "Pair");
    assert_eq!(arguments.len(), 2);
    // The second argument of the update is a field read from the base record.
    let Operation::RecordField { value, field } = op_at(function, arguments[1]) else {
        unreachable!()
    };
    assert_eq!(*field, 1);
    assert_eq!(*value, news[0]);
}

#[test]
fn nested_field_access_lowers_to_chained_record_field_reads() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state n = 0
            on t(v: int) -> int {
                let o = Outer { inner: Inner { x: v } }
                o.inner.x
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let fields = positions(function, |op| matches!(op, Operation::RecordField { .. }));
    assert_eq!(fields.len(), 2);
    let Operation::RecordField {
        value: outer,
        field: inner_idx,
    } = op_at(function, fields[0])
    else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *outer),
        Operation::RecordNew { .. }
    ));
    assert_eq!(*inner_idx, 0);
    let Operation::RecordField {
        value: middle,
        field: x_idx,
    } = op_at(function, fields[1])
    else {
        unreachable!()
    };
    assert_eq!(*middle, fields[0]);
    assert_eq!(*x_idx, 0);
}

#[test]
fn deep_field_assignment_rebuilds_one_record_per_nesting_level() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state data = Outer { inner: Inner { x: 0 } }
            on t(v: int) {
                data.inner.x = v
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    // One rebuild for Inner and one for Outer.
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 2);
    let schemas: Vec<String> = news
        .iter()
        .map(|index| match op_at(function, *index) {
            Operation::RecordNew { schema, .. } => {
                program.records[usize::from(*schema)].name.clone()
            }
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(schemas, vec!["Inner".to_string(), "Outer".to_string()]);
    // The final state must be the outermost rebuild, not the raw incoming state.
    assert_eq!(function.state, news[1]);
}

#[test]
fn wildcard_parameters_lower_to_unique_positional_names() {
    let program = lower_ok(
        r#"
        actor P {
            on m(_: int, _: bool) {}
        }
        "#,
    );
    let names: Vec<&str> = handler(&program, "m")
        .parameters
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(names, ["$arg_0", "$arg_1"]);
}

#[test]
fn assignment_evaluates_rhs_before_rereading_the_base_binding() {
    let program = lower_ok(
        r#"
        actor P {
            struct Pair { x: int, y: int }
            state data = Pair { x: 0, y: 0 }
            on t {
                data.x = if true { data.y = 5; 1 } else { 2 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let state_reg = positions(function, |op| matches!(op, Operation::State))[0];
    // The outermost rebuild belongs to `data.x = ...`; its untouched `y`
    // field must be read from the binding produced by the right-hand side
    // (which assigned `data.y`), not the pre-evaluation state snapshot.
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    let outer_new = *news.last().expect("outer rebuild missing");
    let Operation::RecordNew { arguments, .. } = op_at(function, outer_new) else {
        panic!("expected record rebuild");
    };
    let Operation::RecordField { value, .. } = op_at(function, arguments[1]) else {
        panic!("expected field read for the untouched field");
    };
    assert_ne!(
        *value, state_reg,
        "untouched field read must use the post-rhs binding"
    );
}

#[test]
fn compound_assignment_on_a_nested_field_reads_the_old_value() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            struct Outer { inner: Inner }
            state data = Outer { inner: Inner { x: 0 } }
            on t(v: int) {
                data.inner.x += v
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Binary(Operator::Add, _, _)
        )),
        1
    );
    assert!(count(function, |op| matches!(op, Operation::RecordNew { .. })) >= 2);
}

// ---------------------------------------------------------------- control flow

#[test]
fn if_without_else_merges_a_unit_else_arm() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) {
                if flag {
                    n = 1
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    // A statement-level if produces a unit value.
    assert_eq!(function.instructions[end_pos].ty, ValueType::Unit);
}

#[test]
fn if_else_expression_lowers_to_branch_region_merging_both_values() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                if flag { 11 } else { 22 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert_eq!(function.instructions[end_pos].ty, ValueType::Int);
    assert_eq!(function.reply, end_pos);
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(11)))
    );
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(22)))
    );
}

#[test]
fn else_if_chains_lower_to_nested_branch_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> int {
                if a { 1 } else if b { 2 } else { 3 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::Else(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
}

#[test]
fn mutations_inside_branches_produce_phi_values_after_endif() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                let x = 0
                if flag {
                    x = 1
                } else {
                    x = 2
                }
                x
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    // One phi for the merged if value plus one for the mutated `x`.
    let phis = positions(function, |op| matches!(op, Operation::PhiValue(_)));
    assert_eq!(phis.len(), 1);
    assert!(phis[0] > end_pos);
}

#[test]
fn variables_not_mutated_in_branches_do_not_produce_extra_phis() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                let x = 5
                if flag { x } else { x }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::PhiValue(_))),
        0
    );
}

#[test]
fn while_loop_lowers_to_loop_while_endloop_region() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                while n < limit {
                    n = n + 1
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let loop_pos = positions(function, |op| matches!(op, Operation::Loop(_)));
    let while_pos = positions(function, |op| matches!(op, Operation::While(_, _)));
    let end_pos = positions(function, |op| matches!(op, Operation::EndLoop(_)));
    assert_eq!(loop_pos.len(), 1);
    assert_eq!(while_pos.len(), 1);
    assert_eq!(end_pos.len(), 1);
    assert!(loop_pos[0] < while_pos[0] && while_pos[0] < end_pos[0]);
    // The carried `n` state makes the loop header typed `int`.
    assert_eq!(function.instructions[loop_pos[0]].ty, ValueType::Int);
}

#[test]
fn while_loop_without_mutations_lowers_with_unit_loop_header() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                let x = 0
                while x < limit {
                    gc()
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let loop_pos = positions(function, |op| matches!(op, Operation::Loop(_)))[0];
    assert_eq!(function.instructions[loop_pos].ty, ValueType::Unit);
    assert_eq!(
        count(function, |op| matches!(op, Operation::PhiValue(_))),
        0
    );
}

#[test]
fn exclusive_for_range_loop_compares_less_than() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 0..limit {
                    n += i
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 1);
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Less, _, _)
        )),
        1
    );
    // Exclusive ranges have no completion-flag compare.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Greater, _, _)
        )),
        0
    );
    // Loop counter increment is a +1 add.
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::Binary(Operator::Add, _, right) if matches!(op_at(function, *right), Operation::Constant(1))
    )));
}

#[test]
fn inclusive_for_range_loop_tracks_completion_flag() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 1..=limit {
                    n += i
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    // Inclusive loops seed the done flag with a start > end compare.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Greater, _, _)
        )),
        1
    );
    // The body-end equality check `cur == end` drives the done flag branch.
    let equality = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert!(!equality.is_empty());
    // A nested branch region decides between stepping and finishing.
    assert!(count(function, |op| matches!(op, Operation::If(_))) >= 1);
}

#[test]
fn inclusive_range_with_empty_start_still_validates() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t {
                for i in 5..=1 {
                    n += i
                }
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn for_list_loop_iterates_with_head_and_tail() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(xs: [int]) {
                for x in xs {
                    n += x
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 1);
    assert_eq!(
        count(function, |op| matches!(op, Operation::IsEmptyInts(_))),
        1
    );
    assert_eq!(count(function, |op| matches!(op, Operation::HeadInt(_))), 1);
    assert_eq!(
        count(function, |op| matches!(op, Operation::TailInts(_))),
        1
    );
}

#[test]
fn nested_loops_produce_nested_loop_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 0..limit {
                    for j in 0..limit {
                        n += i * j
                    }
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndLoop(_))), 2);
    let loops = positions(function, |op| matches!(op, Operation::Loop(_)));
    assert!(loops[0] < loops[1]);
}

#[test]
fn nested_control_flow_mixing_loops_and_branches_validates() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) -> int {
                for i in 1..=limit {
                    if i % 2 == 0 {
                        n += i
                    } else {
                        while n < i {
                            n = n + 1
                        }
                    }
                }
                n
            }
        }
        "#,
    );
    program.validate().unwrap();
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::Loop(_))) >= 2);
    assert!(count(function, |op| matches!(op, Operation::If(_))) >= 1);
}

// ---------------------------------------------------------------- match

#[test]
fn match_on_integer_literals_lowers_to_equality_chain() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int {
                match v {
                    1 => 10,
                    2 => 20,
                    _ => 30,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
}

#[test]
fn single_wildcard_match_arm_lowers_without_any_branch() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int {
                match v {
                    _ => 7,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 0);
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(7)))
    );
}

#[test]
fn list_match_lowers_emptiness_test_and_head_tail_bindings() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(xs: [int]) -> int {
                match xs {
                    [] => 0,
                    [head, ..rest] => head + rest.head(),
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::IsEmptyInts(_))) >= 1);
    // One head for the pattern binding plus one for rest.head() in the body.
    assert_eq!(count(function, |op| matches!(op, Operation::HeadInt(_))), 2);
    assert_eq!(
        count(function, |op| matches!(op, Operation::TailInts(_))),
        1
    );
}

#[test]
fn null_match_on_nullable_pid_compares_against_null_pid() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let p: pid? = null
                match p {
                    null => 1,
                    _ => 2,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::NullPid)) >= 2);
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn string_literal_match_uses_string_equality() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(s: str) -> int {
                match s {
                    "yes" => 1,
                    _ => 0,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
}

#[test]
fn boolean_literal_match_compares_against_boolean_constant() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                match flag {
                    true => 1,
                    false => 0,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 1);
    let Operation::Compare(_, _, right) = op_at(function, compares[0]) else {
        unreachable!()
    };
    assert!(
        matches!(op_at(function, *right), Operation::Constant(1))
            && function.instructions[*right].ty == ValueType::Bool
    );
}

// ---------------------------------------------------------------- actors & messaging

#[test]
fn null_self_and_spawn_lower_to_pid_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let absent: pid? = null
                let mine = self
                let child = spawn()
                let named = spawn(P)
                if absent.is_null() { 1 } else { 2 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::NullPid)) >= 2);
    assert_eq!(count(function, |op| matches!(op, Operation::SelfPid)), 1);
    assert_eq!(count(function, |op| matches!(op, Operation::SpawnSelf)), 2);
    assert_eq!(
        count(function, |op| matches!(op, Operation::SpawnActor(_))),
        0
    );
    // is_null lowers to an equality compare against a fresh null pid.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn send_to_self_uses_send_self_while_send_to_pid_uses_send() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on add(v: int) { n += v }
            on t {
                self ! add(1)
                let child = spawn()
                child ! add(2)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let self_sends = positions(function, |op| matches!(op, Operation::SendSelf { .. }));
    let sends = positions(function, |op| matches!(op, Operation::Send { .. }));
    assert_eq!(self_sends.len(), 1);
    assert_eq!(sends.len(), 1);
    let Operation::SendSelf {
        handler: self_handler,
        ..
    } = op_at(function, self_sends[0])
    else {
        unreachable!()
    };
    let Operation::Send {
        handler: send_handler,
        ..
    } = op_at(function, sends[0])
    else {
        unreachable!()
    };
    // Both target the `add` handler at index 0.
    assert_eq!(*self_handler, 0);
    assert_eq!(*send_handler, 0);
}

#[test]
fn send_after_to_self_lowers_to_send_after_self_with_delay() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on tick(v: int) { n += v }
            on t {
                send_after(250, tick(3))
                let _t = send_after(1, tick(1))
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let timers = positions(function, |op| matches!(op, Operation::SendAfterSelf { .. }));
    assert_eq!(timers.len(), 2);
    let Operation::SendAfterSelf { delay, .. } = op_at(function, timers[0]) else {
        unreachable!()
    };
    assert!(matches!(op_at(function, *delay), Operation::Constant(250)));
}

#[test]
fn send_after_to_spawned_pid_lowers_to_send_after() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on tick(v: int) { n += v }
            on t {
                let child = spawn()
                child.send_after(50, tick(9))
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::SendAfter { .. })),
        1
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::SendAfterSelf { .. })),
        0
    );
}

#[test]
fn ask_lowers_to_request_with_linked_completion_callback() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on compute(v: int) -> int { v * 2 }
            on reply done(id: req, res: Reply<int>) {
                match res {
                    Reply::Ok(value) => { n = value }
                    _ => {}
                }
            }
            on t {
                let child = spawn()
                let pending = child.ask(compute(21), timeout: 1000, then: done)
                pending.cancel()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let requests = positions(function, |op| matches!(op, Operation::Request { .. }));
    assert_eq!(requests.len(), 1);
    let Operation::Request {
        handler: request_handler,
        callback,
        timeout,
        ..
    } = op_at(function, requests[0])
    else {
        unreachable!()
    };
    // Handler order: compute (0), done (1), t (2).
    assert_eq!(*request_handler, 0);
    assert_eq!(*callback, 1);
    assert!(matches!(
        op_at(function, *timeout),
        Operation::Constant(1000)
    ));
    assert_eq!(
        count(function, |op| matches!(op, Operation::CancelRequest(_))),
        1
    );
    let done = handler(&program, "done");
    // Scalar completions are detected structurally rather than recorded.
    assert_eq!(done.completion, None);
    assert_eq!(done.completion_reply(), Some(ValueType::Int));
    assert_eq!(done.reply, None);
}

#[test]
fn record_typed_completion_is_recorded_in_handler_metadata() {
    let program = lower_ok(
        r#"
        actor P {
            struct Outcome { value: int }
            state n = 0
            on compute(v: int) -> Outcome { Outcome { value: v } }
            on reply done(id: req, res: Reply<Outcome>) {
                match res {
                    Reply::Ok(result) => { n = result.value }
                    _ => {}
                }
            }
            on t {
                let _p = self.ask(compute(1), timeout: 1000, then: done)
            }
        }
        "#,
    );
    let done = handler(&program, "done");
    assert_eq!(done.completion, Some(ValueType::RecordRef(0)));
    assert!(done.is_completion());
}

#[test]
fn monitor_lowers_to_monitor_operation_with_handler_index() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on down(dead: pid, reason: ExitReason) {
                n = match reason {
                    ExitReason::Normal => 0,
                    _ => 1,
                }
            }
            on t {
                let child = spawn()
                child.monitor(down)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let monitors = positions(function, |op| matches!(op, Operation::Monitor { .. }));
    assert_eq!(monitors.len(), 1);
    let Operation::Monitor {
        handler: monitor_handler,
        ..
    } = op_at(function, monitors[0])
    else {
        unreachable!()
    };
    assert_eq!(*monitor_handler, 0);
}

#[test]
fn hostcall_lowers_to_hostcall_operation_with_timeout() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> bytes {
                hostcall("clock.now_ms", b"", 1000)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let calls = positions(function, |op| matches!(op, Operation::Hostcall { .. }));
    assert_eq!(calls.len(), 1);
    let Operation::Hostcall { timeout, arguments } = op_at(function, calls[0]) else {
        unreachable!()
    };
    assert!(matches!(
        op_at(function, *timeout),
        Operation::Constant(1000)
    ));
    assert_eq!(arguments.len(), 2);
    assert!(matches!(
        op_at(function, arguments[0]),
        Operation::StringLiteral(_)
    ));
    assert!(matches!(
        op_at(function, arguments[1]),
        Operation::BytesLiteral(_)
    ));
}

#[test]
fn gc_builtin_lowers_to_collect_operation() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t {
                gc()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Collect)), 1);
}

// ---------------------------------------------------------------- functions

#[test]
fn function_calls_lower_to_call_with_function_index() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn double(v: int) -> int { v * 2 }
            fn quadruple(v: int) -> int { double(double(v)) }
            on t -> int { quadruple(3) }
        }
        "#,
    );
    let quad = &procedure(&program, "quadruple").function;
    let calls = positions(quad, |op| matches!(op, Operation::Call { .. }));
    assert_eq!(calls.len(), 2);
    for index in calls {
        let Operation::Call {
            function,
            arguments,
        } = op_at(quad, index)
        else {
            unreachable!()
        };
        assert_eq!(*function, 0, "both calls target 'double' at index 0");
        assert_eq!(arguments.len(), 1);
    }
    let handler_function = &handler(&program, "t").function;
    let Operation::Call { function, .. } =
        *positions(handler_function, |op| matches!(op, Operation::Call { .. }))
            .first()
            .map(|index| op_at(handler_function, *index))
            .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(function, 1, "the handler calls 'quadruple' at index 1");
}

#[test]
fn direct_and_mutual_recursion_lower_to_self_referential_calls() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn fib(v: int) -> int {
                if v <= 1 { v } else { fib(v - 1) + fib(v - 2) }
            }
            fn is_even(v: int) -> bool {
                if v == 0 { true } else { is_odd(v - 1) }
            }
            fn is_odd(v: int) -> bool {
                if v == 0 { false } else { is_even(v - 1) }
            }
            on t(v: int) -> int { fib(v) }
        }
        "#,
    );
    let fib = &procedure(&program, "fib").function;
    let fib_calls: Vec<usize> = positions(fib, |op| matches!(op, Operation::Call { .. }))
        .iter()
        .filter_map(|index| match op_at(fib, *index) {
            Operation::Call { function: 0, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(
        fib_calls.len(),
        2,
        "fib must contain two recursive calls to itself"
    );

    let even = &procedure(&program, "is_even").function;
    let odd = &procedure(&program, "is_odd").function;
    assert!(
        positions(even, |op| matches!(op, Operation::Call { .. }))
            .iter()
            .any(|index| matches!(op_at(even, *index), Operation::Call { function: 2, .. }))
    );
    assert!(
        positions(odd, |op| matches!(op, Operation::Call { .. }))
            .iter()
            .any(|index| matches!(op_at(odd, *index), Operation::Call { function: 1, .. }))
    );
}

#[test]
fn expression_body_shorthand_for_functions_and_handlers() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 7
            fn answer() -> int => 42
            on get -> int => n
            on calc -> int => answer()
        }
        "#,
    );
    let answer = &procedure(&program, "answer");
    assert_eq!(answer.result, ValueType::Int);
    assert!(
        answer
            .function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(42)))
    );
    let get = handler(&program, "get");
    assert_eq!(get.reply, Some(ValueType::Int));
    let calc = &handler(&program, "calc").function;
    assert_eq!(count(calc, |op| matches!(op, Operation::Call { .. })), 1);
}

#[test]
fn pipe_expression_lowers_to_function_call_with_piped_value_first() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn add_scaled(base: int, factor: int) -> int => base + factor * 2
            on t -> int {
                10 |> add_scaled(5)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let calls = positions(function, |op| matches!(op, Operation::Call { .. }));
    assert_eq!(calls.len(), 1);
    let Operation::Call { arguments, .. } = op_at(function, calls[0]) else {
        unreachable!()
    };
    assert_eq!(arguments.len(), 2);
    assert!(
        matches!(op_at(function, arguments[0]), Operation::Constant(10)),
        "piped value must become the first argument"
    );
    assert!(
        matches!(op_at(function, arguments[1]), Operation::Constant(5)),
        "explicit argument must follow"
    );
}

// ---------------------------------------------------------------- state shapes

#[test]
fn single_state_actor_passes_state_directly_without_record_wrapping() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            on get -> int { count }
        }
        "#,
    );
    assert_eq!(program.state, ValueType::Int);
    assert!(program.records.is_empty());
    let function = &handler(&program, "get").function;
    assert!(matches!(op_at(function, 0), Operation::State));
    assert_eq!(function.instructions[0].ty, ValueType::Int);
    // A read-only handler passes the incoming state back unchanged.
    assert_eq!(function.state, 0);
}

#[test]
fn multi_state_actor_collects_fields_into_state_record() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            state count = 0
            state label = "init"
            on bump {
                count += 1
            }
        }
        "#,
    );
    assert_eq!(program.records.len(), 2);
    assert_eq!(program.records[0].name, "Inner");
    assert_eq!(program.records[1].name, "$State");
    assert_eq!(
        program.records[1].fields,
        vec![
            ("count".to_string(), ValueType::Int),
            ("label".to_string(), ValueType::StringRef),
        ]
    );
    assert_eq!(program.state, ValueType::RecordRef(1));
    // The initializer builds the $State record from the two field defaults.
    let init = &program.initializer;
    assert_eq!(
        count(init, |op| matches!(op, Operation::RecordNew { .. })),
        1
    );
    // The mutating handler unpacks both fields before the body.
    let bump = &handler(&program, "bump").function;
    assert!(matches!(op_at(bump, 0), Operation::State));
    let fields = positions(bump, |op| matches!(op, Operation::RecordField { .. }));
    assert!(fields.len() >= 2);
    assert_eq!(function_state_schema(&program, bump), Some(1));
}

fn function_state_schema(program: &Program, function: &Function) -> Option<u16> {
    match op_at(function, function.state) {
        Operation::RecordNew { schema, .. } => Some(*schema),
        Operation::State => {
            if let ValueType::RecordRef(schema) = program.state {
                Some(schema)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[test]
fn read_only_multi_state_handler_reuses_incoming_state_without_rebuild() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            state label = "init"
            on read -> int { count }
        }
        "#,
    );
    let function = &handler(&program, "read").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::RecordNew { .. })),
        0
    );
    assert_eq!(function.state, 0);
}

#[test]
fn partially_updated_multi_state_rebuilds_state_record_once() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            state label = "init"
            on bump {
                count += 1
            }
        }
        "#,
    );
    let function = &handler(&program, "bump").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { schema, arguments } = op_at(function, news[0]) else {
        unreachable!()
    };
    assert_eq!(*schema, 0, "$State is the only record so it takes schema 0");
    assert_eq!(arguments.len(), 2);
    assert_eq!(function.state, news[0]);
}

#[test]
fn stateless_actor_uses_unit_state() {
    let program = lower_ok(
        r#"
        actor P {
            on ping {}
        }
        "#,
    );
    assert_eq!(program.state, ValueType::Unit);
    let function = &handler(&program, "ping").function;
    assert_eq!(function.instructions[0].ty, ValueType::Unit);
    assert!(matches!(op_at(function, 0), Operation::State));
}

#[test]
fn initializer_supports_control_flow_in_state_defaults() {
    let program = lower_ok(
        r#"
        actor P {
            state count = if true { 7 } else { 1 }
            on get -> int { count }
        }
        "#,
    );
    let init = &program.initializer;
    assert_eq!(count(init, |op| matches!(op, Operation::If(_))), 1);
    assert_eq!(count(init, |op| matches!(op, Operation::EndIf(_))), 1);
    assert!(
        init.instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(7)))
    );
    program.validate().unwrap();
}

#[test]
fn initializer_can_call_actor_functions_for_state_defaults() {
    let program = lower_ok(
        r#"
        actor P {
            fn base() -> int => 5
            state count = base() * 2
            on get -> int { count }
        }
        "#,
    );
    let init = &program.initializer;
    assert_eq!(count(init, |op| matches!(op, Operation::Call { .. })), 1);
}

// ---------------------------------------------------------------- handler shapes

#[test]
fn one_way_handlers_have_no_reply_type_and_reply_handlers_do() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on cast(v: int) { n = v }
            on query -> int { n }
            on unit_query -> () { () }
        }
        "#,
    );
    assert_eq!(handler(&program, "cast").reply, None);
    assert_eq!(handler(&program, "query").reply, Some(ValueType::Int));
    assert_eq!(handler(&program, "unit_query").reply, Some(ValueType::Unit));
}

#[test]
fn handler_arguments_lower_in_parameter_order() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: int, text: str, flag: bool, xs: [int], raw: bytes) -> int {
                a + text.len() + xs.head() + raw.len()
            }
        }
        "#,
    );
    let t = handler(&program, "t");
    assert_eq!(
        t.parameters,
        vec![
            ("a".to_string(), ValueType::Int),
            ("text".to_string(), ValueType::StringRef),
            ("flag".to_string(), ValueType::Bool),
            ("xs".to_string(), ValueType::ListRef),
            ("raw".to_string(), ValueType::BytesRef),
        ]
    );
    let function = &t.function;
    for index in 0..5 {
        assert!(
            positions(
                function,
                |op| matches!(op, Operation::Argument(i) if *i == index)
            )
            .len()
                == 1,
            "missing Argument({index})"
        );
    }
}

#[test]
fn record_reply_type_is_preserved_in_handler_metadata() {
    let program = lower_ok(
        r#"
        actor P {
            struct Answer { value: int }
            state n = 0
            on query -> Answer { Answer { value: n } }
        }
        "#,
    );
    let query = handler(&program, "query");
    assert_eq!(query.reply, Some(ValueType::RecordRef(0)));
}

// ---------------------------------------------------------------- applications

#[test]
fn lower_app_produces_one_program_per_actor_with_external_metadata() {
    let source = r#"
        actor Worker {
            state n = 0
            on compute(v: int) -> int { v * 2 }
        }
        actor Main {
            state done = 0
            on reply finished(id: req, res: Reply<int>) {
                match res {
                    Reply::Ok(value) => { done = value }
                    _ => {}
                }
            }
            on boot {
                let worker = spawn(Worker)
                let _pending = worker.ask(compute(21), timeout: 1000, then: finished)
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    assert_eq!(programs.len(), 2);
    assert_eq!(programs[0].name, "Worker");
    assert_eq!(programs[1].name, "Main");
    for program in &programs {
        program.validate().unwrap();
        assert_eq!(program.external_actors.len(), 2);
    }
    let main = &programs[1];
    let boot = &handler(main, "boot").function;
    // Cross-actor spawn uses the actor-table index rather than SpawnSelf.
    let spawns = positions(boot, |op| matches!(op, Operation::SpawnActor(_)));
    assert_eq!(spawns.len(), 1);
    let Operation::SpawnActor(actor) = op_at(boot, spawns[0]) else {
        unreachable!()
    };
    assert_eq!(*actor, 0, "Worker precedes Main in the actor table");
    let requests = positions(boot, |op| matches!(op, Operation::RequestActor { .. }));
    assert_eq!(requests.len(), 1);
    let Operation::RequestActor {
        actor: request_actor,
        handler: request_handler,
        ..
    } = op_at(boot, requests[0])
    else {
        unreachable!()
    };
    assert_eq!(*request_actor, 0);
    assert_eq!(*request_handler, 0, "compute is Worker's first handler");
}

#[test]
fn lower_app_cross_actor_sends_use_send_actor_and_send_after_actor() {
    let source = r#"
        actor Target {
            state n = 0
            on add(v: int) { n += v }
        }
        actor Source {
            state n = 0
            on boot {
                let target = spawn(Target)
                target ! add(1)
                target.send_after(100, add(2))
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    let boot = &handler(&programs[1], "boot").function;
    assert_eq!(
        count(boot, |op| matches!(op, Operation::SendActor { .. })),
        1
    );
    assert_eq!(
        count(boot, |op| matches!(op, Operation::SendAfterActor { .. })),
        1
    );
}

#[test]
fn lower_app_self_spawn_within_bundle_still_uses_spawn_self() {
    let source = r#"
        actor Other {
            state n = 0
            on ping {}
        }
        actor Main {
            state n = 0
            on boot {
                let copy = spawn(Main)
                let _ = copy
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    let boot = &handler(&programs[1], "boot").function;
    assert_eq!(count(boot, |op| matches!(op, Operation::SpawnSelf)), 1);
    assert_eq!(count(boot, |op| matches!(op, Operation::SpawnActor(_))), 0);
}

#[test]
fn lower_app_rejects_actor_counts_outside_one_to_thirty_two() {
    assert!(lower_app(&check("")).unwrap_err().contains("1..=32 actors"));
    let actors: String = (0..33)
        .map(|index| format!("actor A{index} {{ on x {{}} }}\n"))
        .collect();
    let analysis = check(&actors);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert!(lower_app(&analysis).unwrap_err().contains("1..=32 actors"));
}

// ---------------------------------------------------------------- robustness

#[test]
fn lowering_refuses_dirty_analyses_instead_of_rechecking() {
    for source in [
        "actor P { state count: int = false }",
        "actor P { state n = 0 on t -> int { unknown_variable } }",
        "actor P { state n = 0 on t -> int { 1 + true } }",
        "actor P { state n = 0 on t { let x: str = 1 } }",
        "actor P { state n = 0 on t -> int { \"a\" - \"b\" } }",
        "actor P { state n = 0 on t { n = \"wrong\" } }",
        "actor P {",
        "not valid wings source at all",
    ] {
        let result = lower(&check(source));
        let error = result.unwrap_err();
        assert!(
            error.contains("diagnostic-free"),
            "expected the analysis contract error for {source:?}, got: {error}"
        );
    }
}

#[test]
fn lowering_rejects_cross_actor_spawn_in_single_file_mode() {
    // A single actor file referencing itself by name is fine, but `lower` has
    // no external actor table, so unknown spawn targets cannot resolve. The
    // frontend rejects unknown actors first, so exercise the public error path
    // through `build`-level lowering instead: multi-actor sources are refused.
    let error = lower(&check(
        "actor A { state n = 0 on x {} } actor B { state n = 0 on x {} }",
    ))
    .unwrap_err();
    assert!(error.contains("exactly one actor"), "{error}");
}

#[test]
fn deeply_nested_control_flow_within_parser_limits_lowers_cleanly() {
    let mut inner = "1".to_string();
    for _ in 0..30 {
        inner = format!("if true {{ {inner} }} else {{ 0 }}");
    }
    let source = format!("actor P {{ state n = 0\n on t -> int {{ {inner} }} }}\n");
    let program = lower_ok(&source);
    program.validate().unwrap();
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 30);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 30);
}

#[test]
fn long_flat_binary_chain_lowers_left_associatively() {
    let terms: Vec<&str> = std::iter::repeat_n("1", 64).collect();
    let source = format!(
        "actor P {{ state n = 0\n on t -> int {{ {} }} }}\n",
        terms.join(" + ")
    );
    let program = lower_ok(&source);
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Binary(Operator::Add, _, _)
        )),
        63
    );
}

#[test]
fn mixed_type_state_and_handler_matrix_validates() {
    let program = lower_ok(
        r#"
        actor P {
            struct Meta { tag: str }
            state count = 0
            state flag = true
            state text = "hello"
            state raw = b"\x01\x02"
            state items: [int] = []
            state meta = Meta { tag: "m" }
            state target: pid? = null
            on touch(v: int) {
                count += v
                flag = !flag
                text += "!"
                raw = raw.set(0, 9)
                items = [v, ..items]
                meta = Meta { tag: "x" }
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn block_local_binding_does_not_leak_and_preserves_outer_mutation() {
    let program = lower_ok(
        r#"
        actor P {
            on f(cond: bool) -> int {
                let x = 1
                if cond {
                    x = 2
                    let tmp = x + 10
                    let _ = tmp
                }
                x
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn while_condition_mutation_flows_into_loop_exit_phis() {
    let program = lower_ok(
        r#"
        actor P {
            on f() -> int {
                let x = 0
                while if x < 3 { x = x + 1; true } else { x = 99; false } {
                    let _ = x
                }
                x
            }
        }
        "#,
    );
    program.validate().unwrap();
    let func = &program.handlers[0].function;
    let loop_idx = positions(func, |op| matches!(op, Operation::Loop(_)))[0];
    let while_idx = positions(func, |op| matches!(op, Operation::While(_, _)))[0];
    let Operation::While(_, ref exit_vals) = func.instructions[while_idx].operation else {
        panic!("expected Operation::While");
    };
    assert_eq!(exit_vals.len(), 1);
    assert_ne!(
        exit_vals[0], loop_idx,
        "exit phi must capture post-condition value, not loop header phi"
    );
}
