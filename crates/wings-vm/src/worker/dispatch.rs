use super::*;

pub(super) struct ScheduledTimer {
    pub(super) target: Pid,
    pub(super) deadline: Instant,
    pub(super) seq: u64,
    pub(super) message: Message,
    pub(super) _node_charge: Reservation,
}

impl PartialEq for ScheduledTimer {
    fn eq(&self, other: &Self) -> bool {
        (self.deadline, self.seq) == (other.deadline, other.seq)
    }
}

impl Eq for ScheduledTimer {}

impl PartialOrd for ScheduledTimer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledTimer {
    // Inverted: the earliest `(deadline, seq)` compares greatest so
    // `BinaryHeap::peek/pop` yield the next timer to fire.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        std::cmp::Reverse((self.deadline, self.seq))
            .cmp(&std::cmp::Reverse((other.deadline, other.seq)))
    }
}

impl ScalarWorker {
    /// Ascending indices of request slots currently holding a pending request.
    /// The word snapshot is copied up front (capacity ≤ 256 ⇒ at most four
    /// words), so callers may retire slots while iterating; each index is
    /// re-validated before use.
    pub(super) fn active_request_slots(bitmap: &[u64]) -> impl Iterator<Item = usize> + use<> {
        let mut words = [0u64; 4];
        let count = bitmap.len().min(words.len());
        words[..count].copy_from_slice(&bitmap[..count]);
        (0..count).flat_map(move |word_index| {
            let mut bits = words[word_index];
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(word_index * 64 + bit)
            })
        })
    }

    pub(super) fn set_active_bit(&mut self, index: usize) {
        self.request_active[index >> 6] |= 1u64 << (index & 63);
    }

    pub(super) fn clear_active_bit(&mut self, index: usize) {
        self.request_active[index >> 6] &= !(1u64 << (index & 63));
    }

    /// First claimable slot index, or `None` when the table is full. The
    /// lookup is non-destructive: the caller marks the slot only once the
    /// request is actually installed, so a failed enqueue can never leak the
    /// free bit (the worker is single-threaded, so no other claim can race
    /// in between).
    pub(super) fn peek_free_request_slot(&self) -> Option<usize> {
        for (word, &bits) in self.request_free.iter().enumerate() {
            if bits == 0 {
                continue;
            }
            let bit = bits.trailing_zeros() as usize;
            let index = word * 64 + bit;
            if index >= self.requests.len() {
                continue;
            }
            return Some(index);
        }
        None
    }

    pub(super) fn mark_request_claimed(&mut self, index: usize) {
        self.request_free[index >> 6] &= !(1u64 << (index & 63));
        self.set_active_bit(index);
    }

    /// Releases the slot once both the publisher and the consumer side are
    /// done with it, freeing it for reuse unless the generation wrapped to
    /// the permanent-retirement value 0.
    pub(super) fn retire_request_at(&mut self, index: usize) {
        let slot = &mut self.requests[index];
        if slot
            .pending
            .as_ref()
            .is_some_and(|pending| pending.result_taken && !pending.publisher)
        {
            slot.pending.take();
            slot.generation = slot.generation.checked_add(1).unwrap_or(0);
            let generation = slot.generation;
            self.clear_active_bit(index);
            if generation != 0 {
                self.request_free[index >> 6] |= 1u64 << (index & 63);
            }
        }
    }
}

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
            self.retire_request_at(request.slot as usize);
        }
    }

    pub(super) fn expire_requests(&mut self) -> bool {
        let now = Instant::now();
        let mut expired = false;
        for index in Self::active_request_slots(&self.request_active) {
            if let Some(pending) = &mut self.requests[index].pending {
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
            .peek_free_request_slot()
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
        self.mark_request_claimed(index);
        Ok(capability)
    }

    pub(super) fn flush_timers(&mut self) -> bool {
        let now = Instant::now();
        let mut fired = false;
        let mut blocked: Vec<Box<ScheduledTimer>> = Vec::new();
        while let Some(node) = self.timer_heap.peek() {
            if node.deadline > now {
                break;
            }
            let node = self.timer_heap.pop().expect("peeked timer");
            let target = node.target;
            let can_deliver = match self.actor(target) {
                Ok(actor) => actor.mailbox.count < actor.mailbox.slots.len(),
                Err(_) => {
                    drop(node);
                    continue;
                }
            };
            if !can_deliver {
                blocked.push(node);
                continue;
            }
            let Ok(actor) = self.actor_mut(target) else {
                continue;
            };
            let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
            actor.mailbox.slots[tail] = Some(node.message);
            actor.mailbox.count += 1;
            fired = true;
        }
        for node in blocked {
            // Re-push after the drain: ordering is restored by the heap's
            // `(deadline, seq)` key, so blocked timers keep their place
            // without head-of-line blocking deliverable ones.
            self.timer_heap.push(node);
        }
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
        for index in Self::active_request_slots(&self.request_active) {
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
            self.retire_request_at(index);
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
