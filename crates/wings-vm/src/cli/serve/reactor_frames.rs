use super::http::parse_http_rpc_route;
use super::reactor::{
    PendingResponse, REACTOR_BUFFER_SHRINK_THRESHOLD, REACTOR_READ_CHUNK, ReactorConn,
};
use super::rpc::{RpcSubmission, submit_rpc};
use super::*;

pub(super) fn dispatch_tcp_frame(
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    scratch_out: &mut Vec<u8>,
) -> bool {
    let Some(newline_pos) = conn.read_buf.iter().position(|&b| b == b'\n') else {
        return true;
    };
    let line: Vec<u8> = conn.read_buf.drain(..=newline_pos).collect();
    let trimmed = trim_ascii(&line);
    if trimmed.is_empty() {
        return true;
    }
    scratch_out.clear();
    let rpc: RpcEnvelope = match serde_json::from_slice(trimmed) {
        Ok(rpc) => rpc,
        Err(err) => {
            conn.queue_rpc_error(
                ServeProtocol::Tcp,
                &RpcError::BadRequest(err.to_string()),
                false,
            );
            return true;
        }
    };
    let Some((entry_module, entry_pid)) = entry else {
        conn.queue_rpc_error(
            ServeProtocol::Tcp,
            &RpcError::UnknownHandler(rpc.message),
            false,
        );
        return true;
    };
    match submit_rpc(
        &conn.account,
        adapter,
        entry_module,
        entry_pid,
        handle,
        max_steps,
        &rpc.message,
        &rpc.args,
        scratch_out,
    ) {
        Ok(RpcSubmission::Immediate) => conn.write_buf.extend_from_slice(scratch_out),
        Ok(RpcSubmission::Pending {
            request,
            reply_type,
        }) => {
            conn.pending = Some(PendingResponse {
                request,
                reply_type,
                http_close: false,
            });
        }
        Err(err) => conn.queue_rpc_error(ServeProtocol::Tcp, &err, false),
    }
    true
}

