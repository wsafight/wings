mod marshal;
use marshal::{expand_json_param, extract_bytes_array};
#[cfg(test)]
use std::io::BufReader;
use std::io::{BufRead, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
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
mod poller;
mod pool;
mod reactor;
mod reactor_frames;
mod reactor_pool;
mod rpc;
use http::{scan_http_request_headers, write_http_response};
use pool::{SHUTDOWN_REQUESTED, ShutdownSignalGuard};
use rpc::{ErrorResponse, RouteError, RpcError, execute_rpc};

const MAX_LINE_BYTES: usize = 64 << 10;
const MAX_HTTP_HEADERS_BYTES: usize = 8 << 10;
const MAX_HTTP_BODY_BYTES: usize = 64 << 10;
const MAX_RESPONSE_BYTES: usize = 128 << 10;
const CONNECTION_QUOTA_BYTES: u64 = 2 << 20;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(30);
const ACCEPT_POLL_TIMEOUT_MS: libc::c_int = 200;
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
pub fn serve_stdio(
    cli_account: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pid: SchedulerPid,
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    let mut stdio = cli_io::Stdio::new(cli_account)?;
    let (reader, writer) = stdio.streams();
    serve_stdio_stream(
        cli_account,
        Some((entry_module, entry_pid)),
        handle,
        max_steps,
        reader,
        writer,
    )
}

#[allow(clippy::too_many_arguments)]
fn serve_stdio_stream(
    cli_account: &ResourceAccount,
    entry: Option<(&ScalarModule, SchedulerPid)>,
    handle: &SchedulerHandle,
    max_steps: u64,
    reader: &mut impl BufRead,
    writer: &mut impl Write,
) -> Result<(), String> {
    let adapter = cli::Adapter::new(cli_account)?;
    let (mut line, _line_charge) = reserve_vec(cli_account, MAX_LINE_BYTES)?;
    let (mut out, _out_charge) = reserve_vec(cli_account, MAX_RESPONSE_BYTES)?;
    let mut json_scratch = json_arena::JsonScratch::default();
    let mut byte_args = Vec::new();
    loop {
        match read_bounded_line(reader, &mut line, MAX_LINE_BYTES) {
            Ok(false) => break,
            Ok(true) => {}
            Err(LineReadError::TooLong) => {
                write_stdio_error(
                    &mut out,
                    &RpcError::BadRequest("input line exceeds 64 KiB".into()),
                );
                writer.write_all(&out).map_err(|e| e.to_string())?;
                writer.flush().map_err(|e| e.to_string())?;
                continue;
            }
            Err(LineReadError::Io(message)) => return Err(message),
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        out.clear();
        let result = json_scratch
            .parse_envelope(trimmed)
            .map_err(RpcError::BadRequest)
            .and_then(|(view, msg_name, args)| match entry {
                None => Err(RpcError::UnknownHandler(msg_name.to_string())),
                Some((entry_module, entry_pid)) => execute_rpc(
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
                ),
            });
        if let Err(err) = result {
            write_stdio_error(&mut out, &err);
        }
        writer.write_all(&out).map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn write_stdio_error(out: &mut Vec<u8>, err: &RpcError) {
    out.clear();
    let message = err.message();
    let _ = serde_json::to_writer(&mut *out, &ErrorResponse { error: &message });
    out.push(b'\n');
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
    entry_pids: &[SchedulerPid],
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    serve_listener(
        ServeProtocol::Tcp,
        addr,
        app_tenant,
        entry_module,
        entry_pids,
        handle,
        max_steps,
    )
}

pub fn serve_http(
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pids: &[SchedulerPid],
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    serve_listener(
        ServeProtocol::Http,
        addr,
        app_tenant,
        entry_module,
        entry_pids,
        handle,
        max_steps,
    )
}

fn serve_listener(
    protocol: ServeProtocol,
    addr: SocketAddr,
    app_tenant: &ResourceAccount,
    entry_module: &ScalarModule,
    entry_pids: &[SchedulerPid],
    handle: &SchedulerHandle,
    max_steps: u64,
) -> Result<(), String> {
    reactor_pool::serve_reactor(
        protocol,
        addr,
        app_tenant,
        entry_module,
        entry_pids,
        handle,
        max_steps,
    )
}

fn announce_listening(scheme: &str, addr: SocketAddr) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{{\"listening\":\"{scheme}://{addr}\"}}")
        .and_then(|_| stdout.flush())
        .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum LineReadError {
    TooLong,
    Io(String),
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<bool, LineReadError> {
    line.clear();
    let mut too_long = false;
    loop {
        let buffer = reader
            .fill_buf()
            .map_err(|e| LineReadError::Io(e.to_string()))?;
        if buffer.is_empty() {
            if too_long {
                return Err(LineReadError::TooLong);
            }
            return Ok(!line.is_empty());
        }
        let length = buffer
            .iter()
            .position(|b| *b == b'\n')
            .map_or(buffer.len(), |idx| idx + 1);
        let finished = buffer[length - 1] == b'\n';
        if too_long || length > limit - line.len() {
            too_long = true;
            line.clear();
            reader.consume(length);
            if finished {
                return Err(LineReadError::TooLong);
            }
            continue;
        }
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

#[cfg(test)]
mod tests;
