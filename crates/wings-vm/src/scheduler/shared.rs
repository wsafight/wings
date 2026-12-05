use super::ready::WakeSignal;
use super::*;

impl Shared {
    pub(super) fn effect(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        budget: u64,
        _pool: &StackPool,
    ) -> (u32, i64) {
        if matches!(
            effect.operation,
            wings_abi::EFFECT_SPAWN_SELF | wings_abi::EFFECT_SPAWN_ACTOR
        ) && effect.arguments.is_empty()
        {
            let options = {
                let state = self.lock();
                let spawn_module = if effect.operation == wings_abi::EFFECT_SPAWN_SELF {
                    state
                        .actor(self.identity, pid)
                        .ok()
                        .map(|actor| actor.module().clone())
                } else {
                    state
                        .modules
                        .as_ref()
                        .and_then(|(mods, _)| mods.get(effect.handler).cloned())
                };
                state
                    .actor(self.identity, pid)
                    .ok()
                    .filter(|actor| !actor.stopping && !state.closed)
                    .zip(spawn_module)
                    .map(|(actor, target_mod)| {
                        (
                            target_mod,
                            actor.account().limit(),
                            actor.mailbox.capacity(),
                            actor.heap_records(),
                        )
                    })
            };
            let Some((module, limits, capacity, heap)) = options else {
                return (wings_abi::STATUS_SPAWN_REJECTED, 0);
            };
            let handle = SchedulerHandle {
                shared: self.clone(),
            };
            return match handle.spawn_with_options(&module, limits, capacity, heap, None, None) {
                Ok(child) => match self.lock().actor(self.identity, child) {
                    Ok(actor) => (wings_abi::STATUS_OK, actor.capability()),
                    Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
                },
                Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
            };
        }
        if matches!(
            effect.operation,
            wings_abi::EFFECT_SEND_AFTER_SELF | wings_abi::EFFECT_SEND_AFTER
        ) && !self.run_queues.closed.load(Ordering::Acquire)
        {
            return self.execute_send_after_fast(pid, effect, budget);
        }
        let mut maybe_effect = Some(effect);
        if let Some(fast_res) =
            self.try_process_request_or_cancel_fast(pid, &mut maybe_effect, budget)
        {
            return fast_res;
        }
        let effect = maybe_effect.expect("unconsumed slow-path effect");
        let mut drain_timers_after = false;
        let mut state = self.lock();
        if state.closed || state.actor_checked(self.identity, pid).is_err() {
            return (wings_abi::STATUS_CANCELLED, 0);
        }
        let mut wake = WakeSignal::NONE;
        let result: Result<i64, crate::VmError> = (|| {
            let actor = state.actor_checked(self.identity, pid)?;
            if actor.stopping {
                return Err(crate::VmError::StalePid);
            }
            let module = actor.module().clone();
            match effect.operation {
                wings_abi::EFFECT_SELF_PID if effect.arguments.is_empty() => Ok(actor.capability()),
                wings_abi::EFFECT_CANCEL_REQUEST => {
                    state.cancel(pid, effect.target)?;
                    wake = state.wake_all_parked();
                    Ok(0)
                }
                wings_abi::EFFECT_MONITOR => {
                    if !effect.arguments.is_empty()
                        || effect.target <= 0
                        || state.monitor_count >= MAX_MONITORS
                    {
                        return Err(crate::VmError::InvalidArguments(
                            "invalid monitor target or capacity",
                        ));
                    }
                    let handler = module.handler_by_index(effect.handler)?;
                    let schema = handler.schema();
                    if schema.is_completion()
                        || schema.reply.is_some()
                        || schema.parameters.len() != 2
                        || schema.parameters[0].1 != wings_abi::ValueType::Pid
                        || schema.parameters[1].1 != wings_abi::ValueType::Int
                    {
                        return Err(crate::VmError::InvalidHandler);
                    }
                    let owner = state.actor_checked(self.identity, pid)?;
                    let envelope_charge = owner
                        .account()
                        .reserve_envelope(std::mem::size_of::<Envelope>() as u64)?;
                    let node_charge = owner.account().reserve_checked(Resources {
                        bytes: std::mem::size_of::<MonitorEntry>() as u64,
                        ..Resources::default()
                    })?;
                    let live_target = state.target(self.identity, effect.target).ok();
                    let reason = if live_target.is_some() {
                        None
                    } else {
                        Some(state.lookup_recent_exit(effect.target).unwrap_or(-1))
                    };
                    let fast_eligible = handler.fast_meta().fast_scalar();
                    let mut entry = Box::new(MonitorEntry {
                        owner: pid,
                        target_capability: effect.target,
                        handler_index: handler.index,
                        fast_eligible,
                        max_steps: budget,
                        reason,
                        envelope_charge,
                        _node_charge: node_charge,
                        next: None,
                    });
                    if let Some(target_pid) = live_target {
                        let target_slot = &mut state.slots[target_pid.slot as usize];
                        entry.next = target_slot.monitors.take();
                        target_slot.monitors = Some(entry);
                        if let Some(owner_actor) = state.slots[pid.slot as usize].actor.as_mut() {
                            owner_actor.owned_monitors += 1;
                        }
                    } else {
                        let head = &mut state.pending_monitors;
                        entry.next = head.take();
                        *head = Some(entry);
                    }
                    state.monitor_count += 1;
                    if reason.is_some() {
                        wake = state.maintain(self.identity);
                    }
                    Ok(0)
                }
                wings_abi::EFFECT_SEND
                | wings_abi::EFFECT_SEND_SELF
                | wings_abi::EFFECT_SEND_ACTOR
                | wings_abi::EFFECT_SEND_AFTER_SELF
                | wings_abi::EFFECT_SEND_AFTER
                | wings_abi::EFFECT_SEND_AFTER_ACTOR
                | wings_abi::EFFECT_REQUEST
                | wings_abi::EFFECT_REQUEST_ACTOR => {
                    let is_request = matches!(
                        effect.operation,
                        wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR
                    );
                    let is_after = matches!(
                        effect.operation,
                        wings_abi::EFFECT_SEND_AFTER_SELF
                            | wings_abi::EFFECT_SEND_AFTER
                            | wings_abi::EFFECT_SEND_AFTER_ACTOR
                    );
                    let is_cross_actor = matches!(
                        effect.operation,
                        wings_abi::EFFECT_SEND_ACTOR
                            | wings_abi::EFFECT_SEND_AFTER_ACTOR
                            | wings_abi::EFFECT_REQUEST_ACTOR
                    );
                    let target = if matches!(
                        effect.operation,
                        wings_abi::EFFECT_SEND_SELF | wings_abi::EFFECT_SEND_AFTER_SELF
                    ) {
                        pid
                    } else {
                        state.target(self.identity, effect.target)?
                    };
                    let (target_module, handler_idx) = if is_cross_actor {
                        let (actor_idx, h_idx) = wings_abi::decode_actor_handler(effect.handler);
                        let reg_mod = state
                            .modules
                            .as_ref()
                            .and_then(|(mods, _)| mods.get(actor_idx).cloned())
                            .ok_or(crate::VmError::InvalidHandler)?;
                        (reg_mod, h_idx)
                    } else {
                        (module.clone(), effect.handler)
                    };
                    let target_actor = state.actor_checked(self.identity, target)?;
                    let handler = target_module.handler_by_index(handler_idx)?;
                    let schema = handler.schema();
                    let arguments = effect.arguments.as_slice();
                    validate_checked(
                        target_actor,
                        &handler,
                        arguments,
                        false,
                        &effect.lists,
                        &effect.bytes,
                    )?;
                    if is_after {
                        if schema.reply.is_some()
                            || !(0..=86_400_000).contains(&effect.timeout_ms)
                            || !self.timers.try_reserve_slot(MAX_TIMERS)
                        {
                            return Err(crate::VmError::InvalidArguments(
                                "invalid send_after parameters or timer capacity",
                            ));
                        }
                        let Some(deadline) = Instant::now()
                            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
                        else {
                            self.timers.release_slot();
                            return Err(crate::VmError::InvalidArguments(
                                "timer deadline overflow",
                            ));
                        };
                        let node_bytes = std::mem::size_of::<ScheduledTimer>()
                            .saturating_sub(std::mem::size_of::<Envelope>());
                        let node_charge = match target_actor.account().reserve_checked(Resources {
                            bytes: node_bytes as u64,
                            ..Resources::default()
                        }) {
                            Ok(charge) => charge,
                            Err(err) => {
                                self.timers.release_slot();
                                return Err(err);
                            }
                        };
                        let message = match delayed_envelope_checked(
                            target_actor,
                            &handler,
                            arguments,
                            budget,
                            effect.lists,
                            effect.bytes,
                            Reply::NONE,
                        ) {
                            Ok(message) => message,
                            Err(err) => {
                                self.timers.release_slot();
                                return Err(err);
                            }
                        };
                        let (inserted_at_head, _next_deadline) = self.timers.push_admitted(
                            target,
                            deadline,
                            message,
                            target_actor.account().clone(),
                            self.replies.clone(),
                            node_charge,
                        );
                        self.publish_next_deadline();
                        if effect.timeout_ms == 0 {
                            drain_timers_after = true;
                        } else if inserted_at_head && effect.timeout_ms <= 1 {
                            wake = state.wake_all_parked();
                        }
                        return Ok(0);
                    }
                    if !is_request {
                        if schema.reply.is_some() {
                            return Err(crate::VmError::InvalidHandler);
                        }
                        let message = envelope_checked(
                            target_actor,
                            &handler,
                            arguments,
                            budget,
                            effect.lists,
                            effect.bytes,
                            false,
                            Reply::NONE,
                        )?;
                        state
                            .actor_mut_checked(self.identity, target)?
                            .mailbox
                            .push_checked(message)?;
                        wake = state.enqueue(target);
                        return Ok(0);
                    }
                    if !schema.reply.is_some_and(|ty| ty.is_supported_reply())
                        || !(0..=86_400_000).contains(&effect.timeout_ms)
                    {
                        return Err(crate::VmError::InvalidHandler);
                    }
                    let callback = module.handler_by_index(effect.callback)?;
                    let valid_callback = match (callback.schema().completion_reply(), schema.reply)
                    {
                        (Some(cb_ty), Some(rep_ty)) => wings_abi::equivalent_types(
                            &module.manifest().records,
                            cb_ty,
                            &target_module.manifest().records,
                            rep_ty,
                        ),
                        _ => false,
                    };
                    if !valid_callback {
                        return Err(crate::VmError::InvalidHandler);
                    }
                    let (index, generation) = self
                        .requests
                        .claim_slot(requests::thread_request_hint())
                        .ok_or(crate::VmError::RequestTableFull)?;
                    let slow_res: Result<i64, crate::VmError> = (|| {
                        let owner = state.actor_checked(self.identity, pid)?;
                        let owner_account = owner.account().clone();
                        let request_charge = owner_account.reserve_checked(Resources {
                            requests: 1,
                            ..Resources::default()
                        })?;
                        let list_overflow = match callback.schema().completion_reply() {
                            Some(wings_abi::ValueType::ListRef)
                            | Some(wings_abi::ValueType::RecordRef(_)) => {
                                ListPayload::max_overflow_bytes()
                            }
                            _ => 0,
                        };
                        let completion_charge = owner_account.reserve_checked(Resources {
                            messages: 1,
                            bytes: std::mem::size_of::<Envelope>() as u64
                                + MessageArguments::overflow_bytes(
                                    callback.schema().parameters.len(),
                                )
                                + list_overflow,
                            ..Resources::default()
                        })?;
                        let capability = wings_abi::encode_request_capability(
                            self.identity,
                            index as u32,
                            generation,
                        )
                        .ok_or(crate::VmError::InvalidCapability)?;
                        let key = RequestKey {
                            slot: index as u32,
                            generation,
                        };
                        let target_actor = state.actor_checked(self.identity, target)?;
                        let message = envelope_checked(
                            target_actor,
                            &handler,
                            arguments,
                            budget,
                            effect.lists,
                            effect.bytes,
                            false,
                            Reply::language(key),
                        )?;
                        let deadline = Instant::now()
                            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
                            .ok_or(crate::VmError::InvalidArguments(
                                "request deadline overflow",
                            ))?;
                        let pending = Pending {
                            owner: pid,
                            target,
                            capability,
                            deadline,
                            outcome: None,
                            publisher: true,
                            delivering: false,
                            owner_retired: false,
                            completion: Some(Completion {
                                owner_account,
                                handler: callback,
                                max_steps: budget,
                                charge: completion_charge,
                            }),
                            _charge: request_charge,
                        };
                        state
                            .actor_mut_checked(self.identity, target)?
                            .mailbox
                            .push_checked(message)?;
                        let _ = self.requests.activate_claim(index, pending);
                        wake = state.enqueue(target);
                        if effect.timeout_ms == 0 {
                            drain_timers_after = true;
                        } else if effect.timeout_ms < 50 {
                            wake = wake.combine(state.wake_all_parked());
                        }
                        Ok(capability)
                    })();
                    if slow_res.is_err() {
                        self.requests.abort_claim(index);
                    }
                    slow_res
                }
                _ => Err(crate::VmError::InvalidHandler),
            }
        })();
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
        if drain_timers_after {
            self.drain_due_timers(Instant::now());
        }
        match result {
            Ok(value) => (wings_abi::STATUS_OK, value),
            Err(_) => (
                match effect.operation {
                    wings_abi::EFFECT_REQUEST
                    | wings_abi::EFFECT_REQUEST_ACTOR
                    | wings_abi::EFFECT_CANCEL_REQUEST
                    | wings_abi::EFFECT_MONITOR => wings_abi::STATUS_REQUEST_REJECTED,
                    wings_abi::EFFECT_SEND
                    | wings_abi::EFFECT_SEND_ACTOR
                    | wings_abi::EFFECT_SEND_SELF
                    | wings_abi::EFFECT_SEND_AFTER_SELF
                    | wings_abi::EFFECT_SEND_AFTER
                    | wings_abi::EFFECT_SEND_AFTER_ACTOR => wings_abi::STATUS_SEND_REJECTED,
                    _ => wings_abi::STATUS_INVALID_CONTROL,
                },
                0,
            ),
        }
    }

