use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU32};

mod chunk;
mod exec_state;
mod fast_slot;
mod ops;
use chunk::MAILBOX_CHUNK_MASK;
pub(in crate::scheduler) use chunk::{Chunk, MAILBOX_CHUNK_SIZE};
pub(in crate::scheduler) use exec_state::*;
pub(in crate::scheduler) use fast_slot::*;

/// High bit of `tail`, held briefly by the producer that wins a chunk-boundary
/// reservation while it reuses `spare_chunk` or allocates and links the next
/// `Chunk`.
const TAIL_LOCK_BIT: usize = 1usize << (usize::BITS - 1);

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
/// Explicit byte padding keeps the read-mostly header (line 0), producer
/// `tail`/`tail_chunk`/`spare_chunk` (line 1), consumer
/// `head`/`head_chunk`/`stash` (line 2), scheduling/cold fields (line 3), and
/// execution state (line 4) on distinct 64-byte cache lines. The struct itself
/// stays eight-byte aligned, so `Arc` does not insert a 48-byte alignment gap
/// between its header and the mailbox, and the unused tail of line 4 is not
/// rounded up to a full 64-byte line.
#[repr(C)]
pub(super) struct SharedMailboxInner {
    // --- Cache line 0 (0..64): read-mostly header & chunk accounting ---
    pub(super) first_chunk: AtomicPtr<Chunk>,
    /// Number of currently allocated chunks (chain + spare). The first chunk is
    /// pre-paid by `reserve_actor` at spawn time; every chunk beyond the first
    /// (`chunk_tokens.saturating_sub(1)`) is dynamically charged to `account`
    /// and refunded when freed.
    pub(super) chunk_tokens: AtomicUsize,
    pub(super) pid: SchedulerPid,
    pub(super) account: ResourceAccount,
    /// Envelopes the owner may stage in its private stash per ring pop.
    pub(super) prefetch_limit: u8,
    /// Scheduler-wide backlog gauge this mailbox keeps up to date.
    pub(super) gauge: Arc<super::queue_gauge::QueueGauge>,
    pub(super) heap_records: Option<std::num::NonZeroU16>,
    _pad_header: [u8; 6],

    // --- Cache line 1 (64..128): producer-hot CAS state ---
    /// Logical producer position in the low 63 bits; `TAIL_LOCK_BIT` set while
    /// a producer is installing a new chunk at a chunk boundary.
    pub(super) tail: AtomicUsize,
    /// Chunk covering the current `tail` position (null until the first push).
    pub(super) tail_chunk: AtomicPtr<Chunk>,
    /// Single recyclable chunk cached between consumer retirement and the next
    /// chunk-boundary push so steady-state streams allocate zero chunks.
    pub(super) spare_chunk: AtomicPtr<Chunk>,
    _pad_producer: [u8; 40],

    // --- Cache line 2 (128..192): consumer-hot fields (owning worker only) ---
    pub(super) head: UnsafeCell<usize>,
    pub(super) head_chunk: UnsafeCell<*mut Chunk>,
    /// Messages the owner has handed out for execution, counted from the
    /// start of the mailbox. Only the owner writes it, with a single store, and
    /// it never exceeds `tail`. Every question observers ask ("is there work?",
    /// "how many are queued?") is `tail - popped`, one load of each counter, so
    /// no reader ever combines several variables that are updated separately.
    /// Admission is not decided here: it is the owner account's `messages`
    /// quota, charged when the envelope is created.
    pub(super) popped: AtomicUsize,
    pub(super) stash: UnsafeCell<VecDeque<Envelope>>,
    _pad_consumer: [u8; 8],

    // --- Cache line 3 (192..256): scheduling flags, run-queue link & cold fields ---
    pub(super) active_or_queued: AtomicBool,
    pub(super) stopping: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) has_scheduled_timer: AtomicBool,
    /// When a sampled idle-to-runnable transition happened, in microseconds
    /// on the wrapping 32-bit clock `latency::monotonic_us32` (`0` = none).
    /// A `u32` fills the space after the four flags above; only differences
    /// are ever used.
    pub(super) ready_at_us: AtomicU32,
    // Intrusive next pointer owned by the `WorkerRunQueue` overflow list while
    // this mailbox is queued; guarded by that queue's spin lock.
    pub(in crate::scheduler) next_ready: AtomicPtr<SharedMailboxInner>,
    // Read-mostly cold fields fill the rest of this region before execution
    // state begins at the next 64-byte struct offset.
    pub(super) module: ScalarModule,
    pub(super) replies: Arc<ReplyTable>,
    pub(super) cancellation: CancellationToken,
    pub(super) live_execution: UnsafeCell<Option<Box<ExecutionSnapshot>>>,
    pub(super) contention_observation: Option<Arc<locks::LockContentionObservation>>,

    // --- Cache line 4 (256..344): execution state lock & owner state ---
    pub(super) exec_locked: AtomicBool,
    pub(super) live_execution_locked: AtomicBool,
    pub(super) exec: UnsafeCell<ActorExecState>,
}

