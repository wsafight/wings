//! Tests for document synchronization: didOpen, didChange, didClose, versioning.

mod support;

use serde_json::{Value, json};
use wings_lsp::Server;

use support::{URI, change, codes_for, has_code, notification, open, open_clean, query, server};

const VALID: &str = "actor P { state n = 0; on get -> int => n }";
const BROKEN: &str = "actor P { state n: int = false }";

#[test]
fn didopen_publishes_diagnostics_with_uri_version_and_severity() {
    let mut srv = server();
    let responses = open(&mut srv, URI, 3, BROKEN);
    assert_eq!(responses.len(), 1);
    let params = &responses[0]["params"];
    assert_eq!(responses[0]["method"], "textDocument/publishDiagnostics");
    assert_eq!(params["uri"], URI);
    assert_eq!(params["version"], 3);
    let diagnostics = params["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["severity"], 1);
    assert_eq!(diagnostics[0]["source"], "wings");
    assert!(diagnostics[0]["message"].is_string());
    assert!(diagnostics[0]["range"]["start"].is_object());
}

#[test]
fn empty_and_comment_only_documents_have_no_diagnostics_and_no_symbols() {
    for text in [
        "",
        "\n\n\n",
        "// a slash comment\n",
        "// first\n// second\n//bag",
    ] {
        let mut srv = server();
        let responses = open(&mut srv, URI, 1, text);
        assert_eq!(responses[0]["params"]["diagnostics"], json!([]), "{text:?}");

        let symbols = srv.handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
            "params": { "textDocument": { "uri": URI } }
        }));
        assert_eq!(symbols[0]["result"], json!([]), "{text:?}");
    }
}

#[test]
fn didchange_with_equal_or_stale_version_is_ignored() {
    let mut srv = server();
    open(&mut srv, URI, 5, BROKEN);
    // Equal version: ignored entirely (no republish).
    assert!(change(&mut srv, 5, json!([{ "text": VALID }])).is_empty());
    // Stale version: ignored.
    assert!(change(&mut srv, 2, json!([{ "text": VALID }])).is_empty());
    // The document content must still be the broken one: query a newer valid
    // change and observe that fixing the text now requires version > 5.
    let responses = change(&mut srv, 6, json!([{ "text": VALID }]));
    assert_eq!(responses[0]["params"]["diagnostics"], json!([]));
    assert_eq!(responses[0]["params"]["version"], 6);
}

#[test]
fn reopening_document_with_newer_version_reanalyzes() {
    let mut srv = server();
    open(&mut srv, URI, 1, VALID);
    let responses = open(&mut srv, URI, 2, BROKEN);
    assert!(has_code(&responses[0]["params"]["diagnostics"], "T005"));
    // A re-open with a stale version is ignored like any stale update.
    assert!(open(&mut srv, URI, 1, VALID).is_empty());
}

#[test]
fn didchange_uses_last_full_text_change_and_ignores_incremental_edits() {
    let mut srv = server();
    open_clean(&mut srv, VALID);

    // Incremental (ranged) edits are not supported: the whole change is ignored.
    assert!(
        change(
            &mut srv,
            2,
            json!([{ "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "text": "x" }])
        )
        .is_empty()
    );
    // Mixed batches (any ranged change) are ignored too.
    assert!(
        change(
            &mut srv,
            2,
            json!([{ "text": BROKEN }, { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } }, "text": "y" }])
        )
        .is_empty()
    );

    // With multiple full-text changes the last one wins.
    let responses = change(
        &mut srv,
        2,
        json!([{ "text": "actor P {" }, { "text": BROKEN }]),
    );
    assert_eq!(responses.len(), 1);
    assert!(has_code(&responses[0]["params"]["diagnostics"], "T005"));

    // An empty change list or changes without text are ignored.
    assert!(change(&mut srv, 3, json!([])).is_empty());
    assert!(change(&mut srv, 3, json!([{}])).is_empty());
    // Version 3 was never consumed, so it can still be used.
    assert_eq!(
        change(&mut srv, 3, json!([{ "text": VALID }]))[0]["params"]["version"],
        3
    );
}

#[test]
fn didchange_for_unopened_document_is_ignored() {
    let mut srv = server();
    assert!(
        change(&mut srv, 1, json!([{ "text": VALID }])).is_empty(),
        "change before open must not create the document"
    );
    // Still not open: queries keep failing.
    let hover = query(&mut srv, "textDocument/hover", URI, 0, 0);
    assert_eq!(hover["error"]["code"], -32602);
}

#[test]
fn didclose_clears_diagnostics_and_forgets_the_document() {
    let mut srv = server();
    open(&mut srv, URI, 1, BROKEN);

    let responses = srv.handle(&notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    ));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["params"]["uri"], URI);
    assert_eq!(responses[0]["params"]["diagnostics"], json!([]));
    // Close clears do not carry a version.
    assert!(responses[0]["params"].get("version").is_none());

    // The document is gone: queries and further changes fail or are ignored.
    let hover = query(&mut srv, "textDocument/hover", URI, 0, 0);
    assert_eq!(hover["error"]["code"], -32602);
    assert!(change(&mut srv, 2, json!([{ "text": VALID }])).is_empty());

    // Closing the same (or a never-opened) document is not an error.
    let responses = srv.handle(&notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    ));
    assert_eq!(responses[0]["params"]["diagnostics"], json!([]));
}

