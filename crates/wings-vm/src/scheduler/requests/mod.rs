mod delivery;
mod fast_effect;
mod maintain;

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::*;
use crate::RequestOutcome;

static NEXT_REQ_WORKER_HINT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static REQ_SHARD_HINT: Cell<usize> =
        Cell::new(NEXT_REQ_WORKER_HINT.fetch_add(1, Ordering::Relaxed));
}

#[inline]
pub(super) fn thread_request_hint() -> usize {
    REQ_SHARD_HINT.with(Cell::get)
}

pub(super) struct ReadyDelivery {
    pub(super) global_index: usize,
    pub(super) generation: u64,
    pub(super) owner: SchedulerPid,
    pub(super) capability: i64,
    pub(super) outcome: RequestOutcome,
    pub(super) completion: Completion,
}

#[repr(align(64))]
struct RequestShard {
    inner: Mutex<RequestShardInner>,
    earliest_ns: AtomicU64,
    ready_len: AtomicUsize,
    active_len: AtomicUsize,
}

struct RequestShardInner {
    slots: Box<[RequestSlot]>,
    maybe_active: Box<[u64]>,
    free_bits: Box<[u64]>,
    ready_bits: Box<[u64]>,
    words: usize,
    free_hint: usize,
    active_count: usize,
    ready_count: usize,
    /// Deadline-ordered index of armed waiting requests, keyed by
    /// `(deadline_ns, insertion_seq)` so maintenance and expiry pops only
    /// visit the due prefix instead of scanning every active slot. Each slot
    /// records its exact `deadline_key` so early completion, cancellation, or
    /// retirement removes the entry in O(log N) without leaving stale keys.
    deadline_index: std::collections::BTreeMap<(u64, u32), (u32, u64)>,
    deadline_seq: u32,
}

impl RequestShardInner {
    fn new(local_cap: usize) -> Result<Self, String> {
        let mut slots_vec = Vec::new();
        slots_vec
            .try_reserve_exact(local_cap)
            .map_err(|_| "request shard slot allocation failed")?;
        slots_vec.resize_with(local_cap, || RequestSlot {
            generation: 1,
            pending: None,
            deadline_key: None,
        });
        let words = local_cap.div_ceil(64);
        let alloc_words = |fill: u64| -> Result<Box<[u64]>, String> {
            let mut v = Vec::new();
            v.try_reserve_exact(words)
                .map_err(|_| "request shard bitset allocation failed")?;
            v.resize(words, fill);
            Ok(v.into_boxed_slice())
        };
        let maybe_active = alloc_words(0)?;
        let ready_bits = alloc_words(0)?;
        let mut free_bits = alloc_words(0)?;
        for (w, slot_bits) in free_bits.iter_mut().enumerate().take(words) {
            let start = w * 64;
            let count = local_cap.saturating_sub(start).min(64);
            *slot_bits = if count == 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
        }
        Ok(Self {
            slots: slots_vec.into_boxed_slice(),
            maybe_active,
            free_bits,
            ready_bits,
            words,
            free_hint: 0,
            active_count: 0,
            ready_count: 0,
            deadline_index: std::collections::BTreeMap::new(),
            deadline_seq: 0,
        })
    }

    /// Refreshes the slot's bitmaps and keeps the deadline index coherent:
    /// any previously indexed key for `local_idx` is removed by exact key
    /// (even if `pending` was just retired), and an armed slot is indexed.
    #[inline]
    fn refresh_slot_bits_indexed(&mut self, hub: &RequestHub, local_idx: usize) {
        self.refresh_slot_bits(local_idx);
        let should_index = self.slots[local_idx]
            .pending
            .as_ref()
            .is_some_and(Self::is_armed);
        if should_index {
            if let Some(pending) = self.slots[local_idx].pending.as_ref() {
                let desired_ns = hub.deadline_ns(pending.deadline);
                if let Some((existing_ns, _)) = self.slots[local_idx].deadline_key {
                    if existing_ns == desired_ns {
                        return;
                    }
                }
            }
            self.remove_deadline_entry(local_idx);
            self.index_deadline(hub, local_idx);
        } else {
            self.remove_deadline_entry(local_idx);
        }
    }

