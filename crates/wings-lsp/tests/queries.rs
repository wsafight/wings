//! Tests for positional queries: hover, definition, references, documentSymbol,
//! completion, prepareRename, and rename.

mod support;

use serde_json::{Value, json};

use support::{URI, notification, open_clean, position_json, position_of, query, query_at, server};

const TEXT: &str = r#"struct Pair { a: int, b: int }
actor Helper {
  state n = 0
  fn double(v: int) -> int => v + v
  on bump(step: int) -> int {
    let local = double(step) + n
    n = local
    n
  }
}
actor Main {
  state helper: pid<Helper>? = null
  on boot -> int {
    let child = spawn(Helper)
    let pair = Pair { a: 1, b: 2 }
    pair.a
  }
}
"#;

fn hover_value(server: &mut wings_lsp::Server, text: &str, offset: usize) -> Value {
    query_at(server, "textDocument/hover", text, offset)["result"].clone()
}

#[test]
fn hover_covers_actor_struct_function_state_local_and_parameter_symbols() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // (needle locating the name, byte offset within the needle at the name start)
    let cases: &[(&str, usize, &str)] = &[
        ("actor Helper {", 6, "Helper: pid<Helper>"),
        ("actor Main {", 6, "Main: pid<Main>"),
        ("struct Pair {", 7, "Pair: Pair"),
        ("double(v", 0, "double: (v: int) -> int"),
        ("state n = 0", 6, "n: int"),
        ("let local", 4, "local: int"),
        ("step: int", 0, "step: int"),
        ("v: int", 0, "v: int"),
        ("let child", 4, "child: pid<Helper>"),
        ("let pair", 4, "pair: Pair"),
    ];
    for (needle, skip, expected) in cases {
        let offset = TEXT.find(needle).unwrap() + skip;
        let result = hover_value(&mut srv, TEXT, offset);
        assert_eq!(
            result["contents"]["value"],
            json!(expected),
            "hover at {needle:?}"
        );
        assert_eq!(result["contents"]["kind"], "plaintext");
    }
}

#[test]
fn hover_resolves_references_to_their_declaration_types() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // Uses resolve to the same symbol information as the declarations.
    // (needle, byte offset within the needle at the identifier start)
    let cases: &[(&str, usize, &str)] = &[
        ("v + v", 0, "v: int"),
        ("double(step)", 0, "double: (v: int) -> int"),
        ("n = local", 0, "n: int"),
        ("spawn(Helper)", 6, "Helper: pid<Helper>"),
        ("pair = Pair { a: 1", 7, "Pair: Pair"),
    ];
    for (needle, skip, expected) in cases {
        let offset = TEXT.find(needle).unwrap() + skip;
        let result = hover_value(&mut srv, TEXT, offset);
        assert_eq!(
            result["contents"]["value"],
            json!(expected),
            "hover at {needle:?}"
        );
    }
}

#[test]
fn hover_is_null_for_keywords_punctuation_whitespace_and_type_annotations() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // The `actor` keyword itself, braces, blank areas, type names in
    // annotations and struct fields carry no hover in this prototype.
    for (needle, skip) in [
        ("actor Helper", 0usize),          // keyword
        ("(v: int", 4),                    // `int` type annotation
        ("state helper: pid<Helper>", 14), // `pid` type annotation
        ("a: 1", 0),                       // struct field in literal
        ("pair.a", 5),                     // field access
        ("\n  fn", 1),                     // whitespace indentation
    ] {
        let offset = TEXT.find(needle).unwrap() + skip;
        let result = hover_value(&mut srv, TEXT, offset);
        assert_eq!(result, Value::Null, "hover at {needle:?}+{skip}");
    }
}