pub(super) fn dispatch_http_frame(
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    scratch_out: &mut Vec<u8>,
) -> bool {
    let Some(header_end) = conn
        .read_buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
    else {
        if conn.read_buf.len() > MAX_HTTP_HEADERS_BYTES {
            conn.queue_http_json(
                400,
                "Bad Request",
                b"{\"error\":\"HTTP headers exceed 8 KiB\"}\n",
                true,
            );
        }
        return true;
    };
    let header_str = match std::str::from_utf8(&conn.read_buf[..header_end]) {
        Ok(s) => s,
        Err(_) => {
            conn.queue_http_json(
                400,
                "Bad Request",
                b"{\"error\":\"invalid UTF-8 HTTP headers\"}\n",
                true,
            );
            return true;
        }
    };
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let raw_target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("");
    if method.is_empty() || raw_target.is_empty() || !version.starts_with("HTTP/1.") {
        conn.queue_http_json(
            400,
            "Bad Request",
            b"{\"error\":\"malformed HTTP request line\"}\n",
            true,
        );
        return true;
    }
    let mut content_length = 0usize;
    let mut close_conn = version == "HTTP/1.0";
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            conn.queue_http_json(
                400,
                "Bad Request",
                b"{\"error\":\"malformed HTTP header\"}\n",
                true,
            );
            return true;
        };
        let val = val.trim();
        if name.eq_ignore_ascii_case("content-length") {
            match val.parse::<usize>() {
                Ok(len) if len <= MAX_HTTP_BODY_BYTES => content_length = len,
                _ => {
                    conn.queue_http_json(
                        400,
                        "Bad Request",
                        b"{\"error\":\"invalid or oversized Content-Length\"}\n",
                        true,
                    );
                    return true;
                }
            }
        } else if name.eq_ignore_ascii_case("connection") {
            if val.eq_ignore_ascii_case("close") {
                close_conn = true;
            } else if val.eq_ignore_ascii_case("keep-alive") {
                close_conn = false;
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            conn.queue_http_json(
                400,
                "Bad Request",
                b"{\"error\":\"chunked Transfer-Encoding is not supported; use Content-Length\"}\n",
                true,
            );
            return true;
        }
    }
    let total_len = header_end + content_length;
    if conn.read_buf.len() < total_len {
        return true;
    }
    let body: Vec<u8> = conn.read_buf[header_end..total_len].to_vec();
    conn.read_buf.drain(..total_len);
    let path = raw_target.split('?').next().unwrap_or(&raw_target);

    if method == "GET" && path == "/healthz" {
        if handle.is_draining() {
            conn.queue_http_json(
                503,
                "Service Unavailable",
                b"{\"ok\":false,\"draining\":true}\n",
                close_conn,
            );
        } else {
            conn.queue_http_json(200, "OK", b"{\"ok\":true}\n", close_conn);
        }
        return true;
    }
    if method == "GET" && path == "/metrics" {
        scratch_out.clear();
        let _ = serde_json::to_writer(&mut *scratch_out, &handle.metrics());
        scratch_out.push(b'\n');
        conn.queue_http_json(200, "OK", scratch_out, close_conn);
        return true;
    }
    if method == "GET" && path == "/metrics/prometheus" {
        let text = handle.metrics().to_prometheus_text();
        conn.queue_http_text(200, "OK", text.as_bytes(), close_conn);
        return true;
    }
    if method == "GET" && path == "/faults" {
        scratch_out.clear();
        let _ = serde_json::to_writer(&mut *scratch_out, &handle.recent_faults());
        scratch_out.push(b'\n');
        conn.queue_http_json(200, "OK", scratch_out, close_conn);
        return true;
    }
    if method != "POST" {
        conn.queue_http_json(404, "Not Found", b"{\"error\":\"not_found\"}\n", close_conn);
        return true;
    }
    match parse_http_rpc_route(path, &body) {
        Err(RouteError::NotFound) => {
            conn.queue_http_json(404, "Not Found", b"{\"error\":\"not_found\"}\n", close_conn);
        }
        Err(RouteError::BadRequest(err)) => {
            scratch_out.clear();
            let _ = serde_json::to_writer(&mut *scratch_out, &ErrorResponse { error: &err });
            scratch_out.push(b'\n');
            conn.queue_http_json(400, "Bad Request", scratch_out, close_conn);
        }
        Ok((msg_name, args)) => {
            let Some((entry_module, entry_pid)) = entry else {
                conn.queue_rpc_error(
                    ServeProtocol::Http,
                    &RpcError::UnknownHandler(msg_name),
                    close_conn,
                );
                return true;
            };
            scratch_out.clear();
            match submit_rpc(
                &conn.account,
                adapter,
                entry_module,
                entry_pid,
                handle,
                max_steps,
                &msg_name,
                &args,
                scratch_out,
            ) {
                Ok(RpcSubmission::Immediate) => {
                    conn.queue_http_json(200, "OK", scratch_out, close_conn);
                }
                Ok(RpcSubmission::Pending {
                    request,
                    reply_type,
                }) => {
                    conn.pending = Some(PendingResponse {
                        request,
                        reply_type,
                        http_close: close_conn,
                    });
                }
                Err(err) => conn.queue_rpc_error(ServeProtocol::Http, &err, close_conn),
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn drain_buffered_frames(
    protocol: ServeProtocol,
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    scratch_out: &mut Vec<u8>,
) -> bool {
    while conn.pending.is_none() && !conn.close_after_write && !conn.has_write_pending() {
        let before = conn.read_buf.len();
        if before == 0 {
            break;
        }
        let ok = match protocol {
            ServeProtocol::Tcp => {
                dispatch_tcp_frame(conn, adapter, entry, handle, max_steps, scratch_out)
            }
            ServeProtocol::Http => {
                dispatch_http_frame(conn, adapter, entry, handle, max_steps, scratch_out)
            }
        };
        if !ok {
            return false;
        }
        if conn.has_write_pending() && !conn.flush_write() {
            return false;
        }
        if conn.read_buf.len() == before {
            break;
        }
    }
    if conn.read_buf.is_empty() && conn.read_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
        conn.read_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_readable(
    protocol: ServeProtocol,
    conn: &mut ReactorConn,
    read_tmp: &mut [u8; REACTOR_READ_CHUNK],
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    scratch_out: &mut Vec<u8>,
) -> bool {
    let max_read = match protocol {
        ServeProtocol::Tcp => MAX_LINE_BYTES,
        ServeProtocol::Http => MAX_HTTP_HEADERS_BYTES + MAX_HTTP_BODY_BYTES,
    };
    loop {
        match conn.stream.read(read_tmp) {
            Ok(0) => {
                conn.eof_seen = true;
                break;
            }
            Ok(n) => {
                conn.last_activity = Instant::now();
                if conn.read_buf.len() + n > max_read {
                    if matches!(protocol, ServeProtocol::Http) {
                        conn.queue_http_json(
                            400,
                            "Bad Request",
                            b"{\"error\":\"request exceeds size limit\"}\n",
                            true,
                        );
                        return conn.flush_write();
                    }
                    return false;
                }
                conn.read_buf.extend_from_slice(&read_tmp[..n]);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    if !drain_buffered_frames(
        protocol,
        conn,
        adapter,
        entry,
        handle,
        max_steps,
        scratch_out,
    ) {
        return false;
    }
    if conn.eof_seen && conn.pending.is_none() && !conn.has_write_pending() {
        return false;
    }
    true
}