    /// An armed waiting request: no outcome yet, an owner-side completion
    /// staged, and not mid-delivery. Exactly these requests can time out.
    #[inline]
    fn is_armed(pending: &crate::scheduler::envelope::Pending) -> bool {
        pending.outcome.is_none() && pending.completion.is_some() && !pending.delivering
    }

    /// Inserts the deadline index entry for an armed request.
    #[inline]
    fn index_deadline(&mut self, hub: &RequestHub, local_idx: usize) {
        let slot = &mut self.slots[local_idx];
        if let Some(pending) = slot.pending.as_ref().filter(|p| Self::is_armed(p)) {
            let key = (hub.deadline_ns(pending.deadline), self.deadline_seq);
            self.deadline_seq = self.deadline_seq.wrapping_add(1);
            self.deadline_index
                .insert(key, (local_idx as u32, slot.generation));
            slot.deadline_key = Some(key);
        }
    }

    /// Removes the exact deadline index entry recorded on `local_idx`, if any.
    #[inline]
    fn remove_deadline_entry(&mut self, local_idx: usize) {
        if let Some(key) = self.slots[local_idx].deadline_key.take() {
            self.deadline_index.remove(&key);
        }
    }

    /// Drains the deadline-index prefix up to `now_ns`, keeping only entries
    /// whose slot is still armed at the same generation.
    fn pop_due_deadlines(&mut self, now_ns: u64, out: &mut Vec<usize>) {
        while let Some((&(key_ns, seq), &(idx, generation))) = self.deadline_index.first_key_value()
        {
            if key_ns > now_ns {
                break;
            }
            self.deadline_index.pop_first();
            let local_idx = idx as usize;
            if local_idx >= self.slots.len() {
                continue;
            }
            let slot = &mut self.slots[local_idx];
            if slot.generation != generation {
                continue;
            }
            if slot.deadline_key == Some((key_ns, seq)) {
                slot.deadline_key = None;
            }
            if slot.pending.as_ref().is_some_and(Self::is_armed) {
                out.push(local_idx);
            }
        }
    }

    #[inline]
    fn refresh_slot_bits(&mut self, local_idx: usize) {
        let w = local_idx >> 6;
        let mask = 1u64 << (local_idx & 63);
        let was_active = (self.maybe_active[w] & mask) != 0;
        let was_ready = (self.ready_bits[w] & mask) != 0;
        let slot = &self.slots[local_idx];
        let (is_active, is_ready) = if let Some(pending) = slot.pending.as_ref() {
            self.maybe_active[w] |= mask;
            self.free_bits[w] &= !mask;
            let ready =
                pending.outcome.is_some() && pending.completion.is_some() && !pending.delivering;
            if ready {
                self.ready_bits[w] |= mask;
            } else {
                self.ready_bits[w] &= !mask;
            }
            (true, ready)
        } else {
            self.maybe_active[w] &= !mask;
            self.ready_bits[w] &= !mask;
            if slot.generation != 0 {
                self.free_bits[w] |= mask;
                if w < self.free_hint {
                    self.free_hint = w;
                }
            } else {
                self.free_bits[w] &= !mask;
            }
            (false, false)
        };
        if is_active && !was_active {
            self.active_count += 1;
        } else if !is_active && was_active {
            self.active_count -= 1;
        }
        if is_ready && !was_ready {
            self.ready_count += 1;
        } else if !is_ready && was_ready {
            self.ready_count -= 1;
        }
    }

    #[inline]
    fn summary(&self, _hub: &RequestHub) -> (usize, usize, u64) {
        let earliest = self
            .deadline_index
            .first_key_value()
            .map_or(u64::MAX, |((ns, _), _)| *ns);
        (self.active_count, self.ready_count, earliest)
    }

    fn retire_local(&mut self, hub: &RequestHub, local_idx: usize) {
        retire_request(&mut self.slots[local_idx]);
        self.refresh_slot_bits_indexed(hub, local_idx);
    }
}

pub(super) struct RequestHub {
    shards: Box<[RequestShard]>,
    shard_mask: usize,
    shard_shift: u32,
    active_total: AtomicUsize,
    completions_pending: AtomicUsize,
    ready_total: AtomicUsize,
    /// Completions handed to owners, indexed by `OUTCOME_*`.
    delivered: [AtomicU64; 4],
    epoch: Instant,
}

