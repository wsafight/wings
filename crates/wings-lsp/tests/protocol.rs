use std::io::{self, BufReader, Cursor, Write};

use serde_json::{Value, json};
use wings_lsp::{Server, run};

const URI: &str = "file:///test.wings";
const VALID: &str = "actor P { state n = 0; on get -> int => n }";

#[test]
fn structs_share_state_and_local_hover_and_type_errors() {
    let mut server = server();
    let text = r#"actor P { struct Profile { name: str, count: int } state profile = Profile { name: "中", count: 7 }; on read -> int { let saved = profile; saved.count } }"#;
    assert_eq!(
        open(&mut server, URI, 1, text)[0]["params"]["diagnostics"],
        json!([])
    );
    let offset = text.rfind("saved").unwrap() as u32;
    assert_eq!(
        query(&mut server, "textDocument/hover", URI, 0, offset)["result"]["contents"]["value"],
        "saved: Profile"
    );
    let invalid = text.replace("saved.count", "saved.missing");
    assert!(
        open(&mut server, URI, 2, &invalid)[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "T019")
    );
}

#[test]
fn string_and_list_values_share_hover_completion_and_diagnostics() {
    let mut server = server();
    let text = r#"actor P { state text = "Aé😀"; state xs: [int] = [1, 2]; on read -> int => text.slice(1, 2).len() + xs.head() }"#;
    assert_eq!(
        open(&mut server, URI, 1, text)[0]["params"]["diagnostics"],
        json!([])
    );
    let offset = text.rfind("text").unwrap() as u32;
    let pos = wings_source::SourceFile::new(wings_source::SourceId(0), text)
        .position(offset as usize)
        .unwrap();
    assert_eq!(
        query(
            &mut server,
            "textDocument/hover",
            URI,
            pos.line,
            pos.character
        )["result"]["contents"]["value"],
        "text: str"
    );
    let xs_offset = text.rfind("xs").unwrap() as u32;
    let xs_pos = wings_source::SourceFile::new(wings_source::SourceId(0), text)
        .position(xs_offset as usize)
        .unwrap();
    assert_eq!(
        query(
            &mut server,
            "textDocument/hover",
            URI,
            xs_pos.line,
            xs_pos.character
        )["result"]["contents"]["value"],
        "xs: [int]"
    );

    let completion = query(
        &mut server,
        "textDocument/completion",
        URI,
        pos.line,
        pos.character,
    );
    let items = completion["result"]["items"].as_array().unwrap();
    for label in [
        "actor",
        "struct",
        "match",
        "for",
        "str",
        "[int]",
        "bytes::fill",
        "slice",
        "ask",
        "cancel",
        "gc",
    ] {
        assert!(
            items.iter().any(|item| item["label"] == label),
            "missing completion {label}"
        );
    }

    let invalid = "actor P { on get -> str => b\"raw\" }";
    assert!(
        open(&mut server, URI, 2, invalid)[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "T005")
    );
}