const _: () = assert!(std::mem::align_of::<SharedMailboxInner>() == 8);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, tail) == 64);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, head) == 128);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, active_or_queued) == 192);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, exec_locked) == 256);
const _: () = assert!(std::mem::offset_of!(SharedMailboxInner, exec) == 264);
const _: () = assert!(std::mem::size_of::<SharedMailboxInner>() == 344);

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
    pub(super) fn tail_pos(&self) -> usize {
        self.tail.load(Ordering::Acquire) & !TAIL_LOCK_BIT
    }

    #[inline(always)]
    pub(super) fn tail_pos_seqcst(&self) -> usize {
        self.tail.load(Ordering::SeqCst) & !TAIL_LOCK_BIT
    }
}

impl Drop for SharedMailboxInner {
    /// `MaybeUninit` slots never run destructors, so any envelope left
    /// published-but-unpopped (retired mailbox dropped without a prior
    /// `retire_clear`, or a late producer racing `retire_clear`) would leak its
    /// reservation. Dropping the inner value means no concurrent access
    /// remains, so drain remaining envelopes and reclaim every chunk here.
    fn drop(&mut self) {
        let mut stash = std::mem::take(self.stash.get_mut());
        while let Some(message) = stash.pop_front() {
            message.discard(&self.account, &self.replies);
        }
        let head = *self.head.get_mut();
        let tail = *self.tail.get_mut() & !TAIL_LOCK_BIT;
        // Whatever was still queued leaves the scheduler-wide gauge with us.
        let still_queued = tail.saturating_sub(*self.popped.get_mut());
        self.gauge.add(-(still_queued as i64));
        let mut cur = *self.head_chunk.get_mut();
        if cur.is_null() {
            cur = *self.first_chunk.get_mut();
        }
        for pos in head..tail {
            while !cur.is_null() && pos >= unsafe { (*cur).base } + MAILBOX_CHUNK_SIZE {
                let next = unsafe { *(*cur).next.get_mut() };
                self.free_chunk(cur);
                cur = next;
            }
            if cur.is_null() {
                break;
            }
            let off = pos & MAILBOX_CHUNK_MASK;
            if unsafe { *(*cur).slots[off].ready.get_mut() } != 0 {
                let message = unsafe { (*(*cur).slots[off].data.get()).assume_init_read() };
                message.discard(&self.account, &self.replies);
            }
        }
        while !cur.is_null() {
            let next = unsafe { *(*cur).next.get_mut() };
            self.free_chunk(cur);
            cur = next;
        }
        let spare = *self.spare_chunk.get_mut();
        if !spare.is_null() {
            self.free_chunk(spare);
        }
        debug_assert_eq!(*self.chunk_tokens.get_mut(), 0);
    }
}