#[test]
fn hover_position_boundaries_are_start_inclusive_and_end_exclusive() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let start = TEXT.find("local").unwrap();
    let end = start + "local".len();
    assert_ne!(hover_value(&mut srv, TEXT, start), Value::Null, "start");
    assert_ne!(
        hover_value(&mut srv, TEXT, end - 1),
        Value::Null,
        "last char"
    );
    assert_eq!(
        hover_value(&mut srv, TEXT, end),
        Value::Null,
        "end exclusive"
    );
}

#[test]
fn hover_formats_message_types_for_one_way_and_reply_handlers() {
    let mut srv = server();
    let text = "actor P { on tick(delta: int) { let x = 1 } on ask_me -> int => 1 on reply done(id: req, res: Reply<int>) { let y = 1 } }";
    open_clean(&mut srv, text);
    let one_way = hover_value(&mut srv, text, text.find("tick").unwrap());
    assert_eq!(one_way["contents"]["value"], "tick: (delta: int) (one-way)");
    let request = hover_value(&mut srv, text, text.find("ask_me").unwrap());
    assert_eq!(request["contents"]["value"], "ask_me: () -> int");
    let reply = hover_value(&mut srv, text, text.find("done").unwrap());
    assert_eq!(
        reply["contents"]["value"],
        "done: (id: req, res: Reply<int>) (reply)"
    );
}

#[test]
fn definition_jumps_from_uses_to_declarations_across_constructs() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // (use needle, offset to the use, declaration needle, offset to the declared name)
    let cases: &[(&str, usize, &str, usize)] = &[
        ("v + v", 0, "v: int", 0),
        ("double(step)", 0, "double(v", 0),
        ("double(step)", 7, "step: int", 0),
        ("spawn(Helper)", 6, "actor Helper", 6),
        ("pair = Pair { a: 1", 7, "struct Pair", 7),
        ("n = local", 0, "state n = 0", 6),
        ("n = local", 4, "let local", 4),
    ];
    for (use_needle, skip, decl_needle, decl_skip) in cases {
        let use_offset = TEXT.find(use_needle).unwrap() + skip;
        let definition = query_at(&mut srv, "textDocument/definition", TEXT, use_offset);
        let decl_offset = TEXT.find(decl_needle).unwrap() + decl_skip;
        let decl_pos = position_of(TEXT, decl_offset);
        let result = &definition["result"];
        assert_eq!(result["uri"], URI, "{use_needle}");
        assert_eq!(
            result["range"]["start"],
            json!({ "line": decl_pos.line, "character": decl_pos.character }),
            "definition of use {use_needle:?} should start at declaration {decl_needle:?}"
        );
    }
}

#[test]
fn definition_is_null_where_there_is_no_symbol() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let offset = TEXT.find("int").unwrap(); // type annotation: not a symbol
    let definition = query_at(&mut srv, "textDocument/definition", TEXT, offset);
    assert_eq!(definition["result"], Value::Null);
}

#[test]
fn references_include_declaration_only_when_requested() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // `n` is declared once and used three times inside `bump`.
    let use_offset = TEXT.find("+ n").unwrap() + 2;
    let use_pos = position_of(TEXT, use_offset);

    for (include, expected) in [(true, 4usize), (false, 3)] {
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/references",
            "params": {
                "textDocument": { "uri": URI },
                "position": { "line": use_pos.line, "character": use_pos.character },
                "context": { "includeDeclaration": include }
            }
        }));
        let locations = responses[0]["result"].as_array().unwrap();
        assert_eq!(locations.len(), expected, "includeDeclaration={include}");
        assert!(locations.iter().all(|loc| loc["uri"] == URI));
    }

    // Omitting the context entirely defaults to including the declaration.
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": use_pos.line, "character": use_pos.character }
        }
    }));
    assert_eq!(responses[0]["result"].as_array().unwrap().len(), 4);
}

#[test]
fn references_are_empty_at_positions_without_symbols() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let offset = TEXT.find('{').unwrap(); // punctuation
    let references = query_at(&mut srv, "textDocument/references", TEXT, offset);
    assert_eq!(references["result"], json!([]));
}