impl RequestHub {
    pub(super) fn accounting_bytes(capacity: usize, workers: usize) -> usize {
        let shard_count = workers.next_power_of_two().clamp(1, 16);
        let shard_shift = shard_count.trailing_zeros();
        let mut word_total = 0usize;
        for s in 0..shard_count {
            let local_cap = (capacity + shard_count - 1 - s) >> shard_shift;
            word_total += local_cap.div_ceil(64);
        }
        std::mem::size_of::<Self>()
            + shard_count * std::mem::size_of::<RequestShard>()
            + capacity * std::mem::size_of::<RequestSlot>()
            + word_total * 3 * std::mem::size_of::<u64>()
    }

    pub(super) fn new(capacity: usize, workers: usize) -> Result<Arc<Self>, String> {
        let shard_count = workers.next_power_of_two().clamp(1, 16);
        let shard_mask = shard_count - 1;
        let shard_shift = shard_count.trailing_zeros();
        let mut shards = Vec::new();
        shards
            .try_reserve_exact(shard_count)
            .map_err(|_| "request hub shard allocation failed")?;
        for s in 0..shard_count {
            let local_cap = (capacity + shard_count - 1 - s) >> shard_shift;
            shards.push(RequestShard {
                inner: crate::native_sync::mutex(RequestShardInner::new(local_cap)?),
                earliest_ns: AtomicU64::new(u64::MAX),
                ready_len: AtomicUsize::new(0),
                active_len: AtomicUsize::new(0),
            });
        }
        Ok(Arc::new(Self {
            shards: shards.into_boxed_slice(),
            shard_mask,
            shard_shift,
            active_total: AtomicUsize::new(0),
            completions_pending: AtomicUsize::new(0),
            ready_total: AtomicUsize::new(0),
            delivered: std::array::from_fn(|_| AtomicU64::new(0)),
            epoch: Instant::now(),
        }))
    }

    #[inline]
    fn split_index(&self, global_index: usize) -> (usize, usize) {
        (
            global_index & self.shard_mask,
            global_index >> self.shard_shift,
        )
    }

    #[inline]
    fn join_index(&self, shard_idx: usize, local_idx: usize) -> usize {
        (local_idx << self.shard_shift) | shard_idx
    }

