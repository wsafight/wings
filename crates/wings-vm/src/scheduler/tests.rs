use super::*;
use crate::RequestOutcome;
use crate::execution::INVOCATION_OVERHEAD as INVOCATION_BYTES;
use crate::module::ModuleData;
use wings_abi::{ScalarOutput, ValueType};
use wings_artifact::{Handler, Manifest};

fn wait_for_actor_retirement(handle: &SchedulerHandle, pid: SchedulerPid) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(pid).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        handle.snapshot(pid).is_err(),
        "actor was not retired: {pid:?}"
    );
}

#[test]
fn all_admitted_requests_fail_with_terminating_actor() {
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);

    struct ReleaseOnDrop;
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            RELEASE.store(true, Ordering::Release);
        }
    }

    unsafe extern "C" fn gated_failure(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        ENTERED.store(true, Ordering::Release);
        while !RELEASE.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        unsafe {
            (*context).output = ScalarOutput {
                state: 99,
                reply: 99,
            };
        }
        wings_abi::STATUS_DIVISION_BY_ZERO
    }

    const COUNT: usize = 8;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: COUNT as u64,
        requests: COUNT as u64,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: COUNT,
            requests: COUNT,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = crate::tests::module();
    let failure_index = module
        .manifest()
        .handlers
        .iter()
        .position(|handler| handler.name == "FailRequest")
        .unwrap();
    Arc::get_mut(&mut module.inner).unwrap().entries[failure_index] = gated_failure;
    let pid = handle.spawn(&module, limits).unwrap();
    let failure = module.handler("FailRequest").unwrap();
    let get = module.handler("Get").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = handle.snapshot(pid).unwrap();
        if snapshot.owner.is_none() && snapshot.queued == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "actor did not become idle");
        std::thread::yield_now();
    }

    ENTERED.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);
    // If an admission assertion unwinds, release the native worker before
    // scheduler shutdown joins its thread.
    let release_on_drop = ReleaseOnDrop;
    let mut tickets = Vec::with_capacity(COUNT);
    tickets.push(
        handle
            .request(pid, &failure, &[], 32, Duration::from_secs(5))
            .unwrap(),
    );
    let entered_deadline = Instant::now() + Duration::from_secs(5);
    while !ENTERED.load(Ordering::Acquire) {
        assert!(Instant::now() < entered_deadline, "failure did not start");
        std::thread::yield_now();
    }

    // The sole worker is stopped inside the first handler. Admit seven more
    // requests while that FIFO head is in flight, then release the failure.
    for _ in 1..COUNT {
        tickets.push(
            handle
                .request(pid, &get, &[], 32, Duration::from_secs(5))
                .unwrap(),
        );
    }
    let state = handle.shared.lock();
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .queued(),
        COUNT - 1
    );
    drop(state);
    RELEASE.store(true, Ordering::Release);

    for (index, mut ticket) in tickets.into_iter().enumerate() {
        assert_eq!(
            ticket.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed),
            "admitted request {index}"
        );
    }
    wait_for_actor_retirement(&handle, pid);
    let exit = handle.last_exit().expect("failure exit snapshot");
    assert_eq!(exit.pid, pid);
    assert_eq!(exit.handler(), "FailRequest");
    drop((
        release_on_drop,
        failure,
        get,
        handle,
        scheduler,
        tenant,
        module,
    ));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn rejected_native_worker_stacks_join_and_restore_all_startup_reservations() {
    fn reject(maximum: usize) -> Result<(), &'static str> {
        assert_eq!(maximum, THREAD_STACK + 65536);
        assert!(
            std::thread::current()
                .name()
                .unwrap()
                .starts_with("wings-worker-")
        );
        Err("injected native worker stack rejection")
    }
    for workers in [1, 2] {
        let limits = Resources {
            bytes: 32 << 20,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm_accounted(limits).unwrap();
        let bootstrap = vm.used();
        let tenant = vm.tenant_accounted(limits).unwrap();
        let baseline = vm.used();
        let config = SchedulerConfig {
            workers,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        };
        assert_eq!(
            Scheduler::new_with_stack_check(&tenant, config, reject)
                .err()
                .as_deref(),
            Some("injected native worker stack rejection")
        );
        assert_eq!(vm.used(), baseline);
        let scheduler = Scheduler::new(&tenant, config).unwrap();
        drop(scheduler);
        assert_eq!(vm.used(), baseline);
        drop(tenant);
        assert_eq!(vm.used(), bootstrap);
    }
}

#[test]
fn one_rejected_native_worker_joins_siblings_and_releases_timer_and_pool_startup() {
    fn reject_second(maximum: usize) -> Result<(), &'static str> {
        if std::thread::current().name() == Some("wings-worker-1") {
            Err("injected second worker stack rejection")
        } else {
            crate::native_stack::check_current(maximum)
        }
    }
    let limits = Resources {
        bytes: 32 << 20,
        ..Resources::default()
    };
    let vm = ResourceAccount::vm_accounted(limits).unwrap();
    let bootstrap = vm.used();
    let tenant = vm.tenant_accounted(limits).unwrap();
    let baseline = vm.used();
    let config = SchedulerConfig {
        workers: 2,
        capacity: 1,
        requests: 1,
        ..SchedulerConfig::default()
    };
    assert_eq!(
        Scheduler::new_with_stack_check(&tenant, config, reject_second)
            .err()
            .as_deref(),
        Some("injected second worker stack rejection")
    );
    assert_eq!(vm.used(), baseline);
    drop(tenant);
    assert_eq!(vm.used(), bootstrap);
}

#[test]
fn actor_control_charge_survives_stop_until_token_and_parked_fiber_release() {
    for workers in [1, 2] {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 2,
            messages: 2,
            requests: 2,
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers,
                capacity: 1,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module();
        let pid = handle.spawn(&module, limits).unwrap();
        let mut request = handle
            .request(
                pid,
                &module.handler("Read").unwrap(),
                &[],
                64,
                Duration::from_secs(5),
            )
            .unwrap();
        let outcome = request.wait(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Some(RequestOutcome::Reply(0))));
        drop(request);
        let (account, token) = {
            let state = handle.shared.lock();
            let actor = state.actor(handle.shared.identity, pid).unwrap();
            (
                actor.account().clone(),
                actor.mailbox.inner.cancellation.clone(),
            )
        };
        handle.stop(pid).unwrap();
        assert_eq!(
            account.used().bytes,
            crate::control_flag::ControlFlag::BYTES
        );
        assert_eq!(account.used().processes, 0);
        token.cancel();
        drop(token);
        let deadline = Instant::now() + Duration::from_secs(5);
        while account.used() != Resources::default() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(account.used(), Resources::default());
        drop((account, handle, scheduler, tenant, module));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn reference_completion_is_delivered_without_waiting_or_discarded_with_its_owner() {
    for reply_type in [
        ValueType::ListRef,
        ValueType::BytesRef,
        ValueType::StringRef,
    ] {
        for workers in [1, 2] {
            for owner_exits in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let vm = ResourceAccount::vm(limits);
                let tenant = vm.tenant_accounted(limits).unwrap();
                let scheduler = Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers,
                        capacity: 2,
                        requests: 2,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let mut module = module();
                let data = Arc::get_mut(&mut module.inner).unwrap();
                data.manifest.handlers[0].parameters[2].1 = reply_type;
                data.entries[0] = if reply_type == ValueType::ListRef {
                    crate::tests::list_completion
                } else if reply_type == ValueType::StringRef {
                    crate::tests::string_completion
                } else {
                    crate::tests::bytes_completion
                };
                data.manifest.validate().unwrap();
                let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
                let target = handle.spawn_with_heap(&module, limits, 4).unwrap();
                let mut state = handle.shared.lock();
                let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
                let account = actor.account().clone();
                let message = envelope(
                    actor,
                    &module.handler("Drop").unwrap(),
                    &[],
                    128,
                    ListPayload::default(),
                    BytePayload::default(),
                    false,
                    Reply::NONE,
                )
                .unwrap();
                actor.mailbox.push(message).unwrap();
                let target_account = state
                    .actor(handle.shared.identity, target)
                    .unwrap()
                    .account()
                    .clone();
                let target_baseline = target_account.used();
                let retained = if reply_type == ValueType::ListRef {
                    RequestOutcome::ReplyList(
                        crate::IntListReply::copy(&target_account, &[i64::MIN, i64::MAX]).unwrap(),
                    )
                } else if reply_type == ValueType::StringRef {
                    RequestOutcome::ReplyString(crate::tests::copied_string_reply(
                        &target_account,
                        "中😀",
                    ))
                } else {
                    let mut payload = BytePayload::new(&target_account, 1, 2).unwrap();
                    payload.data.extend_from_slice(&[0, 255]);
                    RequestOutcome::ReplyBytes(
                        crate::BytesReply::from_payload(&target_account, payload).unwrap(),
                    )
                };
                state.requests.test_with_slot_mut(0, |slot| {
                    slot.pending = Some(Pending {
                        owner,
                        target,
                        capability: 17,
                        deadline: Instant::now() + Duration::from_secs(60),
                        outcome: Some(retained.clone()),
                        publisher: false,
                        delivering: false,
                        owner_retired: false,
                        completion: Some(Completion {
                            owner_account: account.clone(),
                            handler: module.handler("Done").unwrap(),
                            max_steps: 128,
                            charge: account
                                .reserve(Resources {
                                    messages: 1,
                                    bytes: std::mem::size_of::<Envelope>() as u64,
                                    ..Resources::default()
                                })
                                .unwrap(),
                        }),
                        created_ns: 0,
                        _charge: account
                            .reserve(Resources {
                                requests: 1,
                                ..Resources::default()
                            })
                            .unwrap(),
                    });
                });
                // The completion's charge was reserved with the request, so it is
                // delivered at once, queued behind the message already waiting.
                state.maintain(handle.shared.identity);
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                if owner_exits {
                    drop(state.retire(handle.shared.identity, owner));
                } else {
                    drop(
                        state
                            .actor_mut(handle.shared.identity, owner)
                            .unwrap()
                            .mailbox
                            .pop(),
                    );
                    let message = state
                        .actor_mut(handle.shared.identity, owner)
                        .unwrap()
                        .mailbox
                        .pop();
                    assert_eq!(
                        message.arguments()[..3],
                        [
                            17,
                            0,
                            ListPayload::encode(
                                0,
                                if reply_type == ValueType::StringRef {
                                    7
                                } else {
                                    2
                                }
                            )
                        ]
                    );
                    let lists = message.lists();
                    let bytes = message.bytes();
                    if reply_type == ValueType::ListRef {
                        assert!(lists.valid(&message.arguments()[..3], 4));
                        assert_eq!(lists.values[..2], [i64::MIN, i64::MAX]);
                    } else if reply_type == ValueType::StringRef {
                        assert!(bytes.valid(&message.arguments()[..3], 4));
                        assert_eq!(bytes.string_mask, 4);
                        assert_eq!(bytes.as_slice(), "中😀".as_bytes());
                    } else {
                        assert!(bytes.valid(&message.arguments()[..3], 4));
                        assert_eq!(bytes.as_slice(), [0, 255]);
                        assert!(bytes.data.is_empty());
                    }
                    state.remove_ready(owner.slot as usize);
                }
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                assert!(target_account.used().bytes > target_baseline.bytes);
                drop(retained);
                assert_eq!(target_account.used(), target_baseline);
                drop(state);
                drop((scheduler, handle, target_account, account, tenant));
                assert_eq!(vm.used(), Resources::default());
            }
        }
    }
}

