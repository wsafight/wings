use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeAllocatorStats {
    pub requested_bytes: u64,
    pub usable_bytes: u64,
    pub fragmentation_bytes: u64,
    pub peak_usable_bytes: u64,
    pub limit_bytes: u64,
    pub rejected_allocations: u64,
}

/// Global Rust heap ledger and optional hard-ceiling enforcement wrapper over [`System`].
///
/// Tracks exact requested [`Layout`] bytes alongside *measured* allocator-usable bytes
/// (`usable_bytes - requested_bytes = fragmentation_bytes`). Where the platform libc
/// exposes block-size introspection (`malloc_usable_size` on Linux/Android,
/// `malloc_size` on macOS), every charge measures the actual block it pays for, so
/// over-aligned and huge allocations stop deviating from the size-class heuristic;
/// other targets fall back to deterministic layout-only rounding. Either way charges
/// are symmetric per pointer: `dealloc` re-measures the same live block before freeing
/// it, so the ledger settles exactly with zero estimation error accumulation.
///
/// Hot-path `alloc`/`dealloc` calls accumulate deltas in thread-local storage and
/// flush in 64 KiB batches so normal allocations execute zero global atomic RMWs.
#[derive(Clone, Copy, Debug, Default)]
pub struct WingsAllocator;

#[inline]
pub const fn allocator_usable_size(layout: Layout) -> usize {
    let min_bytes = if layout.size() > layout.align() {
        layout.size()
    } else {
        layout.align()
    };
    if min_bytes == 0 {
        return 0;
    }
    // Standard system allocator (macOS libmalloc tiny/small & glibc ptmalloc) quantum rounding:
    // 16-byte quantum up to 512 B, 64-byte quantum up to 4 KiB, 256-byte quantum up to 16 KiB,
    // and 4 KiB page rounding above 16 KiB.
    let quantum = if min_bytes <= 512 {
        16
    } else if min_bytes <= 4096 {
        64
    } else if min_bytes <= 16384 {
        256
    } else {
        4096
    };
    match min_bytes.checked_add(quantum - 1) {
        Some(rounded) => rounded & !(quantum - 1),
        None => min_bytes,
    }
}

/// Measures the allocator-reported usable size of a live block. Must only be
/// called with a non-null pointer returned by `System` that has not been freed
/// or reallocated yet, which is exactly what every charge site guarantees.
/// Accounting is symmetric per pointer rather than per layout, so the ledger
/// never depends on how size classes round at all on these platforms.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[inline]
unsafe fn measured_usable_size(ptr: *mut u8) -> u64 {
    unsafe { libc::malloc_usable_size(ptr.cast()) as u64 }
}

#[cfg(target_os = "macos")]
#[inline]
unsafe fn measured_usable_size(ptr: *mut u8) -> u64 {
    unsafe { libc::malloc_size(ptr.cast()) as u64 }
}

