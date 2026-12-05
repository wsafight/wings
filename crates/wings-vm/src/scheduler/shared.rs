use super::ready::WakeSignal;
use super::*;

impl Shared {
    pub(super) fn effect(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        budget: u64,
        pool: &StackPool,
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
                        .map(|actor| actor.module.clone())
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
                            actor.account.limit(),
                            actor.mailbox.capacity(),
                            actor.heap_records,
                        )
                    })
            };
            let Some((module, limits, capacity, heap)) = options else {
                return (wings_abi::STATUS_SPAWN_REJECTED, 0);
            };
            let handle = SchedulerHandle {
                shared: self.clone(),
            };
            return match handle.spawn_with_options(
                &module,
                limits,
                capacity,
                heap,
                Some(pool),
                None,
            ) {
                Ok(child) => match self.lock().actor(self.identity, child) {
                    Ok(actor) => (wings_abi::STATUS_OK, actor.capability),
                    Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
                },
                Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
            };
        }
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
            let module = actor.module.clone();
            match effect.operation {
                wings_abi::EFFECT_SELF_PID if effect.arguments.is_empty() => Ok(actor.capability),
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
                        .account
                        .reserve_envelope(std::mem::size_of::<Envelope>() as u64)?;
                    let node_charge = owner.account.reserve_checked(Resources {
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
                            || state.timers.len() >= MAX_TIMERS
                        {
                            return Err(crate::VmError::InvalidArguments(
                                "invalid send_after parameters or timer capacity",
                            ));
                        }
                        let deadline = Instant::now()
                            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
                            .ok_or(crate::VmError::InvalidArguments("timer deadline overflow"))?;
                        let node_bytes = std::mem::size_of::<ScheduledTimer>()
                            .saturating_sub(std::mem::size_of::<Envelope>());
                        let node_charge = target_actor.account.reserve_checked(Resources {
                            bytes: node_bytes as u64,
                            ..Resources::default()
                        })?;
                        let message = delayed_envelope_checked(
                            target_actor,
                            &handler,
                            arguments,
                            budget,
                            effect.lists,
                            effect.bytes,
                            Reply::None,
                        )?;
                        let inserted_at_head = state
                            .timers
                            .next_deadline()
                            .is_none_or(|head| deadline < head);
                        let seq = state.timer_seq;
                        state.timer_seq = state.timer_seq.wrapping_add(1);
                        state.timers.push(TimerEntry(Box::new(ScheduledTimer {
                            target,
                            deadline,
                            seq,
                            envelope: message,
                            _node_charge: node_charge,
                        })));
                        if let Some(target_actor) = state.slots[target.slot as usize].actor.as_mut()
                        {
                            target_actor.pending_timers += 1;
                        }
                        if effect.timeout_ms == 0 {
                            wake = state.maintain(self.identity);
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
                            Reply::None,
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
                    let index = state
                        .requests
                        .iter()
                        .position(|slot| slot.generation != 0 && slot.pending.is_none())
                        .ok_or(crate::VmError::RequestTableFull)?;
                    let owner = state.actor_checked(self.identity, pid)?;
                    let request_charge = owner.account.reserve_checked(Resources {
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
                    let completion_charge = owner.account.reserve_checked(Resources {
                        messages: 1,
                        bytes: std::mem::size_of::<Envelope>() as u64
                            + MessageArguments::overflow_bytes(callback.schema().parameters.len())
                            + list_overflow,
                        ..Resources::default()
                    })?;
                    let generation = state.requests[index].generation;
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
                    let pending = Pending {
                        owner: pid,
                        target,
                        capability,
                        deadline: Instant::now()
                            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
                            .ok_or(crate::VmError::InvalidArguments(
                                "request deadline overflow",
                            ))?,
                        outcome: None,
                        publisher: true,
                        completion: Some(Completion {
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
                    state.completions_pending += 1;
                    state.requests[index].pending = Some(pending);
                    wake = state.enqueue(target);
                    Ok(capability)
                }
                _ => Err(crate::VmError::InvalidHandler),
            }
        })();
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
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
}
