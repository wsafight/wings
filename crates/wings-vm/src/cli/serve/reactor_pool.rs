use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use super::poller::{ConnSlab, ReactorPoller};
use super::reactor::{MAX_REACTOR_CONNECTIONS, ReactorConn, run_reactor_shard};
use super::*;

const REACTOR_THREAD_STACK: usize = 512 << 10;

/// Binds reactor shard `shard` to one entry instance for the shard's lifetime.
#[inline]
pub(super) fn entry_for_shard<T: Copy>(entries: &[T], shard: u8) -> T {
    entries[usize::from(shard) % entries.len()]
}

pub(super) struct ActiveConnTicket(Arc<AtomicUsize>);

impl ActiveConnTicket {
    pub(super) fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Relaxed);
        while cur < limit {
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(Self(Arc::clone(counter))),
                Err(actual) => cur = actual,
            }
        }
        None
    }
}

impl Drop for ActiveConnTicket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct ReplyWakePipe<'a> {
    pub(super) shard: usize,
    pub(super) read_fd: libc::c_int,
    pub(super) write_fd: libc::c_int,
    handle: &'a SchedulerHandle,
}

impl<'a> ReplyWakePipe<'a> {
    pub(super) fn install_shard(handle: &'a SchedulerHandle, shard: usize) -> Option<Self> {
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
        handle.set_reply_wake_fd_shard(shard, fds[1]);
        Some(Self {
            shard,
            read_fd: fds[0],
            write_fd: fds[1],
            handle,
        })
    }

