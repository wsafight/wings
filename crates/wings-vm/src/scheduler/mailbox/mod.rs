use super::*;

mod fast_slot;
pub(in crate::scheduler) use fast_slot::*;

pub(super) struct ActorExecState {
    pub(super) image: Option<DetachedProcess>,
    pub(super) owner: Option<usize>,
    pub(super) last_worker: Option<usize>,
    pub(super) migrations: u64,
    pub(super) execution: Option<ExecutionSnapshot>,
    pub(super) committed_state: Option<i64>,
    pub(super) queued: bool,
    pub(super) retired: bool,
}

pub(super) struct ActorExecGuard<'mailbox> {
    inner: &'mailbox SharedMailboxInner,
}

impl std::ops::Deref for ActorExecGuard<'_> {
    type Target = ActorExecState;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.inner.exec.get() }
    }
}

impl std::ops::DerefMut for ActorExecGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.inner.exec.get() }
    }
}

impl Drop for ActorExecGuard<'_> {
    fn drop(&mut self) {
        self.inner.exec_locked.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct SharedMailbox {
    pub(super) inner: Arc<SharedMailboxInner>,
}

#[repr(align(64))]
pub(super) struct CachePadded<T>(pub(super) T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Cache-line-partitioned actor mailbox + execution control block.
///
/// `#[repr(C, align(64))]` prevents Rust field reordering from collapsing the
/// read-mostly header, producer `tail`, consumer `head`/`stash`, and
/// scheduling/control flags onto the same 64-byte cache line.
#[repr(C, align(64))]
pub(super) struct SharedMailboxInner {
    // --- Cache line 0: immutable / read-mostly hot header (MESI Shared) ---
    pub(super) slots: Box<[SeqSlot]>,
    // Daniel Lemire FastMod reciprocal: `ceil(2^64 / slots.len())` so hot-path
    // ring indexing compiles to two multiplies instead of a 64-bit hardware div.
    pub(super) slot_recip: u64,
    pub(super) capacity: usize,
    pub(super) pid: SchedulerPid,
    pub(super) capability: i64,
    pub(super) account: ResourceAccount,

    // --- Cache line 1: producer-hot CAS counter ---
    // MPSC bounded ring: producers reserve a position with a `tail` CAS and
    // publish through the per-slot sequence. Isolated on its own cache line so
    // producer CAS traffic never invalidates the read-only header or consumer.
    pub(super) tail: CachePadded<AtomicUsize>,

    // --- Cache line 2: consumer-hot fields (owning worker only) ---
    pub(super) head: UnsafeCell<usize>,
    pub(super) head_atomic: AtomicUsize,
    // Owner-side stash for `restore` and prefetch: rolled-back messages are
    // the next head without occupying ring slots, and `pop_for_claim` drains
    // a small run of published envelopes into the same deque so later claims
    // pop local memory instead of touching the shared `head_atomic` line per
    // message. Only the owner writes; `stash_count` publishes the length for
    // capacity/emptiness readers.
    pub(super) stash_count: AtomicUsize,
    // Messages popped into a claim whose handler has not started yet. Counted
    // toward occupancy so a claim → rollback cycle cannot widen admission
    // beyond `capacity` (the legacy `in_flight` reservation's role).
    pub(super) claimed: AtomicUsize,
    pub(super) stash: UnsafeCell<VecDeque<Envelope>>,

    // --- Cache line 3+: scheduling control & execution state ---
    // Separated from consumer `head`/`stash`/`claimed` so ring pops do not
    // invalidate producers polling `active_or_queued` or `last_worker_hint`.
    pub(super) active_or_queued: CachePadded<AtomicBool>,
    pub(super) stopping: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) exec_locked: AtomicBool,
    pub(super) last_worker_hint: AtomicUsize,
    pub(super) exec: UnsafeCell<ActorExecState>,

    // --- Cold tail: metadata & diagnostic/inspection state ---
    pub(super) module: ScalarModule,
    pub(super) cancellation: CancellationToken,
    pub(super) live_execution_locked: AtomicBool,
    pub(super) live_execution: UnsafeCell<Option<ExecutionSnapshot>>,
    pub(super) contention_observation: Option<Arc<locks::LockContentionObservation>>,
}

unsafe impl Send for SharedMailboxInner {}
unsafe impl Sync for SharedMailboxInner {}

impl SharedMailboxInner {
    #[inline(always)]
    fn slot_index(&self, pos: usize) -> usize {
        let n = self.slots.len();
        if pos <= u32::MAX as usize && n <= u32::MAX as usize {
            let lowbits = self.slot_recip.wrapping_mul(pos as u64);
            ((u128::from(lowbits) * u128::from(n as u64)) >> 64) as usize
        } else {
            pos % n
        }
    }
}

pub(super) struct SeqSlot {
    pub(super) seq: AtomicUsize,
    pub(super) data: UnsafeCell<std::mem::MaybeUninit<Envelope>>,
}

unsafe impl Send for SeqSlot {}
unsafe impl Sync for SeqSlot {}

impl Drop for SharedMailboxInner {
    /// `MaybeUninit` slots never run destructors, so any envelope left
    /// published-but-unpopped (retired mailbox dropped without a prior
    /// `retire_clear`, e.g. a teardown path that only removed the actor)
    /// would leak its reservation. Dropping the inner value means no
    /// concurrent access remains, so drain what is left here.
    fn drop(&mut self) {
        let mut stash = std::mem::take(self.stash.get_mut());
        stash.clear();
        let head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        let mut pending = None;
        for pos in head..tail {
            let slot = &self.slots[self.slot_index(pos)];
            if slot.seq.load(Ordering::Relaxed) == pos + 1 {
                let message = unsafe { (*slot.data.get()).assume_init_read() };
                pending = Some(message);
            }
            if let Some(message) = pending.take() {
                drop(message);
            }
        }
    }
}

pub(super) enum FastPushError {
    MailboxFull,
    ClosedOrStopped,
}

impl SharedMailbox {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        pid: SchedulerPid,
        capability: i64,
        module: ScalarModule,
        account: ResourceAccount,
        cancellation: CancellationToken,
        image: DetachedProcess,
        committed_state: Option<i64>,
        slots: Box<[SeqSlot]>,
        stash: VecDeque<Envelope>,
        contention_observation: Option<Arc<locks::LockContentionObservation>>,
    ) -> Self {
        // `count()` derives as `tail - head + stash_len`. The ring physically
        // holds `slots.len()` envelopes and the stash a small prefetch/restore
        // run, so the worst case exceeds the advertised capacity only by the
        // stash bound — the same headroom the legacy `count + in_flight`
        // reservation reserved for a message between pop and handler start.
        let capacity = slots.len() - 1;
        let slot_recip = (u64::MAX / (slots.len() as u64)).wrapping_add(1);
        Self {
            inner: Arc::new(SharedMailboxInner {
                pid,
                capability,
                module,
                account,
                cancellation,
                capacity,
                slots,
                slot_recip,
                tail: CachePadded(AtomicUsize::new(0)),
                head: UnsafeCell::new(0),
                head_atomic: AtomicUsize::new(0),
                stash: UnsafeCell::new(stash),
                stash_count: AtomicUsize::new(0),
                claimed: AtomicUsize::new(0),
                active_or_queued: CachePadded(AtomicBool::new(false)),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                last_worker_hint: AtomicUsize::new(usize::MAX),
                live_execution_locked: AtomicBool::new(false),
                live_execution: UnsafeCell::new(None),
                exec_locked: AtomicBool::new(false),
                exec: UnsafeCell::new(ActorExecState {
                    image: Some(image),
                    owner: None,
                    last_worker: None,
                    migrations: 0,
                    execution: None,
                    committed_state,
                    queued: false,
                    retired: false,
                }),
                contention_observation,
            }),
        }
    }

    #[inline]
    pub(super) fn exec_lock(&self) -> ActorExecGuard<'_> {
        locks::spin_lock(&self.inner.exec_locked, None);
        ActorExecGuard { inner: &self.inner }
    }

    pub(super) fn set_live_execution(&self, snapshot: Option<ExecutionSnapshot>) {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        unsafe {
            *self.inner.live_execution.get() = snapshot;
        }
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
    }

    pub(super) fn live_execution(&self) -> Option<ExecutionSnapshot> {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        let snapshot = unsafe { *self.inner.live_execution.get() };
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
        snapshot
    }

    pub(super) fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Logical occupancy: published queue length, the owner stash, and
    /// popped-but-not-started claim messages. `tail` counts producer
    /// reservations, so this is conservative (never under-counts) while a
    /// producer is between its CAS and slot publish.
    pub(super) fn count(&self) -> usize {
        self.inner
            .tail
            .load(Ordering::Acquire)
            .saturating_sub(self.inner.head_atomic.load(Ordering::Acquire))
            + self.inner.stash_count.load(Ordering::Acquire)
            + self.inner.claimed.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn occupancy_hint(&self) -> usize {
        self.inner
            .tail
            .load(Ordering::Relaxed)
            .saturating_sub(self.inner.head_atomic.load(Ordering::Relaxed))
            + self.inner.stash_count.load(Ordering::Relaxed)
            + self.inner.claimed.load(Ordering::Relaxed)
    }

    pub(super) fn is_retired(&self) -> bool {
        self.inner.retired.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn is_active_or_queued(&self) -> bool {
        self.inner.active_or_queued.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn last_worker_hint(&self) -> Option<usize> {
        let worker = self.inner.last_worker_hint.load(Ordering::Relaxed);
        (worker != usize::MAX).then_some(worker)
    }

    #[inline]
    pub(super) fn set_last_worker_hint(&self, worker: usize) {
        self.inner.last_worker_hint.store(worker, Ordering::Relaxed);
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }

    pub(super) fn mark_stopping(&self) {
        self.inner.stopping.store(true, Ordering::Release);
    }

    /// Drains every published envelope plus the owner stash. Callers
    /// (`finish_process` on the owner, `Scheduler::drop` after join, the
    /// `stop`/`retire` path with no owner) guarantee no consumer is active;
    /// producers may still be finishing a CAS, so the drain waits for any
    /// reserved-but-unpublished slot instead of losing it.
    pub(super) fn retire_clear(&self) {
        self.inner.retired.store(true, Ordering::Release);
        self.inner.stopping.store(true, Ordering::Relaxed);
        self.inner.active_or_queued.store(false, Ordering::Relaxed);
        let dropped_image = {
            let mut exec = self.exec_lock();
            exec.retired = true;
            exec.queued = false;
            exec.image.take()
        };
        drop(dropped_image);
        self.inner.stash_count.store(0, Ordering::Relaxed);
        unsafe {
            let stash = &mut *self.inner.stash.get();
            stash.clear();
            stash.shrink_to_fit();
        }
        let n = self.inner.slots.len();
        let head = unsafe { *self.inner.head.get() };
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut drained = Vec::new();
        let _ = drained.try_reserve_exact(tail - head);
        for pos in head..tail {
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            // A live producer that reserved `pos` publishes imminently; spin
            // with backoff until the envelope is visible rather than dropping it.
            let mut backoff = locks::Backoff::new();
            while slot.seq.load(Ordering::Acquire) != pos + 1 {
                backoff.snooze();
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Relaxed);
            drained.push(message);
        }
        unsafe {
            *self.inner.head.get() = tail;
        }
        self.inner.head_atomic.store(tail, Ordering::Release);
        drop(drained);
    }

    pub(super) fn set_active_or_queued(&self, active: bool) {
        self.inner.active_or_queued.store(active, Ordering::Release);
    }

    pub(super) fn mark_enqueued_if_nonempty(&self) -> bool {
        if !self.inner.stopping.load(Ordering::Acquire) && self.count() > 0 {
            self.inner.active_or_queued.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Owner-only: fast emptiness check using owner-private `head` and `stash`
    /// plus a single `tail` load, avoiding the 4-atomic `count()` path.
    #[inline]
    pub(super) fn owner_is_empty(&self) -> bool {
        let stash_empty = unsafe { (*self.inner.stash.get()).is_empty() };
        if !stash_empty {
            return false;
        }
        let head = unsafe { *self.inner.head.get() };
        self.inner.tail.load(Ordering::Acquire) == head
    }

    /// Owner-only Dekker handoff when releasing actor ownership: clears
    /// `active_or_queued` before re-checking `tail` with `SeqCst` so a racing
    /// `try_push_fast` cannot observe `active_or_queued == true` while this
    /// worker observes an empty mailbox and strands the new message.
    #[inline]
    pub(super) fn release_active_if_empty_owner(&self) -> bool {
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        if !self.owner_is_empty() {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        // Reclaim any burst-grown stash backing while we still hold exclusive
        // consumer ownership before publishing `active_or_queued = false`.
        unsafe {
            let stash = &mut *self.inner.stash.get();
            if stash.capacity() > 0 {
                stash.shrink_to_fit();
            }
        }
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        let head = unsafe { *self.inner.head.get() };
        if self.inner.tail.load(Ordering::SeqCst) != head {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        false
    }

    pub(super) fn keep_active_if_nonempty(&self) -> bool {
        // `count()` includes producer reservations, so a mailbox that only
        // looks non-empty while a push is mid-publish stays active and the
        // producer's own enqueue keeps it scheduled.
        let keep = !self.inner.stopping.load(Ordering::Acquire) && self.count() > 0;
        self.inner.active_or_queued.store(keep, Ordering::Release);
        keep
    }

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
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            let seq = slot.seq.load(Ordering::Acquire);
            if seq == pos {
                match self.inner.tail.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::Relaxed,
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
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        unsafe {
            (*slot.data.get()).write(message);
        }
        slot.seq.store(pos + 1, Ordering::Release);
    }

    pub(super) fn try_push_fast(
        &self,
        closed: &AtomicBool,
        message: Envelope,
    ) -> Result<bool, FastPushError> {
        if closed.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
            || self.is_retired()
        {
            return Err(FastPushError::ClosedOrStopped);
        }
        let Some(pos) = self.reserve_position() else {
            return Err(FastPushError::MailboxFull);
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

    pub(super) fn push(&self, message: Envelope) -> Result<(), String> {
        self.push_admitted(message)
            .map_or_else(|| Ok(()), |_| Err(crate::VmError::MailboxFull.into()))
    }

    pub(super) fn push_checked(&self, message: Envelope) -> Result<(), crate::VmError> {
        self.push_admitted(message)
            .map_or_else(|| Ok(()), |_| Err(crate::VmError::MailboxFull))
    }

    /// Atomically admits and enqueues one envelope; returns it back when the
    /// mailbox has no free (unreserved) slot left.
    pub(super) fn push_admitted(&self, message: Envelope) -> Option<Envelope> {
        let pos = self.reserve_position()?;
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
    pub(super) fn pop_for_claim(&self) -> Envelope {
        self.inner.claimed.fetch_add(1, Ordering::Acquire);
        self.pop_owner_unchecked()
    }

    /// Owner-only: pops the next envelope and optionally prepares direct
    /// execution before popping. When `try_direct` returns `Some(direct)`,
    /// the caller guarantees immediate direct execution with no rollback path,
    /// bypassing the paired `claimed` fetch_add/fetch_sub RMWs.
    pub(super) fn pop_for_claim_direct<T>(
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
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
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
        slot.seq.store(pos + n, Ordering::Relaxed);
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
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        let mut backoff = locks::Backoff::new();
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            backoff.snooze();
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Relaxed);
        self.prefetch(pos + 1);
        message
    }

    /// Owner-only: moves up to `CLAIM_PREFETCH` published envelopes starting
    /// at ring position `head` into the stash and advances `head_atomic` once.
    /// `stash_count` is stored before `head_atomic` so `count()` readers can
    /// only ever over-count during the move, never drop envelopes that still
    /// occupy admission capacity.
    fn prefetch(&self, head: usize) {
        if self.inner.capacity <= 1 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        let n = self.inner.slots.len();
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut moved = 0usize;
        let stash = unsafe { &mut *self.inner.stash.get() };
        let limit = self.inner.capacity.min(CLAIM_PREFETCH);
        for pos in head..head.saturating_add(limit).min(tail) {
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                break;
            }
            if stash.len() == stash.capacity() && stash.try_reserve(1).is_err() {
                break;
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Relaxed);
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
    /// Test-only pop that also drops the admission claim, mirroring the
    /// accounting the claim path performs when its handler starts.
    pub(super) fn pop(&self) -> Envelope {
        let message = self.pop_for_claim();
        self.mark_started();
        message
    }

    /// Owner-only: the claimed message reached handler start (or is otherwise
    /// done being counted as in-flight), so it stops occupying admission
    /// capacity. Balanced by `restore`, which releases the claim back to the
    /// stash instead.
    pub(super) fn mark_started(&self) {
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
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        if slot.seq.load(Ordering::Acquire) != pos + 1 {
            return None;
        }
        Some(unsafe { (*slot.data.get()).assume_init_ref() })
    }

    pub(super) fn front_is_fast(&self) -> bool {
        self.front_message()
            .is_some_and(|message| message.fast_eligible)
    }

    /// Owner-only batch pop: same rules as `pop_for_claim` plus the fast-path
    /// eligibility check and the `stopping` guard. When `stash_count >= threshold`,
    /// stays purely on the owner's local stash without touching producer-contended
    /// `tail`/`head_atomic`. When `is_direct(front)` is true, the caller guarantees
    /// immediate direct execution without any fallible setup, skipping the
    /// paired `claimed` fetch_add/fetch_sub RMWs.
    pub(super) fn try_pop_batch_fast_with(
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
            if !front.fast_eligible {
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
            let n = self.inner.slots.len();
            let pos = unsafe { *self.inner.head.get() };
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                return None;
            }
            let front = unsafe { (*slot.data.get()).assume_init_ref() };
            if !front.fast_eligible {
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
        if !front.fast_eligible {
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
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        let mut backoff = locks::Backoff::new();
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            backoff.snooze();
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Relaxed);
        self.prefetch(pos + 1);
        Some((message, true))
    }

    #[cfg(test)]
    pub(crate) fn stash_capacity(&self) -> usize {
        unsafe { (*self.inner.stash.get()).capacity() }
    }

    /// Owner-only: reinserts a popped message at the head via the stash. The
    /// restored message lands ahead of any prefetched ones because it was
    /// popped before them in queue order.
    pub(super) fn restore(&self, message: Envelope) {
        let new_len = unsafe {
            let stash = &mut *self.inner.stash.get();
            stash.push_front(message);
            stash.len()
        };
        // The stash publishes before the claim releases so `count()` never
        // briefly under-counts the restored message.
        self.inner.stash_count.store(new_len, Ordering::Release);
        self.inner.claimed.fetch_sub(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(super) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let slot = &self.inner.slots[0];
        f(&unsafe { (*slot.data.get()).assume_init_ref() }.bytes().data)
    }
}

#[cfg(test)]
mod tests;
