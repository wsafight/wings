//! Fixed-capacity table whose storage is allocated in segments on first use.
//!
//! The scheduler sizes its process tables by `SchedulerConfig::capacity`.
//! Allocating every entry up front makes startup cost proportional to the
//! configured ceiling rather than to the actors that actually exist, which
//! rules out million-slot schedulers. `LazyTable` keeps only a directory of
//! segment pointers up front and allocates (and charges) each
//! `LAZY_SEGMENT_LEN`-entry segment when a slot in it is first installed.
//!
//! Readers are lock-free: `get` is one `Acquire` load plus an offset, and a
//! segment is never freed or moved until the table is dropped, so a reference
//! obtained from `get` stays valid for the table's lifetime. `ensure` may be
//! called concurrently; racing allocators resolve with a CAS and the loser
//! frees its segment.

use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use crate::ResourceAccount;

pub(super) const LAZY_SEGMENT_SHIFT: usize = 10;
pub(super) const LAZY_SEGMENT_LEN: usize = 1 << LAZY_SEGMENT_SHIFT;
const LAZY_SEGMENT_MASK: usize = LAZY_SEGMENT_LEN - 1;

pub(super) struct LazyTable<T> {
    segments: Box<[AtomicPtr<T>]>,
    len: usize,
    initialize: fn() -> T,
    account: ResourceAccount,
    charged: AtomicU64,
}

// Safety: the table owns its segments; shared access hands out `&T` only, so
// it is `Sync` exactly when `T` is, and `Send` when `T` is `Send`.
unsafe impl<T: Send> Send for LazyTable<T> {}
unsafe impl<T: Sync> Sync for LazyTable<T> {}

impl<T> LazyTable<T> {
    /// Bytes charged up front for a table of `len` entries (the directory).
    pub(super) const fn directory_bytes(len: usize) -> usize {
        len.div_ceil(LAZY_SEGMENT_LEN) * std::mem::size_of::<AtomicPtr<T>>()
    }

    pub(super) fn new(
        account: &ResourceAccount,
        len: usize,
        initialize: fn() -> T,
    ) -> Result<Self, String> {
        let count = len.div_ceil(LAZY_SEGMENT_LEN);
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(count)
            .map_err(|error| error.to_string())?;
        segments.resize_with(count, || AtomicPtr::new(std::ptr::null_mut()));
        let table = Self {
            segments: segments.into_boxed_slice(),
            len,
            initialize,
            account: account.clone(),
            charged: AtomicU64::new(0),
        };
        // The first segment is allocated eagerly: a table that fits in one
        // segment then has its whole charge fixed at startup (as when it was
        // fully preallocated), and startup cost stays bounded by one segment.
        if len > 0 {
            table.ensure(0)?;
        }
        Ok(table)
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn segment_len(&self, segment: usize) -> usize {
        LAZY_SEGMENT_LEN.min(self.len - (segment << LAZY_SEGMENT_SHIFT))
    }

    #[inline]
    pub(super) fn get(&self, index: usize) -> Option<&T> {
        if index >= self.len {
            return None;
        }
        let base = self.segments[index >> LAZY_SEGMENT_SHIFT].load(Ordering::Acquire);
        if base.is_null() {
            return None;
        }
        // Safety: a non-null segment holds `segment_len` initialized entries
        // and lives until `Drop`; `index & MASK` is below that length.
        Some(unsafe { &*base.add(index & LAZY_SEGMENT_MASK) })
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index >= self.len {
            return None;
        }
        let base = *self.segments[index >> LAZY_SEGMENT_SHIFT].get_mut();
        if base.is_null() {
            return None;
        }
        // Safety: as in `get`, and `&mut self` excludes every other borrow.
        Some(unsafe { &mut *base.add(index & LAZY_SEGMENT_MASK) })
    }

    /// Allocates the segment holding `index` if it does not exist yet,
    /// charging its bytes to the owning account.
    pub(super) fn ensure(&self, index: usize) -> Result<&T, String> {
        if let Some(entry) = self.get(index) {
            return Ok(entry);
        }
        if index >= self.len {
            return Err("scheduler table index out of range".into());
        }
        let segment = index >> LAZY_SEGMENT_SHIFT;
        let count = self.segment_len(segment);
        let bytes = (count * std::mem::size_of::<T>()) as u64;
        let charge = self.account.reserve_bytes(bytes)?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(count)
            .map_err(|error| error.to_string())?;
        if values.capacity() != count {
            return Err("allocator changed scheduler segment capacity".into());
        }
        values.resize_with(count, self.initialize);
        let fresh = Box::into_raw(values.into_boxed_slice()).cast::<T>();
        match self.segments[segment].compare_exchange(
            std::ptr::null_mut(),
            fresh,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                self.charged
                    .fetch_add(charge.into_raw_bytes(), Ordering::Relaxed);
            }
            Err(_) => {
                // Safety: `fresh` came from `Box::into_raw` above and was never
                // published; `charge` refunds on drop.
                drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(fresh, count)) });
            }
        }
        Ok(self.get(index).expect("segment just ensured"))
    }

    /// Number of segments currently allocated.
    #[cfg(test)]
    pub(super) fn allocated_segments(&self) -> usize {
        self.segments
            .iter()
            .filter(|segment| !segment.load(Ordering::Acquire).is_null())
            .count()
    }

    /// Visits every allocated entry with its index.
    pub(super) fn for_each(&self, mut visit: impl FnMut(usize, &T)) {
        for segment in 0..self.segments.len() {
            let base = self.segments[segment].load(Ordering::Acquire);
            if base.is_null() {
                continue;
            }
            for offset in 0..self.segment_len(segment) {
                // Safety: as in `get`.
                visit((segment << LAZY_SEGMENT_SHIFT) + offset, unsafe {
                    &*base.add(offset)
                });
            }
        }
    }

    /// Visits every allocated entry mutably with its index.
    pub(super) fn for_each_mut(&mut self, mut visit: impl FnMut(usize, &mut T)) {
        for segment in 0..self.segments.len() {
            let base = *self.segments[segment].get_mut();
            if base.is_null() {
                continue;
            }
            for offset in 0..self.segment_len(segment) {
                // Safety: as in `get_mut`.
                visit((segment << LAZY_SEGMENT_SHIFT) + offset, unsafe {
                    &mut *base.add(offset)
                });
            }
        }
    }
}

