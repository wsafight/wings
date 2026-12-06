use super::*;
use crate::check;

#[test]
fn named_message_parameters_expand_to_typed_leaves_and_rebuild_independent_records() {
    let program = lower(&check(
        r#"
        actor P {
            struct Empty {}
            struct Saved { value: int }
            struct A { text: str, values: [int] }
            struct B { a: A, empty: Empty, saved: Saved, data: bytes, flag: bool, unit: () }
            state n = 0
            fn make() -> B => B {
                a: A { text: "中", values: [] },
                empty: Empty {},
                saved: Saved { value: 7 },
                data: b"",
                flag: true,
                unit: (),
            }
            on store(value: B) { gc(); n = value.a.text.len() }
            on start { self ! store(make()) }
            on query(value: B) -> int { value.saved.value; 1 }
            on reply done(id: req, status: int, result: int) {}
            on ask_it { let _ = self.ask(query(make()), timeout: 1_000, then: done) }
        }
        "#,
    ))
    .unwrap();
    for index in [0, 2] {
        assert_eq!(
            program.handlers[index]
                .parameters
                .iter()
                .map(|(_, ty)| *ty)
                .collect::<Vec<_>>(),
            vec![
                ValueType::StringRef,
                ValueType::ListRef,
                ValueType::Int,
                ValueType::BytesRef,
                ValueType::Bool,
                ValueType::Unit
            ]
        );
        assert_eq!(
            program.handlers[index]
                .function
                .instructions
                .iter()
                .filter(|instruction| matches!(instruction.operation, Operation::RecordNew { .. }))
                .count(),
            4
        );
    }
    let start = &program.handlers[1].function;
    assert!(start.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::SendSelf { arguments, .. } if arguments.len() == 6
    )));
}

#[test]
fn multi_state_and_loops_and_deep_assign_validate_cleanly() {
    let program = lower(&check(
        r#"
        actor Demo {
            struct Inner { count: int, label: str }
            struct Outer { inner: Inner, ok: bool }
            state count = 0
            state tag = "init"
            state data = Outer { inner: Inner { count: 1, label: "a" }, ok: true }

            fn sum_range(limit: int) -> int {
                let total = 0
                for i in 1..=limit {
                    if i % 2 == 0 {
                        total += i
                    }
                }
                total
            }

            on step(n: int) -> str {
                count += sum_range(n)
                data.inner.count += 1
                data.inner.label += "!"
                tag = f"{data.inner.label}:{count}"
                tag
            }

            on read_only -> int => count
        }
        "#,
    ))
    .unwrap();
    program.validate().unwrap();
    assert_eq!(program.records.len(), 3); // Inner, Outer, $State
    // read_only handler does not allocate a new $State record!
    assert!(
        !program.handlers[1]
            .function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::RecordNew { .. }))
    );
}

#[test]
fn rejects_empty_and_multiple_actors_after_static_check() {
    for source in [
        "",
        "actor A { state count = 0 } actor B { state count = 0 }",
    ] {
        assert!(check(source).diagnostics.is_empty());
        assert!(
            lower(&check(source))
                .unwrap_err()
                .contains("exactly one actor")
        );
    }
}

#[test]
fn lowering_operation_limit_is_inclusive() {
    let source = format!(
        "actor P {{ state count = 0; on work {{ {} }} }}",
        "0;".repeat(MAX_OPERATIONS - 2)
    );
    assert!(check(&source).diagnostics.is_empty());
    let program = lower(&check(&source)).unwrap();
    assert_eq!(
        program.handlers[0].function.instructions.len(),
        MAX_OPERATIONS
    );
    let source = format!(
        "actor P {{ state count = 0; on work {{ {} }} }}",
        "0;".repeat(MAX_OPERATIONS - 1)
    );
    assert!(check(&source).diagnostics.is_empty());
    assert!(
        lower(&check(&source))
            .unwrap_err()
            .contains("exceeds 4096 operations")
    );
}
