use super::*;

#[cfg(test)]
mod payload_tests {
    use super::*;

    #[test]
    fn worker_control_flag_remains_charged_until_its_last_owner_exits() {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant(limits()).unwrap();
        let worker = ScalarWorker::new(&tenant, 1).unwrap();
        let token = worker.preemption.clone();
        drop(worker);
        assert!(tenant.used().bytes > 0);
        token.request();
        drop(token);
        assert_eq!(vm.used(), Resources::default());
    }

    #[test]
    fn reference_completion_waits_for_mailbox_capacity_and_releases_results_when_owner_exits() {
        for reply_type in [
            wings_abi::ValueType::ListRef,
            wings_abi::ValueType::BytesRef,
            wings_abi::ValueType::StringRef,
        ] {
            for owner_exits in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let vm = ResourceAccount::vm(limits);
                let tenant = vm.tenant_accounted(limits).unwrap();
                let mut module = crate::tests::module();
                let data = Arc::get_mut(&mut module.inner).unwrap();
                data.manifest.handlers.push(wings_artifact::Handler {
                    name: "DoneList".into(),
                    reply: None,
                    completion: None,
                    parameters: vec![
                        ("id".into(), wings_abi::ValueType::RequestId),
                        ("status".into(), wings_abi::ValueType::Int),
                        ("value".into(), reply_type),
                    ],
                });
                let mut entries = data.entries.to_vec();
                entries.push(if reply_type == wings_abi::ValueType::ListRef {
                    crate::tests::list_completion
                } else if reply_type == wings_abi::ValueType::StringRef {
                    crate::tests::string_completion
                } else {
                    crate::tests::bytes_completion
                });
                data.entries = entries.into_boxed_slice();
                data.manifest.validate().unwrap();
                let mut worker = ScalarWorker::with_request_capacity(&tenant, 2, 2).unwrap();
                let owner = worker.spawn_with_heap(&module, limits, 1, 4).unwrap();
                let target = worker.spawn_with_heap(&module, limits, 1, 4).unwrap();
                let target_account = worker.actor(target).unwrap().account.clone();
                let target_baseline = target_account.used();
                let retained = if reply_type == wings_abi::ValueType::ListRef {
                    RequestOutcome::ReplyList(
                        crate::IntListReply::copy(&target_account, &[i64::MIN, i64::MAX]).unwrap(),
                    )
                } else if reply_type == wings_abi::ValueType::StringRef {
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
                worker
                    .send(owner, &module.handler("Add").unwrap(), &[0], 128)
                    .unwrap();
                let account = worker.actor(owner).unwrap().account.clone();
                worker.requests[0].pending = Some(PendingRequest {
                    target,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: Some(retained.clone()),
                    publisher: false,
                    result_taken: false,
                    completion: Some(Completion {
                        owner,
                        capability: 17,
                        handler: module.handler("DoneList").unwrap(),
                        budget: 128,
                        charge: account
                            .reserve(Resources {
                                messages: 1,
                                bytes: std::mem::size_of::<Message>() as u64,
                                ..Resources::default()
                            })
                            .unwrap(),
                    }),
                    _charge: account
                        .reserve(Resources {
                            requests: 1,
                            ..Resources::default()
                        })
                        .unwrap(),
                });
                let baseline = vm.used();
                worker.flush_completions();
                assert_eq!(vm.used(), baseline);
                assert!(
                    worker.requests[0]
                        .pending
                        .as_ref()
                        .unwrap()
                        .completion
                        .is_some()
                );
                if owner_exits {
                    worker.stop(owner).unwrap();
                } else {
                    let actor = worker.actor_mut(owner).unwrap();
                    actor.mailbox.slots[actor.mailbox.head].take();
                    actor.mailbox.count = 0;
                    worker.flush_completions();
                    let actor = worker.actor_mut(owner).unwrap();
                    let message = actor.mailbox.slots[actor.mailbox.head].take().unwrap();
                    actor.mailbox.count = 0;
                    assert_eq!(
                        message.arguments[..3],
                        [
                            17,
                            0,
                            ListPayload::encode(
                                0,
                                if reply_type == wings_abi::ValueType::StringRef {
                                    7
                                } else {
                                    2
                                }
                            )
                        ]
                    );
                    if reply_type == wings_abi::ValueType::ListRef {
                        assert!(message.lists.valid(&message.arguments[..3], 4));
                        assert_eq!(message.lists.values[..2], [i64::MIN, i64::MAX]);
                    } else if reply_type == wings_abi::ValueType::StringRef {
                        assert!(message.bytes.valid(&message.arguments[..3], 4));
                        assert_eq!(message.bytes.string_mask, 4);
                        assert_eq!(message.bytes.as_slice(), "中😀".as_bytes());
                    } else {
                        assert!(message.bytes.valid(&message.arguments[..3], 4));
                        assert_eq!(message.bytes.as_slice(), [0, 255]);
                        assert!(message.bytes.data.is_empty());
                    }
                }
                assert!(worker.requests[0].pending.is_none());
                assert!(target_account.used().bytes > target_baseline.bytes);
                drop(retained);
                assert_eq!(target_account.used(), target_baseline);
                drop((worker, target_account, account, tenant));
                assert_eq!(vm.used(), Resources::default());
            }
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
            (*context).output = wings_abi::ScalarOutput {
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
            (*context).output = wings_abi::ScalarOutput {
                state: *arguments.add(1) * 100 + *arguments.add(2),
                reply: 0,
            };
        }
        wings_abi::STATUS_OK
    }

    #[test]
    fn copy_request_protocol_rejects_mismatches_before_admission_and_canonicalizes_failure() {
        use wings_abi::ValueType;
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
                        processes: 4,
                        messages: 8,
                        requests: 4,
                    };
                    let vm = ResourceAccount::vm(limits);
                    let tenant = vm.tenant_accounted(limits).unwrap();
                    let mut module = crate::tests::module();
                    let data = Arc::get_mut(&mut module.inner).unwrap();
                    data.manifest.handlers[2].reply = Some(reply);
                    data.manifest.handlers.push(wings_artifact::Handler {
                        name: "Completed".into(),
                        reply: None,
                        completion: None,
                        parameters: vec![
                            ("id".into(), ValueType::RequestId),
                            ("status".into(), ValueType::Int),
                            ("value".into(), callback),
                        ],
                    });
                    let mut entries = data.entries.to_vec();
                    if corrupt {
                        entries[2] = invalid_scalar_reply;
                    } else if reply == ValueType::ListRef {
                        entries[2] = crate::tests::list_reply;
                    } else if reply == ValueType::StringRef {
                        entries[2] = crate::tests::string_reply;
                    } else if reply == ValueType::BytesRef {
                        entries[2] = crate::tests::bytes_reply;
                    }
                    entries.push(if callback == ValueType::ListRef {
                        crate::tests::list_completion
                    } else if callback == ValueType::StringRef {
                        crate::tests::string_completion
                    } else if callback == ValueType::BytesRef {
                        crate::tests::bytes_completion
                    } else {
                        scalar_completion
                    });
                    data.entries = entries.into_boxed_slice();
                    data.manifest.validate().unwrap();
                    let mut worker = ScalarWorker::with_request_capacity(&tenant, 2, 2).unwrap();
                    let owner = worker.spawn_with_heap(&module, limits, 1, 4).unwrap();
                    let target = worker.spawn_with_heap(&module, limits, 1, 4).unwrap();
                    worker
                        .send(owner, &module.handler("Add").unwrap(), &[0], 128)
                        .unwrap();
                    let actor = worker.actor_mut(owner).unwrap();
                    let message = actor.mailbox.slots[actor.mailbox.head].take().unwrap();
                    actor.mailbox.count = 0;
                    actor.active = Some(ActiveMessage { message });
                    let baseline = vm.used();
                    let effect = crate::execution::ProcessEffect {
                        operation: wings_abi::EFFECT_REQUEST,
                        target: worker.actor(target).unwrap().capability,
                        handler: 2,
                        arguments: crate::message_values::MessageArguments::default(),
                        callback: 8,
                        timeout_ms: 60000,
                        lists: ListPayload::default(),
                        bytes: BytePayload::default(),
                    };
                    let result = worker.language_request(owner, effect);
                    if callback != reply {
                        assert!(result.is_err());
                        assert_eq!(vm.used(), baseline);
                        assert_eq!(worker.queued(owner).unwrap(), 0);
                        assert_eq!(worker.queued(target).unwrap(), 0);
                    } else {
                        assert!(result.unwrap() > 0);
                        worker.actor_mut(owner).unwrap().active.take();
                        for _ in 0..8 {
                            worker.tick(128).unwrap();
                        }
                        assert_eq!(
                            worker.committed_state(owner).unwrap(),
                            if corrupt { 300 } else { 0 }
                        );
                        if corrupt {
                            assert!(worker.committed_state(target).is_err());
                            let exit = worker.last_exit().unwrap();
                            assert_eq!(exit.committed_state, Some(0));
                            assert_eq!(
                                exit.execution.fault,
                                Some(
                                    if matches!(
                                        reply,
                                        ValueType::ListRef
                                            | ValueType::BytesRef
                                            | ValueType::StringRef
                                    ) {
                                        crate::ExecutionFault::InvalidRoot
                                    } else {
                                        crate::ExecutionFault::InvalidOutput
                                    }
                                )
                            );
                        }
                        assert_eq!(vm.used().requests, 0);
                        assert_eq!(vm.used().messages, 0);
                    }
                    drop((worker, tenant));
                    assert_eq!(vm.used(), Resources::default());
                }
            }
        }
    }

    #[test]
    fn typed_host_queues_keep_copies_and_request_tickets_through_cancel_and_rejection() {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 8,
            requests: 4,
        };
        let vm = ResourceAccount::vm(limits);
        let tenant = vm.tenant_accounted(limits).unwrap();
        let mut module = crate::tests::module();
        let manifest = &mut Arc::get_mut(&mut module.inner).unwrap().manifest;
        for index in [0, 1] {
            manifest.handlers[index].parameters =
                vec![("value".into(), wings_abi::ValueType::BytesRef)];
        }
        let mut worker = ScalarWorker::with_request_capacity(&tenant, 1, 1).unwrap();
        let pid = worker
            .spawn_with_heap(
                &module,
                Resources {
                    bytes: 8 << 20,
                    ..limits
                },
                2,
                4,
            )
            .unwrap();
        let store = module.handler("Add").unwrap();
        let query = module.handler("Bump").unwrap();
        let baseline = vm.used();
        for (handler, request) in [
            (&store, true),
            (&query, false),
            (&crate::tests::module().handler("Add").unwrap(), false),
        ] {
            let result = if request {
                worker
                    .request_values(
                        pid,
                        handler,
                        &[MessageValue::Bytes(&[17; 8])],
                        32,
                        Duration::from_secs(60),
                    )
                    .map(|_| ())
            } else {
                worker.send_values(pid, handler, &[MessageValue::Bytes(&[17; 8])], 32)
            };
            assert!(result.is_err());
            assert_eq!(vm.used(), baseline);
        }
        assert!(
            worker
                .send_values(pid, &store, &[MessageValue::Int(0)], 32)
                .is_err()
        );
        assert!(worker.send(pid, &store, &[0], 32).is_err());
        assert_eq!(vm.used(), baseline);
        let account = worker.actor(pid).unwrap().account.clone();
        let fill = account
            .reserve(Resources {
                bytes: account.limit().bytes - account.used().bytes - 8,
                ..Resources::default()
            })
            .unwrap();
        let filled = vm.used();
        assert!(
            worker
                .send_values(pid, &store, &[MessageValue::Bytes(&[17; 8])], 32)
                .is_err()
        );
        assert!(
            worker
                .request_values(
                    pid,
                    &query,
                    &[MessageValue::Bytes(&[17; 8])],
                    32,
                    Duration::from_secs(60)
                )
                .is_err()
        );
        assert_eq!(vm.used(), filled);
        drop((fill, account));
        assert_eq!(vm.used(), baseline);
        let mut source = [17; 8];
        worker
            .send_values(pid, &store, &[MessageValue::Bytes(&source)], 32)
            .unwrap();
        source.fill(99);
        let request = worker
            .request_values(
                pid,
                &query,
                &[MessageValue::Bytes(&source)],
                32,
                Duration::from_secs(60),
            )
            .unwrap();
        worker.cancel_request(request).unwrap();
        assert_eq!(
            worker.take_reply(request).unwrap(),
            Some(RequestOutcome::Cancelled)
        );
        assert!(worker.take_reply(request).is_err());
        let actor = worker.actor(pid).unwrap();
        assert_eq!(actor.mailbox.slots[0].as_ref().unwrap().bytes.data, [17; 8]);
        assert_eq!(actor.mailbox.slots[1].as_ref().unwrap().bytes.data, [99; 8]);
        assert_eq!(actor.account.used().requests, 1);
        assert_eq!(actor.account.used().messages, 2);
        let full = vm.used();
        assert!(
            worker
                .send_values(pid, &store, &[MessageValue::Bytes(&source)], 32)
                .is_err()
        );
        assert!(
            worker
                .request_values(
                    pid,
                    &query,
                    &[MessageValue::Bytes(&source)],
                    32,
                    Duration::from_secs(60)
                )
                .is_err()
        );
        assert_eq!(vm.used(), full);
        let mailbox = &mut worker.actor_mut(pid).unwrap().mailbox;
        let removed = mailbox.slots[mailbox.head].take();
        mailbox.head = (mailbox.head + 1) % mailbox.slots.len();
        mailbox.count -= 1;
        drop(removed);
        let full_request = vm.used();
        assert_eq!(
            worker
                .request_values(
                    pid,
                    &query,
                    &[MessageValue::Bytes(&source)],
                    32,
                    Duration::from_secs(60)
                )
                .err()
                .unwrap(),
            "request_table_full"
        );
        assert_eq!(vm.used(), full_request);
        worker.stop(pid).unwrap();
        assert_eq!(vm.used().requests, 0);
        let replacement = worker.spawn_with_heap(&module, limits, 2, 4).unwrap();
        assert_ne!(pid, replacement);
        let replaced = vm.used();
        assert!(
            worker
                .send_values(pid, &store, &[MessageValue::Bytes(&source)], 32)
                .is_err()
        );
        assert_eq!(vm.used(), replaced);
        drop((worker, tenant));
        assert_eq!(vm.used(), Resources::default());
    }

    fn limits() -> Resources {
        Resources {
            bytes: 16 << 20,
            processes: 4,
            messages: 8,
            requests: 8,
        }
    }

    fn module() -> ScalarModule {
        let mut module = crate::tests::module();
        let manifest = &mut Arc::get_mut(&mut module.inner).unwrap().manifest;
        manifest.handlers[0].parameters = vec![("data".into(), wings_abi::ValueType::BytesRef)];
        manifest.handlers[0].reply = None;
        module
    }

    #[test]
    fn queued_bytes_move_charge_reject_full_and_return_storage_on_stop() {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant_accounted(limits()).unwrap();
        let source = tenant.process_accounted(limits()).unwrap();
        let module = module();
        let handler = module.handler(&module.manifest().handlers[0].name).unwrap();
        let mut worker = ScalarWorker::new(&tenant, 1).unwrap();
        let pid = worker.spawn_with_heap(&module, limits(), 1, 4).unwrap();
        let baseline = worker.resources(pid).unwrap();
        let mut bytes = BytePayload::new(&source, 1, 8).unwrap();
        bytes.data.extend_from_slice(b"abcdefgh");
        let before_publish = vm.used();
        worker
            .enqueue_payload(
                pid,
                &handler,
                &[ListPayload::encode(0, 8)],
                4096,
                None,
                &ListPayload::default(),
                bytes,
            )
            .unwrap();
        assert_eq!(source.used().bytes, 0);
        assert_eq!(
            worker.resources(pid).unwrap().bytes,
            baseline.bytes + 8 + std::mem::size_of::<Message>() as u64
        );
        assert_eq!(
            vm.used().bytes,
            before_publish.bytes + std::mem::size_of::<Message>() as u64
        );
        let full = vm.used();
        let mut rejected = BytePayload::new(&source, 1, 1).unwrap();
        rejected.data.push(9);
        assert!(
            worker
                .enqueue_payload(
                    pid,
                    &handler,
                    &[ListPayload::encode(0, 1)],
                    4096,
                    None,
                    &ListPayload::default(),
                    rejected
                )
                .is_err()
        );
        assert_eq!(vm.used(), full);
        assert_eq!(source.used(), Resources::default());
        let queued = worker.actor(pid).unwrap().mailbox.slots[0]
            .as_ref()
            .unwrap();
        assert_eq!(queued.bytes.data, b"abcdefgh");
        worker.stop(pid).unwrap();
        assert_eq!(tenant.used().messages, 0);
        drop((worker, source, tenant));
        assert_eq!(vm.used(), Resources::default());
    }

    #[test]
    fn rejected_byte_transfer_and_execution_preparation_do_not_lose_payloads() {
        let vm = ResourceAccount::vm(limits());
        let tenant = vm.tenant_accounted(limits()).unwrap();
        let source = tenant.process_accounted(limits()).unwrap();
        let module = module();
        let handler = module.handler(&module.manifest().handlers[0].name).unwrap();
        let mut worker = ScalarWorker::new(&tenant, 1).unwrap();
        let mut quota = limits();
        quota.bytes = 1 << 20;
        let pid = worker.spawn_with_heap(&module, quota, 1, 4).unwrap();
        let account = worker.actor(pid).unwrap().account.clone();
        let filler = account
            .reserve(Resources {
                bytes: quota.bytes - account.used().bytes,
                ..Resources::default()
            })
            .unwrap();
        let baseline = vm.used();
        let mut rejected = BytePayload::new(&source, 1, 8).unwrap();
        rejected.data.extend_from_slice(b"abcdefgh");
        assert!(
            worker
                .enqueue_payload(
                    pid,
                    &handler,
                    &[ListPayload::encode(0, 8)],
                    4096,
                    None,
                    &ListPayload::default(),
                    rejected
                )
                .is_err()
        );
        assert_eq!(vm.used(), baseline);
        assert_eq!(worker.queued(pid).unwrap(), 0);
        drop(filler);
        let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
        let bound = pool.for_process(&account).unwrap();
        let busy = bound.acquire().unwrap();
        let mut retained = BytePayload::new(&account, 1, 8).unwrap();
        retained.data.extend_from_slice(b"abcdefgh");
        let baseline = vm.used();
        let actor = worker.actor_mut(pid).unwrap();
        assert!(
            actor
                .task
                .start_kind(
                    &handler,
                    &[ListPayload::encode(0, 8)],
                    4096,
                    || (CancellationToken::default(), PreemptionToken::default()),
                    &bound,
                    false,
                    &ListPayload::default(),
                    &mut retained
                )
                .is_err()
        );
        assert!(retained.valid(&[ListPayload::encode(0, 8)], 1));
        assert_eq!(vm.used(), baseline);
        assert!(!actor.task.is_active());
        drop(busy);
        actor
            .task
            .start_kind(
                &handler,
                &[ListPayload::encode(0, 8)],
                4096,
                || (CancellationToken::default(), PreemptionToken::default()),
                &bound,
                false,
                &ListPayload::default(),
                &mut retained,
            )
            .unwrap();
        assert_eq!(retained.mask, 0);
        assert!(actor.task.is_active());
        drop((worker, retained, bound, pool, account, source, tenant));
        assert_eq!(vm.used(), Resources::default());
    }
}

