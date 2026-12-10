use super::*;

impl RecordHeap {
    pub fn grow(&mut self) -> Result<usize, String> {
        let old_cap = self.slots.len();
        if old_cap >= self.max_capacity {
            return Err(crate::VmError::HeapCapacityExhausted.into());
        }
        let new_cap = (old_cap.saturating_mul(2)).min(self.max_capacity);
        let old_bytes = Self::table_bytes(old_cap, self.schemas.owned_len());
        let new_bytes = Self::table_bytes(new_cap, self.schemas.owned_len());
        let delta_bytes = new_bytes.saturating_sub(old_bytes) as u64;
        let delta_charge = self.account.reserve(Resources {
            bytes: delta_bytes,
            ..Resources::default()
        })?;

        let mut new_slots = Vec::new();
        new_slots
            .try_reserve_exact(new_cap)
            .map_err(|error| error.to_string())?;
        let mut new_free_bits = FreeBits::new_all_free(new_cap)?;
        {
            let dst = new_free_bits.as_mut_slice();
            let src = self.free_bits.as_slice();
            dst[..src.len()].copy_from_slice(src);
            // Set newly added bits in the partial old tail word (if any).
            let old_tail = old_cap & 63;
            if old_tail != 0 {
                let tail_word = old_cap >> 6;
                let new_bits_in_word = if (new_cap >> 6) == tail_word {
                    ((1u64 << (new_cap & 63)) - 1) & !((1u64 << old_tail) - 1)
                } else {
                    !((1u64 << old_tail) - 1)
                };
                dst[tail_word] |= new_bits_in_word;
            }
        }
        // Prepare every fallible side table before touching the live heap.
        // A failed growth therefore leaves slots, bitmaps, and charging intact.
        let new_old_bits = self.nursery.prepare_grow(new_cap)?;

        let old_slots = std::mem::take(&mut self.slots);
        new_slots.extend(old_slots.into_vec());
        new_slots.resize_with(new_cap, Slot::empty);

        self.slots = new_slots.into_boxed_slice();
        self.worklist = None;
        self.free_bits = new_free_bits;
        self.nursery.replace_bits(new_old_bits);
        self.table_charged_bytes +=
            u32::try_from(delta_charge.into_raw_bytes()).expect("record heap table delta fits");
        self.free_hint = self.free_hint.min(old_cap);
        self.hibernate_needed = true;
        Ok(new_cap)
    }

    pub fn try_shrink(&mut self) -> Result<bool, String> {
        let old_cap = self.slots.len();
        if old_cap <= self.min_capacity {
            return Ok(false);
        }
        let target_cap = (old_cap / 2).max(self.min_capacity);
        if target_cap >= old_cap {
            return Ok(false);
        }
        let upper_clean = self.slots[target_cap..]
            .iter()
            .all(|s| !s.occupied && s.generation != 0 && s.extra.is_none());
        if !upper_clean {
            return Ok(false);
        }

        let new_bytes = Self::table_bytes(target_cap, self.schemas.owned_len()) as u64;
        let mut new_slots = Vec::new();
        new_slots
            .try_reserve_exact(target_cap)
            .map_err(|error| error.to_string())?;
        let new_bitmap_words = target_cap.div_ceil(64);
        let mut new_free_bits = FreeBits::new_zeroed(target_cap)?;
        {
            let dst = new_free_bits.as_mut_slice();
            dst.copy_from_slice(&self.free_bits.as_slice()[..new_bitmap_words]);
            let tail_bits = target_cap & 63;
            if tail_bits != 0 {
                dst[new_bitmap_words - 1] &= (1u64 << tail_bits) - 1;
            }
        }
        let new_old_bits = self.nursery.prepare_shrink(target_cap)?;

        let old_slots = std::mem::take(&mut self.slots);
        new_slots.extend(old_slots.into_vec().into_iter().take(target_cap));

        self.slots = new_slots.into_boxed_slice();
        self.worklist = None;
        self.free_bits = new_free_bits;
        self.nursery.replace_bits(new_old_bits);
        self.free_hint = self.free_hint.min(target_cap);
        self.drop_spare_buffer();

        // Refund excess capacity atomically without releasing-and-reacquiring quota.
        let refund = u64::from(self.table_charged_bytes).saturating_sub(new_bytes);
        self.account.refund_bytes(refund);
        self.table_charged_bytes =
            u32::try_from(new_bytes).expect("record heap table bytes fits in u32");
        Ok(true)
    }

