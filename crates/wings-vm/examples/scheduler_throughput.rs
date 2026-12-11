//! Closed-loop message throughput through the scheduler: producer threads
//! `send` a fixed number of one-way `set` messages to a set of counter actors,
//! then the run waits until every message has been handled. The result is
//! messages per second, taken over several repetitions so builds can be
//! compared by their medians. It exercises the push, pop and quota paths and
//! nothing else, so a few nanoseconds per message show up.
//!
//! Usage: `scheduler_throughput --trusted <counter artifact> [WORKERS] [ACTORS] [PER_ACTOR] [REPS]`

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_vm::{
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig, WingsAllocator,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn limits(actors: u64) -> Resources {
    Resources {
        bytes: 1 << 34,
        processes: actors + 4,
        messages: 1 << 22,
        requests: 1024,
    }
}

fn one_run(
    directory: &Path,
    workers: usize,
    actors: usize,
    per_actor: usize,
) -> Result<f64, String> {
    let vm = ResourceAccount::vm(limits(actors as u64));
    let module = unsafe { ScalarModule::load_accounted(directory, &vm) }?;
    let tenant = vm.tenant_accounted(limits(actors as u64))?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers,
            capacity: actors + 4,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let set = module.handler("set")?;
    let get = module.handler("get")?;
    let pids = (0..actors)
        .map(|_| {
            handle.spawn(
                &module,
                Resources {
                    messages: per_actor as u64 + 1,
                    ..limits(actors as u64)
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let producers = workers.max(1);
    let started = Instant::now();
    std::thread::scope(|scope| {
        for producer in 0..producers {
            let handle = &handle;
            let pids = &pids;
            let set = &set;
            scope.spawn(move || {
                for index in (producer..pids.len()).step_by(producers) {
                    for _ in 0..per_actor {
                        handle
                            .send(pids[index], set, &[7], 64)
                            .expect("send within the actor's message quota");
                    }
                }
            });
        }
    });
    // Each actor's reply is queued behind its `set` messages (per-sender FIFO),
    // so it arrives only after all of them were handled.
    for pid in &pids {
        let mut request = handle.request(*pid, &get, &[], 64, Duration::from_secs(60))?;
        match request.wait(Duration::from_secs(60))? {
            Some(wings_vm::RequestOutcome::Reply(7)) => {}
            other => return Err(format!("unexpected counter: {other:?}")),
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    drop((handle, scheduler, set, get, module, tenant));
    if vm.used() != Resources::default() {
        return Err("throughput probe resource leak".into());
    }
    Ok((actors * per_actor) as f64 / elapsed)
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if arguments.len() < 2 || arguments[0] != "--trusted" {
        eprintln!(
            "usage: scheduler_throughput --trusted ARTIFACT [WORKERS] [ACTORS] [PER_ACTOR] [REPS]"
        );
        std::process::exit(2);
    }
    let number = |index: usize, default: usize| {
        arguments
            .get(index)
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let (workers, actors, per_actor, reps) =
        (number(2, 2), number(3, 64), number(4, 4000), number(5, 7));
    let mut rates = Vec::new();
    for _ in 0..reps {
        match one_run(Path::new(&arguments[1]), workers, actors, per_actor) {
            Ok(rate) => rates.push(rate),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    rates.sort_by(f64::total_cmp);
    println!(
        "{}",
        json!({"workers": workers, "actors": actors, "per_actor": per_actor,
        "reps": reps, "messages_per_second_median": rates[rates.len() / 2],
        "min": rates[0], "max": rates[rates.len() - 1]})
    );
}
