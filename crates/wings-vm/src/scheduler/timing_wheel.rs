use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Envelope, ScheduledTimer, SchedulerPid, TimerEntry};
use crate::ingress_requests::ReplyTable;
use crate::{Reservation, ResourceAccount};

const WHEEL_SLOTS: usize = 64;
const WHEEL_MASK: u64 = (WHEEL_SLOTS - 1) as u64;

/// Hashed 64-slot (1 ms/tick) timing wheel with overflow min-heap and exact
/// `(deadline, seq)` FIFO ordering for due timers.
///
/// Near-term timers (`< 64 ms`) insert into a wheel slot in `O(1)` without
/// heapify overhead; `next_deadline()` is `O(1)` via a cached minimum; and
/// empty wheel slots are skipped in `O(1)` via a 64-bit `occupied` bitmask.
pub(super) struct TimerWheel {
    epoch: Instant,
    current_tick: u64,
    occupied: u64,
    slots: [Vec<TimerEntry>; WHEEL_SLOTS],
    overflow: BinaryHeap<TimerEntry>,
    ready: BinaryHeap<TimerEntry>,
    len: usize,
    earliest: Option<Instant>,
}

impl Default for TimerWheel {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerWheel {
    pub(super) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            current_tick: 0,
            occupied: 0,
            slots: std::array::from_fn(|_| Vec::new()),
            overflow: BinaryHeap::new(),
            ready: BinaryHeap::new(),
            len: 0,
            earliest: None,
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.earliest
    }

