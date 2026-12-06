mod transport;

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use serde_json::{Value, json};
use wings_sema::{Analysis, SymbolKind, analyze};
use wings_source::{Position, SourceFile, SourceId, Span};

struct Document {
    version: i64,
    source: SourceFile,
    analysis: Analysis,
}

#[derive(Default)]
pub struct Server {
    initialized: bool,
    shutdown: bool,
    documents: HashMap<String, Document>,
}

impl Server {
    pub fn handle(&mut self, message: &Value) -> Vec<Value> {
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !message.is_object()
            || message
                .get("id")
                .is_some_and(|id| !id.is_null() && !id.is_string() && !id.is_number())
        {
            return vec![error(&Value::Null, -32600, "invalid JSON-RPC request")];
        }
        let id = message.get("id");
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if message.get("method").is_none()
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                return Vec::new();
            }
            return id
                .map(|id| vec![error(id, -32600, "invalid JSON-RPC request")])
                .unwrap_or_default();
        };
        let params = &message["params"];
        if method == "initialize" && !self.initialized && !self.shutdown {
            let Some(id) = id else {
                return Vec::new();
            };
            if let Some(encodings) = params
                .pointer("/capabilities/general/positionEncodings")
                .and_then(Value::as_array)
            {
                if !encodings.iter().any(|encoding| encoding == "utf-16") {
                    return vec![error(
                        id,
                        -32602,
                        "this prototype requires UTF-16 positions",
                    )];
                }
            }
            self.initialized = true;
            return vec![response(
                id,
                json!({
                    "capabilities": {
                        "positionEncoding": "utf-16",
                        "textDocumentSync": { "openClose": true, "change": 1 },
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "documentSymbolProvider": true,
                        "renameProvider": { "prepareProvider": true },
                        "completionProvider": { "resolveProvider": false }
                    },
                    "serverInfo": { "name": "wings-lsp", "version": env!("CARGO_PKG_VERSION") }
                }),
            )];
        }
        if !self.initialized {
            return id
                .map(|id| vec![error(id, -32002, "server not initialized")])
                .unwrap_or_default();
        }
        if method == "shutdown" && !self.shutdown {
            if let Some(id) = id {
                self.shutdown = true;
                return vec![response(id, Value::Null)];
            }
            return Vec::new();
        }
        if self.shutdown {
            return id
                .map(|id| vec![error(id, -32600, "server has shut down")])
                .unwrap_or_default();
        }
        match method {
            "textDocument/didOpen" | "textDocument/didChange" => self.update(method, params),
            "textDocument/didClose" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
                    self.documents.remove(uri);
                    vec![
                        json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": { "uri": uri, "diagnostics": [] } }),
                    ]
                } else {
                    Vec::new()
                }
            }
            "initialized" | "$/cancelRequest" | "$/setTrace" => Vec::new(),
            "textDocument/documentSymbol" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
                    return vec![error(id, -32602, "expected textDocument.uri")];
                };
                let Some(document) = self.documents.get(uri) else {
                    return vec![error(id, -32602, "expected an open document")];
                };
                let symbols: Vec<Value> = document
                    .analysis
                    .symbols
                    .iter()
                    .filter(|symbol| {
                        matches!(
                            symbol.kind,
                            SymbolKind::Actor
                                | SymbolKind::Struct
                                | SymbolKind::Handler
                                | SymbolKind::Function
                                | SymbolKind::State
                        )
                    })
                    .map(|symbol| {
                        let lsp_kind = match symbol.kind {
                            SymbolKind::Actor => 5,     // Class
                            SymbolKind::Struct => 23,   // Struct
                            SymbolKind::Handler => 6,   // Method
                            SymbolKind::Function => 12, // Function
                            SymbolKind::State => 8,     // Field
                            _ => 13,                    // Variable
                        };
                        let sym_range = range(&document.source, symbol.span);
                        json!({
                            "name": symbol.name,
                            "detail": symbol.ty.to_string(),
                            "kind": lsp_kind,
                            "range": sym_range,
                            "selectionRange": sym_range,
                        })
                    })
                    .collect();
                vec![response(id, Value::Array(symbols))]
            }
            "textDocument/hover"
            | "textDocument/definition"
            | "textDocument/references"
            | "textDocument/prepareRename"
            | "textDocument/rename"
            | "textDocument/completion" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let Some((uri, document, offset)) = self.query(params) else {
                    return vec![error(
                        id,
                        -32602,
                        "expected an open document and valid UTF-16 position",
                    )];
                };
                let result = match method {
                    "textDocument/hover" => document.analysis.symbol_at(offset).map_or(Value::Null, |symbol| json!({
                        "contents": { "kind": "plaintext", "value": format!("{}: {}", symbol.name, symbol.ty) }
                    })),
                    "textDocument/definition" => document.analysis.symbol_at(offset).map_or(Value::Null, |symbol| json!({
                        "uri": uri, "range": range(&document.source, symbol.span)
                    })),
                    "textDocument/references" => {
                        let include_decl = params
                            .pointer("/context/includeDeclaration")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let target_index = find_symbol_index(&document.analysis, offset);
                        match target_index {
                            Some(sym_idx) => {
                                let mut locations = Vec::new();
                                if include_decl {
                                    if let Some(symbol) = document.analysis.symbols.get(sym_idx) {
                                        locations.push(json!({
                                            "uri": uri,
                                            "range": range(&document.source, symbol.span),
                                        }));
                                    }
                                }
                                for reference in &document.analysis.references {
                                    if reference.symbol == sym_idx {
                                        locations.push(json!({
                                            "uri": uri,
                                            "range": range(&document.source, reference.span),
                                        }));
                                    }
                                }
                                Value::Array(locations)
                            }
                            None => Value::Array(Vec::new()),
                        }
                    }
                    "textDocument/prepareRename" => find_symbol_index(&document.analysis, offset)
                        .and_then(|sym_idx| {
                            let symbol = document.analysis.symbols.get(sym_idx)?;
                            let hit_span = document
                                .analysis
                                .references
                                .iter()
                                .find(|r| {
                                    r.symbol == sym_idx
                                        && (r.span.contains(offset)
                                            || (r.span.start < r.span.end && r.span.end == offset))
                                })
                                .map_or(symbol.span, |r| r.span);
                            Some(json!({
                                "range": range(&document.source, hit_span),
                                "placeholder": symbol.name,
                            }))
                        })
                        .unwrap_or(Value::Null),
                    "textDocument/rename" => {
                        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
                            return vec![error(id, -32602, "expected newName string")];
                        };
                        if new_name == "_"
                            || !wings_syntax::is_valid_identifier(new_name)
                            || wings_sema::is_reserved_name(new_name)
                        {
                            return vec![error(
                                id,
                                -32602,
                                "newName must be a valid non-reserved identifier",
                            )];
                        }
                        match find_symbol_index(&document.analysis, offset) {
                            Some(sym_idx) => {
                                if let Some(symbol) = document.analysis.symbols.get(sym_idx) {
                                    if matches!(
                                        symbol.kind,
                                        SymbolKind::Actor | SymbolKind::Struct
                                    ) && !new_name
                                        .as_bytes()
                                        .first()
                                        .is_some_and(u8::is_ascii_uppercase)
                                    {
                                        return vec![error(
                                            id,
                                            -32602,
                                            "actor and struct names must start with an uppercase ASCII letter",
                                        )];
                                    }
                                }
                                let mut edits = Vec::new();
                                let symbol_name = document
                                    .analysis
                                    .symbols
                                    .get(sym_idx)
                                    .map(|symbol| symbol.name.as_str())
                                    .unwrap_or("");
                                if let Some(symbol) = document.analysis.symbols.get(sym_idx) {
                                    edits.push(json!({
                                        "range": range(&document.source, symbol.span),
                                        "newText": new_name,
                                    }));
                                }
                                for reference in &document.analysis.references {
                                    if reference.symbol == sym_idx {
                                        let replacement = if document
                                            .analysis
                                            .shorthand_spans
                                            .contains(&(reference.span.start, reference.span.end))
                                        {
                                            format!("{symbol_name}: {new_name}")
                                        } else {
                                            new_name.to_string()
                                        };
                                        edits.push(json!({
                                            "range": range(&document.source, reference.span),
                                            "newText": replacement,
                                        }));
                                    }
                                }
                                json!({ "changes": { uri: edits } })
                            }
                            None => Value::Null,
                        }
                    }
                    _ => {
                        let mut labels: HashMap<String, Value> = HashMap::new();
                        for (name, detail) in [
                            ("len", "str/bytes -> int"),
                            ("is_empty", "[int]/str/bytes -> bool"),
                            ("is_null", "pid -> bool"),
                            ("head", "[int] -> int"),
                            ("tail", "[int] -> [int]"),
                            ("push", "[int].push(int) -> [int]"),
                            ("at", "str/bytes.at(int) -> int"),
                            ("slice", "str.slice(int, int) -> str"),
                            ("bytes", "str.bytes() -> bytes"),
                            ("set", "bytes.set(int, int) -> bytes"),
                            ("i64_at", "bytes.i64_at(int) -> int"),
                            ("set_i64", "bytes.set_i64(int, int) -> bytes"),
                            ("to_str", "int/bool/bytes.to_str() -> str"),
                            ("monitor", "pid.monitor(handler) -> ()"),
                            ("ask", "pid.ask(msg, timeout: int, then: handler) -> req"),
                            ("cancel", "req.cancel() -> ()"),
                        ] {
                            labels.insert(
                                name.to_owned(),
                                json!({ "label": name, "kind": 2, "detail": detail }),
                            );
                        }
                        for keyword in wings_syntax::KEYWORDS
                            .iter()
                            .map(|&(word, _)| word)
                            .chain(wings_syntax::CONTEXTUAL_KEYWORDS.iter().copied())
                        {
                            labels.insert(
                                keyword.to_owned(),
                                json!({ "label": keyword, "kind": 14 }),
                            );
                        }
                        for ty in ["int", "bool", "str", "bytes", "pid", "req", "[int]"] {
                            labels.insert(ty.to_owned(), json!({ "label": ty, "kind": 7 }));
                        }
                        for (name, detail) in [
                            ("gc", "() -> ()"),
                            ("fail", "([str]) -> ()"),
                            ("spawn", "([Actor]) -> pid<Actor>"),
                            ("send_after", "(int, msg) -> ()"),
                            ("hostcall", "(str, bytes, int) -> bytes"),
                            ("bytes::fill", "(int, int) -> bytes"),
                        ] {
                            labels.insert(
                                name.to_owned(),
                                json!({ "label": name, "kind": 3, "detail": detail }),
                            );
                        }
                        for symbol in document.analysis.visible_symbols(offset) {
                            let kind = match symbol.kind {
                                SymbolKind::Actor | SymbolKind::Struct => 7,
                                SymbolKind::Handler | SymbolKind::Function => 3,
                                _ => 6,
                            };
                            labels.insert(
                                symbol.name.clone(),
                                json!({ "label": symbol.name, "kind": kind, "detail": symbol.ty.to_string() }),
                            );
                        }
                        let mut items: Vec<Value> = labels.into_values().collect();
                        items.sort_by(|left, right| {
                            left["label"].as_str().cmp(&right["label"].as_str())
                        });
                        json!({ "isIncomplete": false, "items": items })
                    }
                };
                vec![response(id, result)]
            }
            _ => id
                .map(|id| vec![error(id, -32601, "method not found")])
                .unwrap_or_default(),
        }
    }

    fn update(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(version) = params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64)
        else {
            return Vec::new();
        };
        if self
            .documents
            .get(uri)
            .is_some_and(|document| document.version >= version)
        {
            return Vec::new();
        }
        let text = if method == "textDocument/didOpen" {
            params.pointer("/textDocument/text").and_then(Value::as_str)
        } else {
            if !self.documents.contains_key(uri) {
                return Vec::new();
            }
            let Some(changes) = params["contentChanges"].as_array() else {
                return Vec::new();
            };
            if changes.iter().any(|change| change.get("range").is_some()) {
                return Vec::new();
            }
            changes.last().and_then(|change| change["text"].as_str())
        };
        let Some(text) = text else {
            return Vec::new();
        };
        let source = SourceFile::new(SourceId(0), text);
        let analysis = analyze(text);
        let diagnostics: Vec<Value> = analysis
            .diagnostics
            .iter()
            .map(|diagnostic| {
                json!({
                    "range": range(&source, diagnostic.span), "severity": 1,
                    "code": diagnostic.code, "source": "wings", "message": diagnostic.message
                })
            })
            .collect();
        self.documents.insert(
            uri.to_owned(),
            Document {
                version,
                source,
                analysis,
            },
        );
        vec![
            json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": { "uri": uri, "version": version, "diagnostics": diagnostics } }),
        ]
    }

    fn query(&self, params: &Value) -> Option<(&str, &Document, usize)> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?;
        let (uri, document) = self.documents.get_key_value(uri)?;
        let position = Position {
            line: u32::try_from(params.pointer("/position/line")?.as_u64()?).ok()?,
            character: u32::try_from(params.pointer("/position/character")?.as_u64()?).ok()?,
        };
        Some((uri, document, document.source.offset(position)?))
    }
}

