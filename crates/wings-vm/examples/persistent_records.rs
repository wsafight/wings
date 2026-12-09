use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    CancellationToken, ExecutionFault, ExecutionStatus, PreemptionToken, RequestOutcome,
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig, SchedulerExitReason,
    StackPool,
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
        .expect("record state fixture");
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("accounted heap")
    );
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).unwrap();
    let account = tenant.process(limits()).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = vm.used();
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert_eq!(process.invoke("get", &[]).unwrap(), Some(7));
    for value in 0..128 {
        let mut execution = process
            .start_controlled(
                "replace",
                &[value],
                128,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        let mut complete = false;
        for _ in 0..128 {
            match execution.resume(1).unwrap() {
                ExecutionStatus::Suspended => {}
                ExecutionStatus::CompleteList(value) => panic!("unexpected list reply: {value:?}"),
                ExecutionStatus::CompleteBytes(value) => panic!("unexpected byte reply: {value:?}"),
                ExecutionStatus::CompleteString(value) => {
                    panic!("unexpected string reply: {value:?}")
                }
                ExecutionStatus::CompleteRecord(value) => {
                    panic!("unexpected record reply: {value:?}")
                }
                ExecutionStatus::Complete(reply) => {
                    assert_eq!(reply, None);
                    complete = true;
                    break;
                }
            }
        }
        assert!(complete);
        drop(execution);
        assert_eq!(process.invoke("get", &[]).unwrap(), Some(value));
        assert_eq!(process.heap_stats().unwrap().allocated, 1);
    }
    drop(process);
    assert_eq!(vm.used(), baseline);
    let mut single = module.instantiate_with_heap(&bound, &account, 1).unwrap();
    assert_eq!(single.invoke("get", &[]).unwrap(), Some(7));
    assert!(
        single
            .invoke("replace", &[9])
            .unwrap_err()
            .contains("heap exhausted")
    );
    assert_eq!(single.heap_stats().unwrap().allocated, 1);
    drop(single);
    assert_eq!(vm.used(), baseline);
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    let mut execution = process
        .start_controlled(
            "set",
            &[10],
            128,
            &CancellationToken::default(),
            &PreemptionToken::default(),
        )
        .unwrap();
    for _ in 0..5 {
        assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
    }
    drop(execution);
    assert!(
        process
            .invoke("get", &[])
            .unwrap_err()
            .contains("terminated")
    );
    drop(process);
    assert_eq!(vm.used(), baseline);
    drop((bound, pool));
    assert_eq!(vm.used(), Resources::default());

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
    .unwrap();
    let handle = scheduler.handle();
    let baseline = vm.used();
    assert!(handle.spawn(&module, limits(), 2).is_err());
    assert_eq!(vm.used(), baseline);
    let first = handle.spawn_with_heap(&module, limits(), 2, 2).unwrap();
    let second = handle.spawn_with_heap(&module, limits(), 2, 2).unwrap();
    assert_eq!(handle.snapshot(first).unwrap().committed_state, None);
    let set = module.handler("set").unwrap();
    let mut first_reply = handle
        .request(first, &set, &[11], 128, Duration::from_secs(60))
        .unwrap();
    let mut second_reply = handle
        .request(second, &set, &[22], 128, Duration::from_secs(60))
        .unwrap();
    assert_eq!(
        first_reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(11))
    );
    assert_eq!(
        second_reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(22))
    );
    drop((first_reply, second_reply));
    let mut fail = handle
        .request(
            first,
            &module.handler("fail").unwrap(),
            &[],
            128,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        fail.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(fail);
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
        SchedulerExitReason::Managed(ExecutionFault::DivisionByZero)
    );
    let mut get = handle
        .request(
            second,
            &module.handler("get").unwrap(),
            &[],
            128,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        get.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(22))
    );
    drop(get);
    handle
        .send(second, &module.handler("replace").unwrap(), &[33], 128)
        .unwrap();
    handle.stop(second).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().live_actors != 0
        || vm.used().processes != 0
        || vm.used().messages != 0
        || vm.used().requests != 0
    {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    // Live actors are gone, but workers retain charged fiber stacks for reuse
    // until scheduler shutdown, so the pre-spawn byte baseline is not a valid
    // post-actor equality. Require all actor dimensions to be drained now and
    // exact VM-wide refund after the handle, cache and scheduler are gone.
    let remaining = vm.used();
    assert_eq!(remaining.processes, 0);
    assert_eq!(remaining.messages, 0);
    assert_eq!(remaining.requests, 0);
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Persistent records verified: committed/candidate roots, repeated GC, final checkpoint, isolated workers, failures and cleanup"
    );
}
