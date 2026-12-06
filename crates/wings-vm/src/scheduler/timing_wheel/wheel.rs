use std::collections::HashMap;
use std::time::Instant;

use super::super::{SchedulerPid, TimerEntry};

const WHEEL_SLOTS: usize = 64;
const WHEEL_MASK: u64 = (WHEEL_SLOTS - 1) as u64;
const NO_TIMER: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeapKind {
    Overflow,
    Ready,
}

#[derive(Clone, Copy, Debug)]
enum TimerLoc {
    Bucket { slot: u8, pos: u32 },
    Overflow { pos: u32 },
    Ready { pos: u32 },
}

struct TimerNode {
    entry: TimerEntry,
    loc: TimerLoc,
    prev_target: u32,
    next_target: u32,
}

enum ArenaSlot {
    Vacant { next_free: u32 },
    Occupied(TimerNode),
}

#[inline]
fn node_ref(nodes: &[ArenaSlot], id: u32) -> &TimerNode {
    match &nodes[id as usize] {
        ArenaSlot::Occupied(node) => node,
        ArenaSlot::Vacant { .. } => unreachable!("vacant timer arena node"),
    }
}

#[inline]
fn node_mut(nodes: &mut [ArenaSlot], id: u32) -> &mut TimerNode {
    match &mut nodes[id as usize] {
        ArenaSlot::Occupied(node) => node,
        ArenaSlot::Vacant { .. } => unreachable!("vacant timer arena node"),
    }
}

#[inline]
fn timer_less(nodes: &[ArenaSlot], a: u32, b: u32) -> bool {
    let ta = &node_ref(nodes, a).entry.0;
    let tb = &node_ref(nodes, b).entry.0;
    (ta.deadline, ta.seq) < (tb.deadline, tb.seq)
}

#[derive(Default)]
struct IndexedMinHeap {
    items: Vec<u32>,
}

impl IndexedMinHeap {
    #[inline]
    fn peek(&self) -> Option<u32> {
        self.items.first().copied()
    }

    #[inline]
    fn set_pos(nodes: &mut [ArenaSlot], id: u32, kind: HeapKind, pos: usize) {
        node_mut(nodes, id).loc = match kind {
            HeapKind::Overflow => TimerLoc::Overflow { pos: pos as u32 },
            HeapKind::Ready => TimerLoc::Ready { pos: pos as u32 },
        };
    }

    fn push(&mut self, nodes: &mut [ArenaSlot], id: u32, kind: HeapKind) {
        let pos = self.items.len();
        self.items.push(id);
        Self::set_pos(nodes, id, kind, pos);
        self.sift_up(nodes, pos, kind);
    }

    fn pop(&mut self, nodes: &mut [ArenaSlot], kind: HeapKind) -> Option<u32> {
        if self.items.is_empty() {
            return None;
        }
        let min_id = self.remove_at(nodes, 0, kind);
        Some(min_id)
    }

    fn remove_at(&mut self, nodes: &mut [ArenaSlot], pos: usize, kind: HeapKind) -> u32 {
        let last = self.items.len() - 1;
        if pos == last {
            return self.items.pop().expect("non-empty indexed heap");
        }
        self.items.swap(pos, last);
        let removed = self.items.pop().expect("non-empty indexed heap");
        let moved = self.items[pos];
        Self::set_pos(nodes, moved, kind, pos);
        if !self.sift_up(nodes, pos, kind) {
            self.sift_down(nodes, pos, kind);
        }
        removed
    }

    fn sift_up(&mut self, nodes: &mut [ArenaSlot], mut pos: usize, kind: HeapKind) -> bool {
        let start = pos;
        while pos > 0 {
            let parent = (pos - 1) >> 1;
            if timer_less(nodes, self.items[pos], self.items[parent]) {
                self.items.swap(pos, parent);
                Self::set_pos(nodes, self.items[pos], kind, pos);
                Self::set_pos(nodes, self.items[parent], kind, parent);
                pos = parent;
            } else {
                break;
            }
        }
        pos != start
    }