    #[inline]
    fn tick_of(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    pub(super) fn push(&mut self, entry: TimerEntry) {
        let deadline = entry.0.deadline;
        if self.earliest.is_none_or(|head| deadline < head) {
            self.earliest = Some(deadline);
        }
        let tick = self.tick_of(deadline);
        if tick < self.current_tick {
            self.ready.push(entry);
        } else if tick < self.current_tick.saturating_add(WHEEL_SLOTS as u64) {
            let idx = (tick & WHEEL_MASK) as usize;
            self.slots[idx].push(entry);
            self.occupied |= 1u64 << idx;
        } else {
            self.overflow.push(entry);
        }
        self.len += 1;
    }

    /// Pops the earliest `(deadline, seq)` timer whose deadline is `<= now`.
    pub(super) fn pop_due(&mut self, now: Instant) -> Option<TimerEntry> {
        if self.earliest.is_none_or(|head| head > now) {
            return None;
        }
        self.harvest_due(now);
        let popped = if self.ready.peek().is_some_and(|head| head.0.deadline <= now) {
            let entry = self.ready.pop()?;
            self.len -= 1;
            Some(entry)
        } else {
            None
        };
        if popped.is_some() {
            self.refresh_earliest();
        }
        popped
    }

    /// Removes every timer targeting `target`, appending them into `out`.
    pub(super) fn drain_for_target(&mut self, target: SchedulerPid, out: &mut Vec<TimerEntry>) {
        if self.len == 0 {
            return;
        }
        let before = out.len();
        if !self.ready.is_empty() {
            let mut kept = BinaryHeap::with_capacity(self.ready.len());
            for entry in self.ready.drain() {
                if entry.0.target == target {
                    out.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            self.ready = kept;
        }
        let mut mask = self.occupied;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let bucket = &mut self.slots[idx];
            let mut i = 0;
            while i < bucket.len() {
                if bucket[i].0.target == target {
                    out.push(bucket.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            if bucket.is_empty() {
                self.occupied &= !(1u64 << idx);
            }
        }
        if !self.overflow.is_empty() {
            let mut kept = BinaryHeap::with_capacity(self.overflow.len());
            for entry in self.overflow.drain() {
                if entry.0.target == target {
                    out.push(entry);
                } else {
                    kept.push(entry);
                }
            }
            self.overflow = kept;
        }
        let removed = out.len() - before;
        if removed > 0 {
            self.len -= removed;
            self.refresh_earliest();
        }
    }

    fn harvest_due(&mut self, now: Instant) {
        let now_tick = self.tick_of(now);
        let advance = now_tick.saturating_sub(self.current_tick);
        if self.occupied != 0 {
            if advance >= WHEEL_SLOTS as u64 {
                let mut mask = self.occupied;
                while mask != 0 {
                    let idx = mask.trailing_zeros() as usize;
                    mask &= mask - 1;
                    self.harvest_slot(idx, now);
                }
            } else {
                let mut tick = self.current_tick;
                loop {
                    let idx = (tick & WHEEL_MASK) as usize;
                    if (self.occupied & (1u64 << idx)) != 0 {
                        self.harvest_slot(idx, now);
                    }
                    if tick == now_tick {
                        break;
                    }
                    tick += 1;
                }
            }
        }
        if now_tick > self.current_tick {
            self.current_tick = now_tick;
        }
        let horizon = self.current_tick.saturating_add(WHEEL_SLOTS as u64);
        while let Some(head) = self.overflow.peek() {
            let deadline = head.0.deadline;
            let tick = self.tick_of(deadline);
            if deadline <= now {
                let entry = self.overflow.pop().expect("overflow head");
                self.ready.push(entry);
            } else if tick < horizon {
                let entry = self.overflow.pop().expect("overflow head");
                let idx = (tick & WHEEL_MASK) as usize;
                self.slots[idx].push(entry);
                self.occupied |= 1u64 << idx;
            } else {
                break;
            }
        }
    }

    fn harvest_slot(&mut self, idx: usize, now: Instant) {
        let bucket = &mut self.slots[idx];
        let mut i = 0;
        while i < bucket.len() {
            if bucket[i].0.deadline <= now {
                self.ready.push(bucket.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if bucket.is_empty() {
            self.occupied &= !(1u64 << idx);
        }
    }

    fn refresh_earliest(&mut self) {
        if self.len == 0 {
            self.earliest = None;
            return;
        }
        let mut min_deadline = self.ready.peek().map(|entry| entry.0.deadline);
        if let Some(ov) = self.overflow.peek().map(|entry| entry.0.deadline) {
            min_deadline = Some(min_deadline.map_or(ov, |cur| cur.min(ov)));
        }
        let mut mask = self.occupied;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            for entry in &self.slots[idx] {
                let d = entry.0.deadline;
                min_deadline = Some(min_deadline.map_or(d, |cur| cur.min(d)));
            }
        }
        self.earliest = min_deadline;
    }

    pub(super) fn clear_into(&mut self, out: &mut Vec<TimerEntry>) {
        out.extend(self.ready.drain());
        out.extend(self.overflow.drain());
        let mut mask = self.occupied;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            out.append(&mut self.slots[idx]);
        }
        self.occupied = 0;
        self.len = 0;
        self.earliest = None;
    }
}

#[repr(align(64))]
struct TimerShard {
    wheel: Mutex<TimerWheel>,
    earliest_ns: AtomicU64,
    len: AtomicUsize,
}

/// Sharded timing wheel hub decoupled from the global `Mutex<State>`.
///
/// Timers are deterministically partitioned by `target.slot % shards.len()`,
/// preserving strict `(deadline, seq)` FIFO order per target actor while
/// keeping `send_after`, due-timer harvesting, and actor retirement off the
/// global scheduler lock.
pub(super) struct TimerHub {
    shards: Box<[TimerShard]>,
    total_len: AtomicUsize,
    next_seq: AtomicU64,
    epoch: Instant,
}

impl TimerHub {
    pub(super) fn new(shard_count: usize) -> Result<Self, String> {
        let count = shard_count.max(1);
        let mut shards = Vec::new();
        shards
            .try_reserve_exact(count)
            .map_err(|_| "scheduler timer shard allocation failed")?;
        for _ in 0..count {
            shards.push(TimerShard {
                wheel: Mutex::new(TimerWheel::new()),
                earliest_ns: AtomicU64::new(u64::MAX),
                len: AtomicUsize::new(0),
            });
        }
        Ok(Self {
            shards: shards.into_boxed_slice(),
            total_len: AtomicUsize::new(0),
            next_seq: AtomicU64::new(0),
            epoch: Instant::now(),
        })
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.total_len.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn shard_index(&self, target: SchedulerPid) -> usize {
        (target.slot as usize) % self.shards.len()
    }

    #[inline]
    fn deadline_ns(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u64::MAX as u128 - 1) as u64
    }

    #[inline]
    fn encode_earliest(&self, earliest: Option<Instant>) -> u64 {
        earliest.map_or(u64::MAX, |deadline| self.deadline_ns(deadline))
    }

    pub(super) fn try_reserve_slot(&self, max_timers: usize) -> bool {
        let mut current = self.total_len.load(Ordering::Acquire);
        loop {
            if current >= max_timers {
                return false;
            }
            match self.total_len.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    pub(super) fn release_slot(&self) {
        self.total_len.fetch_sub(1, Ordering::AcqRel);
    }

    /// Inserts an already-admitted timer (caller must have succeeded in `try_reserve_slot`).
    /// Returns `(inserted_at_global_head, global_earliest_deadline)`.
    pub(super) fn push_admitted(
        &self,
        target: SchedulerPid,
        deadline: Instant,
        envelope: Envelope,
        account: ResourceAccount,
        replies: Arc<ReplyTable>,
        node_charge: Reservation,
    ) -> (bool, Option<Instant>) {
        let prev_global = self.earliest_ns();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let shard = &self.shards[self.shard_index(target)];
        let mut wheel = shard
            .wheel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wheel.push(TimerEntry(Box::new(ScheduledTimer {
            target,
            deadline,
            seq,
            envelope: Some(envelope),
            account,
            replies,
            _node_charge: node_charge,
        })));
        shard.len.store(wheel.len(), Ordering::Release);
        let shard_earliest = self.encode_earliest(wheel.next_deadline());
        shard.earliest_ns.store(shard_earliest, Ordering::Release);
        drop(wheel);
        let next_global = self.earliest_ns();
        let inserted_at_head = self.deadline_ns(deadline) < prev_global;
        (inserted_at_head, self.decode_ns(next_global))
    }

    #[inline]
    fn earliest_ns(&self) -> u64 {
        let mut min_ns = u64::MAX;
        for shard in &self.shards {
            let ns = shard.earliest_ns.load(Ordering::Acquire);
            if ns < min_ns {
                min_ns = ns;
            }
        }
        min_ns
    }

    #[inline]
    fn decode_ns(&self, ns: u64) -> Option<Instant> {
        if ns == u64::MAX {
            None
        } else {
            self.epoch.checked_add(Duration::from_nanos(ns))
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        if self.is_empty() {
            return None;
        }
        self.decode_ns(self.earliest_ns())
    }

    pub(super) fn pop_due_into(&self, now: Instant, out: &mut Vec<TimerEntry>) {
        if self.is_empty() {
            return;
        }
        let now_ns = self.deadline_ns(now);
        for shard in &self.shards {
            if shard.earliest_ns.load(Ordering::Acquire) > now_ns {
                continue;
            }
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut popped = 0usize;
            while let Some(entry) = wheel.pop_due(now) {
                out.push(entry);
                popped += 1;
            }
            if popped > 0 {
                shard.len.store(wheel.len(), Ordering::Release);
                shard.earliest_ns.store(
                    self.encode_earliest(wheel.next_deadline()),
                    Ordering::Release,
                );
                self.total_len.fetch_sub(popped, Ordering::AcqRel);
            }
        }
    }

    pub(super) fn requeue_deferred(&self, entries: Vec<TimerEntry>) {
        for entry in entries {
            let shard = &self.shards[self.shard_index(entry.0.target)];
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            wheel.push(entry);
            shard.len.store(wheel.len(), Ordering::Release);
            shard.earliest_ns.store(
                self.encode_earliest(wheel.next_deadline()),
                Ordering::Release,
            );
            self.total_len.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) fn drain_for_target(&self, target: SchedulerPid, out: &mut Vec<TimerEntry>) {
        let shard = &self.shards[self.shard_index(target)];
        if shard.len.load(Ordering::Acquire) == 0 {
            return;
        }
        let before = out.len();
        let mut wheel = shard
            .wheel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wheel.drain_for_target(target, out);
        let removed = out.len() - before;
        if removed > 0 {
            shard.len.store(wheel.len(), Ordering::Release);
            shard.earliest_ns.store(
                self.encode_earliest(wheel.next_deadline()),
                Ordering::Release,
            );
            self.total_len.fetch_sub(removed, Ordering::AcqRel);
        }
    }

    pub(super) fn clear_all(&self) -> Vec<TimerEntry> {
        let mut out = Vec::new();
        for shard in &self.shards {
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            wheel.clear_into(&mut out);
            shard.len.store(0, Ordering::Release);
            shard.earliest_ns.store(u64::MAX, Ordering::Release);
        }
        self.total_len.store(0, Ordering::Release);
        out
    }
}
