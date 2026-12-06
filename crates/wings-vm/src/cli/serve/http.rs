use super::*;

/// RFC 9110 token characters valid in a header field name. Names containing
/// whitespace or separators (notably `Transfer-Encoding :` with a space
/// before the colon) must never match the semantics-bearing checks below:
/// a fronting proxy that tolerates or strips such names would desynchronize
/// the body framing this server applies.
fn is_http_token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Validates the framing-relevant headers of one HTTP/1.x request.
///
/// Returns `(content_length, close)` or a rejection reason. Duplicate
/// `Content-Length` fields — even identical ones — are rejected outright
/// because this server does not implement RFC 9112 coalescing, and any
/// `Transfer-Encoding` field is rejected since chunked framing is not
/// supported; both rules keep the authoritative body length unambiguous.
pub(super) fn scan_http_request_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
    initial_close: bool,
) -> Result<(usize, bool), &'static str> {
    let mut content_length: Option<usize> = None;
    let mut close_conn = initial_close;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            return Err("malformed HTTP header");
        };
        if !is_http_token(name) {
            return Err("invalid HTTP header field name");
        }
        let val = val.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err("duplicate Content-Length header");
            }
            match val.parse::<usize>() {
                Ok(len) if len <= MAX_HTTP_BODY_BYTES => content_length = Some(len),
                _ => return Err("invalid or oversized Content-Length"),
            }
        } else if name.eq_ignore_ascii_case("connection") {
            for token in val.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    close_conn = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    close_conn = false;
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err("chunked Transfer-Encoding is not supported; use Content-Length");
        }
    }
    Ok((content_length.unwrap_or(0), close_conn))
}

#[cfg(not(unix))]
pub(super) fn handle_http_connection(
    stream: TcpStream,
    account: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    configure_stream(&stream)?;
    let adapter = cli::Adapter::new(account)?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let _reader_charge = account.reserve(Resources {
        bytes: 8192,
        ..Resources::default()
    })?;
    let mut reader = BufReader::with_capacity(8192, stream);
    let (mut headers_buf, _hdr_charge) = reserve_vec(account, MAX_HTTP_HEADERS_BYTES)?;
    let (mut body_buf, _body_charge) = reserve_vec(account, MAX_HTTP_BODY_BYTES)?;
    let (mut out, _out_charge) = reserve_vec(account, MAX_RESPONSE_BYTES)?;
    let mut json_scratch = json_arena::JsonScratch::default();
    let mut byte_args = Vec::new();
    loop {
        headers_buf.clear();
        match read_http_headers(&mut reader, &mut headers_buf) {
            Ok(false) => break,
            Ok(true) => {}
            Err(err) => {
                out.clear();
                let _ = serde_json::to_writer(&mut out, &ErrorResponse { error: &err });
                out.push(b'\n');
                let _ = write_http_response(&mut writer, 400, "Bad Request", &out, true);
                break;
            }
        }
        let header_str = match std::str::from_utf8(&headers_buf) {
            Ok(s) => s,
            Err(_) => {
                let _ = write_http_response(
                    &mut writer,
                    400,
                    "Bad Request",
                    b"{\"error\":\"invalid UTF-8 HTTP headers\"}\n",
                    true,
                );
                break;
            }
        };
        let mut lines = header_str.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let raw_target = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("");
        if method.is_empty()
            || raw_target.is_empty()
            || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
            || parts.next().is_some()
        {
            let _ = write_http_response(
                &mut writer,
                400,
                "Bad Request",
                b"{\"error\":\"malformed HTTP request line\"}\n",
                true,
            );
            break;
        }
        let (content_length, close_conn) =
            match scan_http_request_headers(lines, version == "HTTP/1.0") {
                Ok(scan) => scan,
                Err(msg) => {
                    out.clear();
                    let _ = serde_json::to_writer(&mut out, &ErrorResponse { error: msg });
                    out.push(b'\n');
                    let _ = write_http_response(&mut writer, 400, "Bad Request", &out, true);
                    break;
                }
            };
        body_buf.clear();
        body_buf.resize(content_length, 0);
        if content_length > 0 && reader.read_exact(&mut body_buf).is_err() {
            break;
        }
        let path = raw_target.split('?').next().unwrap_or(raw_target);
        if method == "GET" && path == "/healthz" {
            if handle.is_draining() {
                write_http_response(
                    &mut writer,
                    503,
                    "Service Unavailable",
                    b"{\"ok\":false,\"draining\":true}\n",
                    close_conn,
                )?;
            } else {
                write_http_response(&mut writer, 200, "OK", b"{\"ok\":true}\n", close_conn)?;
            }
            if close_conn {
                break;
            }
            continue;
        }
        if method == "GET" && path == "/metrics" {
            let metrics = handle.metrics();
            out.clear();
            let _ = serde_json::to_writer(&mut out, &metrics);
            out.push(b'\n');
            write_http_response(&mut writer, 200, "OK", &out, close_conn)?;
            if close_conn {
                break;
            }
            continue;
        }
        if method == "GET" && path == "/metrics/prometheus" {
            let text = handle.metrics().to_prometheus_text();
            write_http_text_response(&mut writer, 200, "OK", text.as_bytes(), close_conn)?;
            if close_conn {
                break;
            }
            continue;
        }
        if method == "GET" && path == "/faults" {
            let faults = handle.recent_faults();
            out.clear();
            let _ = serde_json::to_writer(&mut out, &faults);
            out.push(b'\n');
            write_http_response(&mut writer, 200, "OK", &out, close_conn)?;
            if close_conn {
                break;
            }
            continue;
        }
        if method != "POST" {
            write_http_response(
                &mut writer,
                404,
                "Not Found",
                b"{\"error\":\"not_found\"}\n",
                close_conn,
            )?;
            if close_conn {
                break;
            }
            continue;
        }
        out.clear();
        match json_scratch.parse_http_route(path, &body_buf) {
            Err(RouteError::NotFound) => {
                write_http_response(
                    &mut writer,
                    404,
                    "Not Found",
                    b"{\"error\":\"not_found\"}\n",
                    close_conn,
                )?;
            }
            Err(RouteError::BadRequest(err)) => {
                let _ = serde_json::to_writer(&mut out, &ErrorResponse { error: &err });
                out.push(b'\n');
                write_http_response(&mut writer, 400, "Bad Request", &out, close_conn)?;
            }
            Ok((view, msg_name, args)) => {
                match execute_rpc(
                    account,
                    &adapter,
                    entry_module,
                    entry_pid,
                    handle,
                    max_steps,
                    view,
                    msg_name,
                    args,
                    &mut byte_args,
                    &mut out,
                ) {
                    Ok(()) => {
                        write_http_response(&mut writer, 200, "OK", &out, close_conn)?;
                    }
                    Err(err) => {
                        let (code, status_text) = err.http_status();
                        let message = err.message();
                        out.clear();
                        let _ = serde_json::to_writer(&mut out, &ErrorResponse { error: &message });
                        out.push(b'\n');
                        write_http_response(&mut writer, code, status_text, &out, close_conn)?;
                    }
                }
            }
        }
        if close_conn {
            break;
        }
    }
    Ok(())
}