    fn sift_down(&mut self, nodes: &mut [ArenaSlot], mut pos: usize, kind: HeapKind) {
        let len = self.items.len();
        loop {
            let left = (pos << 1) + 1;
            if left >= len {
                break;
            }
            let right = left + 1;
            let smallest = if right < len && timer_less(nodes, self.items[right], self.items[left])
            {
                right
            } else {
                left
            };
            if timer_less(nodes, self.items[smallest], self.items[pos]) {
                self.items.swap(pos, smallest);
                Self::set_pos(nodes, self.items[pos], kind, pos);
                Self::set_pos(nodes, self.items[smallest], kind, smallest);
                pos = smallest;
            } else {
                break;
            }
        }
    }
}

/// Hashed 64-slot (1 ms/tick) timing wheel backed by an indexed arena and
/// per-target doubly-linked lists so actor cancellation runs in `O(k log M)`
/// without rebuilding heaps or scanning unrelated wheel buckets.
pub(in crate::scheduler) struct TimerWheel {
    epoch: Instant,
    current_tick: u64,
    occupied: u64,
    nodes: Vec<ArenaSlot>,
    free_head: u32,
    target_heads: HashMap<(u32, u32), u32>,
    slots: [Vec<u32>; WHEEL_SLOTS],
    overflow: IndexedMinHeap,
    ready: IndexedMinHeap,
    len: usize,
    earliest: Option<Instant>,
}

impl Default for TimerWheel {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerWheel {
    pub(in crate::scheduler) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            current_tick: 0,
            occupied: 0,
            nodes: Vec::new(),
            free_head: NO_TIMER,
            target_heads: HashMap::new(),
            slots: std::array::from_fn(|_| Vec::new()),
            overflow: IndexedMinHeap::default(),
            ready: IndexedMinHeap::default(),
            len: 0,
            earliest: None,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(in crate::scheduler) fn next_deadline(&self) -> Option<Instant> {
        self.earliest
    }

    #[inline]
    fn tick_of(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_millis()
            .min(u64::MAX as u128) as u64
    }

    fn alloc_node(&mut self, entry: TimerEntry, loc: TimerLoc) -> u32 {
        let target = entry.0.target;
        let key = (target.slot, target.generation);
        let old_head = self.target_heads.get(&key).copied().unwrap_or(NO_TIMER);
        let node = TimerNode {
            entry,
            loc,
            prev_target: NO_TIMER,
            next_target: old_head,
        };
        let id = if self.free_head != NO_TIMER {
            let id = self.free_head;
            match &self.nodes[id as usize] {
                ArenaSlot::Vacant { next_free } => self.free_head = *next_free,
                ArenaSlot::Occupied(_) => unreachable!("corrupt timer arena free list"),
            }
            self.nodes[id as usize] = ArenaSlot::Occupied(node);
            id
        } else {
            let id = self.nodes.len() as u32;
            self.nodes.push(ArenaSlot::Occupied(node));
            id
        };
        if old_head != NO_TIMER {
            node_mut(&mut self.nodes, old_head).prev_target = id;
        }
        self.target_heads.insert(key, id);
        id
    }

    fn unlink_target(&mut self, id: u32) {
        let target = node_ref(&self.nodes, id).entry.0.target;
        let key = (target.slot, target.generation);
        let prev = node_ref(&self.nodes, id).prev_target;
        let next = node_ref(&self.nodes, id).next_target;
        if prev != NO_TIMER {
            node_mut(&mut self.nodes, prev).next_target = next;
        } else if next != NO_TIMER {
            self.target_heads.insert(key, next);
        } else {
            self.target_heads.remove(&key);
        }
        if next != NO_TIMER {
            node_mut(&mut self.nodes, next).prev_target = prev;
        }
    }

    fn free_node(&mut self, id: u32) -> TimerEntry {
        let slot = std::mem::replace(
            &mut self.nodes[id as usize],
            ArenaSlot::Vacant {
                next_free: self.free_head,
            },
        );
        self.free_head = id;
        match slot {
            ArenaSlot::Occupied(node) => node.entry,
            ArenaSlot::Vacant { .. } => unreachable!("double-freed timer node"),
        }
    }

