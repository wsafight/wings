use std::path::Path;
use std::time::{Duration, Instant};

use wings_vm::{
    ExecutionFault, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, SchedulerHandle, SchedulerPid,
};

fn limits() -> Resources {
    Resources {
        bytes: 16 << 20,
        processes: 8,
        messages: 16,
        requests: 8,
    }
}

fn read(handle: &SchedulerHandle, module: &ScalarModule, pid: SchedulerPid) -> i64 {
    let mut ticket = handle
        .request(
            pid,
            &module.handler("read").unwrap(),
            &[],
            128,
            Duration::from_secs(60),
        )
        .unwrap();
    match ticket.wait(Duration::from_secs(60)).unwrap() {
        Some(RequestOutcome::Reply(value)) => value,
        other => panic!("unexpected read reply: {other:?}"),
    }
}

fn wait_for_exit(handle: &SchedulerHandle) -> wings_vm::SchedulerExitSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(exit) = handle.last_exit() {
            return exit;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    assert!(arguments.len() == 3 && arguments[0] == "--trusted");
    for (path, heap) in [(&arguments[1], false), (&arguments[2], true)] {
        let module = unsafe { ScalarModule::load_trusted(Path::new(path)) }.unwrap();
        for fail in [false, true] {
            let vm = ResourceAccount::vm(limits());
            let tenant = vm.tenant(limits()).unwrap();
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
            let pid = if heap {
                handle.spawn_with_heap(&module, limits(), 2, 3).unwrap()
            } else {
                handle.spawn(&module, limits(), 2).unwrap()
            };
            assert_eq!(
                handle.snapshot(pid).unwrap().committed_state,
                if heap { None } else { Some(0) }
            );
            let mut ticket = handle
                .request(
                    pid,
                    &module.handler("start").unwrap(),
                    &[4, i64::from(fail)],
                    128,
                    Duration::from_secs(60),
                )
                .unwrap();
            let result = ticket.wait(Duration::from_secs(60)).unwrap();
            assert_eq!(
                result,
                Some(if fail {
                    RequestOutcome::Failed
                } else {
                    RequestOutcome::Reply(9)
                })
            );
            drop(ticket);
            if fail {
                let exit = wait_for_exit(&handle);
                assert_eq!(
                    exit.execution.unwrap().fault,
                    Some(ExecutionFault::DivisionByZero)
                );
                assert!(handle.drain(Duration::from_secs(5)).drained);
                assert_eq!(handle.metrics().live_actors, 1);
            } else {
                assert_eq!(read(&handle, &module, pid), 9);
                assert!(handle.drain(Duration::from_secs(5)).drained);
                assert_eq!(handle.metrics().live_actors, 2);
                handle.stop(pid).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.metrics().live_actors != 1 {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
            }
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
                capacity: 2,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let pid = if heap {
            handle.spawn_with_heap(&module, limits(), 1, 3).unwrap()
        } else {
            handle.spawn(&module, limits(), 1).unwrap()
        };
        let mut ticket = handle
            .request(
                pid,
                &module.handler("start").unwrap(),
                &[3, 0],
                128,
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            ticket.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Reply(9))
        );
        drop(ticket);
        handle.stop(pid).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.metrics().live_actors != 1 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(handle);
        drop(scheduler);
        assert_eq!(vm.used(), Resources::default());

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
        let pid = if heap {
            handle.spawn_with_heap(&module, limits(), 1, 3).unwrap()
        } else {
            handle.spawn(&module, limits(), 1).unwrap()
        };
        let mut ticket = handle
            .request(
                pid,
                &module.handler("start").unwrap(),
                &[3, 0],
                128,
                Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            ticket.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(ticket);
        let exit = wait_for_exit(&handle);
        assert_eq!(
            exit.execution.unwrap().fault,
            Some(ExecutionFault::SpawnRejected)
        );
        drop(handle);
        drop(scheduler);
        assert_eq!(vm.used(), Resources::default());
    }

    let module = unsafe { ScalarModule::load_trusted(Path::new(&arguments[1])) }.unwrap();
    let vm = ResourceAccount::vm(limits());
    let tenant = vm.tenant(limits()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&module, limits(), 2).unwrap();
    let mut ticket = handle
        .request(
            pid,
            &module.handler("me").unwrap(),
            &[6],
            128,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        ticket.wait(Duration::from_secs(60)).unwrap(),
        Some(RequestOutcome::Reply(0))
    );
    drop(ticket);
    assert_eq!(read(&handle, &module, pid), 6);
    for flag in [false, true] {
        let mut ticket = handle
            .request(
                pid,
                &module.handler("choose").unwrap(),
                &[i64::from(flag)],
                128,
                Duration::from_secs(60),
            )
            .unwrap();
        assert!(matches!(
            ticket.wait(Duration::from_secs(60)).unwrap(),
            Some(RequestOutcome::Reply(_))
        ));
    }
    assert_eq!(read(&handle, &module, pid), 13);
    drop(handle);
    drop(scheduler);
    assert_eq!(vm.used(), Resources::default());
    println!(
        "Local processes verified: capabilities, fresh children, call-point sends, parent failure, stop and cleanup"
    );
}