unsafe extern "C" fn entry(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    wings_abi::STATUS_OK
}

pub(super) fn module() -> ScalarModule {
    let manifest = Manifest {
        records: Vec::new(),
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "SchedulerInvariant".into(),
        state: ValueType::Int,
        handlers: vec![
            Handler {
                name: "Done".into(),
                parameters: vec![
                    ("id".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::Int),
                ],
                reply: None,
                source_parameters: None,
                completion: None,
            },
            Handler {
                name: "Store".into(),
                parameters: vec![
                    ("record".into(), ValueType::Int),
                    ("list".into(), ValueType::ListRef),
                ],
                reply: None,
                source_parameters: None,
                completion: None,
            },
            Handler {
                name: "Drop".into(),
                parameters: vec![],
                reply: None,
                source_parameters: None,
                completion: None,
            },
            Handler {
                name: "Read".into(),
                parameters: vec![],
                reply: Some(ValueType::Int),
                source_parameters: None,
                completion: None,
            },
        ],
        uses_heap: true,
    };
    ScalarModule {
        inner: Arc::new(ModuleData {
            manifest,
            initializer: entry,
            entries: vec![entry as wings_abi::ScalarEntry; 4].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

unsafe extern "C" fn invalid_scalar_reply(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe {
        (*context).output = ScalarOutput {
            state: 77,
            reply: 2,
        };
    }
    wings_abi::STATUS_OK
}

unsafe extern "C" fn scalar_completion(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    unsafe {
        (*context).output = ScalarOutput {
            state: *arguments.add(1) * 100 + *arguments.add(2),
            reply: 0,
        };
    }
    wings_abi::STATUS_OK
}

#[test]
fn copy_request_protocol_checks_callback_before_publication_and_preserves_failed_state() {
    for workers in [1, 2] {
        for reply in [
            ValueType::Int,
            ValueType::Bool,
            ValueType::Unit,
            ValueType::Pid,
            ValueType::ListRef,
            ValueType::BytesRef,
            ValueType::StringRef,
        ] {
            for callback in [
                ValueType::Int,
                ValueType::Bool,
                ValueType::Unit,
                ValueType::Pid,
                ValueType::ListRef,
                ValueType::BytesRef,
                ValueType::StringRef,
            ] {
                for corrupt in [false, true] {
                    if corrupt
                        && (matches!(reply, ValueType::Int | ValueType::Pid) || callback != reply)
                    {
                        continue;
                    }
                    let limits = Resources {
                        bytes: 32 << 20,
                        processes: 2,
                        messages: 4,
                        requests: 2,
                    };
                    let vm = ResourceAccount::vm(limits);
                    let tenant = vm.tenant_accounted(limits).unwrap();
                    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
                    let scheduler = Scheduler::new(
                        &tenant,
                        SchedulerConfig {
                            workers,
                            capacity: 2,
                            requests: 2,
                            ..SchedulerConfig::default()
                        },
                    )
                    .unwrap();
                    let handle = scheduler.handle();
                    let mut module = module();
                    let data = Arc::get_mut(&mut module.inner).unwrap();
                    data.manifest.handlers[0].parameters[2].1 = callback;
                    data.manifest.handlers[3].reply = Some(reply);
                    data.entries[0] = if callback == ValueType::ListRef {
                        crate::tests::list_completion
                    } else if callback == ValueType::StringRef {
                        crate::tests::string_completion
                    } else if callback == ValueType::BytesRef {
                        crate::tests::bytes_completion
                    } else {
                        scalar_completion
                    };
                    if corrupt {
                        data.entries[3] = invalid_scalar_reply;
                    } else if reply == ValueType::ListRef {
                        data.entries[3] = crate::tests::list_reply;
                    } else if reply == ValueType::StringRef {
                        data.entries[3] = crate::tests::string_reply;
                    } else if reply == ValueType::BytesRef {
                        data.entries[3] = crate::tests::bytes_reply;
                    }
                    data.manifest.validate().unwrap();
                    let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
                    let target = handle.spawn_with_heap(&module, limits, 4).unwrap();
                    let target_capability = handle
                        .shared
                        .lock()
                        .actor(handle.shared.identity, target)
                        .unwrap()
                        .capability();
                    let baseline = vm.used();
                    let effect = crate::execution::ProcessEffect {
                        operation: wings_abi::EFFECT_REQUEST,
                        target: target_capability,
                        handler: 3,
                        arguments: MessageArguments::default(),
                        callback: 0,
                        timeout_ms: 60000,
                        lists: ListPayload::default(),
                        bytes: BytePayload::default(),
                    };
                    let result = handle.shared.effect(owner, effect, 128, &pool);
                    if callback != reply {
                        assert_eq!(result, (wings_abi::STATUS_REQUEST_REJECTED, 0));
                        assert_eq!(vm.used(), baseline);
                        assert_eq!(handle.snapshot(owner).unwrap().queued, 0);
                        assert_eq!(handle.snapshot(target).unwrap().queued, 0);
                    } else {
                        assert_eq!(result.0, wings_abi::STATUS_OK);
                        assert!(result.1 > 0);
                        let end = Instant::now() + Duration::from_secs(3);
                        loop {
                            let state = handle.shared.lock();
                            let actor = state.actor(handle.shared.identity, owner).unwrap();
                            let exec = actor.mailbox.exec_lock();
                            if state.requests.test_all_empty()
                                && exec.owner().is_none()
                                && actor.mailbox.queued() == 0
                            {
                                assert_eq!(
                                    exec.committed_state,
                                    Some(if corrupt { 300 } else { 0 })
                                );
                                break;
                            }
                            drop(exec);
                            assert!(Instant::now() < end, "scalar completion deadline");
                            drop(state);
                            std::thread::yield_now();
                        }
                        if corrupt {
                            let exit = handle.last_exit().unwrap();
                            assert_eq!(exit.pid, target);
                            assert_eq!(exit.committed_state, Some(0));
                            assert_eq!(
                                exit.reason,
                                SchedulerExitReason::Managed(
                                    if matches!(
                                        reply,
                                        ValueType::ListRef
                                            | ValueType::BytesRef
                                            | ValueType::StringRef
                                    ) {
                                        ExecutionFault::InvalidRoot
                                    } else {
                                        ExecutionFault::InvalidOutput
                                    }
                                )
                            );
                        }
                    }
                    drop((scheduler, handle, pool, tenant));
                    assert_eq!(vm.used(), Resources::default());
                }
            }
        }
    }
}

#[test]
fn typed_host_preparation_cannot_publish_to_stopped_reused_or_closed_targets() {
    for workers in [1, 2] {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 2,
            messages: 4,
            requests: 2,
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers,
                capacity: 1,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let mut module = module();
        Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters =
            vec![("value".into(), ValueType::BytesRef)];
        Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[3].parameters =
            vec![("value".into(), ValueType::BytesRef)];
        let store = module.handler("Store").unwrap();
        let pid = handle
            .spawn_with_heap(
                &module,
                Resources {
                    bytes: 8 << 20,
                    // One queued blocker fills the quota.
                    messages: 1,
                    ..limits
                },
                4,
            )
            .unwrap();
        let baseline = vm.used();
        assert!(
            handle
                .send_values(pid, &store, &[MessageValue::Int(0)], 32)
                .is_err()
        );
        assert!(
            handle
                .request_values(
                    pid,
                    &store,
                    &[MessageValue::Bytes(&[1; 8])],
                    32,
                    Duration::from_secs(60)
                )
                .is_err()
        );
        assert_eq!(vm.used(), baseline);
        let account = handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .clone();
        let (request, publisher) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(60),
                &account,
                ValueType::Int,
            )
            .unwrap();
        let full = vm.used();
        assert_eq!(
            handle
                .request_values(
                    pid,
                    &module.handler("Read").unwrap(),
                    &[MessageValue::Bytes(&[17; 8])],
                    32,
                    Duration::from_secs(60)
                )
                .err()
                .unwrap(),
            crate::VmError::RequestTableFull.as_str()
        );
        assert_eq!(vm.used(), full);
        drop((request, publisher));
        assert_eq!(vm.used(), baseline);
        let fill = account
            .reserve(Resources {
                bytes: account.limit().bytes - account.used().bytes - 8,
                ..Resources::default()
            })
            .unwrap();
        let filled = vm.used();
        assert!(
            handle
                .send_values(pid, &store, &[MessageValue::Bytes(&[17; 8])], 32)
                .is_err()
        );
        assert_eq!(vm.used(), filled);
        drop((fill, account));
        // Preparing a host message copies its payload; the message quota is
        // taken when it is published.
        let prepared = handle
            .host_message(pid, &store, &[MessageValue::Bytes(&[17; 8])], false)
            .unwrap();
        {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            let blocker = envelope(
                actor,
                &module.handler("Drop").unwrap(),
                &[],
                32,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(blocker).unwrap();
        }
        let blocked = vm.used();
        assert_eq!(
            handle
                .publish_values(pid, &store, prepared, 32, None)
                .err()
                .unwrap(),
            crate::VmError::ResourceExhausted(crate::ResourceLevel::Process).as_str()
        );
        assert_eq!(vm.used().bytes + 8, blocked.bytes);
        {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            drop(actor.mailbox.pop());
        }
        assert_eq!(vm.used(), baseline);
        let mut source = [17; 4096];
        let prepared = handle
            .host_message(pid, &store, &[MessageValue::Bytes(&source)], false)
            .unwrap();
        let account = handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .clone();
        source.fill(99);
        assert_eq!(prepared.bytes.data, [17; 4096]);
        handle.stop(pid).unwrap();
        assert_eq!(
            account.used(),
            Resources {
                bytes: 4096,
                ..Resources::default()
            }
        );
        let replacement = handle.spawn_with_heap(&module, limits, 4).unwrap();
        assert_ne!(replacement, pid);
        let before = vm.used();
        assert!(
            handle
                .publish_values(pid, &store, prepared, 32, None)
                .is_err()
        );
        assert_eq!(vm.used().bytes + 4096, before.bytes);
        assert_eq!(account.used(), Resources::default());
        assert_eq!(handle.snapshot(replacement).unwrap().queued, 0);
        let prepared = handle
            .host_message(replacement, &store, &[MessageValue::Bytes(&source)], false)
            .unwrap();
        drop(scheduler);
        assert!(
            handle
                .publish_values(replacement, &store, prepared, 32, None)
                .is_err()
        );
        drop((account, handle, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[test]
fn ready_publication_after_an_empty_claim_prevents_parking_without_removing_retry_backoff() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 4,
        requests: 2,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, limits).unwrap();
    let handler = module.handler("Drop").unwrap();
    let mut state = handle.shared.lock();
    let original_queues =
        std::mem::replace(&mut state.run_queues, ready::RunQueues::new(2).unwrap());
    assert!(state.pop_ready(0).is_none());
    assert!(state.should_park(0, false, false));
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    let message = envelope(
        actor,
        &handler,
        &[],
        32,
        ListPayload::default(),
        BytePayload::default(),
        false,
        Reply::NONE,
    )
    .unwrap();
    actor.mailbox.push(message).unwrap();
    state.enqueue(pid);
    assert!(!state.should_park(0, false, false));
    assert!(state.should_park(1, false, false));
    assert!(state.should_park(0, false, true));
    assert!(!state.should_park(0, true, true));
    assert!(!state.should_park(1, true, false));
    assert_eq!(state.pop_ready(0), Some(pid.slot as usize));
    assert!(state.pop_ready(0).is_none());
    assert!(state.should_park(0, false, false));
    state.run_queues = original_queues;
    state.enqueue(pid);
    drop(state);
    drop((scheduler, handle, handler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn large_mailboxes_preserve_fifo_wraparound_and_reserved_starting_position() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    for capacity in [100, 256] {
        // The message quota is the mailbox bound: it admits exactly `capacity`
        // outstanding envelopes.
        let pid = handle
            .spawn(
                &module,
                Resources {
                    messages: capacity as u64,
                    ..limits
                },
            )
            .unwrap();
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        for sequence in 1..=capacity {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        let first = actor.mailbox.pop_for_claim();
        // A claimed message keeps its quota charge until its handler finishes,
        // so the process still counts as full while it is in flight.
        let baseline_full = actor.account().used();
        assert!(
            envelope(
                actor,
                &handler,
                &[],
                1000,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE
            )
            .is_err()
        );
        assert_eq!(actor.account().used(), baseline_full);
        actor.mailbox.restore(first);
        for sequence in 1..=capacity / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        let extra = envelope(
            actor,
            &handler,
            &[],
            999,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        actor.mailbox.push(extra).unwrap();
        // Popping half the messages refunded half the quota; the refill below
        // uses all of it, so one more envelope is refused.
        for sequence in capacity + 1..capacity + capacity / 2 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        assert!(
            envelope(
                actor,
                &handler,
                &[],
                capacity as u64 + capacity as u64 / 2,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE
            )
            .is_err()
        );
        for sequence in capacity / 2 + 1..=capacity {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        assert_eq!(actor.mailbox.pop().max_steps, 999);
        for sequence in capacity + 1..capacity + capacity / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        assert_eq!(actor.mailbox.queued(), 0);
        // Any remaining dynamic chunk beyond the pre-paid first chunk (at most
        // one cached spare chunk while active) matches `growth_charged_bytes`.
        let mut expected = baseline;
        expected.bytes += actor.mailbox.inner.growth_charged_bytes();
        assert_eq!(actor.account().used(), expected);
        drop(state);
        handle.stop(pid).unwrap();
    }
    drop((scheduler, handle, module, handler, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn running_workers_keep_delivered_timeout_ticket_while_target_cannot_start() {
    for workers in [1, 2] {
        for cancel in [false, true] {
            for stop_target in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let vm = ResourceAccount::vm(limits);
                let tenant = vm.tenant_accounted(limits).unwrap();
                let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
                let scheduler = Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers,
                        capacity: 2,
                        requests: 1,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let module = module();
                let process_limit = Resources {
                    bytes: 8 << 20,
                    ..limits
                };
                let owner = handle.spawn(&module, process_limit).unwrap();
                let target = handle.spawn(&module, process_limit).unwrap();
                let (account, target_capability) = {
                    let state = handle.shared.lock();
                    let actor = state.actor(handle.shared.identity, target).unwrap();
                    (actor.account().clone(), actor.capability())
                };
                let guard = account
                    .reserve(Resources {
                        bytes: account.limit().bytes
                            - account.used().bytes
                            - std::mem::size_of::<Envelope>() as u64,
                        ..Resources::default()
                    })
                    .unwrap();
                let effect = || crate::execution::ProcessEffect {
                    operation: wings_abi::EFFECT_REQUEST,
                    target: target_capability,
                    handler: 3,
                    arguments: MessageArguments::default(),
                    callback: 0,
                    timeout_ms: if cancel { 60000 } else { 0 },
                    lists: ListPayload::default(),
                    bytes: BytePayload::default(),
                };
                let (status, capability) = handle.shared.effect(owner, effect(), 32, &pool);
                assert_eq!(status, wings_abi::STATUS_OK);
                if cancel {
                    handle.shared.lock().cancel(owner, capability).unwrap();
                    handle.shared.run_queues.changed.notify_all();
                }
                let (req_slot, _) =
                    wings_abi::decode_request_capability(handle.shared.identity, capability)
                        .unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let mut state = handle.shared.lock();
                    if state
                        .requests
                        .test_with_slot(req_slot, |slot| slot.pending.is_none())
                    {
                        assert!(state.cancel(owner, capability).is_err());
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "early completion was not delivered and retired"
                    );
                    drop(state);
                    std::thread::yield_now();
                }
                assert_eq!(vm.used().requests, 0);
                handle.stop(owner).unwrap();
                assert_eq!(vm.used().requests, 0);
                if stop_target {
                    handle.stop(target).unwrap();
                }
                drop(guard);
                let deadline = Instant::now() + Duration::from_secs(3);
                while vm.used().requests != 0 {
                    assert!(
                        Instant::now() < deadline,
                        "target publisher was not retired"
                    );
                    std::thread::yield_now();
                }
                drop((scheduler, handle, pool, account, tenant));
                assert_eq!(vm.used(), Resources::default());
            }
        }
    }
}

#[test]
fn requester_exit_and_completion_delivery_retain_target_ticket_until_publication_ends() {
    for workers in [1, 2] {
        for deliver in [false, true] {
            for self_request in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let vm = ResourceAccount::vm(limits);
                let tenant = vm.tenant_accounted(limits).unwrap();
                let scheduler = Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers,
                        capacity: 2,
                        requests: 1,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let module = module();
                let owner = handle.spawn(&module, limits).unwrap();
                let target = if self_request {
                    owner
                } else {
                    handle.spawn(&module, limits).unwrap()
                };
                let mut state = handle.shared.lock();
                let account = state
                    .actor(handle.shared.identity, owner)
                    .unwrap()
                    .account()
                    .clone();
                let request_charge = account
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap();
                let completion_charge = account
                    .reserve(Resources {
                        messages: 1,
                        bytes: std::mem::size_of::<Envelope>() as u64,
                        ..Resources::default()
                    })
                    .unwrap();
                let key = RequestKey {
                    slot: 0,
                    generation: 1,
                };
                state.requests.test_with_slot_mut(0, |slot| {
                    slot.pending = Some(Pending {
                        owner,
                        target,
                        capability: 19,
                        deadline: Instant::now(),
                        outcome: None,
                        publisher: true,
                        delivering: false,
                        owner_retired: false,
                        completion: Some(Completion {
                            owner_account: account.clone(),
                            handler: module.handler("Done").unwrap(),
                            max_steps: 32,
                            charge: completion_charge,
                        }),
                        created_ns: 0,
                        _charge: request_charge,
                    });
                });
                if deliver {
                    state.maintain(handle.shared.identity);
                    assert_eq!(account.used().requests, 0);
                    assert!(
                        state
                            .requests
                            .test_with_slot(0, |slot| slot.pending.is_none())
                    );
                    assert!(state.cancel(owner, 19).is_err());
                    let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
                    let message = actor.mailbox.pop();
                    assert_eq!(&message.arguments()[..3], &[19, 1, 0]);
                    drop(message);
                }
                drop(state);
                handle.stop(owner).unwrap();
                if !self_request {
                    handle.stop(target).unwrap();
                }
                wait_for_actor_retirement(&handle, owner);
                if !self_request {
                    wait_for_actor_retirement(&handle, target);
                }
                let mut state = handle.shared.lock();
                assert_eq!(account.used().messages, 0);
                assert!(state.actor(handle.shared.identity, owner).is_err());
                assert_eq!(account.used().requests, 0);
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 2);
                state.finish(key, RequestOutcome::Reply(99));
                assert_eq!(account.used().requests, 0);
                drop((state, account));
                drop((scheduler, handle, tenant));
                assert_eq!(vm.used(), Resources::default());
            }
        }
    }
}

#[test]
fn completion_delivery_never_waits_for_mailbox_space_and_late_reply_cannot_reuse_exhausted_generation()
 {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, limits).unwrap();
    let mut state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    let charge = actor
        .account()
        .reserve(Resources {
            requests: 1,
            ..Resources::default()
        })
        .unwrap();
    let completion = actor
        .account()
        .reserve(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Envelope>() as u64,
            ..Resources::default()
        })
        .unwrap();
    let message = envelope(
        actor,
        &module.handler("Drop").unwrap(),
        &[],
        32,
        ListPayload::default(),
        BytePayload::default(),
        false,
        Reply::NONE,
    )
    .unwrap();
    state
        .actor_mut(handle.shared.identity, pid)
        .unwrap()
        .mailbox
        .push(message)
        .unwrap();
    let owner_account = state
        .actor(handle.shared.identity, pid)
        .unwrap()
        .account()
        .clone();
    let key = RequestKey {
        slot: 0,
        generation: u64::MAX,
    };
    state.requests.test_with_slot_mut(0, |slot| {
        slot.generation = u64::MAX;
        slot.pending = Some(Pending {
            owner: pid,
            target: pid,
            capability: 17,
            deadline: Instant::now() + Duration::from_secs(10),
            outcome: Some(RequestOutcome::Cancelled),
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(Completion {
                owner_account,
                handler: module.handler("Done").unwrap(),
                max_steps: 32,
                charge: completion,
            }),
            created_ns: 0,
            _charge: charge,
        });
    });
    // The completion's message charge was reserved when the request was made,
    // so delivery never waits for mailbox space: it queues behind the message
    // already waiting.
    state.maintain(handle.shared.identity);
    assert!(
        state
            .requests
            .test_with_slot(0, |slot| slot.pending.is_none())
    );
    assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 0);
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .used()
            .requests,
        0
    );
    assert!(state.cancel(pid, 17).is_err());
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    drop(actor.mailbox.pop());
    let completion = actor.mailbox.pop();
    assert_eq!(completion.arguments(), &[17, 2, 0]);
    drop(completion);
    assert_eq!(actor.account().used().messages, 0);
    state.finish(key, RequestOutcome::Reply(99));
    assert!(
        state
            .requests
            .test_with_slot(0, |slot| slot.pending.is_none())
    );
    assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 0);
    state.finish(key, RequestOutcome::Reply(100));
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .used()
            .requests,
        0
    );
    state.slots[pid.slot as usize].generation = u32::MAX;
    let last = state.pid(handle.shared.identity, pid.slot as usize);
    let retired = state.retire(handle.shared.identity, last).unwrap();
    assert_eq!(state.slots[pid.slot as usize].generation, 0);
    drop((state, retired));
    assert!(handle.spawn(&module, limits).is_err());
    drop((scheduler, handle, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn ready_queues_preserve_fifo_uniqueness_removal_and_generation_reuse() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 16,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 6,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pids: Vec<_> = (0..6)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let mut state = handle.shared.lock();
    let original_queues =
        std::mem::replace(&mut state.run_queues, ready::RunQueues::new(2).unwrap());
    for pid in &pids {
        let message = envelope(
            state.actor(handle.shared.identity, *pid).unwrap(),
            &module.handler("Drop").unwrap(),
            &[],
            32,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        state
            .actor_mut(handle.shared.identity, *pid)
            .unwrap()
            .mailbox
            .push(message)
            .unwrap();
        state.enqueue(*pid);
        state.enqueue(*pid);
    }
    state.remove_ready(2);
    assert_eq!(state.pop_ready(0), Some(0));
    assert_eq!(state.pop_ready(0), Some(4));
    assert_eq!(state.pop_ready(0), None);
    state.remove_ready(5);
    state.remove_ready(1);
    assert_eq!(state.pop_ready(1), Some(3));
    assert_eq!(state.pop_ready(1), None);
    state.enqueue(pids[2]);
    state.enqueue(pids[4]);
    let retired = state.retire(handle.shared.identity, pids[2]).unwrap();
    assert_eq!(state.pop_ready(0), Some(4));
    assert_eq!(state.pop_ready(0), None);
    assert_eq!(state.reserve_slot().unwrap(), 2);
    let replacement = state.pid(handle.shared.identity, 2);
    assert_ne!(replacement, pids[2]);
    retired.mailbox.exec_lock().retired = false;
    state.slots[2].actor = Some(retired);
    state.slots[2].creating = false;
    state.enqueue(pids[2]);
    assert_eq!(state.pop_ready(0), None);
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), Some(2));
    assert_eq!(state.pop_ready(0), None);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        actor.mailbox.exec_lock().set_owner(Some(0));
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), None);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        let mut exec = actor.mailbox.exec_lock();
        exec.set_owner(None);
        exec.set_last_worker(Some(0));
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), Some(2));
    state.run_queues.set_active(0, 1);
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(1), Some(2));
    state.run_queues.set_active(0, 0);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        actor.stopping = true;
        actor.mailbox.mark_stopping();
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(1), None);
    state.run_queues = original_queues;
    drop(state);
    drop((scheduler, handle, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn cold_stack_process_denial_preserves_fifo_until_quota_is_released() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 16,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 4,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    // Two queued messages fill the process message quota.
    let blocked = handle
        .spawn(
            &module,
            Resources {
                bytes: 8 << 20,
                messages: 2,
                ..limits
            },
        )
        .unwrap();
    let healthy = handle.spawn(&module, limits).unwrap();
    let account = handle
        .shared
        .lock()
        .actor(handle.shared.identity, blocked)
        .unwrap()
        .account()
        .clone();
    let guard = account
        .reserve(Resources {
            bytes: account.limit().bytes
                - account.used().bytes
                - (2 * std::mem::size_of::<Envelope>()) as u64
                - INVOCATION_BYTES,
            ..Resources::default()
        })
        .unwrap();
    let bump = module.handler("Bump").unwrap();
    let mut first = handle
        .request(blocked, &bump, &[7], 32, Duration::from_secs(5))
        .unwrap();
    let mut second = handle
        .request(blocked, &bump, &[9], 32, Duration::from_secs(5))
        .unwrap();
    for expected in 1..=4 {
        let mut request = handle
            .request(healthy, &bump, &[1], 32, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            request.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(expected))
        );
        let snapshot = handle.snapshot(blocked).unwrap();
        assert_eq!(snapshot.committed_state, Some(0));
        assert_eq!(snapshot.resources.messages, 2);
        assert_eq!(first.try_take().unwrap(), None);
        assert_eq!(second.try_take().unwrap(), None);
        // A claimed message keeps its quota charge until it finishes, so the
        // quota stays full however far the blocked actor has progressed.
        assert_eq!(
            handle
                .request(blocked, &bump, &[1], 32, Duration::from_secs(5))
                .err()
                .unwrap(),
            crate::VmError::ResourceExhausted(ResourceLevel::Process).as_str()
        );
    }
    drop(guard);
    assert_eq!(
        first.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    assert_eq!(
        second.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(16))
    );
    assert_eq!(handle.snapshot(blocked).unwrap().committed_state, Some(16));
    drop((first, second, account, handle, scheduler, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn scheduler_message_validation_rejects_forged_reference_masks_and_completion_phase() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 4,
        requests: 2,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, limits).unwrap();
    let state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    let store = module.handler("Store").unwrap();
    let arguments = [7, 0];
    let lists = ListPayload {
        mask: 2,
        ..ListPayload::default()
    };
    assert!(
        validate(
            actor,
            &store,
            &arguments,
            false,
            &lists,
            &BytePayload::default()
        )
        .is_ok()
    );
    for mask in [0, 1, 3, u64::MAX] {
        let invalid = ListPayload {
            mask,
            ..lists.clone()
        };
        assert!(
            validate(
                actor,
                &store,
                &arguments,
                false,
                &invalid,
                &BytePayload::default()
            )
            .is_err()
        );
    }
    assert!(
        validate(
            actor,
            &store,
            &[7, -1],
            false,
            &lists,
            &BytePayload::default()
        )
        .is_err()
    );
    assert!(
        validate(
            actor,
            &module.handler("Done").unwrap(),
            &[1, 0, 2],
            false,
            &ListPayload::default(),
            &BytePayload::default()
        )
        .is_err()
    );
    assert!(
        validate(
            actor,
            &module.handler("Done").unwrap(),
            &[1, 0, 2],
            true,
            &ListPayload::default(),
            &BytePayload::default()
        )
        .is_ok()
    );
    drop(state);
    drop((scheduler, handle, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn scheduler_byte_envelopes_validate_mixed_masks_transfer_and_rollback_before_publish() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let source = tenant.process_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters = vec![
        ("first".into(), ValueType::BytesRef),
        ("flag".into(), ValueType::Bool),
        ("scalar".into(), ValueType::Int),
        ("list".into(), ValueType::ListRef),
        ("last".into(), ValueType::BytesRef),
    ];
    let store = module.handler("Store").unwrap();
    let mut quota = limits;
    quota.bytes = 1 << 20;
    // One queued message fills the process message quota.
    quota.messages = 1;
    let pid = handle.spawn(&module, quota).unwrap();
    let arguments = [
        ListPayload::encode(0, 4),
        1,
        7,
        ListPayload::encode(0, 2),
        ListPayload::encode(4, 4),
    ];
    assert!(handle.send(pid, &store, &arguments, 4096).is_err());
    let mut lists = ListPayload {
        mask: 8,
        ..ListPayload::default()
    };
    lists.values.len = 2;
    let mut state = handle.shared.lock();
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"abcdefgh");
    assert!(validate(actor, &store, &arguments, false, &lists, &bytes).is_ok());
    for mask in [0, 1, 9, 17] {
        let invalid = ListPayload {
            mask,
            ..lists.clone()
        };
        assert!(validate(actor, &store, &arguments, false, &invalid, &bytes).is_err());
    }
    let filler = actor
        .account()
        .reserve(Resources {
            bytes: quota.bytes - actor.account().used().bytes,
            ..Resources::default()
        })
        .unwrap();
    let baseline = vm.used();
    assert!(
        envelope(
            actor,
            &store,
            &arguments,
            4096,
            lists.clone(),
            bytes,
            false,
            Reply::NONE
        )
        .is_err()
    );
    assert_eq!(vm.used().bytes, baseline.bytes - 8);
    assert_eq!(actor.mailbox.queued(), 0);
    assert_eq!(source.used(), Resources::default());
    drop(filler);
    let actor_baseline = actor.account().used();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"abcdefgh");
    let message = envelope(
        actor,
        &store,
        &arguments,
        4096,
        lists.clone(),
        bytes,
        false,
        Reply::NONE,
    )
    .unwrap();
    actor.mailbox.push(message).unwrap();
    assert_eq!(source.used(), Resources::default());
    assert_eq!(
        actor.account().used().bytes,
        actor_baseline.bytes
            + 8
            + std::mem::size_of::<Envelope>() as u64
            + MessageArguments::overflow_bytes(arguments.len())
    );
    let baseline = vm.used();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"ijklmnop");
    assert!(
        envelope(
            actor,
            &store,
            &arguments,
            4096,
            lists,
            bytes,
            false,
            Reply::NONE
        )
        .is_err()
    );
    assert_eq!(vm.used(), baseline);
    assert_eq!(
        actor.mailbox.with_slot0_bytes(|data| data.to_vec()),
        b"abcdefgh"
    );
    drop(state);
    handle.stop(pid).unwrap();
    assert_eq!(tenant.used().messages, 0);
    drop((source, handle, scheduler, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn batched_fast_messages_refund_merged_envelope_charges() {
    for workers in [1, 2] {
        for round in 0..32 {
            let limits = Resources {
                bytes: 32 << 20,
                processes: 4,
                messages: 1024,
                requests: 8,
            };
            let vm = ResourceAccount::vm(limits);
            let tenant = vm.tenant_accounted(limits).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers,
                    capacity: 2,
                    requests: 2,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            let module = crate::tests::module();
            let pid = handle.spawn(&module, limits).unwrap();
            let account = handle
                .shared
                .lock()
                .actor(handle.shared.identity, pid)
                .unwrap()
                .account()
                .clone();
            let baseline = account.used();
            let add = module.handler("Add").unwrap();
            let bump = module.handler("Bump").unwrap();
            for value in 0..256i64 {
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.send(pid, &add, &[value], 4096).is_err() {
                    assert!(Instant::now() < deadline, "send never drained");
                    std::thread::yield_now();
                }
            }
            let mut request = {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match handle.request(pid, &bump, &[0], 32, Duration::from_secs(5)) {
                        Ok(request) => break request,
                        Err(_) => {
                            assert!(Instant::now() < deadline, "request never admitted");
                            std::thread::yield_now();
                        }
                    }
                }
            };
            assert_eq!(
                request.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(32640))
            );
            // After the burst drains and the worker releases ownership, every
            // extra chunk and the cached spare chunk are freed and refunded,
            // bringing usage back to the spawn baseline (plus any live growth
            // chunk if still mid-transition).
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = handle.shared.lock();
                let actor = state.actor(handle.shared.identity, pid).unwrap();
                let growth = actor.mailbox.inner.growth_charged_bytes();
                let used = account.used();
                if used.bytes == baseline.bytes + growth
                    && used.processes == baseline.processes
                    && used.messages == baseline.messages
                    && used.requests == baseline.requests
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "usage never settled (used {:?}, baseline {:?}, growth {growth})",
                    account.used(),
                    baseline
                );
                std::thread::yield_now();
            }
            drop(request);
            drop((handle, scheduler));
            assert_eq!(vm.used().messages, 0);
            drop((account, module, tenant));
            assert_eq!(vm.used(), Resources::default(), "round {round}");
        }
    }
}

