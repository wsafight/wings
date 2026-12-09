use super::ready::WakeSignal;
use super::*;

pub(super) const NO_MONITOR: u32 = u32::MAX;

pub(super) struct MonitorEntry {
    pub(super) owner: SchedulerPid,
    pub(super) target_capability: i64,
    pub(super) handler_index: usize,
    pub(super) fast_eligible: bool,
    pub(super) max_steps: u64,
    pub(super) reason: Option<i64>,
    pub(super) envelope_charge: crate::resources::EnvelopeCharge,
    pub(super) _node_charge: Reservation,
    pub(super) next: Option<Box<MonitorEntry>>,
}

pub(super) fn clear_monitors(head: &mut Option<Box<MonitorEntry>>) {
    while let Some(mut node) = head.take() {
        *head = node.next.take();
    }
}

enum ArenaSlot {
    Vacant { next_free: u32 },
    Occupied(MonitorNode),
}

struct MonitorNode {
    entry: Box<MonitorEntry>,
    target_slot: u32,
    prev_link: u32,
    next_link: u32,
    prev_owned: u32,
    next_owned: u32,
}

/// Doubly-indexed monitor arena keeping actor retirement strictly
/// `O(watchers_of_pid + owned_by_pid)` instead of scanning `slots` or
/// `pending_monitors`.
pub(super) struct MonitorArena {
    nodes: Vec<ArenaSlot>,
    free_head: u32,
    pending_head: u32,
    pending_tail: u32,
    pending_len: usize,
    count: usize,
}

