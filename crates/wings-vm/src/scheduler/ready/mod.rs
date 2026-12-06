mod queues;
mod wake;

pub(super) use queues::RunQueues;
pub(super) use wake::{WakeSignal, WorkerWakeHub};

use super::*;
use std::sync::OnceLock;
use std::sync::atomic::AtomicPtr;
use std::thread::Thread;

pub(super) const WAKE_GLOBAL_BIT: u32 = 1 << 31;
const MAX_STEAL_BATCH: usize = 16;
const MAX_LIFO_STREAK: u8 = 3;

/// Zero-allocation intrusive singly-linked FIFO queue of ready actors,
/// linked through `SharedMailboxInner::next_ready`.
struct IntrusiveReadyQueue {
    head: *mut SharedMailboxInner,
    tail: *mut SharedMailboxInner,
    len: usize,
}

impl IntrusiveReadyQueue {
    const fn new() -> Self {
        Self {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
            len: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn push_back(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        unsafe {
            debug_assert!((*raw).next_ready.load(Ordering::Relaxed).is_null());
            (*raw)
                .next_ready
                .store(std::ptr::null_mut(), Ordering::Relaxed);
            if self.tail.is_null() {
                self.head = raw;
            } else {
                (*self.tail).next_ready.store(raw, Ordering::Relaxed);
            }
        }
        self.tail = raw;
        self.len += 1;
    }

    #[inline]
    fn push_front(&mut self, mailbox: SharedMailbox) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        unsafe {
            debug_assert!((*raw).next_ready.load(Ordering::Relaxed).is_null());
            (*raw).next_ready.store(self.head, Ordering::Relaxed);
        }
        self.head = raw;
        if self.tail.is_null() {
            self.tail = raw;
        }
        self.len += 1;
    }

    #[inline]
    fn pop_front(&mut self) -> Option<SharedMailbox> {
        let raw = self.head;
        if raw.is_null() {
            return None;
        }
        let next = unsafe {
            (*raw)
                .next_ready
                .swap(std::ptr::null_mut(), Ordering::Relaxed)
        };
        self.head = next;
        if next.is_null() {
            self.tail = std::ptr::null_mut();
        }
        self.len -= 1;
        Some(SharedMailbox {
            inner: unsafe { Arc::from_raw(raw) },
        })
    }

    fn remove_slot(&mut self, slot: usize) -> Option<SharedMailbox> {
        let mut prev: *mut SharedMailboxInner = std::ptr::null_mut();
        let mut cur = self.head;
        while !cur.is_null() {
            let next = unsafe { (*cur).next_ready.load(Ordering::Relaxed) };
            if unsafe { (*cur).pid.slot as usize == slot } {
                if prev.is_null() {
                    self.head = next;
                } else {
                    unsafe { (*prev).next_ready.store(next, Ordering::Relaxed) };
                }
                if cur == self.tail {
                    self.tail = prev;
                }
                unsafe {
                    (*cur)
                        .next_ready
                        .store(std::ptr::null_mut(), Ordering::Relaxed);
                }
                self.len -= 1;
                return Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(cur) },
                });
            }
            prev = cur;
            cur = next;
        }
        None
    }
}

impl Drop for IntrusiveReadyQueue {
    fn drop(&mut self) {
        while self.pop_front().is_some() {}
    }
}