pub(super) fn append_http_response(
    out: &mut Vec<u8>,
    status: u16,
    status_text: &str,
    content_type: &str,
    body: &[u8],
    close: bool,
) {
    let conn = if close { "close" } else { "keep-alive" };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    out.extend_from_slice(body);
}

pub(super) fn write_http_response(
    writer: &mut impl Write,
    status: u16,
    reason: &str,
    body: &[u8],
    close: bool,
) -> Result<(), String> {
    write_http_typed_response(writer, status, reason, "application/json", body, close)
}

#[cfg(any(not(unix), test))]
fn write_http_text_response(
    writer: &mut impl Write,
    status: u16,
    reason: &str,
    body: &[u8],
    close: bool,
) -> Result<(), String> {
    write_http_typed_response(
        writer,
        status,
        reason,
        "text/plain; version=0.0.4; charset=utf-8",
        body,
        close,
    )
}

fn write_http_typed_response(
    writer: &mut impl Write,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    close: bool,
) -> Result<(), String> {
    let conn = if close { "close" } else { "keep-alive" };
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    )
    .and_then(|_| writer.write_all(body))
    .and_then(|_| writer.flush())
    .map_err(|e| e.to_string())
}

#[cfg(any(not(unix), test))]
fn read_http_headers(reader: &mut impl BufRead, out: &mut Vec<u8>) -> Result<bool, String> {
    loop {
        let available = reader.fill_buf().map_err(|e| e.to_string())?;
        if available.is_empty() {
            return if out.is_empty() {
                Ok(false)
            } else {
                Err("unexpected EOF in HTTP headers".into())
            };
        }
        let prev_tail = out.len().saturating_sub(3);
        let max_take = MAX_HTTP_HEADERS_BYTES
            .checked_sub(out.len())
            .ok_or("HTTP headers exceed 8 KiB")?;
        if max_take == 0 {
            return Err("HTTP headers exceed 8 KiB".into());
        }
        let scan_len = available.len().min(max_take);
        out.extend_from_slice(&available[..scan_len]);
        if let Some(rel) = out[prev_tail..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            let header_end = prev_tail + rel + 4;
            let consumed_from_available = header_end - (out.len() - scan_len);
            out.truncate(header_end);
            reader.consume(consumed_from_available);
            return Ok(true);
        }
        reader.consume(scan_len);
        if out.len() == MAX_HTTP_HEADERS_BYTES {
            return Err("HTTP headers exceed 8 KiB".into());
        }
    }
}

