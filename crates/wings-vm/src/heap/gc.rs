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
        for reference in roots.slots[..roots.count].iter().flatten() {
            self.validate(*reference)?;
        }
        Ok(Collection {
            phase: CollectionPhase::Clear,
            cursor: 0,
            pending: 0,
            before: self.allocated,
            retained: 0,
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
            CollectionPhase::Clear => {
                if collection.cursor == 0 {
                    for slot in &mut self.spare_buffers {
                        if let Some(mut extra) = slot.take() {
                            if let SlotExtra::Buffer(ref mut spare) = *extra {
                                if recycled.is_none()
                                    && recycle_len != 0
                                    && spare.is_owned_with_capacity(recycle_len)
                                    && spare._charge.amount().bytes == recycle_len as u64
                                {
                                    spare.clear_if_owned();
                                    spare.heap = self.identity;
                                    if let SlotExtra::Buffer(buf) =
                                        std::mem::replace(&mut *extra, SlotExtra::Empty)
                                    {
                                        *recycled = Some(buf);
                                        if self.spare_box.is_none() {
                                            self.spare_box = Some(extra);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if recycle_len == 0 {
                        self.spare_box = None;
                    }
                }
                let end = (collection.cursor + WORK_CHUNK).min(self.slots.len());
                for slot in &mut self.slots[collection.cursor..end] {
                    slot.marked = false;
                }
                collection.cursor = end;
                if end == self.slots.len() {
                    collection.phase = CollectionPhase::Roots;
                    collection.cursor = 0;
                }
            }
            CollectionPhase::Roots => {
                let end = (collection.cursor + WORK_CHUNK).min(roots.count);
                for reference in roots.slots[collection.cursor..end].iter().flatten() {
                    self.mark(reference.slot as usize, &mut collection.pending);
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
                    let slot = &self.slots[usize::from(self.worklist[collection.pending])];
                    if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
                        continue;
                    }
                    let schema = self.schemas[usize::from(slot.layout)];
                    let mut fields = [0; MAX_FIELDS];
                    for (index, field) in fields.iter_mut().enumerate().take(schema.count) {
                        *field = slot.field(index);
                    }
                    for (ty, value) in schema.fields[..schema.count].iter().zip(fields) {
                        if *ty == FieldType::Ref {
                            let reference = self.decode_reference(value);
                            self.mark(reference.slot as usize, &mut collection.pending);
                        }
                    }
                }
                if collection.pending == 0 {
                    collection.phase = CollectionPhase::Sweep;
                }
            }
            CollectionPhase::Sweep => {
                let end = (collection.cursor + WORK_CHUNK).min(self.slots.len());
                let mut reclaimed_charge: Option<Reservation> = None;
                for (index, slot) in self.slots[collection.cursor..end].iter_mut().enumerate() {
                    if slot.occupied && slot.marked {
                        collection.retained += 1;
                        slot.marked = false;
                    } else if slot.occupied {
                        if let Some(mut extra) = slot.extra.take() {
                            if matches!(extra.as_ref(), SlotExtra::Overflow(_))
                                && self.spare_overflow.is_none()
                            {
                                self.spare_overflow = Some(extra);
                            } else if let SlotExtra::Buffer(ref mut buffer) = *extra {
                                if recycled.is_none()
                                    && recycle_len != 0
                                    && buffer.is_owned_with_capacity(recycle_len)
                                    && buffer._charge.amount().bytes == recycle_len as u64
                                {
                                    self.buffer_bytes -= buffer._charge.amount().bytes;
                                    buffer.clear_if_owned();
                                    buffer.heap = self.identity;
                                    if let SlotExtra::Buffer(buf) =
                                        std::mem::replace(&mut *extra, SlotExtra::Empty)
                                    {
                                        *recycled = Some(buf);
                                        if self.spare_box.is_none() {
                                            self.spare_box = Some(extra);
                                        }
                                    }
                                } else if let SlotExtra::Buffer(buffer) =
                                    std::mem::replace(&mut *extra, SlotExtra::Empty)
                                {
                                    let ByteBuffer {
                                        storage,
                                        heap: _,
                                        _charge: charge,
                                    } = buffer;
                                    self.buffer_bytes -= charge.amount().bytes;
                                    drop(storage);
                                    match &mut reclaimed_charge {
                                        Some(combined) => combined.merge(charge),
                                        None => reclaimed_charge = Some(charge),
                                    }
                                }
                            } else if let SlotExtra::Overflow(overflow) = *extra {
                                self.overflow_bytes -= OVERFLOW_FIELD_BYTES;
                                let OverflowFields { data: _, _charge } = overflow;
                                match &mut reclaimed_charge {
                                    Some(combined) => combined.merge(_charge),
                                    None => reclaimed_charge = Some(_charge),
                                }
                            }
                        }
                        let slot_index = collection.cursor + index;
                        slot.occupied = false;
                        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
                        self.allocated -= 1;
                        if slot.generation == 0 {
                            self.retired += 1;
                        } else {
                            self.free_bits[slot_index >> 6] |= 1u64 << (slot_index & 63);
                            self.free_hint = self.free_hint.min(slot_index);
                        }
                    }
                }
                drop(reclaimed_charge);
                collection.cursor = end;
                if end == self.slots.len() {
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

    pub(super) fn mark(&mut self, index: usize, pending: &mut usize) {
        if !self.slots[index].marked {
            self.slots[index].marked = true;
            self.worklist[*pending] = index as u16;
            *pending += 1;
        }
    }

    #[inline]
    pub(crate) fn has_spare_buffers(&self) -> bool {
        self.spare_buffers.iter().any(Option::is_some)
    }

    pub(crate) fn drop_spare_buffer(&mut self) {
        for slot in &mut self.spare_buffers {
            *slot = None;
        }
        self.spare_box = None;
        if let Some(overflow) = self.spare_overflow.take() {
            self.overflow_bytes -= OVERFLOW_FIELD_BYTES;
            drop(overflow);
        }
    }

    pub(super) fn push_spare_buffer(&mut self, mut extra: Box<SlotExtra>) {
        let SlotExtra::Buffer(ref mut buffer) = *extra else {
            return;
        };
        if buffer._charge.amount().bytes == 0 || !buffer.clear_if_owned() {
            return;
        }
        buffer.heap = self.identity;
        for slot in &mut self.spare_buffers {
            if slot.is_none() {
                *slot = Some(extra);
                return;
            }
        }
        // Pool is full: evict oldest slot (FIFO) and append the newly recycled buffer.
        self.spare_buffers[0] = None;
        self.spare_buffers.rotate_left(1);
        self.spare_buffers[SPARE_BUFFER_SLOTS - 1] = Some(extra);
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
        for slot in &mut self.spare_buffers {
            let matches = slot.as_deref().is_some_and(|extra| match extra {
                SlotExtra::Buffer(buf) => {
                    buf.is_owned_with_capacity(length) && buf._charge.amount().bytes == wanted_bytes
                }
                _ => false,
            });
            if matches {
                let mut extra = slot.take()?;
                if let SlotExtra::Buffer(mut buf) = std::mem::replace(&mut *extra, SlotExtra::Empty)
                {
                    if self.spare_box.is_none() {
                        self.spare_box = Some(extra);
                    }
                    buf.clear_if_owned();
                    buf.heap = self.identity;
                    return Some(buf);
                }
            }
        }
        None
    }

    pub(crate) fn try_recycle_sole_leaf(&mut self, old_ref: HeapRef, new_ref: HeapRef) {
        if self.allocated != 2 || old_ref == new_ref {
            return;
        }
        let old_idx = old_ref.slot as usize;
        let new_idx = new_ref.slot as usize;
        let old_layout = match self.slots.get(old_idx) {
            Some(s) if s.occupied && s.generation == old_ref.generation => s.layout,
            _ => return,
        };
        let new_layout = match self.slots.get(new_idx) {
            Some(s) if s.occupied && s.generation == new_ref.generation => s.layout,
            _ => return,
        };
        if !self.layout_is_leaf(old_layout) || !self.layout_is_leaf(new_layout) {
            return;
        }
        if let Some(extra) = self.slots[old_idx].extra.take() {
            match extra.as_ref() {
                SlotExtra::Overflow(_) if self.spare_overflow.is_none() => {
                    self.spare_overflow = Some(extra);
                }
                SlotExtra::Buffer(buffer) => {
                    self.buffer_bytes -= buffer._charge.amount().bytes;
                    self.push_spare_buffer(extra);
                }
                SlotExtra::Overflow(_) => {
                    self.overflow_bytes -= OVERFLOW_FIELD_BYTES;
                    drop(extra);
                }
                SlotExtra::Empty => {}
            }
        }
        let retired = {
            let slot = &mut self.slots[old_idx];
            slot.occupied = false;
            slot.marked = false;
            slot.generation = slot.generation.checked_add(1).unwrap_or(0);
            slot.generation == 0
        };
        self.allocated -= 1;
        if retired {
            self.retired += 1;
        } else {
            self.mark_slot_free(old_idx);
            self.free_hint = self.free_hint.min(old_idx);
        }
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
        let shared = {
            let buffer = self.slots[reference.slot as usize]
                .buffer_mut()
                .ok_or_else(|| "missing occupied byte buffer".to_string())?;
            if buffer.len() < SHARED_BYTES_THRESHOLD {
                return Ok(None);
            }
            buffer.promote_shared()
        };
        self.slots[reference.slot as usize].inline_fields =
            [shared.as_ptr() as usize as u64, shared.len() as u64];
        Ok(Some(shared))
    }

    pub(crate) fn bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        let slot = self.validate(reference)?;
        if slot.layout != BYTES_LAYOUT {
            return Err("expected a byte buffer".into());
        }
        Ok(slot
            .buffer_ref()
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
        let buf_bytes = data._charge.amount().bytes;
        let buf = buffer.take().ok_or("missing byte buffer")?;
        let (data_ptr, data_len) = {
            let slice = buf.as_slice();
            (slice.as_ptr() as usize as u64, slice.len() as u64)
        };
        let boxed = match self.spare_box.take() {
            Some(mut carrier) => {
                *carrier = SlotExtra::Buffer(buf);
                carrier
            }
            None => try_box(SlotExtra::Buffer(buf))?,
        };
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [data_ptr, data_len];
            slot.extra = Some(boxed);
            slot.layout = BYTES_LAYOUT;
            slot.occupied = true;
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

    pub(crate) fn string_bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        let slot = self.validate(reference)?;
        if slot.layout != STRING_LAYOUT {
            return Err("expected a UTF-8 string".into());
        }
        Ok(slot
            .buffer_ref()
            .ok_or_else(|| "missing occupied string buffer".to_string())?
            .as_slice())
    }

    pub(crate) fn allocate_string_chunk(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        let reference = self.allocate_bytes_chunk(buffer, cursor)?;
        if let Some(reference) = reference {
            self.slots[reference.slot as usize].layout = STRING_LAYOUT;
        }
        Ok(reference)
    }
}
