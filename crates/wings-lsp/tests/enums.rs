//! Tests for enum declarations, variants, and qualified paths across
//! hover, definition, references, documentSymbol, completion, and rename.

mod support;

use serde_json::{Value, json};

use support::{URI, open_clean, position_json, position_of, query_at, server};

const TEXT: &str = "enum Color { Red, Green }\nactor P { state c = Color::Red; on get -> int { match c { Color::Red => 1, _ => 0 } } }";

#[test]
fn hover_covers_enum_variants_and_qualified_enum_names() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);

    // Variant declaration, variant use in a constructor, and variant use in a
    // match pattern all report the qualified name with the enum type. For the
    // qualified paths the skip lands on the variant name past `Color::`.
    let cases: &[(&str, usize)] = &[
        ("Red, Green", 0),    // declaration
        ("Color::Red;", 7),   // constructor use
        ("Color::Red =>", 7), // match pattern use
    ];
    for (needle, skip) in cases {
        let offset = TEXT.find(needle).unwrap() + skip;
        let hover = query_at(&mut srv, "textDocument/hover", TEXT, offset);
        assert_eq!(
            hover["result"]["contents"]["value"],
            json!("Color::Red: Color"),
            "hover at {needle:?}"
        );
    }

    // The enum name in a qualified path hovers as the enum type itself.
    let offset = TEXT.find("Color::Red;").unwrap();
    let hover = query_at(&mut srv, "textDocument/hover", TEXT, offset);
    assert_eq!(hover["result"]["contents"]["value"], json!("Color: Color"));
}

#[test]
fn definition_jumps_from_variant_uses_and_qualified_names_to_declarations() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);

    // A variant use in the match pattern jumps to the variant declaration.
    let use_offset = TEXT.rfind("Red").unwrap();
    let definition = query_at(&mut srv, "textDocument/definition", TEXT, use_offset);
    let decl_pos = position_of(TEXT, TEXT.find("Red").unwrap());
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({ "line": decl_pos.line, "character": decl_pos.character }),
        "variant use must resolve to the variant declaration"
    );

    // The enum name in a qualified path jumps to the enum declaration.
    let use_offset = TEXT.find("Color::Red;").unwrap();
    let definition = query_at(&mut srv, "textDocument/definition", TEXT, use_offset);
    let decl_pos = position_of(TEXT, TEXT.find("Color").unwrap());
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({ "line": decl_pos.line, "character": decl_pos.character }),
        "qualified enum name must resolve to the enum declaration"
    );
}

#[test]
fn references_on_a_variant_cover_declaration_and_all_uses() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let use_offset = TEXT.rfind("Red").unwrap();
    let pos = position_of(TEXT, use_offset);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": pos.line, "character": pos.character },
            "context": { "includeDeclaration": true }
        }
    }));
    let locations = responses[0]["result"].as_array().unwrap();
    assert_eq!(locations.len(), 3, "1 declaration + 2 uses: {locations:?}");
    assert!(locations.iter().all(|loc| loc["uri"] == URI));
}

#[test]
fn document_symbol_lists_enums_but_not_their_variants() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": URI } }
    }));
    let symbols = responses[0]["result"].as_array().unwrap();
    let color = symbols
        .iter()
        .find(|symbol| symbol["name"] == "Color")
        .expect("enum must be a document symbol");
    assert_eq!(color["kind"], 10, "enum is Enum");
    assert_eq!(color["detail"], "Color");
    assert!(
        !symbols.iter().any(|symbol| symbol["name"] == "Red"),
        "variants are not document symbols: {symbols:?}"
    );
}

#[test]
fn completion_offers_enum_types_but_not_their_variants() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let offset = TEXT.rfind("_ => 0").unwrap();
    let completion = query_at(&mut srv, "textDocument/completion", TEXT, offset);
    let items = completion["result"]["items"].as_array().unwrap();
    let color = items
        .iter()
        .find(|item| item["label"] == "Color")
        .expect("enum type must be completable");
    assert_eq!(color["kind"], 7, "enum completion is a Class-like type");
    for variant in ["Red", "Green"] {
        assert!(
            !items.iter().any(|item| item["label"] == variant),
            "variant {variant} is not offered unqualified: {items:?}"
        );
    }
}

#[test]
fn prepare_rename_on_a_variant_covers_only_the_variant_name() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let use_offset = TEXT.rfind("Red").unwrap();
    let line_start = TEXT[..use_offset].rfind('\n').unwrap() + 1;
    let response = query_at(&mut srv, "textDocument/prepareRename", TEXT, use_offset);
    let range = &response["result"]["range"];
    let start = range["start"]["character"].as_u64().unwrap() as usize;
    let end = range["end"]["character"].as_u64().unwrap() as usize;
    assert_eq!(
        end - start,
        3,
        "prepareRename range must cover the unqualified variant name"
    );
    assert_eq!(range["start"]["line"], 1);
    assert_eq!(
        start,
        use_offset - line_start,
        "the range starts at the use under the cursor"
    );
}

#[test]
fn rename_rejects_lowercase_variant_names() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(TEXT, TEXT.find("Red").unwrap()),
            "newName": "crimson"
        }
    }));
    assert_eq!(responses[0]["error"]["code"], -32602);
}

#[test]
fn rename_enum_variant_rewrites_declaration_and_uses() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(TEXT, TEXT.find("Red").unwrap()),
            "newName": "Crimson"
        }
    }));
    let edits = responses[0]["result"]["changes"][URI]
        .as_array()
        .expect("variant rename must produce edits");
    assert_eq!(edits.len(), 3, "1 declaration + 2 uses: {edits:?}");
    assert!(edits.iter().all(|edit| edit["newText"] == "Crimson"));
}

#[test]
fn rename_enum_rewrites_declaration_and_qualified_paths() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": position_json(TEXT, TEXT.find("Color").unwrap()),
            "newName": "Hue"
        }
    }));
    let edits = responses[0]["result"]["changes"][URI]
        .as_array()
        .expect("enum rename must produce edits");
    assert!(
        edits.iter().all(|edit| edit["newText"] == "Hue"),
        "{edits:?}"
    );
    assert_eq!(
        edits.len(),
        3,
        "1 declaration + 2 qualified uses: {edits:?}"
    );
}

#[test]
fn hover_on_enum_keyword_and_match_punctuation_is_null() {
    let mut srv = server();
    open_clean(&mut srv, TEXT);
    for (needle, skip) in [("enum Color", 0usize), ("match c", 0), ("{ Red,", 0)] {
        let offset = TEXT.find(needle).unwrap() + skip;
        let hover = query_at(&mut srv, "textDocument/hover", TEXT, offset);
        assert_eq!(hover["result"], Value::Null, "hover at {needle:?}");
    }
}
