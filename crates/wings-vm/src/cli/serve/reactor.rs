use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use super::http::append_http_response;
use super::json_arena::JsonScratch;
use super::poller::{
    ConnSlab, PollerEvent, ReactorPoller, SlabEntry, TOKEN_LISTENER, TOKEN_REPLY_WAKE,
    TOKEN_SIGNAL_WAKE,
};
use super::reactor_frames::{drain_buffered_frames, handle_readable};
use super::reactor_pool::{
    ActiveConnTicket, HandoffQueue, ReplyWakePipe, accept_connections, entry_for_shard,
};
use super::rpc::finish_rpc_outcome;
use super::*;

pub(super) const MAX_REACTOR_CONNECTIONS: usize = 1024;
pub(super) const REACTOR_READ_CHUNK: usize = 4096;
pub(super) const REACTOR_BUFFER_SHRINK_THRESHOLD: usize = 8192;
/// Hard cap on one connection's queued-but-unwritten bytes: replies have no
/// inherent size limit, so without it a single huge reply (or a stalled
/// reader absorbing many) grows `write_buf` unboundedly inside the 2 MiB
/// connection quota's blind spot.
pub(super) const MAX_REACTOR_WRITE_BUF_BYTES: usize = 1 << 20;
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct ReactorBuffers {
    pub(super) json: JsonScratch,
    pub(super) byte_args: Vec<u8>,
    pub(super) out: Vec<u8>,
}

impl ReactorBuffers {
    #[inline]
    fn shrink_if_oversized(&mut self) {
        if self.byte_args.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.byte_args.clear();
            self.byte_args.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
        }
        if self.out.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.out.clear();
            self.out.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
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
    _ticket: ActiveConnTicket,
    pub(super) buf_charge: Option<wings_vm::Reservation>,
    pub(super) read_buf: Vec<u8>,
    pub(super) read_pos: usize,
    pub(super) write_buf: Vec<u8>,
    write_pos: usize,
    pub(super) pending: Option<PendingResponse>,
    pub(super) close_after_write: bool,
    pub(super) eof_seen: bool,
    /// Last time queued output made write progress (or was first queued);
    /// `None` while nothing is pending. The idle sweep cannot use
    /// `last_activity` for stalled writers — it is only refreshed by
    /// successful writes, so a zero-window reader would pin the connection
    /// slot forever. Any progress resets this deadline, so slow readers
    /// survive and only permanently stuck connections are reclaimed.
    pub(super) write_progress_at: Option<Instant>,
    pub(super) frame_started_at: Option<Instant>,
    in_pending_list: bool,
    mute_read_while_pending: bool,
    reg_read: bool,
    reg_write: bool,
    pub(super) last_activity: Instant,
}

impl ReactorConn {
    pub(super) fn new(
        stream: TcpStream,
        account: ResourceAccount,
        ticket: ActiveConnTicket,
    ) -> Self {
        Self {
            stream,
            account,
            _ticket: ticket,
            buf_charge: None,
            read_buf: Vec::new(),
            read_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            pending: None,
            close_after_write: false,
            eof_seen: false,
            write_progress_at: None,
            frame_started_at: None,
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
    pub(super) fn unconsumed_len(&self) -> usize {
        self.read_buf.len().saturating_sub(self.read_pos)
    }

    #[inline]
    pub(super) fn has_unconsumed_read(&self) -> bool {
        self.read_pos < self.read_buf.len()
    }

    #[inline]
    pub(super) fn advance_read(&mut self, n: usize) {
        self.read_pos = (self.read_pos + n).min(self.read_buf.len());
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            self.frame_started_at = None;
        } else {
            self.frame_started_at = Some(Instant::now());
        }
    }

    #[inline]
    pub(super) fn compact_read_buf(&mut self) {
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            if self.read_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
                self.read_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
                let _ = self.sync_buf_quota();
            }
        } else if self.read_pos >= REACTOR_READ_CHUNK {
            let rem = self.read_buf.len() - self.read_pos;
            self.read_buf.copy_within(self.read_pos.., 0);
            self.read_buf.truncate(rem);
            self.read_pos = 0;
        }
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