/// Usable bytes charged for one live block. Platforms with allocator
/// introspection measure the block itself; the rest fall back to the
/// deterministic size-class estimate so charges stay symmetric per layout.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
#[inline]
unsafe fn usable_size_of(ptr: *mut u8, _layout: Layout) -> u64 {
    unsafe { measured_usable_size(ptr) }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
#[inline]
unsafe fn usable_size_of(_ptr: *mut u8, layout: Layout) -> u64 {
    allocator_usable_size(layout) as u64
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
const MEASURED: bool = false;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
const MEASURED: bool = true;

// Keep the read-mostly hard limit isolated on its own cache line so hot-path
// `alloc` loads stay in MESI Shared state even while other threads flush deltas.
#[repr(align(64))]
struct LimitLine(AtomicU64);

// `requested`/`usable` are signed: cross-thread ownership transfer means a
// consumer thread can flush a large negative delta while the producer's
// matching positive delta still sits unflushed in its own thread-local
// ledger. An unsigned counter would wrap to ~18 EB there — corrupting stats
// and permanently failing every later hard-limit admission — while a signed
// counter simply dips below zero transiently and settles exactly.
#[repr(align(64))]
struct GlobalCounters {
    requested: AtomicI64,
    usable: AtomicI64,
    peak_usable: AtomicU64,
    rejected: AtomicU64,
}

static ACTIVE_LIMIT: LimitLine = LimitLine(AtomicU64::new(0));
static ACTIVE_COUNTERS: GlobalCounters = GlobalCounters {
    requested: AtomicI64::new(0),
    usable: AtomicI64::new(0),
    peak_usable: AtomicU64::new(0),
    rejected: AtomicU64::new(0),
};

// Deltas are accumulated per thread and flushed in batches so `alloc`/`dealloc`
// on the hot path pays zero global RMWs. The global ledger lags by at most
// `FLUSH_AT` bytes per live thread; `global_allocator_stats()` and hard-limit
// enforcement flush the calling thread first.
const FLUSH_AT: i64 = 1 << 16;

#[derive(Clone, Copy)]
struct ActivePending {
    requested: i64,
    usable: i64,
}

struct ActiveLedger {
    pending: Cell<ActivePending>,
}

impl Drop for ActiveLedger {
    fn drop(&mut self) {
        flush_active(self.pending.get());
    }
}

thread_local! {
    static ACTIVE_LEDGER: ActiveLedger = const {
        ActiveLedger {
            pending: Cell::new(ActivePending {
                requested: 0,
                usable: 0,
            }),
        }
    };
}

fn flush_active(pending: ActivePending) {
    if pending.requested == 0 && pending.usable == 0 {
        return;
    }
    if pending.requested != 0 {
        ACTIVE_COUNTERS
            .requested
            .fetch_add(pending.requested, Ordering::Relaxed);
    }
    if pending.usable != 0 {
        // Inside a TLS destructor a panic aborts the process, so saturate
        // instead of checking overflow. A negative flush can take `next`
        // below zero while the matching positive delta is still unflushed
        // on another thread; the peak must never sample that transient dip.
        let next = ACTIVE_COUNTERS
            .usable
            .fetch_add(pending.usable, Ordering::Relaxed)
            .saturating_add(pending.usable);
        if next > 0 {
            ACTIVE_COUNTERS
                .peak_usable
                .fetch_max(next as u64, Ordering::Relaxed);
        }
    }
}

#[inline]
fn active_add(req_delta: i64, usable_delta: i64) {
    // `try_with`, not `with`: allocations can outlive thread-local teardown
    // (TLS destructors, `pthread` internals freeing after `main` TLS dies),
    // and panicking inside those paths aborts the process. When the ledger is
    // gone the delta flushes straight to the atomics instead.
    let applied = ACTIVE_LEDGER.try_with(|ledger| {
        let mut pending = ledger.pending.get();
        pending.requested = pending.requested.saturating_add(req_delta);
        pending.usable = pending.usable.saturating_add(usable_delta);
        if pending.usable.unsigned_abs() >= FLUSH_AT as u64
            || pending.requested.unsigned_abs() >= FLUSH_AT as u64
        {
            flush_active(pending);
            pending = ActivePending {
                requested: 0,
                usable: 0,
            };
        }
        ledger.pending.set(pending);
    });
    if applied.is_err() {
        flush_active(ActivePending {
            requested: req_delta,
            usable: usable_delta,
        });
    }
}

/// Flush this thread's pending global deltas so the ledger below reports a
/// value this thread's own allocations already reflect.
fn active_sync() {
    let _ = ACTIVE_LEDGER.try_with(|ledger| {
        let pending = ledger.pending.get();
        flush_active(pending);
        ledger.pending.set(ActivePending {
            requested: 0,
            usable: 0,
        });
    });
}

#[cold]
#[inline(never)]
fn try_reserve_limited(req_delta: u64, usable_delta: u64, limit: u64) -> bool {
    active_sync();
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let req_delta = i64::try_from(req_delta).unwrap_or(i64::MAX);
    let usable_delta = i64::try_from(usable_delta).unwrap_or(i64::MAX);
    let mut current = ACTIVE_COUNTERS.usable.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(usable_delta) else {
            ACTIVE_COUNTERS.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if next > limit {
            ACTIVE_COUNTERS.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        match ACTIVE_COUNTERS.usable.compare_exchange_weak(
            current,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                if req_delta != 0 {
                    ACTIVE_COUNTERS
                        .requested
                        .fetch_add(req_delta, Ordering::Relaxed);
                }
                if next > 0 {
                    ACTIVE_COUNTERS
                        .peak_usable
                        .fetch_max(next as u64, Ordering::Relaxed);
                }
                return true;
            }
            Err(actual) => current = actual,
        }
    }
}

pub fn global_allocator_stats() -> NativeAllocatorStats {
    active_sync();
    // Transient negative dips (see GlobalCounters) are clamped at the read
    // boundary: the true unsigned total cannot be negative once every
    // thread-local ledger has flushed.
    let requested = ACTIVE_COUNTERS.requested.load(Ordering::Acquire).max(0) as u64;
    let usable = ACTIVE_COUNTERS.usable.load(Ordering::Acquire).max(0) as u64;
    NativeAllocatorStats {
        requested_bytes: requested,
        usable_bytes: usable,
        fragmentation_bytes: usable.saturating_sub(requested),
        peak_usable_bytes: ACTIVE_COUNTERS.peak_usable.load(Ordering::Acquire),
        limit_bytes: ACTIVE_LIMIT.0.load(Ordering::Acquire),
        rejected_allocations: ACTIVE_COUNTERS.rejected.load(Ordering::Acquire),
    }
}

#[cfg(test)]
fn set_global_allocator_limit(limit_bytes: u64) {
    ACTIVE_LIMIT.0.store(limit_bytes, Ordering::Release);
}

impl WingsAllocator {
    pub const fn new() -> Self {
        Self
    }

    #[cfg(test)]
    pub fn set_limit_bytes(&self, limit_bytes: u64) {
        set_global_allocator_limit(limit_bytes);
    }

    pub fn stats(&self) -> NativeAllocatorStats {
        global_allocator_stats()
    }

    #[inline]
    fn try_reserve(&self, req_delta: u64, usable_delta: u64) -> bool {
        let limit = ACTIVE_LIMIT.0.load(Ordering::Relaxed);
        if limit != 0 {
            return try_reserve_limited(req_delta, usable_delta, limit);
        }
        active_add(req_delta as i64, usable_delta as i64);
        true
    }

    #[inline]
    fn release(&self, req_delta: u64, usable_delta: u64) {
        self.adjust_active(-(req_delta as i64), -(usable_delta as i64));
    }

    #[inline]
    fn adjust_active(&self, req_delta: i64, usable_delta: i64) {
        if req_delta == 0 && usable_delta == 0 {
            return;
        }
        if ACTIVE_LIMIT.0.load(Ordering::Relaxed) != 0 {
            flush_active(ActivePending {
                requested: req_delta,
                usable: usable_delta,
            });
            return;
        }
        active_add(req_delta, usable_delta);
    }
}

unsafe impl GlobalAlloc for WingsAllocator {
    // Charges are admitted against the size-class estimate *before* the system
    // allocator runs so a hard-limit rejection never pays for a syscall, then
    // corrected to the measured block size afterwards. The correction bypasses
    // limit admission, but it only ever adjusts by the estimator's error on a
    // block the admission already accepted, so steady-state enforcement and
    // the settled ledger are both exact.
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let req = layout.size() as u64;
        let estimate = allocator_usable_size(layout) as u64;
        if !self.try_reserve(req, estimate) {
            return std::ptr::null_mut();
        }
        let ptr = unsafe { System.alloc(layout) };
        if ptr.is_null() {
            self.release(req, estimate);
            return ptr;
        }
        if MEASURED {
            let actual = unsafe { usable_size_of(ptr, layout) };
            if actual != estimate {
                self.adjust_active(0, actual as i64 - estimate as i64);
            }
        }
        ptr
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let req = layout.size() as u64;
        let estimate = allocator_usable_size(layout) as u64;
        if !self.try_reserve(req, estimate) {
            return std::ptr::null_mut();
        }
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if ptr.is_null() {
            self.release(req, estimate);
            return ptr;
        }
        if MEASURED {
            let actual = unsafe { usable_size_of(ptr, layout) };
            if actual != estimate {
                self.adjust_active(0, actual as i64 - estimate as i64);
            }
        }
        ptr
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, old_layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, old_layout.align()) else {
            return std::ptr::null_mut();
        };
        let old_req = old_layout.size() as u64;
        let new_req = new_size as u64;
        // The old block is still live here, so measuring it is exact regardless
        // of platform. Growth admission must happen before the realloc because
        // a successful realloc cannot be undone; growth is predicted with the
        // size-class estimate of the new layout and corrected after measuring
        // the resized block, while shrinkage needs no admission at all.
        let old_usable = if MEASURED {
            unsafe { usable_size_of(ptr, old_layout) }
        } else {
            allocator_usable_size(old_layout) as u64
        };
        let estimate = allocator_usable_size(new_layout) as u64;
        let growth = estimate.saturating_sub(old_usable);
        let admitted = growth > 0 && self.try_reserve(new_req.saturating_sub(old_req), growth);
        if growth > 0 && !admitted {
            return std::ptr::null_mut();
        }
        let resized = unsafe { System.realloc(ptr, old_layout, new_size) };
        if resized.is_null() {
            if admitted {
                self.release(new_req.saturating_sub(old_req), growth);
            }
            return resized;
        }
        let new_usable = if MEASURED {
            unsafe { usable_size_of(resized, new_layout) }
        } else {
            estimate
        };
        let req_delta = new_req as i64 - old_req as i64;
        let usable_delta = new_usable as i64 - old_usable as i64;
        if admitted {
            let req_correction = req_delta - new_req.saturating_sub(old_req) as i64;
            self.adjust_active(req_correction, usable_delta - growth as i64);
        } else {
            self.adjust_active(req_delta, usable_delta);
        }
        resized
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let req = layout.size() as u64;
        // Measure before freeing: the charge is symmetric per pointer, so the
        // ledger settles exactly no matter how size classes round.
        let usable = unsafe { usable_size_of(ptr, layout) };
        unsafe { System.dealloc(ptr, layout) };
        self.release(req, usable);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Exact-delta assertions share one global ledger, so the tests that
    // depend on them must not interleave.
    static LEDGER_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn allocator_tracks_requested_usable_slack_and_hard_limit() {
        let _guard = LEDGER_TEST_LOCK.lock().unwrap();
        let alloc = WingsAllocator::new();
        let before = alloc.stats();
        let layout = Layout::from_size_align(24, 8).unwrap();
        assert_eq!(allocator_usable_size(layout), 32);
        let ptr = unsafe { alloc.alloc(layout) };
        assert!(!ptr.is_null());
        let first_usable = unsafe { usable_size_of(ptr, layout) };
        assert!(first_usable >= 24);
        let stats = alloc.stats();
        assert_eq!(stats.requested_bytes, before.requested_bytes + 24);
        assert_eq!(stats.usable_bytes, before.usable_bytes + first_usable);
        assert_eq!(
            stats.fragmentation_bytes,
            before.fragmentation_bytes + (first_usable - 24)
        );
        assert!(stats.peak_usable_bytes >= stats.usable_bytes);

        alloc.set_limit_bytes(before.usable_bytes + first_usable + 1);
        let denied = unsafe { alloc.alloc(Layout::from_size_align(32, 8).unwrap()) };
        assert!(denied.is_null());
        assert_eq!(
            alloc.stats().rejected_allocations,
            before.rejected_allocations + 1
        );
        assert_eq!(
            alloc.stats().usable_bytes,
            before.usable_bytes + first_usable
        );

        alloc.set_limit_bytes(0);
        let grown = unsafe { alloc.realloc(ptr, layout, 100) };
        assert!(!grown.is_null());
        let grown_layout = Layout::from_size_align(100, 8).unwrap();
        let grown_usable = unsafe { usable_size_of(grown, grown_layout) };
        assert!(grown_usable >= 100);
        let after_grow = alloc.stats();
        assert_eq!(after_grow.requested_bytes, before.requested_bytes + 100);
        assert_eq!(after_grow.usable_bytes, before.usable_bytes + grown_usable);
        assert_eq!(
            after_grow.fragmentation_bytes,
            before.fragmentation_bytes + (grown_usable - 100)
        );

        unsafe { alloc.dealloc(grown, grown_layout) };
        let final_stats = alloc.stats();
        assert_eq!(final_stats.requested_bytes, before.requested_bytes);
        assert_eq!(final_stats.usable_bytes, before.usable_bytes);
        assert_eq!(final_stats.fragmentation_bytes, before.fragmentation_bytes);
    }

    #[test]
    fn cross_thread_release_never_wraps_counters_or_pollutes_peak() {
        let _guard = LEDGER_TEST_LOCK.lock().unwrap();
        let alloc = WingsAllocator::new();

        // Real cross-thread ownership transfer: allocate here, free on a
        // consumer thread, and confirm the ledger settles exactly.
        let layout = Layout::from_size_align(8192, 16).unwrap();
        let ptrs: Vec<(*mut u8, u64)> = (0..8)
            .map(|_| unsafe {
                let ptr = alloc.alloc(layout);
                assert!(!ptr.is_null());
                (ptr, usable_size_of(ptr, layout))
            })
            .collect();
        let usable_total: u64 = ptrs.iter().map(|&(_, usable)| usable).sum();
        let before = alloc.stats();
        let moved: Vec<usize> = ptrs.iter().map(|&(ptr, _)| ptr as usize).collect();
        std::thread::spawn(move || {
            for ptr in moved {
                unsafe { alloc.dealloc(ptr as *mut u8, layout) };
            }
        })
        .join()
        .unwrap();
        let settled = alloc.stats();
        assert_eq!(settled.requested_bytes, before.requested_bytes - 8 * 8192);
        assert_eq!(settled.usable_bytes, before.usable_bytes - usable_total);

        // Direct probe of the pathological ordering: a consumer's large
        // negative flush lands while the producer's positive delta is still
        // thread-local, so the global counters transiently dip below zero.
        // Stats must clamp the dip instead of wrapping to ~18 EB, the peak
        // must never sample it, and the compensating positive flush must
        // restore the exact baseline. The magnitude is derived from the
        // live baseline so the dip is exactly -64 KiB regardless of how
        // much heap earlier tests left allocated.
        let baseline = alloc.stats();
        let probe = (baseline.usable_bytes + (64 << 10)) as i64;
        flush_active(ActivePending {
            requested: -probe,
            usable: -probe,
        });
        let dipped = alloc.stats();
        assert_eq!(dipped.usable_bytes, 0);
        assert_eq!(dipped.requested_bytes, 0);
        assert_eq!(dipped.peak_usable_bytes, baseline.peak_usable_bytes);
        flush_active(ActivePending {
            requested: probe,
            usable: probe,
        });
        let restored = alloc.stats();
        assert_eq!(restored.requested_bytes, baseline.requested_bytes);
        assert_eq!(restored.usable_bytes, baseline.usable_bytes);
    }
}
