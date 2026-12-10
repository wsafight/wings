use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    CancellationToken, ExecutionFault, ExecutionPhase, ExecutionStatus, PreemptionToken,
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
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
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).unwrap();
    let account = tenant.process(limits()).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = vm.used();
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    let mut execution = process
        .start_controlled(
            "heap",
            &[30],
            1024,
            &CancellationToken::default(),
            &PreemptionToken::default(),
        )
        .unwrap();
    let mut completed = false;
    let mut previous = execution.snapshot();
    assert_eq!(previous.phase, ExecutionPhase::Ready);
    assert_eq!(previous.heap.unwrap().allocated, 0);
    for _ in 0..1024 {
        let result = execution.resume(1).unwrap();
        let snapshot = execution.snapshot();
        assert!(snapshot.remaining_steps < previous.remaining_steps);
        assert!(snapshot.heap.unwrap().collections >= previous.heap.unwrap().collections);
        let used = vm.used();
        assert_eq!(execution.snapshot(), snapshot);
        assert_eq!(vm.used(), used);
        previous = snapshot;
        match result {
            ExecutionStatus::Suspended => {}
            ExecutionStatus::CompleteList(value) => panic!("unexpected list reply: {value:?}"),
            ExecutionStatus::CompleteBytes(value) => panic!("unexpected byte reply: {value:?}"),
            ExecutionStatus::CompleteString(value) => panic!("unexpected string reply: {value:?}"),
            ExecutionStatus::CompleteRecord(value) => panic!("unexpected record reply: {value:?}"),
            ExecutionStatus::Complete(reply) => {
                assert_eq!(reply, Some(30));
                assert_eq!(snapshot.phase, ExecutionPhase::Complete);
                assert!(snapshot.heap.unwrap().collections >= 10);
                completed = true;
                break;
            }
        }
    }
    assert!(completed);
    drop(execution);
    assert_eq!(process.invoke("get", &[]).unwrap(), Some(30));
    assert!(process.heap_stats().unwrap().collections >= 10);
    drop(process);
    assert_eq!(vm.used(), baseline);
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert_eq!(process.invoke("branch_heap", &[30]).unwrap(), Some(30));
    assert!(process.heap_stats().unwrap().collections >= 14);
    drop(process);
    assert_eq!(vm.used(), baseline);
    for cancel in [false, true] {
        let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
        let cancellation = CancellationToken::default();
        let mut execution = process
            .start_controlled(
                "heap",
                &[3000],
                65536,
                &cancellation,
                &PreemptionToken::default(),
            )
            .unwrap();
        for _ in 0..25 {
            assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
        }
        if cancel {
            cancellation.cancel();
            assert!(execution.resume(1).unwrap_err().contains("cancelled"));
            assert_eq!(execution.snapshot().phase, ExecutionPhase::Failed);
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
    }
    drop((bound, pool));
    assert_eq!(vm.used(), Resources::default());
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn_with_heap(&module, limits(), 1, 2).unwrap();
    let mut pending = handle
        .request(
            pid,
            &module.handler("heap").unwrap(),
            &[60],
            2048,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        pending.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(60))
    );
    drop(pending);
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        let snapshot = handle.snapshot(pid).unwrap();
        if snapshot.owner.is_none() {
            break snapshot;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert_eq!(snapshot.committed_state, Some(60));
    // Idle actors release their execution snapshot, so the final committed
    // state is the observable proof that every loop iteration (and its gc) ran.
    assert!(snapshot.execution.is_none());
    handle.stop(pid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(pid).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 4,
            slice_steps: 1,
            quantum: Duration::from_millis(1),
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let baseline = vm.used();
    let first = handle.spawn(&module, limits(), 2).unwrap();
    let second = handle.spawn(&module, limits(), 2).unwrap();
    let timeout = Duration::from_secs(60);
    let mut long = handle
        .request(
            first,
            &module.handler("count").unwrap(),
            &[100],
            4096,
            timeout,
        )
        .unwrap();
    let mut quick = handle
        .request(second, &module.handler("get").unwrap(), &[], 128, timeout)
        .unwrap();
    assert_eq!(quick.wait(timeout).unwrap(), Some(RequestOutcome::Reply(0)));
    assert_eq!(
        long.wait(timeout).unwrap(),
        Some(RequestOutcome::Reply(100))
    );
    drop((quick, long));
    let mut failing = handle
        .request(
            first,
            &module.handler("fail").unwrap(),
            &[110],
            4096,
            timeout,
        )
        .unwrap();
    assert_eq!(failing.wait(timeout).unwrap(), Some(RequestOutcome::Failed));
    drop(failing);
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        if let Some(exit) = handle.last_exit() {
            break exit;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    };
    assert_eq!(exit.pid, first);
    assert_eq!(exit.handler(), "fail");
    assert_eq!(
        exit.execution.unwrap().fault,
        Some(ExecutionFault::DivisionByZero)
    );
    assert_eq!(exit.committed_state, Some(100));
    assert!(exit.execution.unwrap().consumed_steps() > 25);
    let mut timed = handle
        .request(
            second,
            &module.handler("count").unwrap(),
            &[1_000_000],
            20_000_000,
            timeout,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(second).unwrap().execution.is_none() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(handle.snapshot(second).unwrap().committed_state, Some(0));
    handle.stop(second).unwrap();
    assert_eq!(timed.wait(timeout).unwrap(), Some(RequestOutcome::Failed));
    drop(timed);
    assert_eq!(handle.last_exit(), Some(exit));
    assert!(vm.used().bytes >= baseline.bytes);
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Loop execution verified: backedge polls, live roots, no replay, bounded rotation, timer, failure commit and cleanup"
    );
}