    fn execute_send_after_fast(
        &self,
        pid: SchedulerPid,
        mut effect: crate::execution::ProcessEffect,
        budget: u64,
    ) -> (u32, i64) {
        if !(0..=86_400_000).contains(&effect.timeout_ms) {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        }
        let target = if effect.operation == wings_abi::EFFECT_SEND_AFTER_SELF {
            pid
        } else {
            let Some((slot, generation)) =
                wings_abi::decode_capability(self.identity, effect.target)
            else {
                return (wings_abi::STATUS_SEND_REJECTED, 0);
            };
            SchedulerPid {
                scheduler: self.identity,
                slot: slot as u32,
                generation,
            }
        };
        let Some(sender_slot) = self.fast_slots.get(pid.slot as usize) else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let Some(sender_module) =
            sender_slot.with_mailbox(pid.generation, self.fast_slot_contention(), |mailbox| {
                (!mailbox.inner.stopping.load(Ordering::Acquire))
                    .then(|| mailbox.inner.module.clone())
            })
        else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let Some(sender_module) = sender_module else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let Ok(handler) = sender_module.handler_by_index(effect.handler) else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let schema = handler.schema();
        if schema.is_completion() || schema.reply.is_some() {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        }
        let arguments = effect.arguments.as_slice();
        if crate::message_values::validate_message_payload(
            &schema.parameters,
            arguments,
            false,
            true,
            &effect.lists,
            &effect.bytes,
        )
        .is_err()
        {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        }
        let Some(deadline) =
            Instant::now().checked_add(Duration::from_millis(effect.timeout_ms as u64))
        else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let Some(target_slot) = self.fast_slots.get(target.slot as usize) else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        let mut lists = std::mem::take(&mut effect.lists);
        let mut bytes = std::mem::take(&mut effect.bytes);
        let pushed =
            target_slot.with_mailbox(target.generation, self.fast_slot_contention(), |mailbox| {
                if self.run_queues.closed.load(Ordering::Acquire)
                    || mailbox.inner.stopping.load(Ordering::Acquire)
                    || mailbox.is_retired()
                    || !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner)
                {
                    return Err(());
                }
                if !self.timers.try_reserve_slot(MAX_TIMERS) {
                    return Err(());
                }
                let node_bytes = std::mem::size_of::<ScheduledTimer>()
                    .saturating_sub(std::mem::size_of::<Envelope>());
                let node_charge = match mailbox.inner.account.reserve_checked(Resources {
                    bytes: node_bytes as u64,
                    ..Resources::default()
                }) {
                    Ok(charge) => charge,
                    Err(_) => {
                        self.timers.release_slot();
                        return Err(());
                    }
                };
                let mut local_bytes = std::mem::take(&mut bytes);
                let local_lists = std::mem::take(&mut lists);
                if local_bytes
                    .transfer_checked(&mailbox.inner.account)
                    .is_err()
                {
                    self.timers.release_slot();
                    return Err(());
                }
                let charge_bytes = match mailbox.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.len())
                        + local_lists.overflow_bytes(),
                ) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        self.timers.release_slot();
                        return Err(());
                    }
                };
                let fast_eligible = envelope_fast_eligible(&handler, &local_lists, &local_bytes);
                let Ok(envelope) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments,
                    budget,
                    box_envelope_payload(local_lists, local_bytes),
                    Reply::NONE,
                    charge_bytes,
                    true,
                    false,
                ) else {
                    mailbox
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    self.timers.release_slot();
                    return Err(());
                };
                Ok(self.timers.push_admitted(
                    target,
                    deadline,
                    envelope,
                    mailbox.inner.account.clone(),
                    self.replies.clone(),
                    node_charge,
                ))
            });
        let Some(Ok((inserted_at_head, _next_deadline))) = pushed else {
            return (wings_abi::STATUS_SEND_REJECTED, 0);
        };
        self.publish_next_deadline();
        if effect.timeout_ms == 0 {
            self.drain_due_timers(Instant::now());
        } else if inserted_at_head && effect.timeout_ms <= 1 {
            WakeSignal::ALL.fire(&self.run_queues.changed);
        }
        (wings_abi::STATUS_OK, 0)
    }
}
