use super::*;

impl ScalarWorker {
    pub fn tick(&mut self, slice_steps: u64) -> Result<WorkerEvent, String> {
        if slice_steps == 0 {
            return Err("worker slice must contain at least one step".into());
        }
        self.expire_requests();
        self.flush_timers();
        self.flush_monitors();
        self.flush_completions();
        for _ in 0..self.slots.len() {
            let index = self.cursor;
            self.cursor = (self.cursor + 1) % self.slots.len();
            let pid = self.pid(index);
            let Some(actor) = self.slots[index].actor.as_mut() else {
                continue;
            };
            if actor.mailbox.count < actor.mailbox.slots.len() {
                if let Some(ingress) = &actor.ingress {
                    if let Some(envelope) = ingress.take() {
                        let tail =
                            (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
                        actor.mailbox.slots[tail] = Some(Message {
                            handler: ingress.handler.clone(),
                            arguments: envelope.arguments,
                            count: envelope.count,
                            max_steps: ingress.max_steps,
                            request: None,
                            system: false,
                            external: envelope.reply,
                            lists: envelope.lists,
                            bytes: envelope.bytes,
                            _charge: envelope.charge,
                        });
                        actor.mailbox.count += 1;
                    }
                }
            }
            if actor.active.is_none() {
                if actor.mailbox.count == 0 {
                    continue;
                }
                let message = actor.mailbox.slots[actor.mailbox.head]
                    .as_mut()
                    .ok_or("missing mailbox head message")?;
                actor.task.start_kind(
                    &message.handler,
                    &message.arguments[..message.count],
                    message.max_steps,
                    || (CancellationToken::default(), self.preemption.clone()),
                    &actor.pool,
                    message.system,
                    &message.lists,
                    &mut message.bytes,
                )?;
                let message = actor.mailbox.slots[actor.mailbox.head]
                    .take()
                    .ok_or("missing started mailbox message")?;
                actor.mailbox.head = (actor.mailbox.head + 1) % actor.mailbox.slots.len();
                actor.mailbox.count -= 1;
                actor.active = Some(ActiveMessage { message });
            }
            let status = actor.task.resume(slice_steps);
            self.expire_requests();
            return match status {
                Ok(ExecutionStatus::Suspended) => {
                    let effect = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing suspended actor")?
                        .task
                        .take_effect();
                    if let Some(effect) = effect {
                        let (status, value) = self.apply_effect(pid, effect);
                        self.slots[index]
                            .actor
                            .as_mut()
                            .ok_or("missing effect actor")?
                            .task
                            .acknowledge_effect(status, value);
                    }
                    Ok(WorkerEvent::Suspended(pid))
                }
                Ok(ExecutionStatus::Complete(reply)) => {
                    let active = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing running actor")?
                        .active
                        .take()
                        .ok_or("missing completed message")?;
                    match (active.message.request, active.message.external, reply) {
                        (Some(request), None, Some(value)) => {
                            self.finish_request(request, RequestOutcome::Reply(value));
                        }
                        (None, Some(publisher), Some(value)) => publisher.complete(value),
                        (None, None, None) => {}
                        _ => {
                            self.remove(index);
                            return Err("handler reply does not match message kind".into());
                        }
                    }
                    Ok(WorkerEvent::Delivered(pid))
                }
                Ok(ExecutionStatus::CompleteList(reply)) => {
                    let active = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing running actor")?
                        .active
                        .take()
                        .ok_or("missing completed message")?;
                    match (active.message.request, active.message.external) {
                        (Some(request), None) => {
                            self.finish_request(request, RequestOutcome::ReplyList(reply))
                        }
                        (None, Some(publisher)) => publisher.complete_list(reply),
                        _ => {
                            self.remove(index);
                            return Err("list reply does not match message kind".into());
                        }
                    }
                    Ok(WorkerEvent::Delivered(pid))
                }
                Ok(ExecutionStatus::CompleteBytes(reply)) => {
                    let active = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing running actor")?
                        .active
                        .take()
                        .ok_or("missing completed message")?;
                    match (active.message.request, active.message.external) {
                        (Some(request), None) => {
                            self.finish_request(request, RequestOutcome::ReplyBytes(reply))
                        }
                        (None, Some(publisher)) => publisher.complete_bytes(reply),
                        _ => {
                            self.remove(index);
                            return Err("byte reply does not match message kind".into());
                        }
                    }
                    Ok(WorkerEvent::Delivered(pid))
                }
                Ok(ExecutionStatus::CompleteString(reply)) => {
                    let active = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing running actor")?
                        .active
                        .take()
                        .ok_or("missing completed message")?;
                    match (active.message.request, active.message.external) {
                        (Some(request), None) => {
                            self.finish_request(request, RequestOutcome::ReplyString(reply))
                        }
                        (None, Some(publisher)) => publisher.complete_string(reply),
                        _ => {
                            self.remove(index);
                            return Err("string reply does not match message kind".into());
                        }
                    }
                    Ok(WorkerEvent::Delivered(pid))
                }
                Ok(ExecutionStatus::CompleteRecord(reply)) => {
                    let active = self.slots[index]
                        .actor
                        .as_mut()
                        .ok_or("missing running actor")?
                        .active
                        .take()
                        .ok_or("missing completed message")?;
                    match (active.message.request, active.message.external) {
                        (Some(request), None) => {
                            self.finish_request(request, RequestOutcome::ReplyRecord(reply))
                        }
                        (None, Some(publisher)) => publisher.complete_record(reply),
                        _ => {
                            self.remove(index);
                            return Err("record reply does not match message kind".into());
                        }
                    }
                    Ok(WorkerEvent::Delivered(pid))
                }
                Err(reason) => {
                    let actor = self.slots[index]
                        .actor
                        .as_ref()
                        .ok_or("missing failed actor")?;
                    let name = &actor
                        .active
                        .as_ref()
                        .ok_or("missing failed message")?
                        .message
                        .handler
                        .schema()
                        .name;
                    let mut handler = [0; 256];
                    handler[..name.len()].copy_from_slice(name.as_bytes());
                    let state_type = actor.task.module().manifest().state;
                    let execution_snapshot = actor
                        .task
                        .snapshot()
                        .ok_or("missing failed invocation snapshot")?;
                    let exit_reason = execution_snapshot
                        .fault
                        .map_or(i64::from(wings_abi::STATUS_INVALID_CONTROL), |fault| {
                            fault.exit_code()
                        });
                    self.last_exit = Some(ExitSnapshot {
                        pid,
                        execution: execution_snapshot,
                        state_type,
                        committed_state: (!state_type.is_reference())
                            .then(|| actor.task.committed_state()),
                        byte_state: actor.task.byte_state_snapshot(),
                        queued: actor.mailbox.count,
                        resources_before_cleanup: actor.account.used(),
                        handler,
                        handler_len: name.len(),
                    });
                    self.remove_with_reason(index, exit_reason);
                    Ok(WorkerEvent::Exited { pid, reason })
                }
            };
        }
        Ok(WorkerEvent::Idle)
    }

    pub fn stop(&mut self, pid: Pid) -> Result<(), String> {
        self.actor_mut(pid)?;
        self.expire_requests();
        self.remove_with_reason(pid.slot as usize, 0);
        Ok(())
    }

    pub fn queued(&self, pid: Pid) -> Result<usize, String> {
        self.actor(pid).map(|actor| actor.mailbox.count)
    }

    pub fn resources(&self, pid: Pid) -> Result<Resources, String> {
        self.actor(pid).map(|actor| actor.account.used())
    }

    pub fn last_exit(&self) -> Option<&ExitSnapshot> {
        self.last_exit.as_ref()
    }

    pub fn byte_state_snapshot(
        &self,
        pid: Pid,
    ) -> Result<Option<crate::ByteStateSnapshot>, String> {
        let actor = self.actor(pid)?;
        if actor.active.is_some() {
            return Err("byte state snapshot is unavailable during an invocation".into());
        }
        Ok(actor.task.byte_state_snapshot())
    }

    pub fn snapshot(&self, pid: Pid) -> Result<ProcessSnapshot<'_>, String> {
        let actor = self.actor(pid)?;
        let state_type = actor.task.module().manifest().state;
        Ok(ProcessSnapshot {
            phase: if actor.active.is_some() {
                ProcessPhase::Suspended
            } else if actor.mailbox.count != 0 {
                ProcessPhase::Runnable
            } else {
                ProcessPhase::Idle
            },
            queued: actor.mailbox.count,
            mailbox_capacity: actor.mailbox.slots.len(),
            active_handler: actor
                .active
                .as_ref()
                .map(|active| active.message.handler.schema().name.as_str()),
            state_type,
            committed_state: (!state_type.is_reference()).then(|| actor.task.committed_state()),
            execution: actor.task.snapshot(),
            heap: actor.task.heap_stats(),
            resources: actor.account.used(),
        })
    }

