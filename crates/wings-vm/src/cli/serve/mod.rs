mod marshal;
use marshal::{
    expand_json_param, extract_bytes_array, is_struct_object_for_flat_leaf, match_flattened_args,
};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use wings_abi::{MAX_RECORD_REPLY_NODES, ValueType};
use wings_vm::{
    MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule, SchedulerHandle,
    SchedulerPid,
};

use super::io as cli_io;
use crate::cli;

mod http;
use http::{handle_http_connection, trim_ascii, write_http_response};

const MAX_LINE_BYTES: usize = 64 << 10;
const MAX_HTTP_HEADERS_BYTES: usize = 8 << 10;
const MAX_HTTP_BODY_BYTES: usize = 64 << 10;
const MAX_RESPONSE_BYTES: usize = 128 << 10;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const CONNECTION_THREAD_STACK: usize = 512 << 10;
const CONNECTION_QUOTA_BYTES: u64 = 2 << 20;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(not(unix))]
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(unix)]
const ACCEPT_POLL_TIMEOUT_MS: libc::c_int = 200;
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SHUTDOWN_WAKE_FD: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte: u8 = 1;
        // SAFETY: `write(2)` is async-signal-safe; ignoring EAGAIN/EBADF is intentional.
        let _ = unsafe { libc::write(fd, std::ptr::from_ref(&byte).cast(), 1) };
    }
}

#[cfg(unix)]
struct ShutdownSignalGuard {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
}

#[cfg(unix)]
impl ShutdownSignalGuard {
    fn install() -> Self {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        let mut fds = [-1; 2];
        let (read_fd, write_fd) = if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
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
            SHUTDOWN_WAKE_FD.store(fds[1], Ordering::Release);
            (fds[0], fds[1])
        } else {
            (-1, -1)
        };
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_shutdown_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        }
        Self { read_fd, write_fd }
    }

    fn wake_fd(&self) -> libc::c_int {
        self.read_fd
    }
}

#[cfg(unix)]
impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        SHUTDOWN_WAKE_FD.store(-1, Ordering::Release);
        if self.read_fd >= 0 {
            unsafe { libc::close(self.read_fd) };
        }
        if self.write_fd >= 0 {
            unsafe { libc::close(self.write_fd) };
        }
    }
}

#[cfg(not(unix))]
struct ShutdownSignalGuard;

#[cfg(not(unix))]
impl ShutdownSignalGuard {
    fn install() -> Self {
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        Self
    }
}

struct ConnectionTracker {
    active: Mutex<usize>,
    idle: Condvar,
}

impl ConnectionTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(0),
            idle: Condvar::new(),
        })
    }

    fn try_acquire(self: &Arc<Self>, limit: usize) -> Option<ConnectionGuard> {
        let mut count = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *count >= limit {
            return None;
        }
        *count += 1;
        Some(ConnectionGuard(Arc::clone(self)))
    }

    fn wait_until_idle(&self, deadline: Instant) -> bool {
        let mut count = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *count > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, _) = self
                .idle
                .wait_timeout(count, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            count = guard;
        }
        true
    }
}

