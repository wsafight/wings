use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    ExecutionFault, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, SchedulerExitReason,
};

fn limits() -> Resources {
    Resources {
        bytes: 16 << 20,
        processes: 8,
        messages: 8,
        requests: 8,
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }
        .expect("source record fixture");
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).expect("tenant");
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 4,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .expect("scheduler");
    let handle = scheduler.handle();
    let first = handle
        .spawn_with_heap(&module, limits(), 2, 2)
        .expect("first heap actor");
    let second = handle
        .spawn_with_heap(&module, limits(), 2, 2)
        .expect("second heap actor");
    let work = module.handler("work").expect("work");
    let mut request = handle
        .request(first, &work, &[11], 128, Duration::from_secs(60))
        .expect("request first");
    let mut other = handle
        .request(second, &work, &[22], 128, Duration::from_secs(60))
        .expect("request second");
    assert_eq!(
        request.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(11))
    );
    assert_eq!(
        other.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(22))
    );
    drop((request, other));
    let mut full = handle
        .request(
            first,
            &module.handler("full").expect("full"),
            &[],
            128,
            Duration::from_secs(60),
        )
        .expect("full request");
    assert_eq!(
        full.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(full);
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(exit) = handle.last_exit() {
            break exit;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert_eq!(exit.pid, first);
    assert_eq!(
        exit.reason,
        SchedulerExitReason::Managed(ExecutionFault::HeapExhausted)
    );
    assert_eq!(handle.snapshot(second).unwrap().committed_state, Some(22));
    let mut pending = handle
        .request(second, &work, &[44], 128, Duration::from_secs(60))
        .expect("pending");
    handle.stop(second).expect("stop heap actor");
    let outcome = pending.wait(Duration::from_secs(60)).unwrap();
    assert!(matches!(
        outcome,
        Some(RequestOutcome::Failed | RequestOutcome::Reply(44))
    ));
    drop(pending);
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().live_actors != 0
        || vm.used().processes != 0
        || vm.used().messages != 0
        || vm.used().requests != 0
    {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    // Workers retain charged fiber stacks for reuse until shutdown, so byte
    // usage may exceed the pre-spawn baseline after every actor has exited.
    let remaining = vm.used();
    assert_eq!(remaining.processes, 0);
    assert_eq!(remaining.messages, 0);
    assert_eq!(remaining.requests, 0);
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Language records verified: source AOT, isolated worker heaps, request/reply, GC, failures and stop cleanup"
    );
}