#[test]
fn request_and_reply_handlers_share_definitions_and_hover() {
    for (ty, literal) in [
        ("bool", "false"),
        ("()", "()"),
        ("[int]", "[1, 2]"),
        ("bytes", "b\"a\""),
        ("str", "\"ok\""),
    ] {
        let mut typed_server = server();
        let text = format!(
            "actor P {{ state n = 0; on start {{ let id = self.ask(get_val, timeout: 1_000, then: done); id.cancel() }} on get_val -> {ty} => {literal}; on reply done(id: req, res: Reply<{ty}>) {{ match res {{ Reply::Ok(value) => {{ let saved = value }}, _ => {{}} }} }} }}"
        );
        assert_eq!(
            open(&mut typed_server, URI, 1, &text)[0]["params"]["diagnostics"],
            json!([])
        );
        let offset = text.rfind("value").unwrap() as u32;
        assert_eq!(
            query(&mut typed_server, "textDocument/hover", URI, 0, offset)["result"]["contents"]["value"],
            format!("value: {ty}")
        );
        let done_ref = text.find("then: done").unwrap() + "then: ".len();
        assert_eq!(
            query(
                &mut typed_server,
                "textDocument/definition",
                URI,
                0,
                done_ref as u32
            )["result"]["range"]["start"]["character"],
            text.rfind("done").unwrap()
        );

        let mut mismatch_server = server();
        let mismatched = text.replace(&format!("Reply<{ty}>"), "Reply<int>");
        let diagnostics = open(&mut mismatch_server, URI, 1, &mismatched);
        assert!(
            diagnostics[0]["params"]["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["code"] == "T005")
        );
    }
}

#[test]
fn function_calls_share_signature_definition_and_keyword_completion() {
    let mut server = server();
    let text = "actor P { fn twice(value: int) -> int => value + value; state n = 0; on get -> int => twice(n) }";
    let diagnostics = open(&mut server, URI, 1, text);
    assert!(
        diagnostics[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let offset = text.rfind("twice(n)").unwrap() as u32;
    let hover = query(&mut server, "textDocument/hover", URI, 0, offset);
    assert_eq!(
        hover["result"]["contents"]["value"],
        "twice: (value: int) -> int"
    );
    let definition = query(&mut server, "textDocument/definition", URI, 0, offset);
    assert_eq!(
        definition["result"]["range"]["start"]["character"],
        text.find("twice").unwrap()
    );
}

#[test]
fn initialize_lifecycle_utf16_diagnostics_and_version_ordering_hold() {
    let mut uninit = Server::default();
    let pre = uninit.handle(&request(json!(1), "textDocument/hover", json!({})));
    assert_eq!(pre[0]["error"]["code"], -32002);

    let mut srv = server();
    let source = "actor P {\n  state tag = \"😀\"\n  state bad: int = false\n}";
    let opened = open(&mut srv, URI, 5, source);
    let diags = opened[0]["params"]["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0]["code"], "T005");
    assert_eq!(diags[0]["range"]["start"]["line"], 2);

    // Stale version ignored
    assert!(
        change(&mut srv, 4, json!([{ "text": VALID }])).is_empty(),
        "stale version should be ignored"
    );
    // Newer version clears diagnostics
    let updated = change(&mut srv, 6, json!([{ "text": VALID }]));
    assert_eq!(updated[0]["params"]["diagnostics"], json!([]));

    // Close clears diagnostics
    let closed = srv.handle(&notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": URI } }),
    ));
    assert_eq!(closed[0]["params"]["diagnostics"], json!([]));
}

#[test]
fn clean_shutdown_and_exit_return_true() {
    let (clean, responses) = exchange(&[
        request(json!(1), "initialize", json!({})),
        notification("initialized", json!({})),
        request(json!(2), "shutdown", Value::Null),
        notification("exit", Value::Null),
    ]);
    assert!(clean);
    assert_eq!(responses.len(), 2);
}

#[test]
fn eof_is_not_a_clean_exit_even_after_shutdown() {
    assert!(!exchange(&[]).0);
    assert!(
        !exchange(&[
            request(json!(1), "initialize", json!({})),
            request(json!(2), "shutdown", Value::Null)
        ])
        .0
    );
}

#[test]
fn framing_counts_utf8_bytes_and_handles_one_byte_read_buffers() {
    let message = request(json!("请求😀"), "initialize", json!({"label": "中文😀"}));
    let input = frame(&message);
    let reader = BufReader::with_capacity(1, Cursor::new(input));
    let mut output = Vec::new();
    assert!(!run(reader, &mut output).unwrap());
    let messages = decode_frames(&output);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["id"], "请求😀");
}

#[test]
fn framing_accepts_case_insensitive_length_extra_headers_and_lf() {
    let message = request(json!(1), "initialize", json!({}));
    let body = serde_json::to_vec(&message).unwrap();
    let mut input = format!(
        "content-length: {}\nContent-Type: application/vscode-jsonrpc; charset=utf-8\n\n",
        body.len()
    )
    .into_bytes();
    input.extend(body);
    let mut output = Vec::new();
    assert!(!run(Cursor::new(input), &mut output).unwrap());
    assert_eq!(decode_frames(&output)[0]["id"], 1);
}

#[test]
fn malformed_or_oversized_headers_and_invalid_json_are_rejected() {
    for input in [
        b"\r\n".to_vec(),
        b"Bad header\r\n\r\n".to_vec(),
        b"Content-Length: nope\r\n\r\n".to_vec(),
        b"Content-Length: -1\r\n\r\n".to_vec(),
        b"Content-Length: 2\r\ncontent-length: 2\r\n\r\n{}".to_vec(),
        b"Content-Length: 8388609\r\n\r\n".to_vec(),
        b"Content-Length: 0\r\n\r\n".to_vec(),
        b"Content-Length: 1\r\n\r\n{".to_vec(),
        b"Content-Length: 1\r\n\r\n\xff".to_vec(),
        b"\xff: 1\r\n\r\n".to_vec(),
        vec![b'x'; 8193],
    ] {
        let error = run(Cursor::new(input), Vec::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    }
}

#[test]
fn truncated_header_and_body_report_unexpected_eof() {
    for input in [
        b"Content-Length: 2".as_slice(),
        b"Content-Length: 2\r\n",
        b"Content-Length: 2\r\n\r\n{",
    ] {
        let error = run(Cursor::new(input), Vec::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
}

struct BrokenWriter;

impl Write for BrokenWriter {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed output"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn transport_propagates_output_errors() {
    let input = frame(&request(json!(1), "initialize", json!({})));
    let error = run(Cursor::new(input), BrokenWriter).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
}

#[test]
fn binary_help_and_bad_arguments_have_distinct_exit_codes() {
    for argument in ["--help", "-h"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_wings-lsp"))
            .arg(argument)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout).unwrap().contains("UTF-16"));
        assert!(output.stderr.is_empty());
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wings-lsp"))
        .arg("--unknown")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Usage: wings-lsp")
    );
}

#[cfg(unix)]
#[test]
fn binary_non_utf8_argument_reports_usage_without_panicking() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wings-lsp"))
        .arg(OsString::from_vec(vec![0xff]))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: wings-lsp"));
}

fn server() -> Server {
    let mut server = Server::default();
    let responses = server.handle(&request(json!(1), "initialize", json!({})));
    assert_eq!(responses.len(), 1);
    assert!(responses[0].get("result").is_some());
    server.handle(&notification("initialized", json!({})));
    server
}

fn request(id: Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

fn open(server: &mut Server, uri: &str, version: i64, text: &str) -> Vec<Value> {
    server.handle(&notification(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": uri, "version": version, "text": text } }),
    ))
}

fn change(server: &mut Server, version: i64, changes: Value) -> Vec<Value> {
    server.handle(&notification(
        "textDocument/didChange",
        json!({ "textDocument": { "uri": URI, "version": version }, "contentChanges": changes }),
    ))
}

fn query(server: &mut Server, method: &str, uri: &str, line: u32, character: u32) -> Value {
    let responses = server.handle(&request(
        json!("query"),
        method,
        json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": character } }),
    ));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], "query");
    responses.into_iter().next().unwrap()
}

fn frame(message: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(message).unwrap();
    let mut bytes = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    bytes.extend(body);
    bytes
}

fn decode_frames(bytes: &[u8]) -> Vec<Value> {
    let mut messages = Vec::new();
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let split = remaining
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let header = std::str::from_utf8(&remaining[..split]).unwrap();
        let length: usize = header
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        let start = split + 4;
        messages.push(serde_json::from_slice(&remaining[start..start + length]).unwrap());
        remaining = &remaining[start + length..];
    }
    messages
}