    pub fn register_layout(&mut self, fields: &[FieldType]) -> Result<RecordLayout, String> {
        if fields.len() > MAX_FIELDS {
            return Err("record layout exceeds eight fields".into());
        }
        if let Some(index) = self.schemas.as_slice()[..self.layout_count]
            .iter()
            .position(|schema| schema.fields[..schema.count] == *fields)
        {
            return Ok(RecordLayout {
                heap: self.identity,
                index: index as u16,
            });
        }
        self.register_distinct_layout(fields)
    }

    pub(crate) fn register_distinct_layout(
        &mut self,
        fields: &[FieldType],
    ) -> Result<RecordLayout, String> {
        if fields.len() > MAX_FIELDS {
            return Err("record layout exceeds eight fields".into());
        }
        let SchemaTable::Owned(schemas) = &mut self.schemas else {
            return Err("shared record schema table is read-only".into());
        };
        if self.layout_count == schemas.len() {
            return Err("record layout capacity exhausted".into());
        }
        let index = self.layout_count;
        schemas[index].fields[..fields.len()].copy_from_slice(fields);
        schemas[index].count = fields.len();
        self.layout_count += 1;
        Ok(RecordLayout {
            heap: self.identity,
            index: index as u16,
        })
    }

    pub fn allocate(
        &mut self,
        layout: RecordLayout,
        values: &[RecordValue],
    ) -> Result<HeapRef, String> {
        let mut cursor = 0;
        loop {
            if let Some(reference) = self.allocate_chunk(layout, values, &mut cursor)? {
                return Ok(reference);
            }
        }
    }

    #[inline]
    pub(super) fn mark_slot_occupied(&mut self, index: usize) {
        self.free_bits.as_mut_slice()[index >> 6] &= !(1u64 << (index & 63));
    }

    #[inline]
    pub(super) fn mark_slot_free(&mut self, index: usize) {
        self.free_bits.as_mut_slice()[index >> 6] |= 1u64 << (index & 63);
    }

