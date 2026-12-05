use std::ops::{Deref, Index, IndexMut};

use super::*;

pub(super) struct RequestTable {
    pub(super) slots: Box<[RequestSlot]>,
    pub(super) maybe_active: [u64; 4],
}

impl RequestTable {
    pub(super) fn new(slots: Box<[RequestSlot]>) -> Self {
        Self {
            slots,
            maybe_active: [0; 4],
        }
    }

    pub(super) fn clear_all(&mut self) {
        for slot in &mut self.slots {
            slot.pending.take();
        }
        self.maybe_active = [0; 4];
    }

    pub(super) fn is_empty_fast(&self) -> bool {
        self.maybe_active == [0; 4]
    }

    pub(super) fn get_active_mut(&mut self, index: usize) -> Option<&mut RequestSlot> {
        let slot = self.slots.get_mut(index)?;
        self.maybe_active[index / 64] |= 1u64 << (index % 64);
        Some(slot)
    }

    pub(super) fn retire_index(&mut self, index: usize) {
        retire_request(&mut self.slots[index]);
        if self.slots[index].pending.is_none() {
            self.maybe_active[index / 64] &= !(1u64 << (index % 64));
        }
    }
}

impl Deref for RequestTable {
    type Target = [RequestSlot];

    fn deref(&self) -> &Self::Target {
        &self.slots
    }
}

impl Index<usize> for RequestTable {
    type Output = RequestSlot;

    fn index(&self, index: usize) -> &Self::Output {
        &self.slots[index]
    }
}

impl IndexMut<usize> for RequestTable {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.maybe_active[index / 64] |= 1u64 << (index % 64);
        &mut self.slots[index]
    }
}

pub(super) fn retire_request(slot: &mut RequestSlot) {
    if slot
        .pending
        .as_ref()
        .is_some_and(|pending| !pending.publisher && pending.completion.is_none())
    {
        slot.pending.take();
        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
    }
}
