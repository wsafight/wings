use super::*;
use std::sync::atomic::AtomicPtr;

mod exec_state;
mod fast_slot;
mod ops;
pub(in crate::scheduler) use exec_state::*;
pub(in crate::scheduler) use fast_slot::*;

pub(in crate::scheduler) const MAILBOX_SEGMENT_SHIFT: usize = 3;
pub(in crate::scheduler) const MAILBOX_SEGMENT_SIZE: usize = 1 << MAILBOX_SEGMENT_SHIFT;
const MAILBOX_SEGMENT_MASK: usize = MAILBOX_SEGMENT_SIZE - 1;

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

#[repr(align(64))]
pub(super) struct Align64;

/// Cache-line-partitioned actor mailbox + execution control block.
///
/// `#[repr(C, align(64))]` with `Align64` barriers keeps the read-mostly
/// header (line 0), producer `tail` (line 1), consumer `head`/`stash` (line 2),
/// scheduling flags (line 3), and execution/cold tail (lines 4+) on distinct
/// 64-byte cache lines while avoiding the trailing padding of `CachePadded`.
#[repr(C, align(64))]
pub(super) struct SharedMailboxInner {
    // --- Cache line 0 (0..64): immutable / read-mostly hot header (58 B) ---
    pub(super) seg0: AtomicPtr<SeqSlot>,
    pub(super) extra_segs: Box<[AtomicPtr<SeqSlot>]>,
    // Daniel Lemire FastMod reciprocal: `ceil(2^64 / ring_len)` so hot-path
    // ring indexing compiles to two multiplies instead of a 64-bit hardware div.
    pub(super) slot_recip: u64,
    pub(super) pid: SchedulerPid,
    pub(super) account: ResourceAccount,
    pub(super) ring_len: u16,
    pub(super) heap_records: Option<std::num::NonZeroU16>,

    // --- Cache line 1 (64..128): producer-hot CAS counter ---
    _align_tail: Align64,
    pub(super) tail: AtomicUsize,

    // --- Cache line 2 (128..192): consumer-hot fields (owning worker only) ---
    _align_head: Align64,
    pub(super) head: UnsafeCell<usize>,
    pub(super) head_atomic: AtomicUsize,
    pub(super) stash_count: AtomicUsize,
    pub(super) claimed: AtomicUsize,
    pub(super) stash: UnsafeCell<VecDeque<Envelope>>,

    // --- Cache line 3 (192..256): scheduling flags, run-queue link & cold fields ---
    _align_sched: Align64,
    pub(super) active_or_queued: AtomicBool,
    pub(super) stopping: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) has_scheduled_timer: AtomicBool,
    // Intrusive next pointer owned by the `WorkerRunQueue` overflow list while
    // this mailbox is queued; guarded by that queue's spin lock.
    pub(in crate::scheduler) next_ready: AtomicPtr<SharedMailboxInner>,
    // Read-mostly cold fields fill the rest of this line (48 B) instead of
    // spilling the execution block onto a seventh line.
    pub(super) module: ScalarModule,
    pub(super) replies: Arc<ReplyTable>,
    pub(super) cancellation: CancellationToken,
    pub(super) live_execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    pub(super) contention_observation: Option<Arc<locks::LockContentionObservation>>,

    // --- Cache lines 4..6 (256..384): execution state lock & owner state ---
    _align_exec: Align64,
    pub(super) exec_locked: AtomicBool,
    pub(super) live_execution_locked: AtomicBool,
    pub(super) exec: UnsafeCell<ActorExecState>,
}

const _: () = assert!(std::mem::size_of::<SharedMailboxInner>() <= 384);

unsafe impl Send for SharedMailboxInner {}
unsafe impl Sync for SharedMailboxInner {}

impl SharedMailboxInner {
    /// The actor capability, derived from `pid` instead of being stored.
    #[inline]
    pub(super) fn capability(&self) -> i64 {
        wings_abi::encode_capability(self.pid.scheduler, self.pid.slot, self.pid.generation)
            .expect("installed actor pid encodes a valid capability")
    }

    #[inline(always)]
    pub(super) fn slot_index(&self, pos: usize) -> usize {
        let n = usize::from(self.ring_len);
        if pos <= u32::MAX as usize {
            let lowbits = self.slot_recip.wrapping_mul(pos as u64);
            ((u128::from(lowbits) * u128::from(n as u64)) >> 64) as usize
        } else {
            pos % n
        }
    }

    #[inline(always)]
    fn segment_len(&self, seg: usize) -> usize {
        MAILBOX_SEGMENT_SIZE.min(usize::from(self.ring_len) - (seg << MAILBOX_SEGMENT_SHIFT))
    }

    #[inline(always)]
    fn segment_slot(&self, seg: usize) -> &AtomicPtr<SeqSlot> {
        if seg == 0 {
            &self.seg0
        } else {
            &self.extra_segs[seg - 1]
        }
    }

