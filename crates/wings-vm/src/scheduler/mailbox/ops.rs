use super::*;

impl SharedMailbox {
    /// Reserves the next logical position and returns its owning `(chunk, pos)`
    /// or `None` when the mailbox is at capacity or chunk admission fails.
    fn reserve_position(&self) -> Option<(*mut Chunk, usize)> {
        let observation = self
            .inner
            .contention_observation
            .as_deref()
            .map(|observation| &observation.mailbox);
        let cap = usize::from(self.inner.capacity);
        let mut raw_tail = self.inner.tail.load(Ordering::Acquire);
        let mut failures = 0u64;
        let mut contended_at = None;
        let result = loop {
            if (raw_tail & TAIL_LOCK_BIT) != 0 {
                failures = failures.saturating_add(1);
                contended_at.get_or_insert_with(Instant::now);
                std::hint::spin_loop();
                raw_tail = self.inner.tail.load(Ordering::Acquire);
                continue;
            }
            let pos = raw_tail;
            let mut head = self.inner.cached_head.load(Ordering::Relaxed);
            if pos.saturating_sub(head) >= cap {
                let raw_head = self.inner.head_atomic.load(Ordering::Acquire);
                let (stash, claimed) = SharedMailboxInner::unpack_stash_claimed(
                    self.inner.stash_and_claimed.load(Ordering::Acquire),
                );
                head = raw_head.saturating_sub(stash.saturating_add(claimed));
                self.inner.cached_head.store(head, Ordering::Relaxed);
                if pos.saturating_sub(head) >= cap {
                    break None;
                }
            }
            if (pos & MAILBOX_CHUNK_MASK) == 0 {
                // Chunk boundary: take `TAIL_LOCK_BIT` to install the chunk for
                // `pos..pos+8` exclusively before publishing `pos + 1`.
                match self.inner.tail.compare_exchange_weak(
                    pos,
                    pos | TAIL_LOCK_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let new_chunk = self.inner.acquire_chunk(pos);
                        if new_chunk.is_null() {
                            self.inner.tail.store(pos, Ordering::Release);
                            break None;
                        }
                        let prev = self.inner.tail_chunk.load(Ordering::Acquire);
                        self.inner.tail_chunk.store(new_chunk, Ordering::Release);
                        if prev.is_null() {
                            self.inner.first_chunk.store(new_chunk, Ordering::Release);
                        } else {
                            // Safety: `prev.next` is still null, so the
                            // consumer cannot advance past or free `prev` until
                            // this store becomes visible.
                            unsafe {
                                (*prev).next.store(new_chunk, Ordering::Release);
                            }
                        }
                        self.inner.tail.store(pos + 1, Ordering::Release);
                        break Some((new_chunk, pos));
                    }
                    Err(actual) => {
                        failures = failures.saturating_add(1);
                        contended_at.get_or_insert_with(Instant::now);
                        raw_tail = actual;
                        std::hint::spin_loop();
                        continue;
                    }
                }
            }
            // Non-boundary fast path: load `tail_chunk` after `tail` so if a
            // concurrent boundary install advanced `tail_chunk`, the CAS on
            // `tail` below is guaranteed to fail and we never dereference it.
            let chunk = self.inner.tail_chunk.load(Ordering::Acquire);
            match self.inner.tail.compare_exchange_weak(
                pos,
                pos + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    debug_assert!(!chunk.is_null());
                    debug_assert_eq!(unsafe { (*chunk).base }, pos & !MAILBOX_CHUNK_MASK);
                    break Some((chunk, pos));
                }
                Err(actual) => {
                    failures = failures.saturating_add(1);
                    contended_at.get_or_insert_with(Instant::now);
                    raw_tail = actual;
                    std::hint::spin_loop();
                }
            }
        };
        if let Some((observation, contended_at)) = observation.zip(contended_at) {
            observation.record_contended(failures, 0, contended_at.elapsed());
        }
        result
    }

    /// Publishes an envelope into a previously reserved chunk slot.
    ///
    /// # Safety
    /// `(chunk, pos)` must come from a successful `reserve_position` on this
    /// mailbox; `chunk` remains alive until the consumer reads `ready[off] == 1`.
    unsafe fn publish_position(&self, chunk: *mut Chunk, pos: usize, message: Envelope) {
        let off = pos & MAILBOX_CHUNK_MASK;
        unsafe {
            let slot = &(*chunk).slots[off];
            (*slot.data.get()).write(message);
            slot.ready.store(1, Ordering::Release);
        }
    }

    pub(in crate::scheduler) fn try_push_fast(
        &self,
        closed: &AtomicBool,
        message: Envelope,
    ) -> Result<bool, FastPushError> {
        self.try_push_fast_returning(closed, message)
            .map_err(|(err, message)| {
                message.discard(&self.inner.account, &self.inner.replies);
                err
            })
    }

    pub(in crate::scheduler) fn try_push_fast_returning(
        &self,
        closed: &AtomicBool,
        message: Envelope,
    ) -> Result<bool, (FastPushError, Envelope)> {
        if closed.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
            || self.is_retired()
        {
            return Err((FastPushError::ClosedOrStopped, message));
        }
        let Some((chunk, pos)) = self.reserve_position() else {
            return Err((FastPushError::MailboxFull, message));
        };
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        // Pair with `release_active_if_empty_owner`'s `SeqCst` store/load so a
        // push cannot observe `active_or_queued == true` while the finishing
        // owner observes the old `tail` and strands this envelope.
        std::sync::atomic::fence(Ordering::SeqCst);
        // Under sustained load the flag stays set; a plain load avoids an
        // RMW on this contended line for every hot push. The swap below still
        // publishes for the (rare) clear-and-set transition.
        if self.inner.active_or_queued.load(Ordering::Relaxed) {
            return Ok(true);
        }
        Ok(self.inner.active_or_queued.swap(true, Ordering::AcqRel))
    }

    pub(in crate::scheduler) fn push(&self, message: Envelope) -> Result<(), String> {
        match self.push_admitted(message) {
            None => Ok(()),
            Some(rejected) => {
                rejected.discard(&self.inner.account, &self.inner.replies);
                Err(crate::VmError::MailboxFull.into())
            }
        }
    }

    pub(in crate::scheduler) fn push_checked(
        &self,
        message: Envelope,
    ) -> Result<(), crate::VmError> {
        match self.push_admitted(message) {
            None => Ok(()),
            Some(rejected) => {
                rejected.discard(&self.inner.account, &self.inner.replies);
                Err(crate::VmError::MailboxFull)
            }
        }
    }

    /// Atomically admits and enqueues one envelope; returns it back when the
    /// mailbox has no free (unreserved) slot left.
    pub(in crate::scheduler) fn push_admitted(&self, message: Envelope) -> Option<Envelope> {
        let Some((chunk, pos)) = self.reserve_position() else {
            return Some(message);
        };
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        None
    }

    /// Owner-only: resolves the chunk containing `pos`, advancing `head_chunk`
    /// and recycling/freeing every fully-consumed chunk crossed along the way.
    ///
    /// # Safety
    /// Caller must have exclusive consumer ownership and know `pos < tail`.
    pub(super) unsafe fn ensure_head_chunk(&self, pos: usize) -> *mut Chunk {
        let mut chunk = unsafe { *self.inner.head_chunk.get() };
        if chunk.is_null() {
            let mut backoff = locks::Backoff::new();
            loop {
                chunk = self.inner.first_chunk.load(Ordering::Acquire);
                if !chunk.is_null() {
                    break;
                }
                backoff.snooze();
            }
            unsafe { *self.inner.head_chunk.get() = chunk };
        }
        while pos >= unsafe { (*chunk).base } + MAILBOX_CHUNK_SIZE {
            let mut backoff = locks::Backoff::new();
            let next = loop {
                let ptr = unsafe { (*chunk).next.load(Ordering::Acquire) };
                if !ptr.is_null() {
                    break ptr;
                }
                backoff.snooze();
            };
            unsafe { *self.inner.head_chunk.get() = next };
            self.inner.recycle_or_free_chunk(chunk);
            chunk = next;
        }
        chunk
    }

    /// Owner-only non-blocking variant of `ensure_head_chunk`.
    unsafe fn try_head_chunk(&self, pos: usize) -> Option<*mut Chunk> {
        let mut chunk = unsafe { *self.inner.head_chunk.get() };
        if chunk.is_null() {
            chunk = self.inner.first_chunk.load(Ordering::Acquire);
            if chunk.is_null() {
                return None;
            }
            unsafe { *self.inner.head_chunk.get() = chunk };
        }
        while pos >= unsafe { (*chunk).base } + MAILBOX_CHUNK_SIZE {
            let next = unsafe { (*chunk).next.load(Ordering::Acquire) };
            if next.is_null() {
                return None;
            }
            unsafe { *self.inner.head_chunk.get() = next };
            self.inner.recycle_or_free_chunk(chunk);
            chunk = next;
        }
        Some(chunk)
    }

    /// Owner-only: returns the next envelope. Restored and prefetched
    /// (stashed) messages come out first in original queue order; a producer
    /// that reserved but has not published yet is waited on briefly — the
    /// claim path only runs here once a completed push made the actor ready,
    /// so the wait is bounded by the publishing store itself. Chunk pops
    /// opportunistically drain a short run into the stash so subsequent
    /// claims touch no shared line at all (BEAM's msgin -> private-queue move).
    pub(in crate::scheduler) fn pop_for_claim(&self) -> Envelope {
        let (stash_len, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        if stash_len > 0 {
            self.inner.stash_and_claimed.store(
                SharedMailboxInner::pack_stash_claimed(stash_len - 1, claimed + 1),
                Ordering::Release,
            );
            let stashed = unsafe { (*self.inner.stash.get()).pop_front() };
            if let Some(stashed) = stashed {
                return stashed;
            }
            self.inner.stash_and_claimed.store(
                SharedMailboxInner::pack_stash_claimed(0, claimed + 1),
                Ordering::Release,
            );
        } else {
            self.inner.stash_and_claimed.store(
                SharedMailboxInner::pack_stash_claimed(0, claimed + 1),
                Ordering::Release,
            );
        }
        let pos = unsafe { *self.inner.head.get() };
        let chunk = unsafe { self.ensure_head_chunk(pos) };
        let off = pos & MAILBOX_CHUNK_MASK;
        let slot = unsafe { &(*chunk).slots[off] };
        let mut backoff = locks::Backoff::new();
        while slot.ready.load(Ordering::Acquire) == 0 {
            backoff.snooze();
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        self.prefetch(pos + 1);
        message
    }

    /// Owner-only: moves up to `CLAIM_PREFETCH` published envelopes starting
    /// at logical position `head` into the stash and advances `head_atomic`
    /// once. `stash_count` is stored before `head_atomic` so `count()` readers
    /// can only ever over-count during the move, never drop envelopes that
    /// still occupy admission capacity.
    fn prefetch(&self, head: usize) {
        if self.capacity() <= 1 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        let tail = self.inner.tail_pos();
        let mut moved = 0usize;
        let stash = unsafe { &mut *self.inner.stash.get() };
        let limit = self.capacity().min(CLAIM_PREFETCH);
        for pos in head..head.saturating_add(limit).min(tail) {
            let Some(chunk) = (unsafe { self.try_head_chunk(pos) }) else {
                break;
            };
            let off = pos & MAILBOX_CHUNK_MASK;
            let slot = unsafe { &(*chunk).slots[off] };
            if slot.ready.load(Ordering::Acquire) == 0 {
                break;
            }
            if stash.len() == stash.capacity() && stash.try_reserve(1).is_err() {
                break;
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            stash.push_back(message);
            moved += 1;
        }
        let new_head = head + moved;
        // If we stopped right on a chunk boundary and the successor chunk is
        // already linked, recycle the finished chunk eagerly so burst memory
        // drops as soon as the consumer drains each chunk.
        let _ = unsafe { self.try_head_chunk(new_head) };
        if moved == 0 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        unsafe {
            *self.inner.head.get() = new_head;
        }
        let (_, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        self.inner.stash_and_claimed.store(
            SharedMailboxInner::pack_stash_claimed(stash.len(), claimed),
            Ordering::Relaxed,
        );
        self.inner.head_atomic.store(new_head, Ordering::Release);
    }

    #[cfg(test)]
    /// Test-only pop that also drops the admission claim and refunds the
    /// envelope charge, mirroring the accounting the claim + completion path
    /// performs.
    pub(in crate::scheduler) fn pop(&self) -> Envelope {
        let mut message = self.pop_for_claim();
        self.mark_started();
        message.refund(&self.inner.account);
        message.reply.abandon_external(&self.inner.replies);
        message
    }

    /// Owner-only: the claimed message reached handler start (or is otherwise
    /// done being counted as in-flight), so it stops occupying admission
    /// capacity. Balanced by `restore`, which releases the claim back to the
    /// stash instead.
    pub(in crate::scheduler) fn mark_started(&self) {
        let (stash, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        debug_assert!(claimed > 0);
        self.inner.stash_and_claimed.store(
            SharedMailboxInner::pack_stash_claimed(stash, claimed - 1),
            Ordering::Release,
        );
    }

    /// Owner-only: metadata for the front envelope (stash first), or `None`
    /// when nothing is published at the head.
    fn front_message(&self) -> Option<&Envelope> {
        let (stash_len, _) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Acquire),
        );
        if stash_len > 0 {
            if let Some(stashed) = unsafe { (*self.inner.stash.get()).front() } {
                return Some(stashed);
            }
        }
        let pos = unsafe { *self.inner.head.get() };
        let chunk = unsafe { self.try_head_chunk(pos) }?;
        let off = pos & MAILBOX_CHUNK_MASK;
        let slot = unsafe { &(*chunk).slots[off] };
        if slot.ready.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some(unsafe { (*slot.data.get()).assume_init_ref() })
    }

    pub(in crate::scheduler) fn front_is_fast(&self) -> bool {
        self.front_message().is_some_and(Envelope::fast_eligible)
    }

    /// Owner-only batch pop: pops the next fast-eligible envelope when at least
    /// `threshold` messages are queued and the actor is not stopping.
    pub(in crate::scheduler) fn try_pop_batch_fast(&self, threshold: usize) -> Option<Envelope> {
        if self.inner.stopping.load(Ordering::Relaxed) {
            return None;
        }
        let (stash_len, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        if stash_len >= threshold {
            let stash = unsafe { &mut *self.inner.stash.get() };
            if !stash.front()?.fast_eligible() {
                return None;
            }
            self.inner.stash_and_claimed.store(
                SharedMailboxInner::pack_stash_claimed(stash_len - 1, claimed + 1),
                Ordering::Release,
            );
            return stash.pop_front();
        }
        if self.count() < threshold {
            return None;
        }
        if !self.front_message()?.fast_eligible() {
            return None;
        }
        Some(self.pop_for_claim())
    }

    #[cfg(test)]
    pub(crate) fn stash_capacity(&self) -> usize {
        unsafe { (*self.inner.stash.get()).capacity() }
    }

    /// Owner-only: reinserts a popped message at the head via the stash. The
    /// restored message lands ahead of any prefetched ones because it was
    /// popped before them in queue order. `release_claim` must be false for a
    /// prechecked-direct pop that never incremented `claimed`, otherwise the
    /// counter underflows and the mailbox reads as permanently full.
    pub(in crate::scheduler) fn restore(&self, message: Envelope, release_claim: bool) {
        let new_len = unsafe {
            let stash = &mut *self.inner.stash.get();
            stash.push_front(message);
            stash.len()
        };
        let (_, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        let next_claimed = if release_claim {
            debug_assert!(claimed > 0);
            claimed - 1
        } else {
            claimed
        };
        self.inner.stash_and_claimed.store(
            SharedMailboxInner::pack_stash_claimed(new_len, next_claimed),
            Ordering::Release,
        );
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let chunk = self.inner.first_chunk.load(Ordering::Acquire);
        assert!(!chunk.is_null(), "first mailbox chunk allocated");
        f(
            &unsafe { (*(*chunk).slots[0].data.get()).assume_init_ref() }
                .bytes()
                .data,
        )
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn allocated_chunks(&self) -> usize {
        self.inner.chunk_tokens.load(Ordering::Acquire)
    }
}
