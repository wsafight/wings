use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    CancellationToken, ExecutionFault, ExecutionPhase, ExecutionStatus, PreemptionToken,
    RequestOutcome, ResourceAccount, Resources, ScalarModule, ScalarTask, Scheduler,
    SchedulerConfig, StackPool,
};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    let limits = Resources {
        bytes: 16 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = vm.used();
    let mut process = module.instantiate_with_heap(&bound, &account, 3).unwrap();
    assert_eq!(process.invoke("count", &[0]).unwrap(), Some(0));
    assert_eq!(process.invoke("count", &[30]).unwrap(), Some(30));
    assert!(process.heap_stats().unwrap().collections >= 30);
    assert_eq!(process.invoke("advance", &[12, 8]).unwrap(), Some(12));
    assert_eq!(process.invoke("advance", &[5, 9]).unwrap(), Some(9));
    assert_eq!(process.invoke("preserve", &[0, 10]).unwrap(), Some(10));
    assert_eq!(process.invoke("nested", &[15]).unwrap(), Some(27));
    assert_eq!(process.invoke("get", &[]).unwrap(), Some(17));
    assert_eq!(process.invoke("retain", &[20]).unwrap(), Some(20));
    drop(process);
    assert_eq!(vm.used(), baseline);
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert_eq!(process.invoke("count", &[30]).unwrap(), Some(30));
    drop(process);
    let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
    assert!(
        process
            .invoke("retain", &[30])
            .unwrap_err()
            .contains("heap exhausted")
    );
    drop(process);
    assert_eq!(vm.used(), baseline);
    for cancel in [false, true] {
        let mut task = ScalarTask::new(module.instantiate_with_heap(&bound, &account, 3).unwrap());
        let cancellation = CancellationToken::default();
        task.start(
            &module.handler("count").unwrap(),
            &[30],
            2048,
            &cancellation,
            &PreemptionToken::default(),
            &bound,
        )
        .unwrap();
        let mut done = false;
        for slice in 0..2048 {
            match task.resume(1).unwrap() {
                ExecutionStatus::Suspended => {
                    assert_eq!(task.snapshot().unwrap().phase, ExecutionPhase::Suspended);
                    if cancel && slice == 40 {
                        cancellation.cancel();
                        assert!(task.resume(1).unwrap_err().contains("cancelled"));
                        assert_eq!(task.snapshot().unwrap().phase, ExecutionPhase::Failed);
                        break;
                    }
                }
                ExecutionStatus::CompleteList(value) => panic!("unexpected list reply: {value:?}"),
                ExecutionStatus::CompleteBytes(value) => panic!("unexpected byte reply: {value:?}"),
                ExecutionStatus::CompleteString(value) => {
                    panic!("unexpected string reply: {value:?}")
                }
                ExecutionStatus::CompleteRecord(value) => {
                    panic!("unexpected record reply: {value:?}")
                }
                ExecutionStatus::Complete(reply) => {
                    assert!(!cancel);
                    assert_eq!(reply, Some(30));
                    done = true;
                    break;
                }
            }
        }
        assert_eq!(done, !cancel);
        drop(task);
        assert_eq!(vm.used(), baseline);
    }
    for budget in [1, 32, 256] {
        let mut process = module.instantiate_with_heap(&bound, &account, 3).unwrap();
        let mut execution = process
            .start_controlled(
                "preserve",
                &[1, 19],
                budget,
                &CancellationToken::default(),
                &PreemptionToken::default(),
            )
            .unwrap();
        assert!(
            execution
                .resume(1024)
                .unwrap_err()
                .contains("step budget exhausted")
        );
        assert_eq!(execution.snapshot().remaining_steps, 0);
        drop(execution);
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
    let pid = handle.spawn_with_heap(&module, limits, 1, 3).unwrap();
    let mut pending = handle
        .request(
            pid,
            &module.handler("nested").unwrap(),
            &[15],
            4096,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        pending.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(17))
    );
    drop(pending);
    let mut failed = handle
        .request(
            pid,
            &module.handler("fail").unwrap(),
            &[20],
            4096,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        failed.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(failed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(pid).is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let exit = handle.last_exit().unwrap();
    assert_eq!(exit.handler(), "fail");
    assert_eq!(
        exit.execution.unwrap().fault,
        Some(ExecutionFault::DivisionByZero)
    );
    assert_eq!(exit.committed_state, None);
    assert!(exit.execution.unwrap().heap.unwrap().collections > 0);
    for (capacity, budget, fault) in [
        (3, 16, ExecutionFault::BudgetExhausted),
        (1, 4096, ExecutionFault::HeapExhausted),
    ] {
        let pid = handle
            .spawn_with_heap(&module, limits, 1, capacity)
            .unwrap();
        let mut request = handle
            .request(
                pid,
                &module.handler("count").unwrap(),
                &[30],
                budget,
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            request.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(request);
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.snapshot(pid).is_ok() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let exit = handle.last_exit().unwrap();
        assert_eq!(exit.pid, pid);
        assert_eq!(exit.handler(), "count");
        assert_eq!(exit.execution.unwrap().fault, Some(fault));
        // Heaps start with `min(capacity, 2)` slots and grow on demand, so a run
        // cut short early reports somewhere between that and the ceiling.
        let slots = exit.execution.unwrap().heap.unwrap().capacity;
        assert!(
            (capacity.min(2)..=capacity).contains(&slots),
            "{slots} slots"
        );
        assert_eq!(exit.committed_state, None);
    }
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Record loops verified: zero/multiple/nested iterations, roots, slices, failure and accounting"
    );
}