/// Cache-line isolated per-worker run queue (BEAM `ErtsRunQueue` + lock-free
/// single-slot fast handoff + Go/Tokio-style bounded LIFO slot + zero-allocation
/// intrusive overflow list). 0 <-> 1 transitions bypass `lock` completely.
#[repr(C, align(64))]
pub(super) struct WorkerRunQueue {
    // Shared cross-worker handoff & overflow queue on their own cache line.
    fast_slot: AtomicPtr<SharedMailboxInner>,
    queue_len: AtomicUsize,
    lock: AtomicBool,
    queue: UnsafeCell<IntrusiveReadyQueue>,
    // Owner-hot fields isolated onto a separate cache line to avoid false
    // sharing with cross-worker `fast_slot` pushes and steal checks.
    lifo_slot: CachePadded<AtomicPtr<SharedMailboxInner>>,
    pub(super) active: AtomicU32,
    lifo_streak: UnsafeCell<u8>,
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
    fn new() -> Self {
        Self {
            fast_slot: AtomicPtr::new(std::ptr::null_mut()),
            queue_len: AtomicUsize::new(0),
            lock: AtomicBool::new(false),
            queue: UnsafeCell::new(IntrusiveReadyQueue::new()),
            lifo_slot: CachePadded(AtomicPtr::new(std::ptr::null_mut())),
            active: AtomicU32::new(0),
            lifo_streak: UnsafeCell::new(0),
            completed_messages: CachePadded(AtomicU64::new(0)),
            failed_messages: AtomicU64::new(0),
        }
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

    /// Dekker-safe bit clear: `fetch_and(SeqCst)` + `is_empty_seqcst()`
    /// pairs with `publish_ready`'s `fence(SeqCst)` so a racing producer on
    /// weakly ordered architectures (ARM64) cannot observe a stale `1` bit
    /// while this consumer observes an empty queue.
    #[inline]
    fn clear_ready_if_empty(&self, ready_mask: &AtomicU32, bit: u32) -> bool {
        ready_mask.fetch_and(!bit, Ordering::SeqCst);
        if !self.is_empty_seqcst() {
            ready_mask.fetch_or(bit, Ordering::Release);
            return false;
        }
        true
    }

    /// Dekker-safe bit publish paired with `clear_ready_if_empty`.
    #[inline]
    fn publish_ready(ready_mask: &AtomicU32, bit: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
            ready_mask.fetch_or(bit, Ordering::Release);
        }
    }

    fn push_lifo(&self, mailbox: SharedMailbox, ready_mask: &AtomicU32, bit: u32) -> (bool, bool) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        let prev = self.lifo_slot.swap(raw, Ordering::AcqRel);
        if prev.is_null() {
            Self::publish_ready(ready_mask, bit);
            let fifo_empty = self.fast_slot.load(Ordering::Relaxed).is_null()
                && self.queue_len.load(Ordering::Relaxed) == 0;
            let congested = !fifo_empty || self.active.load(Ordering::Relaxed) > 0;
            return (fifo_empty, congested);
        }
        // Demote the previously cached LIFO actor into the FIFO queue so it
        // remains runnable and stealable. Demotion always leaves this worker
        // holding two runnable actors — the LIFO occupant plus the displaced
        // one now visible to stealers — so waking a parked worker is never
        // spurious regardless of what the inner push observed.
        let displaced = SharedMailbox {
            inner: unsafe { Arc::from_raw(prev) },
        };
        let _ = self.push(displaced, ready_mask, bit);
        (false, true)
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
                Self::publish_ready(ready_mask, bit);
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
        Self::publish_ready(ready_mask, bit);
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
                        Self::publish_ready(ready_mask, bit);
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
                    Self::publish_ready(ready_mask, bit);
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
        Self::publish_ready(ready_mask, bit);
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

    fn remove_slot(
        &self,
        slot: usize,
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> (Option<SharedMailbox>, bool) {
        let mut requeued = false;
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
                    return (Some(mailbox), false);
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
                } else {
                    Self::publish_ready(ready_mask, bit);
                }
                requeued = true;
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
                    return (Some(mailbox), requeued);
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
                Self::publish_ready(ready_mask, bit);
                requeued = true;
            }
        }
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        let removed = queue.remove_slot(slot);
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::Release);
        self.lock.store(false, Ordering::Release);
        if qlen == 0 && self.is_empty() {
            self.clear_ready_if_empty(ready_mask, bit);
        }
        (removed, requeued)
    }
}