impl Default for MonitorArena {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorArena {
    pub(super) const fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free_head: NO_MONITOR,
            pending_head: NO_MONITOR,
            pending_tail: NO_MONITOR,
            pending_len: 0,
            count: 0,
        }
    }

    #[inline]
    pub(super) fn count(&self) -> usize {
        self.count
    }

    #[inline]
    pub(super) fn has_pending(&self) -> bool {
        self.pending_head != NO_MONITOR
    }

    pub(super) fn pending_count(&self) -> usize {
        self.pending_len
    }

    fn alloc_node(&mut self, node: MonitorNode) -> u32 {
        self.count += 1;
        if self.free_head != NO_MONITOR {
            let idx = self.free_head;
            match &self.nodes[idx as usize] {
                ArenaSlot::Vacant { next_free } => self.free_head = *next_free,
                ArenaSlot::Occupied(_) => unreachable!("corrupt monitor free list"),
            }
            self.nodes[idx as usize] = ArenaSlot::Occupied(node);
            idx
        } else {
            let idx = self.nodes.len() as u32;
            self.nodes.push(ArenaSlot::Occupied(node));
            idx
        }
    }

    fn take_node(&mut self, idx: u32) -> MonitorNode {
        self.count -= 1;
        let slot = std::mem::replace(
            &mut self.nodes[idx as usize],
            ArenaSlot::Vacant {
                next_free: self.free_head,
            },
        );
        self.free_head = idx;
        match slot {
            ArenaSlot::Occupied(node) => node,
            ArenaSlot::Vacant { .. } => unreachable!("double-freed monitor node"),
        }
    }

    #[inline]
    fn node(&self, idx: u32) -> &MonitorNode {
        match &self.nodes[idx as usize] {
            ArenaSlot::Occupied(node) => node,
            ArenaSlot::Vacant { .. } => unreachable!("vacant monitor node"),
        }
    }

    #[inline]
    fn node_mut(&mut self, idx: u32) -> &mut MonitorNode {
        match &mut self.nodes[idx as usize] {
            ArenaSlot::Occupied(node) => node,
            ArenaSlot::Vacant { .. } => unreachable!("vacant monitor node"),
        }
    }

    fn link_owned(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        owner_slot: usize,
        idx: u32,
    ) {
        let old_head = slots[owner_slot].owned_monitors_head;
        self.node_mut(idx).prev_owned = NO_MONITOR;
        self.node_mut(idx).next_owned = old_head;
        if old_head != NO_MONITOR {
            self.node_mut(old_head).prev_owned = idx;
        }
        slots[owner_slot].owned_monitors_head = idx;
    }

    fn unlink_owned(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        owner_slot: usize,
        idx: u32,
    ) {
        let prev = self.node(idx).prev_owned;
        let next = self.node(idx).next_owned;
        if prev != NO_MONITOR {
            self.node_mut(prev).next_owned = next;
        } else if slots[owner_slot].owned_monitors_head == idx {
            slots[owner_slot].owned_monitors_head = next;
        }
        if next != NO_MONITOR {
            self.node_mut(next).prev_owned = prev;
        }
        self.node_mut(idx).prev_owned = NO_MONITOR;
        self.node_mut(idx).next_owned = NO_MONITOR;
    }

    fn link_watcher(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        target_slot: usize,
        idx: u32,
    ) {
        let old_head = slots[target_slot].watchers_head;
        self.node_mut(idx).target_slot = target_slot as u32;
        self.node_mut(idx).prev_link = NO_MONITOR;
        self.node_mut(idx).next_link = old_head;
        if old_head != NO_MONITOR {
            self.node_mut(old_head).prev_link = idx;
        }
        slots[target_slot].watchers_head = idx;
    }

    fn unlink_watcher(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        target_slot: usize,
        idx: u32,
    ) {
        let prev = self.node(idx).prev_link;
        let next = self.node(idx).next_link;
        if prev != NO_MONITOR {
            self.node_mut(prev).next_link = next;
        } else if slots[target_slot].watchers_head == idx {
            slots[target_slot].watchers_head = next;
        }
        if next != NO_MONITOR {
            self.node_mut(next).prev_link = prev;
        }
        self.node_mut(idx).prev_link = NO_MONITOR;
        self.node_mut(idx).next_link = NO_MONITOR;
        self.node_mut(idx).target_slot = NO_MONITOR;
    }

    fn push_pending_back(&mut self, idx: u32) {
        let tail = self.pending_tail;
        self.node_mut(idx).target_slot = NO_MONITOR;
        self.node_mut(idx).prev_link = tail;
        self.node_mut(idx).next_link = NO_MONITOR;
        if tail != NO_MONITOR {
            self.node_mut(tail).next_link = idx;
        } else {
            self.pending_head = idx;
        }
        self.pending_tail = idx;
        self.pending_len += 1;
    }

    fn unlink_pending(&mut self, idx: u32) {
        let prev = self.node(idx).prev_link;
        let next = self.node(idx).next_link;
        if prev != NO_MONITOR {
            self.node_mut(prev).next_link = next;
        } else {
            self.pending_head = next;
        }
        if next != NO_MONITOR {
            self.node_mut(next).prev_link = prev;
        } else {
            self.pending_tail = prev;
        }
        self.node_mut(idx).prev_link = NO_MONITOR;
        self.node_mut(idx).next_link = NO_MONITOR;
        self.pending_len -= 1;
    }

    pub(super) fn insert(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        entry: Box<MonitorEntry>,
        live_target: Option<SchedulerPid>,
    ) {
        let owner_slot = entry.owner.slot as usize;
        let idx = self.alloc_node(MonitorNode {
            entry,
            target_slot: NO_MONITOR,
            prev_link: NO_MONITOR,
            next_link: NO_MONITOR,
            prev_owned: NO_MONITOR,
            next_owned: NO_MONITOR,
        });
        self.link_owned(slots, owner_slot, idx);
        if let Some(target_pid) = live_target {
            self.link_watcher(slots, target_pid.slot as usize, idx);
        } else {
            self.push_pending_back(idx);
        }
    }

    /// Triggers watchers of `pid` and cancels all monitors owned by `pid` in
    /// strict `O(watchers + owned)` time without scanning `slots`.
    pub(super) fn on_actor_retire(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
        pid: SchedulerPid,
        exit_reason: i64,
    ) -> Option<Box<MonitorEntry>> {
        let mut retired_head: Option<Box<MonitorEntry>> = None;
        let slot_idx = pid.slot as usize;

        // 1. Trigger or retire watchers attached to `pid`.
        let mut watcher_cur = slots[slot_idx].watchers_head;
        slots[slot_idx].watchers_head = NO_MONITOR;
        while watcher_cur != NO_MONITOR {
            let idx = watcher_cur;
            watcher_cur = self.node(idx).next_link;
            self.node_mut(idx).prev_link = NO_MONITOR;
            self.node_mut(idx).next_link = NO_MONITOR;
            self.node_mut(idx).target_slot = NO_MONITOR;

            if self.node(idx).entry.owner == pid {
                self.unlink_owned(slots, slot_idx, idx);
                let mut removed = self.take_node(idx).entry;
                removed.next = retired_head;
                retired_head = Some(removed);
            } else {
                self.node_mut(idx).entry.reason = Some(exit_reason);
                self.push_pending_back(idx);
            }
        }

        // 2. Cancel every monitor owned by `pid` (whether attached to another
        // live target or already sitting in `pending_head`).
        let mut owned_cur = slots[slot_idx].owned_monitors_head;
        slots[slot_idx].owned_monitors_head = NO_MONITOR;
        while owned_cur != NO_MONITOR {
            let idx = owned_cur;
            owned_cur = self.node(idx).next_owned;
            self.node_mut(idx).prev_owned = NO_MONITOR;
            self.node_mut(idx).next_owned = NO_MONITOR;

            let target_slot = self.node(idx).target_slot;
            if target_slot != NO_MONITOR {
                self.unlink_watcher(slots, target_slot as usize, idx);
            } else {
                self.unlink_pending(idx);
            }
            let mut removed = self.take_node(idx).entry;
            removed.next = retired_head;
            retired_head = Some(removed);
        }

        retired_head
    }

    pub(super) fn drain_all(
        &mut self,
        slots: &mut super::lazy_table::LazyTable<Slot>,
    ) -> Option<Box<MonitorEntry>> {
        slots.for_each_mut(|_, slot| {
            slot.watchers_head = NO_MONITOR;
            slot.owned_monitors_head = NO_MONITOR;
        });
        let mut head: Option<Box<MonitorEntry>> = None;
        for item in self.nodes.drain(..) {
            if let ArenaSlot::Occupied(mut node) = item {
                node.entry.next = head;
                head = Some(node.entry);
            }
        }
        self.free_head = NO_MONITOR;
        self.pending_head = NO_MONITOR;
        self.pending_tail = NO_MONITOR;
        self.pending_len = 0;
        self.count = 0;
        head
    }
}

