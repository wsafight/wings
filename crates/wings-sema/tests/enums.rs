use wings_sema::{Analysis, analyze};

fn checked(text: &str) -> Analysis {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn assert_error(text: &str, code: &str, fragment: &str) {
    let analysis = analyze(text);
    let diagnostic = analysis
        .diagnostics
        .iter()
        .find(|d| d.code == code && d.message.contains(fragment));
    assert!(
        diagnostic.is_some(),
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
    for diagnostic in &analysis.diagnostics {
        assert!(
            text.get(diagnostic.span.start..diagnostic.span.end)
                .is_some(),
            "{diagnostic:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Enum declaration rules
// ---------------------------------------------------------------------------

#[test]
fn enum_and_variant_names_follow_case_conventions() {
    assert_error(
        "enum color { Red } actor P { on ping {} }",
        "T020",
        "enum names must use PascalCase",
    );
    assert_error(
        "enum Color { red } actor P { on ping {} }",
        "T020",
        "enum variant names must use PascalCase",
    );
    assert_error(
        "enum Color { Red, green } actor P { on ping {} }",
        "T020",
        "enum variant names must use PascalCase",
    );
    checked("enum Color { Red, Green } actor P { on ping {} }");
}

#[test]
fn enum_names_cannot_collide_with_structs_actors_or_builtins() {
    assert_error(
        "struct Color { x: int } enum Color { Red } actor P { on ping {} }",
        "T004",
        "duplicate or reserved enum name 'Color'",
    );
    assert_error(
        "enum Color { Red } enum Color { Blue } actor P { on ping {} }",
        "T004",
        "duplicate or reserved enum name 'Color'",
    );
    assert_error(
        "actor Color { on ping {} } enum Color { Red }",
        "T004",
        "duplicate or reserved enum name 'Color'",
    );
    assert_error(
        "enum int { Red } actor P { on ping {} }",
        "T004",
        "duplicate or reserved enum name 'int'",
    );
    assert_error(
        "enum ExitReason { Red } actor P { on ping {} }",
        "T004",
        "duplicate or reserved enum name 'ExitReason'",
    );
}

#[test]
fn duplicate_variants_and_fields_are_rejected() {
    assert_error(
        "enum Color { Red, Red } actor P { on ping {} }",
        "T004",
        "duplicate enum variant",
    );
    assert_error(
        "enum E { Pair(x: int, x: int) } actor P { on ping {} }",
        "T004",
        "duplicate enum variant field",
    );
    assert_error(
        "enum E { Pair(X: int) } actor P { on ping {} }",
        "T020",
        "enum variant field names must use snake_case",
    );
}

#[test]
fn enum_variant_and_payload_slot_counts_are_bounded() {
    // 16 variants are accepted
    let variants = (0..16)
        .map(|i| format!("V{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    checked(&format!(
        "enum E {{ {variants} }} actor P {{ on ping {{}} }}"
    ));
    // 17 variants exceed the limit
    let variants = (0..17)
        .map(|i| format!("V{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    assert_error(
        &format!("enum E {{ {variants} }} actor P {{ on ping {{}} }}"),
        "T019",
        "enum variant count exceeds 16",
    );
    // 7 fields in one variant are accepted
    checked("enum E { Wide(int, int, int, int, int, int, int) } actor P { on ping {} }");
    // 8 fields in one variant are rejected
    assert_error(
        "enum E { Wide(int, int, int, int, int, int, int, int) } actor P { on ping {} }",
        "T019",
        "enum variant field count exceeds 7",
    );
    assert_error(
        "enum E { Wide(a: int, b: int, c: int, d: int, e: int, f: int, g: int, h: int) } actor P { on ping {} }",
        "T019",
        "enum variant field count exceeds 7",
    );
    // merged payload slots across distinct types are bounded too
    assert_error(
        "enum E { A(int, int, int, int), B(str, str, str, str) } actor P { on ping {} }",
        "T019",
        "merged payload slots exceed 7",
    );
    // shared types share merged slots, so this stays within the budget
    checked("enum E { A(int, int, int, int), B(int, int, int) } actor P { on ping {} }");
}

#[test]
fn mixed_top_level_struct_and_enum_schemas_share_the_count_budget() {
    let decls = (0..16)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .chain((0..17).map(|i| format!("enum E{i} {{ A }}\n")))
        .collect::<String>();
    assert_error(
        &format!("{decls} actor P {{ on ping {{}} }}"),
        "T019",
        "top-level struct/enum schema count exceeds 32",
    );
    // 32 mixed schemas stay inside the budget
    let decls = (0..16)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .chain((0..16).map(|i| format!("enum E{i} {{ A }}\n")))
        .collect::<String>();
    checked(&format!("{decls} actor P {{ on ping {{}} }}"));
}

#[test]
fn actor_local_schema_count_includes_synthetic_state_records() {
    // 31 local structs plus the synthetic state record of a 2-state actor hit exactly 32
    let decls = (0..31)
        .map(|i| format!("struct S{i} {{}}\n"))
        .collect::<String>();
    checked(&format!(
        "actor P {{ {decls} state a = 0 state b = 0 on ping {{}} }}"
    ));
    // one more local struct pushes the same actor past the budget
    let decls = (0..32)
        .map(|i| format!("struct S{i} {{}}\n"))
        .collect::<String>();
    assert_error(
        &format!("actor P {{ {decls} state a = 0 state b = 0 on ping {{}} }}"),
        "T019",
        "actor struct/enum schema count exceeds 32",
    );
    // single-state actors synthesize no extra record, so 32 local structs fit
    checked(&format!("actor P {{ {decls} state a = 0 on ping {{}} }}"));
}

// ---------------------------------------------------------------------------
// Enum constructor expressions
// ---------------------------------------------------------------------------

#[test]
fn path_constructor_requires_unit_variants() {
    checked("enum E { Idle, Pair(int, int) } actor P { state e = E::Idle on ping {} }");
    assert_error(
        "enum E { Idle, Pair(int, int) } actor P { state e = E::Pair on ping {} }",
        "T013",
        "enum variant 'E::Pair' expects 2 argument(s)",
    );
    assert_error(
        "enum E { Idle, Named(x: int) } actor P { state e = E::Named on ping {} }",
        "T013",
        "enum variant 'E::Named' expects 1 field(s)",
    );
    assert_error(
        "enum E { Idle } actor P { state e = E::Bogus on ping {} }",
        "T012",
        "unknown variant 'Bogus' on enum 'E'",
    );
    assert_error(
        "actor P { state e = Missing::Idle on ping {} }",
        "T012",
        "unknown enum 'Missing'",
    );
}

#[test]
fn tuple_constructor_calls_validate_shape_arity_and_types() {
    checked("enum E { Idle, Pair(int, str) } actor P { state e = E::Pair(1, \"x\") on ping {} }");
    assert_error(
        "enum E { Idle } actor P { state e = E::Idle() on ping {} }",
        "T013",
        "unit enum variant 'E::Idle' takes no arguments",
    );
    assert_error(
        "enum E { Pair(int, int) } actor P { state e = E::Pair(1) on ping {} }",
        "T013",
        "enum variant 'E::Pair' expects 2 argument(s), found 1",
    );
    assert_error(
        "enum E { Pair(int) } actor P { state e = E::Pair(1, 2) on ping {} }",
        "T013",
        "enum variant 'E::Pair' expects 1 argument(s), found 2",
    );
    assert_error(
        "enum E { Pair(int, int) } actor P { state e = E::Pair(1, \"x\") on ping {} }",
        "T005",
        "expected int, found str",
    );
    assert_error(
        "enum E { Idle } actor P { state e = E::Bogus(1) on ping {} }",
        "T012",
        "unknown variant 'Bogus' on enum 'E'",
    );
}

#[test]
fn positional_construction_of_named_variants_follows_field_order() {
    checked("enum E { Named(x: int, y: str) } actor P { state e = E::Named(1, \"s\") on ping {} }");
    assert_error(
        "enum E { Named(x: int, y: str) } actor P { state e = E::Named(1) on ping {} }",
        "T013",
        "enum variant 'E::Named' expects 2 argument(s), found 1",
    );
    assert_error(
        "enum E { Named(x: int, y: str) } actor P { state e = E::Named(\"s\", 1) on ping {} }",
        "T005",
        "expected int, found str",
    );
}

#[test]
fn named_constructor_calls_validate_field_sets() {
    checked(
        "enum E { Named(x: int, y: int) } actor P { state e = E::Named(x: 1, y: 2) on ping {} }",
    );
    assert_error(
        "enum E { Named(x: int, y: int) } actor P { state e = E::Named(x: 1, x: 2) on ping {} }",
        "T004",
        "duplicate variant field 'x'",
    );
    assert_error(
        "enum E { Named(x: int, y: int) } actor P { state e = E::Named(x: 1, z: 2) on ping {} }",
        "T019",
        "unknown field 'z' on variant 'E::Named'",
    );
    assert_error(
        "enum E { Named(x: int, y: int) } actor P { state e = E::Named(x: 1) on ping {} }",
        "T019",
        "missing field 'y' in 'E::Named'",
    );
    assert_error(
        "enum E { Named(x: int) } actor P { state e = E::Named(x: \"s\") on ping {} }",
        "T005",
        "expected int, found str",
    );
    // named syntax on a tuple or unit variant is a shape error
    assert_error(
        "enum E { Pair(int) } actor P { state e = E::Pair(x: 1) on ping {} }",
        "T013",
        "enum variant 'E::Pair' does not have named fields",
    );
    assert_error(
        "enum E { Idle } actor P { state e = E::Idle(x: 1) on ping {} }",
        "T013",
        "enum variant 'E::Idle' does not have named fields",
    );
    assert_error(
        "enum E { Idle } actor P { state e = E::Bogus(x: 1) on ping {} }",
        "T012",
        "unknown variant 'Bogus' on enum 'E'",
    );
}

// ---------------------------------------------------------------------------
// Builtin enum constructors
// ---------------------------------------------------------------------------

#[test]
fn exit_reason_constructors_validate_shape_and_types() {
    checked(r#"actor P { state r = ExitReason::Fault("boom") on ping {} }"#);
    checked("actor P { state r = ExitReason::Killed on ping {} }");
    assert_error(
        "actor P { state r = ExitReason::Fault on ping {} }",
        "T013",
        "enum variant 'ExitReason::Fault' expects 1 argument(s)",
    );
    assert_error(
        "actor P { state r = ExitReason::Bogus on ping {} }",
        "T012",
        "unknown variant 'Bogus' on enum 'ExitReason'",
    );
    assert_error(
        "actor P { state r = ExitReason::Fault() on ping {} }",
        "T013",
        "expects 1 argument(s), found 0",
    );
    assert_error(
        r#"actor P { state r = ExitReason::Fault("a", "b") on ping {} }"#,
        "T013",
        "expects 1 argument(s), found 2",
    );
    assert_error(
        "actor P { state r = ExitReason::Fault(1) on ping {} }",
        "T005",
        "expected str, found int",
    );
    assert_error(
        r#"actor P { state r = ExitReason::Normal("x") on ping {} }"#,
        "T013",
        "unit enum variant 'ExitReason::Normal' takes no arguments",
    );
}

#[test]
fn reply_constructors_validate_shape_and_types() {
    checked(
        r#"
        actor P {
          on go -> int {
            let ok = Reply::Ok(5)
            let failed = Reply::Failed(ExitReason::Killed)
            let timeout = Reply::Timeout
            0
          }
        }
        "#,
    );
    assert_error(
        "actor P { on go { let r = Reply::Ok() } }",
        "T013",
        "enum variant 'Reply::Ok' expects 1 argument(s), found 0",
    );
    assert_error(
        "actor P { on go { let r = Reply::Timeout(1) } }",
        "T013",
        "unit enum variant 'Reply::Timeout' takes no arguments",
    );
    assert_error(
        "actor P { on go { let r = Reply::Failed(\"x\") } }",
        "T005",
        "expected ExitReason, found str",
    );
    assert_error(
        "actor P { on go { let r = Reply::Ok } }",
        "T013",
        "enum variant 'Reply::Ok' expects 1 argument(s)",
    );
    assert_error(
        "actor P { on go { let r = Reply::Bogus } }",
        "T012",
        "unknown variant 'Bogus' on enum 'Reply'",
    );
}

// ---------------------------------------------------------------------------
// Enum patterns in match
// ---------------------------------------------------------------------------

#[test]
fn unit_variants_have_no_fields_to_destructure() {
    assert_error(
        "enum E { Idle } actor P { on f(e: E) -> int => match e { E::Idle(x) => x } }",
        "T013",
        "unit enum variant 'E::Idle' has no fields to destructure",
    );
    assert_error(
        "enum E { Idle } actor P { on f(e: E) -> int => match e { E::Idle() => 0 } }",
        "T013",
        "has no fields to destructure",
    );
}

#[test]
fn tuple_patterns_validate_binding_counts_and_types() {
    checked(
        "enum E { Pair(int, str) } actor P { on f(e: E) -> int => match e { E::Pair(n, s) => n + s.len() } }",
    );
    assert_error(
        "enum E { Pair(int, int) } actor P { on f(e: E) -> int => match e { E::Pair(a) => a } }",
        "T013",
        "enum variant 'E::Pair' expects 2 binding(s), found 1",
    );
    assert_error(
        "enum E { Pair(int) } actor P { on f(e: E) -> int => match e { E::Pair(a, b) => a } }",
        "T013",
        "enum variant 'E::Pair' expects 1 binding(s), found 2",
    );
    // sub-patterns are type-checked against the payload types
    assert_error(
        "enum E { Pair(int, int) } actor P { on f(e: E) -> int => match e { E::Pair(true, b) => b } }",
        "T005",
        "expected int, found bool",
    );
}

#[test]
fn named_patterns_validate_field_sets() {
    checked(
        "enum E { N(x: int, y: int) } actor P { on f(e: E) -> int => match e { E::N(x: a, y: b) => a + b } }",
    );
    // positional tuple patterns also destructure named variants in field order
    checked(
        "enum E { N(x: int, y: int) } actor P { on f(e: E) -> int => match e { E::N(a, b) => a + b } }",
    );
    assert_error(
        "enum E { N(x: int, y: int) } actor P { on f(e: E) -> int => match e { E::N(x: a, x: b) => a } }",
        "T004",
        "duplicate pattern field 'x'",
    );
    assert_error(
        "enum E { N(x: int, y: int) } actor P { on f(e: E) -> int => match e { E::N(x: a, z: b) => a } }",
        "T019",
        "unknown field 'z' on variant 'E::N'",
    );
    assert_error(
        "enum E { N(x: int, y: int) } actor P { on f(e: E) -> int => match e { E::N(x: a) => a } }",
        "T019",
        "missing field 'y' in pattern 'E::N'",
    );
    // named pattern syntax on a tuple variant is a shape error
    assert_error(
        "enum E { Pair(int) } actor P { on f(e: E) -> int => match e { E::Pair(x: a) => a } }",
        "T013",
        "pattern shape does not match variant 'E::Pair'",
    );
}

#[test]
fn unknown_enums_and_variants_are_rejected_in_patterns() {
    assert_error(
        "enum E { Idle } actor P { on f(e: E) -> int => match e { E::Bogus => 0 } }",
        "T012",
        "unknown variant 'Bogus' on enum 'E'",
    );
    assert_error(
        "enum E { Idle } actor P { on f(e: E) -> int => match e { Missing::Idle => 0 } }",
        "T012",
        "unknown enum 'Missing'",
    );
    // an enum pattern against a non-enum scrutinee reports a type mismatch
    assert_error(
        "enum E { Idle } actor P { on f(n: int) -> int => match n { E::Idle => 0, _ => 1 } }",
        "T005",
        "expected int, found E",
    );
}

#[test]
fn builtin_enum_patterns_validate_shape_and_binding_counts() {
    // unit variants reject bindings
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) { match res { Reply::Timeout(x) => {}, _ => {} } } }",
        "T013",
        "unit enum variant 'Reply::Timeout' has no fields to destructure",
    );
    assert_error(
        "actor P { on down(dead: pid, reason: ExitReason) { match reason { ExitReason::Normal(x) => {}, _ => {} } } }",
        "T013",
        "unit enum variant 'ExitReason::Normal' has no fields to destructure",
    );
    // payload variants require exactly one binding
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) { match res { Reply::Ok() => {}, _ => {} } } }",
        "T013",
        "enum variant 'Reply::Ok' expects 1 binding(s), found 0",
    );
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) { match res { Reply::Ok(a, b) => {}, _ => {} } } }",
        "T013",
        "enum variant 'Reply::Ok' expects 1 binding(s), found 2",
    );
    assert_error(
        "actor P { on down(dead: pid, reason: ExitReason) { match reason { ExitReason::Fault() => {}, _ => {} } } }",
        "T013",
        "enum variant 'ExitReason::Fault' expects 1 binding(s), found 0",
    );
    // named pattern syntax does not apply to tuple-shaped builtin variants
    assert_error(
        "actor P { on down(dead: pid, reason: ExitReason) { match reason { ExitReason::Fault(msg: m) => {}, _ => {} } } }",
        "T013",
        "pattern shape does not match variant 'ExitReason::Fault'",
    );
    // unknown builtin variants are rejected
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) { match res { Reply::Bogus => {}, _ => {} } } }",
        "T012",
        "unknown variant 'Bogus' on enum 'Reply'",
    );
    assert_error(
        "actor P { on down(dead: pid, reason: ExitReason) { match reason { ExitReason::Bogus => {}, _ => {} } } }",
        "T012",
        "unknown variant 'Bogus' on enum 'ExitReason'",
    );
}