fn range(source: &SourceFile, span: Span) -> Value {
    let start = source.position(span.start).unwrap_or_default();
    let end = source.position(span.end.max(span.start)).unwrap_or(start);
    json!({ "start": { "line": start.line, "character": start.character }, "end": { "line": end.line, "character": end.character } })
}

fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn find_reference_at(analysis: &Analysis, offset: usize) -> Option<usize> {
    let idx = analysis
        .references
        .partition_point(|reference| reference.span.start <= offset);
    for reference in analysis.references[..idx].iter().rev() {
        if reference.span.contains(offset) {
            return Some(reference.symbol);
        }
        if reference.span.end < offset {
            break;
        }
    }
    None
}

fn find_reference_ending_at(analysis: &Analysis, offset: usize) -> Option<usize> {
    let idx = analysis
        .references
        .partition_point(|reference| reference.span.start < offset);
    for reference in analysis.references[..idx].iter().rev() {
        if reference.span.end == offset {
            return Some(reference.symbol);
        }
        if reference.span.end < offset {
            break;
        }
    }
    None
}

fn find_symbol_index(analysis: &Analysis, offset: usize) -> Option<usize> {
    find_reference_at(analysis, offset)
        .or_else(|| {
            analysis
                .symbols
                .iter()
                .position(|symbol| symbol.span.contains(offset))
        })
        .or_else(|| find_reference_ending_at(analysis, offset))
        .or_else(|| {
            analysis
                .symbols
                .iter()
                .position(|symbol| symbol.span.start < symbol.span.end && symbol.span.end == offset)
        })
}

pub fn run(mut reader: impl BufRead, mut writer: impl Write) -> io::Result<bool> {
    let mut server = Server::default();
    while let Some(message) = transport::read_message(&mut reader)? {
        if message["method"] == "exit" {
            return Ok(server.shutdown);
        }
        for response in server.handle(&message) {
            transport::write_message(&mut writer, &response)?;
        }
    }
    Ok(false)
}
