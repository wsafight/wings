use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wings_abi::ValueType;
use wings_vm::{
    ByteStateSnapshot, ExecutionFault, IngressRequest, RequestOutcome, ResourceAccount, Resources,
    ScalarModule, Scheduler, SchedulerConfig, SchedulerHandle, SchedulerPid,
};

const MAX_REQUESTS: usize = 256;
const WINDOW: usize = 32;
const MAX_INPUT: usize = 32 + MAX_REQUESTS * 32;
const MAX_STEPS: u64 = 4096;
const SLICE: u64 = 64;
const DEADLINE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Default)]
struct Request {
    sequence: i64,
    operation: i64,
    delta: i64,
    reserved: i64,
}

struct Workload {
    state_bytes: usize,
    initial: i64,
    requests: [Request; MAX_REQUESTS],
    count: usize,
}

fn word(input: &[u8], index: usize) -> u64 {
    u64::from_be_bytes(
        input[index * 8..index * 8 + 8]
            .try_into()
            .expect("word range"),
    )
}

fn decode(input: &[u8]) -> Result<Workload, String> {
    if input.len() < 32 || input.len() > MAX_INPUT {
        return Err("input_bytes".into());
    }
    if word(input, 0) != 1 {
        return Err("version".into());
    }
    let state_bytes = usize::try_from(word(input, 1)).map_err(|_| "state_bytes")?;
    if ![256, 4096, 65536].contains(&state_bytes) {
        return Err("state_bytes".into());
    }
    let count = usize::try_from(word(input, 3)).map_err(|_| "request_count")?;
    if count > MAX_REQUESTS || input.len() != 32 + count * 32 {
        return Err("request_count".into());
    }
    let mut requests = [Request::default(); MAX_REQUESTS];
    for (index, request) in requests[..count].iter_mut().enumerate() {
        let offset = 4 + index * 4;
        let sequence = word(input, offset);
        let operation = word(input, offset + 1);
        let reserved = word(input, offset + 3);
        if sequence != index as u64 + 1 || ![1, 2].contains(&operation) || reserved != 0 {
            return Err("request_record".into());
        }
        *request = Request {
            sequence: sequence as i64,
            operation: operation as i64,
            delta: word(input, offset + 2) as i64,
            reserved: reserved as i64,
        };
    }
    Ok(Workload {
        state_bytes,
        initial: word(input, 2) as i64,
        requests,
        count,
    })
}

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 1,
        messages: WINDOW as u64,
        requests: WINDOW as u64,
    }
}

fn state(snapshot: Option<ByteStateSnapshot>, length: usize) -> Result<i64, String> {
    let snapshot = snapshot.ok_or("missing committed Bytes snapshot")?;
    if snapshot.length != length
        || snapshot.prefix[8..16] != 1u64.to_be_bytes()
        || snapshot.prefix[16..].iter().any(|byte| *byte != 0)
    {
        return Err("committed byte state layout mismatch".into());
    }
    Ok(i64::from_be_bytes(
        snapshot.prefix[..8].try_into().expect("counter range"),
    ))
}

fn first_expected_failure(workload: &Workload) -> Option<usize> {
    let mut committed = workload.initial;
    for (index, request) in workload.requests[..workload.count].iter().enumerate() {
        let Some(next) = committed.checked_add(request.delta) else {
            return Some(index);
        };
        if request.operation == 2 {
            return Some(index);
        }
        committed = next;
    }
    None
}

fn wait_idle(handle: &SchedulerHandle, pid: SchedulerPid, deadline: Instant) -> Result<(), String> {
    loop {
        let snapshot = handle.snapshot(pid)?;
        if snapshot.owner.is_none() && snapshot.queued == 0 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("actor deadline".into());
        }
        std::thread::yield_now();
    }
}

