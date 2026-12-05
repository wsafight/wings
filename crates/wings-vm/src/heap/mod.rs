mod gc;
mod ops;
mod roots;
mod storage;
#[cfg(test)]
mod tests;

use std::alloc::{Layout, alloc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{Reservation, ResourceAccount, ResourceLevel, Resources};
#[cfg(test)]
use storage::OVERFLOW_FIELD_BYTES;
use storage::{BufferPool, OverflowPool, SlotExtraHandle};

const MAX_FIELDS: usize = 8;
const INLINE_RECORD_FIELDS: usize = 2;
const MAX_RECORDS: usize = 1024;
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
    marked: bool,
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
    assert!(std::mem::offset_of!(Slot, marked) == wings_abi::HEAP_SLOT_MARKED_OFFSET as usize);
};

impl Slot {
    fn empty() -> Self {
        Self {
            inline_fields: [0; INLINE_RECORD_FIELDS],
            extra: SlotExtraHandle::NONE,
            generation: 1,
            layout: 0,
            occupied: false,
            marked: false,
        }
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

pub struct RecordHeap {
    identity: u64,
    slots: Box<[Slot]>,
    free_bits: Box<[u64]>,
    schemas: SchemaTable,
    worklist: Option<Box<[u16]>>,
    overflow: Option<Box<OverflowPool>>,
    buffers: Option<Box<BufferPool>>,
    spare_buffers: Vec<ByteBuffer>,
    buffer_bytes: u64,
    layout_count: usize,
    min_capacity: usize,
    max_capacity: usize,
    collections: u64,
    allocated: usize,
    retired: usize,
    free_hint: usize,
    account: ResourceAccount,
    charge: Reservation,
    hibernate_needed: bool,
}

pub(crate) enum ByteStorage {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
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

    fn is_owned_with_capacity(&self, capacity: usize) -> bool {
        matches!(&self.storage, ByteStorage::Owned(vec) if vec.capacity() == capacity)
    }

    fn clear_if_owned(&mut self) -> bool {
        match &mut self.storage {
            ByteStorage::Owned(vec) => {
                vec.clear();
                true
            }
            ByteStorage::Shared(_) => false,
        }
    }

    fn promote_shared(&mut self) -> Arc<[u8]> {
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
}

pub struct ShadowRoots {
    heap: u64,
    slots: Box<[Option<HeapRef>]>,
    max_capacity: usize,
    count: usize,
    charge: Reservation,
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
        let bitmap_words = capacity.div_ceil(64);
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
        let mut free_bits = allocate_array(bitmap_words, u64::MAX)?;
        let tail_bits = capacity & 63;
        if tail_bits != 0 {
            free_bits[bitmap_words - 1] = (1u64 << tail_bits) - 1;
        }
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
            schemas: SchemaTable::Owned(schemas),
            worklist: None,
            overflow: None,
            buffers: None,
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
            charge,
            hibernate_needed: false,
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
        let bitmap_words = capacity.div_ceil(64);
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
        let mut free_bits = allocate_array(bitmap_words, u64::MAX)?;
        let tail_bits = capacity & 63;
        if tail_bits != 0 {
            free_bits[bitmap_words - 1] = (1u64 << tail_bits) - 1;
        }
        let layout_count = schemas.len();
        Ok(Self {
            identity,
            slots: slots.into_boxed_slice(),
            free_bits,
            schemas: SchemaTable::Shared(schemas),
            worklist: None,
            overflow: None,
            buffers: None,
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
            charge,
            hibernate_needed: false,
        })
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