#[test]
fn work_stealing_claims_congested_peer_without_stealing_uncontested_single_actor() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 2,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid0 = handle.spawn(&module, limits).unwrap();
    let pid1 = handle.spawn(&module, limits).unwrap();
    let pid2 = handle.spawn(&module, limits).unwrap();
    let mut state = handle.shared.lock();
    for pid in [pid0, pid1, pid2] {
        let message = envelope(
            state.actor(handle.shared.identity, pid).unwrap(),
            &module.handler("Drop").unwrap(),
            &[],
            32,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        state
            .actor_mut(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .push(message)
            .unwrap();
    }
    let mb0 = (*state.actor(handle.shared.identity, pid0).unwrap().mailbox).clone();
    let mb2 = (*state.actor(handle.shared.identity, pid2).unwrap().mailbox).clone();
    let queues = ready::RunQueues::new(2).unwrap();

    // Enqueue one actor on worker 0 while worker 0 is idle (active == 0):
    // worker 1 must not steal an uncontested single ready actor.
    assert!(mb0.mark_enqueued_if_nonempty());
    mb0.exec_lock().queued = true;
    queues.push_deferred(0, mb0.clone());
    assert!(!queues.has_stealable(1));
    assert!(queues.claim_or_steal(1).is_none());

    // Once a second actor is queued on worker 0 (len > 1), worker 1 steals
    // the oldest waiting actor (pid0) and records its migration.
    assert!(mb2.mark_enqueued_if_nonempty());
    mb2.exec_lock().queued = true;
    queues.push_deferred(0, mb2.clone());
    assert!(queues.has_stealable(1));
    {
        let stolen = queues
            .claim_or_steal(1)
            .expect("worker 1 should steal from congested worker 0");
        assert_eq!(stolen.mailbox.inner.pid, pid0);
        let mut exec = stolen.mailbox.exec_lock();
        assert_eq!(exec.owner(), Some(1));
        assert_eq!(exec.last_worker(), Some(1));
        exec.set_owner(None);
        exec.image = Some(stolen.image);
        stolen.mailbox.set_active_or_queued(false);
    }
    queues.dec_active(1);

    // With one remaining actor on worker 0 and worker 0 marked active,
    // worker 1 can also steal pid2 so it does not wait behind worker 0's running actor.
    queues.set_active(0, 1);
    assert!(queues.has_stealable(1));
    {
        let stolen = queues
            .claim_or_steal(1)
            .expect("worker 1 should steal while worker 0 is active");
        assert_eq!(stolen.mailbox.inner.pid, pid2);
        let mut exec = stolen.mailbox.exec_lock();
        exec.set_owner(None);
        exec.image = Some(stolen.image);
        stolen.mailbox.set_active_or_queued(false);
    }
    queues.dec_active(1);
    queues.set_active(0, 0);
    drop(queues);
    drop(state);
    drop((mb0, mb2, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn scheduler_hostcall_metrics_and_graceful_drain_end_to_end() {
    unsafe extern "C" fn hostcall_entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return wings_abi::STATUS_INVALID_CONTROL;
        };
        let args = unsafe { std::slice::from_raw_parts(arguments, 2) };
        let roots = [args[0] as u64, args[1] as u64];
        let frame = wings_abi::ShadowFrame {
            previous: std::ptr::null(),
            slots: roots.as_ptr(),
            count: roots.len(),
        };
        unsafe {
            (*context).roots = &frame;
        }
        let request = wings_abi::EffectRequest {
            operation: wings_abi::EFFECT_HOSTCALL,
            handler: 0,
            target: 0,
            arguments,
            count: 2,
            callback: 0,
            timeout_ms: 1000,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
        };
        let mut reply_ref = 0i64;
        let status = unsafe { effect_call(context, &request, &mut reply_ref) };
        unsafe {
            (*context).roots = std::ptr::null();
            if status == wings_abi::STATUS_OK {
                ((*context).output).state = state;
                ((*context).output).reply = reply_ref;
            }
        }
        status
    }

    let manifest = Manifest {
        records: Vec::new(),
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "HostcallActor".into(),
        state: ValueType::Int,
        handlers: vec![Handler {
            name: "Call".into(),
            parameters: vec![
                ("cap".into(), ValueType::StringRef),
                ("payload".into(), ValueType::BytesRef),
            ],
            reply: Some(ValueType::BytesRef),
            source_parameters: None,
            completion: None,
        }],
        uses_heap: true,
    };
    let module = ScalarModule {
        inner: Arc::new(ModuleData {
            manifest,
            initializer: entry,
            entries: vec![hostcall_entry as wings_abi::ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };
    let call_handler = module.handler("Call").unwrap();
    let limit = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 256,
        requests: 64,
    };
    let vm = ResourceAccount::vm(limit);
    let tenant = vm.tenant(limit).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let actor_limit = Resources {
        bytes: 8 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };

    // 1. Unauthorized actor is rejected and recorded in FaultLog + metrics.
    let denied_pid = handle.spawn_with_heap(&module, actor_limit, 64).unwrap();
    let mut denied_req = handle
        .request_values(
            denied_pid,
            &call_handler,
            &[
                crate::MessageValue::String("clock.now_ms"),
                crate::MessageValue::Bytes(&[]),
            ],
            10_000,
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(
        denied_req.wait(Duration::from_secs(2)).unwrap(),
        Some(crate::RequestOutcome::Failed)
    );
    let faults = handle.recent_faults();
    assert!(!faults.is_empty());
    assert_eq!(faults[0].actor, "HostcallActor");
    assert_eq!(faults[0].handler.as_deref(), Some("Call"));
    assert_eq!(faults[0].fault.as_deref(), Some("HostcallRejected"));

    // 2. Authorized actor calls built-in `clock.now_ms` and receives 8-byte epoch ms.
    let ok_pid = handle.spawn_with_heap(&module, actor_limit, 64).unwrap();
    handle
        .grant_actor_capability(ok_pid, "clock.now_ms")
        .unwrap();
    let mut ok_req = handle
        .request_values(
            ok_pid,
            &call_handler,
            &[
                crate::MessageValue::String("clock.now_ms"),
                crate::MessageValue::Bytes(&[]),
            ],
            10_000,
            Duration::from_secs(2),
        )
        .unwrap();
    match ok_req.wait(Duration::from_secs(2)).unwrap() {
        Some(crate::RequestOutcome::ReplyBytes(bytes)) => {
            assert_eq!(bytes.as_slice().len(), 8);
            let now_ms = u64::from_be_bytes(bytes.as_slice().try_into().unwrap());
            assert!(now_ms > 0);
        }
        other => panic!("expected 8-byte clock reply, got {other:?}"),
    }
    let metrics = handle.metrics();
    assert!(metrics.completed_messages >= 1);
    assert!(metrics.failed_messages >= 1);
    assert!(
        metrics
            .to_prometheus_text()
            .contains("wings_vm_completed_messages_total")
    );

    // 3. Graceful drain completes cleanly and rejects subsequent ingress.
    let report = handle.drain(Duration::from_secs(2));
    assert!(report.drained);
    assert!(handle.is_draining());
    assert!(
        handle
            .send_values(
                ok_pid,
                &call_handler,
                &[
                    crate::MessageValue::String("clock.now_ms"),
                    crate::MessageValue::Bytes(&[]),
                ],
                10_000,
            )
            .is_err()
    );
    assert!(handle.metrics().rejected_messages >= 1);

    drop((denied_req, ok_req, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn elastic_mailbox_stash_allocates_lazily_and_reclaims_on_idle() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 8,
    };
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
    let module = crate::tests::module();
    let pid = handle.spawn(&module, limits).unwrap();
    let mailbox = handle
        .shared
        .lock()
        .actor(handle.shared.identity, pid)
        .unwrap()
        .mailbox
        .clone();
    // Freshly spawned actor allocates 0 bytes of stash heap backing.
    assert_eq!(mailbox.stash_capacity(), 0);

    let add = module.handler("Add").unwrap();
    let bump = module.handler("Bump").unwrap();
    for _ in 0..16 {
        handle.send(pid, &add, &[1], 1_000).unwrap();
    }
    let mut req = handle
        .request(pid, &bump, &[0], 1_000, Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(2)).unwrap(),
        Some(RequestOutcome::Reply(16))
    );
    // Drain the scheduler so all workers are idle before inspecting stash capacity.
    assert!(handle.drain(Duration::from_secs(2)).drained);
    let _exec = mailbox.exec_lock();
    assert_eq!(mailbox.stash_capacity(), 0);
    drop(_exec);
    drop((req, mailbox, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn lifo_slot_prioritizes_woken_peer_and_bounds_fifo_starvation() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 64,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let pids: Vec<_> = (0..5)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let mailboxes: Vec<_> = {
        let state = handle.shared.lock();
        pids.iter()
            .map(|&pid| (*state.actor(handle.shared.identity, pid).unwrap().mailbox).clone())
            .collect()
    };
    let queues = ready::RunQueues::new(1).unwrap();

    // Put pids[0] in FIFO; push pids[1..=4] via LIFO and verify:
    // - first 3 pops serve LIFO (pids[1], pids[2], pids[3]),
    // - 4th pop is forced to FIFO (pids[0]) by MAX_LIFO_STREAK = 3,
    // - 5th pop resumes LIFO (pids[4]).
    queues.push_deferred(0, mailboxes[0].clone());
    queues.push_lifo_and_wake(0, mailboxes[1].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[1].slot as usize));
    queues.push_lifo_and_wake(0, mailboxes[2].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[2].slot as usize));
    queues.push_lifo_and_wake(0, mailboxes[3].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[3].slot as usize));
    queues.push_lifo_and_wake(0, mailboxes[4].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[0].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), Some(pids[4].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), None);

    // Pushing two LIFO items back-to-back demotes the first to FIFO instead of losing it.
    queues.push_lifo_and_wake(0, mailboxes[1].clone());
    queues.push_lifo_and_wake(0, mailboxes[2].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[2].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), Some(pids[1].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), None);

    drop((queues, mailboxes, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn send_values_and_request_values_bypass_global_scheduler_lock() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters =
        vec![("value".into(), ValueType::BytesRef)];
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[3].parameters =
        vec![("value".into(), ValueType::BytesRef)];
    let store = module.handler("Store").unwrap();
    let read = module.handler("Read").unwrap();
    let pid = handle.spawn_with_heap(&module, limits, 8).unwrap();

    // Hold the global scheduler Mutex<State> while issuing both send_values and
    // request_values. If either touched the global lock, this would deadlock.
    let state_guard = handle.shared.lock();
    handle
        .send_values(pid, &store, &[MessageValue::Bytes(b"hello")], 64)
        .unwrap();
    let mut req = handle
        .request_values(
            pid,
            &read,
            &[MessageValue::Bytes(b"world")],
            64,
            Duration::from_secs(5),
        )
        .unwrap();
    drop(state_guard);

    let outcome = req.wait(Duration::from_secs(5)).unwrap();
    assert!(matches!(outcome, Some(RequestOutcome::Reply(_))));
    drop((outcome, req, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn scheduler_supports_more_than_256_concurrent_requests() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 512,
        requests: 512,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 512,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let read = module.handler("Read").unwrap();
    let pid_a = handle.spawn(&module, limits).unwrap();
    let pid_b = handle.spawn(&module, limits).unwrap();

    let mut pending = Vec::with_capacity(320);
    for i in 0..320 {
        let target = if i % 2 == 0 { pid_a } else { pid_b };
        pending.push(
            handle
                .request(target, &read, &[], 64, Duration::from_secs(5))
                .unwrap(),
        );
    }
    for mut req in pending {
        let outcome = req.wait(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Some(RequestOutcome::Reply(0))));
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn sharded_timer_hub_delivers_send_after_without_global_lock() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let get = module.handler("Get").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let pool = StackPool::new(1, 1).unwrap();

    // Hold global Mutex<State> while scheduling and harvesting a 0ms timer.
    let state_guard = handle.shared.lock();
    let (status, _) = handle.shared.effect(
        pid,
        crate::execution::ProcessEffect {
            operation: wings_abi::EFFECT_SEND_AFTER_SELF,
            target: 0,
            handler: add.index,
            callback: 0,
            timeout_ms: 0,
            arguments: MessageArguments::from_inline(&[42]),
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    drop(state_guard);

    let mut req = handle
        .request(pid, &get, &[], 64, Duration::from_secs(5))
        .unwrap();
    let outcome = req.wait(Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Some(RequestOutcome::Reply(42)));
    drop((outcome, req, pool, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn drain_reports_delayed_messages_until_they_have_run() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 1,
        messages: 8,
        requests: 2,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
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
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let pool = StackPool::new(1, 1).unwrap();
    let (status, _) = handle.shared.effect(
        pid,
        crate::execution::ProcessEffect {
            operation: wings_abi::EFFECT_SEND_AFTER_SELF,
            target: 0,
            handler: add.index,
            callback: 0,
            timeout_ms: 250,
            arguments: MessageArguments::from_inline(&[42]),
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    let timed_out = handle.drain(Duration::ZERO);
    assert!(!timed_out.drained);
    assert_eq!(timed_out.remaining_timers, 1);
    assert_eq!(timed_out.remaining_queued, 0);
    let finished = handle.drain(Duration::from_secs(2));
    assert!(finished.drained, "{finished:?}");
    assert_eq!(finished.remaining_timers, 0);
    assert_eq!(handle.snapshot(pid).unwrap().committed_state, Some(42));
    drop((pool, handle, scheduler, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn due_timer_runs_before_hot_mailbox_finishes_fused_batches() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    static COMPLETED: AtomicUsize = AtomicUsize::new(0);
    static AT_TIMER: AtomicUsize = AtomicUsize::new(usize::MAX);

    unsafe extern "C" fn work(
        state: i64,
        operation: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        match operation {
            0 => {
                STARTED.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !RELEASE.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_micros(100));
                }
            }
            1 => {
                COMPLETED.fetch_add(1, Ordering::Relaxed);
            }
            _ => AT_TIMER.store(COMPLETED.load(Ordering::Relaxed), Ordering::Release),
        }
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
        wings_abi::STATUS_OK
    }

    let backlog = 192;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 256,
        requests: 2,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    let work_handler = module.handler("Drop").unwrap().index;
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers[work_handler]
        .parameters
        .push(("operation".into(), ValueType::Int));
    data.entries[work_handler] = work;
    let handler = module.handler("Drop").unwrap();
    let hot = handle.spawn(&module, limits).unwrap();
    let target = handle.spawn(&module, limits).unwrap();
    let wait_until = |ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(100));
        }
        assert!(ready());
    };
    handle.send(hot, &handler, &[0], 64).unwrap();
    wait_until(&|| STARTED.load(Ordering::Acquire));
    for _ in 0..backlog {
        handle.send(hot, &handler, &[1], 64).unwrap();
    }
    let pool = StackPool::new(1, 1).unwrap();
    let (status, _) = handle.shared.effect(
        target,
        crate::execution::ProcessEffect {
            operation: wings_abi::EFFECT_SEND_AFTER_SELF,
            target: 0,
            handler: work_handler,
            callback: 0,
            timeout_ms: 1,
            arguments: MessageArguments::from_inline(&[2]),
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    wait_until(&|| handle.shared.run_queues.timer_due());
    RELEASE.store(true, Ordering::Release);
    wait_until(&|| AT_TIMER.load(Ordering::Acquire) != usize::MAX);
    assert!(AT_TIMER.load(Ordering::Acquire) < backlog);
}

#[cfg(unix)]
#[test]
fn reply_wake_fd_notifies_immediately_on_request_completion() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let get = module.handler("Get").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();

    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    handle.set_reply_wake_fd_shard(0, fds[1]);
    let mut req = handle
        .request(pid, &get, &[], 64, Duration::from_secs(5))
        .unwrap();
    let mut pfd = libc::pollfd {
        fd: fds[0],
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, 2000) };
    assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
    let mut byte = 0u8;
    assert_eq!(
        unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) },
        1
    );
    handle.ack_reply_wake_shard(0);
    assert_eq!(
        req.wait(Duration::ZERO).unwrap(),
        Some(RequestOutcome::Reply(0))
    );
    handle.set_reply_wake_fd_shard(0, -1);
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn segmented_mailbox_allocates_segments_lazily() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 32,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let bump = module.handler("Bump").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 0);
    }
    let mut req = handle
        .request(pid, &bump, &[1], 64, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
    }
    for _ in 0..8 {
        let mut r = handle
            .request(pid, &bump, &[1], 64, Duration::from_secs(5))
            .unwrap();
        assert!(r.wait(Duration::from_secs(5)).unwrap().is_some());
    }
    // Sweeping past the first chunk allocates the next chunk and retires the
    // first one; once the actor goes idle its cached spare chunk is freed too,
    // keeping steady-state chunk count bounded at 1 instead of growing forever.
    assert!(handle.drain(Duration::from_secs(5)).drained);
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
        assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
    }
    drop((req, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

// Stresses multi-producer fast-send concurrency against continuous worker
// drains: bursts refill the mailbox while the worker empties it, so segment
// allocation, reservation scans, and lazy growth charging interleave across
// threads. Any lost or duplicated envelope corrupts the exact final state
// total.
#[test]
fn concurrent_fast_producers_preserve_exact_state_total() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 24;
    const BURST: usize = 64;
    for iteration in 0..4 {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 1024,
            requests: 16,
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 2,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = crate::tests::module();
        let add = module.handler("Add").unwrap();
        let get = module.handler("Get").unwrap();
        let pid = handle.spawn(&module, limits).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let handle = handle.clone();
                let add = add.clone();
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        for index in 0..BURST {
                            let value = (round * BURST + index) as i64;
                            let deadline = Instant::now() + Duration::from_secs(10);
                            while handle.send(pid, &add, &[value], 4096).is_err() {
                                assert!(Instant::now() < deadline, "send never drained");
                                std::thread::yield_now();
                            }
                        }
                        // Idle gaps let the worker drain the mailbox to
                        // empty before the next burst refills it.
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
        });
        // Every thread replays values `0..ROUNDS*BURST`, so the final state is
        // the per-thread triangular sum times the thread count — an exact
        // total any lost or duplicated envelope would corrupt.
        let n = (ROUNDS * BURST) as i64;
        let total = THREADS as i64 * n * (n - 1) / 2;
        let mut request = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match handle.request(pid, &get, &[], 32, Duration::from_secs(5)) {
                    Ok(request) => break request,
                    Err(_) => {
                        assert!(Instant::now() < deadline, "request never admitted");
                        std::thread::yield_now();
                    }
                }
            }
        };
        assert_eq!(
            request.wait(Duration::from_secs(10)).unwrap(),
            Some(RequestOutcome::Reply(total)),
            "iteration {iteration}"
        );
        drop(request);
        drop((handle, scheduler, module, tenant));
        assert_eq!(vm.used(), Resources::default(), "iteration {iteration}");
    }
}

#[test]
fn indexed_timer_wheel_drains_single_target_across_bucket_overflow_and_ready_preserving_fifo() {
    let limits = Resources {
        bytes: 8 << 20,
        processes: 8,
        messages: 128,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let proc_account = tenant.process_accounted(limits).unwrap();
    let replies = ReplyTable::new(&tenant, 4).unwrap();

    let mut wheel = timing_wheel::TimerWheel::new();
    let base = Instant::now();
    let pid_a = SchedulerPid {
        scheduler: 1,
        slot: 0,
        generation: 1,
    };
    let pid_b = SchedulerPid {
        scheduler: 1,
        slot: 1,
        generation: 1,
    };
    let pid_c = SchedulerPid {
        scheduler: 1,
        slot: 2,
        generation: 1,
    };

    let make_entry = |target: SchedulerPid, offset_ms: u64, seq: u64| {
        let charge_bytes = proc_account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .unwrap();
        let env = Envelope::from_parts(
            0,
            true,
            &[seq as i64],
            32,
            None,
            Reply::NONE,
            charge_bytes,
            true,
            false,
        )
        .unwrap();
        let node_charge = proc_account
            .reserve(Resources {
                bytes: 64,
                ..Resources::default()
            })
            .unwrap();
        TimerEntry(Box::new(ScheduledTimer {
            target,
            deadline: base + Duration::from_millis(offset_ms),
            seq,
            envelope: Some(env),
            account: proc_account.clone(),
            replies: replies.clone(),
            _node_charge: node_charge,
            retries: 0,
        }))
    };

    wheel.push(make_entry(pid_a, 10, 1));
    wheel.push(make_entry(pid_b, 5, 2));
    wheel.push(make_entry(pid_b, 120, 3));
    wheel.push(make_entry(pid_c, 10, 4));
    wheel.push(make_entry(pid_b, 240, 5));
    wheel.push(make_entry(pid_a, 180, 6));
    wheel.push(make_entry(pid_c, 300, 7));
    wheel.push(make_entry(pid_b, 20, 8));

    let mut drained_b = Vec::new();
    wheel.drain_for_target(pid_b, &mut drained_b);
    assert_eq!(drained_b.len(), 4);
    clear_timers(&mut drained_b);
    assert_eq!(wheel.len(), 4);

    wheel.drain_for_target(pid_b, &mut drained_b);
    assert!(drained_b.is_empty());

    let mut fired = Vec::new();
    let far_future = base + Duration::from_millis(500);
    wheel.pop_due_into(far_future, &mut fired);
    let fired_seqs: Vec<_> = fired.iter().map(|entry| entry.0.seq).collect();
    clear_timers(&mut fired);
    assert_eq!(fired_seqs, vec![1, 4, 6, 7]);
    assert_eq!(wheel.len(), 0);
    assert!(wheel.next_deadline().is_none());

    drop((wheel, replies, proc_account, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn monitor_arena_retires_watchers_and_owned_monitors_without_leaking_pending_or_self_links() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 16,
        messages: 64,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let a = handle.spawn(&module, limits).unwrap();
    let b = handle.spawn(&module, limits).unwrap();
    let c = handle.spawn(&module, limits).unwrap();

    {
        let mut state = handle.shared.lock();
        let make_mon = |st: &State, owner: SchedulerPid, cap: i64, reason: Option<i64>| {
            let acc = st.actor(handle.shared.identity, owner).unwrap().account();
            let env_charge = acc
                .reserve_envelope(std::mem::size_of::<Envelope>() as u64)
                .unwrap();
            let node_charge = acc
                .reserve(Resources {
                    bytes: std::mem::size_of::<MonitorEntry>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            Box::new(MonitorEntry {
                owner,
                target_capability: cap,
                handler_index: 0,
                fast_eligible: false,
                max_steps: 32,
                reason,
                envelope_charge: env_charge,
                _node_charge: node_charge,
                next: None,
            })
        };
        let cap_a = state.actor(handle.shared.identity, a).unwrap().capability();
        let cap_b = state.actor(handle.shared.identity, b).unwrap().capability();
        let cap_c = state.actor(handle.shared.identity, c).unwrap().capability();
        let m_self = make_mon(&state, b, cap_b, None);
        let m_b_watches_c = make_mon(&state, b, cap_c, None);
        let m_b_pending = make_mon(&state, b, 9999, Some(-1));
        let m_a_watches_b = make_mon(&state, a, cap_b, None);
        let m_c_watches_a = make_mon(&state, c, cap_a, None);
        {
            let st = &mut *state;
            st.monitors.insert(&mut st.slots, m_self, Some(b));
            st.monitors.insert(&mut st.slots, m_b_watches_c, Some(c));
            st.monitors.insert(&mut st.slots, m_b_pending, None);
            st.monitors.insert(&mut st.slots, m_a_watches_b, Some(b));
            st.monitors.insert(&mut st.slots, m_c_watches_a, Some(a));
        }
        assert_eq!(state.monitors.count(), 5);

        let mut retired_b = state
            .retire_with_reason(handle.shared.identity, b, 77)
            .unwrap();
        clear_monitors(&mut retired_b.monitors);
        drop(retired_b);
        assert_eq!(state.monitors.count(), 2);
        assert!(state.monitors.has_pending());
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn slot_pool_concurrent_spawn_retire_and_lockfree_metrics_stay_exact() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 256,
        messages: 512,
        requests: 64,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 4,
            capacity: 128,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    assert_eq!(handle.metrics().live_actors, 0);
    assert_eq!(handle.metrics().queued_messages, 0);

    std::thread::scope(|scope| {
        for _ in 0..4 {
            let h = handle.clone();
            let m = module.clone();
            scope.spawn(move || {
                for _ in 0..25 {
                    let pid = h.spawn(&m, limits).unwrap();
                    let _ = h.metrics();
                    h.stop(pid).unwrap();
                }
            });
        }
    });

    assert!(handle.drain(Duration::from_secs(5)).drained);
    assert_eq!(handle.metrics().live_actors, 0);
    assert_eq!(handle.metrics().queued_messages, 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn mid_delivery_owner_retire_balances_completions_pending_across_all_paths() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 64,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();

    // Case 1 & 2: owner retires while ReadyDelivery is in-flight, followed by
    // either finish_fast_delivery (true) or defer_fast_delivery (false).
    for finish_delivery in [true, false] {
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module();
        let owner = handle.spawn(&module, limits).unwrap();
        let target = handle.spawn(&module, limits).unwrap();

        let (item, owner_account) = {
            let state = handle.shared.lock();
            let account = state
                .actor(handle.shared.identity, owner)
                .unwrap()
                .account()
                .clone();
            let request_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let completion_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            let slot_gen = state.requests.test_with_slot(0, |s| s.generation);
            state.requests.test_with_slot_mut(0, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 41,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: None,
                    publisher: true,
                    delivering: false,
                    owner_retired: false,
                    completion: Some(Completion {
                        owner_account: account.clone(),
                        handler: module.handler("Done").unwrap(),
                        max_steps: 32,
                        charge: completion_charge,
                    }),
                    created_ns: 0,
                    _charge: request_charge,
                });
            });
            assert_eq!(state.requests.test_completions_pending(), 1);
            let key = RequestKey {
                slot: 0,
                generation: slot_gen,
            };
            let item = state
                .requests
                .take_for_fast_delivery(key, RequestOutcome::Reply(123))
                .expect("in-flight fast delivery");
            assert_eq!(state.requests.test_completions_pending(), 1);
            (item, account)
        };

        {
            let mut state = handle.shared.lock();
            let retired_owner = state.retire(handle.shared.identity, owner).unwrap();
            let retired_target = state.retire(handle.shared.identity, target).unwrap();
            drop((retired_owner, retired_target));
            // Completion is still held by `item`, so count stays 1 until item resolves.
            assert_eq!(state.requests.test_completions_pending(), 1);
        }

        if finish_delivery {
            let super::requests::ReadyDelivery {
                global_index,
                generation,
                completion,
                ..
            } = item;
            drop(completion);
            handle
                .shared
                .requests
                .finish_fast_delivery(global_index, generation);
        } else {
            let res = handle.shared.requests.defer_fast_delivery(
                item.global_index,
                item.generation,
                item.completion,
            );
            assert!(res.is_err());
        }

        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        assert_eq!(handle.shared.requests.test_ready_total(), 0);
        assert!(!handle.shared.requests.has_maintain_work(Instant::now()));
        assert!(handle.shared.requests.test_all_empty());
        assert_eq!(owner_account.used().messages, 0);
        assert_eq!(owner_account.used().requests, 0);
        drop((owner_account, handle, scheduler));
    }

    // Case 3: deliver_ready_completion against a stopping owner abandons immediately
    // without leaking completions_pending or underflowing on subsequent retire.
    {
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module();
        let owner = handle.spawn(&module, limits).unwrap();
        let target = handle.spawn(&module, limits).unwrap();

        let item = {
            let mut state = handle.shared.lock();
            let account = state
                .actor(handle.shared.identity, owner)
                .unwrap()
                .account()
                .clone();
            let request_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let completion_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            let slot_gen = state.requests.test_with_slot(0, |s| s.generation);
            state.requests.test_with_slot_mut(0, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 55,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: None,
                    publisher: true,
                    delivering: false,
                    owner_retired: false,
                    completion: Some(Completion {
                        owner_account: account,
                        handler: module.handler("Done").unwrap(),
                        max_steps: 32,
                        charge: completion_charge,
                    }),
                    created_ns: 0,
                    _charge: request_charge,
                });
            });
            let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
            actor.stopping = true;
            actor.mailbox.mark_stopping();
            state
                .requests
                .take_for_fast_delivery(
                    RequestKey {
                        slot: 0,
                        generation: slot_gen,
                    },
                    RequestOutcome::Reply(9),
                )
                .expect("ready delivery")
        };

        handle.shared.deliver_ready_completion(None, item);
        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        assert_eq!(handle.shared.requests.test_ready_total(), 0);
        assert!(!handle.shared.requests.has_maintain_work(Instant::now()));
        assert!(handle.shared.requests.test_all_empty());

        {
            let mut state = handle.shared.lock();
            let r1 = state.retire(handle.shared.identity, owner).unwrap();
            let r2 = state.retire(handle.shared.identity, target).unwrap();
            drop((r1, r2));
        }
        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        drop((handle, scheduler));
    }

    drop(tenant);
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn stale_ready_delivery_generation_does_not_clobber_reused_slot_and_stopping_owner_clears_ready_bits()
 {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 64,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let owner = handle.spawn(&module, limits).unwrap();
    let target = handle.spawn(&module, limits).unwrap();

    // Part 1: stale generation passed to defer_fast_delivery / finish_fast_delivery
    // does not mutate a live slot at a different generation, while still balancing
    // completions_pending for the consumed/dropped in-flight Completion.
    let stale_item = {
        let state = handle.shared.lock();
        let account = state
            .actor(handle.shared.identity, owner)
            .unwrap()
            .account()
            .clone();
        for idx in [0usize, 1usize] {
            let req_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let comp_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            state.requests.test_with_slot_mut(idx, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 70 + idx as i64,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: Some(RequestOutcome::Reply(7)),
                    publisher: false,
                    delivering: false,
                    owner_retired: false,
                    completion: Some(Completion {
                        owner_account: account.clone(),
                        handler: module.handler("Done").unwrap(),
                        max_steps: 32,
                        charge: comp_charge,
                    }),
                    created_ns: 0,
                    _charge: req_charge,
                });
            });
        }
        assert_eq!(state.requests.test_completions_pending(), 2);
        let gen0 = state.requests.test_with_slot(0, |s| s.generation);
        state
            .requests
            .take_for_fast_delivery(
                RequestKey {
                    slot: 0,
                    generation: gen0,
                },
                RequestOutcome::Reply(7),
            )
            .expect("slot 0 delivery")
    };

    // Pass slot 1's index with a mismatched generation (999): slot 1 must stay untouched!
    let defer_res = handle
        .shared
        .requests
        .defer_fast_delivery(1, 999, stale_item.completion);
    assert!(defer_res.is_err());
    drop(defer_res);
    assert_eq!(handle.shared.requests.test_completions_pending(), 1);
    assert!(handle.shared.requests.test_with_slot(1, |slot| {
        slot.generation == 1
            && slot
                .pending
                .as_ref()
                .is_some_and(|p| p.completion.is_some() && !p.delivering)
    }));
    // Clean up slot 0's delivering flag at its real generation without double-decrementing:
    handle.shared.requests.test_with_slot_mut(0, |slot| {
        if let Some(p) = &mut slot.pending {
            p.delivering = false;
        }
        super::requests::retire_request(slot);
    });

    // Part 2: slot 1 has a ready completion targeting `owner`, and `owner` enters `stopping`.
    // `maintain` must immediately retire slot 1, dropping ready_total and completions_pending to 0.
    assert_eq!(handle.shared.requests.test_ready_total(), 1);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
        actor.stopping = true;
        actor.mailbox.mark_stopping();
        state.maintain(handle.shared.identity);
        assert_eq!(state.requests.test_ready_total(), 0);
        assert_eq!(state.requests.test_completions_pending(), 0);
        assert!(!state.requests.has_maintain_work(Instant::now()));
        assert!(
            state
                .requests
                .test_with_slot(1, |s| s.pending.is_none() && s.generation == 2)
        );

        let r1 = state.retire(handle.shared.identity, owner).unwrap();
        let r2 = state.retire(handle.shared.identity, target).unwrap();
        drop((r1, r2));
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn envelope_creation_stops_at_the_process_message_quota() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 64,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    // The mailbox has no capacity of its own: the process message quota is the
    // bound, and it applies when the envelope is built, before any push.
    const QUOTA: u64 = 8;
    let pid = handle
        .spawn(
            &module,
            Resources {
                messages: QUOTA,
                ..limits
            },
        )
        .unwrap();
    let handler = module.handler("Drop").unwrap();

    {
        let mut state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        let build = || {
            envelope_checked(
                actor,
                &handler,
                &[],
                100,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
        };
        let mut envelopes = Vec::new();
        for _ in 0..QUOTA {
            envelopes.push(build().unwrap());
        }
        assert_eq!(
            build().err(),
            Some(crate::VmError::ResourceExhausted(ResourceLevel::Process))
        );
        for message in envelopes {
            assert!(actor.mailbox.push_checked(message).is_ok());
        }
        assert_eq!(actor.mailbox.queued(), QUOTA as usize);
        // Popping and refunding one message makes room for exactly one more.
        drop(actor.mailbox.pop());
        let refill = build().unwrap();
        assert!(build().is_err());
        actor.mailbox.push_checked(refill).unwrap();
        drop(actor.mailbox.pop());
        while actor.mailbox.queued() > 0 {
            drop(actor.mailbox.pop());
        }

        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
        drop(retired);
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn spawn_child_clamps_defaults_and_honors_actor_spawn_policy() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 512,
        requests: 256,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let parent_pid = handle.spawn(&module, limits).unwrap();

    // Default child: limits clamped to bounded defaults. Its message quota is
    // its mailbox bound.
    let parent_mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, parent_pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let (default_child, _) = handle.shared.spawn_child(&module, &parent_mailbox).unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, default_child).unwrap();
        assert_eq!(child.account().limit().bytes, CHILD_DEFAULT_BYTES);
        assert_eq!(child.account().limit().messages, CHILD_DEFAULT_MESSAGES);
        assert_eq!(child.account().limit().requests, CHILD_DEFAULT_REQUESTS);
        assert_eq!(child.account().limit().processes, 1);
    }

    // Custom per-actor policy overrides the limits.
    let custom_limits = Resources {
        bytes: 2 << 20,
        processes: 1,
        messages: 32,
        requests: 12,
    };
    handle
        .set_actor_policy(
            &module,
            ActorSpawnPolicy {
                heap_records: None,
                limits: Some(custom_limits),
            },
        )
        .unwrap();
    let (policy_child, _) = handle.shared.spawn_child(&module, &parent_mailbox).unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, policy_child).unwrap();
        assert_eq!(child.account().limit(), custom_limits);
    }

    drop((parent_mailbox, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn chunked_mailbox_reclaims_burst_chunks_during_drain_and_recovers_from_chunk_quota_denial() {
    // Burst size: large enough to span many chunks.
    const MAX_MAILBOX: usize = 256;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let drop_handler = module.handler("Drop").unwrap();

    // 1. Burst to full MAX_MAILBOX, then drain chunk by chunk and verify
    //    chunks are freed and refunded as they are consumed (not held until exit).
    let pid = handle.spawn(&module, limits).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        assert_eq!(actor.mailbox.allocated_chunks(), 0);

        for seq in 0..MAX_MAILBOX {
            let msg = envelope(
                actor,
                &drop_handler,
                &[],
                seq as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(msg).unwrap();
        }
        let peak_chunks = actor.mailbox.allocated_chunks();
        let peak_growth = actor.mailbox.inner.growth_charged_bytes();
        assert_eq!(peak_chunks, MAX_MAILBOX / mailbox::MAILBOX_CHUNK_SIZE);
        assert!(peak_growth > 0);

        // Drain half the burst: consumed chunks beyond the single spare cache
        // must already be freed and refunded while the mailbox is still non-empty.
        for seq in 0..MAX_MAILBOX / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert!(actor.mailbox.allocated_chunks() < peak_chunks);
        assert!(actor.mailbox.inner.growth_charged_bytes() < peak_growth);

        // Drain the rest and simulate idle ownership release: spare chunk is
        // freed, leaving only the active chunk (0 growth bytes charged).
        for seq in MAX_MAILBOX / 2..MAX_MAILBOX {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert_eq!(actor.mailbox.queued(), 0);
        assert!(!actor.mailbox.release_active_if_empty_owner());
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
        assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
        assert_eq!(actor.account().used(), baseline);
    }
    handle.stop(pid).unwrap();

    // 2. Deny dynamic chunk allocation at a chunk boundary under a tight byte
    //    quota: the push must fail with a resource error without wedging the tail
    //    lock, and once quota frees up the boundary push must succeed.
    let tight_limits = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid2 = handle.spawn(&module, tight_limits).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid2).unwrap();
        for seq in 0..mailbox::MAILBOX_CHUNK_SIZE {
            let msg = envelope(
                actor,
                &drop_handler,
                &[],
                seq as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(msg).unwrap();
        }
        assert_eq!(actor.mailbox.allocated_chunks(), 1);

        // Prepare the 9th envelope (which will cross onto chunk 1), then pin
        // almost all remaining process bytes so chunk allocation is denied.
        let ninth = envelope(
            actor,
            &drop_handler,
            &[],
            999,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        let remaining = actor.account().limit().bytes - actor.account().used().bytes;
        let guard = actor
            .account()
            .reserve(Resources {
                bytes: remaining - 16,
                ..Resources::default()
            })
            .unwrap();
        assert_eq!(
            actor.mailbox.push_checked(ninth),
            Err(crate::VmError::ResourceExhausted(ResourceLevel::Process))
        );
        assert_eq!(actor.mailbox.allocated_chunks(), 1);

        // Release the quota pin: the tail lock must be clear and a fresh push
        // at the same boundary must allocate chunk 1 and succeed.
        drop(guard);
        let retry = envelope(
            actor,
            &drop_handler,
            &[],
            1000,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        actor.mailbox.push(retry).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 2);
        for seq in 0..mailbox::MAILBOX_CHUNK_SIZE {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert_eq!(actor.mailbox.pop().max_steps, 1000);
        assert_eq!(actor.mailbox.queued(), 0);
    }
    handle.stop(pid2).unwrap();

    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn concurrent_fast_producers_racing_stop_leave_zero_leaks() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 32,
        messages: 1024,
        requests: 32,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();

    for _ in 0..16 {
        let pid = handle.spawn(&module, limits).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let handle = handle.clone();
                let add = add.clone();
                scope.spawn(move || {
                    for i in 0..64i64 {
                        let _ = handle.send(pid, &add, &[i], 4096);
                    }
                });
            }
            std::thread::yield_now();
            let _ = handle.stop(pid);
        });
    }

    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn queued_messages_metric_tracks_pushes_pops_restores_and_retirement_without_scanning() {
    let (vm, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    assert_eq!(handle.metrics().queued_messages, 0);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=10u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
    }
    assert_eq!(handle.metrics().queued_messages, 10);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let first = actor.mailbox.pop_for_claim();
        assert_eq!(handle.shared.queue_gauge.total(), 9);
        actor.mailbox.restore(first);
        assert_eq!(handle.shared.queue_gauge.total(), 10);
        for _ in 0..4 {
            drop(actor.mailbox.pop());
        }
        assert_eq!(handle.shared.queue_gauge.total(), 6);
        // Retiring discards the rest and takes it out of the gauge.
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    assert_eq!(handle.metrics().queued_messages, 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn queued_messages_metric_leaves_the_gauge_when_a_mailbox_is_dropped_with_messages() {
    let (vm, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=5u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
    }
    assert_eq!(handle.shared.queue_gauge.total(), 5);
    // Stopping the actor drops its mailbox together with the 5 queued messages.
    handle.stop(pid).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    assert_eq!(handle.shared.queue_gauge.total(), 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

/// Builds a scheduler with one actor whose message quota is `messages`.
fn mailbox_fixture(messages: u64) -> (ResourceAccount, ResourceAccount, Scheduler, SchedulerPid) {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 4096,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let pid = scheduler
        .handle()
        .spawn(&module(), Resources { messages, ..limits })
        .unwrap();
    (vm, tenant, scheduler, pid)
}

#[test]
fn queued_counts_each_message_once_while_the_owner_stages_a_prefetch_run() {
    let (vm, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=12u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        assert_eq!(actor.mailbox.queued(), 12);
        assert!(!actor.mailbox.owner_is_empty());
        // The first pop moves a prefetch run into the private stash. Neither the
        // claimed message nor the staged ones may be counted twice or dropped.
        let first = actor.mailbox.pop_for_claim();
        assert_eq!(first.max_steps, 1);
        assert_eq!(actor.mailbox.queued(), 11);
        // Putting it back makes it queued again, and first in line.
        actor.mailbox.restore(first);
        assert_eq!(actor.mailbox.queued(), 12);
        for sequence in 1..=12u64 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence);
            assert_eq!(actor.mailbox.queued(), 12 - sequence as usize);
        }
        assert!(actor.mailbox.owner_is_empty());
        assert_eq!(actor.account().used().messages, 0);
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn queued_never_exceeds_what_producers_pushed_minus_what_the_owner_popped() {
    use std::sync::atomic::AtomicUsize;
    const TOTAL: usize = 20_000;
    const WINDOW: usize = 32;
    let (vm, tenant, scheduler, pid) = mailbox_fixture(WINDOW as u64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    let mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let pushed = AtomicUsize::new(0);
    let popped = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Owner: pops everything that arrives.
        scope.spawn(|| {
            while popped.load(Ordering::Acquire) < TOTAL {
                if mailbox.queued() > 0 {
                    drop(mailbox.pop());
                    popped.fetch_add(1, Ordering::Release);
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        // Observer: `queued` is `tail - popped`, so it can never exceed the
        // pushes finished after the read, minus the pops finished before it,
        // plus the one push that may be mid-flight.
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                let popped_before = popped.load(Ordering::Acquire);
                let queued = mailbox.queued();
                let pushed_after = pushed.load(Ordering::Acquire);
                assert!(
                    queued <= pushed_after.saturating_sub(popped_before) + 1,
                    "queued {queued} > pushed {pushed_after} - popped {popped_before} + 1"
                );
            }
        });
        let mut count = 0;
        while count < TOTAL {
            if count - popped.load(Ordering::Acquire) >= WINDOW - 1 {
                std::hint::spin_loop();
                continue;
            }
            let state = handle.shared.lock();
            let actor = state.actor(handle.shared.identity, pid).unwrap();
            let message = envelope_checked(
                actor,
                &handler,
                &[],
                1,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push_checked(message).unwrap();
            drop(state);
            count += 1;
            pushed.store(count, Ordering::Release);
        }
        while popped.load(Ordering::Acquire) < TOTAL {
            std::hint::spin_loop();
        }
        stop.store(true, Ordering::Release);
    });
    assert_eq!(mailbox.queued(), 0);
    {
        let mut state = handle.shared.lock();
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    drop((mailbox, handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn sampled_latency_histograms_fill_while_actors_run_and_wake() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 1 << 16,
        requests: 16,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let pid = handle.spawn(&module, limits).unwrap();
    let add = module.handler("Add").unwrap();
    let idle = |handle: &SchedulerHandle| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot(pid).unwrap();
            if snapshot.queued == 0 && snapshot.owner.is_none() {
                return;
            }
            assert!(Instant::now() < deadline, "actor never went idle");
            std::thread::yield_now();
        }
    };
    // One message at a time to an idle actor: each is an idle-to-runnable
    // transition, of which one in 16 is timed.
    for _ in 0..400 {
        handle.send(pid, &add, &[1], 64).unwrap();
        idle(&handle);
    }
    // A burst: workers run it in batches, of which one in 64 is timed.
    for _ in 0..4000 {
        handle.send(pid, &add, &[1], 64).unwrap();
    }
    idle(&handle);
    let latencies = handle.metrics().latencies;
    assert!(
        latencies.schedule_delay.count > 0,
        "no schedule delay was sampled"
    );
    assert!(
        latencies.execution_slice.count > 0,
        "no execution slice was sampled"
    );
    // Sampling keeps the counts well below the number of messages.
    assert!(latencies.execution_slice.count < 4400);
    // Nothing asked or timed out, so those stay empty.
    assert_eq!(latencies.ask_lifecycle.count, 0);
    assert_eq!(latencies.ask_timeout_lag.count, 0);
    // The per-handler table saw the same sampled slices, under the handler's
    // name.
    let handlers = handle.metrics().handlers;
    let add_row = handlers
        .iter()
        .find(|row| row.handler == "Add")
        .expect("a sampled Add slice");
    assert!(add_row.samples > 0 && add_row.sum_ns > 0 && add_row.max_ns > 0);
    assert!(add_row.samples <= latencies.execution_slice.count);
    assert!(add_row.sum_ns <= latencies.execution_slice.sum_ns);
    drop((handle, scheduler, module, tenant));
    assert_eq!(vm.used(), Resources::default());
}
