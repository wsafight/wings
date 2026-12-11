use super::*;

#[test]
fn unready_result_poll_does_not_lock_slots_and_reuse_clears_readiness() {
    let account = ResourceAccount::vm(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    for cancel in [false, true] {
        let (mut request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        assert!(!table.slots[0].is_ready(Ordering::Acquire));
        {
            let slot = table.slots[0].lock();
            assert!(slot.pending.as_ref().unwrap().outcome.is_none());
            assert_eq!(request.try_take().unwrap(), None);
        }
        if cancel {
            request.cancel().unwrap();
            assert!(table.slots[0].is_ready(Ordering::Acquire));
            assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Cancelled));
            assert_eq!(account.used().requests, 1);
            drop(publisher);
        } else {
            publisher.complete(17);
            assert!(table.slots[0].is_ready(Ordering::Acquire));
            assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Reply(17)));
        }
        assert!(request.try_take().is_err());
        assert_eq!(account.used().requests, 0);
    }
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn observed_trace_survives_generation_retirement_and_slot_reuse() {
    let account = ResourceAccount::vm(Resources {
        bytes: 1 << 20,
        requests: 1,
        ..Resources::default()
    });
    let config = crate::RequestTraceConfig::default()
        .with_targets(&[7])
        .unwrap();
    let table = ReplyTable::new_with_trace(&account, 1, Some(config)).unwrap();
    table.enable_request_trace();
    let (mut request, publisher) = table
        .start(
            Instant::now() + Duration::from_secs(60),
            &account,
            ValueType::Int,
        )
        .unwrap();
    table.select_request_trace(&request, &[7]);
    publisher.complete(17);
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::Reply(17)));

    let snapshot = table.request_trace_snapshot().unwrap();
    assert_eq!(snapshot.requests.len(), 1);
    let phases = snapshot.requests[0]
        .events
        .iter()
        .map(|event| event.phase)
        .collect::<Vec<_>>();
    assert_eq!(phases, ["admission", "observed"]);

    let (mut reused, publisher) = table
        .start(
            Instant::now() + Duration::from_secs(60),
            &account,
            ValueType::Int,
        )
        .unwrap();
    assert_ne!(reused.generation, request.generation);
    table.select_request_trace(&reused, &[7]);
    publisher.complete(18);
    assert_eq!(reused.try_take().unwrap(), Some(RequestOutcome::Reply(18)));
    let snapshot = table.request_trace_snapshot().unwrap();
    assert_eq!(snapshot.requests.len(), 2);
    assert_eq!(snapshot.requests[0].label, 7);
    assert_eq!(snapshot.requests[0].generation, request.generation);
    assert_eq!(snapshot.requests[0].events.len(), 2);
    assert_eq!(snapshot.requests[1].generation, reused.generation);
    assert_eq!(snapshot.requests[1].events.len(), 2);
}