    #[inline]
    pub(super) fn deadline_ns(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u64::MAX as u128 - 1) as u64
    }

    #[inline]
    fn sync_shard_counts(&self, shard: &RequestShard, inner: &RequestShardInner) {
        let (new_active, new_ready, earliest) = inner.summary(self);
        let prev_active = shard.active_len.swap(new_active, Ordering::AcqRel);
        if new_active > prev_active {
            self.active_total
                .fetch_add(new_active - prev_active, Ordering::AcqRel);
        } else if prev_active > new_active {
            self.active_total
                .fetch_sub(prev_active - new_active, Ordering::AcqRel);
        }
        let prev_ready = shard.ready_len.swap(new_ready, Ordering::AcqRel);
        if new_ready > prev_ready {
            self.ready_total
                .fetch_add(new_ready - prev_ready, Ordering::AcqRel);
        } else if prev_ready > new_ready {
            self.ready_total
                .fetch_sub(prev_ready - new_ready, Ordering::AcqRel);
        }
        shard.earliest_ns.store(earliest, Ordering::Release);
    }

    #[inline]
    pub(super) fn is_empty_fast(&self) -> bool {
        self.pending_count() == 0
    }

    pub(super) fn pending_count(&self) -> usize {
        self.active_total.load(Ordering::Acquire)
    }

    pub(in crate::scheduler) fn ready_count(&self) -> usize {
        self.ready_total.load(Ordering::Acquire)
    }

    /// Counts one completion built for an owner. Replies, timeouts,
    /// cancellations, and failures are separate monotonic totals.
    #[inline]
    pub(in crate::scheduler) fn record_delivered(&self, outcome: &RequestOutcome) {
        let index = match outcome {
            RequestOutcome::TimedOut => 1,
            RequestOutcome::Cancelled => 2,
            RequestOutcome::Failed => 3,
            _ => 0,
        };
        self.delivered[index].fetch_add(1, Ordering::Relaxed);
    }

    /// `[replied, timed_out, cancelled, failed]` completion totals.
    pub(in crate::scheduler) fn delivered_totals(&self) -> [u64; 4] {
        std::array::from_fn(|i| self.delivered[i].load(Ordering::Relaxed))
    }

    #[inline]
    pub(super) fn has_ready_completions(&self) -> bool {
        self.ready_total.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub(super) fn has_maintain_work(&self, now: Instant) -> bool {
        if self.completions_pending.load(Ordering::Acquire) == 0 {
            return false;
        }
        if self.ready_total.load(Ordering::Acquire) != 0 {
            return true;
        }
        let now_ns = self.deadline_ns(now);
        self.shards
            .iter()
            .any(|s| s.earliest_ns.load(Ordering::Acquire) <= now_ns)
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let mut min_ns = u64::MAX;
        for shard in self.shards.iter() {
            min_ns = min_ns.min(shard.earliest_ns.load(Ordering::Acquire));
        }
        (min_ns != u64::MAX)
            .then(|| self.epoch.checked_add(Duration::from_nanos(min_ns)))
            .flatten()
    }

    pub(super) fn claim_slot(&self, worker_hint: usize) -> Option<(usize, u64)> {
        let count = self.shards.len();
        let start = worker_hint & self.shard_mask;
        for offset in 0..count {
            let shard_idx = (start + offset) & self.shard_mask;
            let shard = &self.shards[shard_idx];
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.words == 0 {
                continue;
            }
            for w_off in 0..inner.words {
                let w = (inner.free_hint + w_off) % inner.words;
                let mut bits = inner.free_bits[w];
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    let local_idx = (w << 6) + bit;
                    if local_idx < inner.slots.len()
                        && inner.slots[local_idx].generation != 0
                        && inner.slots[local_idx].pending.is_none()
                    {
                        inner.free_bits[w] &= !(1u64 << bit);
                        inner.free_hint = w;
                        let generation = inner.slots[local_idx].generation;
                        return Some((self.join_index(shard_idx, local_idx), generation));
                    }
                    bits &= bits - 1;
                }
            }
        }
        None
    }

    pub(super) fn abort_claim(&self, global_index: usize) {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
    }

    /// Stages a claimed request with `delivering = true` before pushing the
    /// request envelope to the target mailbox so concurrent maintenance/expiry
    /// cannot deliver a completion unless the push succeeds.
    pub(super) fn stage_claim(&self, global_index: usize, mut pending: Pending) {
        pending.delivering = true;
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        if pending.completion.is_some() {
            self.completions_pending.fetch_add(1, Ordering::AcqRel);
        }
        inner.slots[local_idx].pending = Some(pending);
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
    }

    /// Commits a staged request after the target mailbox accepted its envelope.
    /// If a fast peer worker already completed the reply (or target retired)
    /// during the push window, returns `Some(ReadyDelivery)` for immediate delivery.
    pub(super) fn finish_stage(&self, global_index: usize) -> Option<ReadyDelivery> {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot_generation = inner.slots[local_idx].generation;
        let mut ready = None;
        if let Some(pending) = &mut inner.slots[local_idx].pending {
            pending.delivering = false;
            if pending.outcome.is_some() && !pending.owner_retired {
                if let Some(completion) = pending.completion.take() {
                    pending.delivering = true;
                    ready = Some(ReadyDelivery {
                        global_index,
                        generation: slot_generation,
                        owner: pending.owner,
                        capability: pending.capability,
                        outcome: pending.outcome.clone().expect("completed staged outcome"),
                        completion,
                    });
                }
            }
        }
        inner.retire_local(self, local_idx);
        self.sync_shard_counts(shard, &inner);
        ready
    }

    pub(super) fn disarm_and_abort(&self, global_index: usize) -> Option<Pending> {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let taken = inner.slots[local_idx].pending.take();
        if let Some(ref p) = taken {
            if p.completion.is_some() {
                self.completions_pending.fetch_sub(1, Ordering::AcqRel);
            }
        }
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
        taken
    }

    pub(super) fn clear_all(&self) {
        for shard in self.shards.iter() {
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            for idx in 0..inner.slots.len() {
                inner.slots[idx].pending = None;
                inner.slots[idx].deadline_key = None;
                inner.refresh_slot_bits(idx);
            }
            inner.deadline_index.clear();
            inner.free_hint = 0;
            inner.active_count = 0;
            inner.ready_count = 0;
            self.sync_shard_counts(shard, &inner);
        }
        self.completions_pending.store(0, Ordering::Release);
    }

    pub(super) fn retire_actor(&self, pid: SchedulerPid, now: Instant) {
        if self.is_empty_fast() {
            return;
        }
        for shard in self.shards.iter() {
            if shard.active_len.load(Ordering::Acquire) == 0 {
                continue;
            }
            let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
            for w in 0..inner.words {
                let mut bits = inner.maybe_active[w];
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let idx = (w << 6) + bit;
                    if idx >= inner.slots.len() {
                        inner.maybe_active[w] &= !(1u64 << bit);
                        continue;
                    }
                    if let Some(pending) = &mut inner.slots[idx].pending {
                        if pending.owner == pid {
                            if pending.completion.take().is_some() {
                                self.completions_pending.fetch_sub(1, Ordering::AcqRel);
                            }
                            pending.owner_retired = true;
                            pending.publisher = false;
                        }
                        if pending.target == pid {
                            pending.publisher = false;
                            if pending.outcome.is_none() {
                                pending.outcome = Some(if now >= pending.deadline {
                                    RequestOutcome::TimedOut
                                } else {
                                    RequestOutcome::Failed
                                });
                            }
                        }
                    }
                    inner.retire_local(self, idx);
                }
            }
            self.sync_shard_counts(shard, &inner);
        }
    }

    #[cfg(test)]
    pub(super) fn test_with_slot_mut<R>(
        &self,
        global_index: usize,
        f: impl FnOnce(&mut RequestSlot) -> R,
    ) -> R {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let shard = &self.shards[shard_idx];
        let mut inner = shard.inner.lock().unwrap_or_else(|e| e.into_inner());
        let had_comp = inner.slots[local_idx]
            .pending
            .as_ref()
            .is_some_and(|p| p.completion.is_some());
        let res = f(&mut inner.slots[local_idx]);
        let has_comp = inner.slots[local_idx]
            .pending
            .as_ref()
            .is_some_and(|p| p.completion.is_some());
        if !had_comp && has_comp {
            self.completions_pending.fetch_add(1, Ordering::AcqRel);
        } else if had_comp && !has_comp {
            self.completions_pending.fetch_sub(1, Ordering::AcqRel);
        }
        inner.refresh_slot_bits_indexed(self, local_idx);
        self.sync_shard_counts(shard, &inner);
        res
    }

    #[cfg(test)]
    pub(super) fn test_with_slot<R>(
        &self,
        global_index: usize,
        f: impl FnOnce(&RequestSlot) -> R,
    ) -> R {
        let (shard_idx, local_idx) = self.split_index(global_index);
        let inner = self.shards[shard_idx]
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f(&inner.slots[local_idx])
    }

    #[cfg(test)]
    pub(super) fn test_all_empty(&self) -> bool {
        self.is_empty_fast()
    }

    #[cfg(test)]
    pub(super) fn test_completions_pending(&self) -> usize {
        self.completions_pending.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn test_ready_total(&self) -> usize {
        self.ready_total.load(Ordering::Acquire)
    }
}

