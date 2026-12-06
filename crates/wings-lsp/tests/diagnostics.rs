//! Tests for published diagnostics across malformed and ill-typed programs.

mod support;

use serde_json::json;

use support::{URI, codes_for, has_code, open, server};

fn expect_code(text: &str, code: &str) {
    let mut srv = server();
    let responses = open(&mut srv, URI, 1, text);
    let diagnostics = &responses[0]["params"]["diagnostics"];
    assert!(
        has_code(diagnostics, code),
        "expected {code} in {diagnostics} for {text:?}"
    );
}

#[test]
fn syntax_errors_report_parse_diagnostic_codes() {
    // Unterminated / malformed actor declarations produce S-codes.
    let codes = codes_for("actor {");
    assert!(
        codes.iter().any(|code| code.starts_with('S')),
        "expected syntax diagnostics, got {codes:?}"
    );
    assert!(codes.len() >= 2, "expected cascading errors: {codes:?}");

    for text in [
        "actor",
        "}",
        "actor P { state = 0 }",
        "actor P { on get -> int => }",
        "struct { a: int }",
        "actor P { state n: = 0 }",
    ] {
        let codes = codes_for(text);
        assert!(
            codes.iter().any(|code| code.starts_with('S')),
            "expected syntax error for {text:?}, got {codes:?}"
        );
    }
}

#[test]
fn clean_programs_publish_empty_diagnostics() {
    for text in [
        "actor P { state n = 0; on get -> int => n }",
        "struct S { a: int }\nactor P { state s: S = S { a: 1 }; on get -> int => s.a }",
        "actor P { on tick { let x = 1 + 2 } }",
        "actor P { fn f(x: int) -> int => x; on get -> int => f(1) }",
        "actor P { state s = \"hi\"; on get -> int => s.len() }",
    ] {
        assert!(
            codes_for(text).is_empty(),
            "expected clean diagnostics for {text:?}"
        );
    }
}

#[test]
fn type_mismatch_and_unknown_name_errors_are_reported() {
    expect_code("actor P { state n: int = \"text\" }", "T005");
    expect_code("actor P { state n: int = false }", "T005");
    expect_code("actor P { on get -> int => missing }", "T006");
    expect_code("actor P { on get -> str => 1 }", "T005");
}

#[test]
fn unknown_structs_and_fields_are_reported() {
    expect_code("actor P { state n: Nope = null }", "T002");
    expect_code(
        "struct S { a: int } actor P { state s: S = S { a: 1 }; on get -> int => s.missing }",
        "T019",
    );
}

#[test]
fn duplicate_and_reserved_names_are_reported() {
    expect_code("actor P { state n = 0 state n = 0 }", "T004");
    expect_code(
        "actor P { fn fail(x: int) -> int => x; on get -> int => 0 }",
        "T004",
    );
}

#[test]
fn naming_convention_violations_are_reported_for_each_declaration_kind() {
    expect_code("actor lower { on go -> int => 0 }", "T020");
    expect_code("actor snake_case { on go -> int => 0 }", "T020");
    expect_code("actor P { on doThing -> int => 0 }", "T020");
    expect_code("actor P { state BadName = 0 }", "T020");
    expect_code("actor P { fn DoThing(x: int) -> int => x }", "T020");
    expect_code("actor P { fn f(BadParam: int) -> int => BadParam }", "T020");
    // Valid names stay clean.
    assert!(
        codes_for("actor Pascal { state snake_case = 0; on handler_name -> int => snake_case }")
            .is_empty()
    );
}

#[test]
fn state_count_limit_is_enforced() {
    let states = (0..9)
        .map(|index| format!("state s{index} = 0"))
        .collect::<Vec<_>>()
        .join("; ");
    expect_code(&format!("actor P {{ {states} }}"), "T001");
    // Eight states are the limit and stay clean.
    let states = (0..8)
        .map(|index| format!("state s{index} = 0"))
        .collect::<Vec<_>>()
        .join("; ");
    assert!(codes_for(&format!("actor P {{ {states} }}")).is_empty());
}

#[test]
fn diagnostic_ranges_point_at_the_offending_source() {
    // The range for a naming violation must cover exactly the offending name.
    let text = "actor lower { on go -> int => 0 }";
    let mut srv = server();
    let responses = open(&mut srv, URI, 1, text);
    let diagnostics = responses[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    let range = &diagnostics[0]["range"];
    let start = range["start"]["character"].as_u64().unwrap() as usize;
    let end = range["end"]["character"].as_u64().unwrap() as usize;
    assert_eq!(range["start"]["line"], 0);
    assert_eq!(&text[start..end], "lower");
}

#[test]
fn multiple_independent_errors_are_all_reported() {
    let codes = codes_for("actor bad { state Nope = 0; on Go -> int => missing }");
    let t020 = codes.iter().filter(|code| *code == "T020").count();
    assert_eq!(t020, 3, "actor + state + handler naming: {codes:?}");
    assert!(
        codes.contains(&"T006".to_owned()),
        "unknown name: {codes:?}"
    );
}

#[test]
fn multiline_diagnostics_carry_correct_line_numbers() {
    let text = "actor P {\n  state a = 0\n  state b: bool = 1\n  state c: int = \"x\"\n}";
    let mut srv = server();
    let responses = open(&mut srv, URI, 1, text);
    let diagnostics = responses[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0]["range"]["start"]["line"], 2);
    assert_eq!(diagnostics[1]["range"]["start"]["line"], 3);
    assert!(diagnostics.iter().all(|item| item["code"] == "T005"));
}

#[test]
fn deeply_broken_documents_do_not_crash_and_cap_diagnostics() {
    // Pathological input: many errors must not blow up the server.
    let garbage = "}}}}".repeat(200);
    let mut srv = server();
    let responses = open(&mut srv, URI, 1, &garbage);
    assert_eq!(responses.len(), 1);
    let diagnostics = responses[0]["params"]["diagnostics"].as_array().unwrap();
    assert!(!diagnostics.is_empty());
    assert!(
        diagnostics.len() <= 128,
        "diagnostics must be capped, got {}",
        diagnostics.len()
    );
    // The server remains responsive for follow-up queries.
    let symbols = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": URI } }
    }));
    assert!(symbols[0].get("result").is_some());
}