#[test]
fn reply_patterns_require_a_reply_scrutinee() {
    assert_error(
        "actor P { on f(n: int) -> int => match n { Reply::Ok(v) => v, _ => 0 } }",
        "T005",
        "expected Reply<T>, found int",
    );
    // Ok payload bindings carry the inner reply type
    assert_error(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v + "x",
              _ => 0,
            }
          }
        }
        "#,
        "T005",
        "expected int",
    );
}

// ---------------------------------------------------------------------------
// Cross-actor enum sharing and expansion budgets
// ---------------------------------------------------------------------------

#[test]
fn cross_actor_message_enums_must_be_shared_or_shape_identical() {
    checked(
        r#"
        enum Shared { A(int), B }
        actor W {
          on take(v: Shared) {}
        }
        actor P {
          on start {
            let w = spawn(W)
            w ! take(Shared::A(1))
          }
        }
        "#,
    );
    // identically shaped actor-local enums may cross like structs do
    checked(
        r#"
        actor W {
          enum Local { A(int) }
          on take(v: Local) {}
        }
        actor P {
          enum Local { A(int) }
          on start {
            let w = spawn(W)
            w ! take(Local::A(1))
          }
        }
        "#,
    );
    // differently shaped local enums are rejected
    assert_error(
        r#"
        actor W {
          enum Local { A(int) }
          on take(v: Local) {}
        }
        actor P {
          enum Local { A(int, int) }
          on start {
            let w = spawn(W)
            w ! take(Local::A(1, 2))
          }
        }
        "#,
        "T019",
        "shared top-level enum",
    );
}

#[test]
fn non_int_lists_nested_in_structs_or_enums_cannot_cross_message_boundaries() {
    assert_error(
        "struct Inner { xs: [str] } actor P { on take(v: Inner) {} }",
        "T011",
        "only [int] lists can cross actor message boundaries",
    );
    assert_error(
        "enum E { Wrap([bool]) } actor P { on take(v: E) {} }",
        "T011",
        "only [int] lists can cross actor message boundaries",
    );
    // [int] nested in structs and enums stays legal
    checked(
        "struct Inner { xs: [int] } enum E { Wrap([int]) } actor P { on take(v: Inner) {} on send_it(e: E) {} }",
    );
}
