use std::alloc::{Layout, alloc};

use super::{
    ByteBuffer, ByteStorage, HeapRef, INLINE_RECORD_FIELDS, MAX_BYTES, MAX_FIELDS, RecordHeap,
    STRING_LAYOUT, Slot, StoredBuffer, advance_generation, allocate_array,
};
use crate::{Reservation, ResourceAccount, Resources};

pub(super) const OVERFLOW_FIELD_COUNT: usize = MAX_FIELDS - INLINE_RECORD_FIELDS;
pub(super) const OVERFLOW_FIELD_BYTES: u64 =
    std::mem::size_of::<[u64; OVERFLOW_FIELD_COUNT]>() as u64;

const EXTRA_KIND_NONE: u32 = 0;
const EXTRA_KIND_OVERFLOW: u32 = 1;
const EXTRA_KIND_BUFFER: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SlotExtraHandle {
    kind: u32,
    index: u32,
}

impl SlotExtraHandle {
    pub(super) const NONE: Self = Self {
        kind: EXTRA_KIND_NONE,
        index: 0,
    };

    #[inline]
    pub(super) const fn overflow(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_OVERFLOW,
            index,
        }
    }

    #[inline]
    pub(super) const fn buffer(index: u32) -> Self {
        Self {
            kind: EXTRA_KIND_BUFFER,
            index,
        }
    }

    #[inline]
    pub(super) const fn is_none(self) -> bool {
        self.kind == EXTRA_KIND_NONE
    }

    #[inline]
    pub(super) const fn overflow_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_OVERFLOW {
            Some(self.index)
        } else {
            None
        }
    }

    #[inline]
    pub(super) const fn buffer_index(self) -> Option<u32> {
        if self.kind == EXTRA_KIND_BUFFER {
            Some(self.index)
        } else {
            None
        }
    }
}

pub(super) fn try_box<T>(value: T) -> Result<Box<T>, &'static str> {
    const {
        assert!(std::mem::size_of::<T>() > 0);
    }
    let pointer = unsafe { alloc(Layout::new::<T>()) }.cast::<T>();
    if pointer.is_null() {
        return Err("heap side storage allocation failed");
    }
    unsafe {
        pointer.write(value);
        Ok(Box::from_raw(pointer))
    }
}

pub(super) struct OverflowPool {
    entries: Box<[[u64; OVERFLOW_FIELD_COUNT]]>,
    used: usize,
    free: Vec<u32>,
    charge: Reservation,
}

impl OverflowPool {
    pub(super) fn new_with_first(account: &ResourceAccount) -> Result<(Box<Self>, u32), String> {
        let charge = account.reserve(Resources {
            bytes: OVERFLOW_FIELD_BYTES,
            ..Resources::default()
        })?;
        let entries = allocate_array(1, [0u64; OVERFLOW_FIELD_COUNT])?;
        let pool = try_box(Self {
            entries,
            used: 1,
            free: Vec::new(),
            charge,
        })?;
        Ok((pool, 0))
    }

