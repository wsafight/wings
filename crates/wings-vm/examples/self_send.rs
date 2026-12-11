use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    CancellationToken, ExecutionFault, IngressRequest, PreemptionToken, RequestOutcome,
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig, SchedulerHandle,
    SchedulerPid,
};

fn limits() -> Resources {
    Resources {
        bytes: 16 << 20,
        processes: 4,
        messages: 16,
        requests: 4,
    }
}

fn request(
    handle: &SchedulerHandle,
    module: &ScalarModule,
    pid: SchedulerPid,
    name: &str,
    arguments: &[i64],
    budget: u64,
) -> IngressRequest {
    handle
        .request(
            pid,
            &module.handler(name).unwrap(),
            arguments,
            budget,
            Duration::from_secs(60),
        )
        .unwrap()
}

fn wait_idle(handle: &SchedulerHandle, pid: SchedulerPid) -> Option<i64> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = handle.snapshot(pid).unwrap();
        if snapshot.owner.is_none() && snapshot.queued == 0 {
            return snapshot.committed_state;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

fn wait_idle_state(handle: &SchedulerHandle, pid: SchedulerPid) -> i64 {
    wait_idle(handle, pid).unwrap()
}

fn wait_exit(handle: &SchedulerHandle, pid: SchedulerPid) -> wings_vm::SchedulerExitSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exit) = handle.last_exit() {
            if exit.pid == pid {
                return exit;
            }
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 3 && arguments[0] == "--trusted");
    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    let roots = unsafe { ScalarModule::load_trusted(Path::new(&arguments[2])) }.unwrap();
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&module, limits()).unwrap();
    let mut reply = request(&handle, &module, pid, "start", &[1], 128);
    handle
        .send(pid, &module.handler("add").unwrap(), &[2], 128)
        .unwrap();
    assert_eq!(
        reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(9))
    );
    drop(reply);
    // `drain` permanently closes ingress, while this scheduler is reused for
    // subsequent scenarios. Wait for this actor's self-send without closing it.
    let after_start = wait_idle_state(&handle, pid);
    assert!(
        matches!(after_start, 921 | 912),
        "unexpected committed state after start+add: {after_start}"
    );
    let mut reply = request(&handle, &module, pid, "flags", &[], 128);
    assert_eq!(
        reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(after_start))
    );
    drop(reply);
    assert_eq!(wait_idle_state(&handle, pid), 7);
    handle
        .send(pid, &module.handler("ping").unwrap(), &[], 128)
        .unwrap();
    assert_eq!(wait_idle_state(&handle, pid), 7);
    let mut reply = request(&handle, &module, pid, "wide_start", &[], 512);
    assert_eq!(
        reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    drop(reply);
    assert_eq!(wait_idle_state(&handle, pid), 2080);
    handle.stop(pid).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().live_actors != 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }

    for (name, arguments, budget, fault) in [
        ("fail", vec![0], 128, ExecutionFault::DivisionByZero),
        ("budget", vec![], 3, ExecutionFault::BudgetExhausted),
        ("twice", vec![], 128, ExecutionFault::SendRejected),
    ] {
        // The running request plus the one self-send it queues fill the quota,
        // so a second self-send is rejected.
        let pid = handle
            .spawn(
                &module,
                Resources {
                    messages: 2,
                    ..limits()
                },
            )
            .unwrap();
        let mut reply = request(&handle, &module, pid, name, &arguments, budget);
        assert_eq!(
            reply.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(reply);
        let exit = wait_exit(&handle, pid);
        assert_eq!(exit.execution.unwrap().fault, Some(fault));
        assert_eq!(exit.committed_state, Some(0));
        assert_eq!(exit.queued, 1);
        assert_eq!(exit.resources_before_cleanup.messages, 2);
        let deadline = Instant::now() + Duration::from_secs(5);
        while vm.used().messages != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    let pid = handle.spawn(&module, limits()).unwrap();
    let mut reply = request(&handle, &module, pid, "start", &[1], 128);
    handle.stop(pid).unwrap();
    let _ = reply.wait(Duration::from_secs(60)).unwrap();
    drop(reply);
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().live_actors != 0 || vm.used().messages != 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }

    let pid = handle.spawn_with_heap(&roots, limits(), 3).unwrap();
    let mut reply = request(&handle, &roots, pid, "start", &[], 128);
    assert_eq!(
        reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(9))
    );
    drop(reply);
    wait_idle(&handle, pid);
    let mut reply = request(&handle, &roots, pid, "read", &[], 128);
    assert_eq!(
        reply.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(12))
    );
    drop(reply);
    handle.stop(pid).unwrap();
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());

    for level in 0..3 {
        let mut outer = limits();
        let mut middle = limits();
        let mut inner = limits();
        match level {
            0 => outer.messages = 1,
            1 => middle.messages = 1,
            _ => inner.messages = 1,
        }
        let vm = ResourceAccount::vm(outer);
        let tenant = vm.tenant(middle).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 1,
                requests: 2,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let pid = handle.spawn(&module, inner).unwrap();
        let mut reply = request(&handle, &module, pid, "start", &[1], 128);
        assert_eq!(
            reply.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(reply);
        let exit = wait_exit(&handle, pid);
        assert_eq!(
            exit.execution.unwrap().fault,
            Some(ExecutionFault::SendRejected)
        );
        drop(handle);
        drop(scheduler);
        assert_eq!(vm.used(), Resources::default());
    }

    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&module, limits()).unwrap();
    let _reply = request(&handle, &module, pid, "start", &[1], 128);
    drop(_reply);
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    let mut process = module.instantiate().unwrap();
    let mut execution = process
        .start_controlled(
            "start",
            &[1],
            128,
            &CancellationToken::default(),
            &PreemptionToken::default(),
        )
        .unwrap();
    assert!(execution.resume(128).is_err());
    assert_eq!(
        execution.snapshot().fault,
        Some(ExecutionFault::InvalidControl)
    );
    println!(
        "Self-send verified: call-point FIFO, no replay/rollback, quotas, roots, cancellation and cleanup"
    );
}
