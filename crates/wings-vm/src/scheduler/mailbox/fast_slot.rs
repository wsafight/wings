use super::*;
use std::cell::Cell;
use std::sync::atomic::{AtomicPtr, AtomicU64, compiler_fence};

static GLOBAL_EPOCH: AtomicU64 = AtomicU64::new(1);
static READER_HEAD: AtomicPtr<ReaderSlot> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(target_os = "linux")]
mod asymmetric_barrier {
    use std::sync::OnceLock;

    const MEMBARRIER_CMD_QUERY: libc::c_int = 0;
    const MEMBARRIER_CMD_PRIVATE_EXPEDITED: libc::c_int = 1 << 3;
    const MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED: libc::c_int = 1 << 4;

    static ENABLED: OnceLock<bool> = OnceLock::new();

    pub(super) fn is_enabled() -> bool {
        *ENABLED.get_or_init(|| unsafe {
            let supported = libc::syscall(libc::SYS_membarrier, MEMBARRIER_CMD_QUERY, 0);
            if supported < 0
                || (supported & libc::c_long::from(MEMBARRIER_CMD_PRIVATE_EXPEDITED)) == 0
            {
                return false;
            }
            libc::syscall(
                libc::SYS_membarrier,
                MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED,
                0,
            ) == 0
        })
    }

