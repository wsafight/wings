use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig,
};

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 16,
        requests: 8,
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline
        .checked_duration_since(Instant::now())
        .expect("named message stage exceeded three seconds")
}

fn host_and_scheduler(module: &ScalarModule, tenant: &ResourceAccount, workers: usize) {
    let baseline = tenant.used();
    let deadline = Instant::now() + Duration::from_secs(3);
    let scheduler = Scheduler::new(
        tenant,
        SchedulerConfig {
            workers,
            capacity: 4,
            requests: 4,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn_with_heap(module, limits(), 4, 32).unwrap();
    let mut request = handle
        .request_values(
            pid,
            &module.handler("query").unwrap(),
            &[
                MessageValue::String("中😀\0"),
                MessageValue::Bool(true),
                MessageValue::IntList(&[3]),
                MessageValue::Bytes(&[9]),
                MessageValue::Int(7),
                MessageValue::Unit,
            ],
            131072,
            remaining(deadline),
        )
        .unwrap();
    assert_eq!(
        request.wait(remaining(deadline)).unwrap(),
        Some(RequestOutcome::Reply(22))
    );
    drop(request);
    for (handler, length) in [("ask", 257), ("cross", 258)] {
        let mut request = handle
            .request(
                pid,
                &module.handler(handler).unwrap(),
                &[length],
                131072,
                remaining(deadline),
            )
            .unwrap();
        assert!(matches!(
            request.wait(remaining(deadline)).unwrap(),
            Some(RequestOutcome::Reply(_))
        ));
        loop {
            let mut read = handle
                .request(
                    pid,
                    &module.handler("read").unwrap(),
                    &[],
                    4096,
                    remaining(deadline),
                )
                .unwrap();
            if read.wait(remaining(deadline)).unwrap() == Some(RequestOutcome::Reply(length + 19)) {
                break;
            }
            std::thread::yield_now();
        }
    }
    handle.stop(pid).unwrap();
    drop((handle, scheduler));
    assert_eq!(tenant.used(), baseline);

    let scheduler = Scheduler::new(
        tenant,
        SchedulerConfig {
            workers,
            capacity: 1,
            requests: 2,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn_with_heap(module, limits(), 2, 1).unwrap();
    let mut request = handle
        .request_values(
            pid,
            &module.handler("query").unwrap(),
            &[
                MessageValue::String("x"),
                MessageValue::Bool(true),
                MessageValue::IntList(&[3]),
                MessageValue::Bytes(&[9]),
                MessageValue::Int(7),
                MessageValue::Unit,
            ],
            131072,
            remaining(deadline),
        )
        .unwrap();
    assert_eq!(
        request.wait(remaining(deadline)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    assert_eq!(handle.last_exit().unwrap().committed_state, Some(0));
    assert_eq!(
        handle.last_exit().unwrap().execution.unwrap().fault,
        Some(wings_vm::ExecutionFault::HeapExhausted)
    );
    drop((request, handle, scheduler));
    assert_eq!(tenant.used(), baseline);
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let vm = ResourceAccount::vm_accounted(limits()).unwrap();
    let baseline = vm.used();
    let module = unsafe { ScalarModule::load_accounted(Path::new(&arguments[1]), &vm) }.unwrap();
    let tenant = vm.tenant_accounted(limits()).unwrap();
    for workers in [1, 2] {
        host_and_scheduler(&module, &tenant, workers);
    }
    drop((module, tenant));
    assert_eq!(vm.used(), baseline);
    println!(
        "Named record messages verified: bounded typed expansion, independent rebuilding, precise roots, one/two workers, request/failure and cleanup; not MVP acceptance"
    );
}