    #[inline]
    pub(super) fn charged_bytes(&self) -> u64 {
        self.charge.amount().bytes
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        self.used - self.free.len()
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        self.entries.len() > self.live_count()
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> &[u64; OVERFLOW_FIELD_COUNT] {
        &self.entries[index as usize]
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> &mut [u64; OVERFLOW_FIELD_COUNT] {
        &mut self.entries[index as usize]
    }

    #[inline]
    pub(super) fn free_entry(&mut self, index: u32) {
        self.free.push(index);
    }

    pub(super) fn allocate(
        &mut self,
        account: &ResourceAccount,
        max_capacity: usize,
    ) -> Result<u32, String> {
        if let Some(index) = self.free.pop() {
            return Ok(index);
        }
        if self.used < self.entries.len() {
            let index = self.used as u32;
            self.used += 1;
            return Ok(index);
        }
        let old_cap = self.entries.len();
        let desired_cap = if old_cap == 0 {
            1
        } else if old_cap == 1 {
            2.min(max_capacity)
        } else {
            old_cap.saturating_mul(2).min(max_capacity)
        };
        if desired_cap <= old_cap {
            return Err(crate::VmError::HeapCapacityExhausted.into());
        }
        let desired_delta = (desired_cap - old_cap) as u64 * OVERFLOW_FIELD_BYTES;
        let (target_cap, delta_charge) = match account.reserve(Resources {
            bytes: desired_delta,
            ..Resources::default()
        }) {
            Ok(charge) => (desired_cap, charge),
            Err(_) if desired_cap > old_cap + 1 => {
                let charge = account.reserve(Resources {
                    bytes: OVERFLOW_FIELD_BYTES,
                    ..Resources::default()
                })?;
                (old_cap + 1, charge)
            }
            Err(error) => return Err(error),
        };
        let mut new_entries = allocate_array(target_cap, [0u64; OVERFLOW_FIELD_COUNT])?;
        new_entries[..old_cap].copy_from_slice(&self.entries);
        self.entries = new_entries;
        self.charge.merge(delta_charge);
        let index = self.used as u32;
        self.used += 1;
        Ok(index)
    }

    /// Compacts live overflow entries into at most `live + max_spare` slots.
    /// Returns `true` when `live == 0 && max_spare == 0` and the caller should drop the pool.
    pub(super) fn compact(&mut self, slots: &mut [Slot], max_spare: usize) -> bool {
        let live = self.live_count();
        let target_cap = live.saturating_add(max_spare).min(self.entries.len());
        if target_cap == 0 {
            return true;
        }
        if target_cap >= self.entries.len() {
            return false;
        }
        let Ok(mut new_entries) = allocate_array(target_cap, [0u64; OVERFLOW_FIELD_COUNT]) else {
            return false;
        };
        let mut next_idx = 0u32;
        for slot in slots.iter_mut() {
            if slot.occupied {
                if let Some(old_idx) = slot.extra.overflow_index() {
                    new_entries[next_idx as usize] = self.entries[old_idx as usize];
                    slot.extra = SlotExtraHandle::overflow(next_idx);
                    next_idx += 1;
                }
            }
        }
        debug_assert_eq!(next_idx as usize, live);
        self.entries = new_entries;
        self.used = live;
        self.free.clear();
        self.free.shrink_to_fit();
        self.charge
            .shrink_bytes(target_cap as u64 * OVERFLOW_FIELD_BYTES);
        false
    }
}

pub(super) enum BufferStorage {
    Empty,
    /// Inline single-buffer fast path (index 0): avoids both `Box<BufferPool>`
    /// and its `Vec` backing allocation for single-buffer actors.
    One(StoredBuffer),
    Pool(Box<BufferPool>),
}

impl BufferStorage {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Pool(pool) => pool.is_empty(),
        }
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        match self {
            Self::Empty | Self::One(_) => false,
            Self::Pool(pool) => pool.live_count() <= 1 || pool.has_spare(),
        }
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> Option<&StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(buf) => (index == 0).then_some(buf),
            Self::Pool(pool) => pool.get(index),
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> Option<&mut StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(buf) => (index == 0).then_some(buf),
            Self::Pool(pool) => pool.get_mut(index),
        }
    }

    /// Inserts a byte buffer, returning its slot index and charged bytes.
    ///
    /// The owning `ByteBuffer` (with its live `Reservation`) is only detached
    /// after every allocation the insertion needs has succeeded: converting
    /// up-front would strand the charge whenever `try_reserve` or the pool
    /// allocation fails, permanently leaking the reserved quota because
    /// `StoredBuffer` has no `Drop` refund.
    pub(super) fn insert(&mut self, buffer: ByteBuffer) -> Result<(u32, u64), String> {
        match self {
            Self::Empty => {
                let charged = buffer.charged_bytes();
                *self = Self::One(buffer.into_stored());
                Ok((0, charged))
            }
            Self::One(_) => {
                let mut pool = BufferPool::new()?;
                pool.entries
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                pool.free
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                let Self::One(first) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                let charged = buffer.charged_bytes();
                pool.entries.push(Some(first));
                pool.entries.push(Some(buffer.into_stored()));
                pool.live = 2;
                *self = Self::Pool(pool);
                Ok((1, charged))
            }
            Self::Pool(pool) => pool.insert(buffer),
        }
    }

    #[inline]
    pub(super) fn remove(&mut self, index: u32) -> Option<StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(_) if index == 0 => {
                let Self::One(buf) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                Some(buf)
            }
            Self::One(_) => None,
            Self::Pool(pool) => pool.remove(index),
        }
    }

    pub(super) fn compact(&mut self, slots: &mut [Slot]) {
        let Self::Pool(pool) = self else {
            return;
        };
        let live = pool.live_count();
        if live == 0 {
            *self = Self::Empty;
            return;
        }
        if live == 1 {
            for slot in slots.iter_mut() {
                if slot.occupied {
                    if let Some(old_idx) = slot.extra.buffer_index() {
                        if let Some(buf) = pool.entries[old_idx as usize].take() {
                            slot.extra = SlotExtraHandle::buffer(0);
                            *self = Self::One(buf);
                            return;
                        }
                    }
                }
            }
            *self = Self::Empty;
            return;
        }
        if pool.compact(slots) {
            *self = Self::Empty;
        }
    }
}