    #[inline]
    pub(super) fn synchronize() {
        if is_enabled() {
            unsafe {
                libc::syscall(libc::SYS_membarrier, MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0);
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod asymmetric_barrier {
    #[inline]
    pub(super) fn is_enabled() -> bool {
        false
    }

    #[inline]
    pub(super) fn synchronize() {}
}

#[repr(align(64))]
struct ReaderSlot {
    /// `0` when the thread is not inside a `FastSlot::with_mailbox` critical
    /// section; otherwise the global epoch snapshot observed on entry.
    epoch: AtomicU64,
    /// `true` while owned by a live thread; cleared on thread exit so new
    /// threads can reuse retired slots without unbounded allocation.
    claimed: AtomicBool,
    next: AtomicPtr<ReaderSlot>,
}

struct ThreadReader {
    slot: *const ReaderSlot,
    depth: Cell<u32>,
    asymmetric: bool,
}

impl Drop for ThreadReader {
    fn drop(&mut self) {
        let slot = unsafe { &*self.slot };
        slot.epoch.store(0, Ordering::Release);
        slot.claimed.store(false, Ordering::Release);
    }
}

fn acquire_reader_slot() -> *const ReaderSlot {
    let mut cursor = READER_HEAD.load(Ordering::Acquire);
    while !cursor.is_null() {
        let slot = unsafe { &*cursor };
        if !slot.claimed.load(Ordering::Relaxed)
            && slot
                .claimed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return cursor;
        }
        cursor = slot.next.load(Ordering::Acquire);
    }
    let fresh = Box::into_raw(Box::new(ReaderSlot {
        epoch: AtomicU64::new(0),
        claimed: AtomicBool::new(true),
        next: AtomicPtr::new(std::ptr::null_mut()),
    }));
    let mut head = READER_HEAD.load(Ordering::Acquire);
    loop {
        unsafe { (*fresh).next.store(head, Ordering::Relaxed) };
        match READER_HEAD.compare_exchange_weak(head, fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return fresh,
            Err(actual) => head = actual,
        }
    }
}

thread_local! {
    static THREAD_READER: ThreadReader = ThreadReader {
        slot: acquire_reader_slot(),
        depth: Cell::new(0),
        asymmetric: asymmetric_barrier::is_enabled(),
    };
}

pub(in crate::scheduler) struct EpochGuard {
    slot: Option<*const ReaderSlot>,
    nested: bool,
}

impl EpochGuard {
    /// Pins this thread into the RCU epoch so reclamation waits for the
    /// critical section to end. Nested pins (e.g. a mailbox producer already
    /// inside `with_mailbox`) cost only a thread-local counter bump.
    #[inline]
    pub(in crate::scheduler) fn pin() -> Option<Self> {
        let result = THREAD_READER.try_with(|reader| {
            let depth = reader.depth.get();
            reader.depth.set(depth + 1);
            if depth == 0 {
                if reader.asymmetric {
                    // Asymmetric RCU (Linux `membarrier(PRIVATE_EXPEDITED)`):
                    // elides the hardware full fence on every cross-actor send;
                    // `synchronize_readers` runs outside `Mutex<State>` and
                    // issues one expedited process-wide barrier on retirement.
                    // `Acquire` on `GLOBAL_EPOCH` is required on ARM64 so the
                    // subsequent `entry.load(Acquire)` cannot reorder before
                    // observing the epoch (free on x86-64 TSO).
                    let epoch = GLOBAL_EPOCH.load(Ordering::Acquire);
                    unsafe { &*reader.slot }
                        .epoch
                        .store(epoch, Ordering::Relaxed);
                    compiler_fence(Ordering::SeqCst);
                } else {
                    // Without `membarrier` the pin must pair a full fence with
                    // the writer's scan: a bare `store(SeqCst)` (`STLR` on
                    // AArch64) followed by the `entry.load(Acquire)` (`LDAR`)
                    // in `with_mailbox` does NOT order the store before the
                    // load — ARMv8 lets the `LDAR` perform first, so a reclaimer
                    // can miss the pin and free the mailbox while `f` still
                    // dereferences it. The `fence(SeqCst)` below is a full
                    // barrier (`dmb ish`) and pairs with the matching fence in
                    // `synchronize_readers`: either the scan observes this pin
                    // at `<= retired_epoch`, or this reader observes the null
                    // entry and never touches the retired allocation.
                    let epoch = GLOBAL_EPOCH.load(Ordering::Acquire);
                    unsafe { &*reader.slot }
                        .epoch
                        .store(epoch, Ordering::Relaxed);
                    std::sync::atomic::fence(Ordering::SeqCst);
                }
                (Some(reader.slot), false)
            } else {
                (Some(reader.slot), true)
            }
        });
        result.ok().map(|(slot, nested)| Self { slot, nested })
    }
}

impl Drop for EpochGuard {
    #[inline]
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            if !self.nested {
                unsafe { &*slot }.epoch.store(0, Ordering::Release);
            }
            let _ = THREAD_READER.try_with(|reader| {
                reader.depth.set(reader.depth.get().saturating_sub(1));
            });
        }
    }
}

pub(in crate::scheduler) fn synchronize_readers(observation: Option<&locks::ContentionCounters>) {
    let retired_epoch = GLOBAL_EPOCH.fetch_add(1, Ordering::SeqCst);
    asymmetric_barrier::synchronize();
    if !asymmetric_barrier::is_enabled() {
        // Pair with the reader-side `fence(SeqCst)` in `EpochGuard::pin`: the
        // scan below must not observe a stale zero for a reader whose pin
        // store precedes its entry load in real time.
        std::sync::atomic::fence(Ordering::SeqCst);
    }
    let mut backoff = locks::Backoff::new();
    let mut failures = 0u64;
    let mut yields = 0u64;
    let mut contended_at = None;
    let mut cursor = READER_HEAD.load(Ordering::Acquire);
    while !cursor.is_null() {
        let slot = unsafe { &*cursor };
        loop {
            let active = slot.epoch.load(Ordering::SeqCst);
            if active == 0 || active > retired_epoch {
                break;
            }
            failures = failures.saturating_add(1);
            contended_at.get_or_insert_with(Instant::now);
            if backoff.snooze() {
                yields = yields.saturating_add(1);
            }
        }
        cursor = slot.next.load(Ordering::Acquire);
    }
    if let (Some(counters), Some(started)) = (observation, contended_at) {
        counters.record_contended(failures.max(1), yields, started.elapsed());
    }
}

/// Lock-free RCU/epoch-protected actor fast-lookup slot.
///
/// Readers (`with_mailbox`) never write to the `FastSlot` cache line, keeping
/// hot recipient slots in MESI Shared state across all cores. Writers (`set` /
/// `clear`, serialized under `Scheduler`'s `State` lock) publish/clear the raw
/// `Arc<SharedMailboxInner>` pointer and wait for active readers from earlier
/// epochs to finish before dropping the retired `Arc`.
///
/// Slots are packed (16 B, four per cache line) rather than padded to a full
/// line: readers never write a slot, and writers only touch it on spawn and
/// retire, so neighbouring slots share a line in MESI Shared state except
/// during those rare installs. Padding cost 64 B per configured slot, which
/// dominated the process table at million-actor capacity.
pub(in crate::scheduler) struct FastSlot {
    pub(super) generation: AtomicU32,
    entry: AtomicPtr<SharedMailboxInner>,
}

unsafe impl Send for FastSlot {}
unsafe impl Sync for FastSlot {}

const _: () = assert!(std::mem::size_of::<FastSlot>() == 16);

impl Default for FastSlot {
    fn default() -> Self {
        Self {
            generation: AtomicU32::new(0),
            entry: AtomicPtr::new(std::ptr::null_mut()),
        }
    }
}

impl Drop for FastSlot {
    fn drop(&mut self) {
        let ptr = *self.entry.get_mut();
        if !ptr.is_null() {
            unsafe {
                drop(Arc::from_raw(ptr));
            }
        }
    }
}

/// Detached raw `Arc<SharedMailboxInner>` removed from a `FastSlot` under
/// `Mutex<State>` so the RCU grace period (`synchronize_readers`) and drop
/// execute outside the global scheduler lock.
pub(in crate::scheduler) struct DetachedFastSlot(*mut SharedMailboxInner);

unsafe impl Send for DetachedFastSlot {}

impl DetachedFastSlot {
    pub(in crate::scheduler) fn reclaim(self, observation: Option<&locks::ContentionCounters>) {
        let ptr = self.0;
        std::mem::forget(self);
        synchronize_readers(observation);
        unsafe {
            drop(Arc::from_raw(ptr));
        }
    }