#[test]
fn document_symbol_reports_kinds_and_details_for_top_level_items() {
    let mut srv = server();
    let text =
        "struct S { a: int }\nactor P { state n = 0; fn f(x: int) -> int => x; on go -> int => n }";
    open_clean(&mut srv, text);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": URI } }
    }));
    let symbols = responses[0]["result"].as_array().unwrap();
    let by_name = |name: &str| symbols.iter().find(|s| s["name"] == name).cloned();

    assert_eq!(by_name("P").unwrap()["kind"], 5, "actor is Class");
    assert_eq!(by_name("P").unwrap()["detail"], "pid<P>");
    assert_eq!(by_name("S").unwrap()["kind"], 23, "struct is Struct");
    assert_eq!(by_name("n").unwrap()["kind"], 8, "state is Field");
    assert_eq!(by_name("n").unwrap()["detail"], "int");
    assert_eq!(by_name("f").unwrap()["kind"], 12, "fn is Function");
    assert_eq!(by_name("f").unwrap()["detail"], "(x: int) -> int");
    assert_eq!(by_name("go").unwrap()["kind"], 6, "handler is Method");
    assert_eq!(by_name("go").unwrap()["detail"], "() -> int");

    // Locals and parameters are not document symbols.
    assert!(
        !symbols.iter().any(|s| s["name"] == "x"),
        "parameters must not appear as document symbols"
    );
    // Ranges and selection ranges are present and consistent.
    for symbol in symbols {
        assert_eq!(symbol["range"], symbol["selectionRange"]);
    }
}

#[test]
fn document_symbol_requires_an_open_document() {
    let mut srv = server();
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": "file:///missing.wings" } }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);

    // Missing uri parameter errors rather than panicking.
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "textDocument/documentSymbol",
        "params": {}
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);
}

#[test]
fn completion_includes_keywords_types_builtins_methods_and_visible_symbols() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // Complete inside `boot` of actor Main.
    let offset = TEXT.find("pair.a").unwrap();
    let completion = query_at(&mut srv, "textDocument/completion", TEXT, offset);
    assert_eq!(completion["result"]["isIncomplete"], false);
    let items = completion["result"]["items"].as_array().unwrap();

    for label in [
        // keywords
        "actor",
        "struct",
        "state",
        "on",
        "fn",
        "let",
        "if",
        "else",
        "while",
        "for",
        "in",
        "match",
        "self",
        "spawn",
        "null",
        "true",
        "false",
        // types
        "int",
        "bool",
        "str",
        "bytes",
        "pid",
        "req",
        "[int]",
        // builtin functions
        "gc",
        "spawn",
        "send_after",
        "monitor",
        "hostcall",
        "bytes::fill",
        // methods
        "len",
        "is_empty",
        "is_null",
        "head",
        "tail",
        "push",
        "at",
        "slice",
        "bytes",
        "set",
        "i64_at",
        "set_i64",
        "to_str",
        "ask",
        "tell",
        "cancel",
        // visible user symbols: actors, structs and in-scope state/locals
        "Helper",
        "Main",
        "Pair",
        "helper",
        "child",
        "pair",
        "boot",
    ] {
        assert!(
            items.iter().any(|item| item["label"] == label),
            "missing completion {label}"
        );
    }

    // Labels are unique and sorted for stable client presentation.
    let labels: Vec<&str> = items.iter().map(|i| i["label"].as_str().unwrap()).collect();
    let mut sorted = labels.clone();
    sorted.sort_unstable();
    assert_eq!(labels, sorted, "completion items must be sorted by label");
    let mut deduped = sorted.clone();
    deduped.dedup();
    assert_eq!(
        sorted.len(),
        deduped.len(),
        "completion labels must be unique"
    );

    // Kinds and details: user symbols carry their type as detail.
    let pair = items.iter().find(|i| i["label"] == "pair").unwrap();
    assert_eq!(pair["detail"], "Pair");
    assert_eq!(pair["kind"], 6);
    let actor = items.iter().find(|i| i["label"] == "Helper").unwrap();
    assert_eq!(actor["detail"], "pid<Helper>");
    assert_eq!(actor["kind"], 7);
    let keyword = items.iter().find(|i| i["label"] == "actor").unwrap();
    assert_eq!(keyword["kind"], 14);
    assert!(!items.iter().any(|item| item["label"] == "reply"));
    let builtin = items.iter().find(|i| i["label"] == "hostcall").unwrap();
    assert_eq!(builtin["kind"], 3);
    assert_eq!(builtin["detail"], "(str, bytes, int) -> bytes");
}

