//! Tests for the JSON-RPC envelope, lifecycle methods, and error handling.

mod support;

use serde_json::{Value, json};
use wings_lsp::Server;

use support::{notification, request, server};

#[test]
fn initialize_reports_all_supported_capabilities() {
    let mut uninit = Server::default();
    let responses = uninit.handle(&request(json!(7), "initialize", json!({})));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], 7);
    let capabilities = &responses[0]["result"]["capabilities"];
    assert_eq!(capabilities["positionEncoding"], "utf-16");
    assert_eq!(capabilities["textDocumentSync"]["openClose"], true);
    assert_eq!(capabilities["textDocumentSync"]["change"], 1);
    assert_eq!(capabilities["hoverProvider"], true);
    assert_eq!(capabilities["definitionProvider"], true);
    assert_eq!(capabilities["referencesProvider"], true);
    assert_eq!(capabilities["documentSymbolProvider"], true);
    assert_eq!(capabilities["renameProvider"]["prepareProvider"], true);
    assert_eq!(capabilities["completionProvider"]["resolveProvider"], false);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "wings-lsp");
    assert!(
        responses[0]["result"]["serverInfo"]["version"]
            .as_str()
            .unwrap()
            .starts_with("0.")
    );
}

#[test]
fn initialize_accepts_utf16_among_advertised_encodings() {
    let mut uninit = Server::default();
    let responses = uninit.handle(&request(
        json!(1),
        "initialize",
        json!({ "capabilities": { "general": { "positionEncodings": ["utf-8", "utf-16"] } } }),
    ));
    assert!(responses[0].get("result").is_some());
}

#[test]
fn initialize_rejects_clients_without_utf16_support_and_stays_uninitialized() {
    let mut uninit = Server::default();
    let responses = uninit.handle(&request(
        json!(1),
        "initialize",
        json!({ "capabilities": { "general": { "positionEncodings": ["utf-8", "utf-32"] } } }),
    ));
    assert_eq!(responses[0]["error"]["code"], -32602);
    assert!(
        responses[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("UTF-16")
    );

    // The negotiation failed: the server must still reject further requests as uninitialized.
    let follow_up = uninit.handle(&request(json!(2), "shutdown", Value::Null));
    assert_eq!(follow_up[0]["error"]["code"], -32002);
}

#[test]
fn initialize_without_id_is_treated_as_notification_and_does_not_initialize() {
    let mut uninit = Server::default();
    let responses = uninit.handle(&notification("initialize", json!({})));
    assert!(responses.is_empty());

    let hover = uninit.handle(&request(json!(3), "textDocument/hover", json!({})));
    assert_eq!(hover[0]["error"]["code"], -32002);
}

#[test]
fn reinitialize_after_handshake_is_method_not_found() {
    let mut srv = server();
    let responses = srv.handle(&request(json!(9), "initialize", json!({})));
    assert_eq!(responses[0]["error"]["code"], -32601);
}

#[test]
fn shutdown_accepts_missing_params_and_null_params() {
    for params in [None, Some(Value::Null), Some(json!({}))] {
        let mut srv = server();
        let mut message = json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown" });
        if let Some(params) = params {
            message["params"] = params;
        }
        let responses = srv.handle(&message);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["result"], Value::Null);
    }
}

#[test]
fn shutdown_notification_without_id_shuts_nothing_down() {
    let mut srv = server();
    let responses = srv.handle(&notification("shutdown", Value::Null));
    assert!(responses.is_empty());
    // The server is still alive: a regular request must not report shutdown.
    let hover = srv.handle(&request(json!(3), "textDocument/hover", json!({})));
    assert_ne!(hover[0]["error"]["message"], "server has shut down");
}

#[test]
fn requests_after_shutdown_error_and_shutdown_is_not_repeatable() {
    let mut srv = server();
    srv.handle(&request(json!(2), "shutdown", Value::Null));

    let hover = srv.handle(&request(json!(3), "textDocument/hover", json!({})));
    assert_eq!(hover[0]["error"]["code"], -32600);
    assert_eq!(hover[0]["error"]["message"], "server has shut down");

    let again = srv.handle(&request(json!(4), "shutdown", Value::Null));
    assert_eq!(again[0]["error"]["code"], -32600);

    // Notifications after shutdown are dropped silently.
    assert!(
        srv.handle(&notification("textDocument/didOpen", json!({})))
            .is_empty()
    );
}

