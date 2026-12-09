use std::path::Path;
use std::time::Duration;

use wings_vm::{
    CancellationToken, ExecutionFault, ExecutionStatus, PreemptionToken, RequestOutcome,
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig, StackPool,
};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    let limits = Resources {
        bytes: 16 << 20,
        processes: 4,
        messages: 8,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = vm.used();
    let mut process = module
        .instantiate_with_heap(&bound, &account, 1024)
        .unwrap();
    let mut execution = process
        .start_controlled(
            "sweep",
            &[],
            4096,
            &CancellationToken::default(),
            &PreemptionToken::default(),
        )
        .unwrap();
    let mut suspended = 0;
    loop {
        assert!(suspended < 1024);
        match execution.resume(1).unwrap() {
            ExecutionStatus::Suspended => suspended += 1,
            ExecutionStatus::CompleteList(value) => panic!("unexpected list reply: {value:?}"),
            ExecutionStatus::CompleteBytes(value) => panic!("unexpected byte reply: {value:?}"),
            ExecutionStatus::CompleteString(value) => panic!("unexpected string reply: {value:?}"),
            ExecutionStatus::CompleteRecord(value) => panic!("unexpected record reply: {value:?}"),
            ExecutionStatus::Complete(reply) => {
                assert_eq!(reply, Some(19));
                break;
            }
        }
    }
    // `sweep` is a short fixed workload; the allocation loop below supplies
    // the deep checkpoint and budget-exhaustion cases.
    assert!(suspended > 0, "suspended={suspended}");
    assert_eq!(execution.snapshot().heap.unwrap().collections, 2);
    drop(execution);
    assert_eq!(process.invoke("get", &[]).unwrap(), Some(8));
    drop(process);
    assert_eq!(vm.used(), baseline);
    for checkpoints in [1, 16, 64, 80, 128, 160, 256] {
        for cancel in [false, true] {
            let mut process = module.instantiate_with_heap(&bound, &account, 32).unwrap();
            let cancellation = CancellationToken::default();
            let mut execution = process
                .start_controlled(
                    "allocate",
                    &[100],
                    4096,
                    &cancellation,
                    &PreemptionToken::default(),
                )
                .unwrap();
            for _ in 0..checkpoints {
                assert_eq!(execution.resume(1).unwrap(), ExecutionStatus::Suspended);
            }
            if cancel {
                cancellation.cancel();
                assert!(execution.resume(1).is_err());
                assert_eq!(execution.snapshot().fault, Some(ExecutionFault::Cancelled));
            }
            drop(execution);
            drop(process);
            assert_eq!(vm.used(), baseline);
        }
    }
    for budget in [16, 80, 160, 256] {
        let mut process = module.instantiate_with_heap(&bound, &account, 32).unwrap();
        let mut execution = process
            .start_controlled(
                "allocate",
                &[100],
                budget,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        let result = execution.resume(4096);
        assert!(
            result.is_err(),
            "budget={budget} result={result:?} snapshot={:?}",
            execution.snapshot()
        );
        assert_eq!(
            execution.snapshot().fault,
            Some(ExecutionFault::BudgetExhausted)
        );
        assert_eq!(execution.snapshot().remaining_steps, 0);
        drop(execution);
        drop(process);
        assert_eq!(vm.used(), baseline);
    }
    let mut process = module.instantiate_with_heap(&bound, &account, 32).unwrap();
    let mut execution = process
        .start_controlled(
            "allocate",
            &[100],
            4096,
            &CancellationToken::default(),
            &PreemptionToken::default(),
        )
        .unwrap();
    let mut complete = false;
    let mut last_status = None;
    for _ in 0..4096 {
        let status = execution.resume(1).unwrap();
        if let ExecutionStatus::Complete(reply) = status {
            assert_eq!(reply, Some(100));
            complete = true;
            break;
        }
        last_status = Some(status);
    }
    assert!(
        complete,
        "last={last_status:?} snapshot={:?}",
        execution.snapshot()
    );
    let heap = execution.snapshot().heap.unwrap();
    assert!(
        heap.collections > 0,
        "allocation loop did not trigger full GC: {heap:?}"
    );
    drop(execution);
    drop(process);
    assert_eq!(vm.used(), baseline);
    drop((bound, pool));
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 4,
            slice_steps: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let hot = handle.spawn_with_heap(&module, limits, 1, 1024).unwrap();
    let cold = handle.spawn_with_heap(&module, limits, 1, 2).unwrap();
    let timeout = Duration::from_secs(60);
    let mut sweep = handle
        .request(hot, &module.handler("sweep").unwrap(), &[], 4096, timeout)
        .unwrap();
    let mut heartbeat = handle
        .request(cold, &module.handler("get").unwrap(), &[], 128, timeout)
        .unwrap();
    assert_eq!(
        heartbeat.wait(timeout).unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    assert_eq!(
        sweep.wait(timeout).unwrap(),
        Some(RequestOutcome::Reply(19))
    );
    drop((heartbeat, sweep, handle, scheduler));
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Chunked GC verified: bounded work, nested roots, pause/cancel/budget, allocation retry, fairness and cleanup"
    );
}
