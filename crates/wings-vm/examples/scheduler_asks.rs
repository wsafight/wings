//! High in-flight language `.ask` probe. `FANOUT` actors each spawn a child
//! and issue `PER_ACTOR` asks to it, so `FANOUT * PER_ACTOR` requests are
//! pending at once in the scheduler's `RequestHub`. Three scenarios cover
//! immediate replies, delayed replies, and mass timeouts. Uses the
//! `examples/ask-load.wings` artifact.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wings_vm::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

const MAX_PER_ACTOR: usize = 200;
const MAX_INFLIGHT: usize = 16_000;
const FIRE_STEPS: u64 = 1 << 32;

struct Scenario {
    name: &'static str,
    work: i64,
    timeout_ms: i64,
}

const SCENARIOS: [Scenario; 3] = [
    Scenario {
        name: "immediate_reply",
        work: 0,
        timeout_ms: 30_000,
    },
    Scenario {
        name: "delayed_reply",
        work: 20_000,
        timeout_ms: 60_000,
    },
    Scenario {
        name: "mass_timeout",
        // Long enough that every 5 ms deadline passes while the child is still
        // working through its queue, short enough for 16,000 asks to drain.
        work: 40_000,
        timeout_ms: 5,
    },
];

/// Count and the bucket bounds, in nanoseconds, that hold p50 and p99.
fn histogram_summary(histogram: &wings_vm::HistogramSnapshot) -> serde_json::Value {
    json!({"count": histogram.count,
        "p50_le_ns": histogram.quantile_upper_ns(0.5),
        "p99_le_ns": histogram.quantile_upper_ns(0.99)})
}

fn read(
    handle: &wings_vm::SchedulerHandle,
    pid: wings_vm::SchedulerPid,
    handler: &wings_vm::HandlerId,
) -> Result<i64, String> {
    match handle
        .request(pid, handler, &[], 1 << 20, Duration::from_secs(30))?
        .wait(Duration::from_secs(30))?
    {
        Some(RequestOutcome::Reply(value)) => Ok(value),
        other => Err(format!("unexpected read outcome: {other:?}")),
    }
}

