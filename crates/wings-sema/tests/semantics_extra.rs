use wings_sema::{Analysis, SymbolKind, Type, analyze};

fn checked(text: &str) -> Analysis {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn handler(body: &str) -> String {
    format!("actor P {{ state count = 0; on get(value: int) -> int {{ {body} }} }}")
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

fn assert_clean(text: &str) {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics for {text}: {:?}",
        analysis.diagnostics
    );
}

// ---------------------------------------------------------------------------
// Literals, arithmetic and comparison operators
// ---------------------------------------------------------------------------

#[test]
fn integer_arithmetic_produces_int_and_comparisons_produce_bool() {
    checked(&handler(
        "let a = 1 + 2 - 3 * 4 / 5 % 6; let b = -a; let c = a < b; let d = a <= b; let e = a > b; let f = a >= b; if c && d || e == f { 1 } else { 0 }",
    ));
    assert_error(&handler("1 + \"a\""), "T005", "expected int");
    assert_error(&handler("\"a\" - \"b\""), "T005", "expected int");
    assert_error(&handler("1 < true"), "T005", "expected int");
    assert_error(&handler("true <= 1"), "T005", "expected int");
    assert_error(&handler("1 > \"x\""), "T005", "expected int");
    assert_error(&handler("-\"text\""), "T005", "expected int");
    assert_error(&handler("!\"text\""), "T005", "expected bool");
}

#[test]
fn equality_requires_matching_scalar_types() {
    checked(&handler("if 1 == 2 && 3 != 4 { 1 } else { 0 }"));
    checked(&handler(
        "if true == false || true != false { 1 } else { 0 }",
    ));
    checked(&handler("if \"a\" == \"b\" { 1 } else { 0 }"));
    assert_error(
        &handler("1 == true"),
        "T005",
        "cannot compare int with bool",
    );
    assert_error(
        &handler("true == 1"),
        "T005",
        "cannot compare bool with int",
    );
    assert_error(
        &handler("\"a\" != 1"),
        "T005",
        "cannot compare str with int",
    );
    assert_error(&handler("() == ()"), "T005", "expected int, found bool");
}

#[test]
fn unit_values_and_literals_typecheck() {
    checked(&handler("let u = (); u; value"));
    let analysis = checked("actor P { state u = (); on read {} }");
    let state = analysis
        .symbols
        .iter()
        .find(|s| s.kind == SymbolKind::State)
        .unwrap();
    assert_eq!(state.ty, Type::Unit);
}

// ---------------------------------------------------------------------------
// If / else typing
// ---------------------------------------------------------------------------

#[test]
fn if_expressions_require_bool_conditions_and_matching_branches() {
    checked(&handler(
        "if value > 0 { 1 } else if value == 0 { 0 } else { 2 }",
    ));
    checked(&handler("if true { count = 1 }; value"));
    assert_error(
        &handler("if 1 { count = 1 }; value"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("if \"x\" { count = 1 }; value"),
        "T005",
        "expected bool",
    );
    // Branch type mismatch
    assert_error(
        &handler("if true { 1 } else { \"x\" }"),
        "T005",
        "expected int",
    );
    // An if without else must produce unit in the then-branch
    assert_error(&handler("if true { 1 }; value"), "T005", "expected ()");
    // Mismatched scalar kinds
    assert_error(
        &handler("if true { true } else { 0 }"),
        "T005",
        "expected bool",
    );
}

#[test]
fn if_branches_unify_null_with_pid() {
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on pick(flag: bool) -> pid? {
            if flag { null } else { self }
          }
        }
        "#,
    );
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on pick(flag: bool) -> pid? {
            if flag { self } else { null }
          }
        }
        "#,
    );
    // A bare pid and a typed pid do not unify through if
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          on pick(flag: bool) -> int {
            let both = if flag { spawn(W) } else { self }
            0
          }
        }
        "#,
        "T005",
        "expected pid<W>",
    );
}

// ---------------------------------------------------------------------------
// While and for loops
// ---------------------------------------------------------------------------

#[test]
fn while_loops_require_bool_conditions_and_unit_bodies() {
    checked(&handler("while count < 10 { count += 1 }; count"));
    checked(&handler(
        "let mut_done = false; while !mut_done { mut_done = true }; count",
    ));
    assert_error(
        &handler("while 1 { count += 1 }; count"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("while count < 3 { count += 1; 7 }; count"),
        "T005",
        "expected ()",
    );
}

#[test]
fn for_range_loops_type_bounds_and_bind_int_variables() {
    checked(&handler(
        "for i in 0..10 { count += i }; for j in 0..=3 { count += j }; for _ in 0..2 { count += 1 }; count",
    ));
    assert_error(
        &handler("for i in true..10 { count += i }; count"),
        "T005",
        "expected int",
    );
    assert_error(
        &handler("for i in 0..\"x\" { count += i }; count"),
        "T005",
        "expected int",
    );
    // Loop body must be unit
    assert_error(
        &handler("for i in 0..2 { i }; count"),
        "T005",
        "expected ()",
    );
    // The loop variable is an int inside the body
    assert_error(
        &handler("for i in 0..2 { let s: str = i }; count"),
        "T005",
        "expected str",
    );
    // Loop variable does not leak outside the body
    assert_error(
        &handler("for i in 0..2 { count += i }; i"),
        "T006",
        "unknown name 'i'",
    );
}

#[test]
fn for_list_loops_require_int_lists_and_bind_int_elements() {
    checked(&handler(
        "for x in [1, 2, 3] { count += x }; for _ in [4] { count += 1 }; count",
    ));
    assert_error(
        &handler("for x in 5 { count += x }; count"),
        "T005",
        "expects a list '[T]'",
    );
    assert_error(
        &handler("for x in \"abc\" { count += x }; count"),
        "T005",
        "expects a list '[T]'",
    );
    assert_error(
        &handler("for x in [1] { let b: bool = x }; count"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("for x in [1] { count += x }; x"),
        "T006",
        "unknown name 'x'",
    );
}

#[test]
fn loop_variable_names_must_be_snake_case() {
    assert_error(
        &handler("for Bad in 0..2 { count += 1 }; count"),
        "T020",
        "snake_case",
    );
    assert_error(
        &handler("for Bad in [1] { count += 1 }; count"),
        "T020",
        "snake_case",
    );
    checked(&handler(
        "for good_name in 0..2 { count += good_name }; count",
    ));
}

// ---------------------------------------------------------------------------
// Match expressions
// ---------------------------------------------------------------------------

#[test]
fn match_scrutinee_types_are_restricted() {
    // bytes is not a supported scrutinee
    assert_error(
        "actor P { state data = b\"a\"; on f -> int => match data { _ => 0 } }",
        "T005",
        "match supports",
    );
    // structs are not supported scrutinees
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> int => match a { _ => 0 } }",
        "T005",
        "match supports",
    );
    // unit is not supported
    assert_error(
        "actor P { on f -> int => match () { _ => 0 } }",
        "T005",
        "match supports",
    );
    // str scrutinee with literal arms plus wildcard is fine
    checked(r#"actor P { on f(s: str) -> int => match s { "a" => 1, "b" => 2, _ => 0 } }"#);
}

#[test]
fn match_pattern_types_must_match_the_scrutinee() {
    assert_error(
        "actor P { on f(n: int) -> int => match n { \"a\" => 1, _ => 0 } }",
        "T005",
        "expected int, found str",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { true => 1, _ => 0 } }",
        "T005",
        "expected int, found bool",
    );
    assert_error(
        "actor P { on f(s: str) -> int => match s { 1 => 1, _ => 0 } }",
        "T005",
        "expected str, found int",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { [] => 1, _ => 0 } }",
        "T005",
        "expected list '[T]', found int",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { [h, ..t] => h, _ => 0 } }",
        "T005",
        "expected list '[T]', found int",
    );
}

#[test]
fn match_null_patterns_require_pid_scrutinees() {
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on probe -> int {
            match parent {
              null => 0,
              _ => 1,
            }
          }
        }
        "#,
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { null => 0, _ => 1 } }",
        "T005",
        "expected optional type 'T?' for 'null' pattern",
    );
}

#[test]
fn match_arms_must_agree_on_result_type() {
    assert_error(
        "actor P { on f(n: int) -> int => match n { 0 => 1, _ => \"x\" } }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { on f(b: bool) -> int => match b { true => true, false => false } }",
        "T005",
        "expected int",
    );
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h } }");
}

