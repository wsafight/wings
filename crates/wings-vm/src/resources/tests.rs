use super::*;

#[test]
fn status_admission_and_public_diagnostic_share_all_levels_and_dimensions() {
    let limits = |scale| Resources {
        bytes: scale << 20,
        processes: scale,
        messages: scale,
        requests: scale,
    };
    for restricted in 0..3 {
        for dimension in 0..4 {
            let vm = ResourceAccount::vm_accounted(limits(4)).unwrap();
            let tenant = vm.tenant_accounted(limits(3)).unwrap();
            let account = tenant.process_accounted(limits(2)).unwrap();
            let levels = [&account, &tenant, &vm];
            let baseline = levels.map(ResourceAccount::used);
            let target = levels[restricted];
            let available = target.limit().subtract(target.used());
            let mut fill = Resources::default();
            let mut unit = Resources::default();
            match dimension {
                0 => {
                    fill.bytes = available.bytes;
                    unit.bytes = 1;
                }
                1 => {
                    fill.processes = available.processes;
                    unit.processes = 1;
                }
                2 => {
                    fill.messages = available.messages;
                    unit.messages = 1;
                }
                3 => {
                    fill.requests = available.requests;
                    unit.requests = 1;
                }
                _ => unreachable!(),
            }
            let held = target.reserve_status(fill).unwrap();
            let before = levels.map(ResourceAccount::used);
            assert_eq!(account.reserve_status(unit).err(), Some(target.level()));
            assert_eq!(
                account.reserve(unit).err().unwrap(),
                format!("resource_exhausted at {:?} account", target.level())
            );
            assert_eq!(levels.map(ResourceAccount::used), before);
            drop(held);
            assert_eq!(levels.map(ResourceAccount::used), baseline);
            let ticket = account.reserve_status(unit).unwrap();
            assert_eq!(ticket.amount(), unit);
            assert_eq!(
                levels.map(ResourceAccount::used),
                baseline.map(|used| used.checked_add(unit).unwrap())
            );
            drop(ticket);
            assert_eq!(levels.map(ResourceAccount::used), baseline);
        }
    }
    // The packed word caps the bytes field at `BYTES_FIELD_MAX`; a
    // reservation that fills the field exactly must still succeed, and
    // anything beyond it is rejected as exhaustion.
    let vm = ResourceAccount::vm(Resources {
        bytes: u64::MAX,
        ..Resources::default()
    });
    let ticket = vm
        .reserve_status(Resources {
            bytes: BYTES_FIELD_MAX,
            ..Resources::default()
        })
        .unwrap();
    let before = vm.used();
    assert_eq!(
        vm.reserve_status(Resources {
            bytes: 1,
            ..Resources::default()
        })
        .err(),
        Some(ResourceLevel::Vm)
    );
    assert_eq!(vm.used(), before);
    drop(ticket);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn poisoned_gate_recovers_without_losing_admission_or_ticket_cleanup() {
    let limit = Resources {
        bytes: 8,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut ticket = process.reserve(limit).unwrap();
    let gate = vm.node.gate.clone();
    assert!(
        std::thread::spawn(move || {
            let _guard = gate.lock().unwrap();
            panic!("poison internal gate without modifying counters");
        })
        .join()
        .is_err()
    );
    assert_eq!(vm.used(), limit);
    assert!(process.reserve(limit).is_err());
    ticket.transfer(&tenant).unwrap();
    assert_eq!(process.used(), Resources::default());
    assert_eq!(tenant.used(), limit);
    drop(ticket);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn independent_vm_admission_does_not_share_a_gate() {
    let limit = Resources {
        bytes: 8,
        ..Resources::default()
    };
    let first = ResourceAccount::vm(limit);
    let second = ResourceAccount::vm(limit);
    let _guard = first.node.gate.lock().unwrap();
    let ticket = std::thread::spawn(move || second.reserve(limit).unwrap())
        .join()
        .unwrap();
    assert_eq!(ticket.amount(), limit);
    drop(ticket);
}

fn node_bytes() -> u64 {
    arc_inner_bytes::<AccountNode>()
}

fn tenant_node_bytes() -> u64 {
    node_bytes() + SHARD_TABLE_BYTES as u64
}

fn bytes(amount: u64) -> Resources {
    Resources {
        bytes: amount,
        ..Resources::default()
    }
}

#[test]
fn accounted_root_requires_its_bootstrap_budget_and_keeps_it_without_self_reservation() {
    let probe = ResourceAccount::vm_accounted(bytes(4096)).unwrap();
    let bootstrap = probe.used();
    assert_eq!(
        bootstrap.bytes,
        arc_inner_bytes::<AccountNode>()
            + SHARD_TABLE_BYTES as u64
            + arc_inner_bytes::<Mutex<()>>()
            + crate::native_sync::MUTEX_BYTES as u64
    );
    assert!(bootstrap.bytes > node_bytes());
    assert_eq!(bootstrap, bytes(bootstrap.bytes));
    drop(probe);
    for limit in [0, bootstrap.bytes - 1] {
        assert!(ResourceAccount::vm_accounted(bytes(limit)).is_err());
    }
    let vm = ResourceAccount::vm_accounted(bootstrap).unwrap();
    let root = Arc::downgrade(&vm.node);
    let gate = Arc::downgrade(&vm.node.gate);
    let clone = vm.clone();
    assert_eq!(clone.used(), bootstrap);
    assert!(vm.reserve(bytes(1)).is_err());
    assert!(vm.tenant(bytes(0)).is_err());
    assert!(vm.tenant_accounted(bytes(0)).is_err());
    let ticket = vm.reserve(Resources::default()).unwrap();
    drop((vm, clone));
    assert_eq!(
        ResourceAccount {
            node: root.upgrade().unwrap()
        }
        .used(),
        bootstrap
    );
    drop(ticket);
    assert!(root.upgrade().is_none());
    assert!(gate.upgrade().is_none());
}

#[test]
fn accounted_root_forces_legacy_child_paths_to_reserve_parent_metadata() {
    let bootstrap = ResourceAccount::vm_accounted(bytes(4096))
        .unwrap()
        .used()
        .bytes;
    let tenant_cost = tenant_node_bytes();
    let process_cost = node_bytes();
    for explicit in [false, true] {
        for (root_limit, tenant_limit, expected) in [
            (
                bootstrap + tenant_cost + process_cost - 1,
                process_cost,
                "Vm",
            ),
            (
                bootstrap + tenant_cost + process_cost,
                process_cost - 1,
                "Tenant",
            ),
        ] {
            let vm = ResourceAccount::vm_accounted(bytes(root_limit)).unwrap();
            let tenant = if explicit {
                vm.tenant_accounted(bytes(tenant_limit))
            } else {
                vm.tenant(bytes(tenant_limit))
            }
            .unwrap();
            let result = if explicit {
                tenant.process_accounted(bytes(0))
            } else {
                tenant.process(bytes(0))
            };
            assert!(result.err().unwrap().contains(expected));
            assert_eq!(vm.used(), bytes(bootstrap + tenant_cost));
            assert_eq!(tenant.used(), Resources::default());
            assert!(vm.process(bytes(0)).is_err());
            assert!(tenant.tenant(bytes(0)).is_err());
            drop(tenant);
            assert_eq!(vm.used(), bytes(bootstrap));
        }
    }
}

#[test]
fn accounted_root_and_gate_survive_only_until_the_last_cross_thread_child_ticket() {
    let vm = ResourceAccount::vm_accounted(bytes(4096)).unwrap();
    let bootstrap = vm.used().bytes;
    let root = Arc::downgrade(&vm.node);
    let gate = Arc::downgrade(&vm.node.gate);
    let tenant = vm.tenant(bytes(1024)).unwrap();
    let process = tenant.process(bytes(7)).unwrap();
    let ticket = process.reserve(bytes(7)).unwrap();
    let before = bytes(bootstrap + tenant_node_bytes() + node_bytes() + 7);
    assert_eq!(vm.used(), before);
    drop((vm, tenant, process));
    assert_eq!(
        ResourceAccount {
            node: root.upgrade().unwrap()
        }
        .used(),
        before
    );
    std::thread::spawn(move || drop(ticket)).join().unwrap();
    assert!(root.upgrade().is_none());
    assert!(gate.upgrade().is_none());
}

#[test]
fn accounted_root_bootstrap_cannot_be_transferred_or_readmitted_with_business_tickets() {
    let bootstrap = ResourceAccount::vm_accounted(bytes(4096))
        .unwrap()
        .used()
        .bytes;
    let tenant_cost = tenant_node_bytes();
    let cost = node_bytes();
    let vm = ResourceAccount::vm_accounted(bytes(bootstrap + tenant_cost + cost + 7)).unwrap();
    let tenant = vm.tenant(bytes(cost + 7)).unwrap();
    let process = tenant.process(bytes(7)).unwrap();
    let mut ticket = process.reserve(bytes(7)).unwrap();
    assert_eq!(vm.used(), vm.limit());
    ticket.transfer(&vm).unwrap();
    assert_eq!(vm.used(), vm.limit());
    assert_eq!(tenant.used(), bytes(cost));
    assert_eq!(process.used(), Resources::default());
    ticket.transfer(&process).unwrap();
    assert_eq!(vm.used(), vm.limit());
    let other = ResourceAccount::vm_accounted(bytes(4096)).unwrap();
    assert!(ticket.transfer(&other).is_err());
    assert_eq!(other.used(), bytes(bootstrap));
    assert_eq!(vm.used(), vm.limit());
    drop((ticket, process, tenant));
    assert_eq!(vm.used(), bytes(bootstrap));
}

#[test]
fn accounted_nodes_charge_only_the_parent_path_and_last_owner_releases_it() {
    let tenant_cost = tenant_node_bytes();
    let cost = node_bytes();
    let vm = ResourceAccount::vm(bytes(tenant_cost + 2 * cost));
    let tenant = vm.tenant_accounted(bytes(2 * cost)).unwrap();
    assert_eq!(vm.used(), bytes(tenant_cost));
    assert_eq!(tenant.used(), Resources::default());
    let process = tenant.process_accounted(bytes(0)).unwrap();
    assert_eq!(vm.used(), bytes(tenant_cost + cost));
    assert_eq!(tenant.used(), bytes(cost));
    assert_eq!(process.used(), Resources::default());
    let clone = process.clone();
    let ticket = process.reserve(Resources::default()).unwrap();
    drop((process, clone, tenant));
    assert_eq!(vm.used(), bytes(tenant_cost + cost));
    std::thread::spawn(move || drop(ticket)).join().unwrap();
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn accounted_nodes_reject_each_parent_or_ancestor_limit_before_allocation() {
    let tenant_cost = tenant_node_bytes();
    let cost = node_bytes();
    let vm = ResourceAccount::vm(bytes(tenant_cost - 1));
    assert!(vm.tenant_accounted(bytes(u64::MAX)).is_err());
    assert_eq!(vm.used(), Resources::default());
    for (root_limit, tenant_limit, error) in [
        (tenant_cost + cost - 1, cost, "Vm"),
        (tenant_cost + cost, cost - 1, "Tenant"),
    ] {
        let vm = ResourceAccount::vm(bytes(root_limit));
        let tenant = vm.tenant_accounted(bytes(tenant_limit)).unwrap();
        assert!(
            tenant
                .process_accounted(bytes(0))
                .err()
                .unwrap()
                .contains(error)
        );
        assert_eq!(vm.used(), bytes(tenant_cost));
        assert_eq!(tenant.used(), Resources::default());
        drop(tenant);
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn accounted_node_hierarchy_rejection_and_overflow_do_not_change_usage() {
    // Limits saturate at the packed byte field width, so the "unbounded"
    // scenario exercises the widest representable accounting instead.
    let vm = ResourceAccount::vm(bytes(u64::MAX));
    let tenant = vm.tenant_accounted(bytes(u64::MAX)).unwrap();
    let process = tenant.process_accounted(bytes(u64::MAX)).unwrap();
    let baseline = vm.used();
    assert!(vm.process_accounted(bytes(0)).is_err());
    assert!(tenant.tenant_accounted(bytes(0)).is_err());
    assert!(process.tenant_accounted(bytes(0)).is_err());
    assert!(process.process_accounted(bytes(0)).is_err());
    assert_eq!(vm.used(), baseline);
    let held = vm.reserve(bytes(BYTES_FIELD_MAX - baseline.bytes)).unwrap();
    assert!(vm.tenant_accounted(bytes(0)).is_err());
    assert!(tenant.process_accounted(bytes(0)).is_err());
    assert_eq!(vm.used(), bytes(BYTES_FIELD_MAX));
    drop((held, process, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn transferring_last_ticket_to_parent_releases_child_metadata_after_unlocking() {
    let tenant_cost = tenant_node_bytes();
    let cost = node_bytes();
    let vm = ResourceAccount::vm(bytes(tenant_cost + 2 * cost));
    let tenant = vm.tenant_accounted(bytes(2 * cost)).unwrap();
    let process = tenant.process_accounted(bytes(cost)).unwrap();
    let mut ticket = process.reserve(bytes(cost)).unwrap();
    drop(process);
    assert_eq!(vm.used(), bytes(tenant_cost + 2 * cost));
    ticket.transfer(&tenant).unwrap();
    assert_eq!(vm.used(), bytes(tenant_cost + cost));
    assert_eq!(tenant.used(), bytes(cost));
    drop((ticket, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn concurrent_accounted_node_creation_cannot_overrun_shared_metadata_budget() {
    let cost = tenant_node_bytes();
    for accounted in [false, true] {
        let bootstrap = if accounted {
            ResourceAccount::vm_accounted(bytes(4096))
                .unwrap()
                .used()
                .bytes
        } else {
            0
        };
        let vm = if accounted {
            ResourceAccount::vm_accounted(bytes(bootstrap + 4 * cost)).unwrap()
        } else {
            ResourceAccount::vm(bytes(4 * cost))
        };
        let barrier = Arc::new(std::sync::Barrier::new(9));
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let vm = &vm;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        let account = if accounted {
                            vm.tenant(bytes(0))
                        } else {
                            vm.tenant_accounted(bytes(0))
                        };
                        barrier.wait();
                        barrier.wait();
                        account
                    })
                })
                .collect();
            barrier.wait();
            barrier.wait();
            assert_eq!(vm.used(), bytes(bootstrap + 4 * cost));
            barrier.wait();
            let accounts: Vec<_> = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect();
            assert_eq!(accounts.iter().filter(|account| account.is_ok()).count(), 4);
            drop(accounts);
        });
        assert_eq!(vm.used(), bytes(bootstrap));
    }
}

#[test]
fn sharded_credit_batching_reclaims_across_threads_and_reports_exact_usage() {
    let limit = Resources {
        bytes: 64 * 1024,
        processes: 16,
        messages: 100,
        requests: 100,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();

    // Prime shard credits on one thread, then consume exact full limit from
    // another thread so cross-shard drain is exercised.
    let first = process.reserve_envelope(96).unwrap();
    assert_eq!(
        vm.used(),
        Resources {
            bytes: 96,
            messages: 1,
            ..Resources::default()
        }
    );
    let mut held = vec![first];
    let other_process = process.clone();
    let more = std::thread::spawn(move || {
        let mut out = Vec::new();
        for _ in 0..99 {
            out.push(other_process.reserve_envelope(96).unwrap());
        }
        assert!(other_process.reserve_envelope(96).is_err());
        out
    })
    .join()
    .unwrap();
    held.extend(more);
    assert_eq!(
        vm.used(),
        Resources {
            bytes: 9600,
            messages: 100,
            ..Resources::default()
        }
    );
    drop(held);
    assert_eq!(vm.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(process.used(), Resources::default());
}

#[test]
fn counters_hold_far_more_than_the_old_packed_ceilings() {
    // The previous layout stopped at 2,047 requests and 131,071 messages per
    // account (and at 64 GiB of bytes). All three now go well beyond that.
    const REQUESTS: u64 = 100_000;
    const MESSAGES: u64 = 1_000_000;
    let limit = Resources {
        bytes: 1 << 40,
        processes: 10,
        messages: 2 * MESSAGES,
        requests: 2 * REQUESTS,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let held = process
        .reserve(Resources {
            messages: MESSAGES,
            ..Resources::default()
        })
        .unwrap();
    let mut tickets = Vec::new();
    for _ in 0..REQUESTS {
        tickets.push(
            process
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap(),
        );
    }
    let expected = Resources {
        messages: MESSAGES,
        requests: REQUESTS,
        ..Resources::default()
    };
    assert_eq!(
        [&vm, &tenant, &process].map(ResourceAccount::used),
        [expected; 3]
    );
    // Bytes beyond the old 64 GiB ceiling.
    let big = vm.reserve(Resources {
        bytes: 200 << 30,
        ..Resources::default()
    });
    assert!(big.is_ok());
    drop((big, tickets, held));
    assert_eq!(vm.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(process.used(), Resources::default());
}

#[test]
fn request_limits_are_exact_per_level_and_refund_after_rejection() {
    let limit = |requests| Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 100,
        requests,
    };
    let vm = ResourceAccount::vm(limit(10));
    let tenant = vm.tenant(limit(8)).unwrap();
    let process = tenant.process(limit(5)).unwrap();
    let one = Resources {
        requests: 1,
        ..Resources::default()
    };
    let mut held: Vec<_> = (0..5).map(|_| process.reserve(one).unwrap()).collect();
    // The process is full: the refusal names it and changes nothing above it.
    assert_eq!(
        process.reserve_checked(one).err(),
        Some(crate::VmError::ResourceExhausted(ResourceLevel::Process))
    );
    assert_eq!(tenant.used().requests, 5);
    assert_eq!(vm.used().requests, 5);
    // A second process hits the tenant limit (8), then the VM limit (10).
    let sibling = tenant.process(limit(100)).unwrap();
    held.extend((0..3).map(|_| sibling.reserve(one).unwrap()));
    assert_eq!(
        sibling.reserve_checked(one).err(),
        Some(crate::VmError::ResourceExhausted(ResourceLevel::Tenant))
    );
    let other_tenant = vm.tenant(limit(100)).unwrap();
    let remote = other_tenant.process(limit(100)).unwrap();
    held.extend((0..2).map(|_| remote.reserve(one).unwrap()));
    assert_eq!(
        remote.reserve_checked(one).err(),
        Some(crate::VmError::ResourceExhausted(ResourceLevel::Vm))
    );
    assert_eq!(vm.used().requests, 10);
    drop(held);
    for account in [&vm, &tenant, &other_tenant, &process, &sibling, &remote] {
        assert_eq!(account.used(), Resources::default());
    }
}

#[test]
fn request_credits_stay_exact_when_threads_reserve_and_release_concurrently() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 16,
        messages: 1_000_000,
        requests: 100_000,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let one = Resources {
        requests: 1,
        ..Resources::default()
    };
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let process = process.clone();
            scope.spawn(move || {
                for round in 0..2_000 {
                    let batch: Vec<_> = (0..(round % 7 + 1))
                        .map(|_| process.reserve(one).unwrap())
                        .collect();
                    drop(batch);
                }
            });
        }
    });
    // Whatever each shard still caches, `used()` reports the real usage.
    assert_eq!(vm.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(process.used(), Resources::default());
    // And the cached credit never lets a limit be exceeded afterwards.
    let tight = Resources {
        requests: 3,
        ..limit
    };
    let vm = ResourceAccount::vm(tight);
    let tenant = vm.tenant(tight).unwrap();
    let process = tenant.process(limit).unwrap();
    let held: Vec<_> = (0..3).map(|_| process.reserve(one).unwrap()).collect();
    assert!(process.reserve(one).is_err());
    drop(held);
    assert_eq!(vm.used(), Resources::default());
}