#[test]
fn completion_suggests_reply_only_as_a_handler_modifier() {
    let mut srv = server();
    let text = "actor P { on reply done(_: req, _: Reply<int>) {} }";
    open_clean(&mut srv, text);
    let start = text.find("reply").unwrap();
    for offset in [start, start + 2, start + "reply".len()] {
        let response = query_at(&mut srv, "textDocument/completion", text, offset);
        let items = response["result"]["items"].as_array().unwrap();
        assert!(items.iter().any(|item| item["label"] == "reply"));
    }
    let offset = text.find("done").unwrap() + "do".len();
    let response = query_at(&mut srv, "textDocument/completion", text, offset);
    let items = response["result"]["items"].as_array().unwrap();
    assert!(!items.iter().any(|item| item["label"] == "reply"));
}

#[test]
fn completion_hides_symbols_outside_the_current_scope() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // Inside `boot` of `Main`, Helper's internals are invisible.
    let offset = TEXT.find("pair.a").unwrap();
    let completion = query_at(&mut srv, "textDocument/completion", TEXT, offset);
    let items = completion["result"]["items"].as_array().unwrap();
    for hidden in ["double", "bump", "n", "local", "step"] {
        assert!(
            !items.iter().any(|item| item["label"] == hidden),
            "{hidden} must not be visible inside Main"
        );
    }

    // Inside `bump` of `Helper`, `double`/`step`/`local`/`n` are visible.
    let offset = TEXT.find("n = local").unwrap();
    let completion = query_at(&mut srv, "textDocument/completion", TEXT, offset);
    let items = completion["result"]["items"].as_array().unwrap();
    for visible in ["double", "bump", "n", "local", "step"] {
        assert!(
            items.iter().any(|item| item["label"] == visible),
            "{visible} must be visible inside bump"
        );
    }
    // But Main's state is not.
    assert!(!items.iter().any(|item| item["label"] == "helper"));
}

#[test]
fn completion_works_in_empty_documents_and_requires_open_documents() {
    let mut srv = server();
    open_clean(&mut srv, "");
    let completion = query_at(&mut srv, "textDocument/completion", "", 0);
    let items = completion["result"]["items"].as_array().unwrap();
    assert!(
        items.len() >= 40,
        "keywords/builtins alone: {}",
        items.len()
    );
    assert!(items.iter().any(|item| item["label"] == "actor"));

    let mut fresh = server();
    let completion = query(&mut fresh, "textDocument/completion", URI, 0, 0);
    assert_eq!(completion["error"]["code"], -32602);
}

