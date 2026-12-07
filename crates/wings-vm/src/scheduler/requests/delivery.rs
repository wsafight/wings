use std::sync::atomic::Ordering;
use std::time::Instant;

use super::super::ready::{WAKE_GLOBAL_BIT, WakeSignal};
use super::super::*;
use super::{ReadyDelivery, RequestHub};
use crate::RequestOutcome;

/// Builds the completion envelope for a finished request.
///
/// Construction is infallible: whenever the reply payload cannot be copied
/// (schema mismatch, oversized expansion, or allocation failure) the envelope
/// degrades to an empty `status = 3` failure notification — the same shape a
/// `Failed` outcome already produces. Deferring construction instead would
/// retry forever while the owner stays memory-constrained, pinning the
/// request slot and its reserved charge without any path to completion.
pub(in crate::scheduler) fn build_completion_envelope(
    capability: i64,
    outcome: RequestOutcome,
    completion: Completion,
) -> Envelope {
    let mut lists = ListPayload::default();
    let mut bytes = BytePayload::default();
    let mut arguments = [0i64; 64];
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
        let response = crate::RecordReply::completion(reply, schema, records, capability, status)
            .or_else(|_| crate::RecordReply::completion(None, schema, records, capability, 3))
            .expect("validated named record completion");
        arguments = response.arguments;
        count = response.count;
        lists = response.lists;
        bytes = response.bytes;
    } else {
        let (status, value) = match outcome {
            RequestOutcome::Reply(value) => (0, value),
            RequestOutcome::ReplyList(value) => {
                let length = value.as_slice().len();
                if lists.values.try_extend(value.as_slice()).is_err() {
                    lists = ListPayload::default();
                    (3, ListPayload::encode(0, 0))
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
        arguments[..3].copy_from_slice(&[capability, status, value]);
    }
    let message_arguments = MessageArguments::try_from_slice(&arguments[..count])
        .expect("validated completion parameter count");
    if completion.handler.schema().completion_reply() == Some(wings_abi::ValueType::ListRef) {
        lists.mask = 4;
    }
    if completion.handler.schema().completion_reply() == Some(wings_abi::ValueType::BytesRef)
        && bytes.mask == 0
    {
        bytes = BytePayload::completion(None);
    }
    if completion.handler.schema().completion_reply() == Some(wings_abi::ValueType::StringRef)
        && bytes.mask == 0
    {
        bytes = BytePayload::string_completion(None);
    }
    let fast_eligible = envelope_fast_eligible(&completion.handler, &lists, &bytes);
    let (charge_bytes, charge_msg, charge_gated) =
        crate::resources::EnvelopeCharge::from_reservation(completion.charge).into_raw();
    Envelope::from_parts(
        completion.handler.index as u16,
        fast_eligible,
        message_arguments.as_slice(),
        completion.max_steps,
        box_envelope_payload(lists, bytes),
        Reply::NONE,
        charge_bytes,
        charge_msg,
        charge_gated,
    )
    .expect("completion envelope")
}

impl RequestHub {
    pub(in crate::scheduler) fn take_for_fast_delivery(
        &self,
        key: RequestKey,
        outcome: RequestOutcome,
    ) -> Option<ReadyDelivery> {
        let global_index = key.slot as usize;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = inner
            .slots
            .get_mut(local_idx)
            .filter(|s| s.generation == key.generation)?;
        let mut item = None;
        if let Some(pending) = &mut slot.pending {
            if pending.outcome.is_none() {
                pending.outcome = Some(if Instant::now() >= pending.deadline {
                    RequestOutcome::TimedOut
                } else {
                    outcome
                });
            }
            pending.publisher = false;
            if !pending.delivering && !pending.owner_retired {
                if let Some(completion) = pending.completion.take() {
                    pending.delivering = true;
                    item = Some(ReadyDelivery {
                        global_index,
                        generation: key.generation,
                        owner: pending.owner,
                        capability: pending.capability,
                        outcome: pending.outcome.clone().expect("request outcome"),
                        completion,
                    });
                }
            }
        }
        inner.retire_local(local_idx);
        self.sync_shard_counts(shard, &inner);
        item
    }

    pub(in crate::scheduler) fn finish_fast_delivery(&self, global_index: usize, generation: u64) {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.slots[local_idx].generation == generation {
            if let Some(pending) = &mut inner.slots[local_idx].pending {
                pending.delivering = false;
                pending.publisher = false;
            }
            inner.retire_local(local_idx);
            self.sync_shard_counts(shard, &inner);
        }
        self.completions_pending.fetch_sub(1, Ordering::AcqRel);
    }

    pub(in crate::scheduler) fn abandon_fast_delivery(&self, global_index: usize, generation: u64) {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.slots[local_idx].generation == generation {
            if let Some(pending) = &mut inner.slots[local_idx].pending {
                pending.delivering = false;
                pending.owner_retired = true;
                pending.publisher = false;
            }
            inner.retire_local(local_idx);
            self.sync_shard_counts(shard, &inner);
        }
        self.completions_pending.fetch_sub(1, Ordering::AcqRel);
    }

    /// Restores `completion` when `FastSlot` delivery could not push immediately
    /// because the owner's mailbox was full. If the owner already retired or the
    /// slot generation moved on, balances `completions_pending` and returns
    /// `Err(completion)` so the caller drops it outside the shard lock.
    pub(in crate::scheduler) fn defer_fast_delivery(
        &self,
        global_index: usize,
        generation: u64,
        completion: Completion,
    ) -> Result<(), Completion> {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut retired_drop = None;
        if inner.slots[local_idx].generation == generation {
            if let Some(pending) = &mut inner.slots[local_idx].pending {
                pending.delivering = false;
                if pending.owner_retired {
                    retired_drop = Some(completion);
                } else {
                    pending.completion = Some(completion);
                }
            } else {
                retired_drop = Some(completion);
            }
            inner.retire_local(local_idx);
            self.sync_shard_counts(shard, &inner);
        } else {
            retired_drop = Some(completion);
        }
        match retired_drop {
            Some(comp) => {
                self.completions_pending.fetch_sub(1, Ordering::AcqRel);
                Err(comp)
            }
            None => Ok(()),
        }
    }

    pub(in crate::scheduler) fn cancel_for_fast_delivery(
        &self,
        owner: SchedulerPid,
        capability: i64,
    ) -> Result<Option<ReadyDelivery>, crate::VmError> {
        let (global_index, _) = wings_abi::decode_request_capability(owner.scheduler, capability)
            .ok_or(crate::VmError::InvalidCapability)?;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = inner
            .slots
            .get_mut(local_idx)
            .filter(|s| s.generation != 0)
            .ok_or(crate::VmError::InvalidCapability)?;
        let slot_generation = slot.generation;
        let pending = slot
            .pending
            .as_mut()
            .filter(|p| {
                p.owner == owner
                    && p.capability == capability
                    && p.completion.is_some()
                    && !p.delivering
            })
            .ok_or(crate::VmError::InvalidCapability)?;
        if pending.outcome.is_none() {
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                RequestOutcome::Cancelled
            });
        }
        let item = if !pending.owner_retired {
            pending.completion.take().map(|completion| {
                pending.delivering = true;
                ReadyDelivery {
                    global_index,
                    generation: slot_generation,
                    owner: pending.owner,
                    capability: pending.capability,
                    outcome: pending.outcome.clone().expect("cancelled outcome"),
                    completion,
                }
            })
        } else {
            None
        };
        inner.refresh_slot_bits(local_idx);
        self.sync_shard_counts(shard, &inner);
        Ok(item)
    }

    pub(in crate::scheduler) fn cancel_in_state(
        &self,
        owner: SchedulerPid,
        capability: i64,
    ) -> Result<(), crate::VmError> {
        let (global_index, _) = wings_abi::decode_request_capability(owner.scheduler, capability)
            .ok_or(crate::VmError::InvalidCapability)?;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pending = inner
            .slots
            .get_mut(local_idx)
            .filter(|s| s.generation != 0)
            .and_then(|s| s.pending.as_mut())
            .filter(|p| {
                p.owner == owner
                    && p.capability == capability
                    && p.completion.is_some()
                    && !p.delivering
            })
            .ok_or(crate::VmError::InvalidCapability)?;
        if pending.outcome.is_none() {
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                RequestOutcome::Cancelled
            });
        }
        inner.refresh_slot_bits(local_idx);
        self.sync_shard_counts(shard, &inner);
        Ok(())
    }

    pub(in crate::scheduler) fn finish_in_state(&self, key: RequestKey, outcome: RequestOutcome) {
        let global_index = key.slot as usize;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = inner
            .slots
            .get_mut(local_idx)
            .filter(|s| s.generation == key.generation)
        else {
            return;
        };
        if let Some(pending) = &mut slot.pending {
            if pending.outcome.is_none() {
                pending.outcome = Some(if Instant::now() >= pending.deadline {
                    RequestOutcome::TimedOut
                } else {
                    outcome
                });
            }
            pending.publisher = false;
        }
        inner.retire_local(local_idx);
        self.sync_shard_counts(shard, &inner);
    }

    pub(in crate::scheduler) fn pop_expired_for_fast_delivery(
        &self,
        now: Instant,
        out: &mut Vec<ReadyDelivery>,
    ) {
        if self.completions_pending.load(Ordering::Acquire) == 0 {
            return;
        }
        let now_ns = self.deadline_ns(now);
        for (shard_idx, shard) in self.shards.iter().enumerate() {
            if shard.earliest_ns.load(Ordering::Acquire) > now_ns {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            for w in 0..inner.words {
                let mut waiting = inner.maybe_active[w] & !inner.ready_bits[w];
                while waiting != 0 {
                    let bit = waiting.trailing_zeros() as usize;
                    waiting &= waiting - 1;
                    let local_idx = (w << 6) + bit;
                    if local_idx >= inner.slots.len() {
                        continue;
                    }
                    let slot_generation = inner.slots[local_idx].generation;
                    let mut changed = false;
                    if let Some(pending) = &mut inner.slots[local_idx].pending {
                        if pending.outcome.is_none()
                            && pending.completion.is_some()
                            && !pending.delivering
                            && !pending.owner_retired
                            && now >= pending.deadline
                        {
                            pending.outcome = Some(RequestOutcome::TimedOut);
                            let completion = pending.completion.take().expect("armed completion");
                            pending.delivering = true;
                            out.push(ReadyDelivery {
                                global_index: self.join_index(shard_idx, local_idx),
                                generation: slot_generation,
                                owner: pending.owner,
                                capability: pending.capability,
                                outcome: RequestOutcome::TimedOut,
                                completion,
                            });
                            changed = true;
                        }
                    }
                    if changed {
                        inner.refresh_slot_bits(local_idx);
                    }
                }
            }
            self.sync_shard_counts(shard, &inner);
        }
    }
}