impl State {
    pub(super) fn deliver_pending_monitors(&mut self, identity: u64) -> WakeSignal {
        let mut wake = WakeSignal::NONE;
        let mut remaining = self.monitors.pending_len;
        let mut cur = self.monitors.pending_head;
        while cur != NO_MONITOR && remaining > 0 {
            remaining -= 1;
            let idx = cur;
            cur = self.monitors.node(idx).next_link;
            let Some(reason) = self.monitors.node(idx).entry.reason else {
                continue;
            };
            let owner = self.monitors.node(idx).entry.owner;
            let can_deliver = match self.actor(identity, owner) {
                Ok(actor) => !actor.stopping && actor.mailbox.count() < actor.mailbox.capacity(),
                Err(_) => {
                    self.monitors.unlink_pending(idx);
                    if (owner.slot as usize) < self.slots.len() {
                        self.monitors
                            .unlink_owned(&mut self.slots, owner.slot as usize, idx);
                    }
                    drop(self.monitors.take_node(idx).entry);
                    continue;
                }
            };
            if !can_deliver {
                continue;
            }
            self.monitors.unlink_pending(idx);
            self.monitors
                .unlink_owned(&mut self.slots, owner.slot as usize, idx);
            let mut entry = self.monitors.take_node(idx).entry;
            let (charge_bytes, charge_msg, charge_gated) = entry.envelope_charge.into_raw();
            let message = Envelope::from_parts(
                entry.handler_index as u16,
                entry.fast_eligible,
                &[entry.target_capability, reason],
                entry.max_steps,
                None,
                Reply::NONE,
                charge_bytes,
                charge_msg,
                charge_gated,
            )
            .expect("monitor inline envelope");
            let owner_actor = self.actor_mut(identity, owner).expect("monitor owner");
            match owner_actor.mailbox.push_admitted(message) {
                None => {
                    wake = wake.combine(self.enqueue(owner));
                }
                Some(mut message) => {
                    entry.envelope_charge = message.take_charge_handle(owner_actor.account());
                    self.monitors.insert(&mut self.slots, entry, None);
                }
            }
        }
        wake
    }
}
