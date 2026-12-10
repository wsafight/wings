use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU8};

pub(in crate::scheduler) const MAILBOX_CHUNK_SHIFT: usize = 3;
pub(in crate::scheduler) const MAILBOX_CHUNK_SIZE: usize = 1 << MAILBOX_CHUNK_SHIFT;
pub(super) const MAILBOX_CHUNK_MASK: usize = MAILBOX_CHUNK_SIZE - 1;

/// Single slot inside a mailbox `Chunk`. Placing `ready` next to `data` keeps
/// adjacent slots' flags 72 bytes apart (preventing false sharing between a
/// producer publishing slot `k` and the consumer reading slot `j`) while
/// co-locating the flag with the envelope payload on the consumer side.
#[repr(C)]
pub(super) struct ChunkSlot {
    pub(super) ready: AtomicU8,
    pub(super) data: UnsafeCell<std::mem::MaybeUninit<Envelope>>,
}

/// Fixed-size FIFO chunk for the bounded chunked-list MPSC mailbox.
///
/// Slots are written once per chunk lifetime (monotonic positions `base..base+8`)
/// and consumed in order; once the consumer finishes slot `7` and observes
/// `next != null`, no producer can reference the chunk again, so it is either
/// recycled through `spare_chunk` or freed and refunded immediately.
#[repr(C)]
pub(in crate::scheduler) struct Chunk {
    pub(super) base: usize,
    pub(super) next: AtomicPtr<Chunk>,
    pub(super) slots: [ChunkSlot; MAILBOX_CHUNK_SIZE],
}

unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}

impl SharedMailboxInner {
    pub(super) const CHUNK_BYTES: u64 = std::mem::size_of::<Chunk>() as u64;

    /// Bytes currently charged for dynamically allocated chunks beyond the
    /// single chunk pre-paid at spawn time.
    #[cfg(test)]
    pub(in crate::scheduler) fn growth_charged_bytes(&self) -> u64 {
        self.chunk_tokens.load(Ordering::Acquire).saturating_sub(1) as u64 * Self::CHUNK_BYTES
    }

    /// Acquires a chunk initialized for `base`, reusing `spare_chunk` first and
    /// otherwise allocating and charging a fresh chunk.
    pub(super) fn acquire_chunk(&self, base: usize) -> *mut Chunk {
        let spare = self
            .spare_chunk
            .swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !spare.is_null() {
            unsafe {
                Self::reset_chunk(spare, base);
            }
            return spare;
        }
        self.alloc_chunk(base)
    }

    #[inline]
    unsafe fn reset_chunk(chunk: *mut Chunk, base: usize) {
        unsafe {
            (*chunk).base = base;
            (*chunk).next.store(std::ptr::null_mut(), Ordering::Relaxed);
            for slot in &(*chunk).slots {
                slot.ready.store(0, Ordering::Relaxed);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn alloc_chunk(&self, base: usize) -> *mut Chunk {
        let layout = std::alloc::Layout::new::<Chunk>();
        // Fast path: claim the single chunk pre-paid by `reserve_actor` when no
        // chunk is currently live.
        if self
            .chunk_tokens
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let raw = unsafe { std::alloc::alloc(layout) }.cast::<Chunk>();
            if raw.is_null() {
                let prev = self.chunk_tokens.fetch_sub(1, Ordering::AcqRel);
                if prev >= 2 {
                    self.account.refund_bytes(Self::CHUNK_BYTES);
                }
                return std::ptr::null_mut();
            }
            unsafe {
                Self::init_chunk(raw, base);
            }
            return raw;
        }
        // Dynamic path: reserve bytes before incrementing `chunk_tokens` so any
        // concurrent `free_chunk` observing `prev >= 2` is guaranteed never to
        // underflow the account.
        let Ok(charge) = self.account.reserve_bytes(Self::CHUNK_BYTES) else {
            return std::ptr::null_mut();
        };
        let raw = unsafe { std::alloc::alloc(layout) }.cast::<Chunk>();
        if raw.is_null() {
            return std::ptr::null_mut();
        }
        unsafe {
            Self::init_chunk(raw, base);
        }
        let prev = self.chunk_tokens.fetch_add(1, Ordering::AcqRel);
        if prev >= 1 {
            // Released by `free_chunk` when `chunk_tokens` drops.
            charge.into_raw_bytes();
        }
        // If `prev == 0`, the pre-paid slot freed up while we were reserving;
        // dropping `charge` immediately refunds the dynamic reservation.
        raw
    }

    #[inline]
    unsafe fn init_chunk(raw: *mut Chunk, base: usize) {
        unsafe {
            raw.write(Chunk {
                base,
                next: AtomicPtr::new(std::ptr::null_mut()),
                slots: [const {
                    ChunkSlot {
                        ready: AtomicU8::new(0),
                        data: UnsafeCell::new(std::mem::MaybeUninit::uninit()),
                    }
                }; MAILBOX_CHUNK_SIZE],
            });
        }
    }

    /// Retires a fully-consumed chunk whose successor is already live: caches
    /// it in `spare_chunk` for zero-alloc reuse, or frees and refunds it
    /// immediately when a spare is already cached.
    #[inline]
    pub(super) fn recycle_or_free_chunk(&self, chunk: *mut Chunk) {
        if self
            .spare_chunk
            .compare_exchange(
                std::ptr::null_mut(),
                chunk,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            self.free_chunk(chunk);
        }
    }

    /// Releases the cached spare chunk (if any) and refunds its bytes.
    #[inline]
    pub(super) fn release_spare_chunk(&self) {
        let spare = self
            .spare_chunk
            .swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !spare.is_null() {
            self.free_chunk(spare);
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn free_chunk(&self, chunk: *mut Chunk) {
        let layout = std::alloc::Layout::new::<Chunk>();
        unsafe {
            std::alloc::dealloc(chunk.cast::<u8>(), layout);
        }
        let prev = self.chunk_tokens.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev >= 1);
        if prev >= 2 {
            self.account.refund_bytes(Self::CHUNK_BYTES);
        }
    }
}