#[test]
fn prepare_rename_reports_use_range_and_null_for_non_symbols() {
    let mut srv = server();
    let text =
        "actor Counter { state total = 0; on bump(d: int) -> int { total = total + d; total } }";
    open_clean(&mut srv, text);
    let use_offset = text.rfind("total").unwrap();
    let response = query_at(&mut srv, "textDocument/prepareRename", text, use_offset);
    assert_eq!(response["result"]["placeholder"], "total");
    // The returned range covers the use under the cursor, not the declaration.
    let start = response["result"]["range"]["start"]["character"]
        .as_u64()
        .unwrap() as usize;
    let end = response["result"]["range"]["end"]["character"]
        .as_u64()
        .unwrap() as usize;
    assert_eq!(&text[start..end], "total");
    assert_eq!(start, use_offset);

    // On a declaration the range covers the declaration span.
    let decl_offset = text.find("total").unwrap();
    let response = query_at(&mut srv, "textDocument/prepareRename", text, decl_offset);
    assert_eq!(response["result"]["placeholder"], "total");
    let start = response["result"]["range"]["start"]["character"]
        .as_u64()
        .unwrap() as usize;
    assert_eq!(start, decl_offset);

    // No symbol under the cursor: null.
    let brace = text.find('{').unwrap();
    let response = query_at(&mut srv, "textDocument/prepareRename", text, brace);
    assert_eq!(response["result"], Value::Null);
}

#[test]
fn rename_covers_references_across_handlers_and_accepts_underscore_names() {
    let mut srv = server();
    let text =
        "actor P { state n = 0; on inc -> int { n = n + 1; n } on dec -> int { n = n - 1; n } }";
    open_clean(&mut srv, text);
    let use_offset = text.rfind("n }").unwrap();
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, use_offset),
            "newName": "_count"
        }
    }));
    // `position` as a nested object value is what json! produces; validate edits.
    let edits = responses[0]["result"]["changes"][URI].as_array().unwrap();
    // 1 declaration + 6 uses (3 per handler).
    assert_eq!(edits.len(), 7, "{edits:?}");
    assert!(edits.iter().all(|e| e["newText"] == "_count"));
    // Edits cover exactly the identifier `n` everywhere and are ordered by position.
    let mut previous = 0usize;
    for edit in edits {
        let start = edit["range"]["start"]["character"].as_u64().unwrap() as usize;
        let end = edit["range"]["end"]["character"].as_u64().unwrap() as usize;
        assert_eq!(&text[start..end], "n");
        assert!(start >= previous, "edits must be position-ordered");
        previous = start;
    }
}

#[test]
fn rename_checks_collisions_and_reference_capture_without_rejecting_separate_scopes() {
    let cases = [
        (
            "actor P { state first = 1; state second = 2; on get -> int => first + second }",
            "first",
            "second",
            true,
        ),
        (
            "actor P { state first = 1; on get -> int { let total = 0; for second in [2] { total += first + second }; total } }",
            "first",
            "second",
            true,
        ),
        (
            "actor P { state first = 1; on get -> int { let total = 0; for second in [2] { total += first + second }; total } }",
            "second",
            "first",
            true,
        ),
        (
            "actor P { on get(first: int) -> int => first; on other(second: int) -> int => second }",
            "first",
            "second",
            false,
        ),
    ];
    for (text, old_name, new_name, rejects) in cases {
        let mut srv = server();
        open_clean(&mut srv, text);
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": URI },
                "position": position_json(text, text.find(old_name).unwrap()),
                "newName": new_name
            }
        }));
        if rejects {
            assert_eq!(responses[0]["error"]["code"], -32602, "{text}");
        } else {
            let edits = responses[0]["result"]["changes"][URI].as_array().unwrap();
            assert_eq!(edits.len(), 2, "{text}");
        }
    }
}

#[test]
fn rename_rejects_invalid_names_and_missing_new_name() {
    let mut srv = server();
    let text = "actor P { state n = 0; on get -> int => n }";
    open_clean(&mut srv, text);
    let use_offset = text.rfind('n').unwrap();

    // Missing or non-string newName.
    for extra in [json!({}), json!({ "newName": 42 })] {
        let mut params = json!({
            "textDocument": { "uri": URI },
            "position": position_json(text, use_offset),
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename", "params": params
        }));
        assert_eq!(responses[0]["error"]["code"], -32602, "{params}");
    }

    for bad in [
        "",
        "9lives",
        "while",
        "actor",
        "null",
        "true",
        "has-dash",
        "has space",
        "camelCase",
        "A",
    ] {
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": URI },
                "position": position_json(text, use_offset),
                "newName": bad
            }
        }));
        assert_eq!(responses[0]["error"]["code"], -32602, "newName {bad:?}");
    }

    for good in [
        "_x",
        "n2",
        "snake_case",
        "héllo",
        "日本語",
        "reply",
        "int",
        "gc",
        "fail",
    ] {
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": URI },
                "position": position_json(text, use_offset),
                "newName": good
            }
        }));
        assert!(
            responses[0].get("result").is_some(),
            "newName {good:?} must be accepted"
        );
    }
}