    pub(in crate::scheduler) fn reclaim_batch(
        mut slots: Vec<Self>,
        observation: Option<&locks::ContentionCounters>,
    ) {
        if slots.is_empty() {
            return;
        }
        synchronize_readers(observation);
        for slot in slots.drain(..) {
            let ptr = slot.0;
            std::mem::forget(slot);
            unsafe {
                drop(Arc::from_raw(ptr));
            }
        }
    }
}

impl Drop for DetachedFastSlot {
    fn drop(&mut self) {
        synchronize_readers(None);
        unsafe {
            drop(Arc::from_raw(self.0));
        }
    }
}

impl FastSlot {
    #[must_use]
    pub(in crate::scheduler) fn set(
        &self,
        generation: u32,
        mailbox: &SharedMailbox,
    ) -> Option<DetachedFastSlot> {
        let raw = Arc::into_raw(Arc::clone(&mailbox.inner)) as *mut SharedMailboxInner;
        let previous = self.entry.swap(raw, Ordering::AcqRel);
        self.generation.store(generation, Ordering::Release);
        (!previous.is_null()).then(|| DetachedFastSlot(previous))
    }

    #[inline]
    pub(in crate::scheduler) fn detach(&self) -> Option<DetachedFastSlot> {
        self.generation.store(0, Ordering::Release);
        let previous = self.entry.swap(std::ptr::null_mut(), Ordering::AcqRel);
        (!previous.is_null()).then(|| DetachedFastSlot(previous))
    }

    pub(in crate::scheduler) fn clear(&self, observation: Option<&locks::ContentionCounters>) {
        if let Some(detached) = self.detach() {
            detached.reclaim(observation);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn with_mailbox<R>(
        &self,
        generation: u32,
        _observation: Option<&locks::ContentionCounters>,
        f: impl FnOnce(&SharedMailbox) -> R,
    ) -> Option<R> {
        if self.generation.load(Ordering::Relaxed) != generation {
            return None;
        }
        let _guard = EpochGuard::pin()?;
        let ptr = self.entry.load(Ordering::Acquire);
        if ptr.is_null() || self.generation.load(Ordering::Acquire) != generation {
            return None;
        }
        // Safety: `_guard` pins this thread at an epoch `<= retired_epoch` for
        // any concurrent `clear`/`set` that removes `ptr`, so `ptr` remains
        // valid for the entire duration of `f`. `ManuallyDrop` borrows the
        // `Arc` without touching its refcount.
        let mailbox = std::mem::ManuallyDrop::new(SharedMailbox {
            inner: unsafe { Arc::from_raw(ptr) },
        });
        if mailbox.is_retired() {
            return None;
        }
        Some(f(&mailbox))
    }
}