#[cfg(test)]
mod wait_tests {
    use super::*;

    #[test]
    fn worker_notifier_retains_wait_charge_until_its_last_owner_exits() {
        let limit = Resources {
            bytes: 16 << 20,
            ..Resources::default()
        };
        let vm = ResourceAccount::vm(limit);
        let tenant = vm.tenant(limit).unwrap();
        let mut worker = ScalarWorker::new(&tenant, 1).unwrap();
        worker.enable_wait().unwrap();
        let notifier = worker.idle_wait.as_ref().unwrap().parker.notifier();
        let cloned = notifier.clone();
        drop((worker, notifier));
        assert_eq!(tenant.used().bytes, 4096);
        cloned.notify().unwrap();
        std::thread::spawn(move || drop(cloned)).join().unwrap();
        assert_eq!(tenant.used(), Resources::default());
    }

    #[test]
    fn pending_without_ready_work_fixture_uses_earliest_deadline_once() {
        let limit = Resources {
            bytes: 16 << 20,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        let vm = ResourceAccount::vm(limit);
        let tenant = vm.tenant(limit).unwrap();
        let mut worker = ScalarWorker::with_request_capacity(&tenant, 1, 2).unwrap();
        worker.enable_wait().unwrap();
        let early = Instant::now() + Duration::from_millis(2);
        for (index, deadline) in [early, early + Duration::from_secs(60)]
            .into_iter()
            .enumerate()
        {
            worker.requests[index].pending = Some(PendingRequest {
                target: worker.pid(0),
                deadline,
                outcome: None,
                completion: None,
                result_taken: false,
                publisher: false,
                _charge: tenant
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap(),
            });
        }
        assert_eq!(
            worker.wait(Duration::from_secs(1)).unwrap(),
            WorkerWait::Deadline
        );
        assert!(Instant::now() >= early);
        assert_eq!(worker.wait(Duration::ZERO).unwrap(), WorkerWait::TimedOut);
        let request = RequestId {
            worker: worker.identity,
            slot: 0,
            generation: worker.requests[0].generation,
        };
        assert_eq!(
            worker.take_reply(request).unwrap(),
            Some(RequestOutcome::TimedOut)
        );
        assert!(
            worker.requests[1]
                .pending
                .as_ref()
                .unwrap()
                .outcome
                .is_none()
        );
        let start = Instant::now();
        assert_eq!(
            worker.wait(Duration::from_millis(2)).unwrap(),
            WorkerWait::TimedOut
        );
        assert!(start.elapsed() >= Duration::from_millis(2));
        drop(worker);
        assert_eq!(vm.used(), Resources::default());
    }
}
