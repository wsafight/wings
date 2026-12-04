use super::*;
use std::cell::Cell;
use std::sync::atomic::{AtomicPtr, AtomicU64};

static GLOBAL_EPOCH: AtomicU64 = AtomicU64::new(1);
static READER_HEAD: AtomicPtr<ReaderSlot> = AtomicPtr::new(std::ptr::null_mut());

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
    };
}

struct EpochGuard {
    slot: Option<*const ReaderSlot>,
    nested: bool,
}

impl EpochGuard {
    #[inline]
    fn pin() -> Self {
        let result = THREAD_READER.try_with(|reader| {
            let depth = reader.depth.get();
            reader.depth.set(depth + 1);
            if depth == 0 {
                let epoch = GLOBAL_EPOCH.load(Ordering::Relaxed);
                // SeqCst pairs with `synchronize_readers`'s `fetch_add(SeqCst)`
                // so a reader that loads an entry before it is cleared is
                // guaranteed to be observed as pinned at `<= retired_epoch`.
                unsafe { &*reader.slot }
                    .epoch
                    .store(epoch, Ordering::SeqCst);
                (Some(reader.slot), false)
            } else {
                (Some(reader.slot), true)
            }
        });
        match result {
            Ok((slot, nested)) => Self { slot, nested },
            Err(_) => Self {
                slot: None,
                nested: true,
            },
        }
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

fn synchronize_readers(observation: Option<&locks::ContentionCounters>) {
    let retired_epoch = GLOBAL_EPOCH.fetch_add(1, Ordering::SeqCst);
    let mut backoff = locks::Backoff::new();
    let mut failures = 0u64;
    let mut yields = 0u64;
    let mut contended_at = None;
    let mut cursor = READER_HEAD.load(Ordering::Acquire);
    while !cursor.is_null() {
        let slot = unsafe { &*cursor };
        loop {
            let active = slot.epoch.load(Ordering::Acquire);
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
#[repr(align(64))]
pub(in crate::scheduler) struct FastSlot {
    pub(super) generation: AtomicU32,
    entry: AtomicPtr<SharedMailboxInner>,
}

unsafe impl Send for FastSlot {}
unsafe impl Sync for FastSlot {}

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

impl FastSlot {
    pub(in crate::scheduler) fn set(
        &self,
        generation: u32,
        mailbox: &SharedMailbox,
        observation: Option<&locks::ContentionCounters>,
    ) {
        let raw = Arc::into_raw(Arc::clone(&mailbox.inner)) as *mut SharedMailboxInner;
        let previous = self.entry.swap(raw, Ordering::AcqRel);
        self.generation.store(generation, Ordering::Release);
        if !previous.is_null() {
            synchronize_readers(observation);
            unsafe {
                drop(Arc::from_raw(previous));
            }
        }
    }

    pub(in crate::scheduler) fn clear(&self, observation: Option<&locks::ContentionCounters>) {
        self.generation.store(0, Ordering::Release);
        let previous = self.entry.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !previous.is_null() {
            synchronize_readers(observation);
            unsafe {
                drop(Arc::from_raw(previous));
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn with_mailbox<R>(
        &self,
        generation: u32,
        _observation: Option<&locks::ContentionCounters>,
        f: impl FnOnce(&SharedMailbox) -> R,
    ) -> Option<R> {
        if self.generation.load(Ordering::Acquire) != generation {
            return None;
        }
        let _guard = EpochGuard::pin();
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
