mod marshal;
use marshal::{
    expand_json_param, extract_bytes_array, is_struct_object_for_flat_leaf, match_flattened_args,
};
#[cfg(any(not(unix), test))]
use std::collections::VecDeque;
#[cfg(any(not(unix), test))]
use std::io::BufReader;
use std::io::{BufRead, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
#[cfg(any(not(unix), test))]
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use wings_abi::{MAX_RECORD_REPLY_NODES, ValueType};
use wings_vm::{
    MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule, SchedulerHandle,
    SchedulerPid,
};

use super::io as cli_io;
use crate::cli;

mod http;
mod json_arena;
#[cfg(unix)]
mod poller;
mod pool;
#[cfg(unix)]
mod reactor;
#[cfg(unix)]
mod reactor_frames;
#[cfg(unix)]
mod reactor_pool;
mod rpc;
#[cfg(not(unix))]
use http::handle_http_connection;
use http::{scan_http_request_headers, trim_ascii, write_http_response};
#[cfg(not(unix))]
use pool::finish_graceful_drain;
#[cfg(any(not(unix), test))]
use pool::{ConnectionTracker, ServeWorkerPool, wait_for_listener_ready};
use pool::{SHUTDOWN_REQUESTED, ShutdownSignalGuard};
use rpc::{ErrorResponse, RouteError, RpcError, execute_rpc};

const MAX_LINE_BYTES: usize = 64 << 10;
const MAX_HTTP_HEADERS_BYTES: usize = 8 << 10;
const MAX_HTTP_BODY_BYTES: usize = 64 << 10;
const MAX_RESPONSE_BYTES: usize = 128 << 10;
#[cfg(not(unix))]
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
#[cfg(any(not(unix), test))]
const CONNECTION_THREAD_STACK: usize = 512 << 10;
const CONNECTION_QUOTA_BYTES: u64 = 2 << 20;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(not(unix))]
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[cfg(unix)]
const ACCEPT_POLL_TIMEOUT_MS: libc::c_int = 200;
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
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
    let mut json_scratch = json_arena::JsonScratch::default();
    let mut byte_args = Vec::new();
    while read_bounded_line(reader, &mut line, MAX_LINE_BYTES)? {
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        let (view, msg_name, args) = json_scratch.parse_envelope(trimmed)?;
        out.clear();
        execute_rpc(
            cli_account,
            &adapter,
            entry_module,
            entry_pid,
            handle,
            max_steps,
            view,
            msg_name,
            args,
            &mut byte_args,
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

    #[cfg(any(not(unix), test))]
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
    #[cfg(unix)]
    {
        reactor_pool::serve_reactor(
            protocol,
            addr,
            app_tenant,
            entry_module,
            entry_pid,
            handle,
            max_steps,
        )
    }
    #[cfg(not(unix))]
    {
        serve_listener_blocking(
            protocol,
            addr,
            app_tenant,
            entry_module,
            entry_pid,
            handle,
            max_steps,
        )
    }
}

#[cfg(not(unix))]
fn serve_listener_blocking(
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

#[cfg(not(unix))]
fn configure_stream(stream: &TcpStream) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(SOCKET_IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(SOCKET_IO_TIMEOUT))
        .map_err(|e| e.to_string())
}

#[cfg(not(unix))]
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
    let mut json_scratch = json_arena::JsonScratch::default();
    let mut byte_args = Vec::new();
    while read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES)? {
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        out.clear();
        let rpc_res = json_scratch
            .parse_envelope(trimmed)
            .map_err(RpcError::BadRequest)
            .and_then(|(view, msg_name, args)| {
                execute_rpc(
                    account,
                    &adapter,
                    entry_module,
                    entry_pid,
                    handle,
                    max_steps,
                    view,
                    msg_name,
                    args,
                    &mut byte_args,
                    &mut out,
                )
            });
        match rpc_res {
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

#[cfg(all(test, unix))]
use pool::handle_shutdown_signal;
#[cfg(test)]
mod tests;
