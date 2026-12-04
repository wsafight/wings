use super::*;

impl ScalarWorker {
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
}
