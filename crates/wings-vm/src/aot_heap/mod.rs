use std::alloc::{Layout, alloc};
use std::sync::Arc;

use wings_abi::{
    HEAP_COLLECT, HEAP_EMPTY_INTS, HEAP_HEAD_INT, HEAP_HEAD_REF, HEAP_IS_EMPTY_INTS,
    HEAP_PREPEND_INT, HEAP_PREPEND_REF, HEAP_TAIL_INTS, HEAP_TAIL_REFS, MAX_SHADOW_ROOTS,
    STATUS_EMPTY_LIST, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_CONTROL, STATUS_INVALID_ROOT,
    STATUS_OK, STATUS_REPLY_REJECTED, ScalarContext, ShadowFrame,
};

use crate::message_values::{BytePayload, ListPayload, MAX_MESSAGE_BYTES};
use crate::{
    FieldType, HeapRef, HeapStats, RecordHeap, RecordLayout, RecordReply, RecordValue,
    ResourceAccount, Resources, ShadowRoots,
};

pub(crate) struct SharedAotLayouts {
    schemas: Arc<[crate::heap::Schema]>,
    named: Arc<[NamedLayout]>,
}

impl SharedAotLayouts {
    pub(crate) fn build(records: &[wings_abi::RecordSchema]) -> Result<Arc<Self>, String> {
        if records.len() > 32 {
            return Err("record schema count exceeds 32".into());
        }
        let mut schemas = Vec::new();
        schemas
            .try_reserve_exact(3 + records.len())
            .map_err(|_| "shared schema table allocation failed")?;
        let mut empty_fields = [FieldType::Unit; 8];
        empty_fields[0] = FieldType::Unit;
        schemas.push(crate::heap::Schema {
            fields: empty_fields,
            count: 1,
        });
        let mut cons_fields = [FieldType::Unit; 8];
        cons_fields[0] = FieldType::Int;
        cons_fields[1] = FieldType::Ref;
        schemas.push(crate::heap::Schema {
            fields: cons_fields,
            count: 2,
        });
        let mut cons_ref_fields = [FieldType::Unit; 8];
        cons_ref_fields[0] = FieldType::Ref;
        cons_ref_fields[1] = FieldType::Ref;
        schemas.push(crate::heap::Schema {
            fields: cons_ref_fields,
            count: 2,
        });
        let mut named = Vec::new();
        named
            .try_reserve_exact(records.len())
            .map_err(|_| "named record layout allocation failed")?;
        for record in records {
            let mut types = [wings_abi::ValueType::Unit; 8];
            let mut fields = [FieldType::Unit; 8];
            if record.fields.len() > 8
                || record.fields.iter().any(|(_, ty)| {
                    *ty == wings_abi::ValueType::RequestId
                        || matches!(ty, wings_abi::ValueType::RecordRef(index) if usize::from(*index) >= named.len())
                })
            {
                return Err("invalid named record layout fields".into());
            }
            for (index, (_, ty)) in record.fields.iter().enumerate() {
                types[index] = *ty;
                fields[index] = if ty.is_reference() {
                    FieldType::Ref
                } else {
                    match ty {
                        wings_abi::ValueType::Int | wings_abi::ValueType::Pid => FieldType::Int,
                        wings_abi::ValueType::Bool => FieldType::Bool,
                        _ => FieldType::Unit,
                    }
                };
            }
            let layout_index = schemas.len() as u16;
            schemas.push(crate::heap::Schema {
                fields,
                count: record.fields.len(),
            });
            named.push(NamedLayout {
                layout_index,
                types,
                count: record.fields.len(),
            });
        }
        Ok(Arc::new(Self {
            schemas: Arc::from(schemas),
            named: Arc::from(named),
        }))
    }
}

pub(crate) const MAX_BYTE_UNDOS: usize = 4;

#[derive(Clone, Copy)]
struct ByteUndo {
    encoded: u64,
    offset: u32,
    width: u8,
    saved: [u8; 8],
}

impl ByteUndo {
    const EMPTY: Self = Self {
        encoded: 0,
        offset: 0,
        width: 0,
        saved: [0; 8],
    };
}

