use super::*;

impl AotHeap {
    #[inline]
    pub(crate) fn record_byte_undo(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: u8,
        saved: [u8; 8],
    ) {
        let undos = self
            .byte_undos
            .get_or_insert_with(|| Box::new([ByteUndo::EMPTY; MAX_BYTE_UNDOS]));
        undos[self.byte_undo_len] = ByteUndo {
            encoded: reference.encoded(),
            offset: offset as u32,
            width,
            saved,
        };
        self.byte_undo_len += 1;
    }

    #[inline]
    pub(crate) fn commit_byte_undos(&mut self) {
        self.byte_undo_len = 0;
    }

    pub(crate) fn rollback_byte_undos(&mut self) {
        if self.byte_undo_len == 0 {
            return;
        }
        let Some(undos) = self.byte_undos.take() else {
            self.byte_undo_len = 0;
            return;
        };
        while self.byte_undo_len > 0 {
            self.byte_undo_len -= 1;
            let undo = undos[self.byte_undo_len];
            if let Ok(reference) = self.heap.import_reference(undo.encoded) {
                self.heap.restore_bytes_in_place(
                    reference,
                    undo.offset as usize,
                    usize::from(undo.width),
                    &undo.saved,
                );
            }
        }
        self.byte_undos = Some(undos);
    }

    #[inline]
    pub(super) fn valid_cached_empty_list(&self) -> Option<HeapRef> {
        self.cached_empty_list.filter(|&reference| {
            self.heap
                .has_layout(reference, self.heap.layout_for_index(0))
                .unwrap_or(false)
        })
    }

    pub(super) fn refresh_cached_handles(&mut self) {
        self.cached_empty_list = self.valid_cached_empty_list();
        if self.byte_undo_len == 0 {
            return;
        }
        let Some(mut undos) = self.byte_undos.take() else {
            self.byte_undo_len = 0;
            return;
        };
        let mut kept = 0;
        for idx in 0..self.byte_undo_len {
            let undo = undos[idx];
            let live = self
                .heap
                .import_reference(undo.encoded)
                .is_ok_and(|reference| self.heap.bytes(reference).is_ok());
            if live {
                undos[kept] = undo;
                kept += 1;
            }
        }
        self.byte_undo_len = kept;
        self.byte_undos = Some(undos);
    }

    #[inline]
    pub(crate) fn has_byte_undos_for(&self, reference: HeapRef) -> bool {
        if self.byte_undo_len == 0 {
            return false;
        }
        let target = reference.encoded();
        self.byte_undos.as_deref().is_some_and(|undos| {
            undos[..self.byte_undo_len]
                .iter()
                .any(|undo| undo.encoded == target)
        })
    }

    pub(crate) fn release_idle_caches(&mut self) -> bool {
        let mut reclaimed = false;
        if self.incoming_mask == 0 && self.incoming.take().is_some() {
            self.heap
                .account
                .refund_bytes(std::mem::size_of::<[u64; 64]>() as u64);
            reclaimed = true;
        }
        if self.byte_undo_len == 0 && self.byte_undos.take().is_some() {
            reclaimed = true;
        }
        if self.heap.has_spare_buffers() || self.heap.has_spare_overflow() {
            self.heap.drop_spare_buffer();
            reclaimed = true;
        }
        if self.heap.has_worklist() {
            self.heap.drop_worklist();
            reclaimed = true;
        }
        if self.roots.shrink_to_min() {
            reclaimed = true;
        }
        reclaimed
    }

    pub(crate) fn hibernate(&mut self) -> Result<bool, String> {
        if self.incoming_mask != 0 || !self.roots.is_empty() {
            return Ok(false);
        }
        self.heap.clear_hibernate_needed();
        let mut reclaimed = false;
        let live_floor = usize::from(self.committed.is_some());
        if self.heap.stats().allocated > live_floor || self.heap.is_expanded() {
            self.roots.try_replace(&[self.committed])?;
            let collect_result = self.heap.collect(&self.roots);
            self.roots.replace(&[]);
            let stats = collect_result?;
            self.refresh_cached_handles();
            if stats.reclaimed > 0 {
                reclaimed = true;
            }
            while self.heap.try_shrink()? {
                reclaimed = true;
            }
            self.heap.drop_worklist();
        }
        if self.release_idle_caches() {
            reclaimed = true;
        }
        Ok(reclaimed)
    }

    #[inline]
    pub(crate) fn hibernate_if_expanded(&mut self) {
        if self.incoming_mask != 0 || !self.roots.is_empty() {
            return;
        }
        if let Some(committed) = self.committed {
            self.heap.sweep_except_sole_leaf(committed);
            self.refresh_cached_handles();
        }
        if self.heap.needs_hibernation() {
            let _ = self.hibernate();
        } else if self.incoming.is_some()
            || (self.byte_undo_len == 0 && self.byte_undos.is_some())
            || self.heap.has_spare_buffers()
            || self.heap.has_spare_overflow()
            || self.heap.has_worklist()
            || self.roots.is_expanded()
        {
            self.release_idle_caches();
        }
    }
}
