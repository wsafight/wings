use super::http::append_http_response;
use super::poller::{
    ConnSlab, PollerEvent, ReactorPoller, SlabEntry, TOKEN_LISTENER, TOKEN_REPLY_WAKE,
    TOKEN_SIGNAL_WAKE,
};
use super::reactor_frames::{drain_buffered_frames, handle_readable};
use super::rpc::finish_rpc_outcome;
use super::*;

pub(super) const MAX_REACTOR_CONNECTIONS: usize = 1024;
pub(super) const REACTOR_READ_CHUNK: usize = 4096;
pub(super) const REACTOR_BUFFER_SHRINK_THRESHOLD: usize = 8192;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_millis(250);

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
    pub(super) stream: TcpStream,
    pub(super) account: ResourceAccount,
    pub(super) read_buf: Vec<u8>,
    pub(super) write_buf: Vec<u8>,
    write_pos: usize,
    pub(super) pending: Option<PendingResponse>,
    pub(super) close_after_write: bool,
    pub(super) eof_seen: bool,
    in_pending_list: bool,
    mute_read_while_pending: bool,
    reg_read: bool,
    reg_write: bool,
    pub(super) last_activity: Instant,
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
            eof_seen: false,
            in_pending_list: false,
            mute_read_while_pending: false,
            reg_read: true,
            reg_write: false,
            last_activity: Instant::now(),
        }
    }

    #[inline]
    pub(super) fn raw_fd(&self) -> std::os::fd::RawFd {
        self.stream.as_raw_fd()
    }

    #[inline]
    pub(super) fn has_write_pending(&self) -> bool {
        self.write_pos < self.write_buf.len()
    }

    #[inline]
    fn desired_interest(&self) -> (bool, bool) {
        let want_write = self.has_write_pending();
        let want_read = !self.close_after_write
            && !want_write
            && !self.eof_seen
            && (self.pending.is_none() || !self.mute_read_while_pending);
        (want_read, want_write)
    }

    fn sync_poller(&mut self, token: usize, poller: &mut ReactorPoller) {
        let (want_read, want_write) = self.desired_interest();
        if self.reg_read != want_read || self.reg_write != want_write {
            poller.update_conn(
                self.stream.as_raw_fd(),
                token,
                self.reg_read,
                self.reg_write,
                want_read,
                want_write,
            );
            self.reg_read = want_read;
            self.reg_write = want_write;
        }
    }

    pub(super) fn flush_write(&mut self) -> bool {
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
    let mut poller = ReactorPoller::new()?;
    poller.register_fixed(listener.as_raw_fd(), TOKEN_LISTENER);
    let reply_wake = ReplyWakePipe::install(handle);
    if let Some(ref pipe) = reply_wake {
        poller.register_fixed(pipe.read_fd, TOKEN_REPLY_WAKE);
    }
    if let Some(fd) = wake_fd.filter(|&fd| fd >= 0) {
        poller.register_fixed(fd, TOKEN_SIGNAL_WAKE);
    }

    let mut slab = ConnSlab::new();
    let mut pending_slots: Vec<usize> = Vec::new();
    let mut events: Vec<PollerEvent> = Vec::with_capacity(128);
    let mut scratch_out = Vec::new();
    let mut read_tmp = [0u8; REACTOR_READ_CHUNK];
    let mut last_idle_sweep = Instant::now();

    loop {
        if stop_flag.load(Ordering::Acquire) || handle.is_draining() {
            break;
        }
        // Dekker order: drain pipe + clear pending flag BEFORE polling in-flight
        // requests so any completion published concurrently writes a fresh wake byte.
        if let Some(ref pipe) = reply_wake {
            pipe.drain_and_ack();
        }
        poll_pending_requests(
            protocol,
            &adapter,
            entry,
            handle,
            max_steps,
            &mut slab,
            &mut pending_slots,
            &mut poller,
            &mut scratch_out,
        );

        let wait_timeout = if !pending_slots.is_empty() && reply_wake.is_none() {
            Duration::from_millis(1)
        } else {
            Duration::from_millis(ACCEPT_POLL_TIMEOUT_MS as u64)
        };
        poller.wait(wait_timeout, &mut events);

        let mut accept_ready = false;
        for ev in events.iter().copied() {
            match ev.token {
                TOKEN_LISTENER => accept_ready = true,
                TOKEN_REPLY_WAKE | TOKEN_SIGNAL_WAKE => {}
                token => {
                    let Some((slot, conn)) = slab.get_mut_by_token(token) else {
                        continue;
                    };
                    let mut alive = !ev.error;
                    if alive && ev.writable {
                        alive = conn.flush_write();
                        if alive
                            && !conn.has_write_pending()
                            && !conn.close_after_write
                            && !conn.read_buf.is_empty()
                        {
                            alive = drain_buffered_frames(
                                protocol,
                                conn,
                                &adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut scratch_out,
                            );
                        }
                        if alive
                            && conn.eof_seen
                            && conn.pending.is_none()
                            && !conn.has_write_pending()
                        {
                            alive = false;
                        }
                    }
                    if alive && ev.readable {
                        if conn.pending.is_some() {
                            conn.mute_read_while_pending = true;
                        } else if !conn.close_after_write && !conn.has_write_pending() {
                            alive = handle_readable(
                                protocol,
                                conn,
                                &mut read_tmp,
                                &adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut scratch_out,
                            );
                        }
                    }
                    if alive {
                        if conn.pending.is_some() && !conn.in_pending_list {
                            conn.in_pending_list = true;
                            pending_slots.push(slot);
                        }
                        conn.sync_poller(token, &mut poller);
                    } else {
                        slab.close_slot(slot, &mut poller);
                    }
                }
            }
        }

        if accept_ready {
            accept_connections(protocol, &listener, app_tenant, &mut slab, &mut poller);
        }

        let now = Instant::now();
        if !slab.is_empty() && now.saturating_duration_since(last_idle_sweep) >= IDLE_SWEEP_INTERVAL
        {
            last_idle_sweep = now;
            for slot in 0..slab.slots.len() {
                let expired = match slab.slots.get(slot) {
                    Some(SlabEntry::Occupied { conn, .. }) => {
                        conn.pending.is_none()
                            && !conn.has_write_pending()
                            && now.saturating_duration_since(conn.last_activity)
                                >= SOCKET_IO_TIMEOUT
                    }
                    _ => false,
                };
                if expired {
                    slab.close_slot(slot, &mut poller);
                }
            }
        }
    }

    // Graceful drain: wait briefly for in-flight requests and flush responses.
    handle.begin_drain();
    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    while !slab.is_empty() && Instant::now() < deadline {
        poll_pending_requests(
            protocol,
            &adapter,
            entry,
            handle,
            max_steps,
            &mut slab,
            &mut pending_slots,
            &mut poller,
            &mut scratch_out,
        );
        for slot in 0..slab.slots.len() {
            let keep = match slab.slots.get_mut(slot) {
                Some(SlabEntry::Occupied { conn, .. }) => {
                    if conn.has_write_pending() {
                        conn.flush_write()
                    } else {
                        conn.pending.is_some()
                    }
                }
                _ => continue,
            };
            if !keep {
                slab.close_slot(slot, &mut poller);
            }
        }
        if !slab.is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    drop(slab);
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = handle.drain(remaining.max(Duration::from_millis(50)));
    Ok(())
}

fn accept_connections(
    protocol: ServeProtocol,
    listener: &TcpListener,
    app_tenant: &ResourceAccount,
    slab: &mut ConnSlab,
    poller: &mut ReactorPoller,
) {
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if slab.len() >= MAX_REACTOR_CONNECTIONS {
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
        let fd = stream.as_raw_fd();
        let (_slot, token) = slab.insert(ReactorConn::new(stream, conn_account));
        poller.register_conn(fd, token);
    }
}

#[allow(clippy::too_many_arguments)]
fn poll_pending_requests(
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    slab: &mut ConnSlab,
    pending_slots: &mut Vec<usize>,
    poller: &mut ReactorPoller,
    scratch_out: &mut Vec<u8>,
) {
    let mut i = 0;
    while i < pending_slots.len() {
        let slot = pending_slots[i];
        let Some((conn, token)) = slab.get_mut(slot) else {
            pending_slots.swap_remove(i);
            continue;
        };
        let Some(mut pending) = conn.pending.take() else {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            continue;
        };
        match pending.request.wait(Duration::ZERO) {
            Ok(None) => {
                conn.pending = Some(pending);
                i += 1;
                continue;
            }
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
            }
            Err(err) => {
                let rpc_err = RpcError::Backpressure(err);
                conn.queue_rpc_error(protocol, &rpc_err, pending.http_close);
            }
        }
        conn.mute_read_while_pending = false;
        let mut alive = conn.flush_write();
        if alive
            && !conn.has_write_pending()
            && !conn.close_after_write
            && !conn.read_buf.is_empty()
        {
            alive = drain_buffered_frames(
                protocol,
                conn,
                adapter,
                entry,
                handle,
                max_steps,
                scratch_out,
            );
        }
        if alive && conn.eof_seen && conn.pending.is_none() && !conn.has_write_pending() {
            alive = false;
        }
        if !alive {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            slab.close_slot(slot, poller);
        } else if conn.pending.is_some() {
            conn.sync_poller(token, poller);
            i += 1;
        } else {
            conn.in_pending_list = false;
            pending_slots.swap_remove(i);
            conn.sync_poller(token, poller);
        }
    }
}