#[test]
fn unknown_request_methods_error_while_unknown_notifications_are_dropped() {
    let mut srv = server();
    for method in [
        "workspace/symbol",
        "textDocument/formatting",
        "custom/method",
    ] {
        let responses = srv.handle(&request(json!(5), method, json!({})));
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["error"]["code"], -32601, "{method}");
        assert_eq!(responses[0]["error"]["message"], "method not found");
    }
    assert!(
        srv.handle(&notification("workspace/didChangeConfiguration", json!({})))
            .is_empty()
    );
}

#[test]
fn reserved_dollar_methods_are_ignored() {
    let mut srv = server();
    for method in ["initialized", "$/cancelRequest", "$/setTrace"] {
        assert!(
            srv.handle(&notification(method, json!({}))).is_empty(),
            "{method}"
        );
    }
    // Even with an id they produce no response (a deliberate prototype simplification).
    assert!(
        srv.handle(&request(json!(6), "$/cancelRequest", json!({ "id": 1 })))
            .is_empty()
    );
}

#[test]
fn pre_initialize_notifications_and_requests_are_rejected_or_dropped() {
    let mut uninit = Server::default();
    // Notifications carry no id: nothing can be reported back.
    assert!(
        uninit
            .handle(&notification(
                "textDocument/didOpen",
                json!({ "textDocument": { "uri": "file:///a.wings", "version": 1, "text": "" } })
            ))
            .is_empty()
    );
    // Requests get the standard "server not initialized" error.
    for method in ["textDocument/hover", "shutdown", "whatever/unknown"] {
        let responses = uninit.handle(&request(json!(1), method, json!({})));
        assert_eq!(responses[0]["error"]["code"], -32002, "{method}");
    }
}

#[test]
fn invalid_jsonrpc_envelopes_are_rejected_with_invalid_request() {
    let mut srv = server();
    for message in [
        json!({ "id": 1, "method": "textDocument/hover", "params": {} }), // missing jsonrpc
        json!({ "jsonrpc": "1.0", "id": 1, "method": "textDocument/hover", "params": {} }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "textDocument/hover", "params": {}, "extra": 1 }), // fine, control: see below
    ] {
        let responses = srv.handle(&message);
        if message.get("extra").is_some() {
            // Extra fields are tolerated; the document is simply not open.
            assert_eq!(responses[0]["error"]["code"], -32602);
        } else {
            assert_eq!(responses[0]["error"]["code"], -32600);
            assert_eq!(responses[0]["id"], Value::Null);
        }
    }
}

#[test]
fn boolean_array_and_object_ids_are_rejected_but_string_number_and_null_ids_work() {
    for bad_id in [json!(true), json!([1]), json!({"x": 1})] {
        let mut srv = server();
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": bad_id, "method": "textDocument/hover", "params": {}
        }));
        assert_eq!(responses[0]["error"]["code"], -32600, "{bad_id}");
        assert_eq!(responses[0]["id"], Value::Null);
    }

    // String, number and fractional number ids are echoed back verbatim.
    let mut srv = server();
    for id in [json!("abc"), json!(42), json!(1.5)] {
        let responses = srv.handle(&json!({
            "jsonrpc": "2.0", "id": id, "method": "textDocument/hover", "params": {}
        }));
        assert_eq!(responses[0]["id"], id, "{id}");
        assert_eq!(responses[0]["error"]["code"], -32602);
    }
}

#[test]
fn null_ids_are_treated_as_requests_and_echoed_back() {
    let mut srv = server();
    let responses = srv.handle(&json!({
        "jsonrpc": "2.0", "id": Value::Null, "method": "textDocument/hover", "params": {}
    }));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["id"], Value::Null);
    assert_eq!(responses[0]["error"]["code"], -32602);
}

#[test]
fn messages_without_method_produce_no_response_even_with_id() {
    let mut srv = server();
    // A bare response object (id but no method) is legal JSON-RPC traffic and must be ignored.
    assert!(
        srv.handle(&json!({ "jsonrpc": "2.0", "id": 1, "result": {} }))
            .is_empty()
    );
    assert!(
        srv.handle(&json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -1, "message": "x" } }))
            .is_empty()
    );
}

#[test]
fn positional_requests_without_id_are_dropped_as_notifications() {
    let mut srv = server();
    for method in [
        "textDocument/hover",
        "textDocument/definition",
        "textDocument/references",
        "textDocument/completion",
        "textDocument/documentSymbol",
        "textDocument/rename",
        "textDocument/prepareRename",
    ] {
        assert!(
            srv.handle(&notification(method, json!({}))).is_empty(),
            "{method}"
        );
    }
}
