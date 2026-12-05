use std::ops::{Deref, Index, IndexMut};

use super::*;

pub(super) struct RequestTable {
    pub(super) slots: Box<[RequestSlot]>,
    pub(super) maybe_active: Box<[u64]>,
    free_bits: Box<[u64]>,
    active_words: usize,
    free_hint: usize,
}

impl RequestTable {
    pub(super) fn new(slots: Box<[RequestSlot]>) -> Result<Self, String> {
        let words = slots.len().div_ceil(64).max(1);
        let mut maybe_active = Vec::new();
        maybe_active
            .try_reserve_exact(words)
            .map_err(|_| "request active bitmap allocation failed")?;
        maybe_active.resize(words, 0);
        let mut free_bits = Vec::new();
        free_bits
            .try_reserve_exact(words)
            .map_err(|_| "request free bitmap allocation failed")?;
        for word_index in 0..words {
            let start = word_index * 64;
            let count = slots.len().saturating_sub(start).min(64);
            let mut bits = 0u64;
            for bit in 0..count {
                let slot = &slots[start + bit];
                if slot.generation != 0 && slot.pending.is_none() {
                    bits |= 1u64 << bit;
                }
            }
            free_bits.push(bits);
        }
        Ok(Self {
            slots,
            maybe_active: maybe_active.into_boxed_slice(),
            free_bits: free_bits.into_boxed_slice(),
            active_words: 0,
            free_hint: 0,
        })
    }

    pub(super) fn clear_all(&mut self) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            slot.pending.take();
            if slot.generation != 0 {
                self.free_bits[index / 64] |= 1u64 << (index % 64);
            } else {
                self.free_bits[index / 64] &= !(1u64 << (index % 64));
            }
        }
        self.maybe_active.fill(0);
        self.active_words = 0;
        self.free_hint = 0;
    }

    #[inline]
    pub(super) fn is_empty_fast(&self) -> bool {
        self.active_words == 0
    }

    #[inline]
    pub(super) fn clear_maybe_active_bit(&mut self, index: usize) {
        let word_index = index / 64;
        let prev = self.maybe_active[word_index];
        let next = prev & !(1u64 << (index % 64));
        if prev != 0 && next == 0 {
            self.active_words = self.active_words.saturating_sub(1);
        }
        self.maybe_active[word_index] = next;
    }

    #[inline]
    fn set_maybe_active_bit(&mut self, index: usize) {
        let word_index = index / 64;
        let prev = self.maybe_active[word_index];
        let next = prev | (1u64 << (index % 64));
        if prev == 0 && next != 0 {
            self.active_words += 1;
        }
        self.maybe_active[word_index] = next;
    }

    /// O(1) amortized lookup for an available request slot with `generation != 0`
    /// and `pending.is_none()`.
    pub(super) fn find_free_slot(&self) -> Option<usize> {
        let words = self.free_bits.len();
        for offset in 0..words {
            let word_index = (self.free_hint + offset) % words;
            let mut bits = self.free_bits[word_index];
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                let index = word_index * 64 + bit;
                if index < self.slots.len()
                    && self.slots[index].generation != 0
                    && self.slots[index].pending.is_none()
                {
                    return Some(index);
                }
                bits &= bits - 1;
            }
        }
        None
    }

    #[inline]
    pub(super) fn mark_occupied(&mut self, index: usize) {
        let word_index = index / 64;
        self.free_bits[word_index] &= !(1u64 << (index % 64));
        self.free_hint = word_index;
        self.set_maybe_active_bit(index);
    }

    pub(super) fn get_active_mut(&mut self, index: usize) -> Option<&mut RequestSlot> {
        if index >= self.slots.len() {
            return None;
        }
        self.set_maybe_active_bit(index);
        self.slots.get_mut(index)
    }

    pub(super) fn retire_index(&mut self, index: usize) {
        retire_request(&mut self.slots[index]);
        if self.slots[index].pending.is_none() {
            self.clear_maybe_active_bit(index);
            if self.slots[index].generation != 0 {
                let word_index = index / 64;
                self.free_bits[word_index] |= 1u64 << (index % 64);
                if word_index < self.free_hint {
                    self.free_hint = word_index;
                }
            } else {
                self.free_bits[index / 64] &= !(1u64 << (index % 64));
            }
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
        self.set_maybe_active_bit(index);
        self.free_bits[index / 64] &= !(1u64 << (index % 64));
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