pub(super) fn trim_ascii(mut slice: &[u8]) -> &[u8] {
    while let Some((first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    slice
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn scan_http_request_headers_rejects_smuggling_vectors() {
        let scan = |lines: &[&str]| scan_http_request_headers(lines.iter().copied(), false);

        // Happy paths.
        assert_eq!(scan(&["Content-Length: 5"]), Ok((5, false)));
        assert_eq!(scan(&[]), Ok((0, false)));
        assert_eq!(scan(&["Host: example", "X-Foo: bar"]), Ok((0, false)));
        assert_eq!(scan(&["Connection: close"]), Ok((0, true)));
        assert_eq!(
            scan_http_request_headers(["Connection: keep-alive"].iter().copied(), true),
            Ok((0, false))
        );

        // Duplicate Content-Length is rejected even when the values agree:
        // this server does not implement RFC 9112 list coalescing.
        assert_eq!(
            scan(&["Content-Length: 5", "Content-Length: 5"]),
            Err("duplicate Content-Length header")
        );
        assert_eq!(
            scan(&["Content-Length: 5", "Content-Length: 9"]),
            Err("duplicate Content-Length header")
        );

        // Whitespace or separators inside the field name must not bypass the
        // Transfer-Encoding rejection — a proxy normalizing such names would
        // desynchronize body framing otherwise.
        assert_eq!(
            scan(&["Transfer-Encoding : chunked"]),
            Err("invalid HTTP header field name")
        );
        assert_eq!(
            scan(&["Transfer Encoding: chunked"]),
            Err("invalid HTTP header field name")
        );
        assert_eq!(
            scan(&["Transfer-Encoding: chunked"]),
            Err("chunked Transfer-Encoding is not supported; use Content-Length")
        );

        // Malformed lines and invalid/oversized lengths stay rejected.
        assert_eq!(scan(&["no-colon-here"]), Err("malformed HTTP header"));
        assert_eq!(
            scan(&["Content-Length: abc"]),
            Err("invalid or oversized Content-Length")
        );
        assert_eq!(
            scan(&["Content-Length: 99999999"]),
            Err("invalid or oversized Content-Length")
        );
    }

    #[test]
    fn trim_ascii_strips_leading_and_trailing_whitespace() {
        assert_eq!(trim_ascii(b"  \t\r\nhello world\r\n "), b"hello world");
        assert_eq!(trim_ascii(b"   \t\n"), b"");
        assert_eq!(trim_ascii(b""), b"");
    }

    #[test]
    fn read_http_headers_preserves_body_and_enforces_limits() {
        let raw = b"POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nbody";
        // Use a tiny buffer (7 bytes) so header scanning spans multiple fill_buf calls.
        let mut reader = BufReader::with_capacity(7, Cursor::new(raw.as_slice()));
        let mut out = Vec::new();
        assert!(read_http_headers(&mut reader, &mut out).unwrap());
        assert_eq!(
            out,
            b"POST /rpc HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\n"
        );
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"body");

        // Clean EOF with empty input returns Ok(false).
        out.clear();
        let mut empty = BufReader::new(Cursor::new(b"".as_slice()));
        assert!(!read_http_headers(&mut empty, &mut out).unwrap());

        // Truncated headers hit unexpected EOF error.
        out.clear();
        let mut truncated = BufReader::new(Cursor::new(b"GET /healthz HTTP/1.1\r\n".as_slice()));
        assert_eq!(
            read_http_headers(&mut truncated, &mut out).unwrap_err(),
            "unexpected EOF in HTTP headers"
        );

        // Oversized headers (> 8 KiB) are rejected.
        out.clear();
        let huge = vec![b'A'; MAX_HTTP_HEADERS_BYTES + 16];
        let mut oversized = BufReader::new(Cursor::new(huge.as_slice()));
        assert_eq!(
            read_http_headers(&mut oversized, &mut out).unwrap_err(),
            "HTTP headers exceed 8 KiB"
        );
    }

    #[test]
    fn write_http_responses_format_json_and_text_correctly() {
        let mut json_out = Vec::new();
        write_http_response(&mut json_out, 200, "OK", b"{\"ok\":true}\n", false).unwrap();
        let json_str = String::from_utf8(json_out).unwrap();
        assert!(json_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(json_str.contains("Content-Type: application/json\r\n"));
        assert!(json_str.contains("Content-Length: 12\r\n"));
        assert!(json_str.contains("Connection: keep-alive\r\n"));
        assert!(json_str.ends_with("\r\n\r\n{\"ok\":true}\n"));

        let mut text_out = Vec::new();
        write_http_text_response(&mut text_out, 200, "OK", b"metric 1\n", true).unwrap();
        let text_str = String::from_utf8(text_out).unwrap();
        assert!(text_str.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n"));
        assert!(text_str.contains("Content-Length: 9\r\n"));
        assert!(text_str.contains("Connection: close\r\n"));
        assert!(text_str.ends_with("\r\n\r\nmetric 1\n"));
    }
}