fn execute(directory: &Path, workload: &Workload) -> Result<(i32, Value), String> {
    let vm = ResourceAccount::vm_accounted(limits())?;
    let bootstrap = vm.used();
    let module = unsafe { ScalarModule::load_accounted(directory, &vm) }?;
    let configure = module.handler("configure")?;
    let apply = module.handler("apply")?;
    if module.manifest().state != ValueType::BytesRef
        || configure.schema().parameters.len() != 2
        || configure
            .schema()
            .parameters
            .iter()
            .any(|(_, ty)| *ty != ValueType::Int)
        || configure.schema().reply != Some(ValueType::Int)
        || apply.schema().parameters.len() != 4
        || apply
            .schema()
            .parameters
            .iter()
            .any(|(_, ty)| *ty != ValueType::Int)
        || apply.schema().reply != Some(ValueType::Int)
    {
        return Err("Counter artifact schema mismatch".into());
    }
    let tenant = vm.tenant_accounted(limits())?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: WINDOW,
            slice_steps: SLICE,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let deadline = Instant::now() + DEADLINE;
    let pid = handle.spawn_with_heap(&module, limits(), 4)?;
    let mut configured = handle.request(
        pid,
        &configure,
        &[workload.state_bytes as i64, workload.initial],
        MAX_STEPS,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    if configured.wait(deadline.saturating_duration_since(Instant::now()))?
        != Some(RequestOutcome::Reply(workload.initial))
    {
        return Err("Counter initialization mismatch".into());
    }
    drop(configured);
    wait_idle(&handle, pid, deadline)?;
    if state(handle.byte_state_snapshot(pid)?, workload.state_bytes)? != workload.initial {
        return Err("Counter initialization mismatch".into());
    }
    let mut replies = Vec::with_capacity(workload.count);
    let mut reason = None;
    let mut failed_seq = None;
    let mut committed = workload.initial;
    // The reference stops at the first terminal request, and the actor cannot
    // execute any suffix after that failure. Submit through that request only:
    // no later producer can race retirement and turn a missing ticket into an
    // accepted stale capability. Deterministic queued-suffix cleanup is tested
    // separately by `all_admitted_requests_fail_with_terminating_actor`.
    let admitted_count =
        first_expected_failure(workload).map_or(workload.count, |failure_index| failure_index + 1);
    for batch in workload.requests[..admitted_count].chunks(WINDOW) {
        let mut pending: [Option<IngressRequest>; WINDOW] = std::array::from_fn(|_| None);
        for (index, request) in batch.iter().enumerate() {
            pending[index] = loop {
                match handle.request(
                    pid,
                    &apply,
                    &[
                        request.sequence,
                        request.operation,
                        request.delta,
                        request.reserved,
                    ],
                    MAX_STEPS,
                    deadline.saturating_duration_since(Instant::now()),
                ) {
                    Ok(ticket) => break Some(ticket),
                    // Capacity one intentionally exercises explicit backpressure.
                    // Retrying this same request preserves per-sender FIFO; a full
                    // queue is not a terminal workload result.
                    Err(error)
                        if error
                            == wings_vm::VmError::ResourceExhausted(
                                wings_vm::ResourceLevel::Process,
                            )
                            .as_str() =>
                    {
                        if Instant::now() >= deadline {
                            return Err("request admission deadline".into());
                        }
                        std::thread::yield_now();
                    }
                    Err(error) => return Err(error),
                }
            };
        }
        for (index, request) in batch.iter().enumerate() {
            let Some(mut ticket) = pending[index].take() else {
                return Err("admitted request ticket is missing".into());
            };
            match ticket.wait(deadline.saturating_duration_since(Instant::now()))? {
                Some(RequestOutcome::Reply(value)) => {
                    committed = value;
                    replies.push(json!({"seq": request.sequence, "value": value}));
                }
                Some(RequestOutcome::Failed) => {
                    drop(ticket);
                    let exit = loop {
                        if let Some(exit) = handle.last_exit() {
                            break exit;
                        }
                        if Instant::now() >= deadline {
                            return Err("missing failure snapshot".into());
                        }
                        std::thread::yield_now();
                    };
                    if exit.pid != pid || exit.handler() != "apply" {
                        return Err("failure identity or queue mismatch".into());
                    }
                    committed = state(exit.byte_state, workload.state_bytes)?;
                    reason = Some(match exit.execution.and_then(|e| e.fault) {
                        Some(ExecutionFault::Overflow) => "overflow",
                        Some(ExecutionFault::DivisionByZero) if request.operation == 2 => {
                            "injected_failure"
                        }
                        _ => return Err("unexpected managed failure".into()),
                    });
                    failed_seq = Some(request.sequence);
                    for remaining in pending[index + 1..batch.len()].iter_mut() {
                        let Some(mut ticket) = remaining.take() else {
                            return Err("failed queue request ticket is missing".into());
                        };
                        if ticket.wait(deadline.saturating_duration_since(Instant::now()))?
                            != Some(RequestOutcome::Failed)
                        {
                            return Err("failed queue request did not terminate".into());
                        }
                    }
                    while handle.metrics().live_actors != 0 {
                        if Instant::now() >= deadline {
                            return Err("failed actor continued execution".into());
                        }
                        std::thread::yield_now();
                    }
                    break;
                }
                _ => return Err("request completion FIFO mismatch".into()),
            }
        }
        if reason.is_some() {
            break;
        }
        wait_idle(&handle, pid, deadline)?;
        let actual = state(handle.byte_state_snapshot(pid)?, workload.state_bytes)?;
        if actual != committed {
            return Err("reply before committed state".into());
        }
    }
    let code = if reason.is_some() { 1 } else { 0 };
    if code == 0 {
        wait_idle(&handle, pid, deadline)?;
        committed = state(handle.byte_state_snapshot(pid)?, workload.state_bytes)?;
        handle.stop(pid)?;
    }
    let mut output = json!({
        "version": 1, "status": if code == 0 { "ok" } else { "failure" },
        "state_bytes": workload.state_bytes, "message_bytes": 32,
        "committed": committed, "replies": replies,
        "environment": {"runtime": "wings", "abi": wings_abi::SCALAR_ABI_VERSION,
                        "architecture": std::env::consts::ARCH, "os": std::env::consts::OS,
                        "workers": 1, "window": WINDOW},
    });
    if let Some(reason) = reason {
        output["reason"] = json!(reason);
        output["failed_seq"] = json!(failed_seq);
    }
    drop((configure, apply, handle, scheduler, module, tenant));
    if vm.used() != bootstrap {
        return Err("Counter leaked resource reservations".into());
    }
    output["resources_released"] = json!(true);
    output["bootstrap_bytes"] = json!(bootstrap.bytes);
    output["remaining_bytes"] = json!(vm.used().bytes);
    Ok((code, output))
}

fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 2 || arguments[0] != "--trusted" {
        eprintln!("usage: beam_counter --trusted ARTIFACT");
        std::process::exit(2);
    }
    let mut input = [0; MAX_INPUT + 1];
    let mut count = 0;
    let mut source = std::io::stdin().lock();
    while count < input.len() {
        match source.read(&mut input[count..]) {
            Ok(0) => break,
            Ok(size) => count += size,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => std::process::exit(2),
        }
    }
    let (code, output) = match decode(&input[..count]) {
        Ok(workload) => execute(Path::new(&arguments[1]), &workload).unwrap_or_else(|error| {
            (
                3,
                json!({"version": 1, "status": "oracle_error", "detail": error}),
            )
        }),
        Err(reason) => (
            2,
            json!({"version": 1, "status": "invalid", "reason": reason}),
        ),
    };
    if writeln!(std::io::stdout(), "{output}").is_err() {
        std::process::exit(3);
    }
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Vec<u8> {
        [1u64, 256, i64::MIN as u64, 1, 1, 1, i64::MAX as u64, 0]
            .into_iter()
            .flat_map(u64::to_be_bytes)
            .collect()
    }

    #[test]
    fn bridge_rejects_bounds_schema_and_trailing_bytes_before_loading() {
        let input = input();
        let workload = decode(&input).unwrap();
        assert_eq!(
            (workload.state_bytes, workload.initial, workload.count),
            (256, i64::MIN, 1)
        );
        assert_eq!(workload.requests[0].delta, i64::MAX);
        for (index, value) in [
            (0, 2),
            (1, 257),
            (3, 257),
            (3, u64::MAX),
            (4, 0),
            (5, 3),
            (7, 1),
        ] {
            let mut invalid = input.clone();
            invalid[index * 8..index * 8 + 8].copy_from_slice(&value.to_be_bytes());
            assert!(decode(&invalid).is_err());
        }
        for length in 0..input.len() {
            assert!(decode(&input[..length]).is_err());
        }
        let mut trailing = input;
        trailing.push(0);
        assert!(decode(&trailing).is_err());
        assert!(decode(&[0; MAX_INPUT + 1]).is_err());
    }

    #[test]
    fn bridge_accepts_empty_and_maximum_windows_without_integer_truncation() {
        for size in [256u64, 4096, 65536] {
            for count in [0u64, 32, 256] {
                let mut bytes = [1, size, i64::MAX as u64, count]
                    .into_iter()
                    .flat_map(u64::to_be_bytes)
                    .collect::<Vec<_>>();
                for sequence in 1..=count {
                    bytes.extend(
                        [sequence, 2, i64::MIN as u64, 0]
                            .into_iter()
                            .flat_map(u64::to_be_bytes),
                    );
                }
                let workload = decode(&bytes).unwrap();
                assert_eq!(workload.count, count as usize);
                for (index, request) in workload.requests[..workload.count].iter().enumerate() {
                    assert_eq!(request.sequence, index as i64 + 1);
                    assert_eq!(request.delta, i64::MIN);
                    assert_eq!(request.operation, 2);
                }
            }
        }
    }
}
