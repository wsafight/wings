mod queues;
mod wake;

pub(super) use queues::RunQueues;
pub(super) use wake::{WakeSignal, WorkerWakeHub};

use super::*;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::AtomicPtr;
use std::thread::Thread;

pub(super) const WAKE_GLOBAL_BIT: u32 = 1 << 31;
const MAX_STEAL_BATCH: usize = 16;
const MAX_LIFO_STREAK: u8 = 3;

/// Cache-line isolated per-worker run queue (BEAM `ErtsRunQueue` + lock-free
/// single-slot fast handoff + Go/Tokio-style bounded LIFO slot). 0 <-> 1
/// transitions bypass `lock` and the heap-backed `VecDeque` completely.
#[repr(C, align(64))]
pub(super) struct WorkerRunQueue {
    fast_slot: AtomicPtr<SharedMailboxInner>,
    lifo_slot: AtomicPtr<SharedMailboxInner>,
    queue_len: AtomicUsize,
    pub(super) active: AtomicU32,
    lock: AtomicBool,
    lifo_streak: UnsafeCell<u8>,
    queue: UnsafeCell<VecDeque<SharedMailbox>>,
    // Separate cache line for per-worker telemetry counters so hot completions
    // never bounce across cores or false-share with `fast_slot`/`lock`.
    completed_messages: CachePadded<AtomicU64>,
    failed_messages: AtomicU64,
}

// Safety: `lifo_slot` and `fast_slot` own `Arc::into_raw` pointers exchanged
// atomically; `lifo_streak` is accessed solely by the owning worker in `pop`;
// `queue` is only accessed while `lock` is held with Acquire/Release ordering.
unsafe impl Send for WorkerRunQueue {}
unsafe impl Sync for WorkerRunQueue {}

impl Drop for WorkerRunQueue {
    fn drop(&mut self) {
        let lifo_raw = *self.lifo_slot.get_mut();
        if !lifo_raw.is_null() {
            // Safety: `lifo_raw` was produced by `Arc::into_raw` in `push_lifo`.
            unsafe {
                drop(Arc::from_raw(lifo_raw));
            }
        }
        let raw = *self.fast_slot.get_mut();
        if !raw.is_null() {
            // Safety: `raw` was produced by `Arc::into_raw` in `push`/`remove_slot`.
            unsafe {
                drop(Arc::from_raw(raw));
            }
        }
    }
}

impl WorkerRunQueue {
    fn new(capacity: usize) -> Result<Self, String> {
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(capacity)
            .map_err(|_| "scheduler worker run queue allocation failed")?;
        Ok(Self {
            lifo_slot: AtomicPtr::new(std::ptr::null_mut()),
            fast_slot: AtomicPtr::new(std::ptr::null_mut()),
            queue_len: AtomicUsize::new(0),
            active: AtomicU32::new(0),
            lock: AtomicBool::new(false),
            lifo_streak: UnsafeCell::new(0),
            queue: UnsafeCell::new(queue),
            completed_messages: CachePadded(AtomicU64::new(0)),
            failed_messages: AtomicU64::new(0),
        })
    }

    #[inline]
    fn len(&self, ordering: Ordering) -> usize {
        usize::from(!self.lifo_slot.load(ordering).is_null())
            + usize::from(!self.fast_slot.load(ordering).is_null())
            + self.queue_len.load(ordering)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.lifo_slot.load(Ordering::Acquire).is_null()
            && self.fast_slot.load(Ordering::Acquire).is_null()
            && self.queue_len.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn is_empty_seqcst(&self) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        self.is_empty()
    }

    /// Dekker-safe bit clear: `fetch_and(SeqCst)` orders clearing `bit` before
    /// the subsequent `Acquire` emptiness check, so a racing producer that
    /// pushed after the clear either observes `bit == 0` and re-sets it or is
    /// observed by `is_empty()` here and re-published via `fetch_or(Release)`.
    #[inline]
    fn clear_ready_if_empty(&self, ready_mask: &AtomicU32, bit: u32) -> bool {
        ready_mask.fetch_and(!bit, Ordering::SeqCst);
        if !self.is_empty() {
            ready_mask.fetch_or(bit, Ordering::Release);
            return false;
        }
        true
    }

