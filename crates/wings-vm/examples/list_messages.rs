use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    ActorSpawnPolicy, ExecutionFault, RequestOutcome, ResourceAccount, Resources, ScalarModule,
    Scheduler, SchedulerConfig, SchedulerExitReason, SchedulerHandle, SchedulerPid,
};

fn limits() -> Resources {
    Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 32,
        requests: 16,
    }
}

fn read(handle: &SchedulerHandle, module: &ScalarModule, pid: SchedulerPid, name: &str) -> i64 {
    let mut request = handle
        .request(
            pid,
            &module.handler(name).unwrap(),
            &[],
            8192,
            Duration::from_secs(60),
        )
        .unwrap();
    match request.wait(Duration::from_secs(60)).unwrap() {
        Some(RequestOutcome::Reply(value)) => value,
        other => panic!("unexpected read reply: {other:?}"),
    }
}

/// Language `spawn` no longer inherits the parent's heap (children get at most
/// 64 records unless a policy says otherwise), so a child that receives the
/// parent's list needs its capacity declared explicitly.
fn allow_child_heap(handle: &SchedulerHandle, module: &ScalarModule, records: usize) {
    handle
        .set_actor_policy(
            module,
            ActorSpawnPolicy {
                heap_records: Some(records),
                ..ActorSpawnPolicy::default()
            },
        )
        .unwrap();
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 2 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    for (entry, values, has_child, parent_value, heap_records) in [
        ("start", vec![7, 0], true, Some(-1), 16),
        ("start", vec![9, 1], true, None, 16),
        ("self_msg", vec![11], false, Some(11), 16),
        ("ask", vec![13], true, Some(27), 16),
        ("mixed", vec![17], true, Some(-1), 16),
        ("mixed", vec![19], true, Some(-1), 9),
        ("empty", vec![], false, Some(-1), 2),
        ("fill", vec![64, 0], true, Some(64), 96),
        ("fill", vec![32, 1], true, Some(32), 96),
    ] {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant_accounted(limits()).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 3,
                requests: 8,
                slice_steps: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        allow_child_heap(&handle, &module, heap_records);
        let parent = handle
            .spawn_with_heap(&module, limits(), 2, heap_records)
            .unwrap();
        let mut request = handle
            .request(
                parent,
                &module.handler(entry).unwrap(),
                &values,
                32768,
                Duration::from_secs(60),
            )
            .unwrap();
        let outcome = request.wait(Duration::from_secs(60)).unwrap().unwrap();
        drop(request);
        if parent_value.is_none() {
            assert_eq!(outcome, RequestOutcome::Failed);
        } else {
            assert!(
                matches!(outcome, RequestOutcome::Reply(_)),
                "{entry}: {outcome:?}"
            );
        }
        if let Some(value) = parent_value {
            if entry == "ask" {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    let current = read(&handle, &module, parent, "read");
                    if current == value {
                        break;
                    }
                    assert!(Instant::now() < deadline, "{entry}: got {current}");
                    std::thread::yield_now();
                }
            } else {
                assert_eq!(read(&handle, &module, parent, "read"), value, "{entry}");
            }
        }
        assert!(handle.drain(Duration::from_secs(5)).drained);
        let metrics = handle.metrics();
        if has_child {
            assert_eq!(
                metrics.live_actors,
                if parent_value.is_some() { 2 } else { 1 },
                "{entry}"
            );
        }
        assert_eq!(
            metrics.failed_messages,
            u64::from(parent_value.is_none()),
            "{entry}"
        );
        assert_eq!(vm.used().messages, 0);
        assert_eq!(vm.used().requests, 0);
        drop(handle);
        drop(scheduler);
        drop(tenant);
        assert_eq!(vm.used(), Resources::default());
    }
    for (count, twice) in [(65, 0), (33, 1)] {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant_accounted(limits()).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 3,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        allow_child_heap(&handle, &module, 96);
        let parent = handle.spawn_with_heap(&module, limits(), 2, 96).unwrap();
        let mut request = handle
            .request(
                parent,
                &module.handler("fill").unwrap(),
                &[count, twice],
                32768,
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            request.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(request);
        assert!(handle.drain(Duration::from_secs(5)).drained);
        let exit = handle.last_exit().unwrap();
        assert_eq!(exit.pid, parent);
        assert_eq!(
            exit.reason,
            SchedulerExitReason::Managed(ExecutionFault::SendRejected)
        );
        assert_eq!(handle.metrics().live_actors, 1);
        drop(handle);
        drop(scheduler);
        drop(tenant);
        assert_eq!(vm.used(), Resources::default());
    }
    for entry in ["start", "mixed", "fill"] {
        for boundary in 0..8 {
            let vm = ResourceAccount::vm(limits());
            let tenant = vm.tenant_accounted(limits()).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers: 1,
                    capacity: 3,
                    requests: 4,
                    slice_steps: 1,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            let pid = handle.spawn_with_heap(&module, limits(), 2, 48).unwrap();
            let mut request = handle
                .request(
                    pid,
                    &module.handler(entry).unwrap(),
                    if entry == "mixed" { &[7] } else { &[16, 0] },
                    32768,
                    Duration::from_secs(60),
                )
                .unwrap();
            if boundary % 2 == 0 {
                let _ = handle.stop(pid);
            }
            let _ = request.wait(Duration::from_secs(5));
            drop((request, handle, scheduler, tenant));
            assert_eq!(vm.used(), Resources::default());
        }
    }
    for boundary in 0..8 {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant_accounted(limits()).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 3,
                requests: 4,
                slice_steps: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        allow_child_heap(&handle, &module, 96);
        let parent = handle.spawn_with_heap(&module, limits(), 2, 96).unwrap();
        let mut prepare = handle
            .request(
                parent,
                &module.handler("prepare").unwrap(),
                &[64],
                32768,
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            prepare.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Reply(64))
        );
        drop(prepare);
        let mut request = handle
            .request(
                parent,
                &module.handler("copy").unwrap(),
                &[],
                4096,
                Duration::from_secs(60),
            )
            .unwrap();
        if boundary % 3 == 0 {
            let _ = handle.stop(parent);
        } else {
            assert_eq!(
                request.wait(Duration::from_secs(60)).unwrap(),
                Some(RequestOutcome::Reply(64))
            );
            assert!(handle.drain(Duration::from_secs(5)).drained);
            assert_eq!(handle.metrics().live_actors, 2);
            assert_eq!(handle.metrics().failed_messages, 0);
        }
        drop((request, handle, scheduler, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant_accounted(limits()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 3,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let parent = handle.spawn_with_heap(&module, limits(), 2, 7).unwrap();
    let baseline = vm.used();
    for name in ["store", "compute"] {
        let handler = module.handler(name).unwrap();
        for argument in [1, 2i64 << 32, -1] {
            assert!(handle.send(parent, &handler, &[argument], 8192).is_err());
            assert!(
                handle
                    .request(parent, &handler, &[argument], 8192, Duration::from_secs(60))
                    .is_err()
            );
        }
        assert_eq!(vm.used(), baseline);
    }
    let mut mixed = handle
        .request(
            parent,
            &module.handler("mixed").unwrap(),
            &[7],
            8192,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        mixed.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    drop(mixed);
    assert!(handle.drain(Duration::from_secs(5)).drained);
    let exit = handle.last_exit().unwrap();
    assert_ne!(exit.pid, parent);
    assert_eq!(
        exit.reason,
        SchedulerExitReason::Managed(ExecutionFault::HeapExhausted)
    );
    drop(handle);
    drop(scheduler);
    drop(tenant);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "List messages verified: bounded source copies, canonical payloads, target roots, async requests and cancellation cleanup"
    );
}