pub(crate) struct AotHeap {
    pub(crate) account: ResourceAccount,
    heap: RecordHeap,
    roots: ShadowRoots,
    empty_list: RecordLayout,
    cons_list: RecordLayout,
    cons_ref_list: RecordLayout,
    cached_empty_list: Option<HeapRef>,
    committed: Option<HeapRef>,
    incoming_mask: u64,
    incoming: Option<Box<[u64; 64]>>,
    byte_undos: Option<Box<[ByteUndo; MAX_BYTE_UNDOS]>>,
    byte_undo_len: usize,
    named: Arc<[NamedLayout]>,
    fault_message: Option<Box<str>>,
    metadata_bytes: u32,
}

impl Drop for AotHeap {
    fn drop(&mut self) {
        self.account.refund_bytes(u64::from(self.metadata_bytes));
    }
}

mod format;
mod hibernate;
mod ops;
mod record_transfer;
mod strings;
#[cfg(test)]
mod tests;
mod transfer;

use ops::string_literal;
pub(crate) use ops::{allocate_host_bytes, heap_call};
pub(crate) use record_transfer::export_record_reply;
#[cfg(test)]
pub(crate) use transfer::export_bytes;
pub(crate) use transfer::{export_buffers, export_lists, import_arguments};

#[derive(Clone, Copy)]
struct NamedLayout {
    layout_index: u16,
    types: [wings_abi::ValueType; 8],
    count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShadowRootError {
    Invalid,
    Exhausted,
}

impl AotHeap {
    pub(crate) fn byte_state_snapshot(&self) -> Option<crate::ByteStateSnapshot> {
        let bytes = self.heap.bytes(self.committed?).ok()?;
        let mut prefix = [0; 32];
        let count = bytes.len().min(prefix.len());
        prefix[..count].copy_from_slice(&bytes[..count]);
        Some(crate::ByteStateSnapshot {
            length: bytes.len(),
            prefix,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(account: &ResourceAccount, capacity: usize) -> Result<Box<Self>, String> {
        Self::new_with_records(account, capacity, &[])
    }

    #[cfg(test)]
    pub(crate) fn new_with_records(
        account: &ResourceAccount,
        capacity: usize,
        records: &[wings_abi::RecordSchema],
    ) -> Result<Box<Self>, String> {
        let shared = SharedAotLayouts::build(records)?;
        Self::new_with_shared_layouts(account, capacity, &shared)
    }

    pub(crate) fn new_with_shared_layouts(
        account: &ResourceAccount,
        capacity: usize,
        shared: &Arc<SharedAotLayouts>,
    ) -> Result<Box<Self>, String> {
        let initial_cap = capacity.min(8);
        let heap = RecordHeap::new_elastic_shared(
            account,
            initial_cap,
            capacity,
            Arc::clone(&shared.schemas),
        )?;
        let metadata = account.reserve(Resources {
            bytes: (std::mem::size_of::<Self>() + std::mem::size_of::<[u64; 64]>()
                - std::mem::size_of::<RecordHeap>()
                - std::mem::size_of::<ShadowRoots>()) as u64,
            ..Resources::default()
        })?;
        let empty_list = heap.layout_for_index(0);
        let cons_list = heap.layout_for_index(1);
        let cons_ref_list = heap.layout_for_index(2);
        let roots = ShadowRoots::with_state_root(&heap)?;
        let pointer = unsafe { alloc(Layout::new::<Self>()) }.cast::<Self>();
        if pointer.is_null() {
            return Err("AOT heap control allocation failed".into());
        }
        let metadata_bytes =
            u32::try_from(metadata.into_raw_bytes()).expect("AOT heap metadata bytes fits in u32");
        unsafe {
            pointer.write(Self {
                account: account.clone(),
                heap,
                roots,
                empty_list,
                cons_list,
                cons_ref_list,
                cached_empty_list: None,
                committed: None,
                incoming_mask: 0,
                incoming: None,
                byte_undos: None,
                byte_undo_len: 0,
                named: Arc::clone(&shared.named),
                fault_message: None,
                metadata_bytes,
            })
        };
        Ok(unsafe { Box::from_raw(pointer) })
    }

    pub(crate) fn take_fault_message(&mut self) -> Option<Box<str>> {
        self.fault_message.take()
    }

    pub(crate) fn clear_fault_message(&mut self) {
        self.fault_message = None;
    }

    #[inline]
    pub(crate) fn named_layout(&self, index: usize) -> Option<RecordLayout> {
        self.named
            .get(index)
            .map(|named| self.heap.layout_for_index(named.layout_index))
    }

    #[inline]
    pub(crate) fn sync_to_context(&mut self, context: &mut ScalarContext) {
        let (slots, free_bits, capacity, free_hint) = self.heap.inline_state_raw();
        context.heap_slots = slots;
        context.heap_free_bits = free_bits;
        context.heap_capacity = capacity;
        context.heap_free_hint = free_hint;
        context.heap_inline_allocs = 0;
        context.heap_empty_list = self.valid_cached_empty_list().map_or(0, HeapRef::encoded);
    }

    #[inline]
    pub(crate) fn sync_from_context(&mut self, context: &mut ScalarContext) {
        if context.heap_inline_allocs != 0 {
            self.heap
                .commit_inline_allocs(context.heap_free_hint, context.heap_inline_allocs);
            context.heap_inline_allocs = 0;
        }
    }

    #[inline]
    pub(crate) unsafe fn sync_from_context_ptr(context: &mut ScalarContext) {
        if context.heap_inline_allocs != 0 {
            if let Some(heap) = unsafe { context.heap_data.cast::<Self>().as_mut() } {
                heap.sync_from_context(context);
            }
        }
    }

    #[inline]
    pub(crate) unsafe fn sync_to_context_ptr(context: &mut ScalarContext) {
        if let Some(heap) = unsafe { context.heap_data.cast::<Self>().as_mut() } {
            heap.sync_to_context(context);
        }
    }

    pub(crate) fn stats(&self) -> HeapStats {
        self.heap.stats()
    }

    pub(crate) fn committed_bytes_len(&self) -> Option<usize> {
        let reference = self.committed?;
        self.heap.bytes(reference).ok().map(<[u8]>::len)
    }

    pub(crate) fn commit_list(&mut self, encoded: i64) -> Result<(), String> {
        let reference = self.list_reference(encoded as u64)?;
        self.heap.pin_shared(reference);
        self.committed = Some(reference);
        Ok(())
    }

    pub(crate) fn commit_typed(
        &mut self,
        ty: wings_abi::ValueType,
        encoded: i64,
    ) -> Result<(), String> {
        if let wings_abi::ValueType::RecordRef(_) = ty {
            let reference = self
                .typed_reference(ty, encoded)
                .map_err(|_| "invalid named record state")?;
            self.heap.pin_shared(reference);
            let previous = self.committed.replace(reference);
            if let Some(old_ref) = previous {
                if old_ref != reference && self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if ty == wings_abi::ValueType::StringRef {
            let reference = self.heap.import_reference(encoded as u64)?;
            self.heap.string_bytes(reference)?;
            self.heap.shrink_string_slack(reference);
            self.heap.pin_shared(reference);
            let previous = self.committed.replace(reference);
            if let Some(old_ref) = previous {
                if old_ref != reference && self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if ty == wings_abi::ValueType::BytesRef {
            let reference = self.heap.import_reference(encoded as u64)?;
            self.heap.bytes(reference)?;
            let previous = self.committed.replace(reference);
            if let Some(old_ref) = previous {
                if old_ref != reference && self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if ty == wings_abi::ValueType::ListRef {
            self.commit_list(encoded)
        } else {
            Err("invalid heap state type".into())
        }
    }

    fn typed_reference(&self, ty: wings_abi::ValueType, encoded: i64) -> Result<HeapRef, u32> {
        let reference = self
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let valid = match ty {
            wings_abi::ValueType::ListRef => {
                return self
                    .list_reference(encoded as u64)
                    .map_err(|_| STATUS_INVALID_ROOT);
            }
            wings_abi::ValueType::BytesRef => self.heap.bytes(reference).map(|_| true),
            wings_abi::ValueType::StringRef => self.heap.string_bytes(reference).map(|_| true),
            wings_abi::ValueType::RecordRef(index) => self.heap.has_layout(
                reference,
                self.named_layout(usize::from(index))
                    .ok_or(STATUS_INVALID_ROOT)?,
            ),
            _ => return Err(STATUS_INVALID_ROOT),
        }
        .map_err(|_| STATUS_INVALID_ROOT)?;
        if valid {
            Ok(reference)
        } else {
            Err(STATUS_INVALID_ROOT)
        }
    }

    fn list_reference(&self, encoded: u64) -> Result<HeapRef, String> {
        let reference = self.heap.import_reference(encoded)?;
        if !self.heap.has_layout(reference, self.empty_list)?
            && !self.heap.has_layout(reference, self.cons_list)?
            && !self.heap.has_layout(reference, self.cons_ref_list)?
        {
            return Err("expected a list node".into());
        }
        Ok(reference)
    }

    unsafe fn prepare_roots_checked(
        &mut self,
        mut frame: *const ShadowFrame,
    ) -> Result<(), ShadowRootError> {
        let mut references: [std::mem::MaybeUninit<u64>; MAX_SHADOW_ROOTS + 65] =
            [const { std::mem::MaybeUninit::uninit() }; MAX_SHADOW_ROOTS + 65];
        let mut count = 0;
        let mut depth = 0;
        let mut slow = frame;
        let mut advance_slow = false;
        while !frame.is_null() {
            let current = unsafe { &*frame };
            if current.count > MAX_SHADOW_ROOTS || (current.count != 0 && current.slots.is_null()) {
                return Err(ShadowRootError::Invalid);
            }
            if current.previous == frame {
                return Err(ShadowRootError::Invalid);
            }
            if depth == MAX_SHADOW_ROOTS || current.count > MAX_SHADOW_ROOTS - count {
                return Err(ShadowRootError::Exhausted);
            }
            for index in 0..current.count {
                let encoded = unsafe { *current.slots.add(index) };
                self.heap
                    .import_reference(encoded)
                    .map_err(|_| ShadowRootError::Invalid)?;
                references[count].write(encoded);
                count += 1;
            }
            depth += 1;
            frame = current.previous;
            if advance_slow {
                slow = unsafe { (*slow).previous };
                if !frame.is_null() && slow == frame {
                    return Err(ShadowRootError::Invalid);
                }
            }
            advance_slow = !advance_slow;
        }
        if let Some(committed) = self.committed {
            let encoded = committed.encoded();
            self.heap
                .import_reference(encoded)
                .map_err(|_| ShadowRootError::Invalid)?;
            references[count].write(encoded);
            count += 1;
        }
        let mut incoming_bits = self.incoming_mask;
        if incoming_bits != 0 {
            let incoming = self.incoming.as_ref().ok_or(ShadowRootError::Invalid)?;
            while incoming_bits != 0 {
                let slot = incoming_bits.trailing_zeros() as usize;
                incoming_bits &= incoming_bits - 1;
                let encoded = incoming[slot];
                if encoded != 0 {
                    self.heap
                        .import_reference(encoded)
                        .map_err(|_| ShadowRootError::Invalid)?;
                    references[count].write(encoded);
                    count += 1;
                }
            }
        }
        let initialized =
            unsafe { std::slice::from_raw_parts(references.as_ptr().cast::<u64>(), count) };
        self.roots
            .try_replace_encoded(initialized)
            .map_err(|_| ShadowRootError::Exhausted)?;
        Ok(())
    }

    #[cfg(test)]
    unsafe fn prepare_roots(&mut self, frame: *const ShadowFrame) -> Result<(), String> {
        match unsafe { self.prepare_roots_checked(frame) } {
            Ok(()) => Ok(()),
            Err(ShadowRootError::Exhausted) => {
                Err("shadow frame depth or root capacity exhausted".into())
            }
            Err(ShadowRootError::Invalid) => Err("invalid shadow root count or slots".into()),
        }
    }

    #[cfg(test)]
    unsafe fn collect(&mut self, frame: *const ShadowFrame) -> Result<(), String> {
        unsafe { self.prepare_roots(frame) }?;
        self.heap.collect(&self.roots)?;
        self.refresh_cached_handles();
        Ok(())
    }

    #[inline]
    pub(crate) fn clear_incoming(&mut self) {
        let mut bits = self.incoming_mask;
        if bits != 0 {
            if let Some(incoming) = self.incoming.as_mut() {
                while bits != 0 {
                    let slot = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    incoming[slot] = 0;
                }
            }
            self.incoming_mask = 0;
        }
    }

    fn list_node(&self, encoded: i64) -> Result<Option<(i64, i64)>, u32> {
        let reference = self
            .list_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if self
            .heap
            .has_layout(reference, self.empty_list)
            .map_err(|_| STATUS_INVALID_ROOT)?
        {
            return Ok(None);
        }
        let RecordValue::Int(value) = self
            .heap
            .get(reference, 0)
            .map_err(|_| STATUS_INVALID_ROOT)?
        else {
            return Err(STATUS_INVALID_ROOT);
        };
        let RecordValue::Ref(tail) = self
            .heap
            .get(reference, 1)
            .map_err(|_| STATUS_INVALID_ROOT)?
        else {
            return Err(STATUS_INVALID_ROOT);
        };
        Ok(Some((value, tail.encoded() as i64)))
    }
}

pub(super) unsafe fn collect_managed(context: &mut ScalarContext) -> Result<(), u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let result = unsafe { collect_managed_recycling_inner(context, 0, false, pointer) };
    unsafe { &mut *pointer }.roots.replace(&[]);
    result.map(|_| ())
}

pub(super) unsafe fn collect_managed_recycling(
    context: &mut ScalarContext,
    recycle_len: usize,
) -> Result<Option<crate::heap::ByteBuffer>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let result = unsafe { collect_managed_recycling_inner(context, recycle_len, true, pointer) };
    // The imported root snapshot is only valid input for this one collection;
    // leaving it populated would permanently disqualify hibernation and
    // sole-leaf recycling (both guard on `roots.is_empty()`) after the first GC.
    unsafe { &mut *pointer }.roots.replace(&[]);
    result
}

unsafe fn collect_managed_recycling_inner(
    context: &mut ScalarContext,
    recycle_len: usize,
    allow_minor: bool,
    pointer: *mut AotHeap,
) -> Result<Option<crate::heap::ByteBuffer>, u32> {
    let mut recycled = None;
    let mut collection = {
        let heap = unsafe { &mut *pointer };
        unsafe { heap.prepare_roots_checked(context.roots) }.map_err(|err| match err {
            ShadowRootError::Exhausted => wings_abi::STATUS_STACK_EXHAUSTED,
            ShadowRootError::Invalid => STATUS_INVALID_ROOT,
        })?;
        if allow_minor && heap.heap.has_young() {
            let stats = heap
                .heap
                .collect_minor_recycling(&heap.roots, recycle_len, &mut recycled)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if stats.reclaimed > 0 {
                heap.refresh_cached_handles();
                let _ = heap.heap.try_shrink();
                return Ok(recycled);
            }
        }
        heap.heap
            .begin_collection(&heap.roots)
            .map_err(|_| STATUS_INVALID_ROOT)?
    };
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let finished = {
            let heap = unsafe { &mut *pointer };
            heap.heap
                .collect_chunk_recycling(&heap.roots, &mut collection, recycle_len, &mut recycled)
                .is_some()
        };
        if finished {
            let heap = unsafe { &mut *pointer };
            heap.refresh_cached_handles();
            let _ = heap.heap.try_shrink();
            return Ok(recycled);
        }
    }
}

pub(super) unsafe fn allocate_managed(
    context: &mut ScalarContext,
    layout: RecordLayout,
    values: &[RecordValue],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            if cursor != 0 {
                crate::execution::runtime_checkpoint(context, false)?;
            }
            match unsafe { &mut *pointer }
                .heap
                .allocate_chunk(layout, values, &mut cursor)
            {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if attempt == 0 {
            unsafe { collect_managed(context) }?;
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}