struct ConnectionGuard(Arc<ConnectionTracker>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut count = self
            .0
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

type ConnectionJob = Box<dyn FnOnce() + Send + 'static>;

struct PoolQueue {
    jobs: VecDeque<ConnectionJob>,
    idle_workers: usize,
    spawned_workers: usize,
    closed: bool,
}

struct ServeWorkerPool {
    state: Arc<(Mutex<PoolQueue>, Condvar)>,
    handles: Mutex<Vec<thread::JoinHandle<()>>>,
    max_workers: usize,
    thread_name: &'static str,
    stack_size: usize,
}

impl ServeWorkerPool {
    fn new(max_workers: usize, thread_name: &'static str, stack_size: usize) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(PoolQueue {
                    jobs: VecDeque::new(),
                    idle_workers: 0,
                    spawned_workers: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            handles: Mutex::new(Vec::new()),
            max_workers: max_workers.max(1),
            thread_name,
            stack_size,
        }
    }

    fn submit(&self, job: ConnectionJob) -> Result<(), ConnectionJob> {
        let (lock, cvar) = &*self.state;
        let should_spawn = {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.closed {
                return Err(job);
            }
            queue.jobs.push_back(job);
            let spawn = queue.idle_workers == 0 && queue.spawned_workers < self.max_workers;
            if spawn {
                queue.spawned_workers += 1;
            }
            cvar.notify_one();
            spawn
        };
        if should_spawn {
            let state = Arc::clone(&self.state);
            match thread::Builder::new()
                .name(self.thread_name.into())
                .stack_size(self.stack_size)
                .spawn(move || Self::worker_loop(state))
            {
                Ok(handle) => {
                    self.handles
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(handle);
                }
                Err(_) => {
                    let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.spawned_workers = queue.spawned_workers.saturating_sub(1);
                }
            }
        }
        Ok(())
    }

    fn worker_loop(state: Arc<(Mutex<PoolQueue>, Condvar)>) {
        let (lock, cvar) = &*state;
        loop {
            let job = {
                let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                loop {
                    if let Some(job) = queue.jobs.pop_front() {
                        break Some(job);
                    }
                    if queue.closed {
                        break None;
                    }
                    queue.idle_workers += 1;
                    queue = cvar
                        .wait(queue)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue.idle_workers = queue.idle_workers.saturating_sub(1);
                }
            };
            match job {
                Some(run) => run(),
                None => return,
            }
        }
    }

    fn shutdown_and_join(&self) {
        let (lock, cvar) = &*self.state;
        {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.closed = true;
            cvar.notify_all();
        }
        let handles = std::mem::take(
            &mut *self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for handle in handles {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    fn spawned_workers(&self) -> usize {
        self.state
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .spawned_workers
    }
}

fn finish_graceful_drain(
    handle: &SchedulerHandle,
    tracker: &ConnectionTracker,
    pool: &ServeWorkerPool,
) {
    handle.begin_drain();
    let deadline = Instant::now() + GRACEFUL_DRAIN_TIMEOUT;
    let _ = tracker.wait_until_idle(deadline);
    pool.shutdown_and_join();
    let remaining = deadline.saturating_duration_since(Instant::now());
    let _ = handle.drain(remaining.max(Duration::from_millis(50)));
}

#[cfg(unix)]
fn wait_for_listener_ready(listener: &TcpListener, signal_guard: &ShutdownSignalGuard) {
    let mut pfds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: signal_guard.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds: libc::nfds_t = if signal_guard.wake_fd() >= 0 { 2 } else { 1 };
    // SAFETY: `pfds` points to valid `pollfd` entries for `nfds` descriptors.
    let _ = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, ACCEPT_POLL_TIMEOUT_MS) };
}

#[cfg(not(unix))]
fn wait_for_listener_ready(_listener: &TcpListener, _signal_guard: &ShutdownSignalGuard) {
    thread::sleep(ACCEPT_POLL_INTERVAL);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RpcEnvelope {
    message: String,
    #[serde(default)]
    args: Vec<Value>,
}

#[derive(Serialize)]
struct ErrorResponse<'msg> {
    error: &'msg str,
}

pub fn serve_stdio(
    cli_account: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let adapter = cli::Adapter::new(cli_account)?;
    let mut stdio = cli_io::Stdio::new(cli_account)?;
    let (reader, writer) = stdio.streams();
    let (mut line, _line_charge) = reserve_vec(cli_account, MAX_LINE_BYTES)?;
    let (mut out, _out_charge) = reserve_vec(cli_account, MAX_RESPONSE_BYTES)?;
    while read_bounded_line(reader, &mut line, MAX_LINE_BYTES)? {
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        let rpc: RpcEnvelope = serde_json::from_slice(trimmed).map_err(|e| e.to_string())?;
        out.clear();
        execute_rpc(
            cli_account,
            &adapter,
            entry_module,
            entry_pid,
            handle,
            max_steps,
            &rpc.message,
            &rpc.args,
            &mut out,
        )?;
        writer.write_all(&out).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ServeProtocol {
    Tcp,
    Http,
}

impl ServeProtocol {
    fn scheme(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Http => "http",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Http => "HTTP",
        }
    }

    fn thread_name(self) -> &'static str {
        match self {
            Self::Tcp => "wings-tcp-conn",
            Self::Http => "wings-http-conn",
        }
    }

    fn write_rejection(self, stream: &mut TcpStream, body: &[u8]) {
        match self {
            Self::Tcp => {
                let _ = stream.write_all(body);
            }
            Self::Http => {
                let _ = write_http_response(stream, 503, "Service Unavailable", body, true);
            }
        }
    }
}

pub fn serve_tcp(
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    serve_listener(
        ServeProtocol::Tcp,
        addr,
        app_tenant,
        entry_module,
        entry_pid,
        handle,
        max_steps,
    )
}

pub fn serve_http(
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    serve_listener(
        ServeProtocol::Http,
        addr,
        app_tenant,
        entry_module,
        entry_pid,
        handle,
        max_steps,
    )
}

fn serve_listener(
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
    let tracker = ConnectionTracker::new();
    let pool = ServeWorkerPool::new(
        MAX_CONCURRENT_CONNECTIONS,
        protocol.thread_name(),
        CONNECTION_THREAD_STACK,
    );
    loop {
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) || handle.is_draining() {
            break;
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                stream
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                wait_for_listener_ready(&listener, &signal_guard);
                continue;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => continue,
        };
        let Some(conn_guard) = tracker.try_acquire(MAX_CONCURRENT_CONNECTIONS) else {
            protocol.write_rejection(&mut stream, b"{\"error\":\"server_busy\"}\n");
            continue;
        };
        let conn_account = match app_tenant.process_accounted(Resources {
            bytes: CONNECTION_QUOTA_BYTES,
            ..Resources::default()
        }) {
            Ok(acc) => acc,
            Err(_) => {
                drop(conn_guard);
                protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
                continue;
            }
        };
        let thread_charge = match conn_account.reserve(Resources {
            bytes: (CONNECTION_THREAD_STACK + 65536) as u64,
            ..Resources::default()
        }) {
            Ok(charge) => charge,
            Err(_) => {
                drop(conn_guard);
                protocol.write_rejection(&mut stream, b"{\"error\":\"resource_exhausted\"}\n");
                continue;
            }
        };
        let module = entry_module.clone();
        let handle = handle.clone();
        let _ = pool.submit(Box::new(move || {
            let _guard = conn_guard;
            let _thread_charge = thread_charge;
            let _ = match protocol {
                ServeProtocol::Tcp => handle_tcp_connection(
                    stream,
                    &conn_account,
                    &module,
                    entry_pid,
                    &handle,
                    max_steps,
                ),
                ServeProtocol::Http => handle_http_connection(
                    stream,
                    &conn_account,
                    &module,
                    entry_pid,
                    &handle,
                    max_steps,
                ),
            };
        }));
    }
    finish_graceful_drain(handle, &tracker, &pool);
    Ok(())
}