#[test]
fn match_cons_bindings_are_typed_and_scoped() {
    checked(
        r#"
        actor P {
          state total = 0
          on sum(xs: [int]) -> int {
            match xs {
              [] => 0,
              [head, ..tail] => head + tail.len(),
            }
          }
        }
        "#
        .replace(".len()", ".head()")
        .as_str(),
    );
    // head is an int, tail is an [int]
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h + t } }",
        "T005",
        "expected int",
    );
    // tail bindings support list methods
    checked(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => if t.is_empty() { h } else { h + t.head() } } }",
    );
    // duplicate binding names in one pattern are rejected
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [x, ..x] => x } }",
        "T004",
        "duplicate pattern binding",
    );
    // pattern bindings must be snake_case
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [Head, ..t] => 1 } }",
        "T020",
        "snake_case",
    );
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..Tail] => 1 } }",
        "T020",
        "snake_case",
    );
    // wildcard bindings are accepted
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [_, .._] => 1 } }");
}

#[test]
fn match_exhaustiveness_and_reachability() {
    // bool with both arms is exhaustive without a wildcard
    checked("actor P { on f(b: bool) -> int => match b { true => 1, false => 0 } }");
    // list with [] and cons is exhaustive without a wildcard
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h } }");
    // bool missing one side
    assert_error(
        "actor P { on f(b: bool) -> int => match b { false => 0 } }",
        "T005",
        "non-exhaustive",
    );
    // list missing the cons case
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [h, ..t] => h } }",
        "T005",
        "non-exhaustive",
    );
    // string literals never suffice
    assert_error(
        r#"actor P { on f(s: str) -> int => match s { "a" => 1 } }"#,
        "T005",
        "non-exhaustive",
    );
    // pid? requires a wildcard or binding arm even with a null arm
    assert_error(
        "actor P { state p: pid? = null; on f -> int => match p { null => 0 } }",
        "T005",
        "non-exhaustive",
    );
    // arms after a wildcard are unreachable
    assert_error(
        "actor P { on f(b: bool) -> int => match b { _ => 0, true => 1 } }",
        "T005",
        "unreachable",
    );
}

#[test]
fn match_rejects_repeated_cases_and_arms_after_full_coverage() {
    for (ty, arms) in [
        ("int", "1_000 => 1, 1s => 2, _ => 0"),
        ("str", r#""hi" => 1, "hi" => 2, _ => 0"#),
        ("pid?", "null => 1, null => 2, _ => 0"),
        ("bool", "true => 1, true => 2, false => 0"),
        ("bool", "false => 0, true => 1, _ => 2"),
        ("[int]", "[] => 0, [] => 1, [_, .._] => 2"),
        ("[int]", "[head, ..tail] => head, [_, .._] => 0, [] => 0"),
        ("[int]", "[] => 0, [_, .._] => 1, _ => 2"),
    ] {
        assert_error(
            &format!("actor P {{ on f(value: {ty}) -> int => match value {{ {arms} }} }}"),
            "T005",
            "unreachable match arm",
        );
    }
}

// ---------------------------------------------------------------------------
// Let bindings and scoping
// ---------------------------------------------------------------------------

#[test]
fn let_bindings_infer_types_and_enforce_annotations() {
    checked(&handler(
        "let x: int = 1; let y: str = \"a\"; let z: bool = true; x",
    ));
    checked(&handler("let x = 1; let y = x + 1; y"));
    assert_error(&handler("let x: int = true; x"), "T005", "expected int");
    assert_error(&handler("let x: bool = 1; x"), "T005", "expected bool");
    assert_error(&handler("let x: str = 1; x"), "T005", "expected str");
    // null cannot be inferred without an annotation
    assert_error(
        &handler("let x = null; x"),
        "T002",
        "cannot infer optional type",
    );
    checked(&handler("let x: pid? = null; value"));
}

#[test]
fn let_underscore_bindings_are_discarded_without_binding() {
    checked(&handler("let _ = 1; let _ = \"x\"; value"));
    // `_` does not introduce a usable binding
    assert_error(&handler("let _ = 1; _"), "T006", "unknown name");
}

#[test]
fn let_scopes_are_sequential_and_block_confined() {
    // Later lets can shadow nothing but sequential visibility holds
    checked(&handler("let x = 1; let y = x + 1; y"));
    // bindings inside if branches do not leak out
    assert_error(
        &handler("if true { let inner = 1 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
    // bindings inside while bodies do not leak out
    assert_error(
        &handler("while count < 1 { let inner = 1; count += 1 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
    // bindings inside match arms do not leak out
    assert_error(
        &handler("let r = match true { true => { let inner = 1; inner }, false => 0 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
}

#[test]
fn local_names_must_be_snake_case() {
    assert_error(&handler("let Bad = 1; Bad"), "T020", "snake_case");
    assert_error(&handler("let badName = 1; badName"), "T020", "snake_case");
    checked(&handler("let good_name = 1; good_name"));
}

// ---------------------------------------------------------------------------
// Assignment rules
// ---------------------------------------------------------------------------

#[test]
fn compound_assignments_require_matching_types() {
    checked(&handler(
        "count += 1; count -= 1; count *= 2; count /= 2; count %= 2; count",
    ));
    // -= and friends require int targets
    assert_error(
        "actor P { state s = \"\"; on f { s -= 1 } }",
        "T005",
        "expected int",
    );
    // += works for strings too
    checked("actor P { state s = \"a\"; on f { s += \"b\" } }");
    // += rejects other types
    assert_error(
        "actor P { state b = true; on f { b += true } }",
        "T005",
        "'+=' requires int or str",
    );
    assert_error(
        "actor P { state xs = [1]; on f { xs += 1 } }",
        "T005",
        "'+=' requires int or str",
    );
    // compound values must be ints for arithmetic operators
    assert_error(
        "actor P { state n = 0; on f { n *= \"x\" } }",
        "T005",
        "expected int",
    );
}

#[test]
fn assignments_check_value_types_and_targets() {
    assert_error(
        "actor P { state n = 0; on f { n = \"x\" } }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { state n = 0; on f { n = true } }",
        "T005",
        "expected int",
    );
    // cannot assign to unknown names
    assert_error(
        "actor P { state n = 0; on f { missing = 1 } }",
        "T006",
        "unknown name 'missing'",
    );
    // cannot assign to struct fields of non-struct state
    assert_error(
        "actor P { state n = 0; on f { n.x = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
    // unknown struct fields are rejected
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f { a.y = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
    // deep chains into scalar fields are rejected
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f { a.x.y = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
}

// ---------------------------------------------------------------------------
// State declarations
// ---------------------------------------------------------------------------

#[test]
fn state_initializers_cannot_reference_later_states_or_themselves() {
    // states are visible to later state initializers
    checked("actor P { state a = 1; state b = a + 1; on read -> int => b }");
    // but not earlier ones
    assert_error(
        "actor P { state a = b + 1; state b = 1; on read -> int => a }",
        "T006",
        "unknown name 'b'",
    );
    // and not themselves
    assert_error(
        "actor P { state a = a + 1; on read -> int => a }",
        "T006",
        "unknown name 'a'",
    );
    // handler parameters are not visible in state initializers
    assert_error(
        "actor P { state a = value; on get(value: int) {} }",
        "T006",
        "unknown name 'value'",
    );
}

#[test]
fn state_type_annotations_are_enforced() {
    checked(
        "actor P { state a: int = 1; state b: str = \"x\"; state c: [int] = [1]; on read -> int => a }",
    );
    assert_error("actor P { state a: int = true }", "T005", "expected int");
    assert_error("actor P { state a: str = 1 }", "T005", "expected str");
    assert_error("actor P { state a: bool = \"x\" }", "T005", "expected bool");
    // unknown annotations produce resolution errors
    assert_error(
        "actor P { state a: missing = 1 }",
        "T002",
        "unknown type 'missing'",
    );
}

#[test]
fn state_cannot_store_req_capabilities() {
    assert_error(
        "actor P { state id: req = null; on ping {} }",
        "T018",
        "req capabilities cannot be stored in actor state",
    );
    // req bindings also cannot flow into state through assignments
    assert_error(
        r#"
        actor P {
          state saved = 0
          on read -> int => 1
          on reply done(id: req, status: int, value: int) {
            saved = id
          }
        }
        "#,
        "T005",
        "expected int, found req",
    );
}

// ---------------------------------------------------------------------------
// Method calls
// ---------------------------------------------------------------------------

#[test]
fn int_and_bool_methods() {
    checked(&handler(
        "let s = count.to_str(); let t = true.to_str(); s.len() + t.len()",
    ));
    assert_error(&handler("count.to_str(1)"), "T013", "expects 0 argument");
    assert_error(
        &handler("(1).missing()"),
        "T012",
        "unknown method 'missing'",
    );
    assert_error(&handler("true.len()"), "T012", "unknown method 'len'");
}

#[test]
fn str_methods_are_strictly_typed() {
    checked(
        r#"actor P {
          state text = "hello"
          on probe -> int {
            let n = text.len()
            let empty = text.is_empty()
            let ch = text.at(0)
            let sub = text.slice(1, 2)
            let bytes = text.bytes()
            n + ch + sub.len() + bytes.len()
          }
        }"#,
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.at("x") }"#,
        "T005",
        "expected int",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> str => t.slice(0) }"#,
        "T013",
        "expects 2 argument",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> str => t.slice(0, true) }"#,
        "T005",
        "expected int",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.len(1) }"#,
        "T013",
        "expects 0 argument",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.unknown() }"#,
        "T012",
        "unknown method 'unknown'",
    );
}

#[test]
fn int_list_methods_are_strictly_typed() {
    checked(&handler(
        "let xs = [1, 2]; let h = xs.head(); let t = xs.tail(); let e = xs.is_empty(); let p = xs.push(3); h + p.head()",
    ));
    assert_error(&handler("[1].push(\"x\")"), "T005", "expected int");
    assert_error(&handler("[1].push(1, 2)"), "T013", "expects 1 argument");
    assert_error(&handler("[1].head(1)"), "T013", "expects 0 argument");
    assert_error(&handler("[1].len()"), "T012", "unknown method 'len'");
    assert_error(&handler("[1].at(0)"), "T012", "unknown method 'at'");
}

#[test]
fn methods_on_unknown_receivers_do_not_cascade_errors() {
    // an unknown receiver suppresses method errors but still reports the name error
    let analysis = analyze(&handler("missing_name.len()"));
    assert!(
        analysis.diagnostics.iter().any(|d| d.code == "T006"),
        "{:?}",
        analysis.diagnostics
    );
    assert!(
        !analysis.diagnostics.iter().any(|d| d.code == "T012"),
        "{:?}",
        analysis.diagnostics
    );
}

// ---------------------------------------------------------------------------
// Static calls
// ---------------------------------------------------------------------------

#[test]
fn static_calls_validate_namespace_and_arity() {
    checked(&handler("let data = bytes::fill(4, 0); data.len()"));
    assert_error(&handler("bytes::fill(4)"), "T013", "expects 2 arguments");
    assert_error(
        &handler("bytes::fill(1, 2, 3)"),
        "T013",
        "expects 2 arguments",
    );
    assert_error(&handler("bytes::fill(\"x\", 0)"), "T005", "expected int");
    assert_error(&handler("bytes::fill(4, true)"), "T005", "expected int");
    assert_error(
        &handler("str::fill(4, 0)"),
        "T012",
        "unknown static function 'str::fill'",
    );
    assert_error(
        &handler("bytes::empty()"),
        "T012",
        "unknown static function 'bytes::empty'",
    );
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

#[test]
fn list_literals_and_spread_tails_require_ints() {
    checked(&handler(
        "let xs = [1, 2, 3]; let ys = [0, ..xs]; ys.head()",
    ));
    checked(&handler(
        "let empty: [int] = []; if empty.is_empty() { 1 } else { 0 }",
    ));
    checked(&handler("let xs = [1]; let ys = [..xs]; ys.head()"));
    checked(&handler(
        "let bs = [true, false]; if bs.head() { 1 } else { 0 }",
    ));
    assert_error(&handler("[1, \"x\"]"), "T005", "expected int");
    assert_error(
        &handler("let bad = [..1]; value"),
        "T002",
        "list tail must be a list, found int",
    );
    assert_error(
        &handler("let bad = [1, ..[true]]; value"),
        "T005",
        "expected int, found bool",
    );
    // generic list states are supported, while cross-actor handler boundaries restrict to [int]
    checked("actor P { state xs: [str] = [] }");
    checked("actor P { state xs: [bool] = [] }");
    assert_error(
        "actor P { on echo(xs: [str]) {} }",
        "T011",
        "only [int] lists can cross actor message boundaries",
    );
    assert_error(
        "actor P { on items -> [str] => [] }",
        "T011",
        "only [int] lists can cross actor message boundaries",
    );
    assert_error(
        "actor P { on f { let xs = [] } }",
        "T002",
        "cannot infer list element type from '[]'",
    );
}

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[test]
fn struct_spread_bases_must_match_and_relax_missing_fields() {
    checked(
        r#"
        actor P {
          struct A { x: int, y: int }
          state a = A { x: 1, y: 2 }
          on bump -> int {
            let b = A { x: 9, ..a }
            let c = A { ..a }
            b.x + c.y
          }
        }
        "#,
    );
    // spread base of the wrong struct type is rejected
    assert_error(
        "actor P { struct A { x: int } struct B { x: int } state a = A { x: 1 }; on f -> A => A { ..B { x: 1 } } }",
        "T005",
        "expected A",
    );
    // spread base of a scalar type is rejected
    assert_error(
        "actor P { struct A { x: int } on f -> A => A { ..1 } }",
        "T005",
        "expected A",
    );
    // unknown fields in literals are rejected even with a spread base
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> A => A { z: 1, ..a } }",
        "T019",
        "unknown field 'z'",
    );
    // field value types are checked under a spread
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> A => A { x: true, ..a } }",
        "T005",
        "expected int",
    );
}

#[test]
fn struct_positional_calls_validate_arity_and_types() {
    checked("actor P { struct A { x: int, y: str } state a = A(1, \"s\"); on read -> int => a.x }");
    assert_error(
        "actor P { struct A { x: int, y: str } on f -> A => A(1) }",
        "T013",
        "expects 2 field(s), found 1",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> A => A(1, 2) }",
        "T013",
        "expects 1 field(s), found 2",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> A => A(true) }",
        "T005",
        "expected int",
    );
}