#[test]
fn didopen_with_non_integer_version_or_non_string_text_is_ignored() {
    let mut srv = server();
    for params in [
        json!({ "textDocument": { "uri": URI, "version": 1.5, "text": VALID } }),
        json!({ "textDocument": { "uri": URI, "version": "1", "text": VALID } }),
        json!({ "textDocument": { "uri": URI, "version": 1, "text": 42 } }),
    ] {
        let label = params.to_string();
        assert!(
            srv.handle(&notification("textDocument/didOpen", params))
                .is_empty(),
            "{label}"
        );
    }
    // Nothing was ever registered.
    let hover = query(&mut srv, "textDocument/hover", URI, 0, 0);
    assert_eq!(hover["error"]["code"], -32602);
    // Version 1 was never consumed, so a valid open at version 1 still works.
    let responses = open(&mut srv, URI, 1, BROKEN);
    assert_eq!(responses.len(), 1);
    assert!(has_code(&responses[0]["params"]["diagnostics"], "T005"));
}

#[test]
fn didchange_to_empty_text_clears_diagnostics() {
    let mut srv = server();
    open(&mut srv, URI, 1, BROKEN);
    // A full-text change to the empty document is a valid update: errors clear.
    let responses = change(&mut srv, 2, json!([{ "text": "" }]));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["params"]["diagnostics"], json!([]));
    assert_eq!(responses[0]["params"]["version"], 2);
}

#[test]
fn malformed_sync_notifications_are_dropped_silently() {
    let mut srv = server();
    // didOpen missing uri / version / text
    for params in [
        json!({ "textDocument": { "version": 1, "text": VALID } }),
        json!({ "textDocument": { "uri": URI, "text": VALID } }),
        json!({ "textDocument": { "uri": URI, "version": 1 } }),
        json!({}),
    ] {
        assert!(
            srv.handle(&notification("textDocument/didOpen", params))
                .is_empty()
        );
    }
    // Nothing was ever registered.
    let hover = query(&mut srv, "textDocument/hover", URI, 0, 0);
    assert_eq!(hover["error"]["code"], -32602);

    // didClose without a uri is dropped and does not crash.
    assert!(
        srv.handle(&notification("textDocument/didClose", json!({})))
            .is_empty()
    );
}

#[test]
fn documents_are_tracked_independently_per_uri() {
    let mut srv = server();
    const OTHER: &str = "file:///other.wings";
    open(&mut srv, URI, 1, BROKEN);
    open(&mut srv, OTHER, 1, VALID);

    // Versions do not interfere across documents: version 1 of OTHER does not
    // conflict with anything, and updating OTHER does not touch URI's errors.
    let responses = change(&mut srv, 2, json!([{ "text": "actor P {" }]));
    assert_eq!(responses[0]["params"]["uri"], URI);

    // URI now has syntax errors; OTHER remains valid and hoverable.
    let text = VALID;
    let offset = text.find('n').unwrap() as u32;
    let hover = query(&mut srv, "textDocument/hover", OTHER, 0, offset);
    assert_eq!(hover["result"]["contents"]["value"], "n: int");

    // Closing one leaves the other intact.
    srv.handle(&notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    ));
    let hover = query(&mut srv, "textDocument/hover", OTHER, 0, offset);
    assert!(hover.get("result").is_some());
}