pub(super) fn retire_request(slot: &mut RequestSlot) {
    if slot.pending.as_ref().is_some_and(|pending| {
        !pending.publisher && pending.completion.is_none() && !pending.delivering
    }) {
        slot.pending.take();
        // Request capabilities carry 36 generation bits. A generation beyond
        // that field could never be encoded, so retire the slot at the
        // boundary instead, keeping every issued capability resolvable and
        // turning an otherwise unbounded stall into honest capacity
        // exhaustion after ~2^36 uses of one slot.
        match slot.generation.checked_add(1) {
            Some(next) if next <= wings_abi::MAX_REQUEST_GENERATION => slot.generation = next,
            _ => slot.generation = 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{RequestSlot, retire_request};
    use crate::scheduler::envelope::Pending;
    use crate::{RequestOutcome, ResourceAccount};
    use crate::{Reservation, Resources, SchedulerPid};

    fn pending(account: &ResourceAccount) -> Pending {
        Pending {
            owner: SchedulerPid {
                scheduler: 1,
                slot: 0,
                generation: 1,
            },
            target: SchedulerPid {
                scheduler: 1,
                slot: 1,
                generation: 1,
            },
            capability: 1,
            deadline: Instant::now(),
            outcome: None,
            publisher: false,
            delivering: false,
            owner_retired: false,
            completion: None,
            _charge: Reservation::from_raw_bytes(account, 8),
        }
    }

    #[test]
    fn fold_boundary_retires_the_slot_permanently() {
        let limit = Resources {
            bytes: 1 << 20,
            processes: 2,
            messages: 2,
            requests: 2,
        };
        let account = ResourceAccount::vm(limit);
        for (start, expected) in [
            (1u64, 2u64),
            (
                wings_abi::MAX_REQUEST_GENERATION - 1,
                wings_abi::MAX_REQUEST_GENERATION,
            ),
            (wings_abi::MAX_REQUEST_GENERATION, 0),
            (wings_abi::MAX_REQUEST_GENERATION + 1, 0),
            (u64::MAX, 0),
        ] {
            let mut slot = RequestSlot {
                generation: start,
                pending: Some(pending(&account)),
                deadline_key: None,
            };
            retire_request(&mut slot);
            assert!(slot.pending.is_none());
            assert_eq!(slot.generation, expected, "generation {start}");
        }
    }

    #[test]
    fn timeout_fast_delivery_retires_slot_even_while_publisher_is_still_true() {
        let limit = Resources {
            bytes: 1 << 20,
            processes: 2,
            messages: 2,
            requests: 2,
        };
        let account = ResourceAccount::vm(limit);
        let hub = super::RequestHub::new(2, 1).unwrap();
        let (idx, generation) = hub.claim_slot(0).unwrap();
        let mut p = pending(&account);
        p.publisher = true;
        p.delivering = true;
        hub.stage_claim(idx, p);
        hub.completions_pending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        hub.finish_fast_delivery(idx, generation);
        assert!(hub.test_all_empty());
        assert_eq!(hub.test_completions_pending(), 0);
        let (idx2, generation2) = hub.claim_slot(0).unwrap();
        assert_eq!(idx2, idx);
        assert_eq!(generation2, generation + 1);
        hub.abort_claim(idx2);
    }

    #[test]
    fn delivered_outcomes_are_counted_by_kind() {
        let hub = super::RequestHub::new(4, 1).unwrap();
        hub.record_delivered(&RequestOutcome::Reply(1));
        hub.record_delivered(&RequestOutcome::Reply(2));
        hub.record_delivered(&RequestOutcome::TimedOut);
        hub.record_delivered(&RequestOutcome::Cancelled);
        hub.record_delivered(&RequestOutcome::Failed);
        assert_eq!(hub.delivered_totals(), [2, 1, 1, 1]);
    }

    #[test]
    fn early_retire_removes_deadline_index_entry_and_tracks_o1_counts() {
        let limit = Resources {
            bytes: 1 << 20,
            processes: 2,
            messages: 2,
            requests: 16,
        };
        let account = ResourceAccount::vm(limit);
        let hub = super::RequestHub::new(256, 2).unwrap();
        let far = Instant::now() + std::time::Duration::from_secs(60);
        for _ in 0..32 {
            let (idx, generation) = hub.claim_slot(0).unwrap();
            let mut p = pending(&account);
            p.deadline = far;
            p.publisher = true;
            hub.stage_claim(idx, p);
            // Arm the slot directly via test helper.
            hub.test_with_slot_mut(idx, |slot| {
                let p = slot.pending.as_mut().unwrap();
                p.delivering = false;
            });
            // Simulate early completion and retirement.
            hub.finish_in_state(
                crate::scheduler::envelope::RequestKey {
                    slot: idx as u32,
                    generation,
                },
                crate::RequestOutcome::Reply(42),
            );
        }
        assert!(hub.test_all_empty());
        assert_eq!(hub.test_ready_total(), 0);
        assert!(hub.next_deadline().is_none());
        for shard in hub.shards.iter() {
            let inner = shard.inner.lock().unwrap();
            assert!(inner.deadline_index.is_empty());
            assert_eq!(inner.active_count, 0);
            assert_eq!(inner.ready_count, 0);
        }
    }
}