#[test]
fn struct_declarations_enforce_field_rules() {
    // exactly 8 fields are accepted
    checked(
        "actor P { struct A { a: int, b: int, c: int, d: int, e: int, f: int, g: int, h: int } on read -> int => 0 }",
    );
    // duplicate struct fields
    assert_error(
        "actor P { struct A { x: int, x: int } on read -> int => 0 }",
        "T004",
        "duplicate struct field",
    );
    // struct field names must be snake_case
    assert_error(
        "actor P { struct A { BadField: int } on read -> int => 0 }",
        "T020",
        "snake_case",
    );
    // req cannot be stored in struct fields
    assert_error(
        "actor P { struct A { id: req } on read -> int => 0 }",
        "T019",
        "request capabilities",
    );
    // struct fields resolve types
    assert_error(
        "actor P { struct A { x: missing } on read -> int => 0 }",
        "T002",
        "unknown type 'missing'",
    );
}

#[test]
fn struct_names_collide_with_actors_and_reserved_names() {
    assert_error(
        "struct P { x: int } actor P { on ping {} }",
        "T004",
        "duplicate or reserved struct name",
    );
    // reserved builtin names are rejected as struct names
    assert_error(
        "struct int { x: int }",
        "T004",
        "duplicate or reserved struct name 'int'",
    );
    // PascalCase struct names are fine even when they differ from builtins only by case
    checked("struct Gc { x: int }");
    // a top-level struct duplicating another top-level struct
    assert_error(
        "struct A { x: int } struct A { y: int }",
        "T004",
        "duplicate or reserved struct name 'A'",
    );
}

#[test]
fn structs_can_be_shared_at_top_level_or_local_to_actors() {
    checked(
        r#"
        struct Shared { x: int }
        actor A {
          on take(v: Shared) {}
        }
        actor B {
          struct Local { y: int }
          state l = Local { y: 1 }
          on start {
            let a = spawn(A)
            a ! take(Shared { x: l.y })
          }
        }
        "#,
    );
    // actor-local structs are not visible in other actors
    assert_error(
        r#"
        actor A {
          struct Local { x: int }
          on take(v: Local) {}
        }
        actor B {
          state l = Local { x: 1 }
        }
        "#,
        "T002",
        "unknown struct 'Local'",
    );
}

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

#[test]
fn functions_validate_return_types_and_arguments() {
    checked(
        r#"
        actor P {
          fn add(a: int, b: int) -> int => a + b
          fn nop() {}
          on run -> int {
            nop()
            add(1, 2)
          }
        }
        "#,
    );
    assert_error(
        "actor P { fn f() -> int => true on ping {} }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f() } }",
        "T013",
        "expects 1 argument(s), found 0",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f(1, 2) } }",
        "T013",
        "expects 1 argument(s), found 2",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f(\"s\") } }",
        "T005",
        "expected int",
    );
    // functions without a declared return type return unit
    assert_error("actor P { fn f() { 1 } on ping {} }", "T005", "expected ()");
    checked("actor P { fn f() { let x = 1 } on ping { f() } }");
}