fn run(directory: &Path, inflight: usize) -> Result<(), String> {
    // The scheduler's request table holds at most 16,384 entries; stay below it
    // so a rejection is a real failure and not the table limit.
    if !(1..=MAX_INFLIGHT).contains(&inflight) {
        return Err(format!(
            "in-flight asks must be between 1 and {MAX_INFLIGHT}"
        ));
    }
    let fanout = inflight.div_ceil(MAX_PER_ACTOR);
    let per_actor = inflight / fanout;
    let total = (fanout * per_actor) as i64;
    let mut reports = Vec::new();
    for scenario in &SCENARIOS {
        let limits = Resources {
            bytes: 1 << 40,
            processes: 2 * fanout as u64 + 8,
            messages: 1 << 20,
            requests: 16_384,
        };
        let vm = ResourceAccount::vm(limits);
        let module = unsafe { ScalarModule::load_accounted(directory, &vm) }?;
        let tenant = vm.tenant_accounted(limits)?;
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 2 * fanout + 8,
                requests: 16_384,
                ..SchedulerConfig::default()
            },
        )?;
        let handle = scheduler.handle();
        // The child's message quota is its mailbox bound and must cover every ask
        // issued by its parent.
        handle.set_actor_policy(
            &module,
            wings_vm::ActorSpawnPolicy {
                heap_records: Some(64),
                limits: Some(Resources {
                    bytes: 16 << 20,
                    processes: 2,
                    messages: 4096,
                    requests: 64,
                }),
            },
        )?;
        let fire = module.handler("fire")?;
        let done = module.handler("done")?;
        let replies = module.handler("replies")?;
        let pids = (0..fanout)
            .map(|_| {
                handle.spawn_with_heap(
                    &module,
                    Resources {
                        bytes: 16 << 20,
                        processes: 2,
                        messages: 4096,
                        requests: per_actor as u64 + 8,
                    },
                    64,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let stop = AtomicBool::new(false);
        let peak_active = AtomicUsize::new(0);
        let peak_ready = AtomicUsize::new(0);
        let max_metrics_ns = AtomicU64::new(0);
        let started = Instant::now();
        let mut fire_requests = Vec::new();
        let result = std::thread::scope(|scope| -> Result<(u64, u64, u64), String> {
            scope.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    let call = Instant::now();
                    let metrics = handle.metrics();
                    max_metrics_ns.fetch_max(call.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    peak_active.fetch_max(metrics.requests_active, Ordering::Relaxed);
                    peak_ready.fetch_max(metrics.requests_ready, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            for pid in &pids {
                fire_requests.push(handle.request(
                    *pid,
                    &fire,
                    &[per_actor as i64, scenario.timeout_ms, scenario.work],
                    FIRE_STEPS,
                    Duration::from_secs(120),
                )?);
            }
            for request in &mut fire_requests {
                let outcome = request.wait(Duration::from_secs(120))?;
                if outcome != Some(RequestOutcome::Reply(per_actor as i64)) {
                    stop.store(true, Ordering::Release);
                    return Err(format!(
                        "fire did not report all asks sent: {outcome:?}; faults {:?}",
                        handle.recent_faults()
                    ));
                }
            }
            let sent_at = started.elapsed().as_nanos() as u64;
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                let metrics = handle.metrics();
                if metrics.requests_active == 0 && metrics.requests_ready == 0 {
                    break;
                }
                if Instant::now() >= deadline {
                    stop.store(true, Ordering::Release);
                    return Err("asks did not drain within 300 s".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut completed = 0;
            let mut replied = 0;
            let drain_deadline = Instant::now() + Duration::from_secs(120);
            while completed < total {
                completed = 0;
                replied = 0;
                for pid in &pids {
                    completed += read(&handle, *pid, &done)?;
                    replied += read(&handle, *pid, &replies)?;
                }
                if completed < total && Instant::now() >= drain_deadline {
                    stop.store(true, Ordering::Release);
                    return Err(format!("only {completed}/{total} completions delivered"));
                }
            }
            let finished_at = started.elapsed().as_nanos() as u64;
            stop.store(true, Ordering::Release);
            Ok((sent_at, finished_at, replied as u64))
        });
        let (sent_ns, finished_ns, replied) =
            result.map_err(|error| format!("{}: {error}", scenario.name))?;
        let metrics = handle.metrics();
        match scenario.name {
            "mass_timeout" => {
                if metrics.requests_timed_out == 0 {
                    return Err("mass_timeout scenario produced no timeouts".into());
                }
            }
            _ => {
                if replied != total as u64 || metrics.requests_replied != total as u64 {
                    return Err(format!(
                        "{}: expected {total} replies, actors saw {replied}, metrics {}",
                        scenario.name, metrics.requests_replied
                    ));
                }
            }
        }
        // Every completion handed to an owner is also in the lifecycle histogram.
        let delivered = metrics.requests_replied
            + metrics.requests_timed_out
            + metrics.requests_cancelled
            + metrics.requests_failed;
        if metrics.latencies.ask_lifecycle.count != delivered {
            return Err(format!(
                "{}: {} lifecycle samples for {delivered} completions",
                scenario.name, metrics.latencies.ask_lifecycle.count
            ));
        }
        if scenario.name == "mass_timeout" && metrics.latencies.ask_timeout_lag.count == 0 {
            return Err("mass_timeout recorded no timeout lag".into());
        }
        reports.push(json!({
            "scenario": scenario.name,
            "asks": total,
            "fanout": fanout,
            "peak_requests_active": peak_active.load(Ordering::Relaxed),
            "peak_requests_ready": peak_ready.load(Ordering::Relaxed),
            "send_phase_ms": sent_ns / 1_000_000,
            "complete_ms": finished_ns / 1_000_000,
            "asks_per_second": (total as u64).saturating_mul(1_000_000_000) / finished_ns.max(1),
            "requests_replied": metrics.requests_replied,
            "requests_timed_out": metrics.requests_timed_out,
            "requests_cancelled": metrics.requests_cancelled,
            "requests_failed": metrics.requests_failed,
            "max_metrics_call_ns": max_metrics_ns.load(Ordering::Relaxed),
            "ask_lifecycle": histogram_summary(&metrics.latencies.ask_lifecycle),
            "ask_timeout_lag": histogram_summary(&metrics.latencies.ask_timeout_lag),
            "schedule_delay": histogram_summary(&metrics.latencies.schedule_delay),
            "execution_slice": histogram_summary(&metrics.latencies.execution_slice),
        }));
        drop((
            fire_requests,
            handle,
            scheduler,
            fire,
            done,
            replies,
            module,
            tenant,
        ));
        if vm.used() != Resources::default() {
            return Err("ask probe resource leak".into());
        }
    }
    println!("{}", json!({ "inflight": inflight, "scenarios": reports }));
    Ok(())
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if arguments.len() != 3 || arguments[0] != "--trusted" {
        eprintln!("usage: scheduler_asks --trusted ARTIFACT INFLIGHT(1..16000)");
        std::process::exit(2);
    }
    if let Err(error) = run(Path::new(&arguments[1]), arguments[2].parse().unwrap_or(0)) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
