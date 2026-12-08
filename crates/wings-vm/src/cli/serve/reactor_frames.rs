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
        if unconsumed.len() > MAX_LINE_BYTES {
            conn.queue_rpc_error(
                ServeProtocol::Tcp,
                &RpcError::BadRequest("request exceeds size limit".into()),
                true,
                &mut bufs.out,
            );
        }
        return true;
    };
    let frame_len = newline_rel + 1;
    if frame_len > MAX_LINE_BYTES {
        conn.queue_rpc_error(
            ServeProtocol::Tcp,
            &RpcError::BadRequest("request exceeds size limit".into()),
            true,
            &mut bufs.out,
        );
        return true;
    }
    let trimmed = unconsumed[..frame_len].trim_ascii();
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

fn reject_http_header_request(
    conn: &mut ReactorConn,
    bufs: &mut ReactorBuffers,
    status: u16,
    reason: &str,
    message: &str,
) {
    bufs.out.clear();
    let _ = serde_json::to_writer(&mut bufs.out, &ErrorResponse { error: message });
    bufs.out.push(b'\n');
    conn.queue_http_json(status, reason, &bufs.out, true);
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
    let header_scan = &unconsumed[..unconsumed.len().min(MAX_HTTP_HEADERS_BYTES)];
    let Some(header_end) = header_scan
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
    else {
        if unconsumed.len() >= MAX_HTTP_HEADERS_BYTES {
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
    if method.is_empty()
        || raw_target.is_empty()
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || parts.next().is_some()
    {
        conn.queue_http_json(
            400,
            "Bad Request",
            b"{\"error\":\"malformed HTTP request line\"}\n",
            true,
        );
        return true;
    }
    let headers = match scan_http_request_headers(lines, version == "HTTP/1.0") {
        Ok(headers) => headers,
        Err(msg) => {
            reject_http_header_request(conn, bufs, 400, "Bad Request", msg);
            return true;
        }
    };
    let close_conn = headers.close_conn;
    let path = raw_target.split('?').next().unwrap_or(raw_target);
    let is_get = method == "GET";
    let is_post = method == "POST";
    let Ok(local_addr) = conn.stream.local_addr() else {
        reject_http_header_request(
            conn,
            bufs,
            400,
            "Bad Request",
            "missing local socket address",
        );
        return true;
    };
    if let Err(msg) = headers.validate_host(version, local_addr) {
        reject_http_header_request(conn, bufs, 403, "Forbidden", msg);
        return true;
    }
    if let Err(msg) = headers.validate_origin() {
        reject_http_header_request(conn, bufs, 403, "Forbidden", msg);
        return true;
    }
    if is_post {
        if let Err(msg) = headers.validate_rpc_content_type() {
            reject_http_header_request(conn, bufs, 415, "Unsupported Media Type", msg);
            return true;
        }
    }

    let total_len = header_end + headers.content_length;
    if unconsumed.len() < total_len {
        return true;
    }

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
    let max_read_buffer = match protocol {
        ServeProtocol::Tcp => MAX_LINE_BYTES * 2,
        ServeProtocol::Http => (MAX_HTTP_HEADERS_BYTES + MAX_HTTP_BODY_BYTES) * 2,
    };
    loop {
        if conn.unconsumed_len() >= max_read_buffer {
            break;
        }
        match conn.stream.read(read_tmp) {
            Ok(0) => {
                conn.eof_seen = true;
                break;
            }
            Ok(n) => {
                let now = Instant::now();
                conn.last_activity = now;
                if conn.frame_started_at.is_none() {
                    conn.frame_started_at = Some(now);
                }
                conn.read_buf.extend_from_slice(&read_tmp[..n]);
                if !conn.sync_buf_quota() {
                    return false;
                }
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

impl ReactorConn {
    #[inline]
    pub(super) fn sync_buf_quota(&mut self) -> bool {
        let target = (self.read_buf.capacity() + self.write_buf.capacity()) as u64;
        if let Some(charge) = self.buf_charge.as_mut() {
            if target == 0 {
                self.buf_charge = None;
                return true;
            }
            charge.resize_bytes(target).is_ok()
        } else if target > 0 {
            match self.account.reserve(Resources {
                bytes: target,
                ..Resources::default()
            }) {
                Ok(charge) => {
                    self.buf_charge = Some(charge);
                    true
                }
                Err(_) => false,
            }
        } else {
            true
        }
    }
}