#[test]
fn function_names_cannot_be_reserved_or_duplicated() {
    // reserved names that parse as identifiers are rejected by the checker
    for reserved in ["gc", "fail", "send_after", "hostcall"] {
        assert_error(
            &format!("actor P {{ fn {reserved}() {{}} on ping {{}} }}"),
            "T004",
            "duplicate or reserved function name",
        );
    }
    assert_error(
        "actor P { fn f() {} fn f() {} on ping {} }",
        "T004",
        "duplicate or reserved function name 'f'",
    );
    assert_error(
        "actor P { fn myFunc() {} on ping {} }",
        "T020",
        "snake_case",
    );
}

#[test]
fn builtin_and_contextual_names_only_apply_in_their_own_positions() {
    checked(
        r#"
        actor P {
          state int = 1
          state fail = 2
          state reply = 3
          fn bool(value: int) -> bool => value == 1
          fn monitor() -> int => 4
          on reply -> int => reply + monitor()
          on test -> int {
            let gc = 2
            gc();
            if bool(int) { fail + gc } else { fail("test"); 0 }
          }
          on request(timeout: int, then: int) {
            self.ask(reply, timeout: timeout + then, then: done);
          }
          on reply done(_: req, _: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn unknown_and_non_callable_callees_are_rejected() {
    assert_error(
        &handler("missing_fn(1)"),
        "T012",
        "unknown function 'missing_fn'",
    );
    // locals are not callable
    assert_error(&handler("let f = 1; f(2)"), "T012", "not callable");
    // states are not callable
    assert_error(
        "actor P { state f = 1; on ping { let x = f(2) } }",
        "T012",
        "not callable",
    );
    // parameters are not callable
    assert_error(
        "actor P { on ping(f: int) { let x = f(2) } }",
        "T012",
        "not callable",
    );
}

#[test]
fn functions_cannot_access_state_or_effects_but_can_call_functions() {
    // state bindings are not in scope inside fn bodies
    assert_error(
        "actor P { state n = 0; fn f() -> int => n on ping {} }",
        "T006",
        "unknown name 'n'",
    );
    // sibling fn calls are fine, including forward references
    checked(
        r#"
        actor P {
          fn forward(x: int) -> int => helper(x) + 1
          fn helper(x: int) -> int => x * 2
          on run -> int => forward(3)
        }
        "#,
    );
    // gc() is allowed inside fn bodies
    checked("actor P { fn f() { gc() } on ping { f() } }");
    // gc takes no arguments
    assert_error(&handler("gc(1); value"), "T013", "gc() takes no arguments");
}

#[test]
fn deep_function_call_chains_are_bounded() {
    // a chain of 32 nested calls is accepted
    let depth_ok = {
        let mut src = String::from("actor P {\n");
        for i in 0..32 {
            if i == 31 {
                src.push_str(&format!("fn f{i}() -> int => 0\n"));
            } else {
                src.push_str(&format!("fn f{i}() -> int => f{}()\n", i + 1));
            }
        }
        src.push_str("on run -> int => f0()\n}");
        src
    };
    checked(&depth_ok);

    // a chain of 33 nested calls exceeds the bound
    let depth_too_deep = {
        let mut src = String::from("actor P {\n");
        for i in 0..33 {
            if i == 32 {
                src.push_str(&format!("fn f{i}() -> int => 0\n"));
            } else {
                src.push_str(&format!("fn f{i}() -> int => f{}()\n", i + 1));
            }
        }
        src.push_str("on run -> int => f0()\n}");
        src
    };
    assert_error(&depth_too_deep, "T017", "exceeds 32");
}

#[test]
fn deep_chains_ending_in_recursion_are_still_bounded() {
    // 33-deep chain whose leaf is self-recursive: recursion must not
    // contaminate the acyclic prefix out of the depth check
    let contaminated = {
        let mut src = String::from(
            "actor P {
",
        );
        for i in 0..32 {
            src.push_str(&format!("fn f{i}(n: int) -> int => f{}(n)\n", i + 1));
        }
        src.push_str(
            "fn f32(n: int) -> int => if n == 0 { 0 } else { f32(n - 1) }
",
        );
        src.push_str(
            "on run -> int => f0(0)
}",
        );
        src
    };
    assert_error(&contaminated, "T017", "exceeds 32");

    // the same leaf at depth 32 stays inside the bound
    let within_bound = {
        let mut src = String::from(
            "actor P {
",
        );
        for i in 0..31 {
            src.push_str(&format!("fn f{i}(n: int) -> int => f{}(n)\n", i + 1));
        }
        src.push_str(
            "fn f31(n: int) -> int => if n == 0 { 0 } else { f31(n - 1) }
",
        );
        src.push_str(
            "on run -> int => f0(0)
}",
        );
        src
    };
    checked(&within_bound);
}

#[test]
fn recursive_functions_do_not_trigger_depth_errors() {
    // direct recursion is allowed (the cycle is excluded from depth accounting)
    checked(
        "actor P { fn loop_it(n: int) -> int => if n == 0 { 0 } else { loop_it(n - 1) } on ping {} }",
    );
    // mutual recursion across three functions
    checked(
        r#"
        actor P {
          fn a(n: int) -> int => if n == 0 { 0 } else { b(n - 1) }
          fn b(n: int) -> int => if n == 0 { 0 } else { c(n - 1) }
          fn c(n: int) -> int => if n == 0 { 0 } else { a(n - 1) }
          on ping {}
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Handler signatures
// ---------------------------------------------------------------------------

#[test]
fn one_way_handlers_must_return_unit() {
    checked("actor P { state n = 0; on inc(v: int) { n += v } }");
    checked("actor P { on inc(v: int) {} }");
    checked("actor P { on inc(v: int) => () }");
    assert_error("actor P { on inc(v: int) { v } }", "T005", "expected ()");
    assert_error("actor P { on inc(v: int) => v }", "T005", "expected ()");
}

#[test]
fn reply_handlers_must_return_the_declared_type() {
    checked("actor P { on read -> int => 1 }");
    checked("actor P { on read -> int { 1 } }");
    checked("actor P { on read -> str => \"x\" }");
    checked("actor P { on read -> () {} }");
    assert_error("actor P { on read -> int => true }", "T005", "expected int");
    assert_error("actor P { on read -> int {} }", "T005", "expected int");
    assert_error(
        "actor P { on read -> bool => \"x\" }",
        "T005",
        "expected bool",
    );
    // unit reply handlers accept empty bodies
    assert_error("actor P { on read -> str {} }", "T005", "expected str");
}

#[test]
fn on_reply_signatures_are_strictly_validated() {
    // wrong parameter count
    assert_error(
        "actor P { on reply done(id: req, status: int) {} }",
        "T018",
        "'on reply' requires",
    );
    assert_error(
        "actor P { on reply done(id: req, status: int, value: int, extra: int) {} }",
        "T018",
        "'on reply' requires",
    );
    // wrong parameter types
    assert_error(
        "actor P { on reply done(id: int, status: int, value: int) {} }",
        "T018",
        "'on reply' requires",
    );
    assert_error(
        "actor P { on reply done(id: req, status: str, value: int) {} }",
        "T018",
        "'on reply' requires",
    );
    // on reply handlers cannot declare a reply type
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) -> int => 1 }",
        "T018",
        "cannot return a reply value",
    );
    // valid variations of the payload type
    for payload in ["int", "bool", "()", "[int]", "bytes", "str", "pid"] {
        checked(&format!(
            "actor P {{ on reply done(id: req, res: Reply<{payload}>) {{}} }}"
        ));
    }
}

#[test]
fn handler_parameter_limits_are_enforced() {
    // 64 parameters are accepted
    let params = (0..64)
        .map(|i| format!("p{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    checked(&format!("actor P {{ on big({params}) {{}} }}"));
    // 65 parameters exceed the limit
    let params = (0..65)
        .map(|i| format!("p{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    assert_error(
        &format!("actor P {{ on big({params}) {{}} }}"),
        "T016",
        "exceeds 64 parameters",
    );
}

#[test]
fn message_struct_expansion_is_bounded() {
    // Inner has 8 int fields (10 nodes per use including the struct node); Outer
    // with 7 Inner fields expands to exactly 64 nodes, which is accepted
    let fields_inner = (0..8)
        .map(|i| format!("f{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let inner = format!("struct Inner {{ {fields_inner} }}");
    let outer7 = format!(
        "struct Outer {{ {} }}",
        (0..7)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let outer8 = format!(
        "struct Outer8 {{ {} }}",
        (0..8)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    checked(&format!(
        "{inner} {outer7} actor P {{ on take(v: Outer) {{}} }}"
    ));
    // adding one more int parameter pushes the cumulative expansion past 64
    assert_error(
        &format!("{inner} {outer7} actor P {{ on take(v: Outer, extra: int) {{}} }}"),
        "T016",
        "exceeds 64 total nodes",
    );
    // oversized struct reply types are rejected
    assert_error(
        &format!("{inner} {outer8} actor P {{ on read -> Outer8 {{ }} }}"),
        "T011",
        "struct reply expansion exceeds 64 total nodes",
    );
    // oversized struct completion payloads are rejected
    assert_error(
        &format!("{inner} {outer8} actor P {{ on reply done(id: req, v: Reply<Outer8>) {{}} }}"),
        "T011",
        "struct completion expansion exceeds 64 total nodes",
    );
}

// ---------------------------------------------------------------------------
// Effects restricted to handlers
// ---------------------------------------------------------------------------

#[test]
fn self_pid_is_only_available_in_handlers() {
    assert_error(
        "actor P { state me = self; on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn me() -> pid => self on ping {} }",
        "T018",
        "only supported in handlers",
    );
    checked("actor P { state n = 0; on ping -> pid => self }");
}

#[test]
fn spawn_send_ask_monitor_and_send_after_are_handler_only() {
    // state initializers cannot run effects
    assert_error(
        "actor P { state child: pid = spawn(); on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { state x: () = send_after(10, ping); on ping {} }",
        "T018",
        "only supported in handlers",
    );
    // functions cannot run effects either
    assert_error(
        "actor P { fn f() { spawn() } on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() { let id = self.ask(read, timeout: 1, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() { self.monitor(down) } on down(dead: pid, reason: ExitReason) {} on ping {} }",
        "T018",
        "only supported in handlers",
    );
    // positive: all effects inside a handler
    checked(
        r#"
        actor P {
          on start {
            let child = spawn()
            child ! ping
            send_after(10, ping)
            child.monitor(down)
            let id = self.ask(read, timeout: 100, then: done)
          }
          on ping {}
          on read -> int => 1
          on down(dead: pid, reason: ExitReason) {}
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn cancel_and_hostcall_are_handler_only() {
    assert_error(
        "actor P { fn f(id: req) { id.cancel() } on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() -> bytes => hostcall(\"net\", b\"\", 10) on ping {} }",
        "T018",
        "only supported in handlers",
    );
}

#[test]
fn hostcall_validates_argument_types_and_arity() {
    checked(r#"actor P { on ping -> bytes => hostcall("cap", b"data", 100) }"#);
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap") } }"#,
        "T013",
        "hostcall expects 3 argument",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall(1, b"", 10) } }"#,
        "T005",
        "expected str",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap", "not-bytes", 10) } }"#,
        "T005",
        "expected bytes",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap", b"", true) } }"#,
        "T005",
        "expected int",
    );
}

// ---------------------------------------------------------------------------
// Send / ask / send_after / monitor protocols
// ---------------------------------------------------------------------------

#[test]
fn send_after_validates_delay_and_handler_shape() {
    checked(
        r#"
        actor P {
          on start { send_after(10, tick(1)) }
          on tick(n: int) {}
        }
        "#,
    );
    assert_error(
        "actor P { on start { send_after(\"x\", tick) } on tick {} }",
        "T005",
        "expected int",
    );
    // send_after cannot target a request/reply handler
    assert_error(
        "actor P { on start { send_after(10, read) } on read -> int => 1 }",
        "T018",
        "one-way",
    );
    // send_after cannot target reply completion handlers
    assert_error(
        "actor P { on start { send_after(10, done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "cannot be scheduled",
    );
    // arity mismatch
    assert_error(
        "actor P { on start { send_after(10, tick(1, 2)) } on tick(n: int) {} }",
        "T013",
        "expects 1 argument(s), found 2",
    );
    // unknown handler
    assert_error(
        "actor P { on start { send_after(10, missing) } }",
        "T018",
        "unknown message handler 'missing'",
    );
    // method form on a typed pid works
    checked(
        r#"
        actor W { on tick(n: int) {} }
        actor P {
          on start {
            let w = spawn(W)
            w.send_after(5, tick(2))
          }
        }
        "#,
    );
}

#[test]
fn monitor_validates_target_and_handler_shape() {
    checked(
        r#"
        actor P {
          on start {
            let child = spawn()
            child.monitor(on_down)
          }
          on on_down(dead: pid, reason: ExitReason) {}
        }
        "#,
    );
    // target must be a pid
    assert_error(
        "actor P { on start { 1.monitor(on_down) } on on_down(dead: pid, reason: ExitReason) {} }",
        "T005",
        "expected pid",
    );
    // handler must exist
    assert_error(
        "actor P { on start { self.monitor(missing) } }",
        "T018",
        "unknown monitor handler 'missing'",
    );
    // handler must be one-way with exactly two parameters
    assert_error(
        "actor P { on start { self.monitor(on_down) } on on_down(dead: pid) {} }",
        "T018",
        "monitor handler must be",
    );
    assert_error(
        "actor P { on start { self.monitor(on_down) } on on_down(dead: pid, reason: ExitReason) -> int => 1 }",
        "T018",
        "monitor handler must be",
    );
    // reason parameter must be an ExitReason
    assert_error(
        "actor P { on start { self.monitor(on_down) } on on_down(dead: pid, reason: str) {} }",
        "T005",
        "expected ExitReason",
    );
    // a reply completion handler cannot be a monitor target handler
    assert_error(
        "actor P { on start { self.monitor(done) } on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "monitor handler must be",
    );
}

#[test]
fn monitor_typed_targets_match_handler_first_parameter() {
    // typed pid target matches a typed handler parameter
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
            w.monitor(on_down)
          }
          on on_down(dead: pid<W>, reason: ExitReason) {}
        }
        "#,
    );
    // a differently-typed handler parameter is rejected
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
            w.monitor(on_down)
          }
          on on_down(dead: pid<X>, reason: ExitReason) {}
        }
        "#,
        "T005",
        "expected pid<X>",
    );
}

#[test]
fn ask_validates_message_and_completion_shapes() {
    // unknown request message
    assert_error(
        "actor P { on start { let id = self.ask(missing, timeout: 10, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "unknown request message 'missing'",
    );
    // ask argument count and types are checked
    assert_error(
        "actor P { on start { let id = self.ask(read(1), timeout: 10, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T013",
        "expects 0 argument(s), found 1",
    );
    // completion payload type must match the request reply type
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<str>) {} }",
        "T005",
        "expected str, found int",
    );
    checked(
        r#"
        actor P {
          on start {
            let id = self.ask(read, timeout: 10, then: done)
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn ask_requires_reply_handlers_and_reply_completions() {
    // asking a one-way handler is rejected
    assert_error(
        "actor P { on start { let id = self.ask(cast_it, timeout: 10, then: done) } on cast_it {} on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "requires a handler that returns",
    );
    // the completion must itself be an 'on reply' handler
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10, then: read) } on read -> int => 1 }",
        "T018",
        "must be declared with 'on reply'",
    );
    // unknown completion handler
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10, then: missing) } on read -> int => 1 }",
        "T018",
        "unknown completion handler 'missing'",
    );
    // ask returns a req value
    checked(
        r#"
        actor P {
          state n = 0
          on start {
            let id = self.ask(read, timeout: 10, then: done)
            id.cancel()
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Pid typing and nullability
// ---------------------------------------------------------------------------

#[test]
fn pid_type_assignability_follows_actor_relationships() {
    // typed pids assign into plain pid bindings
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state generic: pid? = null
          on start {
            let w = spawn(W)
            generic = w
          }
        }
        "#,
    );
    // self assigns into a pid<ThisActor>? binding
    checked(
        r#"
        actor P {
          state me: pid<P>? = null
          on start {
            me = self
          }
        }
        "#,
    );
    // typed pids do not assign into differently typed bindings
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state x: pid<X>? = null
          on start {
            x = spawn(W)
          }
        }
        "#,
        "T005",
        "expected pid<X>?",
    );
    // null assigns into any optional pid type
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on start {
            w = null
            g = null
          }
        }
        "#,
    );
}

