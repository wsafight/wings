use super::http::append_http_response;
use super::reactor_frames::{dispatch_http_frame, dispatch_tcp_frame};
use super::rpc::finish_rpc_outcome;
use super::*;

pub(super) const MAX_REACTOR_CONNECTIONS: usize = 1024;
const REACTOR_READ_CHUNK: usize = 4096;
const REACTOR_BUFFER_SHRINK_THRESHOLD: usize = 8192;

struct ReplyWakePipe<'a> {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
    handle: &'a SchedulerHandle,
}

impl<'a> ReplyWakePipe<'a> {
    fn install(handle: &'a SchedulerHandle) -> Option<Self> {
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        for &fd in &fds {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
        }
        handle.set_reply_wake_fd(fds[1]);
        Some(Self {
            read_fd: fds[0],
            write_fd: fds[1],
            handle,
        })
    }

    fn drain_and_ack(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
        self.handle.ack_reply_wake();
    }
}

impl Drop for ReplyWakePipe<'_> {
    fn drop(&mut self) {
        self.handle.set_reply_wake_fd(-1);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

pub(super) struct PendingResponse {
    pub(super) request: wings_vm::IngressRequest,
    pub(super) reply_type: Option<ValueType>,
    pub(super) http_close: bool,
}

pub(super) struct ReactorConn {
    stream: TcpStream,
    pub(super) account: ResourceAccount,
    pub(super) read_buf: Vec<u8>,
    pub(super) write_buf: Vec<u8>,
    write_pos: usize,
    pub(super) pending: Option<PendingResponse>,
    close_after_write: bool,
    last_activity: Instant,
}

impl ReactorConn {
    fn new(stream: TcpStream, account: ResourceAccount) -> Self {
        Self {
            stream,
            account,
            read_buf: Vec::new(),
            write_buf: Vec::new(),
            write_pos: 0,
            pending: None,
            close_after_write: false,
            last_activity: Instant::now(),
        }
    }

    fn has_write_pending(&self) -> bool {
        self.write_pos < self.write_buf.len()
    }

    fn flush_write(&mut self) -> bool {
        while self.write_pos < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_pos..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.write_pos += n;
                    self.last_activity = Instant::now();
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        if self.write_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.write_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
        !self.close_after_write
    }

    pub(super) fn queue_http_json(&mut self, status: u16, text: &str, body: &[u8], close: bool) {
        append_http_response(
            &mut self.write_buf,
            status,
            text,
            "application/json",
            body,
            close,
        );
        self.close_after_write |= close;
    }

    pub(super) fn queue_http_text(&mut self, status: u16, text: &str, body: &[u8], close: bool) {
        append_http_response(
            &mut self.write_buf,
            status,
            text,
            "text/plain; version=0.0.4; charset=utf-8",
            body,
            close,
        );
        self.close_after_write |= close;
    }

    pub(super) fn queue_rpc_error(&mut self, protocol: ServeProtocol, err: &RpcError, close: bool) {
        let mut body = Vec::new();
        let message = err.message();
        let _ = serde_json::to_writer(&mut body, &ErrorResponse { error: &message });
        body.push(b'\n');
        match protocol {
            ServeProtocol::Tcp => self.write_buf.extend_from_slice(&body),
            ServeProtocol::Http => {
                let (code, text) = err.http_status();
                self.queue_http_json(code, text, &body, close);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor(
    protocol: ServeProtocol,
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .map_err(|e| format!("failed to bind {} {addr}: {e}", protocol.label()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("failed to configure {} listener: {e}", protocol.label()))?;
    let signal_guard = ShutdownSignalGuard::install();
    let local_addr = listener.local_addr().map_err(|e| e.to_string())?;
    announce_listening(protocol.scheme(), local_addr)?;
    serve_reactor_on_listener(
        protocol,
        listener,
        &SHUTDOWN_REQUESTED,
        Some(signal_guard.wake_fd()),
        app_tenant,
        Some((entry_module, entry_pid)),
        handle,
        max_steps,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor_on_listener(
    protocol: ServeProtocol,
    listener: TcpListener,
    stop_flag: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let adapter_account = app_tenant.process_accounted(Resources {
        bytes: CONNECTION_QUOTA_BYTES,
        ..Resources::default()
    })?;
    let adapter = cli::Adapter::new(&adapter_account)?;
    let reply_wake = ReplyWakePipe::install(handle);
    let mut conns: Vec<ReactorConn> = Vec::new();
    let mut scratch_out = Vec::new();
    let mut pfds: Vec<libc::pollfd> = Vec::new();
    let mut read_tmp = [0u8; REACTOR_READ_CHUNK];

    loop {
        if stop_flag.load(Ordering::Acquire) || handle.is_draining() {
            break;
        }
        // Dekker order: drain pipe + clear pending flag BEFORE scanning replies
        // so any completion published concurrently writes a fresh wake byte.
        if let Some(ref pipe) = reply_wake {
            pipe.drain_and_ack();
        }
        let has_pending = poll_pending_requests(protocol, &adapter, &mut conns, &mut scratch_out);
        let has_writes = conns.iter().any(ReactorConn::has_write_pending);

        pfds.clear();
        pfds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        if let Some(ref pipe) = reply_wake {
            pfds.push(libc::pollfd {
                fd: pipe.read_fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        if let Some(fd) = wake_fd.filter(|&fd| fd >= 0) {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let conn_base = pfds.len();
        for conn in &conns {
            let mut events: libc::c_short = 0;
            if conn.has_write_pending() {
                events |= libc::POLLOUT;
            }
            if conn.pending.is_none() && !conn.close_after_write && !conn.has_write_pending() {
                events |= libc::POLLIN;
            }
            pfds.push(libc::pollfd {
                fd: conn.stream.as_raw_fd(),
                events,
                revents: 0,
            });
        }
        let timeout_ms = if has_writes || (has_pending && reply_wake.is_none()) {
            1
        } else {
            ACCEPT_POLL_TIMEOUT_MS
        };
        // SAFETY: `pfds` contains valid raw descriptors for the duration of `poll`.
        let ready =
            unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            continue;
        }

        // 1. Handle existing connections (writes first, then reads & parsing).
        let now = Instant::now();
        let mut idx = 0;
        while idx < conns.len() {
            let revents = pfds[conn_base + idx].revents;
            let mut alive = true;
            if (revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                alive = false;
            }
            if alive && (revents & libc::POLLOUT) != 0 {
                alive = conns[idx].flush_write();
            }
            if alive && (revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
                alive = handle_readable(
                    protocol,
                    &mut conns[idx],
                    &mut read_tmp,
                    &adapter,
                    entry,
                    handle,
                    max_steps,
                    &mut scratch_out,
                );
            }
            if alive
                && conns[idx].pending.is_none()
                && !conns[idx].has_write_pending()
                && now.saturating_duration_since(conns[idx].last_activity) >= SOCKET_IO_TIMEOUT
            {
                alive = false;
            }
            if alive {
                idx += 1;
            } else {
                conns.swap_remove(idx);
                pfds.swap_remove(conn_base + idx);
            }
        }

        // 2. Accept newly arrived connections (non-blocking burst).
        if (pfds[0].revents & libc::POLLIN) != 0 {
            accept_connections(protocol, &listener, app_tenant, &mut conns);
        }
    }

    // Graceful drain: wait briefly for in-flight requests and flush responses.
    handle.begin_drain();
    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    while !conns.is_empty() && Instant::now() < deadline {
        let _ = poll_pending_requests(protocol, &adapter, &mut conns, &mut scratch_out);
        let mut idx = 0;
        while idx < conns.len() {
            let alive = if conns[idx].has_write_pending() {
                conns[idx].flush_write()
            } else {
                conns[idx].pending.is_some()
            };
            if alive {
                idx += 1;
            } else {
                conns.swap_remove(idx);
            }
        }
        if !conns.is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    conns.clear();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = handle.drain(remaining.max(Duration::from_millis(50)));
    Ok(())
}

fn accept_connections(
    protocol: ServeProtocol,
    listener: &TcpListener,
    app_tenant: &ResourceAccount,
    conns: &mut Vec<ReactorConn>,
) {
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if conns.len() >= MAX_REACTOR_CONNECTIONS {
            let _ = stream.set_nonblocking(false);
            protocol.write_rejection(&mut stream, b"{\"error\":\"server_busy\"}\n");
            continue;
        }
        let conn_account = match app_tenant.process_accounted(Resources {
            bytes: CONNECTION_QUOTA_BYTES,
            ..Resources::default()
        }) {
            Ok(acc) => acc,
            Err(_) => {
                let _ = stream.set_nonblocking(false);
                protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        conns.push(ReactorConn::new(stream, conn_account));
    }
}

fn poll_pending_requests(
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    conns: &mut Vec<ReactorConn>,
    scratch_out: &mut Vec<u8>,
) -> bool {
    let mut any_pending = false;
    let mut idx = 0;
    while idx < conns.len() {
        let conn = &mut conns[idx];
        let mut alive = true;
        if let Some(mut pending) = conn.pending.take() {
            match pending.request.wait(Duration::ZERO) {
                Ok(Some(outcome)) => {
                    scratch_out.clear();
                    match finish_rpc_outcome(adapter, pending.reply_type, outcome, scratch_out) {
                        Ok(()) => match protocol {
                            ServeProtocol::Tcp => conn.write_buf.extend_from_slice(scratch_out),
                            ServeProtocol::Http => {
                                conn.queue_http_json(200, "OK", scratch_out, pending.http_close);
                            }
                        },
                        Err(err) => conn.queue_rpc_error(protocol, &err, pending.http_close),
                    }
                    alive = conn.flush_write();
                }
                Ok(None) => {
                    conn.pending = Some(pending);
                    any_pending = true;
                }
                Err(err) => {
                    let rpc_err = RpcError::Backpressure(err);
                    conn.queue_rpc_error(protocol, &rpc_err, pending.http_close);
                    alive = conn.flush_write();
                }
            }
        }
        if alive {
            idx += 1;
        } else {
            conns.swap_remove(idx);
        }
    }
    any_pending
}

#[allow(clippy::too_many_arguments)]
fn handle_readable(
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
    let mut eof = false;
    loop {
        match conn.stream.read(read_tmp) {
            Ok(0) => {
                eof = true;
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
    if eof && conn.pending.is_none() && !conn.has_write_pending() {
        return false;
    }
    if conn.read_buf.is_empty() && conn.read_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
        conn.read_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
    }
    true
}