    pub fn committed_state(&self, pid: Pid) -> Result<i64, String> {
        let actor = self.actor(pid)?;
        if actor.task.module().manifest().state.is_reference() {
            return Err("record state is not exposed as a scalar diagnostic".into());
        }
        Ok(actor.task.committed_state())
    }

    pub fn process_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.actor.is_some())
            .count()
    }

    pub fn pids(&self) -> impl Iterator<Item = Pid> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.actor.as_ref().map(|_| self.pid(index)))
    }

    pub(super) fn target_by_capability(&self, capability: i64) -> Option<Pid> {
        let (index, generation) = wings_abi::decode_capability(self.identity, capability)?;
        self.slots
            .get(index)
            .filter(|slot| slot.generation == generation && slot.actor.is_some())
            .map(|_| self.pid(index))
    }

    pub(super) fn apply_effect(
        &mut self,
        pid: Pid,
        effect: crate::execution::ProcessEffect,
    ) -> (u32, i64) {
        let Ok(actor) = self.actor(pid) else {
            return (wings_abi::STATUS_INVALID_CONTROL, 0);
        };
        let module = actor.task.module().clone();
        let Some(budget) = actor.active.as_ref().map(|active| active.message.max_steps) else {
            return (wings_abi::STATUS_INVALID_CONTROL, 0);
        };
        match effect.operation {
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR => {
                let result = self.language_request(pid, effect);
                match result {
                    Ok(value) => (wings_abi::STATUS_OK, value),
                    Err(_) => (wings_abi::STATUS_REQUEST_REJECTED, 0),
                }
            }
            wings_abi::EFFECT_CANCEL_REQUEST => {
                let request = wings_abi::decode_request_capability(self.identity, effect.target)
                    .and_then(|(index, generation)| {
                        self.requests
                            .get(index)
                            .filter(|slot| slot.generation == generation)
                            .and_then(|slot| slot.pending.as_ref())
                            .and_then(|pending| pending.completion.as_ref())
                            .filter(|completion| {
                                completion.owner == pid && completion.capability == effect.target
                            })
                            .map(|_| RequestId {
                                worker: self.identity,
                                slot: index as u32,
                                generation,
                            })
                    });
                if let Some(request) = request {
                    self.select_request(request, RequestOutcome::Cancelled);
                    (wings_abi::STATUS_OK, 0)
                } else {
                    (wings_abi::STATUS_REQUEST_REJECTED, 0)
                }
            }
            wings_abi::EFFECT_SELF_PID if effect.arguments.is_empty() => {
                (wings_abi::STATUS_OK, actor.capability)
            }
            wings_abi::EFFECT_SPAWN_SELF | wings_abi::EFFECT_SPAWN_ACTOR
                if effect.arguments.is_empty() =>
            {
                let limits = actor.account.limit();
                let capacity = actor.mailbox.slots.len();
                let heap_records = actor.heap_records;
                let target_mod = if effect.operation == wings_abi::EFFECT_SPAWN_SELF {
                    Some(module)
                } else {
                    self.modules
                        .as_ref()
                        .and_then(|(mods, _)| mods.get(effect.handler).cloned())
                };
                match target_mod
                    .ok_or_else(|| String::from("unregistered spawn actor"))
                    .and_then(|m| self.spawn_configured(&m, limits, capacity, heap_records))
                {
                    Ok(child) => match self.actor(child) {
                        Ok(spawned) => (wings_abi::STATUS_OK, spawned.capability),
                        Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
                    },
                    Err(_) => (wings_abi::STATUS_SPAWN_REJECTED, 0),
                }
            }
            wings_abi::EFFECT_MONITOR => {
                let result: Result<(), crate::VmError> = (|| {
                    if !effect.arguments.is_empty()
                        || effect.target <= 0
                        || self.monitor_count >= MAX_MONITORS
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
                    let owner = self.actor(pid).map_err(|_| crate::VmError::StalePid)?;
                    let message_charge = owner.account.reserve_checked(Resources {
                        messages: 1,
                        bytes: std::mem::size_of::<Message>() as u64,
                        ..Resources::default()
                    })?;
                    let node_charge = owner.account.reserve_checked(Resources {
                        bytes: std::mem::size_of::<MonitorEntry>() as u64,
                        ..Resources::default()
                    })?;
                    let reason = if self.target_by_capability(effect.target).is_some() {
                        None
                    } else {
                        Some(self.lookup_recent_exit(effect.target).unwrap_or(-1))
                    };
                    let entry = Box::new(MonitorEntry {
                        owner: pid,
                        target_capability: effect.target,
                        handler,
                        budget,
                        reason,
                        message_charge,
                        _node_charge: node_charge,
                        next: None,
                    });
                    let mut tail = &mut self.monitors;
                    while let Some(node) = tail {
                        tail = &mut node.next;
                    }
                    *tail = Some(entry);
                    self.monitor_count += 1;
                    if reason.is_some() {
                        self.flush_monitors();
                    }
                    Ok(())
                })();
                match result {
                    Ok(()) => (wings_abi::STATUS_OK, 0),
                    Err(_) => (wings_abi::STATUS_REQUEST_REJECTED, 0),
                }
            }
            wings_abi::EFFECT_HOSTCALL => (wings_abi::STATUS_HOSTCALL_REJECTED, 0),
            wings_abi::EFFECT_SEND_SELF
            | wings_abi::EFFECT_SEND
            | wings_abi::EFFECT_SEND_ACTOR
            | wings_abi::EFFECT_SEND_AFTER_SELF
            | wings_abi::EFFECT_SEND_AFTER
            | wings_abi::EFFECT_SEND_AFTER_ACTOR => {
                let is_after = matches!(
                    effect.operation,
                    wings_abi::EFFECT_SEND_AFTER_SELF
                        | wings_abi::EFFECT_SEND_AFTER
                        | wings_abi::EFFECT_SEND_AFTER_ACTOR
                );
                let is_cross_actor = matches!(
                    effect.operation,
                    wings_abi::EFFECT_SEND_ACTOR | wings_abi::EFFECT_SEND_AFTER_ACTOR
                );
                let target = if matches!(
                    effect.operation,
                    wings_abi::EFFECT_SEND_SELF | wings_abi::EFFECT_SEND_AFTER_SELF
                ) {
                    Some(pid)
                } else {
                    self.target_by_capability(effect.target)
                };
                let target_and_handler = if is_cross_actor {
                    let (actor_idx, h_idx) = wings_abi::decode_actor_handler(effect.handler);
                    target.and_then(|target| {
                        let reg_mod = self.modules.as_ref()?.0.get(actor_idx)?;
                        let handler = reg_mod.handler_by_index(h_idx).ok()?;
                        Some((target, handler))
                    })
                } else {
                    target.zip(module.handler_by_index(effect.handler).ok())
                };
                let accepted = if is_after {
                    target_and_handler.is_some_and(|(target, handler)| {
                        self.schedule_timer(
                            target,
                            &handler,
                            effect.timeout_ms,
                            effect.arguments.as_slice(),
                            budget,
                            &effect.lists,
                            effect.bytes,
                        )
                        .is_ok()
                    })
                } else {
                    target_and_handler.is_some_and(|(target, handler)| {
                        self.enqueue_payload_kind_checked(
                            target,
                            &handler,
                            effect.arguments.as_slice(),
                            budget,
                            None,
                            true,
                            &effect.lists,
                            effect.bytes,
                        )
                        .is_ok()
                    })
                };
                (
                    if accepted {
                        wings_abi::STATUS_OK
                    } else {
                        wings_abi::STATUS_SEND_REJECTED
                    },
                    0,
                )
            }
            _ => (wings_abi::STATUS_INVALID_CONTROL, 0),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_payload_kind_checked(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), crate::VmError> {
        let message = self.prepare_message_payload_checked(
            pid, handler, arguments, max_steps, request, allow_pid, true, lists, bytes,
        )?;
        let actor = self.actor_mut(pid).map_err(|_| crate::VmError::StalePid)?;
        let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
        actor.mailbox.slots[tail] = Some(message);
        actor.mailbox.count += 1;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn schedule_timer(
        &mut self,
        target: Pid,
        handler: &HandlerId,
        delay_ms: i64,
        arguments: &[i64],
        budget: u64,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), crate::VmError> {
        if !(0..=86_400_000).contains(&delay_ms) || self.timer_count >= MAX_TIMERS {
            return Err(crate::VmError::InvalidArguments(
                "invalid timer delay or capacity",
            ));
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(delay_ms as u64))
            .ok_or(crate::VmError::InvalidArguments("timer deadline overflow"))?;
        let node_bytes =
            std::mem::size_of::<ScheduledTimer>().saturating_sub(std::mem::size_of::<Message>());
        let node_charge = self
            .actor(target)
            .map_err(|_| crate::VmError::StalePid)?
            .account
            .reserve_checked(Resources {
                bytes: node_bytes as u64,
                ..Resources::default()
            })?;
        let message = self.prepare_message_payload_checked(
            target, handler, arguments, budget, None, true, false, lists, bytes,
        )?;
        let mut cursor = &mut self.timers;
        while cursor
            .as_ref()
            .is_some_and(|existing| existing.deadline <= deadline)
        {
            match cursor {
                Some(node) => cursor = &mut node.next,
                None => break,
            }
        }
        let next = cursor.take();
        *cursor = Some(Box::new(ScheduledTimer {
            target,
            deadline,
            message,
            _node_charge: node_charge,
            next,
        }));
        self.timer_count += 1;
        if delay_ms == 0 {
            self.flush_timers();
        }
        Ok(())
    }

    pub(super) fn record_exit(&mut self, capability: i64, reason: i64) {
        let idx = self.recent_exit_cursor % self.recent_exits.len();
        self.recent_exits[idx] = (capability, reason);
        self.recent_exit_cursor = self.recent_exit_cursor.wrapping_add(1);
    }

    pub(super) fn lookup_recent_exit(&self, capability: i64) -> Option<i64> {
        let len = self.recent_exits.len();
        for offset in 0..len {
            let idx = self.recent_exit_cursor.wrapping_add(len - 1 - offset) % len;
            let (cap, reason) = self.recent_exits[idx];
            if cap == capability && cap > 0 {
                return Some(reason);
            }
        }
        None
    }

    pub(super) fn pid(&self, index: usize) -> Pid {
        Pid {
            worker: self.identity,
            slot: index as u32,
            generation: self.slots[index].generation,
        }
    }

    pub(super) fn actor(&self, pid: Pid) -> Result<&Actor, String> {
        if pid.worker != self.identity {
            return Err(crate::VmError::WorkerForeignPid.into());
        }
        self.slots
            .get(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_ref())
            .ok_or_else(|| crate::VmError::WorkerStalePid.into())
    }

    pub(super) fn actor_mut(&mut self, pid: Pid) -> Result<&mut Actor, String> {
        if pid.worker != self.identity {
            return Err(crate::VmError::WorkerForeignPid.into());
        }
        self.slots
            .get_mut(pid.slot as usize)
            .filter(|slot| slot.generation == pid.generation)
            .and_then(|slot| slot.actor.as_mut())
            .ok_or_else(|| crate::VmError::WorkerStalePid.into())
    }

    pub(super) fn remove(&mut self, index: usize) {
        self.remove_with_reason(index, i64::from(wings_abi::STATUS_INVALID_CONTROL));
    }

    pub(super) fn remove_with_reason(&mut self, index: usize, exit_reason: i64) {
        let pid = self.pid(index);
        if let Some(dead_capability) = self.slots[index].actor.as_ref().map(|a| a.capability) {
            self.record_exit(dead_capability, exit_reason);
            let mut pending_timers = self.timers.take();
            let mut kept_timers: Option<Box<ScheduledTimer>> = None;
            let mut kept_timers_tail = &mut kept_timers;
            while let Some(mut node) = pending_timers {
                pending_timers = node.next.take();
                if node.target == pid {
                    self.timer_count -= 1;
                    drop(node);
                } else {
                    let slot = kept_timers_tail.insert(node);
                    kept_timers_tail = &mut slot.next;
                }
            }
            self.timers = kept_timers;

            let mut pending_monitors = self.monitors.take();
            let mut kept_monitors: Option<Box<MonitorEntry>> = None;
            let mut kept_monitors_tail = &mut kept_monitors;
            while let Some(mut entry) = pending_monitors {
                pending_monitors = entry.next.take();
                if entry.owner == pid {
                    self.monitor_count -= 1;
                    drop(entry);
                } else {
                    if entry.target_capability == dead_capability && entry.reason.is_none() {
                        entry.reason = Some(exit_reason);
                    }
                    let slot = kept_monitors_tail.insert(entry);
                    kept_monitors_tail = &mut slot.next;
                }
            }
            self.monitors = kept_monitors;
        }
        for slot in &mut self.requests {
            if let Some(pending) = &mut slot.pending {
                if pending
                    .completion
                    .as_ref()
                    .is_some_and(|completion| completion.owner == pid)
                {
                    pending.completion.take();
                    pending.result_taken = true;
                }
                if pending.target == pid {
                    pending.publisher = false;
                    if pending.outcome.is_none() {
                        pending.outcome = Some(if Instant::now() >= pending.deadline {
                            RequestOutcome::TimedOut
                        } else {
                            RequestOutcome::Failed
                        });
                    }
                }
            }
            retire_request(slot);
        }
        self.slots[index].actor.take();
        self.slots[index].generation = self.slots[index].generation.checked_add(1).unwrap_or(0);
    }

    pub(super) fn pending(&self, request: RequestId) -> Result<&PendingRequest, String> {
        if request.worker != self.identity {
            return Err("request ID belongs to a different worker".into());
        }
        self.requests
            .get(request.slot as usize)
            .filter(|slot| slot.generation == request.generation)
            .and_then(|slot| slot.pending.as_ref())
            .ok_or_else(|| "stale or consumed request ID".into())
    }

    pub(super) fn select_request(&mut self, request: RequestId, outcome: RequestOutcome) {
        if self.pending(request).is_ok() {
            if let Some(pending) = self.requests[request.slot as usize].pending.as_mut() {
                if pending.outcome.is_none() {
                    pending.outcome = Some(if Instant::now() >= pending.deadline {
                        RequestOutcome::TimedOut
                    } else {
                        outcome
                    });
                }
            }
        }
    }

    pub(super) fn finish_request(&mut self, request: RequestId, outcome: RequestOutcome) {
        self.select_request(request, outcome);
        if self.pending(request).is_ok() {
            let slot = &mut self.requests[request.slot as usize];
            if let Some(pending) = slot.pending.as_mut() {
                pending.publisher = false;
            }
            retire_request(slot);
        }
    }

    pub(super) fn expire_requests(&mut self) -> bool {
        let now = Instant::now();
        let mut expired = false;
        for slot in &mut self.requests {
            if let Some(pending) = &mut slot.pending {
                if pending.outcome.is_none() && pending.deadline <= now {
                    pending.outcome = Some(RequestOutcome::TimedOut);
                    expired = true;
                }
            }
        }
        expired
    }

    pub(super) fn language_request(
        &mut self,
        owner: Pid,
        effect: crate::execution::ProcessEffect,
    ) -> Result<i64, crate::VmError> {
        if !(0..=86_400_000).contains(&effect.timeout_ms) {
            return Err(crate::VmError::InvalidArguments("invalid request timeout"));
        }
        let actor = self.actor(owner).map_err(|_| crate::VmError::StalePid)?;
        let module = actor.task.module().clone();
        let target = self
            .target_by_capability(effect.target)
            .ok_or(crate::VmError::InvalidCapability)?;
        let (target_module, handler_idx) = if effect.operation == wings_abi::EFFECT_REQUEST_ACTOR {
            let (actor_idx, h_idx) = wings_abi::decode_actor_handler(effect.handler);
            let reg_mod = self
                .modules
                .as_ref()
                .and_then(|(mods, _)| mods.get(actor_idx).cloned())
                .ok_or(crate::VmError::InvalidHandler)?;
            (reg_mod, h_idx)
        } else {
            (module.clone(), effect.handler)
        };
        let handler = target_module.handler_by_index(handler_idx)?;
        let schema = handler.schema();
        if !schema.reply.is_some_and(|ty| ty.is_supported_reply()) {
            return Err(crate::VmError::InvalidHandler);
        }
        let callback = module.handler_by_index(effect.callback)?;
        let valid_callback = match (callback.schema().completion_reply(), schema.reply) {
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
        let index = self
            .requests
            .iter()
            .position(|slot| slot.pending.is_none() && slot.generation != 0)
            .ok_or(crate::VmError::RequestTableFull)?;
        let generation = self.requests[index].generation;
        let capability =
            wings_abi::encode_request_capability(self.identity, index as u32, generation as u64)
                .ok_or(crate::VmError::InvalidCapability)?;
        let request = RequestId {
            worker: self.identity,
            slot: index as u32,
            generation,
        };
        let budget = actor
            .active
            .as_ref()
            .ok_or(crate::VmError::InvalidArguments("missing active message"))?
            .message
            .max_steps;
        let charge = actor.account.reserve_checked(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        let event_charge = actor.account.reserve_checked(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Message>() as u64,
            ..Resources::default()
        })?;
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(effect.timeout_ms as u64))
            .ok_or(crate::VmError::InvalidArguments(
                "request deadline overflow",
            ))?;
        self.enqueue_payload_kind_checked(
            target,
            &handler,
            effect.arguments.as_slice(),
            budget,
            Some(request),
            true,
            &effect.lists,
            effect.bytes,
        )?;
        self.requests[index].pending = Some(PendingRequest {
            target,
            deadline,
            outcome: None,
            completion: Some(Completion {
                owner,
                capability,
                handler: callback,
                budget,
                charge: event_charge,
            }),
            result_taken: false,
            publisher: true,
            _charge: charge,
        });
        Ok(capability)
    }

    pub(super) fn flush_timers(&mut self) -> bool {
        let now = Instant::now();
        let mut fired = false;
        let mut pending = self.timers.take();
        let mut kept_head: Option<Box<ScheduledTimer>> = None;
        let mut kept_tail = &mut kept_head;
        while let Some(mut node) = pending {
            if node.deadline > now {
                *kept_tail = Some(node);
                break;
            }
            pending = node.next.take();
            let target = node.target;
            let can_deliver = match self.actor(target) {
                Ok(actor) => actor.mailbox.count < actor.mailbox.slots.len(),
                Err(_) => {
                    self.timer_count -= 1;
                    drop(node);
                    continue;
                }
            };
            if !can_deliver {
                let slot = kept_tail.insert(node);
                kept_tail = &mut slot.next;
                continue;
            }
            self.timer_count -= 1;
            let Ok(actor) = self.actor_mut(target) else {
                continue;
            };
            let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
            actor.mailbox.slots[tail] = Some(node.message);
            actor.mailbox.count += 1;
            fired = true;
        }
        self.timers = kept_head;
        fired
    }

    pub(super) fn flush_monitors(&mut self) {
        let mut pending = self.monitors.take();
        let mut kept_head: Option<Box<MonitorEntry>> = None;
        let mut kept_tail = &mut kept_head;
        while let Some(mut entry) = pending {
            pending = entry.next.take();
            let Some(reason) = entry.reason else {
                let slot = kept_tail.insert(entry);
                kept_tail = &mut slot.next;
                continue;
            };
            let owner = entry.owner;
            let can_deliver = match self.actor(owner) {
                Ok(actor) => actor.mailbox.count < actor.mailbox.slots.len(),
                Err(_) => {
                    self.monitor_count -= 1;
                    drop(entry);
                    continue;
                }
            };
            if !can_deliver {
                let slot = kept_tail.insert(entry);
                kept_tail = &mut slot.next;
                continue;
            }
            self.monitor_count -= 1;
            let mut arguments = [0; MAX_ARGUMENTS];
            arguments[0] = entry.target_capability;
            arguments[1] = reason;
            let message = Message {
                handler: entry.handler,
                arguments,
                count: 2,
                max_steps: entry.budget,
                request: None,
                system: false,
                external: None,
                lists: ListPayload::default(),
                bytes: BytePayload::default(),
                _charge: entry.message_charge,
            };
            let Ok(actor) = self.actor_mut(owner) else {
                continue;
            };
            let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
            actor.mailbox.slots[tail] = Some(message);
            actor.mailbox.count += 1;
        }
        self.monitors = kept_head;
    }

    pub(super) fn flush_completions(&mut self) {
        for index in 0..self.requests.len() {
            let Some(pending) = self.requests[index].pending.as_ref() else {
                continue;
            };
            let Some(outcome) = pending.outcome.clone() else {
                continue;
            };
            let Some(completion) = pending.completion.as_ref() else {
                continue;
            };
            let owner = completion.owner;
            let Ok(actor) = self.actor(owner) else {
                continue;
            };
            if actor.mailbox.count == actor.mailbox.slots.len() {
                continue;
            }
            let Some(pending) = self.requests[index].pending.as_mut() else {
                continue;
            };
            let Some(completion) = pending.completion.take() else {
                continue;
            };
            pending.result_taken = true;
            retire_request(&mut self.requests[index]);
            let mut arguments = [0; MAX_ARGUMENTS];
            let mut lists = ListPayload::default();
            let mut bytes = BytePayload::default();
            let mut count = 3;
            if let Some(wings_abi::ValueType::RecordRef(schema)) =
                completion.handler.schema().completion_reply()
            {
                let (reply, status) = match &outcome {
                    RequestOutcome::ReplyRecord(reply) => (Some(reply), 0),
                    RequestOutcome::TimedOut => (None, 1),
                    RequestOutcome::Cancelled => (None, 2),
                    _ => (None, 3),
                };
                let records = &completion.handler.module.manifest().records;
                let Ok(response) = crate::RecordReply::completion(
                    reply,
                    schema,
                    records,
                    completion.capability,
                    status,
                )
                .or_else(|_| {
                    crate::RecordReply::completion(None, schema, records, completion.capability, 3)
                }) else {
                    continue;
                };
                arguments = response.arguments;
                count = response.count;
                lists = response.lists;
                bytes = response.bytes;
            } else {
                arguments[0] = completion.capability;
                (arguments[1], arguments[2]) = match outcome {
                    RequestOutcome::Reply(value) => (0, value),
                    RequestOutcome::ReplyList(value) => {
                        let length = value.as_slice().len();
                        if lists.values.try_extend(value.as_slice()).is_err() {
                            (3, 0)
                        } else {
                            (0, ListPayload::encode(0, length))
                        }
                    }
                    RequestOutcome::ReplyBytes(value) => {
                        let length = value.as_slice().len();
                        bytes = BytePayload::completion(Some(value));
                        (0, ListPayload::encode(0, length))
                    }
                    RequestOutcome::ReplyString(value) => {
                        let length = value.as_str().len();
                        bytes = BytePayload::string_completion(Some(value));
                        (0, ListPayload::encode(0, length))
                    }
                    RequestOutcome::ReplyRecord(_) => (3, 0),
                    RequestOutcome::TimedOut => (1, 0),
                    RequestOutcome::Cancelled => (2, 0),
                    RequestOutcome::Failed => (3, 0),
                };
                if completion.handler.schema().completion_reply()
                    == Some(wings_abi::ValueType::ListRef)
                {
                    lists.mask = 4;
                }
                if completion.handler.schema().completion_reply()
                    == Some(wings_abi::ValueType::BytesRef)
                    && bytes.mask == 0
                {
                    bytes = BytePayload::completion(None);
                }
                if completion.handler.schema().completion_reply()
                    == Some(wings_abi::ValueType::StringRef)
                    && bytes.mask == 0
                {
                    bytes = BytePayload::string_completion(None);
                }
            }
            let message = Message {
                handler: completion.handler,
                arguments,
                count,
                max_steps: completion.budget,
                request: None,
                system: true,
                external: None,
                lists,
                bytes,
                _charge: completion.charge,
            };
            let Ok(actor) = self.actor_mut(owner) else {
                continue;
            };
            let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
            actor.mailbox.slots[tail] = Some(message);
            actor.mailbox.count += 1;
        }
    }
}
