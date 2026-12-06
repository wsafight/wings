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
    let mut saw_close = false;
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
                    saw_close = true;
                    close_conn = true;
                } else if token.eq_ignore_ascii_case("keep-alive") && !saw_close {
                    close_conn = false;
                }
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err("chunked Transfer-Encoding is not supported; use Content-Length");
        }
    }
    Ok((content_length.unwrap_or(0), close_conn))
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
    let conn = if close { "close" } else { "keep-alive" };
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    )
    .and_then(|_| writer.write_all(body))
    .and_then(|_| writer.flush())
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_http_request_headers_rejects_smuggling_vectors() {
        let scan = |lines: &[&str]| scan_http_request_headers(lines.iter().copied(), false);

        // Happy paths.
        assert_eq!(scan(&["Content-Length: 5"]), Ok((5, false)));
        assert_eq!(scan(&[]), Ok((0, false)));
        assert_eq!(scan(&["Host: example", "X-Foo: bar"]), Ok((0, false)));
        assert_eq!(scan(&["Connection: close"]), Ok((0, true)));
        assert_eq!(scan(&["Connection: close, keep-alive"]), Ok((0, true)));
        assert_eq!(
            scan(&["Connection: close", "Connection: keep-alive"]),
            Ok((0, true))
        );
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
    fn write_http_response_formats_json_correctly() {
        let mut json_out = Vec::new();
        write_http_response(&mut json_out, 200, "OK", b"{\"ok\":true}\n", false).unwrap();
        let json_str = String::from_utf8(json_out).unwrap();
        assert!(json_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(json_str.contains("Content-Type: application/json\r\n"));
        assert!(json_str.contains("Content-Length: 12\r\n"));
        assert!(json_str.contains("Connection: keep-alive\r\n"));
        assert!(json_str.ends_with("\r\n\r\n{\"ok\":true}\n"));
    }
}