    #[inline(always)]
    pub(super) fn slot_if_allocated(&self, idx: usize) -> Option<&SeqSlot> {
        let ptr = self
            .segment_slot(idx >> MAILBOX_SEGMENT_SHIFT)
            .load(Ordering::Acquire);
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { &*ptr.add(idx & MAILBOX_SEGMENT_MASK) })
        }
    }

    #[inline(always)]
    pub(super) fn slot_or_alloc(&self, idx: usize) -> Option<&SeqSlot> {
        let seg = idx >> MAILBOX_SEGMENT_SHIFT;
        let ptr = self.segment_slot(seg).load(Ordering::Acquire);
        let ptr = if ptr.is_null() {
            self.alloc_segment(seg)
        } else {
            ptr
        };
        if ptr.is_null() {
            None
        } else {
            Some(unsafe { &*ptr.add(idx & MAILBOX_SEGMENT_MASK) })
        }
    }

    /// Bytes currently charged for allocated growth segments.
    #[cfg(test)]
    pub(super) fn growth_charged_bytes(&self) -> u64 {
        (0..self.extra_segs.len())
            .filter(|&i| !self.extra_segs[i].load(Ordering::Acquire).is_null())
            .map(|i| self.growth_segment_bytes(i + 1))
            .sum()
    }

    /// Bytes charged to the actor account for growth segment `seg` (`>= 1`).
    /// Segment 0 is covered by the spawn charge.
    #[inline]
    fn growth_segment_bytes(&self, seg: usize) -> u64 {
        (self.segment_len(seg) * std::mem::size_of::<SeqSlot>()) as u64
    }

    #[cold]
    #[inline(never)]
    fn alloc_segment(&self, seg: usize) -> *mut SeqSlot {
        let len = self.segment_len(seg);
        let Ok(layout) = std::alloc::Layout::array::<SeqSlot>(len) else {
            return std::ptr::null_mut();
        };
        // Growth segments are charged as they are allocated, so a large
        // mailbox only pays for the depth it actually reaches. A failed
        // charge reports the mailbox as full (ordinary backpressure).
        let charge = if seg == 0 {
            None
        } else {
            match self.account.reserve_bytes(self.growth_segment_bytes(seg)) {
                Ok(charge) => Some(charge),
                Err(_) => return std::ptr::null_mut(),
            }
        };
        let raw = unsafe { std::alloc::alloc(layout) }.cast::<SeqSlot>();
        if raw.is_null() {
            return std::ptr::null_mut();
        }
        // Fresh segments always come online in ring cycle zero: positions
        // are reserved in strictly increasing `tail` order, so the first
        // scan reaching this segment still asks for `seq == base + off`.
        let base = seg << MAILBOX_SEGMENT_SHIFT;
        unsafe {
            for off in 0..len {
                raw.add(off).write(SeqSlot {
                    seq: AtomicUsize::new(base + off),
                    data: UnsafeCell::new(std::mem::MaybeUninit::uninit()),
                });
            }
        }
        match self.segment_slot(seg).compare_exchange(
            std::ptr::null_mut(),
            raw,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                // Released by `Drop` through `growth_segment_bytes`.
                if let Some(charge) = charge {
                    charge.into_raw_bytes();
                }
                raw
            }
            Err(existing) => {
                unsafe {
                    std::alloc::dealloc(raw.cast::<u8>(), layout);
                }
                existing
            }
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
        while let Some(message) = stash.pop_front() {
            message.discard(&self.account, &self.replies);
        }
        let head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        for pos in head..tail {
            if let Some(slot) = self.slot_if_allocated(self.slot_index(pos)) {
                if slot.seq.load(Ordering::Relaxed) == pos + 1 {
                    let message = unsafe { (*slot.data.get()).assume_init_read() };
                    message.discard(&self.account, &self.replies);
                }
            }
        }
        let ring_len = usize::from(self.ring_len);
        let seg0_ptr = *self.seg0.get_mut();
        if !seg0_ptr.is_null() {
            let layout = std::alloc::Layout::array::<SeqSlot>(MAILBOX_SEGMENT_SIZE.min(ring_len))
                .expect("validated segment layout");
            unsafe {
                std::alloc::dealloc(seg0_ptr.cast::<u8>(), layout);
            }
        }
        let mut growth_bytes = 0u64;
        for i in 0..self.extra_segs.len() {
            let ptr = *self.extra_segs[i].get_mut();
            if !ptr.is_null() {
                let len = MAILBOX_SEGMENT_SIZE.min(ring_len - ((i + 1) << MAILBOX_SEGMENT_SHIFT));
                let layout =
                    std::alloc::Layout::array::<SeqSlot>(len).expect("validated segment layout");
                unsafe {
                    std::alloc::dealloc(ptr.cast::<u8>(), layout);
                }
                growth_bytes += self.growth_segment_bytes(i + 1);
            }
        }
        self.account.refund_bytes(growth_bytes);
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
        module: ScalarModule,
        account: ResourceAccount,
        replies: Arc<ReplyTable>,
        cancellation: CancellationToken,
        image: DetachedProcess,
        committed_state: Option<i64>,
        extra_segs: Box<[AtomicPtr<SeqSlot>]>,
        ring_len: usize,
        heap_records: Option<std::num::NonZeroU16>,
        stash: VecDeque<Envelope>,
        contention_observation: Option<Arc<locks::LockContentionObservation>>,
    ) -> Self {
        // `count()` derives as `tail - head + stash_len`. The segmented ring
        // logically holds `ring_len` envelopes (allocated lazily in up to
        // 8-slot exact-sized segments) and the stash a small prefetch/restore run.
        let slot_recip = (u64::MAX / (ring_len as u64)).wrapping_add(1);
        let ring_len = u16::try_from(ring_len).expect("mailbox ring_len fits in u16");
        Self {
            inner: Arc::new(SharedMailboxInner {
                pid,
                module,
                account,
                replies,
                cancellation,
                seg0: AtomicPtr::new(std::ptr::null_mut()),
                extra_segs,
                ring_len,
                heap_records,
                slot_recip,
                _align_tail: Align64,
                tail: AtomicUsize::new(0),
                _align_head: Align64,
                head: UnsafeCell::new(0),
                head_atomic: AtomicUsize::new(0),
                stash: UnsafeCell::new(stash),
                stash_count: AtomicUsize::new(0),
                claimed: AtomicUsize::new(0),
                _align_sched: Align64,
                active_or_queued: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                has_scheduled_timer: AtomicBool::new(false),
                next_ready: AtomicPtr::new(std::ptr::null_mut()),
                _align_exec: Align64,
                exec_locked: AtomicBool::new(false),
                live_execution_locked: AtomicBool::new(false),
                live_execution: UnsafeCell::new(None),
                exec: UnsafeCell::new(ActorExecState {
                    image: Some(image),
                    owner: NO_WORKER,
                    last_worker: NO_WORKER,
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
            let slot = &mut *self.inner.live_execution.get();
            match (slot, snapshot) {
                (Some(boxed), Some(snap)) => **boxed = snap,
                (slot, Some(snap)) => *slot = Some(Box::new(snap)),
                (slot, None) => *slot = None,
            }
        }
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
    }

    pub(super) fn live_execution(&self) -> Option<ExecutionSnapshot> {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        let snapshot = unsafe { (*self.inner.live_execution.get()).as_deref().copied() };
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
        snapshot
    }

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        usize::from(self.inner.ring_len) - 1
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
            while let Some(message) = stash.pop_front() {
                message.discard(&self.inner.account, &self.inner.replies);
            }
            stash.shrink_to_fit();
        }
        let n = usize::from(self.inner.ring_len);
        let head = unsafe { *self.inner.head.get() };
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut drained = Vec::new();
        let _ = drained.try_reserve_exact(tail - head);
        for pos in head..tail {
            let Some(slot) = self.inner.slot_if_allocated(self.inner.slot_index(pos)) else {
                continue;
            };
            // A live producer that reserved `pos` publishes imminently; spin
            // with backoff until the envelope is visible rather than dropping it.
            let mut backoff = locks::Backoff::new();
            while slot.seq.load(Ordering::Acquire) != pos + 1 {
                backoff.snooze();
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Release);
            drained.push(message);
        }
        unsafe {
            *self.inner.head.get() = tail;
        }
        self.inner.head_atomic.store(tail, Ordering::Release);
        for message in drained {
            message.discard(&self.inner.account, &self.inner.replies);
        }
    }

    pub(super) fn set_active_or_queued(&self, active: bool) {
        self.inner.active_or_queued.store(active, Ordering::Release);
    }

    /// Control-plane enqueue admission, called under `exec_lock`: atomically
    /// claims the `active_or_queued` transition so a racing fast-path producer
    /// that already won the same transition (and is about to validate-push
    /// under this lock) cannot double-link the mailbox into a run queue.
    pub(super) fn mark_enqueued_if_nonempty(&self) -> bool {
        if !self.inner.stopping.load(Ordering::Acquire) && self.count() > 0 {
            self.inner
                .active_or_queued
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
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
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        // Dekker pair with `try_push_fast` (which publishes `tail` then
        // `fence(SeqCst)` then loads `active_or_queued`): clear
        // `active_or_queued` with `SeqCst` before reading `tail` with `SeqCst`
        // so a concurrent producer cannot miss both the active flag and our
        // emptiness check.
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        let tail = self.inner.tail.load(Ordering::SeqCst);
        let head = self.inner.head_atomic.load(Ordering::Acquire);
        let stash = self.inner.stash_count.load(Ordering::Acquire);
        let keep = tail.saturating_sub(head).saturating_add(stash) > 0
            && !self.inner.stopping.load(Ordering::Acquire);
        if keep {
            self.inner.active_or_queued.store(true, Ordering::Release);
        }
        keep
    }
}

#[cfg(test)]
mod tests;