#[test]
fn pid_comparisons_allow_null_and_matching_types() {
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on start -> bool {
            let a = w == null
            let b = null == w
            let c = g == null
            let d = w != null
            a && b && c && d
          }
        }
        "#,
    );
    // comparing pid values with scalars is rejected
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => g == 1 }",
        "T005",
        "cannot compare pid? with int",
    );
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => 1 == g }",
        "T005",
        "cannot compare int with pid?",
    );
}

#[test]
fn is_null_is_available_on_all_pid_types() {
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on probe -> bool => w.is_null() || g.is_null()
        }
        "#,
    );
    // is_null is not available on non-pid values
    assert_error(
        &handler("count.is_null()"),
        "T012",
        "unknown method 'is_null'",
    );
    assert_error(
        &handler("\"x\".is_null()"),
        "T012",
        "unknown method 'is_null'",
    );
}

#[test]
fn typed_pids_route_messages_to_their_actor() {
    // sending to a typed pid validates against that actor's handlers
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
            w ! missing
          }
        }
        "#,
        "T018",
        "unknown message handler 'missing'",
    );
    // handlers of the current actor are not visible on other actors
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
            w ! start
          }
        }
        "#,
        "T018",
        "unknown message handler 'start'",
    );
    // argument types are validated cross-actor
    assert_error(
        r#"
        actor W { on take(n: int) {} }
        actor P {
          on start {
            let w = spawn(W)
            w ! take("x")
          }
        }
        "#,
        "T005",
        "expected int",
    );
}

