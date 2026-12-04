#![allow(dead_code)] // shared helpers: each test binary uses a subset
//! Shared helpers for wings-lsp integration tests.

use serde_json::{Value, json};
use wings_lsp::Server;
use wings_source::{Position, SourceFile, SourceId};

pub const URI: &str = "file:///test.wings";

/// A server that has completed the `initialize`/`initialized` handshake.
pub fn server() -> Server {
    let mut server = Server::default();
    let responses = server.handle(&request(json!(1), "initialize", json!({})));
    assert_eq!(responses.len(), 1);
    assert!(responses[0].get("result").is_some());
    server.handle(&notification("initialized", json!({})));
    server
}

pub fn request(id: Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// Opens `text` at `uri` with the given version and returns the emitted responses.
pub fn open(server: &mut Server, uri: &str, version: i64, text: &str) -> Vec<Value> {
    server.handle(&notification(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "version": version, "text": text } }),
    ))
}

/// Opens `text` at the default `URI` and asserts the document has no diagnostics.
pub fn open_clean(server: &mut Server, text: &str) {
    let responses = open(server, URI, 1, text);
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["params"]["diagnostics"],
        json!([]),
        "expected clean diagnostics for: {text}"
    );
}

pub fn change(server: &mut Server, version: i64, changes: Value) -> Vec<Value> {
    server.handle(&notification(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": changes }),
    ))
}

/// Sends a positional query (`hover`, `definition`, ...) and returns the whole response.
pub fn query(server: &mut Server, method: &str, uri: &str, line: u32, character: u32) -> Value {
    let responses = server.handle(&request(
        json!("query"),
        method,
        json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } }),
    ));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], "query");
    responses.into_iter().next().unwrap()
}

/// Sends a positional query at the byte `offset` within `text` (converted to UTF-16 line/character).
pub fn query_at(server: &mut Server, method: &str, text: &str, offset: usize) -> Value {
    let position = position_of(text, offset);
    query(server, method, URI, position.line, position.character)
}

/// Converts a byte offset in `text` to an LSP UTF-16 position.
pub fn position_of(text: &str, offset: usize) -> Position {
    SourceFile::new(SourceId(0), text).position(offset).unwrap()
}

/// Converts a byte offset in `text` to a JSON `{ "line", "character" }` position object.
pub fn position_json(text: &str, offset: usize) -> Value {
    let position = position_of(text, offset);
    json!({ "line": position.line, "character": position.character })
}

/// Asserts that `diagnostics` (a `publishDiagnostics` params array) contains `code`.
pub fn has_code(diagnostics: &Value, code: &str) -> bool {
    diagnostics
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["code"] == code)
}

/// Collects the diagnostic codes published for `text`.
pub fn codes_for(text: &str) -> Vec<String> {
    let mut server = server();
    let responses = open(&mut server, URI, 1, text);
    responses[0]["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["code"].as_str().unwrap().to_owned())
        .collect()
}