fn exchange(messages: &[Value]) -> (bool, Vec<Value>) {
    let input: Vec<u8> = messages.iter().flat_map(frame).collect();
    let mut output = Vec::new();
    let clean = run(Cursor::new(input), &mut output).unwrap();
    (clean, decode_frames(&output))
}

#[test]
fn document_symbol_and_references_cover_declarations_and_uses() {
    let mut srv = server();
    let text = "struct Pair { a: int, b: int }\nactor Counter { state n = 0; fn inc(x: int) -> int => x + 1; on add(v: int) -> int { n = n + inc(v); n } }";
    let diags = open(&mut srv, URI, 1, text);
    assert_eq!(diags[0]["params"]["diagnostics"], json!([]));

    // 1. documentSymbol lists struct, actor, state, fn, handler.
    let sym_resp = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 200,
        "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": URI } }
    }));
    let names: Vec<&str> = sym_resp[0]["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    for expected in ["Pair", "Counter", "n", "inc", "add"] {
        assert!(
            names.contains(&expected),
            "expected symbol '{expected}' in {names:?}"
        );
    }

    // 2. references on `n` (line 1) finds declaration + both uses when includeDeclaration=true,
    //    and only uses when includeDeclaration=false.
    let line1 = text.lines().nth(1).unwrap();
    let n_col = line1.find("state n").unwrap() + "state ".len();
    let refs_with_decl = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 201,
        "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": 1, "character": n_col },
            "context": { "includeDeclaration": true }
        }
    }));
    let with_decl = refs_with_decl[0]["result"].as_array().unwrap();
    assert_eq!(
        with_decl.len(),
        4,
        "expected 1 decl + 3 uses: {with_decl:?}"
    );

    let refs_no_decl = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 202,
        "method": "textDocument/references",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": 1, "character": n_col },
            "context": { "includeDeclaration": false }
        }
    }));
    let without_decl = refs_no_decl[0]["result"].as_array().unwrap();
    assert_eq!(without_decl.len(), 3, "expected 3 uses: {without_decl:?}");
}

