//! Metrics scrape cost at scale: how long `SchedulerHandle::metrics()` takes
//! with 1,000 to 1,000,000 live actors, and how a 1 kHz scraper changes the service
//! latency of a closed-loop request stream. Reuses the `scheduler-sparse`
//! artifact (`inc` / `get` handlers).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wings_vm::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

const COUNTS: [usize; 4] = [1000, 10000, 100_000, 1_000_000];
const DEFAULT_WINDOW_SECONDS: u64 = 3;

fn limits(count: usize) -> Resources {
    Resources {
        bytes: 1 << 40,
        processes: count as u64 + 1,
        messages: 256,
        requests: 256,
    }
}

fn percentile(sorted: &[u64], numerator: usize, denominator: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = (sorted.len() * numerator / denominator).min(sorted.len() - 1);
    sorted[index]
}

fn summary(mut samples: Vec<u64>) -> serde_json::Value {
    samples.sort_unstable();
    json!({
        "samples": samples.len(),
        "p50_ns": percentile(&samples, 50, 100),
        "p99_ns": percentile(&samples, 99, 100),
        "p999_ns": percentile(&samples, 999, 1000),
        "max_ns": samples.last().copied().unwrap_or(0),
    })
}

fn run(directory: &Path, count: usize, window: Duration) -> Result<(), String> {
    if !COUNTS.contains(&count) {
        return Err("metrics probe requires 1000/10000/100000/1000000 actors".into());
    }
    let vm = ResourceAccount::vm(limits(count));
    let module = unsafe { ScalarModule::load_accounted(directory, &vm) }?;
    let tenant = vm.tenant_accounted(limits(count))?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: count,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let mut pids = Vec::with_capacity(count);
    for _ in 0..count {
        pids.push(handle.spawn(
            &module,
            Resources {
                bytes: 4 << 20,
                ..limits(count)
            },
            2,
        )?);
    }
    let increment = module.handler("inc")?;
    let target = pids[0];

    // One closed-loop request stream keeps a message billed to the tenant, so
    // a `metrics()` call without a cached scan has to walk every live actor.
    let stream = |window: Duration, scrape: bool| -> Result<(Vec<u64>, Vec<u64>), String> {
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let scraper = scrape.then(|| {
                scope.spawn(|| {
                    let mut calls = Vec::new();
                    while !stop.load(Ordering::Acquire) {
                        let started = Instant::now();
                        let _ = handle.metrics();
                        calls.push(started.elapsed().as_nanos() as u64);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    calls
                })
            });
            let mut service = Vec::new();
            let deadline = Instant::now() + window;
            let mut result = Ok(());
            while Instant::now() < deadline {
                let started = Instant::now();
                match handle
                    .request(target, &increment, &[1], 32, Duration::from_secs(3))
                    .and_then(|mut request| request.wait(Duration::from_secs(3)))
                {
                    Ok(Some(RequestOutcome::Reply(_))) => {
                        service.push(started.elapsed().as_nanos() as u64);
                    }
                    Ok(other) => {
                        result = Err(format!("unexpected outcome: {other:?}"));
                        break;
                    }
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
            stop.store(true, Ordering::Release);
            let calls = scraper.map_or_else(Vec::new, |join| join.join().unwrap_or_default());
            result.map(|()| (service, calls))
        })
    };

    let (baseline, _) = stream(window, false)?;
    let (scraped, calls) = stream(window, true)?;
    let idle_started = Instant::now();
    let snapshot = handle.metrics();
    let idle_metrics_ns = idle_started.elapsed().as_nanos() as u64;
    println!(
        "{}",
        json!({
            "actors": count,
            "live_actors": snapshot.live_actors,
            "workers": 2,
            "window_s": window.as_secs(),
            "request_service_baseline": summary(baseline),
            "request_service_with_1khz_scrape": summary(scraped),
            "metrics_call_under_load": summary(calls),
            "metrics_call_after_load_ns": idle_metrics_ns,
        })
    );
    drop((handle, scheduler, increment, module, tenant));
    if vm.used() != Resources::default() {
        return Err("metrics probe resource leak".into());
    }
    Ok(())
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if !(3..=4).contains(&arguments.len()) || arguments[0] != "--trusted" {
        eprintln!(
            "usage: scheduler_metrics --trusted ARTIFACT 1000|10000|100000|1000000 [WINDOW_SECONDS]"
        );
        std::process::exit(2);
    }
    let seconds = arguments
        .get(3)
        .map_or(Some(DEFAULT_WINDOW_SECONDS), |value| value.parse().ok())
        .filter(|seconds| *seconds > 0);
    let Some(seconds) = seconds else {
        eprintln!("window must be a positive number of seconds");
        std::process::exit(2);
    };
    if let Err(error) = run(
        Path::new(&arguments[1]),
        arguments[2].parse().unwrap_or(0),
        Duration::from_secs(seconds),
    ) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