pub(super) enum FastPushError {
    /// The mailbox could not take another ring chunk within its byte quota.
    ResourceExhausted,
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
        prefetch_limit: usize,
        gauge: Arc<super::queue_gauge::QueueGauge>,
        heap_records: Option<std::num::NonZeroU16>,
        stash: VecDeque<Envelope>,
        contention_observation: Option<Arc<locks::LockContentionObservation>>,
    ) -> Self {
        Self {
            inner: Arc::new(SharedMailboxInner {
                first_chunk: AtomicPtr::new(std::ptr::null_mut()),
                chunk_tokens: AtomicUsize::new(0),
                pid,
                account,
                prefetch_limit: u8::try_from(prefetch_limit).expect("prefetch limit fits in u8"),
                gauge,
                heap_records,
                _pad_header: [0; 6],
                tail: AtomicUsize::new(0),
                tail_chunk: AtomicPtr::new(std::ptr::null_mut()),
                spare_chunk: AtomicPtr::new(std::ptr::null_mut()),
                _pad_producer: [0; 40],
                head: UnsafeCell::new(0),
                head_chunk: UnsafeCell::new(std::ptr::null_mut()),
                popped: AtomicUsize::new(0),
                stash: UnsafeCell::new(stash),
                _pad_consumer: [0; 8],
                active_or_queued: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                has_scheduled_timer: AtomicBool::new(false),
                ready_at_us: AtomicU32::new(0),
                next_ready: AtomicPtr::new(std::ptr::null_mut()),
                module,
                replies,
                cancellation,
                live_execution: UnsafeCell::new(None),
                contention_observation,
                exec_locked: AtomicBool::new(false),
                live_execution_locked: AtomicBool::new(false),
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

    /// Messages enqueued and not yet handed out for execution: published
    /// entries, entries the owner moved into its private stash, and slots a
    /// producer has reserved but not yet published (a conservative count while
    /// a producer sits between its CAS and slot publish). Two monotonic
    /// counters, one load each; `popped` never exceeds `tail`.
    #[inline]
    pub(super) fn queued(&self) -> usize {
        let popped = self.inner.popped.load(Ordering::Acquire);
        self.inner.tail_pos().saturating_sub(popped)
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
    /// producers may still be finishing a CAS or boundary chunk install, so
    /// the drain waits for any reserved-but-unpublished slot instead of losing
    /// it.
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
        unsafe {
            let stash = &mut *self.inner.stash.get();
            while let Some(message) = stash.pop_front() {
                message.discard(&self.inner.account, &self.inner.replies);
            }
            stash.shrink_to_fit();
        }
        // Wait out any in-flight boundary chunk installation so `tail` reflects
        // linked chunks.
        let mut backoff = locks::Backoff::new();
        let tail = loop {
            let raw = self.inner.tail.load(Ordering::Acquire);
            if (raw & TAIL_LOCK_BIT) == 0 {
                break raw;
            }
            backoff.snooze();
        };
        let head = unsafe { *self.inner.head.get() };
        let mut drained = Vec::new();
        let _ = drained.try_reserve_exact(tail.saturating_sub(head));
        for pos in head..tail {
            let chunk = unsafe { self.ensure_head_chunk(pos) };
            let off = pos & MAILBOX_CHUNK_MASK;
            let mut slot_backoff = locks::Backoff::new();
            while unsafe { (*chunk).slots[off].ready.load(Ordering::Acquire) } == 0 {
                slot_backoff.snooze();
            }
            let message = unsafe { (*(*chunk).slots[off].data.get()).assume_init_read() };
            drained.push(message);
        }
        unsafe {
            *self.inner.head.get() = tail;
        }
        // Every enqueued message was either discarded above or is being
        // discarded below, so nothing remains queued.
        let still_queued = tail.saturating_sub(self.inner.popped.load(Ordering::Relaxed));
        self.inner.popped.store(tail, Ordering::Release);
        self.inner.gauge.add(-(still_queued as i64));
        // Reclaim any cached spare chunk immediately; the single remaining tail
        // chunk (if any) is freed when `SharedMailboxInner` drops.
        self.inner.release_spare_chunk();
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
        if !self.inner.stopping.load(Ordering::Acquire) && self.queued() > 0 {
            self.inner
                .active_or_queued
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            false
        }
    }

    /// Owner-only emptiness check: nothing is queued when every enqueued
    /// message has been handed out (`popped == tail`).
    #[inline]
    pub(super) fn owner_is_empty(&self) -> bool {
        self.inner.tail_pos() == self.inner.popped.load(Ordering::Relaxed)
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
        // Reclaim any burst-grown stash backing and cached spare chunk while we
        // still hold exclusive consumer ownership before publishing
        // `active_or_queued = false`.
        unsafe {
            let stash = &mut *self.inner.stash.get();
            if stash.capacity() > 0 {
                stash.shrink_to_fit();
            }
        }
        self.inner.release_spare_chunk();
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        if self.inner.tail_pos_seqcst() != self.inner.popped.load(Ordering::Relaxed) {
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
        let tail = self.inner.tail_pos_seqcst();
        let keep = tail != self.inner.popped.load(Ordering::Relaxed)
            && !self.inner.stopping.load(Ordering::Acquire);
        if keep {
            self.inner.active_or_queued.store(true, Ordering::Release);
        }
        keep
    }
}

#[cfg(test)]
mod tests;