#[test]
fn wildcard_state_bindings_are_rejected() {
    assert_error(
        r#"
        actor P {
          state _ = 0
          on ping {}
        }
        "#,
        "T004",
        "state bindings cannot use the wildcard '_'",
    );
    assert_error(
        r#"
        actor P {
          state a = 1
          state _ = a + 1
          on ping {}
        }
        "#,
        "T004",
        "state bindings cannot use the wildcard '_'",
    );
    // wildcard parameters stay legal: they simply discard their argument
    checked(
        r#"
        actor P {
          fn take(_: int, x: int) -> int => x
          on ping(_: int, _: bool) { let _ = take(1, 2) }
          on reply done(_: req, value: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn state_initializers_may_read_but_never_assign_state() {
    // reading earlier states is legal
    checked(
        r#"
        actor P {
          state a = 1
          state b = if a > 0 { a + 1 } else { 3 }
          state c = b * 2
          on ping -> int => c
        }
        "#,
    );
    // assigning a state inside an initializer is rejected: the lowering
    // captures each initializer's value once, so the mutation would be
    // silently dropped
    assert_error(
        r#"
        actor P {
          state a = 1
          state b = if a > 0 { a = 2; a } else { 3 }
          on ping {}
        }
        "#,
        "T008",
        "state initializers cannot assign state bindings",
    );
    assert_error(
        r#"
        actor P {
          struct Pair { x: int }
          state a = Pair { x: 0 }
          state b = if true { a.x = 2; 1 } else { 3 }
          on ping {}
        }
        "#,
        "T008",
        "state initializers cannot assign state bindings",
    );
}

#[test]
fn bare_pids_cannot_be_messaged_or_narrowed() {
    // self and spawn() carry the current actor's typed pid, so sending to
    // them or storing them in `pid<Self>` bindings is accepted
    checked(
        r#"
        actor P {
          state me: pid<P>? = null
          on start {
            me = self
            let child = spawn()
            child ! ping
            self ! ping
          }
          on ping {}
        }
        "#,
    );
    // a bare pid cannot be narrowed into a typed binding, not even the
    // current actor's: it carries no actor evidence
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          state mine: pid<P>? = null
          on attach(owner: pid) {
            mine = owner
          }
        }
        "#,
        "T005",
        "expected pid<P>?, found pid",
    );
    // messaging a bare pid is rejected for send, send_after and ask alike
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on forward(target: pid) {
            target ! ping
          }
          on ping {}
        }
        "#,
        "T018",
        "cannot send to a bare 'pid'",
    );
    assert_error(
        r#"
        actor P {
          on forward(target: pid) {
            target.send_after(10, ping)
          }
          on ping {}
        }
        "#,
        "T018",
        "cannot schedule a message to a bare 'pid'",
    );
    assert_error(
        r#"
        actor P {
          on forward(target: pid) {
            let id = target.ask(read, timeout: 10, then: done)
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
        "T018",
        "cannot send a request to a bare 'pid'",
    );
    // ...but storing, comparing and monitoring a bare pid stays legal
    checked(
        r#"
        actor P {
          state saved: pid? = null
          on track(target: pid) {
            saved = target
            target.monitor(down)
            if saved == target {}
          }
          on down(dead: pid, reason: ExitReason) {}
        }
        "#,
    );
}

#[test]
fn pid_equality_is_symmetric_across_directions() {
    // a typed pid and a bare pid compare in either order
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on probe -> bool => w == g || g == w || w != g || g != w
        }
        "#,
    );
    // mismatched scalar operands error identically in both directions
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => g == 1 }",
        "T005",
        "cannot compare pid? with int",
    );
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => 1 == g }",
        "T005",
        "cannot compare int with pid?",
    );
    // pids of different actors never overlap and are rejected either way
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state w: pid<W>? = null
          state x: pid<X>? = null
          on probe -> bool => w == x
        }
        "#,
        "T005",
        "cannot compare pid<W>? with pid<X>?",
    );
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state w: pid<W>? = null
          state x: pid<X>? = null
          on probe -> bool => x == w
        }
        "#,
        "T005",
        "cannot compare pid<X>? with pid<W>?",
    );
}

// ---------------------------------------------------------------------------
// Cross-actor struct sharing
// ---------------------------------------------------------------------------

#[test]
fn identically_shaped_local_structs_can_cross_actors() {
    checked(
        r#"
        actor W {
          struct Local { x: int }
          on take(v: Local) {}
        }
        actor P {
          struct Local { x: int }
          on start {
            let w = spawn(W)
            w ! take(Local { x: 1 })
          }
        }
        "#,
    );
    // nested struct fields are checked recursively
    assert_error(
        r#"
        actor W {
          struct Inner { x: int }
          struct Local { inner: Inner }
          on take(v: Local) {}
        }
        actor P {
          struct Inner { x: int, y: int }
          struct Local { inner: Inner }
          on start {
            let w = spawn(W)
            w ! take(Local { inner: Inner { x: 1, y: 2 } })
          }
        }
        "#,
        "T019",
        "shared top-level struct",
    );
}

// ---------------------------------------------------------------------------
// String interpolation
// ---------------------------------------------------------------------------

#[test]
fn interpolation_accepts_scalars_and_rejects_heap_values() {
    checked(r#"actor P { state n = 0; on f -> str => f"n={n},b={true},s={"x"}" }"#);
    assert_error(
        "actor P { state xs = [1]; on f -> str => f\"{xs}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { state g: pid = null; on f -> str => f\"{g}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { on f -> str => f\"{()}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> str => f\"{A { x: 1 }}\" }",
        "T005",
        "interpolation supports",
    );
}

// ---------------------------------------------------------------------------
// Equality restrictions on heap references
// ---------------------------------------------------------------------------

#[test]
fn heap_values_cannot_be_compared_for_equality() {
    assert_error(&handler("[1] == [1]"), "T015", "cannot be compared");
    assert_error(&handler("[1] != [1]"), "T015", "cannot be compared");
    assert_error(
        "actor P { struct A { x: int } on f -> bool => A { x: 1 } == A { x: 1 } }",
        "T015",
        "cannot be compared",
    );
    assert_error(
        r#"actor P { state d = b"a"; on f -> bool => d == d }"#,
        "T015",
        "cannot be compared",
    );
    // but the type check still runs first for mismatched scalars
    assert_error(&handler("1 == \"x\""), "T005", "expected int");
}

// ---------------------------------------------------------------------------
// Duplicate and resolution rules
// ---------------------------------------------------------------------------

#[test]
fn handlers_and_states_share_no_namespace_with_functions() {
    // a handler and a state may share a name: they live in different namespaces
    checked(
        r#"
        actor P {
          state read = 0
          on read -> int => read
        }
        "#,
    );
    // duplicate handlers are rejected even across reply/one-way forms
    assert_error(
        "actor P { on ping {} on ping(n: int) {} }",
        "T004",
        "duplicate name 'ping'",
    );
    assert_error(
        "actor P { on ping {} on reply ping(id: req, res: Reply<int>) {} }",
        "T004",
        "duplicate name 'ping'",
    );
    // duplicate actors are rejected
    assert_error("actor P {} actor P {}", "T004", "duplicate name 'P'");
    // handler parameter duplicates
    assert_error(
        "actor P { on ping(x: int, x: int) {} }",
        "T004",
        "duplicate name 'x'",
    );
}

#[test]
fn state_names_are_isolated_between_actors() {
    checked(
        r#"
        actor A {
          state count = 1
          on read -> int => count
        }
        actor B {
          state count = 2
          on read -> int => count
        }
        "#,
    );
    // actors cannot reference each other's states
    assert_error(
        r#"
        actor A {
          state count = 1
        }
        actor B {
          on read -> int => count
        }
        "#,
        "T006",
        "unknown name 'count'",
    );
}

// ---------------------------------------------------------------------------
// Type resolution
// ---------------------------------------------------------------------------

#[test]
fn pid_type_annotations_resolve_known_actors() {
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          on start { w = spawn(W) }
        }
        "#,
    );
    assert_error(
        "actor P { state w: pid<Missing>? = null }",
        "T002",
        "unknown actor 'Missing'",
    );
    // unit type annotations work
    checked("actor P { state u: () = (); on ping {} }");
}