#[test]
fn rename_checks_reserved_names_in_the_target_namespace() {
    let mut srv = server();
    let text = "actor P { fn work() -> int => 1; on get -> int => work() }";
    open_clean(&mut srv, text);
    for (name, accepted) in [
        ("int", true),
        ("monitor", true),
        ("reply", true),
        ("fail", false),
    ] {
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": URI },
                "position": position_json(text, text.rfind("work").unwrap()),
                "newName": name
            }
        }));
        assert_eq!(
            responses[0].get("result").is_some(),
            accepted,
            "{responses:?}"
        );
    }
}

#[test]
fn rename_at_positions_without_symbols_returns_null() {
    let mut srv = server();
    let text = "actor P { state n = 0; on get -> int => n }";
    open_clean(&mut srv, text);
    let brace = text.find('{').unwrap();
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, brace),
            "newName": "fine"
        }
    }));
    assert_eq!(responses[0]["result"], Value::Null);
}

#[test]
fn queries_use_the_latest_document_version() {
    let mut srv = server();
    open_clean(&mut srv, "actor P { state n = 0; on get -> int => n }");
    // Replace the document: the old state `n` no longer exists, `m` does.
    let updated = "actor P { state m = 0; on get -> int => m }";
    srv.handle(&notification(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": 2 }, "contentChanges": [{ "text": updated }] }),
    ));
    let offset = updated.rfind('m').unwrap();
    let hover = query_at(&mut srv, "textDocument/hover", updated, offset);
    assert_eq!(hover["result"]["contents"]["value"], "m: int");
}

#[test]
fn queries_reject_invalid_positions_and_unopened_documents() {
    let mut srv = server();
    let text = "actor P { state n = 0; on get -> int => \"\u{1F600}\".len() + n }";
    open_clean(&mut srv, text);

    // Unopened document.
    let hover = query(&mut srv, "textDocument/hover", "file:///nope.wings", 0, 0);
    assert_eq!(hover["error"]["code"], -32602);

    // Out-of-range line and column.
    assert_eq!(
        query(&mut srv, "textDocument/hover", URI, 999, 0)["error"]["code"],
        -32602
    );
    assert_eq!(
        query(&mut srv, "textDocument/hover", URI, 0, 99999)["error"]["code"],
        -32602
    );

    // Missing position or uri fields.
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover",
        "params": { "textDocument": { "uri": URI } }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover",
        "params": { "position": { "line": 0, "character": 0 } }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);

    // Negative coordinates do not parse as u32 positions.
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover",
        "params": { "textDocument": { "uri": URI }, "position": { "line": -1, "character": 0 } }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);

    // A position in the middle of a surrogate pair is not a valid UTF-16 boundary.
    let emoji_byte = text.find('\u{1F600}').unwrap();
    let emoji_pos = position_of(text, emoji_byte);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": emoji_pos.line, "character": emoji_pos.character + 1 }
        }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);

    // The position one past the end of the line is out of bounds, the exact end is valid.
    let line_len = text.encode_utf16().count() as u32;
    assert_eq!(
        query(&mut srv, "textDocument/hover", URI, 0, line_len + 1)["error"]["code"],
        -32602
    );
    let at_end = query(&mut srv, "textDocument/hover", URI, 0, line_len);
    assert!(
        at_end.get("error").is_none(),
        "end-of-line must be a valid position"
    );
    assert_eq!(at_end["result"], Value::Null, "no symbol at end of line");
}

