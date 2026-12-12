mod gc;
#[cfg(test)]
mod gc_tests;
mod nursery;
mod ops;
mod roots;
mod storage;
mod string_in_place;
#[cfg(test)]
mod tests;

use std::alloc::{Layout, alloc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{Reservation, ResourceAccount, ResourceLevel, Resources};
#[cfg(test)]
use storage::OVERFLOW_FIELD_BYTES;
use storage::{BufferStorage, OverflowPool, SlotExtraHandle};

const MAX_FIELDS: usize = 8;
const INLINE_RECORD_FIELDS: usize = 2;
pub(crate) const MAX_RECORDS: usize = 1024;
const MAX_LAYOUTS: usize = 128;
const MAX_ROOTS: usize = 64;
const WORK_CHUNK: usize = 16;
const SPARE_BUFFER_SLOTS: usize = 4;
const BYTES_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_BYTES;
const STRING_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_STRING;
pub(crate) const MAX_BYTES: usize = 65536;
pub(crate) const SHARED_BYTES_THRESHOLD: usize = 256;
static NEXT_HEAP: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Int,
    Bool,
    Unit,
    Ref,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapRef {
    heap: u64,
    slot: u32,
    generation: u32,
}

impl HeapRef {
    pub(crate) fn encoded(self) -> u64 {
        (u64::from(self.generation) << 32) | u64::from(self.slot)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLayout {
    heap: u64,
    index: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordValue {
    Int(i64),
    Bool(bool),
    Unit,
    Ref(HeapRef),
}

#[derive(Clone, Copy)]
pub(crate) struct Schema {
    pub(crate) fields: [FieldType; MAX_FIELDS],
    pub(crate) count: usize,
}

enum SchemaTable {
    Owned(Box<[Schema]>),
    Shared(Arc<[Schema]>),
}

impl SchemaTable {
    #[inline]
    fn as_slice(&self) -> &[Schema] {
        match self {
            Self::Owned(schemas) => schemas,
            Self::Shared(schemas) => schemas,
        }
    }

    #[inline]
    fn owned_len(&self) -> usize {
        match self {
            Self::Owned(schemas) => schemas.len(),
            Self::Shared(_) => 0,
        }
    }
}

impl std::ops::Index<usize> for SchemaTable {
    type Output = Schema;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        &self.as_slice()[index]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    inline_fields: [u64; INLINE_RECORD_FIELDS],
    extra: SlotExtraHandle,
    generation: u32,
    layout: u16,
    occupied: bool,
    unique: u8,
}

const _: () = {
    assert!(std::mem::size_of::<Slot>() == wings_abi::HEAP_SLOT_BYTES as usize);
    assert!(
        std::mem::offset_of!(Slot, inline_fields) == wings_abi::HEAP_SLOT_INLINE_OFFSET as usize
    );
    assert!(INLINE_RECORD_FIELDS == wings_abi::HEAP_SLOT_INLINE_FIELDS);
    assert!(
        std::mem::offset_of!(Slot, generation) == wings_abi::HEAP_SLOT_GENERATION_OFFSET as usize
    );
    assert!(std::mem::offset_of!(Slot, layout) == wings_abi::HEAP_SLOT_LAYOUT_OFFSET as usize);
    assert!(std::mem::offset_of!(Slot, occupied) == wings_abi::HEAP_SLOT_OCCUPIED_OFFSET as usize);
    assert!(std::mem::offset_of!(Slot, unique) == wings_abi::HEAP_SLOT_UNIQUE_OFFSET as usize);
};

impl Slot {
    fn empty() -> Self {
        Self {
            inline_fields: [0; INLINE_RECORD_FIELDS],
            extra: SlotExtraHandle::NONE,
            generation: 1,
            layout: 0,
            occupied: false,
            unique: 0,
        }
    }
}

#[inline]
pub(super) fn advance_generation(generation: u32, wrap: bool) -> u32 {
    match generation.checked_add(1) {
        Some(next) => next,
        None if wrap => 1,
        None => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapStats {
    pub capacity: usize,
    pub allocated: usize,
    pub retired: usize,
    pub layouts: usize,
    pub collections: u64,
    pub charged_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectionStats {
    pub before: usize,
    pub retained: usize,
    pub reclaimed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteStateSnapshot {
    pub length: usize,
    pub prefix: [u8; 32],
}

pub(super) enum FreeBits {
    Inline(u64),
    Heap(Box<[u64]>),
}

impl FreeBits {
    pub(super) fn new_all_free(capacity: usize) -> Result<Self, String> {
        if capacity <= 64 {
            let word = if capacity == 64 {
                u64::MAX
            } else {
                (1u64 << capacity) - 1
            };
            Ok(Self::Inline(word))
        } else {
            let bitmap_words = capacity.div_ceil(64);
            let mut bits = allocate_array(bitmap_words, u64::MAX)?;
            let tail_bits = capacity & 63;
            if tail_bits != 0 {
                bits[bitmap_words - 1] = (1u64 << tail_bits) - 1;
            }
            Ok(Self::Heap(bits))
        }
    }

    pub(super) fn new_zeroed(capacity: usize) -> Result<Self, String> {
        if capacity <= 64 {
            Ok(Self::Inline(0))
        } else {
            Ok(Self::Heap(allocate_array(capacity.div_ceil(64), 0)?))
        }
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline(word) => std::slice::from_ref(word),
            Self::Heap(bits) => bits,
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline(word) => std::slice::from_mut(word),
            Self::Heap(bits) => bits,
        }
    }

    #[inline]
    pub(super) fn as_mut_ptr(&mut self) -> *mut u64 {
        match self {
            Self::Inline(word) => std::ptr::from_mut(word),
            Self::Heap(bits) => bits.as_mut_ptr(),
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }
}

pub struct RecordHeap {
    identity: u64,
    slots: Box<[Slot]>,
    free_bits: FreeBits,
    nursery: nursery::Nursery,
    schemas: SchemaTable,
    worklist: Option<Box<[u16]>>,
    overflow: Option<Box<OverflowPool>>,
    buffers: BufferStorage,
    spare_buffers: Vec<StoredBuffer>,
    buffer_bytes: u64,
    layout_count: usize,
    min_capacity: usize,
    max_capacity: usize,
    collections: u64,
    allocated: usize,
    retired: usize,
    free_hint: usize,
    pub(crate) account: ResourceAccount,
    table_charged_bytes: u32,
    hibernate_needed: bool,
    wrap_generations: bool,
}

impl Drop for RecordHeap {
    fn drop(&mut self) {
        let mut total = u64::from(self.table_charged_bytes) + self.buffer_bytes;
        for spare in &self.spare_buffers {
            total += u64::from(spare.charged_bytes);
        }
        self.account.refund_bytes(total);
    }
}

pub(crate) enum ByteStorage {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

/// Compact heap-resident byte buffer stored inside `BufferPool` and
/// `spare_buffers`. Drops the 40-byte `Reservation` and 8-byte `heap` ID
/// because ownership and accounting belong to `RecordHeap`.
pub(super) struct StoredBuffer {
    pub(super) storage: ByteStorage,
    pub(super) charged_bytes: u32,
}

impl StoredBuffer {
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        match &self.storage {
            ByteStorage::Owned(vec) => vec.as_slice(),
            ByteStorage::Shared(arc) => arc.as_ref(),
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub(super) fn is_owned_with_capacity(&self, capacity: usize) -> bool {
        matches!(&self.storage, ByteStorage::Owned(vec) if vec.capacity() == capacity)
    }

    #[inline]
    pub(super) fn clear_if_owned(&mut self) -> bool {
        match &mut self.storage {
            ByteStorage::Owned(vec) => {
                vec.clear();
                true
            }
            ByteStorage::Shared(_) => false,
        }
    }

    pub(super) fn promote_shared(&mut self) -> Arc<[u8]> {
        match &mut self.storage {
            ByteStorage::Shared(arc) => Arc::clone(arc),
            ByteStorage::Owned(vec) => {
                let owned = std::mem::take(vec);
                let shared: Arc<[u8]> = Arc::from(owned);
                self.storage = ByteStorage::Shared(Arc::clone(&shared));
                shared
            }
        }
    }

    pub(super) fn into_byte_buffer(self, heap: u64, account: &ResourceAccount) -> ByteBuffer {
        ByteBuffer {
            storage: self.storage,
            heap,
            _charge: Reservation::from_raw_bytes(account, u64::from(self.charged_bytes)),
        }
    }
}

pub(crate) struct ByteBuffer {
    pub(crate) storage: ByteStorage,
    heap: u64,
    _charge: Reservation,
}

impl ByteBuffer {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match &self.storage {
            ByteStorage::Owned(vec) => vec.as_slice(),
            ByteStorage::Shared(arc) => arc.as_ref(),
        }
    }

    pub(crate) fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        match &mut self.storage {
            ByteStorage::Owned(vec) => vec,
            ByteStorage::Shared(_) => unreachable!("shared byte buffer is read-only"),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[inline]
    pub(crate) fn charged_bytes(&self) -> u64 {
        self._charge.amount().bytes
    }

    pub(super) fn into_stored(self) -> StoredBuffer {
        let charged = self._charge.into_raw_bytes();
        StoredBuffer {
            storage: self.storage,
            charged_bytes: u32::try_from(charged).expect("byte buffer charge fits in u32"),
        }
    }
}

pub struct ShadowRoots {
    heap: u64,
    slots: Box<[u64]>,
    min_capacity: usize,
    max_capacity: usize,
    count: usize,
    charge: Reservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootReplaceError {
    Capacity,
    Quota,
}

pub struct RootFrame<'roots> {
    roots: &'roots mut ShadowRoots,
    base: usize,
}

const MARK_BITMAP_WORDS: usize = MAX_RECORDS.div_ceil(64);

pub(crate) struct Collection {
    phase: CollectionPhase,
    cursor: usize,
    pending: usize,
    before: usize,
    retained: usize,
    mark_bits: [u64; MARK_BITMAP_WORDS],
}

#[cfg(test)]
impl Collection {
    pub(super) fn marked_count(&self) -> usize {
        self.mark_bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionPhase {
    Roots,
    Trace,
    Sweep,
}

impl RecordHeap {
    pub(crate) fn import_reference(&self, encoded: u64) -> Result<HeapRef, String> {
        let reference = self.decode_reference(encoded);
        self.validate(reference)?;
        Ok(reference)
    }
    fn table_bytes(capacity: usize, layout_capacity: usize) -> usize {
        let bitmap_words = capacity.div_ceil(64);
        std::mem::size_of::<Self>()
            + capacity * (std::mem::size_of::<Slot>() + std::mem::size_of::<u16>())
            + bitmap_words * std::mem::size_of::<u64>()
            + layout_capacity * std::mem::size_of::<Schema>()
    }

    pub fn new(
        account: &ResourceAccount,
        capacity: usize,
        layout_capacity: usize,
    ) -> Result<Self, String> {
        Self::new_elastic(account, capacity, capacity, layout_capacity)
    }

    pub fn new_elastic(
        account: &ResourceAccount,
        initial_capacity: usize,
        max_capacity: usize,
        layout_capacity: usize,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("record heap requires a process resource account".into());
        }
        if !(1..=MAX_RECORDS).contains(&initial_capacity)
            || !(initial_capacity..=MAX_RECORDS).contains(&max_capacity)
            || !(1..=MAX_LAYOUTS).contains(&layout_capacity)
        {
            return Err("record heap requires 1..=1024 records and 1..=128 layouts".into());
        }
        let capacity = initial_capacity;
        let bytes = Self::table_bytes(capacity, layout_capacity);
        let charge = account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity()?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|error| error.to_string())?;
        if slots.capacity() != capacity {
            return Err("allocator changed record slot capacity".into());
        }
        slots.resize_with(capacity, Slot::empty);
        let free_bits = FreeBits::new_all_free(capacity)?;
        let schemas = allocate_array(
            layout_capacity,
            Schema {
                fields: [FieldType::Unit; MAX_FIELDS],
                count: 0,
            },
        )?;
        Ok(Self {
            identity,
            slots: slots.into_boxed_slice(),
            free_bits,
            nursery: nursery::Nursery::new(capacity)?,
            schemas: SchemaTable::Owned(schemas),
            worklist: None,
            overflow: None,
            buffers: BufferStorage::Empty,
            spare_buffers: Vec::new(),
            buffer_bytes: 0,
            layout_count: 0,
            min_capacity: initial_capacity,
            max_capacity,
            collections: 0,
            allocated: 0,
            retired: 0,
            free_hint: 0,
            account: account.clone(),
            table_charged_bytes: u32::try_from(charge.into_raw_bytes())
                .expect("record heap table bytes fits in u32"),
            hibernate_needed: false,
            wrap_generations: false,
        })
    }

    pub(crate) fn new_elastic_shared(
        account: &ResourceAccount,
        initial_capacity: usize,
        max_capacity: usize,
        schemas: Arc<[Schema]>,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("record heap requires a process resource account".into());
        }
        if !(1..=MAX_RECORDS).contains(&initial_capacity)
            || !(initial_capacity..=MAX_RECORDS).contains(&max_capacity)
            || !(1..=MAX_LAYOUTS).contains(&schemas.len())
        {
            return Err("record heap requires 1..=1024 records and 1..=128 layouts".into());
        }
        let capacity = initial_capacity;
        let bytes = Self::table_bytes(capacity, 0);
        let charge = account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity()?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|error| error.to_string())?;
        if slots.capacity() != capacity {
            return Err("allocator changed record slot capacity".into());
        }
        slots.resize_with(capacity, Slot::empty);
        let free_bits = FreeBits::new_all_free(capacity)?;
        let layout_count = schemas.len();
        Ok(Self {
            identity,
            slots: slots.into_boxed_slice(),
            free_bits,
            nursery: nursery::Nursery::new(capacity)?,
            schemas: SchemaTable::Shared(schemas),
            worklist: None,
            overflow: None,
            buffers: BufferStorage::Empty,
            spare_buffers: Vec::new(),
            buffer_bytes: 0,
            layout_count,
            min_capacity: initial_capacity,
            max_capacity,
            collections: 0,
            allocated: 0,
            retired: 0,
            free_hint: 0,
            account: account.clone(),
            table_charged_bytes: u32::try_from(charge.into_raw_bytes())
                .expect("record heap table bytes fits in u32"),
            hibernate_needed: false,
            wrap_generations: true,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_slot_generation(&mut self, index: usize, generation: u32) {
        self.slots[index].generation = generation;
    }

    #[inline]
    pub(crate) fn layout_for_index(&self, index: u16) -> RecordLayout {
        RecordLayout {
            heap: self.identity,
            index,
        }
    }
}

fn allocate_array<Value: Copy>(length: usize, value: Value) -> Result<Box<[Value]>, String> {
    let layout = Layout::array::<Value>(length).map_err(|error| error.to_string())?;
    if layout.size() == 0 {
        return Err("record storage must have a nonzero allocation size".into());
    }
    let pointer = unsafe { alloc(layout) }.cast::<Value>();
    if pointer.is_null() {
        return Err("record storage allocation failed".into());
    }
    for index in 0..length {
        unsafe { pointer.add(index).write(value) };
    }
    Ok(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) })
}

fn next_identity() -> Result<u64, String> {
    let mut identity = NEXT_HEAP.load(Ordering::Relaxed);
    loop {
        let next = identity
            .checked_add(1)
            .ok_or("record heap identities exhausted")?;
        match NEXT_HEAP.compare_exchange_weak(identity, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return Ok(identity),
            Err(current) => identity = current,
        }
    }
}