    fn remove_from_bucket(&mut self, slot: usize, pos: usize) {
        let bucket = &mut self.slots[slot];
        bucket.swap_remove(pos);
        if let Some(&moved_id) = bucket.get(pos) {
            node_mut(&mut self.nodes, moved_id).loc = TimerLoc::Bucket {
                slot: slot as u8,
                pos: pos as u32,
            };
        }
        if bucket.is_empty() {
            self.occupied &= !(1u64 << slot);
        }
    }

    pub(in crate::scheduler) fn push(&mut self, entry: TimerEntry) {
        let deadline = entry.0.deadline;
        if self.earliest.is_none_or(|head| deadline < head) {
            self.earliest = Some(deadline);
        }
        let tick = self.tick_of(deadline);
        if tick < self.current_tick {
            let id = self.alloc_node(entry, TimerLoc::Ready { pos: 0 });
            self.ready.push(&mut self.nodes, id, HeapKind::Ready);
        } else if tick < self.current_tick.saturating_add(WHEEL_SLOTS as u64) {
            let idx = (tick & WHEEL_MASK) as usize;
            let pos = self.slots[idx].len() as u32;
            let id = self.alloc_node(
                entry,
                TimerLoc::Bucket {
                    slot: idx as u8,
                    pos,
                },
            );
            self.slots[idx].push(id);
            self.occupied |= 1u64 << idx;
        } else {
            let id = self.alloc_node(entry, TimerLoc::Overflow { pos: 0 });
            self.overflow.push(&mut self.nodes, id, HeapKind::Overflow);
        }
        self.len += 1;
    }

    /// Pops every timer whose deadline is `<= now` in `(deadline, seq)` order
    /// and refreshes `earliest` once at the end of the batch.
    pub(in crate::scheduler) fn pop_due_into(
        &mut self,
        now: Instant,
        out: &mut Vec<TimerEntry>,
    ) -> usize {
        if self.earliest.is_none_or(|head| head > now) {
            return 0;
        }
        self.harvest_due(now);
        let mut popped = 0usize;
        while self
            .ready
            .peek()
            .is_some_and(|id| node_ref(&self.nodes, id).entry.0.deadline <= now)
        {
            let Some(id) = self.ready.pop(&mut self.nodes, HeapKind::Ready) else {
                break;
            };
            self.unlink_target(id);
            let entry = self.free_node(id);
            self.len -= 1;
            out.push(entry);
            popped += 1;
        }
        if popped > 0 {
            self.refresh_earliest();
        }
        popped
    }

    /// Pops the earliest `(deadline, seq)` timer whose deadline is `<= now`.
    #[allow(dead_code)]
    pub(in crate::scheduler) fn pop_due(&mut self, now: Instant) -> Option<TimerEntry> {
        if self.earliest.is_none_or(|head| head > now) {
            return None;
        }
        self.harvest_due(now);
        let head_due = self
            .ready
            .peek()
            .is_some_and(|id| node_ref(&self.nodes, id).entry.0.deadline <= now);
        if !head_due {
            return None;
        }
        let id = self.ready.pop(&mut self.nodes, HeapKind::Ready)?;
        self.unlink_target(id);
        let entry = self.free_node(id);
        self.len -= 1;
        self.refresh_earliest();
        Some(entry)
    }

    /// Removes every timer targeting `target` in `O(k log M)` time.
    pub(in crate::scheduler) fn drain_for_target(
        &mut self,
        target: SchedulerPid,
        out: &mut Vec<TimerEntry>,
    ) {
        if self.len == 0 {
            return;
        }
        let key = (target.slot, target.generation);
        let Some(mut cur) = self.target_heads.remove(&key) else {
            return;
        };
        let mut need_refresh = false;
        while cur != NO_TIMER {
            let id = cur;
            cur = node_ref(&self.nodes, id).next_target;
            let loc = node_ref(&self.nodes, id).loc;
            let deadline = node_ref(&self.nodes, id).entry.0.deadline;
            if self.earliest == Some(deadline) {
                need_refresh = true;
            }
            match loc {
                TimerLoc::Bucket { slot, pos } => {
                    self.remove_from_bucket(slot as usize, pos as usize);
                }
                TimerLoc::Overflow { pos } => {
                    self.overflow
                        .remove_at(&mut self.nodes, pos as usize, HeapKind::Overflow);
                }
                TimerLoc::Ready { pos } => {
                    self.ready
                        .remove_at(&mut self.nodes, pos as usize, HeapKind::Ready);
                }
            }
            out.push(self.free_node(id));
            self.len -= 1;
        }
        if self.len == 0 {
            self.earliest = None;
        } else if need_refresh {
            self.refresh_earliest();
        }
    }

