use super::reactor::{PendingResponse, REACTOR_READ_CHUNK, ReactorBuffers, ReactorConn};
use super::rpc::{RpcSubmission, submit_rpc};
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_tcp_frame(
    shard: u8,
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    bufs: &mut ReactorBuffers,
) -> bool {
    let unconsumed = &conn.read_buf[conn.read_pos..];
    let Some(newline_rel) = unconsumed.iter().position(|&b| b == b'\n') else {
        return true;
    };
    let frame_len = newline_rel + 1;
    let trimmed = trim_ascii(&unconsumed[..frame_len]);
    if trimmed.is_empty() {
        conn.advance_read(frame_len);
        return true;
    }
    bufs.out.clear();
    let outcome = match bufs.json.parse_envelope(trimmed) {
        Err(err) => Err(RpcError::BadRequest(err)),
        Ok((view, msg_name, args)) => match entry {
            None => Err(RpcError::UnknownHandler(msg_name.to_string())),
            Some((entry_module, entry_pid)) => submit_rpc(
                &conn.account,
                adapter,
                entry_module,
                entry_pid,
                handle,
                max_steps,
                view,
                msg_name,
                args,
                &mut bufs.byte_args,
                &mut bufs.out,
            ),
        },
    };
    conn.advance_read(frame_len);
    match outcome {
        Ok(RpcSubmission::Immediate) => conn.write_buf.extend_from_slice(&bufs.out),
        Ok(RpcSubmission::Pending {
            request,
            reply_type,
        }) => {
            request.bind_reactor_shard(shard);
            conn.pending = Some(PendingResponse {
                request,
                reply_type,
                http_close: false,
            });
        }
        Err(err) => conn.queue_rpc_error(ServeProtocol::Tcp, &err, false, &mut bufs.out),
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dispatch_http_frame(
    shard: u8,
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    bufs: &mut ReactorBuffers,
) -> bool {
    let unconsumed = &conn.read_buf[conn.read_pos..];
    let Some(header_end) = unconsumed
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
    else {
        if unconsumed.len() > MAX_HTTP_HEADERS_BYTES {
            conn.queue_http_json(
                400,
                "Bad Request",
                b"{\"error\":\"HTTP headers exceed 8 KiB\"}\n",
                true,
            );
        }
        return true;
    };
    let Ok(header_str) = std::str::from_utf8(&unconsumed[..header_end]) else {
        conn.queue_http_json(
            400,
            "Bad Request",
            b"{\"error\":\"invalid UTF-8 HTTP headers\"}\n",
            true,
        );
        return true;
    };
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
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
    if unconsumed.len() < total_len {
        return true;
    }
    let path = raw_target.split('?').next().unwrap_or(raw_target);
    let is_get = method == "GET";
    let is_post = method == "POST";

    if is_get && path == "/healthz" {
        conn.advance_read(total_len);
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
    if is_get && path == "/metrics" {
        conn.advance_read(total_len);
        bufs.out.clear();
        let _ = serde_json::to_writer(&mut bufs.out, &handle.metrics());
        bufs.out.push(b'\n');
        conn.queue_http_json(200, "OK", &bufs.out, close_conn);
        return true;
    }
    if is_get && path == "/metrics/prometheus" {
        conn.advance_read(total_len);
        let text = handle.metrics().to_prometheus_text();
        conn.queue_http_text(200, "OK", text.as_bytes(), close_conn);
        return true;
    }
    if is_get && path == "/faults" {
        conn.advance_read(total_len);
        bufs.out.clear();
        let _ = serde_json::to_writer(&mut bufs.out, &handle.recent_faults());
        bufs.out.push(b'\n');
        conn.queue_http_json(200, "OK", &bufs.out, close_conn);
        return true;
    }
    if !is_post {
        conn.advance_read(total_len);
        conn.queue_http_json(404, "Not Found", b"{\"error\":\"not_found\"}\n", close_conn);
        return true;
    }

    let body = &unconsumed[header_end..total_len];
    enum PostResult {
        NotFound,
        BadRoute(String),
        Submitted(Result<RpcSubmission, RpcError>),
    }
    bufs.out.clear();
    let post_res = match bufs.json.parse_http_route(path, body) {
        Err(RouteError::NotFound) => PostResult::NotFound,
        Err(RouteError::BadRequest(err)) => PostResult::BadRoute(err),
        Ok((view, msg_name, args)) => match entry {
            None => PostResult::Submitted(Err(RpcError::UnknownHandler(msg_name.to_string()))),
            Some((entry_module, entry_pid)) => PostResult::Submitted(submit_rpc(
                &conn.account,
                adapter,
                entry_module,
                entry_pid,
                handle,
                max_steps,
                view,
                msg_name,
                args,
                &mut bufs.byte_args,
                &mut bufs.out,
            )),
        },
    };
    conn.advance_read(total_len);

    match post_res {
        PostResult::NotFound => {
            conn.queue_http_json(404, "Not Found", b"{\"error\":\"not_found\"}\n", close_conn);
        }
        PostResult::BadRoute(err) => {
            bufs.out.clear();
            let _ = serde_json::to_writer(&mut bufs.out, &ErrorResponse { error: &err });
            bufs.out.push(b'\n');
            conn.queue_http_json(400, "Bad Request", &bufs.out, close_conn);
        }
        PostResult::Submitted(Ok(RpcSubmission::Immediate)) => {
            conn.queue_http_json(200, "OK", &bufs.out, close_conn);
        }
        PostResult::Submitted(Ok(RpcSubmission::Pending {
            request,
            reply_type,
        })) => {
            request.bind_reactor_shard(shard);
            conn.pending = Some(PendingResponse {
                request,
                reply_type,
                http_close: close_conn,
            });
        }
        PostResult::Submitted(Err(err)) => {
            conn.queue_rpc_error(ServeProtocol::Http, &err, close_conn, &mut bufs.out);
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn drain_buffered_frames(
    shard: u8,
    protocol: ServeProtocol,
    conn: &mut ReactorConn,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    bufs: &mut ReactorBuffers,
) -> bool {
    while conn.pending.is_none() && !conn.close_after_write && !conn.has_write_pending() {
        let before = conn.unconsumed_len();
        if before == 0 {
            break;
        }
        let ok = match protocol {
            ServeProtocol::Tcp => {
                dispatch_tcp_frame(shard, conn, adapter, entry, handle, max_steps, bufs)
            }
            ServeProtocol::Http => {
                dispatch_http_frame(shard, conn, adapter, entry, handle, max_steps, bufs)
            }
        };
        if !ok {
            return false;
        }
        if conn.has_write_pending() && !conn.flush_write() {
            return false;
        }
        if conn.unconsumed_len() == before {
            break;
        }
    }
    conn.compact_read_buf();
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_readable(
    shard: u8,
    protocol: ServeProtocol,
    conn: &mut ReactorConn,
    read_tmp: &mut [u8; REACTOR_READ_CHUNK],
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    bufs: &mut ReactorBuffers,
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
                if conn.unconsumed_len() + n > max_read {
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
        shard, protocol, conn, adapter, entry, handle, max_steps, bufs,
    ) {
        return false;
    }
    if conn.eof_seen && conn.pending.is_none() && !conn.has_write_pending() {
        return false;
    }
    true
}
