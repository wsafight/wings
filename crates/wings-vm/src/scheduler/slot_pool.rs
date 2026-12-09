use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Lock-free bitmap allocator and live-slot tracker for scheduler actor slots.
///
/// Replaces the `Mutex<State>`-guarded `free` linked list for `spawn` slot
/// reservation and eliminates `Mutex<State>` full-table scans from `metrics()`
/// and `drain()`.
pub(super) struct SlotPool {
    free_bits: Box<[AtomicU64]>,
    live_bits: Box<[AtomicU64]>,
    generations: Box<[AtomicU32]>,
    live_count: AtomicUsize,
    /// Lowest bitmap word that may still hold a free slot. Claims start here
    /// so live actors stay packed at low indices (keeping `LazyTable`
    /// segments dense) and filling the table costs O(1) amortized per claim
    /// instead of rescanning every full word from zero.
    low_water: AtomicUsize,
    capacity: usize,
    words: usize,
}

impl SlotPool {
    pub(super) fn new(capacity: usize) -> Result<Self, String> {
        let words = capacity.div_ceil(64).max(1);
        let mut free_vec = Vec::new();
        free_vec
            .try_reserve_exact(words)
            .map_err(|_| "scheduler slot free-bitmap allocation failed")?;
        for w in 0..words {
            let start = w * 64;
            let count = capacity.saturating_sub(start).min(64);
            let mask = if count == 64 {
                u64::MAX
            } else if count == 0 {
                0
            } else {
                (1u64 << count) - 1
            };
            free_vec.push(AtomicU64::new(mask));
        }

        let mut live_vec = Vec::new();
        live_vec
            .try_reserve_exact(words)
            .map_err(|_| "scheduler slot live-bitmap allocation failed")?;
        live_vec.resize_with(words, || AtomicU64::new(0));

        let mut gen_vec = Vec::new();
        gen_vec
            .try_reserve_exact(capacity)
            .map_err(|_| "scheduler slot generation allocation failed")?;
        gen_vec.resize_with(capacity, || AtomicU32::new(1));

        Ok(Self {
            free_bits: free_vec.into_boxed_slice(),
            live_bits: live_vec.into_boxed_slice(),
            generations: gen_vec.into_boxed_slice(),
            live_count: AtomicUsize::new(0),
            low_water: AtomicUsize::new(0),
            capacity,
            words,
        })
    }

    #[inline]
    pub(super) const fn accounting_bytes(capacity: usize) -> usize {
        let words = capacity.div_ceil(64);
        let words = if words == 0 { 1 } else { words };
        2 * words * std::mem::size_of::<AtomicU64>() + capacity * std::mem::size_of::<AtomicU32>()
    }

    /// Atomically claims the lowest free `(slot_index, generation)`.
    pub(super) fn claim_slot(&self) -> Result<(usize, u32), String> {
        let start_word = self.low_water.load(Ordering::Acquire).min(self.words - 1);
        for offset in 0..self.words {
            let w = (start_word + offset) % self.words;
            let word = &self.free_bits[w];
            let mut cur = word.load(Ordering::Acquire);
            if cur == 0 {
                // Advance the mark past a word observed full (only when it
                // still points here); a concurrent free lowers it again
                // through `note_free`.
                let _ =
                    self.low_water
                        .compare_exchange(w, w + 1, Ordering::AcqRel, Ordering::Relaxed);
                continue;
            }
            while cur != 0 {
                let bit = cur.trailing_zeros() as usize;
                let clear_mask = !(1u64 << bit);
                match word.compare_exchange_weak(
                    cur,
                    cur & clear_mask,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let index = w * 64 + bit;
                        debug_assert!(index < self.capacity);
                        let generation = self.generations[index].load(Ordering::Acquire);
                        return Ok((index, generation));
                    }
                    Err(actual) => cur = actual,
                }
            }
        }
        Err("scheduler process table full".into())
    }

    #[inline]
    pub(super) fn mark_installed(&self, index: usize) {
        let w = index >> 6;
        let mask = 1u64 << (index & 63);
        let prev = self.live_bits[w].fetch_or(mask, Ordering::AcqRel);
        if (prev & mask) == 0 {
            self.live_count.fetch_add(1, Ordering::Release);
        }
    }

    #[inline]
    fn note_free(&self, word: usize) {
        self.low_water.fetch_min(word, Ordering::AcqRel);
    }

    #[inline]
    pub(super) fn release_uninstalled(&self, index: usize, generation: u32) {
        if generation != 0 {
            let w = index >> 6;
            let mask = 1u64 << (index & 63);
            self.free_bits[w].fetch_or(mask, Ordering::Release);
            self.note_free(w);
        }
    }

    #[inline]
    pub(super) fn retire_slot(&self, index: usize, next_generation: u32) {
        let w = index >> 6;
        let mask = 1u64 << (index & 63);
        let prev_live = self.live_bits[w].fetch_and(!mask, Ordering::AcqRel);
        if (prev_live & mask) != 0 {
            self.live_count.fetch_sub(1, Ordering::Release);
        }
        self.generations[index].store(next_generation, Ordering::Release);
        if next_generation != 0 {
            self.free_bits[w].fetch_or(mask, Ordering::Release);
            self.note_free(w);
        }
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        self.live_count.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn generation(&self, index: usize) -> u32 {
        self.generations[index].load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn for_each_live_slot(&self, mut f: impl FnMut(usize)) {
        for (w, word) in self.live_bits.iter().enumerate() {
            let mut bits = word.load(Ordering::Acquire);
            let base = w * 64;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                f(base + bit);
            }
        }
    }

    pub(super) fn clear_all_live(&self) {
        for word in &self.live_bits {
            word.store(0, Ordering::Release);
        }
        self.live_count.store(0, Ordering::Release);
    }
}
