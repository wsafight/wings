use super::*;

impl ScalarWorker {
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