#[test]
fn unready_result_still_observes_deadline_and_retains_publisher_capacity() {
    let account = ResourceAccount::vm(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let (mut request, publisher) = table
        .start(Instant::now(), &account, ValueType::BytesRef)
        .unwrap();
    assert!(!table.slots[0].is_ready(Ordering::Acquire));
    assert_eq!(request.try_take().unwrap(), Some(RequestOutcome::TimedOut));
    assert_eq!(account.used().requests, 1);
    assert!(
        table
            .start(Instant::now(), &account, ValueType::Int)
            .is_err()
    );
    drop(publisher);
    assert_eq!(account.used().requests, 0);
    drop((request, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn poll_uses_the_caller_clock_for_readiness_and_deadline() {
    let account = ResourceAccount::vm(Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let now = Instant::now();
    {
        let (mut request, publisher) = table
            .start(now + Duration::from_secs(60), &account, ValueType::Int)
            .unwrap();
        // A caller-captured instant before both readiness and deadline: none.
        assert_eq!(request.poll(now).unwrap(), None);
        assert_eq!(request.wait(Duration::ZERO).unwrap(), None);
        publisher.complete(23);
        // Readiness wins regardless of the captured clock, and the result is
        // consumed exactly once; a later poll reports the consumed handle.
        assert_eq!(request.poll(now).unwrap(), Some(RequestOutcome::Reply(23)));
        assert!(request.poll(now).is_err());
        assert_eq!(account.used().requests, 0);
    }

    // A captured instant at or past the deadline takes the timed-out result.
    let due = Instant::now();
    let (mut request, publisher) = table.start(due, &account, ValueType::Int).unwrap();
    assert_eq!(request.poll(due).unwrap(), Some(RequestOutcome::TimedOut));
    // A timed-out slot keeps its admission until the publisher retires.
    assert_eq!(account.used().requests, 1);
    drop(publisher);
    assert_eq!(account.used().requests, 0);
    drop((request, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn readiness_storage_is_admitted_before_allocation_at_each_tier() {
    let required = (std::mem::size_of::<ReplyTable>()
        + 64 * std::mem::size_of::<ReplySlot>()
        + std::mem::size_of::<AlignedWord>()
        + 128usize.max(crate::native_sync::shared_bytes(1, 1))) as u64;
    for restricted in 0..3 {
        let limits = |level| Resources {
            bytes: required - u64::from(level == restricted),
            requests: 1,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits(0));
        let tenant = vm.tenant(limits(1)).unwrap();
        let process = tenant.process(limits(2)).unwrap();
        assert!(ReplyTable::new(&process, 64).is_err());
        assert_eq!(vm.used(), Resources::default());
    }
    let limits = Resources {
        bytes: required,
        requests: 1,
        ..Resources::default()
    };
    let account = ResourceAccount::vm(limits);
    let table = ReplyTable::new(&account, 64).unwrap();
    assert_eq!(account.used().bytes, required);
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn readiness_is_per_slot_and_concurrent_publication_is_consumed_once() {
    let account = ResourceAccount::vm(Resources {
        bytes: 1 << 20,
        requests: 64,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 64).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut requests = Vec::new();
    let mut publishers = Vec::new();
    for index in 0..64 {
        let (request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        assert_eq!(request.slot, index);
        requests.push(request);
        publishers.push(publisher);
    }
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let gate = &gate;
        scope.spawn(move || {
            gate.wait();
            for (index, publisher) in publishers.into_iter().enumerate().rev() {
                publisher.complete(index as i64);
                std::thread::yield_now();
            }
        });
        let guards: Vec<_> = table.slots.iter().map(ReplySlot::lock).collect();
        for request in &mut requests {
            assert_eq!(request.try_take().unwrap(), None);
        }
        drop(guards);
        gate.wait();
        for (index, request) in requests.iter_mut().enumerate() {
            loop {
                assert!(Instant::now() < deadline);
                if let Some(outcome) = request.try_take().unwrap() {
                    assert_eq!(outcome, RequestOutcome::Reply(index as i64));
                    assert!(request.try_take().is_err());
                    break;
                }
                std::thread::yield_now();
            }
        }
    });
    assert_eq!(account.used().requests, 0);
    drop((requests, table));
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn positive_deadline_wait_and_publication_respect_operation_bounds_and_reuse() {
    for complete in [false, true] {
        for late in [false, true] {
            let limits = Resources {
                bytes: 8192,
                requests: 1,
                ..Resources::default()
            };
            let account = ResourceAccount::vm(limits);
            let table = ReplyTable::new(&account, 1).unwrap();
            for _ in 0..16 {
                let deadline = Instant::now() + Duration::from_millis(1);
                let (mut request, publisher) =
                    table.start(deadline, &account, ValueType::Int).unwrap();
                let race = std::sync::Barrier::new(2);
                let released = std::sync::Barrier::new(2);
                let (terminal, before, after, observed) = std::thread::scope(|scope| {
                    let race = &race;
                    let released = &released;
                    let producer = scope.spawn(move || {
                        race.wait();
                        if late {
                            while Instant::now() < deadline {
                                std::thread::yield_now();
                            }
                            released.wait();
                        }
                        let before = Instant::now();
                        if complete {
                            publisher.complete(7);
                        } else {
                            drop(publisher);
                        }
                        (before, Instant::now())
                    });
                    race.wait();
                    let terminal = request.wait(Duration::from_secs(1)).unwrap().unwrap();
                    let observed = Instant::now();
                    if late {
                        assert_eq!(terminal, RequestOutcome::TimedOut);
                        assert_eq!(account.used().requests, 1);
                        let before = account.used();
                        assert!(table.start(deadline, &account, ValueType::Int).is_err());
                        assert_eq!(account.used(), before);
                        released.wait();
                    }
                    let (before, after) = producer.join().unwrap();
                    (terminal, before, after, observed)
                });
                let published = if complete {
                    RequestOutcome::Reply(7)
                } else {
                    RequestOutcome::Failed
                };
                if after < deadline {
                    assert_eq!(terminal, published);
                } else if before >= deadline {
                    assert_eq!(terminal, RequestOutcome::TimedOut);
                } else {
                    assert!(terminal == published || terminal == RequestOutcome::TimedOut);
                }
                if terminal == RequestOutcome::TimedOut {
                    assert!(observed >= deadline);
                }
                assert!(request.try_take().is_err());
                assert!(request.cancel().is_err());
                assert_eq!(account.used().requests, 0);
                let (mut next, publisher) = table
                    .start(
                        Instant::now() + Duration::from_secs(60),
                        &account,
                        ValueType::Int,
                    )
                    .unwrap();
                assert_eq!(next.try_take().unwrap(), None);
                publisher.complete(11);
                assert_eq!(next.try_take().unwrap(), Some(RequestOutcome::Reply(11)));
                assert_eq!(account.used().requests, 0);
            }
            drop(table);
            assert_eq!(account.used(), Resources::default());
        }
    }
}

#[test]
fn positive_deadline_cancel_publication_races_keep_a_legal_first_terminal() {
    let limits = Resources {
        bytes: 8192,
        requests: 1,
        ..Resources::default()
    };
    let account = ResourceAccount::vm(limits);
    let table = ReplyTable::new(&account, 1).unwrap();
    for late in [false, true] {
        for _ in 0..32 {
            let deadline = Instant::now() + Duration::from_millis(1);
            let (mut request, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
            let race = std::sync::Barrier::new(2);
            let (
                terminal,
                published_before,
                published_after,
                cancelled_before,
                cancelled_after,
                observed,
            ) = std::thread::scope(|scope| {
                let race = &race;
                let producer = scope.spawn(move || {
                    race.wait();
                    if late {
                        while Instant::now() < deadline {
                            std::thread::yield_now();
                        }
                    }
                    let before = Instant::now();
                    publisher.complete(7);
                    (before, Instant::now())
                });
                race.wait();
                if late {
                    while Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                }
                let cancelled_before = Instant::now();
                request.cancel().unwrap();
                let cancelled_after = Instant::now();
                let terminal = request.try_take().unwrap().unwrap();
                let observed = Instant::now();
                let (published_before, published_after) = producer.join().unwrap();
                (
                    terminal,
                    published_before,
                    published_after,
                    cancelled_before,
                    cancelled_after,
                    observed,
                )
            });
            match terminal {
                RequestOutcome::Reply(7) => assert!(published_before < deadline),
                RequestOutcome::Cancelled => assert!(cancelled_before < deadline),
                RequestOutcome::TimedOut => assert!(observed >= deadline),
                unexpected => panic!("unexpected terminal: {unexpected:?}"),
            }
            if published_after < deadline && published_after < cancelled_before {
                assert_eq!(terminal, RequestOutcome::Reply(7));
            }
            if cancelled_after < deadline && cancelled_after < published_before {
                assert_eq!(terminal, RequestOutcome::Cancelled);
            }
            if published_before >= deadline && cancelled_before >= deadline {
                assert_eq!(terminal, RequestOutcome::TimedOut);
            }
            assert!(request.try_take().is_err());
            assert!(request.cancel().is_err());
            assert_eq!(account.used().requests, 0);
        }
    }
    drop(table);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn concurrent_result_cancel_publish_and_drop_keep_one_terminal_and_release_each_slot() {
    for expired in [false, true] {
        for complete in [false, true] {
            let limits = Resources {
                bytes: 8192,
                requests: 1,
                ..Resources::default()
            };
            let account = ResourceAccount::vm(limits);
            let table = ReplyTable::new(&account, 1).unwrap();
            for _ in 0..16 {
                let deadline = Instant::now()
                    + if expired {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(60)
                    };
                let (mut request, publisher) =
                    table.start(deadline, &account, ValueType::Int).unwrap();
                let race = std::sync::Barrier::new(2);
                let terminal = std::thread::scope(|scope| {
                    let race = &race;
                    let producer = scope.spawn(move || {
                        race.wait();
                        if complete {
                            publisher.complete(7);
                        } else {
                            drop(publisher);
                        }
                    });
                    race.wait();
                    request.cancel().unwrap();
                    let terminal = request.try_take().unwrap().unwrap();
                    assert!(request.try_take().is_err());
                    assert!(request.cancel().is_err());
                    producer.join().unwrap();
                    terminal
                });
                if expired {
                    assert_eq!(terminal, RequestOutcome::TimedOut);
                } else if complete {
                    assert!(matches!(
                        terminal,
                        RequestOutcome::Cancelled | RequestOutcome::Reply(7)
                    ));
                } else {
                    assert!(matches!(
                        terminal,
                        RequestOutcome::Cancelled | RequestOutcome::Failed
                    ));
                }
                assert_eq!(account.used().requests, 0);
                let (mut next, publisher) = table
                    .start(
                        Instant::now() + Duration::from_secs(60),
                        &account,
                        ValueType::Int,
                    )
                    .unwrap();
                assert_eq!(next.try_take().unwrap(), None);
                publisher.complete(11);
                assert_eq!(next.try_take().unwrap(), Some(RequestOutcome::Reply(11)));
                assert_eq!(account.used().requests, 0);
            }
            drop(table);
            assert_eq!(account.used(), Resources::default());
        }
    }
}

#[test]
fn shared_results_charge_original_process_and_reject_foreign_paths_and_types() {
    let limits = Resources {
        bytes: 1 << 20,
        requests: 4,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let first = tenant.process_accounted(limits).unwrap();
    let second = tenant.process_accounted(limits).unwrap();
    let other_tenant = vm.tenant_accounted(limits).unwrap();
    let foreign = other_tenant.process_accounted(limits).unwrap();
    let table = ReplyTable::new(&tenant, 2).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let baseline = vm.used();
    assert!(table.start(deadline, &foreign, ValueType::Int).is_err());
    assert!(table.start(deadline, &first, ValueType::RequestId).is_err());
    assert_eq!(vm.used(), baseline);
    let (mut one, publisher_one) = table.start(deadline, &first, ValueType::Bool).unwrap();
    let (mut two, publisher_two) = table.start(deadline, &second, ValueType::Int).unwrap();
    assert_eq!(first.used().requests, 1);
    assert_eq!(second.used().requests, 1);
    let full = vm.used();
    assert!(table.start(deadline, &first, ValueType::Unit).is_err());
    assert_eq!(vm.used(), full);
    one.cancel().unwrap();
    assert_eq!(one.try_take().unwrap(), Some(RequestOutcome::Cancelled));
    assert_eq!(first.used().requests, 1);
    assert!(table.start(deadline, &second, ValueType::Unit).is_err());
    drop(publisher_one);
    assert_eq!(first.used().requests, 0);
    publisher_two.complete(7);
    assert_eq!(two.try_take().unwrap(), Some(RequestOutcome::Reply(7)));
    assert_eq!(second.used().requests, 0);
    drop((
        one,
        two,
        table,
        first,
        second,
        foreign,
        tenant,
        other_tenant,
    ));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn shared_results_respect_each_tier_request_admission_without_partial_slots() {
    for level in 0..3 {
        let limits = Resources {
            bytes: 1 << 20,
            requests: 1,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let account = tenant.process_accounted(limits).unwrap();
        let levels = [&vm, &tenant, &account];
        let table = ReplyTable::new(&tenant, 1).unwrap();
        let guard = levels[level]
            .reserve(Resources {
                requests: 1,
                ..Resources::default()
            })
            .unwrap();
        let baseline = levels.map(ResourceAccount::used);
        let deadline = Instant::now() + Duration::from_secs(60);
        assert!(table.start(deadline, &account, ValueType::Int).is_err());
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop(guard);
        let (mut result, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
        publisher.complete(3);
        assert_eq!(result.try_take().unwrap(), Some(RequestOutcome::Reply(3)));
        assert_eq!(account.used().requests, 0);
        drop((result, table, account, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn retired_generation_never_wraps_and_old_publisher_cannot_finish_reused_slot() {
    let limits = Resources {
        bytes: 8192,
        requests: 2,
        ..Resources::default()
    };
    let account = ResourceAccount::vm(limits);
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut first, old) = table.start(deadline, &account, ValueType::Int).unwrap();
    table.finish(old.slot as usize, old.generation, RequestOutcome::Reply(1));
    assert_eq!(first.try_take().unwrap(), Some(RequestOutcome::Reply(1)));
    let (mut second, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
    drop(old);
    assert_eq!(second.try_take().unwrap(), None);
    publisher.complete(2);
    assert_eq!(second.try_take().unwrap(), Some(RequestOutcome::Reply(2)));
    table.slots[0].lock().generation = u32::MAX;
    let (mut last, publisher) = table.start(deadline, &account, ValueType::Int).unwrap();
    publisher.complete(3);
    assert_eq!(last.try_take().unwrap(), Some(RequestOutcome::Reply(3)));
    assert!(table.start(deadline, &account, ValueType::Int).is_err());
    drop((first, second, last, table));
    assert_eq!(account.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn non_scalar_finish_and_abandon_notify_reactor_wake_fd_immediately() {
    let limits = Resources {
        bytes: 16384,
        processes: 4,
        requests: 4,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let table = ReplyTable::new(&tenant, 2).unwrap();
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    table.set_reactor_wake_fd_shard(0, fds[1]);

    // 1. Slow-path `finish` (e.g. non-scalar string/list/record or Failed) wakes pipe.
    let (mut req1, pub1) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::ListRef,
        )
        .unwrap();
    let list_reply = crate::IntListReply::copy(&account, &[10, 20]).unwrap();
    table.complete(
        pub1.slot,
        pub1.generation,
        RequestOutcome::ReplyList(list_reply),
    );
    drop(pub1);
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) },
        1
    );
    table.ack_reactor_wake_shard(0);
    assert!(matches!(
        req1.try_take().unwrap(),
        Some(RequestOutcome::ReplyList(_))
    ));

    // 2. Abandon also wakes reactor pipe immediately.
    let (mut req2, pub2) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::Int,
        )
        .unwrap();
    table.abandon(pub2.slot, pub2.generation);
    drop(pub2);
    assert_eq!(
        unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) },
        1
    );
    table.ack_reactor_wake_shard(0);
    assert_eq!(req2.try_take().unwrap(), Some(RequestOutcome::Failed));

    table.set_reactor_wake_fd_shard(0, -1);
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req1, req2, table, account, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn stale_scalar_completion_cannot_overwrite_reused_slot_value() {
    let account = ResourceAccount::vm(Resources {
        bytes: 8192,
        requests: 2,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);

    // Generation 1 completes and frees slot 0.
    let (mut req1, pub1) = table.start(deadline, &account, ValueType::Int).unwrap();
    let stale_slot = pub1.slot;
    let stale_gen = pub1.generation;
    pub1.complete(111);
    assert_eq!(req1.try_take().unwrap(), Some(RequestOutcome::Reply(111)));

    // Generation 2 reuses slot 0 and publishes its own scalar reply.
    let (mut req2, pub2) = table.start(deadline, &account, ValueType::Int).unwrap();
    assert_eq!(req2.slot, stale_slot as usize);
    assert_ne!(req2.generation, stale_gen);
    pub2.complete(222);

    // A lagging scalar completion for generation 1 arrives before req2 reads
    // `scalar_value`; it must never overwrite generation 2's reply value.
    table.complete(stale_slot, stale_gen, RequestOutcome::Reply(999));
    assert_eq!(req2.try_take().unwrap(), Some(RequestOutcome::Reply(222)));

    drop((req1, req2, table));
    assert_eq!(account.used(), Resources::default());
}