    #[inline]
    pub(super) fn find_free_slot(&self, start: usize, end: usize) -> Option<usize> {
        let bits = self.free_bits.as_slice();
        if start == 0 {
            if self.free_hint < self.slots.len()
                && (bits[self.free_hint >> 6] & (1u64 << (self.free_hint & 63))) != 0
            {
                return Some(self.free_hint);
            }
            for (word_idx, &word) in bits.iter().enumerate() {
                if word != 0 {
                    return Some((word_idx << 6) + word.trailing_zeros() as usize);
                }
            }
            return None;
        }
        let mut idx = start;
        while idx < end {
            let word_idx = idx >> 6;
            let bit = idx & 63;
            let width = (end - idx).min(64 - bit);
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << bit
            };
            let masked = bits[word_idx] & mask;
            if masked != 0 {
                return Some((word_idx << 6) + masked.trailing_zeros() as usize);
            }
            idx += width;
        }
        None
    }

    pub(crate) fn allocate_chunk(
        &mut self,
        layout: RecordLayout,
        values: &[RecordValue],
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        let schema = *self.schema(layout)?;
        if values.len() != schema.count {
            return Err("record field count mismatch".into());
        }
        let mut fields = [0; MAX_FIELDS];
        for (index, (ty, value)) in schema.fields[..schema.count].iter().zip(values).enumerate() {
            fields[index] = match (ty, value) {
                (FieldType::Int, RecordValue::Int(value)) => *value as u64,
                (FieldType::Bool, RecordValue::Bool(value)) => u64::from(*value),
                (FieldType::Unit, RecordValue::Unit) => 0,
                (FieldType::Ref, RecordValue::Ref(reference)) => {
                    self.validate(*reference)?;
                    (u64::from(reference.generation) << 32) | u64::from(reference.slot)
                }
                _ => return Err("record field type mismatch".into()),
            };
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
        let overflow_index = if schema.count > INLINE_RECORD_FIELDS {
            Some(self.allocate_overflow_entry()?)
        } else {
            None
        };
        for value in values {
            if let RecordValue::Ref(child) = value {
                self.slots[child.slot as usize].unique = 0;
            }
        }
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields
                .copy_from_slice(&fields[..INLINE_RECORD_FIELDS]);
            if let Some(overflow_idx) = overflow_index {
                self.overflow
                    .as_mut()
                    .expect("overflow pool initialized")
                    .get_mut(overflow_idx)
                    .copy_from_slice(&fields[INLINE_RECORD_FIELDS..]);
                slot.extra = SlotExtraHandle::overflow(overflow_idx);
            } else {
                slot.extra = SlotExtraHandle::NONE;
            }
            slot.layout = layout.index;
            slot.occupied = true;
            slot.unique = u8::from(
                overflow_index.is_none() && layout.index != wings_abi::HEAP_LAYOUT_EMPTY_LIST,
            );
            slot.generation
        };
        self.mark_slot_occupied(index);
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

    pub fn get(&self, reference: HeapRef, field: usize) -> Result<RecordValue, String> {
        let slot = self.validate(reference)?;
        if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
            return Err("byte buffer is not a record".into());
        }
        let schema = &self.schemas[usize::from(slot.layout)];
        if field >= schema.count {
            return Err("record field index out of bounds".into());
        }
        let value = self.slot_field(slot, field);
        Ok(match schema.fields[field] {
            FieldType::Int => RecordValue::Int(value as i64),
            FieldType::Bool => RecordValue::Bool(value != 0),
            FieldType::Unit => RecordValue::Unit,
            FieldType::Ref => RecordValue::Ref(self.decode_reference(value)),
        })
    }

    pub(crate) fn has_layout(
        &self,
        reference: HeapRef,
        layout: RecordLayout,
    ) -> Result<bool, String> {
        self.schema(layout)?;
        Ok(self.validate(reference)?.layout == layout.index)
    }

    #[inline]
    pub(crate) fn inline_state_raw(&mut self) -> (*mut u8, *mut u64, u32, u32) {
        (
            self.slots.as_mut_ptr().cast::<u8>(),
            self.free_bits.as_mut_ptr(),
            self.slots.len() as u32,
            self.free_hint as u32,
        )
    }

    #[inline]
    pub(crate) fn commit_inline_allocs(&mut self, free_hint: u32, inline_allocs: u32) {
        self.free_hint = (free_hint as usize).min(self.slots.len());
        self.allocated = self
            .allocated
            .saturating_add(inline_allocs as usize)
            .min(self.slots.len());
    }

    pub fn stats(&self) -> HeapStats {
        let spare_bytes: u64 = self
            .spare_buffers
            .iter()
            .map(|buffer| u64::from(buffer.charged_bytes))
            .sum();
        let overflow_bytes = self
            .overflow
            .as_deref()
            .map_or(0, OverflowPool::charged_bytes);
        HeapStats {
            capacity: self.slots.len(),
            allocated: self.allocated,
            retired: self.retired,
            layouts: self.layout_count,
            collections: self.collections,
            charged_bytes: u64::from(self.table_charged_bytes)
                + overflow_bytes
                + self.buffer_bytes
                + spare_bytes,
        }
    }

    pub(crate) fn has_free_slot(&self) -> bool {
        self.allocated + self.retired < self.slots.len()
    }

    /// A record can be allocated without collecting: a slot is free, or the
    /// elastic slot table has not reached its ceiling and `grow` can add more.
    pub(crate) fn has_slot_capacity(&self) -> bool {
        self.has_free_slot() || self.slots.len() < self.max_capacity
    }

    #[inline]
    pub(crate) fn is_expanded(&self) -> bool {
        self.slots.len() > self.min_capacity
    }

    #[inline]
    pub(crate) fn needs_hibernation(&self) -> bool {
        self.hibernate_needed && self.is_expanded()
    }

    #[inline]
    pub(crate) fn clear_hibernate_needed(&mut self) {
        self.hibernate_needed = false;
    }

    #[inline]
    pub(crate) fn has_spare_overflow(&self) -> bool {
        self.overflow
            .as_deref()
            .is_some_and(OverflowPool::has_spare)
    }

    #[inline]
    pub(super) fn slot_field(&self, slot: &Slot, index: usize) -> u64 {
        if index < INLINE_RECORD_FIELDS {
            slot.inline_fields[index]
        } else {
            let overflow_idx = slot
                .extra
                .overflow_index()
                .expect("wide record overflow handle");
            self.overflow
                .as_ref()
                .expect("overflow pool initialized")
                .get(overflow_idx)[index - INLINE_RECORD_FIELDS]
        }
    }

    fn allocate_overflow_entry(&mut self) -> Result<u32, String> {
        let attempt = |heap: &mut Self| -> Result<u32, String> {
            match heap.overflow.as_mut() {
                Some(pool) => pool.allocate(&heap.account, heap.max_capacity),
                None => {
                    let (pool, index) = OverflowPool::new_with_first(&heap.account)?;
                    heap.overflow = Some(pool);
                    Ok(index)
                }
            }
        };
        match attempt(self) {
            Ok(index) => Ok(index),
            Err(_) if self.has_spare_buffers() => {
                self.drop_spare_buffer();
                attempt(self)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn schema(&self, layout: RecordLayout) -> Result<&Schema, String> {
        if layout.heap != self.identity || usize::from(layout.index) >= self.layout_count {
            return Err("record layout belongs to a different heap".into());
        }
        Ok(&self.schemas[usize::from(layout.index)])
    }

    pub(super) fn validate(&self, reference: HeapRef) -> Result<&Slot, String> {
        if reference.heap != self.identity {
            return Err("record reference belongs to a different heap".into());
        }
        self.slots
            .get(reference.slot as usize)
            .filter(|slot| slot.occupied && slot.generation == reference.generation)
            .ok_or_else(|| "stale record reference".into())
    }

    pub(super) fn decode_reference(&self, encoded: u64) -> HeapRef {
        HeapRef {
            heap: self.identity,
            slot: encoded as u32,
            generation: (encoded >> 32) as u32,
        }
    }

    #[inline]
    pub(crate) fn pin_shared(&mut self, reference: HeapRef) {
        if reference.heap != self.identity {
            return;
        }
        if let Some(slot) = self.slots.get_mut(reference.slot as usize) {
            if slot.occupied && slot.generation == reference.generation {
                slot.unique = 0;
            }
        }
    }

    pub(crate) fn try_recycle_sole_leaf(&mut self, old_ref: HeapRef, new_ref: HeapRef) {
        if self.allocated != 2 || old_ref == new_ref {
            return;
        }
        let (old_idx, new_idx) = (old_ref.slot as usize, new_ref.slot as usize);
        let ok = self
            .slots
            .get(old_idx)
            .filter(|s| s.occupied && s.generation == old_ref.generation)
            .is_some_and(|s| self.layout_is_leaf(s.layout))
            && self
                .slots
                .get(new_idx)
                .filter(|s| s.occupied && s.generation == new_ref.generation)
                .is_some_and(|s| self.layout_is_leaf(s.layout));
        if ok {
            self.reclaim_slot_to_spares(old_idx);
        }
    }

    /// Sweeps every occupied slot other than `keep` when `keep` is the sole
    /// live leaf root (no outgoing `Ref` fields), reclaiming dead temporaries
    /// in O(slots.len()) without a full GC cycle.
    pub(crate) fn sweep_except_sole_leaf(&mut self, keep: HeapRef) {
        if self.allocated <= 1 {
            return;
        }
        let keep_idx = keep.slot as usize;
        let is_leaf = self
            .slots
            .get(keep_idx)
            .filter(|s| s.occupied && s.generation == keep.generation)
            .is_some_and(|s| self.layout_is_leaf(s.layout));
        if !is_leaf {
            return;
        }
        let total_words = self.free_bits.len();
        let total_slots = self.slots.len();
        for word_index in 0..total_words {
            let base = word_index * 64;
            let count = total_slots.saturating_sub(base).min(64);
            let valid_mask = if count == 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
            let mut occupied = (!self.free_bits.as_slice()[word_index]) & valid_mask;
            while occupied != 0 {
                let bit = occupied.trailing_zeros() as usize;
                occupied &= occupied - 1;
                let idx = base + bit;
                if idx != keep_idx && self.slots[idx].occupied {
                    self.reclaim_slot_to_spares(idx);
                    if self.allocated <= 1 {
                        return;
                    }
                }
            }
        }
    }

    fn reclaim_slot_to_spares(&mut self, idx: usize) {
        let extra = std::mem::replace(&mut self.slots[idx].extra, SlotExtraHandle::NONE);
        if let Some(overflow_idx) = extra.overflow_index() {
            if let Some(pool) = self.overflow.as_mut() {
                pool.free_entry(overflow_idx);
            }
        } else if let Some(buf_idx) = extra.buffer_index() {
            if let Some(buffer) = self.buffers.remove(buf_idx) {
                self.buffer_bytes -= u64::from(buffer.charged_bytes);
                self.push_spare_buffer(buffer);
            }
        }
        let wrap = self.wrap_generations;
        let retired = {
            let slot = &mut self.slots[idx];
            slot.occupied = false;
            slot.unique = 0;
            slot.generation = advance_generation(slot.generation, wrap);
            slot.generation == 0
        };
        self.allocated -= 1;
        if retired {
            self.retired += 1;
        } else {
            self.mark_slot_free(idx);
            self.free_hint = self.free_hint.min(idx);
        }
    }
}