// ---------------------------------------------------------------------------
// Analysis API surface
// ---------------------------------------------------------------------------

#[test]
fn actor_states_record_resolved_types_in_order() {
    let analysis = checked(
        r#"
        struct Info { x: int }
        actor P {
          state a = 1
          state b = "text"
          state c: [int] = [a]
          state d: pid? = null
          state e = Info { x: a }
          on read -> int => a
        }
        "#,
    );
    assert_eq!(analysis.actor_states.len(), 1);
    let states = &analysis.actor_states[0];
    assert_eq!(
        states,
        &vec![
            ("a".to_string(), Type::Int),
            ("b".to_string(), Type::String),
            ("c".to_string(), Type::List(Box::new(Type::Int))),
            ("d".to_string(), Type::Optional(Box::new(Type::Pid))),
            ("e".to_string(), Type::Struct("Info".to_string())),
        ]
    );
}

#[test]
fn target_actors_record_message_destinations() {
    let text = r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
            w ! ping
            self ! ping
          }
          on ping {}
        }
        "#;
    let analysis = checked(text);
    assert!(
        analysis.target_actors.values().any(|name| name == "W"),
        "{:?}",
        analysis.target_actors
    );
    assert!(
        analysis.target_actors.values().any(|name| name == "P"),
        "{:?}",
        analysis.target_actors
    );
    // spans point into the source
    for (start, end) in analysis.target_actors.keys() {
        assert!(text.get(*start..*end).is_some());
    }
}

#[test]
fn symbol_kinds_are_assigned_correctly() {
    let text = r#"
        struct Top { x: int }
        actor Worker {
          state count = 0
          fn helper(n: int) -> int => n
          on work(value: int) {
            let local = helper(value)
            count = local
          }
        }
        "#;
    let analysis = checked(text);
    let kinds: Vec<(&str, SymbolKind)> = analysis
        .symbols
        .iter()
        .map(|s| (s.name.as_str(), s.kind))
        .collect();
    assert!(kinds.contains(&("Top", SymbolKind::Struct)), "{kinds:?}");
    assert!(kinds.contains(&("Worker", SymbolKind::Actor)), "{kinds:?}");
    assert!(kinds.contains(&("count", SymbolKind::State)), "{kinds:?}");
    assert!(
        kinds.contains(&("helper", SymbolKind::Function)),
        "{kinds:?}"
    );
    assert!(kinds.contains(&("work", SymbolKind::Handler)), "{kinds:?}");
    assert!(
        kinds.contains(&("value", SymbolKind::Parameter)),
        "{kinds:?}"
    );
    assert!(kinds.contains(&("local", SymbolKind::Local)), "{kinds:?}");
}

#[test]
fn visible_symbols_include_actors_everywhere_and_scoped_locals() {
    let text = r#"actor P {
          state count = 0
          on work(value: int) {
            let local = value
            count = local
          }
        }"#;
    let analysis = checked(text);
    let inside = text.find("count = local").unwrap();
    let visible: Vec<&str> = analysis
        .visible_symbols(inside)
        .map(|s| s.name.as_str())
        .collect();
    assert!(visible.contains(&"P"), "{visible:?}");
    assert!(visible.contains(&"count"), "{visible:?}");
    assert!(visible.contains(&"value"), "{visible:?}");
    assert!(visible.contains(&"local"), "{visible:?}");
    // outside the handler body, locals are hidden but the actor remains
    let outside = text.find("state count").unwrap();
    let visible_out: Vec<&str> = analysis
        .visible_symbols(outside)
        .map(|s| s.name.as_str())
        .collect();
    assert!(visible_out.contains(&"P"), "{visible_out:?}");
    assert!(!visible_out.contains(&"local"), "{visible_out:?}");
    assert!(!visible_out.contains(&"value"), "{visible_out:?}");
}

#[test]
fn references_resolve_names_to_their_definitions() {
    let text = r#"actor P {
          state count = 0
          on inc(by: int) {
            count += by
          }
          on read -> int => count
        }"#;
    let analysis = checked(text);
    // every reference to `count` resolves to the state symbol
    let state_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "count" && s.kind == SymbolKind::State)
        .unwrap();
    let count_refs: Vec<_> = analysis
        .references
        .iter()
        .filter(|r| r.symbol == state_sym)
        .collect();
    assert!(count_refs.len() >= 2, "{count_refs:?}");
    for reference in count_refs {
        assert_eq!(&text[reference.span.start..reference.span.end], "count");
    }
    // parameter references resolve to the parameter symbol, not the state
    let param_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "by" && s.kind == SymbolKind::Parameter)
        .unwrap();
    let use_site = text.rfind("by").unwrap();
    assert!(
        analysis
            .references
            .iter()
            .any(|r| r.symbol == param_sym && r.span.start == use_site),
        "{:?}",
        analysis.references
    );
}

#[test]
fn type_display_covers_remaining_variants() {
    assert_eq!(Type::Struct("Pair".into()).to_string(), "Pair");
    assert_eq!(Type::ActorPid("Worker".into()).to_string(), "pid<Worker>");
    assert_eq!(Type::Null.to_string(), "null");
    assert_eq!(
        Type::Function {
            parameters: vec![("x".into(), Type::Int)],
            result: Box::new(Type::Bool),
        }
        .to_string(),
        "(x: int) -> bool"
    );
    assert_eq!(
        Type::Function {
            parameters: vec![],
            result: Box::new(Type::Unit),
        }
        .to_string(),
        "() -> ()"
    );
}

// ---------------------------------------------------------------------------
// Misc multi-actor behaviour
// ---------------------------------------------------------------------------

#[test]
fn spawn_references_resolve_to_actor_symbols() {
    let text = r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn(W)
          }
        }
        "#;
    let analysis = checked(text);
    let actor_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "W" && s.kind == SymbolKind::Actor)
        .unwrap();
    let use_site = text.find("spawn(W)").unwrap() + "spawn(".len();
    assert!(
        analysis
            .references
            .iter()
            .any(|r| r.symbol == actor_sym && r.span.start == use_site),
        "{:?}",
        analysis.references
    );
}

#[test]
fn empty_actors_and_zero_state_programs_are_valid() {
    assert_clean("actor P {}");
    assert_clean("actor P { on ping {} }");
    assert_clean("");
    assert_clean("struct Only { x: int }");
}

#[test]
fn self_sends_from_bare_pids_target_the_current_actor() {
    // bare pids (spawn()) route to the current actor's handlers
    checked(
        r#"
        actor P {
          on start {
            let child = spawn()
            child ! ping
          }
          on ping {}
        }
        "#,
    );
    // and unknown handlers on bare pids resolve against the current actor
    assert_error(
        r#"
        actor P {
          on start {
            let child = spawn()
            child ! missing
          }
          on ping {}
        }
        "#,
        "T018",
        "unknown message handler 'missing'",
    );
}

#[test]
fn interpolation_and_concatenation_work_in_state_defaults() {
    checked(
        r#"
        actor P {
          state label = "a" + "b"
          state full = f"{label}!"
          on read -> str => full
        }
        "#,
    );
}

#[test]
fn diagnostics_report_valid_spans_for_expression_errors() {
    let text = "actor P { state n = 0; on get -> int { true } }";
    let analysis = analyze(text);
    assert!(!analysis.diagnostics.is_empty());
    let diagnostic = &analysis.diagnostics[0];
    assert_eq!(diagnostic.code, "T005");
    assert_eq!(&text[diagnostic.span.start..diagnostic.span.end], "true");
}

#[test]
fn null_literal_compares_with_itself_and_pids() {
    checked("actor P { on f -> bool => null == null }");
    checked("actor P { on f -> bool => null != null }");
}

#[test]
fn top_level_struct_count_is_bounded() {
    // 32 top-level structs are accepted
    let decls = (0..32)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .collect::<String>();
    checked(&format!("{decls} actor P {{ on ping {{}} }}"));
    // 33 top-level structs exceed the schema budget
    let decls = (0..33)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .collect::<String>();
    assert_error(
        &format!("{decls} actor P {{ on ping {{}} }}"),
        "T019",
        "top-level struct count exceeds 32",
    );
}