#[test]
fn prepare_rename_and_rename_update_all_occurrences_and_reject_invalid_names() {
    let mut srv = server();
    let text = "actor Counter { state total = 0; on bump(delta: int) -> int { total = total + delta; total } }";
    let diags = open(&mut srv, URI, 1, text);
    assert_eq!(diags[0]["params"]["diagnostics"], json!([]));

    let use_col = text.rfind("total").unwrap();
    let prep = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 300,
        "method": "textDocument/prepareRename",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": 0, "character": use_col }
        }
    }));
    assert_eq!(prep[0]["result"]["placeholder"], "total");

    let renamed = srv.handle(&json!({
        "jsonrpc": "2.0",
        "id": 301,
        "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": 0, "character": use_col },
            "newName": "count"
        }
    }));
    let edits = renamed[0]["result"]["changes"][URI].as_array().unwrap();
    assert_eq!(edits.len(), 4);
    assert!(edits.iter().all(|e| e["newText"] == "count"));

    for bad in ["", "123abc", "while", "a-b"] {
        let rejected = srv.handle(&json!({
            "jsonrpc": "2.0",
            "id": 302,
            "method": "textDocument/rename",
            "params": {
                "textDocument": { "uri": URI },
                "position": { "line": 0, "character": use_col },
                "newName": bad
            }
        }));
        assert_eq!(rejected[0]["error"]["code"], -32602);
    }
}

#[test]
fn run_stops_processing_messages_after_exit_and_exit_without_shutdown_is_unclean() {
    // `exit` ends the loop immediately: trailing messages are never answered,
    // and without a prior shutdown the exit status reports an unclean session.
    let mut input = frame(&request(json!(1), "initialize", json!({})));
    input.extend(frame(&notification("exit", Value::Null)));
    input.extend(frame(&request(json!(2), "shutdown", Value::Null)));
    let mut output = Vec::new();
    let clean = run(Cursor::new(input), &mut output).unwrap();
    assert!(!clean, "exit without shutdown must not be clean");
    let messages = decode_frames(&output);
    assert_eq!(
        messages.len(),
        1,
        "only initialize is answered; the trailing shutdown is never processed"
    );
    assert_eq!(messages[0]["id"], 1);
}

#[test]
fn content_length_header_without_space_after_the_colon_is_accepted() {
    let message = request(json!(1), "initialize", json!({}));
    let body = serde_json::to_vec(&message).unwrap();
    let mut input = format!("Content-Length:{}\r\n\r\n", body.len()).into_bytes();
    input.extend(&body);
    let mut output = Vec::new();
    assert!(!run(Cursor::new(input), &mut output).unwrap());
    assert_eq!(decode_frames(&output)[0]["id"], 1);
}

#[test]
fn completion_suggests_reply_only_for_matching_prefixes_after_on() {
    let mut srv = server();
    // Right after `on ` the reply modifier is a candidate.
    let text = "actor P { on  ";
    open(&mut srv, URI, 1, text);
    let completion = query(
        &mut srv,
        "textDocument/completion",
        URI,
        0,
        text.encode_utf16().count() as u32,
    );
    let items = completion["result"]["items"].as_array().unwrap();
    assert!(
        items.iter().any(|item| item["label"] == "reply"),
        "reply must be offered after `on `"
    );

    // Prefixes that cannot grow into `reply` (`on d`, `on run`) and positions
    // outside a handler header (`let `) do not suggest the modifier.
    for (version, text) in [
        (2, "actor P { on d"),
        (3, "actor P { on run"),
        (4, "actor P { on go -> int { let "),
    ] {
        open(&mut srv, URI, version, text);
        let completion = query(
            &mut srv,
            "textDocument/completion",
            URI,
            0,
            text.encode_utf16().count() as u32,
        );
        let items = completion["result"]["items"].as_array().unwrap();
        assert!(
            !items.iter().any(|item| item["label"] == "reply"),
            "reply must not be offered for {text:?}"
        );
    }
}