    fn harvest_due(&mut self, now: Instant) {
        let now_tick = self.tick_of(now);
        if now_tick < self.current_tick {
            return;
        }
        let advance = now_tick - self.current_tick;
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
        while let Some(head_id) = self.overflow.peek() {
            let deadline = node_ref(&self.nodes, head_id).entry.0.deadline;
            let tick = self.tick_of(deadline);
            if deadline <= now {
                let id = self
                    .overflow
                    .pop(&mut self.nodes, HeapKind::Overflow)
                    .expect("overflow head");
                self.ready.push(&mut self.nodes, id, HeapKind::Ready);
            } else if tick < horizon {
                let id = self
                    .overflow
                    .pop(&mut self.nodes, HeapKind::Overflow)
                    .expect("overflow head");
                let idx = (tick & WHEEL_MASK) as usize;
                let pos = self.slots[idx].len() as u32;
                node_mut(&mut self.nodes, id).loc = TimerLoc::Bucket {
                    slot: idx as u8,
                    pos,
                };
                self.slots[idx].push(id);
                self.occupied |= 1u64 << idx;
            } else {
                break;
            }
        }
    }

    fn harvest_slot(&mut self, idx: usize, now: Instant) {
        let mut i = 0;
        while i < self.slots[idx].len() {
            let id = self.slots[idx][i];
            if node_ref(&self.nodes, id).entry.0.deadline <= now {
                self.slots[idx].swap_remove(i);
                if let Some(&moved_id) = self.slots[idx].get(i) {
                    node_mut(&mut self.nodes, moved_id).loc = TimerLoc::Bucket {
                        slot: idx as u8,
                        pos: i as u32,
                    };
                }
                self.ready.push(&mut self.nodes, id, HeapKind::Ready);
            } else {
                i += 1;
            }
        }
        if self.slots[idx].is_empty() {
            self.occupied &= !(1u64 << idx);
        }
    }

    fn refresh_earliest(&mut self) {
        if self.len == 0 {
            self.earliest = None;
            return;
        }
        let mut min_deadline = self
            .ready
            .peek()
            .map(|id| node_ref(&self.nodes, id).entry.0.deadline);
        if let Some(ov) = self
            .overflow
            .peek()
            .map(|id| node_ref(&self.nodes, id).entry.0.deadline)
        {
            min_deadline = Some(min_deadline.map_or(ov, |cur| cur.min(ov)));
        }
        if self.occupied != 0 {
            // Wheel slots are partitioned by 1ms ticks starting at
            // `current_tick`, so the first occupied slot clockwise from
            // `current_tick` strictly precedes every later occupied slot.
            let base = (self.current_tick as usize) & (WHEEL_SLOTS - 1);
            let offset = self.occupied.rotate_right(base as u32).trailing_zeros() as usize;
            let idx = (base + offset) & (WHEEL_SLOTS - 1);
            for &id in &self.slots[idx] {
                let d = node_ref(&self.nodes, id).entry.0.deadline;
                min_deadline = Some(min_deadline.map_or(d, |cur| cur.min(d)));
            }
        }
        self.earliest = min_deadline;
    }

    pub(in crate::scheduler) fn clear_into(&mut self, out: &mut Vec<TimerEntry>) {
        self.ready.items.clear();
        self.overflow.items.clear();
        let mut mask = self.occupied;
        while mask != 0 {
            let idx = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            self.slots[idx].clear();
        }
        self.target_heads.clear();
        for item in self.nodes.drain(..) {
            if let ArenaSlot::Occupied(node) = item {
                out.push(node.entry);
            }
        }
        self.free_head = NO_TIMER;
        self.occupied = 0;
        self.len = 0;
        self.earliest = None;
    }
}
