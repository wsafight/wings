use super::*;

impl SharedMailbox {
    /// Reserves a ring position for `message`; returns the claimed position or
    /// `None` when every slot is reserved or published.
    fn reserve_position(&self) -> Option<usize> {
        let observation = self
            .inner
            .contention_observation
            .as_deref()
            .map(|observation| &observation.mailbox);
        let mut pos = self.inner.tail.load(Ordering::Relaxed);
        let mut failures = 0u64;
        let mut contended_at = None;
        let result = loop {
            let Some(slot) = self.inner.slot_or_alloc(self.inner.slot_index(pos)) else {
                break None;
            };
            let seq = slot.seq.load(Ordering::Acquire);
            if seq == pos {
                match self.inner.tail.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break Some(pos),
                    Err(actual) => {
                        failures = failures.saturating_add(1);
                        contended_at.get_or_insert_with(Instant::now);
                        pos = actual;
                        std::hint::spin_loop();
                        continue;
                    }
                }
            }
            if seq < pos {
                break None;
            }
            pos += 1;
        };
        if let Some((observation, contended_at)) = observation.zip(contended_at) {
            observation.record_contended(failures, 0, contended_at.elapsed());
        }
        result
    }

    /// Publishes an envelope into a previously reserved position.
    ///
    /// # Safety
    /// `pos` must come from a successful `reserve_position` on this mailbox.
    unsafe fn publish_position(&self, pos: usize, message: Envelope) {
        let slot = self
            .inner
            .slot_if_allocated(self.inner.slot_index(pos))
            .expect("reserved mailbox segment must be allocated");
        unsafe {
            (*slot.data.get()).write(message);
        }
        slot.seq.store(pos + 1, Ordering::Release);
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
        let Some(pos) = self.reserve_position() else {
            return Err((FastPushError::MailboxFull, message));
        };
        unsafe {
            self.publish_position(pos, message);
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
        let Some(pos) = self.reserve_position() else {
            return Some(message);
        };
        unsafe {
            self.publish_position(pos, message);
        }
        None
    }

    /// Owner-only: returns the next envelope. Restored and prefetched
    /// (stashed) messages come out first in original queue order; a producer
    /// that reserved but has not published yet is waited on briefly — the
    /// claim path only runs here once a completed push made the actor ready,
    /// so the wait is bounded by the publishing store itself. Ring pops
    /// opportunistically drain a short run into the stash so subsequent
    /// claims touch no shared line at all (BEAM's msgin → private-queue move).
    pub(in crate::scheduler) fn pop_for_claim(&self) -> Envelope {
        self.inner.claimed.fetch_add(1, Ordering::Acquire);
        self.pop_owner_unchecked()
    }

    /// Owner-only: pops the next envelope and optionally prepares direct
    /// execution before popping. When `try_direct` returns `Some(direct)`,
    /// the caller guarantees immediate direct execution with no rollback path,
    /// bypassing the paired `claimed` fetch_add/fetch_sub RMWs.
    pub(in crate::scheduler) fn pop_for_claim_direct<T>(
        &self,
        try_direct: impl FnOnce(&Envelope) -> Option<T>,
    ) -> (Envelope, Option<T>) {
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len > 0 {
            let stash = unsafe { &mut *self.inner.stash.get() };
            if let Some(message) = stash.pop_front() {
                let direct = try_direct(&message);
                if direct.is_none() {
                    self.inner.claimed.fetch_add(1, Ordering::Acquire);
                }
                self.inner.stash_count.store(stash.len(), Ordering::Relaxed);
                return (message, direct);
            }
        }
        let n = usize::from(self.inner.ring_len);
        let pos = unsafe { *self.inner.head.get() };
        let slot = self
            .inner
            .slot_if_allocated(self.inner.slot_index(pos))
            .expect("published mailbox segment must be allocated");
        let mut backoff = locks::Backoff::new();
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            backoff.snooze();
        }
        let front = unsafe { (*slot.data.get()).assume_init_ref() };
        let direct = try_direct(front);
        if direct.is_none() {
            self.inner.claimed.fetch_add(1, Ordering::Acquire);
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Release);
        self.prefetch(pos + 1);
        (message, direct)
    }

    fn pop_owner_unchecked(&self) -> Envelope {
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len > 0 {
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            let stashed = unsafe { (*self.inner.stash.get()).pop_front() };
            if let Some(stashed) = stashed {
                return stashed;
            }
        }
        let n = usize::from(self.inner.ring_len);
        let pos = unsafe { *self.inner.head.get() };
        let slot = self
            .inner
            .slot_if_allocated(self.inner.slot_index(pos))
            .expect("published mailbox segment must be allocated");
        let mut backoff = locks::Backoff::new();
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            backoff.snooze();
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Release);
        self.prefetch(pos + 1);
        message
    }

    /// Owner-only: moves up to `CLAIM_PREFETCH` published envelopes starting
    /// at ring position `head` into the stash and advances `head_atomic` once.
    /// `stash_count` is stored before `head_atomic` so `count()` readers can
    /// only ever over-count during the move, never drop envelopes that still
    /// occupy admission capacity.
    fn prefetch(&self, head: usize) {
        if self.capacity() <= 1 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        let n = usize::from(self.inner.ring_len);
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut moved = 0usize;
        let stash = unsafe { &mut *self.inner.stash.get() };
        let limit = self.capacity().min(CLAIM_PREFETCH);
        for pos in head..head.saturating_add(limit).min(tail) {
            let Some(slot) = self.inner.slot_if_allocated(self.inner.slot_index(pos)) else {
                break;
            };
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                break;
            }
            if stash.len() == stash.capacity() && stash.try_reserve(1).is_err() {
                break;
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Release);
            stash.push_back(message);
            moved += 1;
        }
        if moved == 0 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        unsafe {
            *self.inner.head.get() = head + moved;
        }
        self.inner.stash_count.store(stash.len(), Ordering::Relaxed);
        self.inner
            .head_atomic
            .store(head + moved, Ordering::Release);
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
        self.inner.claimed.fetch_sub(1, Ordering::AcqRel);
    }

    /// Owner-only: metadata for the front envelope (stash first), or `None`
    /// when nothing is published at the head.
    fn front_message(&self) -> Option<&Envelope> {
        if self.inner.stash_count.load(Ordering::Acquire) > 0 {
            if let Some(stashed) = unsafe { (*self.inner.stash.get()).front() } {
                return Some(stashed);
            }
        }
        let pos = unsafe { *self.inner.head.get() };
        let slot = self.inner.slot_if_allocated(self.inner.slot_index(pos))?;
        if slot.seq.load(Ordering::Acquire) != pos + 1 {
            return None;
        }
        Some(unsafe { (*slot.data.get()).assume_init_ref() })
    }

    pub(in crate::scheduler) fn front_is_fast(&self) -> bool {
        self.front_message().is_some_and(Envelope::fast_eligible)
    }

    /// Owner-only batch pop: same rules as `pop_for_claim` plus the fast-path
    /// eligibility check and the `stopping` guard. When `stash_count >= threshold`,
    /// stays purely on the owner's local stash without touching producer-contended
    /// `tail`/`head_atomic`. When `is_direct(front)` is true, the caller guarantees
    /// immediate direct execution without any fallible setup, skipping the
    /// paired `claimed` fetch_add/fetch_sub RMWs.
    pub(in crate::scheduler) fn try_pop_batch_fast_with(
        &self,
        threshold: usize,
        is_direct: impl FnOnce(&Envelope) -> bool,
    ) -> Option<(Envelope, bool)> {
        if self.inner.stopping.load(Ordering::Relaxed) {
            return None;
        }
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len >= threshold {
            let stash = unsafe { &mut *self.inner.stash.get() };
            let front = stash.front()?;
            if !front.fast_eligible() {
                return None;
            }
            let direct = is_direct(front);
            if !direct {
                self.inner.claimed.fetch_add(1, Ordering::Acquire);
            }
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            return stash.pop_front().map(|message| (message, direct));
        }
        if stash_len == 0 && threshold == 1 {
            let n = usize::from(self.inner.ring_len);
            let pos = unsafe { *self.inner.head.get() };
            let slot = self.inner.slot_if_allocated(self.inner.slot_index(pos))?;
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                return None;
            }
            let front = unsafe { (*slot.data.get()).assume_init_ref() };
            if !front.fast_eligible() {
                return None;
            }
            let direct = is_direct(front);
            if !direct {
                return Some((self.pop_for_claim(), false));
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Release);
            self.prefetch(pos + 1);
            return Some((message, true));
        }
        if self.count() < threshold {
            return None;
        }
        let front = self.front_message()?;
        if !front.fast_eligible() {
            return None;
        }
        let direct = is_direct(front);
        if !direct {
            return Some((self.pop_for_claim(), false));
        }
        if stash_len > 0 {
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            if let Some(stashed) = unsafe { (*self.inner.stash.get()).pop_front() } {
                return Some((stashed, true));
            }
        }
        let n = usize::from(self.inner.ring_len);
        let pos = unsafe { *self.inner.head.get() };
        let slot = self
            .inner
            .slot_if_allocated(self.inner.slot_index(pos))
            .expect("published mailbox segment must be allocated");
        let mut backoff = locks::Backoff::new();
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            backoff.snooze();
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Release);
        self.prefetch(pos + 1);
        Some((message, true))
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
        // The stash publishes before the claim releases so `count()` never
        // briefly under-counts the restored message.
        self.inner.stash_count.store(new_len, Ordering::Release);
        if release_claim {
            self.inner.claimed.fetch_sub(1, Ordering::AcqRel);
        }
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let slot = self
            .inner
            .slot_if_allocated(0)
            .expect("slot 0 segment allocated");
        f(&unsafe { (*slot.data.get()).assume_init_ref() }.bytes().data)
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn allocated_segments(&self) -> usize {
        usize::from(!self.inner.seg0.load(Ordering::Acquire).is_null())
            + self
                .inner
                .extra_segs
                .iter()
                .filter(|seg| !seg.load(Ordering::Acquire).is_null())
                .count()
    }
}
