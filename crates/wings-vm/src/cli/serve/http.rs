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

pub(super) struct HttpRequestHeaders<'a> {
    pub content_length: usize,
    pub close_conn: bool,
    host: Option<&'a str>,
    origin: Option<&'a str>,
    content_type: Option<&'a str>,
}

impl HttpRequestHeaders<'_> {
    /// Restricts DNS-rebinding hostnames to the address accepted by this
    /// socket (plus `localhost`). Non-browser clients may omit Host on
    /// HTTP/1.0, but HTTP/1.1 requires exactly one valid field.
    pub fn validate_host(&self, version: &str, local_addr: SocketAddr) -> Result<(), &'static str> {
        let Some(host) = self.host else {
            return if version == "HTTP/1.1" {
                Err("missing Host header")
            } else {
                Ok(())
            };
        };
        let (name, port) = parse_authority(host).ok_or("invalid Host header")?;
        let normalized = name.strip_suffix('.').unwrap_or(name);
        let allowed = normalized.eq_ignore_ascii_case("localhost")
            || normalized
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip == local_addr.ip());
        if !allowed {
            return Err("Host is not allowed for this server");
        }
        if port.is_some_and(|port| port != local_addr.port()) {
            return Err("Host port does not match the listening socket");
        }
        Ok(())
    }

    /// A present Origin must be the same authority as Host. Requests without
    /// Origin remain available to non-browser clients; a cross-site browser
    /// fetch always exposes Origin (or the opaque `null` form) on POST.
    pub fn validate_origin(&self) -> Result<(), &'static str> {
        let Some(origin) = self.origin else {
            return Ok(());
        };
        let Some(host) = self.host else {
            return Err("Origin requires a matching Host header");
        };
        let (scheme, authority) = parse_origin(origin).ok_or("invalid Origin header")?;
        let (origin_host, origin_port) =
            parse_authority(authority).ok_or("invalid Origin header")?;
        let (host_name, host_port) = parse_authority(host).ok_or("invalid Host header")?;
        let same_host = origin_host.eq_ignore_ascii_case(host_name)
            || origin_host
                .strip_suffix('.')
                .unwrap_or(origin_host)
                .eq_ignore_ascii_case(host_name.strip_suffix('.').unwrap_or(host_name));
        if !same_host {
            return Err("cross-site Origin is not allowed");
        }
        let default_port = if scheme.eq_ignore_ascii_case("https") {
            443
        } else {
            80
        };
        if origin_port.unwrap_or(default_port) != host_port.unwrap_or(default_port) {
            return Err("cross-site Origin is not allowed");
        }
        Ok(())
    }

    pub fn validate_rpc_content_type(&self) -> Result<(), &'static str> {
        let Some(content_type) = self.content_type else {
            return Err("Content-Type must be application/json");
        };
        let media_type = content_type.split(';').next().unwrap_or("").trim();
        if media_type.eq_ignore_ascii_case("application/json") {
            Ok(())
        } else {
            Err("Content-Type must be application/json")
        }
    }
}

fn parse_authority(value: &str) -> Option<(&str, Option<u16>)> {
    if value.is_empty() || value.contains('@') || value.contains('/') {
        return None;
    }
    if let Some(rest) = value.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':'))
        {
            return None;
        }
        let suffix = &rest[close + 1..];
        let port = if suffix.is_empty() {
            None
        } else {
            let port = suffix.strip_prefix(':')?;
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port.parse::<u16>().ok()?)
        };
        return Some((host, port));
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            if host.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((host, Some(port.parse::<u16>().ok()?)))
        }
        Some(_) => None,
        None => Some((value, None)),
    }
}

fn parse_origin(value: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = value.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') || authority.contains('?') {
        return None;
    }
    Some((scheme, authority))
}