fn announce_listening(scheme: &str, addr: SocketAddr) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{{\"listening\":\"{scheme}://{addr}\"}}")
        .and_then(|_| stdout.flush())
        .map_err(|e| e.to_string())
}

fn configure_stream(stream: &TcpStream) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(SOCKET_IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(SOCKET_IO_TIMEOUT))
        .map_err(|e| e.to_string())
}

fn handle_tcp_connection(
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
    let (mut line, _line_charge) = reserve_vec(account, MAX_LINE_BYTES)?;
    let (mut out, _out_charge) = reserve_vec(account, MAX_RESPONSE_BYTES)?;
    while read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES)? {
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        out.clear();
        let rpc_res: Result<RpcEnvelope, RpcError> =
            serde_json::from_slice(trimmed).map_err(|e| RpcError::BadRequest(e.to_string()));
        match rpc_res.and_then(|rpc| {
            execute_rpc(
                account,
                &adapter,
                entry_module,
                entry_pid,
                handle,
                max_steps,
                &rpc.message,
                &rpc.args,
                &mut out,
            )
        }) {
            Ok(()) => {
                writer.write_all(&out).map_err(|e| e.to_string())?;
                writer.flush().map_err(|e| e.to_string())?;
            }
            Err(err) => {
                out.clear();
                let message = err.message();
                serde_json::to_writer(&mut out, &ErrorResponse { error: &message })
                    .map_err(|e| e.to_string())?;
                out.push(b'\n');
                writer.write_all(&out).map_err(|e| e.to_string())?;
                writer.flush().map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<bool, String> {
    line.clear();
    loop {
        let buffer = reader.fill_buf().map_err(|e| e.to_string())?;
        if buffer.is_empty() {
            return Ok(!line.is_empty());
        }
        let length = buffer
            .iter()
            .position(|b| *b == b'\n')
            .map_or(buffer.len(), |idx| idx + 1);
        if length > limit - line.len() {
            return Err("input line exceeds 64 KiB".into());
        }
        let finished = buffer[length - 1] == b'\n';
        line.extend_from_slice(&buffer[..length]);
        reader.consume(length);
        if finished {
            return Ok(true);
        }
    }
}

fn reserve_vec(
    account: &ResourceAccount,
    capacity: usize,
) -> Result<(Vec<u8>, wings_vm::Reservation), String> {
    let charge = account.reserve(Resources {
        bytes: capacity as u64,
        ..Resources::default()
    })?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(capacity).map_err(|e| e.to_string())?;
    Ok((buf, charge))
}

enum RouteError {
    NotFound,
    BadRequest(String),
}

enum RpcError {
    UnknownHandler(String),
    BadRequest(String),
    Backpressure(String),
    TimedOut,
    Cancelled,
    HandlerFailed,
}

impl RpcError {
    fn http_status(&self) -> (u16, &'static str) {
        match self {
            Self::UnknownHandler(_) => (404, "Not Found"),
            Self::BadRequest(_) => (400, "Bad Request"),
            Self::Backpressure(_) => (503, "Service Unavailable"),
            Self::TimedOut => (504, "Gateway Timeout"),
            Self::Cancelled | Self::HandlerFailed => (500, "Internal Server Error"),
        }
    }

    fn message(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::UnknownHandler(name) => {
                std::borrow::Cow::Owned(format!("unknown handler {name}"))
            }
            Self::BadRequest(msg) | Self::Backpressure(msg) => std::borrow::Cow::Borrowed(msg),
            Self::TimedOut => std::borrow::Cow::Borrowed("request timed out"),
            Self::Cancelled => std::borrow::Cow::Borrowed("request cancelled"),
            Self::HandlerFailed => std::borrow::Cow::Borrowed("managed actor handler failed"),
        }
    }

    fn from_dispatch_error(err: String) -> Self {
        if err == wings_vm::VmError::MailboxFull.as_str()
            || err == wings_vm::VmError::RequestTableFull.as_str()
            || err.starts_with("resource_exhausted")
        {
            Self::Backpressure(err)
        } else {
            Self::BadRequest(err)
        }
    }
}

impl From<RpcError> for String {
    fn from(err: RpcError) -> Self {
        err.message().into_owned()
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_rpc(
    account: &ResourceAccount,
    adapter: &cli::Adapter,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
    message_name: &str,
    raw_args: &[Value],
    out: &mut Vec<u8>,
) -> Result<(), RpcError> {
    if !wings_artifact::valid_name(message_name) {
        return Err(RpcError::BadRequest("invalid handler name".into()));
    }
    let handler = entry_module
        .handler(message_name)
        .map_err(|_| RpcError::UnknownHandler(message_name.to_string()))?;
    let schema = handler.schema();
    let reply_type = schema.reply;
    let records = &entry_module.manifest().records;
    let mut leaves: [(ValueType, &Value); 64] = [(ValueType::Unit, &Value::Null); 64];
    let mut leaf_count = 0usize;
    if raw_args.len() == schema.parameters.len()
        && schema
            .parameters
            .iter()
            .zip(raw_args)
            .all(|((_, ty), val)| !is_struct_object_for_flat_leaf(*ty, val))
    {
        let mut node_budget = MAX_RECORD_REPLY_NODES;
        for ((_, ty), val) in schema.parameters.iter().zip(raw_args) {
            expand_json_param(
                records,
                *ty,
                val,
                &mut leaves,
                &mut leaf_count,
                &mut node_budget,
            )
            .map_err(RpcError::BadRequest)?;
        }
    } else {
        match_flattened_args(
            records,
            &schema.parameters,
            raw_args,
            &mut leaves,
            &mut leaf_count,
        )
        .map_err(RpcError::BadRequest)?;
    }

    let mut list_storage = [0i64; 64];
    let mut list_used = 0usize;
    let mut byte_count = 0usize;
    for (ty, val) in &leaves[..leaf_count] {
        match ty {
            ValueType::StringRef => {
                let s = val
                    .as_str()
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?;
                if s.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += s.len();
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(val).map_err(RpcError::BadRequest)?;
                if arr.len() > 65536 - byte_count {
                    return Err(RpcError::BadRequest(
                        "message strings and bytes exceed 65536 total bytes".into(),
                    ));
                }
                byte_count += arr.len();
            }
            _ => {}
        }
    }
    let _byte_charge = if byte_count > 0 {
        Some(
            account
                .reserve(Resources {
                    bytes: byte_count as u64,
                    ..Resources::default()
                })
                .map_err(RpcError::from_dispatch_error)?,
        )
    } else {
        None
    };
    let mut byte_storage = Vec::new();
    if byte_count > 0 {
        byte_storage
            .try_reserve_exact(byte_count)
            .map_err(|e| RpcError::Backpressure(e.to_string()))?;
    }
    let mut segments = [(0usize, 0usize); 64];
    for (idx, (ty, val)) in leaves[..leaf_count].iter().enumerate() {
        match ty {
            ValueType::ListRef => {
                let arr = val.as_array().ok_or_else(|| {
                    RpcError::BadRequest("expected an IntList array argument".into())
                })?;
                if arr.len() > 64 - list_used {
                    return Err(RpcError::BadRequest(
                        "message lists exceed 64 total integers".into(),
                    ));
                }
                let start = list_used;
                for item in arr {
                    let n = item.as_i64().ok_or_else(|| {
                        RpcError::BadRequest("expected i64 elements in IntList".into())
                    })?;
                    list_storage[list_used] = n;
                    list_used += 1;
                }
                segments[idx] = (start, arr.len());
            }
            ValueType::BytesRef => {
                let arr = extract_bytes_array(val).map_err(RpcError::BadRequest)?;
                let start = byte_storage.len();
                for item in arr {
                    let b = item
                        .as_u64()
                        .and_then(|n| u8::try_from(n).ok())
                        .ok_or_else(|| {
                            RpcError::BadRequest("expected 0..=255 byte elements".into())
                        })?;
                    byte_storage.push(b);
                }
                segments[idx] = (start, arr.len());
            }
            _ => {}
        }
    }

    let mut message_values = [MessageValue::Unit; 64];
    for (idx, (ty, val)) in leaves[..leaf_count].iter().enumerate() {
        message_values[idx] = match ty {
            ValueType::Int => MessageValue::Int(
                val.as_i64()
                    .ok_or_else(|| RpcError::BadRequest("expected an i64 argument".into()))?,
            ),
            ValueType::Bool => MessageValue::Bool(
                val.as_bool()
                    .ok_or_else(|| RpcError::BadRequest("expected a Bool argument".into()))?,
            ),
            ValueType::Unit => {
                if !val.is_null() {
                    return Err(RpcError::BadRequest("expected null for Unit".into()));
                }
                MessageValue::Unit
            }
            ValueType::StringRef => MessageValue::String(
                val.as_str()
                    .ok_or_else(|| RpcError::BadRequest("expected a String argument".into()))?,
            ),
            ValueType::ListRef => {
                let (start, len) = segments[idx];
                MessageValue::IntList(&list_storage[start..start + len])
            }
            ValueType::BytesRef => {
                let (start, len) = segments[idx];
                MessageValue::Bytes(&byte_storage[start..start + len])
            }
            ValueType::RecordRef(_) => unreachable!("records expanded to leaves"),
            ValueType::Pid | ValueType::RequestId => {
                return Err(RpcError::BadRequest(
                    "process capabilities are not JSON arguments".into(),
                ));
            }
        };
    }

    let values = &message_values[..leaf_count];
    if reply_type.is_none() {
        handle
            .send_values(entry_pid, &handler, values, max_steps)
            .map_err(RpcError::from_dispatch_error)?;
        adapter
            .write_reply_value(out, None)
            .map_err(RpcError::BadRequest)?;
        return Ok(());
    }
    let mut pending = handle
        .request_values(
            entry_pid,
            &handler,
            values,
            max_steps,
            Duration::from_secs(30),
        )
        .map_err(RpcError::from_dispatch_error)?;
    match pending
        .wait(Duration::from_secs(30))
        .map_err(RpcError::from_dispatch_error)?
    {
        Some(outcome) => match outcome.into_reply_value(reply_type) {
            Ok(reply) => adapter
                .write_reply_value(out, Some(&reply))
                .map_err(RpcError::BadRequest),
            Err(RequestOutcome::TimedOut) => Err(RpcError::TimedOut),
            Err(RequestOutcome::Cancelled) => Err(RpcError::Cancelled),
            Err(_) => Err(RpcError::HandlerFailed),
        },
        None => Err(RpcError::TimedOut),
    }
}

#[cfg(test)]
mod tests;
