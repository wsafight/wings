use super::*;

impl RecordHeap {
    pub fn collect(&mut self, roots: &ShadowRoots) -> Result<CollectionStats, String> {
        let mut collection = self.begin_collection(roots)?;
        loop {
            if let Some(stats) = self.collect_chunk(roots, &mut collection) {
                return Ok(stats);
            }
        }
    }

    pub(crate) fn begin_collection(&self, roots: &ShadowRoots) -> Result<Collection, String> {
        if roots.heap != self.identity {
            return Err("shadow roots belong to a different heap".into());
        }
        for &encoded in &roots.slots[..roots.count] {
            if encoded != 0 {
                self.import_reference(encoded)?;
            }
        }
        Ok(Collection {
            phase: CollectionPhase::Roots,
            cursor: 0,
            pending: 0,
            before: self.allocated,
            retained: 0,
            mark_bits: [0; MARK_BITMAP_WORDS],
        })
    }

    pub(crate) fn collect_chunk(
        &mut self,
        roots: &ShadowRoots,
        collection: &mut Collection,
    ) -> Option<CollectionStats> {
        self.collect_chunk_recycling(roots, collection, 0, &mut None)
    }

    pub(crate) fn collect_chunk_recycling(
        &mut self,
        roots: &ShadowRoots,
        collection: &mut Collection,
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Option<CollectionStats> {
        match collection.phase {
            CollectionPhase::Roots => {
                if collection.cursor == 0 {
                    if recycled.is_none() && recycle_len != 0 {
                        if let Some(pos) = self.spare_buffers.iter().position(|spare| {
                            spare.is_owned_with_capacity(recycle_len)
                                && u64::from(spare.charged_bytes) == recycle_len as u64
                        }) {
                            let mut spare = self.spare_buffers.swap_remove(pos);
                            spare.clear_if_owned();
                            *recycled = Some(spare.into_byte_buffer(self.identity, &self.account));
                        }
                    }
                    // Secure the worklist before draining spare buffers: the
                    // worklist is a native allocation unaffected by account
                    // refunds, so draining first cannot help it succeed, and
                    // an abort would otherwise throw away the recycled buffers
                    // for a collection that never ran.
                    let cap = self.slots.len();
                    if roots.count > 0 && self.worklist.as_ref().is_none_or(|w| w.len() < cap) {
                        match allocate_array(cap, 0u16) {
                            Ok(worklist) => self.worklist = Some(worklist),
                            Err(_) => {
                                return Some(CollectionStats {
                                    before: collection.before,
                                    retained: collection.before,
                                    reclaimed: 0,
                                });
                            }
                        }
                    }
                    let mut spare_bytes = 0u64;
                    for spare in self.spare_buffers.drain(..) {
                        spare_bytes += u64::from(spare.charged_bytes);
                    }
                    self.account.refund_bytes(spare_bytes);
                }
                let end = (collection.cursor + WORK_CHUNK).min(roots.count);
                for &encoded in &roots.slots[collection.cursor..end] {
                    if encoded != 0 {
                        self.mark(
                            encoded as u32 as usize,
                            &mut collection.mark_bits,
                            &mut collection.pending,
                        );
                    }
                }
                collection.cursor = end;
                if end == roots.count {
                    collection.phase = CollectionPhase::Trace;
                    collection.cursor = 0;
                }
            }
            CollectionPhase::Trace => {
                for _ in 0..WORK_CHUNK {
                    if collection.pending == 0 {
                        break;
                    }
                    collection.pending -= 1;
                    let slot_index = usize::from(
                        self.worklist.as_deref().expect("gc worklist")[collection.pending],
                    );
                    let slot = &self.slots[slot_index];
                    if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
                        continue;
                    }
                    let schema = self.schemas[usize::from(slot.layout)];
                    let mut fields = [0; MAX_FIELDS];
                    for (index, field) in fields.iter_mut().enumerate().take(schema.count) {
                        *field = self.slot_field(slot, index);
                    }
                    for (ty, value) in schema.fields[..schema.count].iter().zip(fields) {
                        if *ty == FieldType::Ref {
                            let reference = self.decode_reference(value);
                            self.mark(
                                reference.slot as usize,
                                &mut collection.mark_bits,
                                &mut collection.pending,
                            );
                        }
                    }
                }
                if collection.pending == 0 {
                    collection.phase = CollectionPhase::Sweep;
                    collection.cursor = 0;
                }
            }
            CollectionPhase::Sweep => {
                let mut word_index = collection.cursor;
                let total_words = self.free_bits.len();
                let mut reclaimed_bytes = 0u64;
                // Skip up to 8 completely empty words per chunk to avoid
                // redundant checkpoint round-trips on sparse heaps.
                let mut skipped_empty = 0usize;
                while word_index < total_words && skipped_empty < 8 {
                    let base = word_index * 64;
                    let count = self.slots.len().saturating_sub(base).min(64);
                    let valid_mask = if count == 64 {
                        u64::MAX
                    } else {
                        (1u64 << count) - 1
                    };
                    let occupied_approx = (!self.free_bits.as_slice()[word_index]) & valid_mask;
                    if occupied_approx == 0 {
                        word_index += 1;
                        skipped_empty += 1;
                        continue;
                    }
                    let marked = collection.mark_bits[word_index];
                    let survived = occupied_approx & marked;
                    collection.retained += survived.count_ones() as usize;
                    self.nursery.promote_word(word_index, survived);
                    let mut dead = occupied_approx & !marked;
                    while dead != 0 {
                        let bit = dead.trailing_zeros() as usize;
                        dead &= dead - 1;
                        let slot_index = base + bit;
                        let slot = &mut self.slots[slot_index];
                        if !slot.occupied {
                            continue;
                        }
                        let extra = std::mem::replace(&mut slot.extra, SlotExtraHandle::NONE);
                        if let Some(overflow_idx) = extra.overflow_index() {
                            if let Some(pool) = self.overflow.as_mut() {
                                pool.free_entry(overflow_idx);
                            }
                        } else if let Some(buf_idx) = extra.buffer_index() {
                            if let Some(mut buffer) = self.buffers.remove(buf_idx) {
                                let buf_bytes = u64::from(buffer.charged_bytes);
                                self.buffer_bytes -= buf_bytes;
                                if recycled.is_none()
                                    && recycle_len != 0
                                    && buffer.is_owned_with_capacity(recycle_len)
                                    && buf_bytes == recycle_len as u64
                                {
                                    buffer.clear_if_owned();
                                    *recycled =
                                        Some(buffer.into_byte_buffer(self.identity, &self.account));
                                } else {
                                    drop(buffer.storage);
                                    reclaimed_bytes += buf_bytes;
                                }
                            }
                        }
                        slot.occupied = false;
                        slot.unique = 0;
                        self.nursery.clear_old(word_index, bit);
                        slot.generation =
                            advance_generation(slot.generation, self.wrap_generations);
                        self.allocated -= 1;
                        if slot.generation == 0 {
                            self.retired += 1;
                        } else {
                            self.free_bits.as_mut_slice()[word_index] |= 1u64 << bit;
                            self.free_hint = self.free_hint.min(slot_index);
                        }
                    }
                    word_index += 1;
                    break;
                }
                collection.cursor = word_index;
                self.account.refund_bytes(reclaimed_bytes);
                if collection.cursor >= total_words {
                    if let Some(pool) = self.overflow.as_mut() {
                        let max_spare = usize::from(pool.live_count() > 0);
                        if pool.compact(&mut self.slots, max_spare) {
                            self.overflow = None;
                        }
                    }
                    if self.buffers.is_empty() {
                        self.buffers = BufferStorage::Empty;
                    }
                    self.collections = self.collections.saturating_add(1);
                    return Some(CollectionStats {
                        before: collection.before,
                        retained: collection.retained,
                        reclaimed: collection.before - collection.retained,
                    });
                }
            }
        }
        None
    }