impl<T> std::ops::Index<usize> for LazyTable<T> {
    type Output = T;

    #[inline]
    fn index(&self, index: usize) -> &T {
        self.get(index)
            .expect("scheduler table entry accessed before its segment was installed")
    }
}

impl<T> std::ops::IndexMut<usize> for LazyTable<T> {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut T {
        self.get_mut(index)
            .expect("scheduler table entry accessed before its segment was installed")
    }
}

impl<T> Drop for LazyTable<T> {
    fn drop(&mut self) {
        for segment in 0..self.segments.len() {
            let base = *self.segments[segment].get_mut();
            if base.is_null() {
                continue;
            }
            let count = self.segment_len(segment);
            // Safety: published by `ensure` from a `Box<[T]>` of `count`.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(base, count)) });
        }
        self.account.refund_bytes(*self.charged.get_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Resources;

    fn account() -> ResourceAccount {
        let limits = Resources {
            bytes: 1 << 24,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        ResourceAccount::vm(limits).tenant(limits).unwrap()
    }

    #[test]
    fn segments_allocate_on_first_use_and_refund_on_drop() {
        let tenant = account();
        let len = 3 * LAZY_SEGMENT_LEN + 5;
        let mut table = LazyTable::<u64>::new(&tenant, len, || 7).unwrap();
        let first = (LAZY_SEGMENT_LEN * 8) as u64;
        assert_eq!(tenant.used().bytes, first, "first segment is eager");
        assert_eq!(table.get(0), Some(&7));
        assert!(
            table.get(LAZY_SEGMENT_LEN).is_none(),
            "later segments stay unallocated"
        );
        assert!(table.get(len).is_none());
        assert_eq!(*table.ensure(len - 1).unwrap(), 7);
        assert_eq!(table.allocated_segments(), 2);
        assert_eq!(
            tenant.used().bytes,
            first + 5 * 8,
            "short tail segment charges its own length"
        );
        table[len - 1] = 9;
        assert_eq!(table.get(len - 1), Some(&9));
        table.ensure(LAZY_SEGMENT_LEN).unwrap();
        table.ensure(LAZY_SEGMENT_LEN + 1).unwrap();
        assert_eq!(table.allocated_segments(), 3);
        let mut seen = 0;
        table.for_each(|_, _| seen += 1);
        assert_eq!(seen, 2 * LAZY_SEGMENT_LEN + 5);
        assert!(table.ensure(len).is_err());
        drop(table);
        assert_eq!(tenant.used().bytes, 0);
    }

    #[test]
    fn ensure_fails_cleanly_when_quota_is_exhausted() {
        let limits = Resources {
            bytes: 64,
            ..Resources::default()
        };
        let tenant = ResourceAccount::vm(limits).tenant(limits).unwrap();
        assert!(LazyTable::<u64>::new(&tenant, 4 * LAZY_SEGMENT_LEN, || 0).is_err());
        assert_eq!(tenant.used().bytes, 0);
        let one_segment = Resources {
            bytes: (LAZY_SEGMENT_LEN * 8) as u64,
            ..Resources::default()
        };
        let tenant = ResourceAccount::vm(one_segment)
            .tenant(one_segment)
            .unwrap();
        let table = LazyTable::<u64>::new(&tenant, 4 * LAZY_SEGMENT_LEN, || 0).unwrap();
        assert!(table.ensure(LAZY_SEGMENT_LEN).is_err());
        assert_eq!(table.allocated_segments(), 1);
        assert_eq!(tenant.used().bytes, one_segment.bytes);
    }

    #[test]
    fn concurrent_ensure_publishes_one_segment() {
        let tenant = account();
        let table = std::sync::Arc::new(
            LazyTable::<u64>::new(&tenant, 2 * LAZY_SEGMENT_LEN, || 1).unwrap(),
        );
        let threads: Vec<_> = (0..8)
            .map(|index| {
                let table = table.clone();
                std::thread::spawn(move || *table.ensure(LAZY_SEGMENT_LEN + index).unwrap())
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), 1);
        }
        assert_eq!(table.allocated_segments(), 2);
        assert_eq!(tenant.used().bytes, (2 * LAZY_SEGMENT_LEN * 8) as u64);
        drop(table);
        assert_eq!(tenant.used().bytes, 0);
    }
}