#[test]
fn rename_expands_struct_field_shorthand_and_prepare_rename_handles_end_offset() {
    let mut srv = server();
    let text = "actor P { struct Point { x: int } on f(x: int) -> Point => Point { x } }";
    open_clean(&mut srv, text);

    let shorthand_use = text.rfind('x').unwrap();
    let prepare_at_end = query_at(
        &mut srv,
        "textDocument/prepareRename",
        text,
        shorthand_use + 1,
    );
    assert_eq!(
        prepare_at_end["result"]["range"]["start"]["character"],
        shorthand_use as u32
    );

    let responses = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, shorthand_use),
            "newName": "val"
        }
    }));
    let edits = responses[0]["result"]["changes"][URI].as_array().unwrap();
    assert!(
        edits.iter().any(|edit| edit["newText"] == "x: val"),
        "expected shorthand rename expansion, got: {edits:?}"
    );
}

#[test]
fn references_from_a_use_list_the_declaration_first() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    // Querying from a use still reports the declaration as the first location,
    // followed by the uses in document order.
    let use_offset = TEXT.find("+ n").unwrap() + 2;
    let use_pos = position_of(TEXT, use_offset);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": use_pos.line, "character": use_pos.character },
            "context": { "includeDeclaration": true }
        }
    }));
    let locations = responses[0]["result"].as_array().unwrap();
    let decl_offset = TEXT.find("state n").unwrap() + "state ".len();
    let decl_pos = position_of(TEXT, decl_offset);
    assert_eq!(
        locations[0]["range"]["start"],
        json!({ "line": decl_pos.line, "character": decl_pos.character }),
        "declaration must come first: {locations:?}"
    );
    let starts: Vec<u64> = locations
        .iter()
        .map(|loc| {
            loc["range"]["start"]["line"].as_u64().unwrap() * 1000
                + loc["range"]["start"]["character"].as_u64().unwrap()
        })
        .collect();
    let mut sorted = starts.clone();
    sorted.sort_unstable();
    assert_eq!(starts, sorted, "locations must be in document order");
}

#[test]
fn rename_to_the_same_name_returns_empty_edits() {
    let mut srv = server();
    let text = "actor P { state n = 0; on get -> int => n }";
    open_clean(&mut srv, text);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, text.rfind('n').unwrap()),
            "newName": "n"
        }
    }));
    assert_eq!(
        responses[0]["result"]["changes"][URI],
        json!([]),
        "renaming to the current name must be a successful no-op"
    );
}

#[test]
fn definition_at_a_declaration_returns_the_declaration_itself() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let decl_offset = TEXT.find("let local").unwrap() + 4;
    let definition = query_at(&mut srv, "textDocument/definition", TEXT, decl_offset);
    let decl_pos = position_of(TEXT, decl_offset);
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({ "line": decl_pos.line, "character": decl_pos.character })
    );
}

#[test]
fn rename_rejects_wildcard_and_lowercase_type_names() {
    let mut srv = server();
    let text = "actor P { struct Point { x: int } on f(x: int) -> Point => Point { x } }";
    open_clean(&mut srv, text);

    let x_pos = text.rfind('x').unwrap();
    // Renaming any symbol to `_` is rejected.
    let bad_wildcard = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, x_pos),
            "newName": "_"
        }
    }));
    assert_eq!(bad_wildcard[0]["error"]["code"], -32602);

    // Renaming a struct to a lowercase name (which breaks `Point { x }`) is rejected.
    let struct_pos = text.find("Point").unwrap();
    let bad_struct = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(text, struct_pos),
            "newName": "point"
        }
    }));
    assert_eq!(bad_struct[0]["error"]["code"], -32602);
}