pub(super) struct BufferPool {
    entries: Vec<Option<StoredBuffer>>,
    free: Vec<u32>,
    live: usize,
}

impl BufferPool {
    pub(super) fn new() -> Result<Box<Self>, &'static str> {
        try_box(Self {
            entries: Vec::new(),
            free: Vec::new(),
            live: 0,
        })
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        self.live
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Free-list capacity is a required reserve (it must cover every entry so
    /// `remove` never allocates), so only surplus entry capacity counts.
    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        self.entries.capacity() > self.live
    }

    /// Compacts live buffer entries down to exact capacity `live`, remapping
    /// `SlotExtraHandle::buffer` indices. Returns `true` when empty so the
    /// caller can drop the pool entirely.
    pub(super) fn compact(&mut self, slots: &mut [Slot]) -> bool {
        let live = self.live;
        if live == 0 {
            return true;
        }
        if !self.has_spare() {
            return false;
        }
        let mut new_entries = Vec::new();
        let mut new_free = Vec::new();
        if new_entries.try_reserve_exact(live).is_err() || new_free.try_reserve_exact(live).is_err()
        {
            return false;
        }
        for slot in slots.iter_mut() {
            if slot.occupied {
                if let Some(old_idx) = slot.extra.buffer_index() {
                    if let Some(buffer) = self.entries[old_idx as usize].take() {
                        let next_idx = new_entries.len() as u32;
                        new_entries.push(Some(buffer));
                        slot.extra = SlotExtraHandle::buffer(next_idx);
                    }
                }
            }
        }
        self.entries = new_entries;
        self.free = new_free;
        false
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> Option<&StoredBuffer> {
        self.entries.get(index as usize).and_then(Option::as_ref)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> Option<&mut StoredBuffer> {
        self.entries
            .get_mut(index as usize)
            .and_then(Option::as_mut)
    }

    pub(super) fn insert(&mut self, buffer: ByteBuffer) -> Result<(u32, u64), String> {
        let charged = buffer.charged_bytes();
        if let Some(index) = self.free.pop() {
            self.entries[index as usize] = Some(buffer.into_stored());
            self.live += 1;
            return Ok((index, charged));
        }
        let index = u32::try_from(self.entries.len())
            .map_err(|_| "byte buffer table index exhausted".to_string())?;
        self.entries
            .try_reserve(1)
            .map_err(|error| error.to_string())?;
        // Keep free-list capacity >= entry count so `remove` never allocates
        // and a vacated slot can always be recycled.
        self.free
            .try_reserve(self.entries.len() + 1 - self.free.len())
            .map_err(|error| error.to_string())?;
        self.entries.push(Some(buffer.into_stored()));
        self.live += 1;
        Ok((index, charged))
    }

    #[inline]
    pub(super) fn remove(&mut self, index: u32) -> Option<StoredBuffer> {
        let removed = self.entries.get_mut(index as usize)?.take()?;
        self.live -= 1;
        debug_assert!(self.free.len() < self.free.capacity());
        self.free.push(index);
        Some(removed)
    }
}

impl RecordHeap {
    /// Perceus in-place amortized append on a uniquely-owned `STRING_LAYOUT` slot.
    pub(crate) fn try_append_string_in_place(
        &mut self,
        reference: HeapRef,
        append_bytes: &[u8],
        append_chars: usize,
    ) -> Result<Option<HeapRef>, String> {
        if reference.heap != self.identity {
            return Ok(None);
        }
        let idx = reference.slot as usize;
        let Some(slot) = self.slots.get(idx) else {
            return Ok(None);
        };
        if !slot.occupied
            || slot.generation != reference.generation
            || slot.layout != STRING_LAYOUT
            || slot.unique == 0
        {
            return Ok(None);
        }
        let next_gen = advance_generation(slot.generation, self.wrap_generations);
        if next_gen == 0 {
            return Ok(None);
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return Ok(None);
        };
        let old_chars = (slot.inline_fields[1] >> 32) as usize;
        let Some(stored) = self.buffers.get_mut(buf_idx) else {
            return Ok(None);
        };
        let ByteStorage::Owned(vec) = &mut stored.storage else {
            return Ok(None);
        };
        let old_len = vec.len();
        let Some(new_len) = old_len
            .checked_add(append_bytes.len())
            .filter(|&n| n <= MAX_BYTES)
        else {
            return Err("string exceeds 64 KiB".into());
        };
        let cur_charged = stored.charged_bytes as usize;
        if new_len > cur_charged {
            let desired_cap = cur_charged
                .saturating_mul(2)
                .max(new_len)
                .clamp(64, MAX_BYTES);
            let (target_cap, charge) = match self.account.reserve(Resources {
                bytes: (desired_cap - cur_charged) as u64,
                ..Resources::default()
            }) {
                Ok(c) => (desired_cap, c),
                Err(_) if desired_cap > new_len => {
                    let c = self.account.reserve(Resources {
                        bytes: (new_len - cur_charged) as u64,
                        ..Resources::default()
                    })?;
                    (new_len, c)
                }
                Err(err) => return Err(err),
            };
            if vec.capacity() < target_cap && vec.try_reserve_exact(target_cap - old_len).is_err() {
                return Err("string buffer reallocation failed".into());
            }
            // Charging is exact-capacity across the heap (see `prepare_bytes`):
            // allocator slack above the requested capacity would leave the
            // buffer both over-capacity for its charge and invisible to
            // exact-size spare-buffer reuse, so treat it as a hard failure.
            // Refresh the cached raw pointer first so the live slot never
            // retains a dangling pointer to the pre-realloc allocation.
            let current_ptr = vec.as_ptr() as usize as u64;
            if vec.capacity() != target_cap {
                self.slots[idx].inline_fields[0] = current_ptr;
                return Err("allocator changed string buffer capacity".into());
            }
            let delta = charge.into_raw_bytes();
            stored.charged_bytes = target_cap as u32;
            self.buffer_bytes += delta;
        }
        vec.extend_from_slice(append_bytes);
        let new_ptr = vec.as_ptr() as usize as u64;
        let slot = &mut self.slots[idx];
        slot.inline_fields = [
            new_ptr,
            Self::pack_string_meta(new_len, old_chars + append_chars),
        ];
        slot.generation = next_gen;
        slot.unique = 1;
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: reference.slot,
            generation: next_gen,
        }))
    }

    pub(crate) fn shrink_string_slack(&mut self, reference: HeapRef) -> bool {
        if reference.heap != self.identity {
            return false;
        }
        let Some(slot) = self.slots.get(reference.slot as usize) else {
            return false;
        };
        if !slot.occupied || slot.generation != reference.generation {
            return false;
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return false;
        };
        let (new_ptr, excess) = {
            let Some(stored) = self.buffers.get_mut(buf_idx) else {
                return false;
            };
            let ByteStorage::Owned(vec) = &mut stored.storage else {
                return false;
            };
            let len = vec.len();
            if u64::from(stored.charged_bytes) == len as u64 {
                return false;
            }
            vec.shrink_to_fit();
            // `shrink_to_fit` may stop above `len`; reconcile the charge with
            // the actual capacity so per-buffer accounting always matches the
            // exact allocation it pays for.
            let capacity = u32::try_from(vec.capacity()).expect("string capacity fits in u32");
            let excess = u64::from(stored.charged_bytes).saturating_sub(u64::from(capacity));
            if capacity < stored.charged_bytes {
                stored.charged_bytes = capacity;
            }
            (vec.as_ptr() as usize as u64, excess)
        };
        self.slots[reference.slot as usize].inline_fields[0] = new_ptr;
        self.buffer_bytes -= excess;
        self.account.refund_bytes(excess);
        true
    }
}
