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
            .get_or_insert_with(|| Box::new([None; MAX_BYTE_UNDOS]));
        undos[self.byte_undo_len] = Some(ByteUndo {
            reference,
            offset,
            width,
            saved,
        });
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
        let Some(mut undos) = self.byte_undos.take() else {
            self.byte_undo_len = 0;
            return;
        };
        while self.byte_undo_len > 0 {
            self.byte_undo_len -= 1;
            if let Some(undo) = undos[self.byte_undo_len].take() {
                self.heap.restore_bytes_in_place(
                    undo.reference,
                    undo.offset,
                    usize::from(undo.width),
                    &undo.saved,
                );
            }
        }
        self.byte_undos = Some(undos);
    }

    #[inline]
    pub(crate) fn has_byte_undos_for(&self, reference: HeapRef) -> bool {
        if self.byte_undo_len == 0 {
            return false;
        }
        self.byte_undos.as_deref().is_some_and(|undos| {
            undos[..self.byte_undo_len]
                .iter()
                .flatten()
                .any(|undo| undo.reference == reference)
        })
    }

    fn release_idle_caches(&mut self) -> bool {
        let mut reclaimed = false;
        if self.incoming.take().is_some() {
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
        let mut reclaimed = self.release_idle_caches();
        let live_floor = usize::from(self.committed.is_some());
        if self.heap.stats().allocated > live_floor || self.heap.is_expanded() {
            self.roots.replace(&[self.committed]);
            let collect_result = self.heap.collect(&self.roots);
            self.roots.replace(&[]);
            let stats = collect_result?;
            if stats.reclaimed > 0 {
                reclaimed = true;
            }
            while self.heap.try_shrink()? {
                reclaimed = true;
            }
            self.heap.drop_worklist();
        }
        Ok(reclaimed)
    }

    #[inline]
    pub(crate) fn hibernate_if_expanded(&mut self) {
        if self.incoming_mask != 0 || !self.roots.is_empty() {
            return;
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