    pub(super) fn drain_and_ack(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe { libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
        self.handle.ack_reply_wake_shard(self.shard);
    }
}

impl Drop for ReplyWakePipe<'_> {
    fn drop(&mut self) {
        self.handle.set_reply_wake_fd_shard(self.shard, -1);
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

pub(super) struct HandoffQueue {
    incoming: Mutex<Vec<ReactorConn>>,
    shard: usize,
    handle: SchedulerHandle,
}

impl HandoffQueue {
    fn new(shard: usize, handle: &SchedulerHandle) -> Arc<Self> {
        Arc::new(Self {
            incoming: Mutex::new(Vec::new()),
            shard,
            handle: handle.clone(),
        })
    }

    pub(super) fn push_and_wake(&self, conn: ReactorConn) {
        self.incoming
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(conn);
        self.wake();
    }

    pub(super) fn wake(&self) {
        self.handle.notify_reactor_shard(self.shard);
    }

    pub(super) fn drain_into(&self, out: &mut Vec<ReactorConn>) {
        let mut guard = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
        out.append(&mut *guard);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor(
    protocol: ServeProtocol,
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pids: &[SchedulerPid],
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
        Some((entry_module, entry_pids)),
        handle,
        max_steps,
    )
}

/// `entry` pairs the entry module with the spawned entry instances; every
/// reactor shard `i` binds to `entries[i % entries.len()]` for its whole
/// lifetime, so a shard never contends on another shard's entry mailbox.
#[allow(clippy::too_many_arguments)]
pub(super) fn serve_reactor_on_listener(
    protocol: ServeProtocol,
    listener: TcpListener,
    stop_flag: &AtomicBool,
    wake_fd: Option<libc::c_int>,
    app_tenant: &ResourceAccount,
    entry: Option<(&ScalarModule, &[SchedulerPid])>,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let adapter_account = app_tenant.process_accounted(Resources {
        bytes: CONNECTION_QUOTA_BYTES,
        ..Resources::default()
    })?;
    let adapter = cli::Adapter::new(&adapter_account)?;
    let reply_wake_0 = ReplyWakePipe::install_shard(handle, 0);

    let desired_shards = handle.worker_count().clamp(1, wings_vm::MAX_REACTOR_SHARDS);
    let active_conns = Arc::new(AtomicUsize::new(0));
    let shard_stop = AtomicBool::new(false);

    thread::scope(|scope| -> Result<(), String> {
        let mut handoff_tx: Vec<Arc<HandoffQueue>> = Vec::new();
        let mut worker_handles = Vec::new();

        for shard_idx in 1..desired_shards {
            let Ok(worker_account) = app_tenant.process_accounted(Resources {
                bytes: CONNECTION_QUOTA_BYTES + (REACTOR_THREAD_STACK + 65536) as u64,
                ..Resources::default()
            }) else {
                break;
            };
            let Ok(stack_charge) = worker_account.reserve(Resources {
                bytes: (REACTOR_THREAD_STACK + 65536) as u64,
                ..Resources::default()
            }) else {
                break;
            };
            let Ok(worker_adapter) = cli::Adapter::new(&worker_account) else {
                break;
            };
            let Some(worker_wake) = ReplyWakePipe::install_shard(handle, shard_idx) else {
                break;
            };
            let queue = HandoffQueue::new(shard_idx, handle);
            let queue_rx = Arc::clone(&queue);
            let active_clone = Arc::clone(&active_conns);
            let shard_stop_ref = &shard_stop;

            let spawned = thread::Builder::new()
                .name(format!("wings-reactor-{shard_idx}"))
                .stack_size(REACTOR_THREAD_STACK)
                .spawn_scoped(scope, move || {
                    let _account = worker_account;
                    let _stack = stack_charge;
                    let wake = worker_wake;
                    let _ = run_reactor_shard(
                        shard_idx as u8,
                        protocol,
                        None,
                        Some(&queue_rx),
                        &[],
                        &active_clone,
                        stop_flag,
                        shard_stop_ref,
                        None,
                        app_tenant,
                        entry,
                        handle,
                        max_steps,
                        &worker_adapter,
                        Some(&wake),
                    );
                });
            match spawned {
                Ok(join_handle) => {
                    handoff_tx.push(queue);
                    worker_handles.push(join_handle);
                }
                Err(_) => break,
            }
        }

        let res = run_reactor_shard(
            0,
            protocol,
            Some(&listener),
            None,
            &handoff_tx,
            &active_conns,
            stop_flag,
            &shard_stop,
            wake_fd,
            app_tenant,
            entry,
            handle,
            max_steps,
            &adapter,
            reply_wake_0.as_ref(),
        );

        shard_stop.store(true, Ordering::Release);
        for tx in &handoff_tx {
            tx.wake();
        }
        for join_handle in worker_handles {
            let _ = join_handle.join();
        }
        res?;

        let report = handle.drain(GRACEFUL_DRAIN_TIMEOUT.min(Duration::from_millis(250)));
        if !report.drained {
            eprintln!("wings-vm: scheduler drain incomplete: {report:?}");
        }
        Ok(())
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn accept_connections(
    protocol: ServeProtocol,
    listener: &TcpListener,
    app_tenant: &ResourceAccount,
    active_conns: &Arc<AtomicUsize>,
    handoff_tx: &[Arc<HandoffQueue>],
    rr_cursor: &mut usize,
    slab: &mut ConnSlab,
    poller: &mut ReactorPoller,
) {
    let total_shards = 1 + handoff_tx.len();
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let Some(ticket) = ActiveConnTicket::try_acquire(active_conns, MAX_REACTOR_CONNECTIONS)
        else {
            let _ = stream.set_nonblocking(true);
            protocol.write_rejection(&mut stream, b"{\"error\":\"server_busy\"}\n");
            continue;
        };
        let conn_account = match app_tenant.process_accounted(Resources {
            bytes: CONNECTION_QUOTA_BYTES,
            ..Resources::default()
        }) {
            Ok(acc) => acc,
            Err(_) => {
                drop(ticket);
                let _ = stream.set_nonblocking(true);
                protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        let conn = ReactorConn::new(stream, conn_account, ticket);
        let target = *rr_cursor % total_shards;
        *rr_cursor = rr_cursor.wrapping_add(1);
        if target == 0 {
            let fd = conn.raw_fd();
            let (_slot, token) = slab.insert(conn);
            poller.register_conn(fd, token);
        } else {
            handoff_tx[target - 1].push_and_wake(conn);
        }
    }
}
