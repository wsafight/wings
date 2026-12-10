//! Scale checks for the segmented process table: startup cost must not depend
//! on `SchedulerConfig::capacity`, and actor counts beyond the former 16,384
//! ceiling must spawn, address and refund correctly.

use super::*;

fn tenant_limits(bytes: u64, processes: u64) -> Resources {
    Resources {
        bytes,
        processes,
        messages: processes * 2 + 64,
        requests: 64,
    }
}

/// Per-actor quota is only a ceiling; it must be large enough for a handler
/// invocation to be admitted (a too-small quota currently makes requests time
/// out rather than fail fast).
fn actor_limits() -> Resources {
    Resources {
        bytes: 4 << 20,
        processes: 1,
        messages: 4,
        requests: 4,
    }
}

#[test]
fn scheduler_startup_charge_does_not_scale_with_capacity() {
    let measure = |capacity: usize| {
        let limits = tenant_limits(1 << 30, 16);
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let used = vm.used().bytes;
        drop(scheduler);
        drop(tenant);
        assert_eq!(vm.used(), Resources::default());
        used
    };
    // Start at the per-worker suspended-task cap so that fixed charge is equal
    // on both sides. Above it, only the slot bitmaps, generation array and
    // segment directories grow with capacity (about 4.3 B per slot); the
    // per-slot tables are allocated lazily.
    let base = crate::stack_pool::MAX_STACK_POOL_SLOTS;
    let small = measure(base);
    let large = measure(wings_abi::MAX_ACTOR_SLOTS as usize);
    let per_slot = (large - small) as f64 / (wings_abi::MAX_ACTOR_SLOTS as usize - base) as f64;
    assert!(
        per_slot < 8.0,
        "startup charge grew {per_slot:.1} B per configured slot ({small} -> {large})"
    );
}

#[test]
fn scheduler_spawns_and_addresses_actors_past_sixteen_thousand_slots() {
    const ACTORS: usize = 20_000;
    let limits = tenant_limits(1 << 40, ACTORS as u64 + 16);
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: ACTORS + 8,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pids: Vec<_> = (0..ACTORS)
        .map(|_| handle.spawn(&module, actor_limits(), 1).unwrap())
        .collect();
    let last = *pids.last().unwrap();
    assert!(
        last.slot_index() >= 16_384,
        "slots stay packed and run past the old ceiling"
    );
    for pid in [pids[0], pids[16_384], last] {
        let mut request = handle
            .request(
                pid,
                &module.handler("Bump").unwrap(),
                &[3],
                32,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            request.wait(Duration::from_secs(5)).unwrap().unwrap(),
            RequestOutcome::Reply(3),
            "actor at slot {}",
            pid.slot_index()
        );
    }
    for pid in &pids {
        handle.stop(*pid).unwrap();
    }
    let reused = handle.spawn(&module, actor_limits(), 1).unwrap();
    assert!(
        reused.slot_index() < 64,
        "a freed low slot is reused first, got {}",
        reused.slot_index()
    );
    drop((scheduler, handle, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn large_mailboxes_charge_segments_as_they_fill_and_refund_on_exit() {
    let limits = tenant_limits(1 << 30, 8);
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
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
    let module = module();
    let before = vm.used().bytes;
    let small = handle.spawn(&module, actor_limits(), 1).unwrap();
    let small_cost = vm.used().bytes - before;
    let large = handle.spawn(&module, actor_limits(), 256).unwrap();
    let large_cost = vm.used().bytes - before - small_cost;
    // The difference is the claim stash (8 envelopes) and the segment
    // directory; the 256-slot ring itself (about 18 KiB) is not precharged.
    assert!(
        large_cost < small_cost + 2048,
        "a 256-slot mailbox must not precharge its full ring ({large_cost} vs {small_cost})"
    );
    for pid in [small, large] {
        handle.stop(pid).unwrap();
    }
    drop((scheduler, handle, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}