#[test]
fn hover_and_document_symbols_remain_available_in_documents_with_errors() {
    let mut srv = server();
    // A type error does not blank out symbol resolution: hover and the outline
    // still answer from the partially analyzed document.
    let text = "actor P { state n: int = \"oops\"; on get -> int => n }";
    let diags = open(&mut srv, URI, 1, text);
    assert!(
        diags[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "T005")
    );
    let use_offset = text.rfind('n').unwrap() as u32;
    let hover = query(&mut srv, "textDocument/hover", URI, 0, use_offset);
    assert_eq!(hover["result"]["contents"]["value"], "n: int");

    let symbols = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/documentSymbol",
        "params": { "textDocument": { "uri": URI } }
    }));
    let names: Vec<&str> = symbols[0]["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    for expected in ["P", "n", "get"] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
}

#[test]
fn rename_is_rejected_while_the_document_has_errors() {
    let mut srv = server();
    let text = "actor P { state n: int = \"oops\"; on get -> int => n }";
    let diags = open(&mut srv, URI, 1, text);
    assert!(
        !diags[0]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let use_offset = text.rfind('n').unwrap() as u32;
    let renamed = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": 0, "character": use_offset },
            "newName": "m"
        }
    }));
    assert_eq!(renamed[0]["error"]["code"], -32602);
    assert_eq!(
        renamed[0]["error"]["message"],
        "cannot verify rename while the document has errors"
    );
}

#[test]
fn rename_edits_report_utf16_columns_in_unicode_documents() {
    let mut srv = server();
    // The emoji before the use of `emoji` occupies 2 UTF-16 units (4 bytes);
    // edit ranges must use UTF-16 columns, not byte offsets.
    let text = "actor P { state emoji = \"\u{1F600}\"; on get -> str => emoji }";
    open(&mut srv, URI, 1, text);
    let use_byte = text.rfind("emoji").unwrap();
    let use_pos = wings_source::SourceFile::new(wings_source::SourceId(0), text)
        .position(use_byte)
        .unwrap();
    let renamed = srv.handle(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "textDocument/rename",
        "params": {
            "textDocument": { "uri": URI },
            "position": { "line": use_pos.line, "character": use_pos.character },
            "newName": "face"
        }
    }));
    let edits = renamed[0]["result"]["changes"][URI].as_array().unwrap();
    assert_eq!(edits.len(), 2, "declaration + use: {edits:?}");
    // Byte offset of the use is 2 bytes further than its UTF-16 column.
    let use_edit = &edits[1];
    assert_eq!(
        use_edit["range"]["start"]["character"].as_u64().unwrap() as usize,
        use_byte - 2,
        "UTF-16 column must count the surrogate pair as 2 units, not 4 bytes"
    );
    for edit in edits {
        let width = edit["range"]["end"]["character"].as_u64().unwrap()
            - edit["range"]["start"]["character"].as_u64().unwrap();
        assert_eq!(width, 5, "each edit covers exactly `emoji`");
        assert_eq!(edit["newText"], "face");
    }
}

#[test]
fn completion_replaces_builtin_method_entries_with_same_named_user_symbols() {
    let mut srv = server();
    // A user symbol named `len` shadows the builtin method entry: the label
    // list stays unique and carries the user's variable kind and type detail.
    let text = "actor P { state len = 0; on get -> int => len }";
    open(&mut srv, URI, 1, text);
    let offset = text.rfind("len }").unwrap() as u32;
    let completion = query(&mut srv, "textDocument/completion", URI, 0, offset);
    let items = completion["result"]["items"].as_array().unwrap();
    let len: Vec<_> = items.iter().filter(|item| item["label"] == "len").collect();
    assert_eq!(len.len(), 1, "labels must stay unique");
    assert_eq!(
        len[0]["kind"], 6,
        "user variable kind wins over builtin method"
    );
    assert_eq!(len[0]["detail"], "int");
}
