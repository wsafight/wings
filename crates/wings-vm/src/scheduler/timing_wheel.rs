use std::collections::BinaryHeap;
use std::time::Instant;

use super::{SchedulerPid, TimerEntry};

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
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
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
}