#[test]
fn unicode_content_positions_are_reported_in_utf16_columns() {
    // The string literal "😀" spans 4 UTF-16 units (quote, emoji as a surrogate
    // pair, quote) but 6 bytes; diagnostics must use UTF-16 columns.
    let text = "actor P {\n  state bad: int = \"\u{1F600}\"\n}";
    let mut srv = server();
    let responses = open(&mut srv, URI, 1, text);
    let diagnostics = responses[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    let range = &diagnostics[0]["range"];
    assert_eq!(range["start"]["line"], 1);
    let width =
        range["end"]["character"].as_u64().unwrap() - range["start"]["character"].as_u64().unwrap();
    assert_eq!(
        width, 4,
        "string literal must measure 4 UTF-16 units, not 6 bytes"
    );

    // CJK text: each character is one UTF-16 unit but three bytes.
    let cjk = "actor P {\n  state bad: int = \"中文\"\n}";
    let mut srv2 = server();
    let responses = open(&mut srv2, URI, 1, cjk);
    let diagnostics = responses[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1);
    let range = &diagnostics[0]["range"];
    let width =
        range["end"]["character"].as_u64().unwrap() - range["start"]["character"].as_u64().unwrap();
    assert_eq!(
        width, 4,
        "two CJK chars plus quotes must measure 4 UTF-16 units, not 8 bytes"
    );
}

#[test]
fn crlf_line_endings_are_indexed_correctly() {
    let text = "actor P {\r\n  state n = 0\r\n  on get -> int => n\r\n}\r\n";
    let mut srv = server();
    open_clean(&mut srv, text);
    // The use of `n` is on line 2.
    let line2 = text.lines().nth(2).unwrap();
    let column = line2.rfind('n').unwrap() as u32;
    let hover = query(&mut srv, "textDocument/hover", URI, 2, column);
    assert_eq!(hover["result"]["contents"]["value"], "n: int");
}

#[test]
fn updates_after_close_and_reopen_start_fresh() {
    let mut srv = server();
    open(&mut srv, URI, 10, VALID);
    srv.handle(&notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    ));
    // Version numbering restarts with the document: a lower version is fine again.
    let responses = open(&mut srv, URI, 1, BROKEN);
    assert_eq!(responses.len(), 1);
    assert!(has_code(&responses[0]["params"]["diagnostics"], "T005"));
}

#[test]
fn analysis_recovers_errors_introduced_and_fixed_across_changes() {
    let mut srv = server();
    assert_eq!(codes_for("actor P { state n = 0 }"), Vec::<String>::new());
    open_clean(&mut srv, "actor P { state n = 0 }");
    // Introduce an error, then fix it: diagnostics must follow each version.
    let broken = change(
        &mut srv,
        2,
        json!([{ "text": "actor P { state n: int = \"x\" }" }]),
    );
    assert!(has_code(&broken[0]["params"]["diagnostics"], "T005"));
    let fixed = change(&mut srv, 3, json!([{ "text": "actor P { state n = 0 }" }]));
    assert_eq!(fixed[0]["params"]["diagnostics"], json!([]));
}

#[test]
fn nonstandard_message_shapes_do_not_panic() {
    let mut srv = server();
    for message in [
        json!(null),
        json!(42),
        json!("text"),
        json!([]),
        json!({ "jsonrpc": "2.0" }),
        json!({ "jsonrpc": "2.0", "method": 42 }),
    ] {
        // Must not panic; responses (if any) are structured errors.
        let responses = Server::handle(&mut srv, &message);
        for response in &responses {
            assert!(response.get("error").is_some(), "{message} -> {response}");
        }
    }
    // The server is still usable afterwards.
    open_clean(&mut srv, VALID);
    assert!(matches!(srv.handle(&notification("exit", Value::Null)), ref r if r.is_empty()));
}