impl Shared {
    pub(in crate::scheduler) fn complete_language_reply(
        &self,
        worker_index: Option<usize>,
        key: RequestKey,
        outcome: RequestOutcome,
    ) {
        if let Some(item) = self.requests.take_for_fast_delivery(key, outcome) {
            self.deliver_ready_completion(worker_index, item);
        }
        self.publish_next_deadline();
    }

    pub(in crate::scheduler) fn deliver_ready_completion(
        &self,
        worker_index: Option<usize>,
        item: ReadyDelivery,
    ) {
        let owner_account = item.completion.owner_account.clone();
        let handler = item.completion.handler.clone();
        let max_steps = item.completion.max_steps;
        let message = build_completion_envelope(item.capability, item.outcome, item.completion);

        let mut pending_msg = Some(message);
        let pushed = if self.identity == item.owner.scheduler
            && !self.run_queues.closed.load(Ordering::Acquire)
        {
            self.fast_slots
                .get(item.owner.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(
                        item.owner.generation,
                        self.fast_slot_contention(),
                        |mailbox| {
                            if mailbox.is_stopping()
                                || mailbox.is_retired()
                                || self.run_queues.closed.load(Ordering::Acquire)
                            {
                                let mut returned = pending_msg.take().expect("completion message");
                                let restored = returned
                                    .take_charge_handle(&owner_account)
                                    .into_reservation();
                                return Err((
                                    true,
                                    Completion {
                                        owner_account: owner_account.clone(),
                                        handler: handler.clone(),
                                        max_steps,
                                        charge: restored,
                                    },
                                ));
                            }
                            if mailbox.occupancy_hint() >= mailbox.capacity() {
                                let mut returned = pending_msg.take().expect("completion message");
                                let restored = returned
                                    .take_charge_handle(&owner_account)
                                    .into_reservation();
                                return Err((
                                    false,
                                    Completion {
                                        owner_account: owner_account.clone(),
                                        handler: handler.clone(),
                                        max_steps,
                                        charge: restored,
                                    },
                                ));
                            }
                            let msg = pending_msg.take().expect("completion message");
                            match mailbox.try_push_fast_returning(&self.run_queues.closed, msg) {
                                Ok(true) => Ok(None),
                                Ok(false) => Ok(Some(mailbox.clone())),
                                Err((err, mut returned)) => {
                                    let restored = returned
                                        .take_charge_handle(&owner_account)
                                        .into_reservation();
                                    Err((
                                        matches!(err, FastPushError::ClosedOrStopped),
                                        Completion {
                                            owner_account: owner_account.clone(),
                                            handler: handler.clone(),
                                            max_steps,
                                            charge: restored,
                                        },
                                    ))
                                }
                            }
                        },
                    )
                })
        } else {
            None
        };

