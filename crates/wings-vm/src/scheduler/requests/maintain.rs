use std::sync::atomic::Ordering;
use std::time::Instant;

use super::super::ready::WakeSignal;
use super::super::*;
use super::delivery::build_completion_envelope;
use super::{RequestHub, RequestShardInner};
use crate::RequestOutcome;

impl State {
    pub(in crate::scheduler) fn maintain_requests(
        &mut self,
        identity: u64,
        now: Instant,
    ) -> WakeSignal {
        if !self.requests.has_maintain_work(now) {
            return WakeSignal::NONE;
        }
        let requests = self.requests.clone();
        let mut wake = WakeSignal::NONE;
        let shard_count = requests.shards.len();
        let now_ns = requests.deadline_ns(now);
        for shard_idx in 0..shard_count {
            let shard = &requests.shards[shard_idx];
            if shard.ready_len.load(Ordering::Acquire) == 0
                && shard.earliest_ns.load(Ordering::Acquire) > now_ns
            {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            // Candidates come from two bounded sources instead of a full
            // `maybe_active` scan: the ready bitmap (replies already armed
            // for delivery) and the deadline-ordered index's due prefix
            // (timeouts). Work is proportional to what actually needs it.
            let mut candidates = Vec::new();
            if inner.ready_count > 0 {
                for w in 0..inner.words {
                    let mut bits = inner.ready_bits[w];
                    while bits != 0 {
                        let bit = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        let local_idx = (w << 6) + bit;
                        if local_idx < inner.slots.len() {
                            candidates.push(local_idx);
                        }
                    }
                }
            }
            let mut expired = Vec::new();
            inner.pop_due_deadlines(now_ns, &mut expired);
            for local_idx in expired {
                let slot_generation = inner.slots[local_idx].generation;
                if let Some(pending) = inner.slots[local_idx].pending.as_mut() {
                    if RequestShardInner::is_armed(pending) && now >= pending.deadline {
                        pending.outcome = Some(RequestOutcome::TimedOut);
                        requests
                            .record_timeout_lag(now.saturating_duration_since(pending.deadline));
                        inner.refresh_slot_bits_indexed(&requests, local_idx);
                        if inner.slots[local_idx].generation == slot_generation
                            && !candidates.contains(&local_idx)
                        {
                            candidates.push(local_idx);
                        }
                    }
                }
            }
            let mut to_enqueue = Vec::new();
            for local_idx in candidates {
                let Some(pending) = inner.slots[local_idx].pending.as_ref() else {
                    continue;
                };
                let owner = pending.owner;
                let Ok(actor) = self.actor(identity, owner) else {
                    let pending_mut = inner.slots[local_idx]
                        .pending
                        .as_mut()
                        .expect("pending completion");
                    if pending_mut.completion.take().is_some() {
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                    pending_mut.owner_retired = true;
                    pending_mut.publisher = false;
                    inner.retire_local(&requests, local_idx);
                    continue;
                };
                if actor.stopping {
                    let pending_mut = inner.slots[local_idx]
                        .pending
                        .as_mut()
                        .expect("pending completion");
                    if pending_mut.completion.take().is_some() {
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                    }
                    pending_mut.owner_retired = true;
                    pending_mut.publisher = false;
                    inner.retire_local(&requests, local_idx);
                    continue;
                }
                if pending.outcome.is_none() {
                    inner.refresh_slot_bits_indexed(&requests, local_idx);
                    continue;
                }
                let pending_mut = inner.slots[local_idx]
                    .pending
                    .as_mut()
                    .expect("ready completion");
                let completion = pending_mut.completion.take().expect("completion route");
                let capability = pending_mut.capability;
                let created_ns = pending_mut.created_ns;
                let outcome = pending_mut.outcome.clone().expect("terminal completion");
                let kind = RequestHub::outcome_kind(&outcome);
                let owner_account = completion.owner_account.clone();
                let handler_clone = completion.handler.clone();
                let max_steps = completion.max_steps;
                let message = build_completion_envelope(capability, outcome, completion);
                let owner_actor = self.actor_mut(identity, owner).expect("completion owner");
                match owner_actor.mailbox.push_admitted(message) {
                    None => {
                        requests.record_delivered(kind, created_ns);
                        if let Some(pending_mut) = inner.slots[local_idx].pending.as_mut() {
                            pending_mut.publisher = false;
                        }
                        self.requests
                            .completions_pending
                            .fetch_sub(1, Ordering::AcqRel);
                        inner.retire_local(&requests, local_idx);
                        to_enqueue.push(owner);
                    }
                    Some(mut returned) => {
                        let restored_charge = returned
                            .take_charge_handle(&owner_account)
                            .into_reservation();
                        inner.slots[local_idx]
                            .pending
                            .as_mut()
                            .expect("ready completion")
                            .completion = Some(Completion {
                            owner_account,
                            handler: handler_clone,
                            max_steps,
                            charge: restored_charge,
                        });
                        inner.refresh_slot_bits_indexed(&requests, local_idx);
                    }
                }
            }
            requests.sync_shard_counts(shard, &inner);
            drop(inner);
            for owner in to_enqueue {
                wake = wake.combine(self.enqueue(owner));
            }
        }
        wake
    }
}
