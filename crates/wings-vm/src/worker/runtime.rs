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
}