        match pushed {
            Some(Ok(to_enqueue)) => {
                self.requests
                    .finish_fast_delivery(item.global_index, item.generation);
                if let Some(mb) = to_enqueue {
                    if let Some(w) = worker_index {
                        self.run_queues.enqueue_lifo_pushed(w, mb);
                    } else {
                        self.run_queues.enqueue_fast_pushed(mb);
                    }
                }
            }
            Some(Err((true, dropped_comp))) => {
                self.requests
                    .abandon_fast_delivery(item.global_index, item.generation);
                drop(dropped_comp);
            }
            Some(Err((false, restored_comp))) => {
                if self
                    .requests
                    .defer_fast_delivery(item.global_index, item.generation, restored_comp)
                    .is_ok()
                {
                    self.flag_deferred_request();
                }
            }
            None => {
                let mut returned = pending_msg.take().expect("unpushed completion");
                let restored = returned
                    .take_charge_handle(&owner_account)
                    .into_reservation();
                let restored_comp = Completion {
                    owner_account,
                    handler,
                    max_steps,
                    charge: restored,
                };
                if self.run_queues.closed.load(Ordering::Acquire) {
                    self.requests
                        .abandon_fast_delivery(item.global_index, item.generation);
                    drop(restored_comp);
                } else if self
                    .requests
                    .defer_fast_delivery(item.global_index, item.generation, restored_comp)
                    .is_ok()
                {
                    self.flag_deferred_request();
                }
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn flag_deferred_request(&self) {
        self.run_queues
            .ready_mask
            .fetch_or(WAKE_GLOBAL_BIT, Ordering::SeqCst);
        WakeSignal::ALL.fire(&self.run_queues.changed);
    }

    #[inline]
    pub(in crate::scheduler) fn earliest_deadline(&self) -> Option<Instant> {
        match (self.timers.next_deadline(), self.requests.next_deadline()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn publish_next_deadline(&self) {
        loop {
            let epoch = self.run_queues.timer_epoch();
            let deadline = self.earliest_deadline();
            if self.run_queues.publish_next_timer_checked(epoch, deadline) {
                break;
            }
        }
    }

    pub(in crate::scheduler) fn drain_due_requests(&self, now: Instant) {
        let mut expired = Vec::new();
        self.requests
            .pop_expired_for_fast_delivery(now, &mut expired);
        for item in expired {
            self.deliver_ready_completion(None, item);
        }
    }
}