#[test]
fn single_oversized_message_struct_parameter_should_be_rejected() {
    let fields_inner = (0..8)
        .map(|i| format!("f{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer8 = format!(
        "struct Inner {{ {fields_inner} }} struct Outer8 {{ {} }}",
        (0..8)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert_error(
        &format!("{outer8} actor P {{ on take(v: Outer8) {{}} }}"),
        "T016",
        "exceeds 64 total nodes",
    );
}

#[test]
fn long_flat_binary_chain_analyzes_cleanly_on_small_thread_stack() {
    // 180 terms stay under the 256-node parser budget while producing a deep
    // left-leaning Binary AST; analysis must not overflow a 2 MiB worker stack.
    let expr = vec!["1"; 180].join(" + ");
    let source = format!("actor P {{ on sum -> int => {expr} }}");
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            checked(&source);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deeply_nested_postfix_chain_hits_sema_depth_guard_on_small_stack() {
    // Field chains bypass the parser's recursive expression_depth counter;
    // sema must reject deep nesting with T021 rather than overflowing the stack.
    let chain = format!("s{}", ".next".repeat(80));
    let source =
        format!("actor P {{ struct Node {{ next: int }} on f(s: Node) -> int => {chain} }}");
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            assert_error(&source, "T021", "64-level analysis limit");
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn branch_join_is_symmetric_for_typed_and_bare_pid() {
    let source = r#"
        actor A {
            on pick(cond: bool, a: pid<A>, p: pid) -> pid {
                let first: pid = if cond { a } else { p }
                let second: pid = if cond { p } else { a }
                if cond { first } else { second }
            }
        }
    "#;
    let analysis = wings_sema::analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn long_else_if_chain_exceeding_64_branches_does_not_trip_depth_limit() {
    let mut source = String::from("actor P { on pick(n: int) -> int { if n == 0 { 0 }");
    for i in 1..70 {
        source.push_str(&format!(" else if n == {i} {{ {i} }}"));
    }
    source.push_str(" else { -1 } } }");
    let analysis = wings_sema::analyze(&source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn interpolated_bytes_literal_parses_cleanly() {
    let analysis = wings_sema::analyze(r#"actor P { on f -> str => f"{b"${".len()}" }"#);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn unit_blocks_require_explicit_discard_of_request_results() {
    for source in [
        r#"actor P {
            on read -> int => 1
            on reply done(id: req, res: Reply<int>) {}
            on go(a: bool, b: bool) {
                if a { self.ask(read, timeout: 10, then: done); } else if b { () }
            }
        }"#,
        r#"actor P {
            on read -> int => 1
            on reply done(id: req, res: Reply<int>) {}
            on go(a: bool, b: bool) {
                if a { () } else if b { self.ask(read, timeout: 10, then: done); }
            }
        }"#,
    ] {
        checked(source);
        assert_error(
            &source.replace("then: done);", "then: done)"),
            "T005",
            "expected (), found req",
        );
    }
    assert_error(
        "actor P { on go(a: bool, b: bool) { if a { 1 } else if b { () } } }",
        "T005",
        "expected (), found int",
    );
}

#[test]
fn fail_has_bottom_type_never_in_value_positions() {
    checked(
        r#"
        actor P {
          state count = 0

          fn checked_div(a: int, b: int) -> int {
            if b == 0 {
              fail("divide by zero")
            } else {
              a / b
            }
          }

          on pick(flag: bool, n: int) -> str {
            let x: int = if flag { n } else { fail("missing n") }
            let msg = match x {
              0 => fail("zero"),
              1 => "one",
              _ => fail(),
            }
            if n < 0 {
              fail("negative")
            }
            count = if flag { count + x } else { fail("nope") }
            msg
          }

          on always_fail -> int {
            fail("always")
          }
        }
        "#,
    );
    assert_error(
        "actor P { state x = fail(\"bad\") on ping {} }",
        "T002",
        "cannot infer state type",
    );
    assert_error(
        "actor P { on ping { fail(123) } }",
        "T005",
        "expected str, found int",
    );
}

#[test]
fn enum_declarations_construction_and_exhaustive_match() {
    checked(
        r#"
        enum JobOutcome {
          Done(str),
          Retry(after_ms: int, label: str),
          Idle,
        }

        struct Envelope {
          id: int,
          outcome: JobOutcome,
        }

        actor Worker {
          state current: JobOutcome = JobOutcome::Idle

          on set_done(text: str) -> JobOutcome {
            current = JobOutcome::Done(text)
            current
          }

          on set_retry(after_ms: int, label: str) -> str {
            current = JobOutcome::Retry(after_ms: after_ms, label)
            match current {
              JobOutcome::Idle => "idle",
              JobOutcome::Done(msg) => msg,
              JobOutcome::Retry(after_ms: ms, label: tag) => f"{tag}:{ms}",
            }
          }

          on describe(env: Envelope) -> str {
            match env.outcome {
              JobOutcome::Idle => "idle",
              JobOutcome::Done(_) => "done",
              JobOutcome::Retry(ms, _) => f"retry:{ms}",
            }
          }
        }
        "#,
    );

    // Non-exhaustive enum match is rejected
    assert_error(
        r#"
        enum Color { Red, Green, Blue }
        actor P {
          on pick(c: Color) -> int {
            match c {
              Color::Red => 1,
              Color::Green => 2,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );

    // Unreachable arm after all enum variants covered
    assert_error(
        r#"
        enum Toggle { On, Off }
        actor P {
          on pick(t: Toggle) -> int {
            match t {
              Toggle::On => 1,
              Toggle::Off => 0,
              _ => 2,
            }
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );

    // Empty enum rejected
    assert_error(
        "enum Empty {} actor P { on ping {} }",
        "T019",
        "at least one variant",
    );

    // Request capability inside enum rejected
    assert_error(
        "enum Bad { Hold(req) } actor P { on ping {} }",
        "T019",
        "request capabilities (req) cannot be stored in enum variants",
    );
}

#[test]
fn optional_types_if_let_coalesce_and_match_binding() {
    checked(
        r#"
        struct User { name: str, age: int? }

        actor Worker { on ping {} }

        actor OptionalDemo {
          state worker: pid<Worker>? = null
          state cached: str? = null
          state count: int? = null

          on test_all(flag: bool) -> str {
            let n: int? = if flag { 42 } else { null }
            let resolved: int = n ?? 0
            let chained: int = count ?? n ?? fail("missing")
            if let w = worker {
              w ! ping
            }
            let u = User { name: "ada", age: resolved }
            let label = match cached {
              null => u.name,
              s => s,
            }
            if let a = u.age {
              f"{label}:{a + chained}"
            } else {
              label
            }
          }
        }
        "#,
    );

    // Non-null pid rejects null
    assert_error(
        "actor P { state p: pid = null on ping {} }",
        "T005",
        "expected pid, found null",
    );
    // Nested optional T?? is rejected
    assert_error(
        "actor P { state x: int?? = null on ping {} }",
        "T002",
        "nested optional types 'T??' are not supported",
    );
    // Coalesce requires optional LHS
    assert_error(
        "actor P { on f(x: int) -> int => x ?? 0 }",
        "T005",
        "'??' requires an optional type 'T?'",
    );
    // if let requires optional value
    assert_error(
        "actor P { on f(x: int) -> int { if let y = x { y } else { 0 } } }",
        "T005",
        "'if let' requires an optional type 'T?'",
    );
}

#[test]
fn typed_reply_and_exit_reason_exhaustive_matching() {
    checked(
        r#"
        actor Worker {
          on work(x: int) -> str => f"v={x}"
        }

        actor Supervisor {
          state last = "init"

          on go {
            let w = spawn(Worker)
            w.monitor(on_down)
            w.ask(work(7), timeout: 100ms, then: on_done);
          }

          on reply on_done(id: req, res: Reply<str>) {
            last = match res {
              Reply::Ok(text) => text,
              Reply::Timeout => "timeout",
              Reply::Dead => "dead",
              Reply::Cancelled => "cancelled",
              Reply::Failed(reason) => match reason {
                ExitReason::Normal => "normal",
                ExitReason::Fault(msg) => f"fault:{msg}",
                ExitReason::OutOfMemory => "oom",
                ExitReason::BudgetExceeded => "budget",
                ExitReason::Killed => "killed",
              },
            }
          }

          on on_down(dead: pid<Worker>, reason: ExitReason) {
            match reason {
              ExitReason::Normal => {}
              ExitReason::Fault(msg) => { last = msg }
              ExitReason::OutOfMemory => { last = "oom" }
              ExitReason::BudgetExceeded => { last = "budget" }
              ExitReason::Killed => { last = "killed" }
            }
          }
        }
        "#,
    );

    // Non-exhaustive Reply<T> match rejected
    assert_error(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v,
              Reply::Timeout => 0,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );

    // Non-exhaustive ExitReason match rejected
    assert_error(
        r#"
        actor P {
          on down(dead: pid, reason: ExitReason) {
            let _ = match reason {
              ExitReason::Normal => 0,
              ExitReason::Fault(_) => 1,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );
}
