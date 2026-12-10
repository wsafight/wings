use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU64};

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

#[repr(align(64))]
pub(super) struct Align64;

/// Cache-line-partitioned actor mailbox + execution control block.
///
/// `#[repr(C, align(64))]` with `Align64` barriers keeps the read-mostly
/// header (line 0), producer `tail`/`tail_chunk`/`cached_head`/`spare_chunk`
/// (line 1), consumer `head`/`head_chunk`/`stash` (line 2), scheduling flags
/// (line 3), and execution/cold tail (lines 4+) on distinct 64-byte cache lines
/// while staying within 384 bytes.
#[repr(C, align(64))]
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
    pub(super) capacity: u16,
    pub(super) heap_records: Option<std::num::NonZeroU16>,

    // --- Cache line 1 (64..128): producer-hot CAS state ---
    _align_tail: Align64,
    /// Logical producer position in the low 63 bits; `TAIL_LOCK_BIT` set while
    /// a producer is installing a new chunk at a chunk boundary.
    pub(super) tail: AtomicUsize,
    /// Chunk covering the current `tail` position (null until the first push).
    pub(super) tail_chunk: AtomicPtr<Chunk>,
    /// Producer-local cached snapshot of effective head so hot pushes avoid
    /// pulling the consumer cache line across cores until the queue nears full.
    pub(super) cached_head: AtomicUsize,
    /// Single recyclable chunk cached between consumer retirement and the next
    /// chunk-boundary push so steady-state streams allocate zero chunks.
    pub(super) spare_chunk: AtomicPtr<Chunk>,

    // --- Cache line 2 (128..192): consumer-hot fields (owning worker only) ---
    _align_head: Align64,
    pub(super) head: UnsafeCell<usize>,
    pub(super) head_chunk: UnsafeCell<*mut Chunk>,
    pub(super) head_atomic: AtomicUsize,
    /// Packed owner-written counters: low 32 bits = `stash_count`, high 32 bits
    /// = `claimed` (popped-but-not-started messages). Packing both into one
    /// word lets `pop_for_claim`, `mark_started`, and `restore` update counts
    /// with a single non-RMW store and prevents torn sums in readers.
    pub(super) stash_and_claimed: AtomicU64,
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
    pub(super) fn tail_pos(&self) -> usize {
        self.tail.load(Ordering::Acquire) & !TAIL_LOCK_BIT
    }

    #[inline(always)]
    pub(super) fn tail_pos_relaxed(&self) -> usize {
        self.tail.load(Ordering::Relaxed) & !TAIL_LOCK_BIT
    }

    #[inline(always)]
    pub(super) fn tail_pos_seqcst(&self) -> usize {
        self.tail.load(Ordering::SeqCst) & !TAIL_LOCK_BIT
    }

    #[inline(always)]
    pub(super) fn unpack_stash_claimed(packed: u64) -> (usize, usize) {
        ((packed as u32) as usize, (packed >> 32) as usize)
    }

    #[inline(always)]
    pub(super) fn pack_stash_claimed(stash: usize, claimed: usize) -> u64 {
        debug_assert!(stash <= u32::MAX as usize && claimed <= u32::MAX as usize);
        ((claimed as u64) << 32) | (stash as u64)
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
        capacity: usize,
        heap_records: Option<std::num::NonZeroU16>,
        stash: VecDeque<Envelope>,
        contention_observation: Option<Arc<locks::LockContentionObservation>>,
    ) -> Self {
        let capacity = u16::try_from(capacity).expect("mailbox capacity fits in u16");
        Self {
            inner: Arc::new(SharedMailboxInner {
                first_chunk: AtomicPtr::new(std::ptr::null_mut()),
                chunk_tokens: AtomicUsize::new(0),
                pid,
                account,
                capacity,
                heap_records,
                _align_tail: Align64,
                tail: AtomicUsize::new(0),
                tail_chunk: AtomicPtr::new(std::ptr::null_mut()),
                cached_head: AtomicUsize::new(0),
                spare_chunk: AtomicPtr::new(std::ptr::null_mut()),
                _align_head: Align64,
                head: UnsafeCell::new(0),
                head_chunk: UnsafeCell::new(std::ptr::null_mut()),
                head_atomic: AtomicUsize::new(0),
                stash_and_claimed: AtomicU64::new(0),
                stash: UnsafeCell::new(stash),
                _align_sched: Align64,
                active_or_queued: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                has_scheduled_timer: AtomicBool::new(false),
                next_ready: AtomicPtr::new(std::ptr::null_mut()),
                module,
                replies,
                cancellation,
                live_execution: UnsafeCell::new(None),
                contention_observation,
                _align_exec: Align64,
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

    #[inline]
    pub(super) fn capacity(&self) -> usize {
        usize::from(self.inner.capacity)
    }

    /// Logical occupancy: published queue length, the owner stash, and
    /// popped-but-not-started claim messages. `tail` counts producer
    /// reservations, so this is conservative (never under-counts) while a
    /// producer is between its CAS and slot publish.
    pub(super) fn count(&self) -> usize {
        let head = self.inner.head_atomic.load(Ordering::Acquire);
        let (stash, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Acquire),
        );
        self.inner.tail_pos().saturating_sub(head) + stash + claimed
    }

    #[inline]
    pub(super) fn occupancy_hint(&self) -> usize {
        let head = self.inner.head_atomic.load(Ordering::Relaxed);
        let (stash, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        self.inner.tail_pos_relaxed().saturating_sub(head) + stash + claimed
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
        let (_, claimed) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Relaxed),
        );
        self.inner.stash_and_claimed.store(
            SharedMailboxInner::pack_stash_claimed(0, claimed),
            Ordering::Relaxed,
        );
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
        self.inner.head_atomic.store(tail, Ordering::Release);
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
        self.inner.tail_pos() == head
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
        let head = unsafe { *self.inner.head.get() };
        if self.inner.tail_pos_seqcst() != head {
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
        let head = self.inner.head_atomic.load(Ordering::Acquire);
        let (stash, _) = SharedMailboxInner::unpack_stash_claimed(
            self.inner.stash_and_claimed.load(Ordering::Acquire),
        );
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