    /// Writes as much of the queued output as the kernel accepts. Returns
    /// false when the connection must close: hard I/O error, zero-progress
    /// EOF, or a write buffer that already exceeds the hard cap.
    pub(super) fn flush_write(&mut self) -> bool {
        if self.write_buf.len() - self.write_pos > MAX_REACTOR_WRITE_BUF_BYTES {
            return false;
        }
        if !self.sync_buf_quota() {
            return false;
        }
        if self.write_pos == 0 && self.write_pos < self.write_buf.len() {
            self.write_progress_at.get_or_insert_with(Instant::now);
        }
        while self.write_pos < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_pos..]) {
                Ok(0) => return false,
                Ok(n) => {
                    self.write_pos += n;
                    self.last_activity = Instant::now();
                    self.write_progress_at = Some(Instant::now());
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => return true,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        self.write_buf.clear();
        self.write_pos = 0;
        self.write_progress_at = None;
        if self.write_buf.capacity() > REACTOR_BUFFER_SHRINK_THRESHOLD {
            self.write_buf.shrink_to(REACTOR_BUFFER_SHRINK_THRESHOLD);
            let _ = self.sync_buf_quota();
        }
        !self.close_after_write
    }

    /// True once queued output has gone without any write progress for the
    /// socket I/O timeout. Progress of any size resets the deadline, so slow
    /// readers survive and only permanently stuck zero-window clients are
    /// reclaimed — including ones that stall before their first byte.
    pub(super) fn write_stall_expired(&self, now: Instant) -> bool {
        self.write_progress_at
            .is_some_and(|since| now.saturating_duration_since(since) >= SOCKET_IO_TIMEOUT)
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

    pub(super) fn queue_rpc_error(
        &mut self,
        protocol: ServeProtocol,
        err: &RpcError,
        close: bool,
        scratch: &mut Vec<u8>,
    ) {
        scratch.clear();
        let message = err.message();
        let _ = serde_json::to_writer(&mut *scratch, &ErrorResponse { error: &message });
        scratch.push(b'\n');
        match protocol {
            ServeProtocol::Tcp => {
                self.write_buf.extend_from_slice(scratch);
                self.close_after_write |= close;
            }
            ServeProtocol::Http => {
                let (code, text) = err.http_status();
                self.queue_http_json(code, text, scratch, close);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_reactor_shard(
    shard: u8,
    protocol: ServeProtocol,
    listener: Option<&TcpListener>,
    handoff_rx: Option<&HandoffQueue>,
    handoff_tx: &[Arc<HandoffQueue>],
    active_conns: &Arc<AtomicUsize>,
    stop_flag: &AtomicBool,
    shard_stop: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entries: Option<(&ScalarModule, &[SchedulerPid])>,
    handle: &SchedulerHandle,
    max_steps: u64,
    adapter: &cli::Adapter,
    reply_wake: Option<&ReplyWakePipe<'_>>,
) -> Result<(), String> {
    let entry = entries.map(|(module, pids)| (module, entry_for_shard(pids, shard)));
    let mut poller = ReactorPoller::new()?;
    if let Some(l) = listener {
        poller.register_fixed(l.as_raw_fd(), TOKEN_LISTENER);
    }
    if let Some(pipe) = reply_wake {
        poller.register_fixed(pipe.read_fd, TOKEN_REPLY_WAKE);
    }
    if let Some(fd) = wake_fd.filter(|&fd| fd >= 0) {
        poller.register_fixed(fd, TOKEN_SIGNAL_WAKE);
    }

    let mut slab = ConnSlab::new();
    let mut pending_slots: Vec<usize> = Vec::new();
    let mut events: Vec<PollerEvent> = Vec::with_capacity(128);
    let mut bufs = ReactorBuffers::default();
    let mut read_tmp = [0u8; REACTOR_READ_CHUNK];
    let mut handoff_batch: Vec<ReactorConn> = Vec::new();
    let mut rr_cursor: usize = 0;
    let mut last_idle_sweep = Instant::now();

    loop {
        if stop_flag.load(Ordering::Acquire)
            || shard_stop.load(Ordering::Acquire)
            || handle.is_draining()
        {
            break;
        }
        // Dekker order: drain pipe + clear pending flag BEFORE polling in-flight
        // requests and incoming handoff queue so concurrent publishes wake again.
        if let Some(pipe) = reply_wake {
            pipe.drain_and_ack();
        }
        if let Some(rx) = handoff_rx {
            rx.drain_into(&mut handoff_batch);
            for conn in handoff_batch.drain(..) {
                let fd = conn.raw_fd();
                let (_slot, token) = slab.insert(conn);
                poller.register_conn(fd, token);
            }
        }
        poll_pending_requests(
            shard,
            protocol,
            adapter,
            entry,
            handle,
            max_steps,
            false,
            &mut slab,
            &mut pending_slots,
            &mut poller,
            &mut bufs,
        );
        bufs.shrink_if_oversized();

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
                            && conn.has_unconsumed_read()
                        {
                            alive = drain_buffered_frames(
                                shard, protocol, conn, adapter, entry, handle, max_steps, &mut bufs,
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
                                shard,
                                protocol,
                                conn,
                                &mut read_tmp,
                                adapter,
                                entry,
                                handle,
                                max_steps,
                                &mut bufs,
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

        if let Some(l) = listener.filter(|_| accept_ready) {
            accept_connections(
                protocol,
                l,
                app_tenant,
                active_conns,
                handoff_tx,
                &mut rr_cursor,
                &mut slab,
                &mut poller,
            );
        }

        let now = Instant::now();
        if !slab.is_empty() && now.saturating_duration_since(last_idle_sweep) >= IDLE_SWEEP_INTERVAL
        {
            last_idle_sweep = now;
            for slot in 0..slab.slots.len() {
                let expired = match slab.slots.get(slot) {
                    Some(SlabEntry::Occupied { conn, .. }) => {
                        conn.write_stall_expired(now)
                            || (conn.pending.is_none()
                                && conn.frame_started_at.is_some_and(|started| {
                                    now.saturating_duration_since(started) >= SOCKET_IO_TIMEOUT
                                }))
                            || (conn.pending.is_none()
                                && !conn.has_write_pending()
                                && now.saturating_duration_since(conn.last_activity)
                                    >= SOCKET_IO_TIMEOUT)
                    }
                    _ => false,
                };
                if expired {
                    slab.close_slot(slot, &mut poller);
                }
            }
        }
    }

    if listener.is_some() {
        shard_stop.store(true, Ordering::Release);
        handle.begin_drain();
        for tx in handoff_tx {
            tx.wake();
        }
    }
    if let Some(rx) = handoff_rx {
        rx.drain_into(&mut handoff_batch);
        for conn in handoff_batch.drain(..) {
            let fd = conn.raw_fd();
            let (_slot, token) = slab.insert(conn);
            poller.register_conn(fd, token);
        }
    }

    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    while !slab.is_empty() && Instant::now() < deadline {
        if let Some(pipe) = reply_wake {
            pipe.drain_and_ack();
        }
        poll_pending_requests(
            shard,
            protocol,
            adapter,
            entry,
            handle,
            max_steps,
            true,
            &mut slab,
            &mut pending_slots,
            &mut poller,
            &mut bufs,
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
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let wait_timeout = if !pending_slots.is_empty() && reply_wake.is_none() {
                    remaining.min(Duration::from_millis(1))
                } else {
                    remaining.min(Duration::from_millis(10))
                };
                poller.wait(wait_timeout, &mut events);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn poll_pending_requests(
    shard: u8,
    protocol: ServeProtocol,
    adapter: &cli::Adapter,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    draining: bool,
    slab: &mut ConnSlab,
    pending_slots: &mut Vec<usize>,
    poller: &mut ReactorPoller,
    bufs: &mut ReactorBuffers,
) {
    let now = Instant::now();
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
        match pending.request.poll(now) {
            Ok(None) => {
                conn.pending = Some(pending);
                i += 1;
                continue;
            }
            Ok(Some(outcome)) => {
                bufs.out.clear();
                match finish_rpc_outcome(adapter, pending.reply_type, outcome, &mut bufs.out) {
                    Ok(()) => match protocol {
                        ServeProtocol::Tcp => conn.write_buf.extend_from_slice(&bufs.out),
                        ServeProtocol::Http => {
                            conn.queue_http_json(200, "OK", &bufs.out, pending.http_close);
                        }
                    },
                    Err(err) => {
                        conn.queue_rpc_error(protocol, &err, pending.http_close, &mut bufs.out)
                    }
                }
            }
            Err(err) => {
                let rpc_err = RpcError::Backpressure(err);
                conn.queue_rpc_error(protocol, &rpc_err, pending.http_close, &mut bufs.out);
            }
        }
        conn.mute_read_while_pending = false;
        let mut alive = conn.flush_write();
        if alive
            && !draining
            && !conn.has_write_pending()
            && !conn.close_after_write
            && conn.has_unconsumed_read()
        {
            alive = drain_buffered_frames(
                shard, protocol, conn, adapter, entry, handle, max_steps, bufs,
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