    fn push_lifo(&self, mailbox: SharedMailbox, ready_mask: &AtomicU32, bit: u32) -> (bool, bool) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        let prev = self.lifo_slot.swap(raw, Ordering::AcqRel);
        if prev.is_null() {
            if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
                ready_mask.fetch_or(bit, Ordering::Release);
            }
            let fifo_empty = self.fast_slot.load(Ordering::Relaxed).is_null()
                && self.queue_len.load(Ordering::Relaxed) == 0;
            let congested = !fifo_empty || self.active.load(Ordering::Relaxed) > 0;
            return (fifo_empty, congested);
        }
        // Demote the previously cached LIFO actor into the FIFO queue so it
        // remains runnable and stealable.
        let displaced = SharedMailbox {
            inner: unsafe { Arc::from_raw(prev) },
        };
        let (_, congested) = self.push(displaced, ready_mask, bit);
        (false, congested || true)
    }

    fn push(&self, mailbox: SharedMailbox, ready_mask: &AtomicU32, bit: u32) -> (bool, bool) {
        if self.queue_len.load(Ordering::Relaxed) == 0 {
            let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
            if self
                .fast_slot
                .compare_exchange(
                    std::ptr::null_mut(),
                    raw,
                    Ordering::Release,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
                    ready_mask.fetch_or(bit, Ordering::Release);
                }
                let congested = self.active.load(Ordering::Relaxed) > 0
                    || self.queue_len.load(Ordering::Relaxed) > 0;
                return (true, congested);
            }
            let mailbox = SharedMailbox {
                // Safety: CAS failed so ownership of `raw` remains here.
                inner: unsafe { Arc::from_raw(raw) },
            };
            return self.push_overflow(mailbox, ready_mask, bit);
        }
        self.push_overflow(mailbox, ready_mask, bit)
    }

    fn push_overflow(
        &self,
        mailbox: SharedMailbox,
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> (bool, bool) {
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        queue.push_back(mailbox);
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::Release);
        if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
            ready_mask.fetch_or(bit, Ordering::Release);
        }
        let total = qlen + usize::from(!self.fast_slot.load(Ordering::Relaxed).is_null());
        let congested = total > 1 || self.active.load(Ordering::Relaxed) > 0;
        self.lock.store(false, Ordering::Release);
        (total == 1, congested)
    }

    fn pop(&self, ready_mask: &AtomicU32, bit: u32) -> Option<SharedMailbox> {
        loop {
            let has_fifo = !self.fast_slot.load(Ordering::Relaxed).is_null()
                || self.queue_len.load(Ordering::Relaxed) > 0;
            let streak = unsafe { *self.lifo_streak.get() };
            if (!has_fifo || streak < MAX_LIFO_STREAK)
                && !self.lifo_slot.load(Ordering::Relaxed).is_null()
            {
                let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
                if !raw.is_null() {
                    unsafe {
                        *self.lifo_streak.get() = if has_fifo { streak + 1 } else { 0 };
                    }
                    // Defer clearing `ready_mask` until `pop` actually observes
                    // an empty queue below, avoiding global `ready_mask` RMW
                    // bouncing and 7 SeqCst barriers on every 0 <-> 1 pop.
                    return Some(SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    });
                }
            }
            if !self.fast_slot.load(Ordering::Relaxed).is_null() {
                let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
                if !raw.is_null() {
                    unsafe {
                        *self.lifo_streak.get() = 0;
                    }
                    return Some(SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    });
                }
            }
            if self.queue_len.load(Ordering::Acquire) > 0 {
                locks::spin_lock(&self.lock, None);
                let queue = unsafe { &mut *self.queue.get() };
                let item = queue.pop_front();
                let qlen = queue.len();
                self.queue_len.store(qlen, Ordering::Release);
                self.lock.store(false, Ordering::Release);
                if item.is_some() {
                    unsafe {
                        *self.lifo_streak.get() = 0;
                    }
                    return item;
                }
            }
            if (ready_mask.load(Ordering::Acquire) & bit) != 0 {
                if !self.clear_ready_if_empty(ready_mask, bit) {
                    continue;
                }
            } else if !self.is_empty() {
                continue;
            }
            return None;
        }
    }

    fn push_batch(&self, items: &mut [Option<SharedMailbox>], ready_mask: &AtomicU32, bit: u32) {
        let mut iter = items.iter_mut().filter_map(Option::take).peekable();
        if iter.peek().is_none() {
            return;
        }
        if self.queue_len.load(Ordering::Relaxed) == 0 {
            if let Some(first) = iter.next() {
                let raw = Arc::into_raw(first.inner) as *mut SharedMailboxInner;
                if self
                    .fast_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::Release,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    if iter.peek().is_none() {
                        if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
                            ready_mask.fetch_or(bit, Ordering::Release);
                        }
                        return;
                    }
                } else {
                    let first = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    locks::spin_lock(&self.lock, None);
                    let queue = unsafe { &mut *self.queue.get() };
                    queue.push_back(first);
                    for mailbox in iter {
                        queue.push_back(mailbox);
                    }
                    self.queue_len.store(queue.len(), Ordering::Release);
                    if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
                        ready_mask.fetch_or(bit, Ordering::Release);
                    }
                    self.lock.store(false, Ordering::Release);
                    return;
                }
            }
        }
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        for mailbox in iter {
            queue.push_back(mailbox);
        }
        self.queue_len.store(queue.len(), Ordering::Release);
        if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
            ready_mask.fetch_or(bit, Ordering::Release);
        }
        self.lock.store(false, Ordering::Release);
    }

    fn try_steal_batch(
        &self,
        out: &mut [Option<SharedMailbox>; MAX_STEAL_BATCH],
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> usize {
        let total = self.len(Ordering::Acquire);
        let active = self.active.load(Ordering::Acquire);
        if total == 0 || (total == 1 && active == 0) {
            return 0;
        }
        let mut stolen = 0;
        // Always steal `fast_slot` first (lock-free, oldest waiting actor).
        if !self.fast_slot.load(Ordering::Acquire).is_null() {
            let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                out[0] = Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                });
                stolen = 1;
            }
        }
        // If the victim still has a congested overflow queue, batch-steal up to
        // half of the remaining stealable work (capped at MAX_STEAL_BATCH) in
        // one non-blocking try_lock acquisition.
        let qlen_hint = self.queue_len.load(Ordering::Acquire);
        let want_more = if stolen == 0 {
            qlen_hint > 0
        } else {
            let remaining_stealable = if active > 0 {
                qlen_hint
            } else {
                qlen_hint.saturating_sub(1)
            };
            remaining_stealable >= 2
        };
        if want_more
            && self
                .lock
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let queue = unsafe { &mut *self.queue.get() };
            let has_fast = !self.fast_slot.load(Ordering::Relaxed).is_null();
            let has_lifo = !self.lifo_slot.load(Ordering::Relaxed).is_null();
            let cur_total = usize::from(has_lifo) + usize::from(has_fast) + queue.len();
            let stealable = if self.active.load(Ordering::Relaxed) > 0 {
                cur_total
            } else {
                cur_total.saturating_sub(1)
            };
            let target = if stealable > 0 {
                (stealable / 2)
                    .clamp(usize::from(stolen == 0), MAX_STEAL_BATCH - stolen)
                    .min(queue.len())
            } else {
                0
            };
            for slot in out.iter_mut().skip(stolen).take(target) {
                if let Some(item) = queue.pop_front() {
                    *slot = Some(item);
                    stolen += 1;
                } else {
                    break;
                }
            }
            let qlen = queue.len();
            self.queue_len.store(qlen, Ordering::Release);
            self.lock.store(false, Ordering::Release);
        }
        if stolen == 0
            && (self.active.load(Ordering::Acquire) > 0 || self.len(Ordering::Acquire) > 1)
            && !self.lifo_slot.load(Ordering::Acquire).is_null()
        {
            let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
            if !raw.is_null() {
                out[0] = Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                });
                stolen = 1;
            }
        }
        if stolen > 0 && self.is_empty() {
            self.clear_ready_if_empty(ready_mask, bit);
        }
        stolen
    }

    fn load(&self) -> usize {
        self.len(Ordering::Relaxed) + self.active.load(Ordering::Relaxed) as usize
    }

    fn remove_slot(&self, slot: usize, ready_mask: &AtomicU32, bit: u32) -> Option<SharedMailbox> {
        if !self.lifo_slot.load(Ordering::Acquire).is_null() {
            let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                let mailbox = SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                };
                if mailbox.inner.pid.slot as usize == slot {
                    if self.is_empty() {
                        self.clear_ready_if_empty(ready_mask, bit);
                    }
                    return Some(mailbox);
                }
                let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
                if self
                    .lifo_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    let mailbox = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    let _ = self.push(mailbox, ready_mask, bit);
                }
            }
        }
        if !self.fast_slot.load(Ordering::Acquire).is_null() {
            let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                let mailbox = SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                };
                if mailbox.inner.pid.slot as usize == slot {
                    if self.is_empty() {
                        self.clear_ready_if_empty(ready_mask, bit);
                    }
                    return Some(mailbox);
                }
                let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
                if self
                    .fast_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    let mailbox = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    locks::spin_lock(&self.lock, None);
                    let queue = unsafe { &mut *self.queue.get() };
                    queue.push_front(mailbox);
                    self.queue_len.store(queue.len(), Ordering::Release);
                    self.lock.store(false, Ordering::Release);
                }
            }
        }
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        let removed = queue
            .iter()
            .position(|mailbox| mailbox.inner.pid.slot as usize == slot)
            .and_then(|pos| queue.remove(pos));
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::Release);
        self.lock.store(false, Ordering::Release);
        if qlen == 0 && self.is_empty() {
            self.clear_ready_if_empty(ready_mask, bit);
        }
        removed
    }
}