    pub(super) fn mark(
        &mut self,
        index: usize,
        mark_bits: &mut [u64; MARK_BITMAP_WORDS],
        pending: &mut usize,
    ) {
        let word = index >> 6;
        let bit = 1u64 << (index & 63);
        if (mark_bits[word] & bit) == 0 {
            mark_bits[word] |= bit;
            self.slots[index].unique = 0;
            if let Some(worklist) = self.worklist.as_deref_mut() {
                worklist[*pending] = index as u16;
                *pending += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn has_worklist(&self) -> bool {
        self.worklist.is_some()
    }

    #[inline]
    pub(crate) fn drop_worklist(&mut self) {
        self.worklist = None;
    }

    #[inline]
    pub(crate) fn has_spare_buffers(&self) -> bool {
        !self.spare_buffers.is_empty() || self.buffers.has_spare()
    }

    pub(crate) fn drop_spare_buffer(&mut self) {
        let mut spare_bytes = 0u64;
        for spare in self.spare_buffers.drain(..) {
            spare_bytes += u64::from(spare.charged_bytes);
        }
        self.spare_buffers.shrink_to_fit();
        self.account.refund_bytes(spare_bytes);
        if let Some(pool) = self.overflow.as_mut() {
            if pool.compact(&mut self.slots, 0) {
                self.overflow = None;
            }
        }
        self.buffers.compact(&mut self.slots);
    }

    pub(super) fn push_spare_buffer(&mut self, mut buffer: StoredBuffer) {
        if buffer.charged_bytes == 0 || !buffer.clear_if_owned() {
            self.account.refund_bytes(u64::from(buffer.charged_bytes));
            return;
        }
        if self.spare_buffers.len() == SPARE_BUFFER_SLOTS {
            // Pool is full: evict oldest slot (FIFO) and append the newly recycled buffer.
            let evicted = self.spare_buffers.remove(0);
            self.account.refund_bytes(u64::from(evicted.charged_bytes));
        }
        self.spare_buffers.push(buffer);
    }

    pub(super) fn layout_is_leaf(&self, layout: u16) -> bool {
        if matches!(layout, BYTES_LAYOUT | STRING_LAYOUT) {
            return true;
        }
        let index = usize::from(layout);
        index < self.layout_count
            && !self.schemas[index].fields[..self.schemas[index].count].contains(&FieldType::Ref)
    }

    pub(crate) fn take_spare_bytes(&mut self, length: usize) -> Option<ByteBuffer> {
        if length == 0 {
            return None;
        }
        let wanted_bytes = length as u64;
        let pos = self.spare_buffers.iter().position(|buf| {
            buf.is_owned_with_capacity(length) && u64::from(buf.charged_bytes) == wanted_bytes
        })?;
        let mut buf = self.spare_buffers.remove(pos);
        buf.clear_if_owned();
        Some(buf.into_byte_buffer(self.identity, &self.account))
    }

    pub(crate) fn prepare_bytes(&self, length: usize) -> Result<ByteBuffer, String> {
        if length > MAX_BYTES {
            return Err(crate::VmError::ByteBufferTooLarge.into());
        }
        let charge = self.account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)
            .map_err(|error| error.to_string())?;
        if data.capacity() != length {
            return Err("allocator changed byte buffer capacity".into());
        }
        Ok(ByteBuffer {
            storage: ByteStorage::Owned(data),
            heap: self.identity,
            _charge: charge,
        })
    }

    pub(crate) fn prepare_shared_bytes(&self, shared: Arc<[u8]>) -> Result<ByteBuffer, String> {
        let length = shared.len();
        if length > MAX_BYTES {
            return Err(crate::VmError::ByteBufferTooLarge.into());
        }
        let charge = self.account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        Ok(ByteBuffer {
            storage: ByteStorage::Shared(shared),
            heap: self.identity,
            _charge: charge,
        })
    }

    pub(crate) fn share_bytes(
        &mut self,
        reference: HeapRef,
        is_string: bool,
    ) -> Result<Option<Arc<[u8]>>, String> {
        let slot = self.validate(reference)?;
        let expected = if is_string {
            STRING_LAYOUT
        } else {
            BYTES_LAYOUT
        };
        if slot.layout != expected {
            return Err(if is_string {
                "expected a UTF-8 string".into()
            } else {
                "expected a byte buffer".into()
            });
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        let (shared, excess) = {
            let buffer = self
                .buffers
                .get_mut(buf_idx)
                .ok_or_else(|| "missing occupied byte buffer".to_string())?;
            if buffer.len() < SHARED_BYTES_THRESHOLD {
                return Ok(None);
            }
            let shared = buffer.promote_shared();
            let excess = u64::from(buffer.charged_bytes).saturating_sub(shared.len() as u64);
            if excess > 0 {
                buffer.charged_bytes = shared.len() as u32;
            }
            (shared, excess)
        };
        if excess > 0 {
            self.buffer_bytes -= excess;
            self.account.refund_bytes(excess);
        }
        self.slots[reference.slot as usize].inline_fields[0] = shared.as_ptr() as usize as u64;
        self.slots[reference.slot as usize].unique = 0;
        Ok(Some(shared))
    }

    pub(crate) fn try_replace_bytes_in_place(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: usize,
        value: u64,
    ) -> Option<[u8; 8]> {
        let slot = self.validate(reference).ok()?;
        if slot.layout != BYTES_LAYOUT {
            return None;
        }
        if slot.unique == 0 {
            return None;
        }
        let buf_idx = slot.extra.buffer_index()?;
        let buffer = self.buffers.get_mut(buf_idx)?;
        let ByteStorage::Owned(vec) = &mut buffer.storage else {
            return None;
        };
        if width == 0 || width > 8 {
            return None;
        }
        let end = offset.checked_add(width)?;
        if end > vec.len() {
            return None;
        }
        let mut saved = [0u8; 8];
        saved[..width].copy_from_slice(&vec[offset..end]);
        // Writes follow the big-endian contract of i64_at/set_i64: the value's
        // low `width` bytes, most significant first. Widths 2–7 previously
        // wrote only the single lowest byte while the restore path copied all
        // `width` bytes back.
        vec[offset..end].copy_from_slice(&value.to_be_bytes()[8 - width..]);
        Some(saved)
    }

    pub(crate) fn restore_bytes_in_place(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: usize,
        saved: &[u8; 8],
    ) {
        let Ok(slot) = self.validate(reference) else {
            return;
        };
        if slot.layout != BYTES_LAYOUT {
            return;
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return;
        };
        let Some(buffer) = self.buffers.get_mut(buf_idx) else {
            return;
        };
        if let ByteStorage::Owned(vec) = &mut buffer.storage {
            if let Some(target) = vec.get_mut(offset..offset + width) {
                target.copy_from_slice(&saved[..width]);
            }
        }
    }

    pub(crate) fn bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        let slot = self.validate(reference)?;
        if slot.layout != BYTES_LAYOUT {
            return Err("expected a byte buffer".into());
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        Ok(self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied byte buffer".to_string())?
            .as_slice())
    }

    pub(crate) fn allocate_bytes_chunk(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        let data = buffer.as_ref().ok_or("missing byte buffer")?;
        if data.heap != self.identity {
            return Err("byte buffer belongs to a different heap".into());
        }
        if data.len() as u64 != data._charge.amount().bytes {
            return Err("incomplete byte buffer".into());
        }
        let is_owned = matches!(data.storage, ByteStorage::Owned(_));
        let end = (*cursor + WORK_CHUNK).min(self.slots.len());
        let index = match self.find_free_slot(*cursor, end) {
            Some(index) => index,
            None => {
                *cursor = end;
                if end == self.slots.len() {
                    if self.slots.len() < self.max_capacity {
                        self.grow()?;
                        self.find_free_slot(0, self.slots.len())
                            .ok_or(crate::VmError::HeapCapacityExhausted)?
                    } else {
                        return Err(crate::VmError::HeapCapacityExhausted.into());
                    }
                } else {
                    return Ok(None);
                }
            }
        };
        let buf = buffer.take().ok_or("missing byte buffer")?;
        let (data_ptr, data_len) = {
            let slice = buf.as_slice();
            (slice.as_ptr() as usize as u64, slice.len() as u64)
        };
        let (buf_index, buf_bytes) = self.buffers.insert(buf)?;
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [data_ptr, data_len];
            slot.extra = SlotExtraHandle::buffer(buf_index);
            slot.layout = BYTES_LAYOUT;
            slot.occupied = true;
            slot.unique = u8::from(is_owned);
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.buffer_bytes += buf_bytes;
        self.allocated += 1;
        if self.free_hint == index {
            self.free_hint = index + 1;
        }
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }

    #[inline]
    pub(crate) fn pack_string_meta(byte_len: usize, char_len: usize) -> u64 {
        debug_assert!(char_len <= byte_len);
        ((char_len as u64) << 32) | (byte_len as u64)
    }

    pub(crate) fn string_bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        Ok(self.string_view(reference)?.0)
    }

    #[inline]
    pub(crate) fn string_char_len(&self, reference: HeapRef) -> Result<usize, String> {
        let slot = self.validate(reference)?;
        if slot.layout != STRING_LAYOUT {
            return Err("expected a UTF-8 string".into());
        }
        if slot.extra.buffer_index().is_none() {
            return Err("missing occupied string buffer".into());
        }
        Ok((slot.inline_fields[1] >> 32) as usize)
    }

    #[inline]
    pub(crate) fn string_view(&self, reference: HeapRef) -> Result<(&[u8], usize), String> {
        let slot = self.validate(reference)?;
        if slot.layout != STRING_LAYOUT {
            return Err("expected a UTF-8 string".into());
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied string buffer".to_string())?;
        let bytes = self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied string buffer".to_string())?
            .as_slice();
        let char_len = (slot.inline_fields[1] >> 32) as usize;
        Ok((bytes, char_len))
    }

    pub(crate) fn allocate_string_chunk(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        char_len: usize,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        let reference = self.allocate_bytes_chunk(buffer, cursor)?;
        if let Some(reference) = reference {
            let slot = &mut self.slots[reference.slot as usize];
            let byte_len = slot.inline_fields[1] as usize;
            slot.inline_fields[1] = Self::pack_string_meta(byte_len, char_len);
            slot.layout = STRING_LAYOUT;
        }
        Ok(reference)
    }
}
