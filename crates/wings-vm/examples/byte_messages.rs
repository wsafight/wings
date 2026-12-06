use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
};

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 32,
        requests: 16,
    }
}

fn remaining(deadline: Instant) -> Duration {
    let remaining = deadline.saturating_duration_since(Instant::now());
    assert!(!remaining.is_zero(), "byte message stage deadline");
    remaining
}

fn score(length: i64, value: i64) -> i64 {
    length * 512 + if length == 0 { 0 } else { value * 2 }
}

fn scheduled(module: &ScalarModule) {
    for workers in [1, 2] {
        for (length, value, timeout) in [
            (0, 0, 60000),
            (1, 255, 60000),
            (65536, 207, 60000),
            (65536, 33, 0),
        ] {
            let deadline = Instant::now() + Duration::from_secs(3);
            let vm = ResourceAccount::vm(limits());
            let tenant = vm.tenant_accounted(limits()).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers,
                    capacity: 2,
                    requests: 8,
                    slice_steps: 1,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            let parent = handle.spawn_with_heap(module, limits(), 2, 10).unwrap();
            let mut pending = handle
                .request(
                    parent,
                    &module.handler("ask").unwrap(),
                    &[length, value, timeout],
                    32768,
                    remaining(deadline),
                )
                .unwrap();
            assert_eq!(
                pending.wait(remaining(deadline)).unwrap(),
                Some(RequestOutcome::Reply(score(length, value)))
            );
            drop(pending);
            let expected = if timeout == 0 {
                1000000001
            } else {
                score(length, value) + 1
            };
            loop {
                let mut result = handle
                    .request(
                        parent,
                        &module.handler("result").unwrap(),
                        &[],
                        4096,
                        remaining(deadline),
                    )
                    .unwrap();
                if result.wait(remaining(deadline)).unwrap()
                    == Some(RequestOutcome::Reply(expected))
                {
                    break;
                }
                std::thread::yield_now();
            }
            drop((handle, scheduler, tenant));
            assert_eq!(vm.used(), Resources::default());
        }
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    scheduled(&module);
    println!(
        "Byte messages verified: exact 64 KiB aggregate, independent copies, mixed roots, timeout retention, target failure, single/multi worker and bounded cancellation cleanup; not complete MVP"
    );
}