/// Validates framing and browser-facing request metadata in one pass.
/// Duplicate semantics-bearing fields are rejected rather than coalesced.
pub(super) fn scan_http_request_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
    initial_close: bool,
) -> Result<HttpRequestHeaders<'a>, &'static str> {
    let mut content_length: Option<usize> = None;
    let mut saw_close = false;
    let mut close_conn = initial_close;
    let mut host = None;
    let mut origin = None;
    let mut content_type = None;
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
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid or oversized Content-Length");
            }
            match val.parse::<usize>() {
                Ok(len) if len <= MAX_HTTP_BODY_BYTES => content_length = Some(len),
                _ => return Err("invalid or oversized Content-Length"),
            }
        } else if name.eq_ignore_ascii_case("host") {
            if host.is_some() {
                return Err("duplicate Host header");
            }
            host = Some(val);
        } else if name.eq_ignore_ascii_case("origin") {
            if origin.is_some() {
                return Err("duplicate Origin header");
            }
            origin = Some(val);
        } else if name.eq_ignore_ascii_case("content-type") {
            if content_type.is_some() {
                return Err("duplicate Content-Type header");
            }
            content_type = Some(val);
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
    Ok(HttpRequestHeaders {
        content_length: content_length.unwrap_or(0),
        close_conn,
        host,
        origin,
        content_type,
    })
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
        let scan = |lines: &[&str]| {
            scan_http_request_headers(lines.iter().copied(), false)
                .map(|headers| (headers.content_length, headers.close_conn))
        };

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
            scan_http_request_headers(["Connection: keep-alive"].iter().copied(), true)
                .map(|headers| (headers.content_length, headers.close_conn)),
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
        for invalid in ["", "+5", "-0", "5.0", "５"] {
            assert_eq!(
                scan(&[&format!("Content-Length: {invalid}")]),
                Err("invalid or oversized Content-Length"),
                "accepted invalid length {invalid:?}"
            );
        }
        assert_eq!(
            scan(&["Content-Length: 99999999"]),
            Err("invalid or oversized Content-Length")
        );
    }

    #[test]
    fn browser_request_guard_checks_host_origin_and_json_content_type() {
        let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let check = |host: &str, origin: Option<&str>, content_type: Option<&str>| {
            let mut lines = vec![format!("Host: {host}")];
            if let Some(origin) = origin {
                lines.push(format!("Origin: {origin}"));
            }
            if let Some(content_type) = content_type {
                lines.push(format!("Content-Type: {content_type}"));
            }
            let headers = scan_http_request_headers(lines.iter().map(String::as_str), false)
                .expect("valid header syntax");
            headers.validate_host("HTTP/1.1", addr)?;
            headers.validate_origin()?;
            headers.validate_rpc_content_type()
        };

        assert_eq!(
            check(
                "localhost:8080",
                Some("http://localhost:8080"),
                Some("application/json; charset=utf-8")
            ),
            Ok(())
        );
        assert_eq!(
            check(
                "127.0.0.1:8080",
                Some("http://127.0.0.1:8080"),
                Some("Application/JSON")
            ),
            Ok(())
        );
        assert_eq!(
            check("attacker.example", None, Some("application/json")),
            Err("Host is not allowed for this server")
        );
        assert_eq!(
            check("localhost:9090", None, Some("application/json")),
            Err("Host port does not match the listening socket")
        );
        assert_eq!(
            check(
                "localhost:8080",
                Some("http://attacker.example"),
                Some("application/json")
            ),
            Err("cross-site Origin is not allowed")
        );
        assert_eq!(
            check("localhost:8080", Some("null"), Some("application/json")),
            Err("invalid Origin header")
        );
        assert_eq!(
            check("localhost:8080", None, Some("text/plain")),
            Err("Content-Type must be application/json")
        );
        assert_eq!(
            check("localhost:8080", None, None),
            Err("Content-Type must be application/json")
        );

        let missing_host =
            scan_http_request_headers(["Content-Length: 0"].iter().copied(), false).unwrap();
        assert_eq!(
            missing_host.validate_host("HTTP/1.1", addr),
            Err("missing Host header")
        );
        assert!(
            scan_http_request_headers(["Content-Length: 0"].iter().copied(), false)
                .unwrap()
                .validate_host("HTTP/1.0", addr)
                .is_ok()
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
