use super::*;

pub(in crate::scheduler) const FAST_SLOT_WRITER: u32 = 1 << 31;

#[repr(align(64))]
pub(in crate::scheduler) struct FastSlot {
    pub(super) state: AtomicU32,
    pub(super) generation: AtomicU32,
    entry: UnsafeCell<Option<SharedMailbox>>,
}

unsafe impl Send for FastSlot {}
unsafe impl Sync for FastSlot {}

impl Default for FastSlot {
    fn default() -> Self {
        Self {
            state: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            entry: UnsafeCell::new(None),
        }
    }
}

impl FastSlot {
    pub(in crate::scheduler) fn write_lock(
        &self,
        observation: Option<&locks::ContentionCounters>,
    ) -> FastSlotWriteGuard<'_> {
        if self
            .state
            .compare_exchange_weak(0, FAST_SLOT_WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return FastSlotWriteGuard(self);
        }
        let mut backoff = locks::Backoff::new();
        let mut failures = 0u64;
        let mut yields = 0u64;
        let contended_at = observation.map(|_| Instant::now());
        loop {
            let current = self.state.load(Ordering::Relaxed);
            if (current & FAST_SLOT_WRITER) == 0 {
                match self.state.compare_exchange_weak(
                    current,
                    current | FAST_SLOT_WRITER,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(_) => {
                        failures = failures.saturating_add(1);
                        continue;
                    }
                }
            }
            failures = failures.saturating_add(1);
            if backoff.snooze() {
                yields = yields.saturating_add(1);
            }
        }
        while (self.state.load(Ordering::Acquire) & !FAST_SLOT_WRITER) != 0 {
            if backoff.snooze() {
                yields = yields.saturating_add(1);
            }
        }
        if let (Some(counters), Some(started)) = (observation, contended_at) {
            counters.record_contended(failures.max(1), yields, started.elapsed());
        }
        FastSlotWriteGuard(self)
    }

    #[inline]
    pub(in crate::scheduler) fn read_lock(
        &self,
        observation: Option<&locks::ContentionCounters>,
    ) -> FastSlotReadGuard<'_> {
        if (self.state.load(Ordering::Relaxed) & FAST_SLOT_WRITER) != 0 {
            return self.read_lock_slow(observation);
        }
        let prev = self.state.fetch_add(1, Ordering::Acquire);
        if (prev & FAST_SLOT_WRITER) == 0 && prev < FAST_SLOT_WRITER - 1 {
            return FastSlotReadGuard(self);
        }
        self.state.fetch_sub(1, Ordering::Relaxed);
        self.read_lock_slow(observation)
    }

    #[cold]
    fn read_lock_slow(
        &self,
        observation: Option<&locks::ContentionCounters>,
    ) -> FastSlotReadGuard<'_> {
        let mut backoff = locks::Backoff::new();
        let mut failures = 1u64;
        let mut yields = 0u64;
        let contended_at = observation.map(|_| Instant::now());
        loop {
            while (self.state.load(Ordering::Relaxed) & FAST_SLOT_WRITER) != 0 {
                if backoff.snooze() {
                    yields = yields.saturating_add(1);
                }
            }
            let current = self.state.load(Ordering::Relaxed);
            if (current & FAST_SLOT_WRITER) == 0 && current < FAST_SLOT_WRITER - 1 {
                if self
                    .state
                    .compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    break;
                }
                std::hint::spin_loop();
                continue;
            }
            failures = failures.saturating_add(1);
        }
        if let (Some(counters), Some(started)) = (observation, contended_at) {
            counters.record_contended(failures, yields, started.elapsed());
        }
        FastSlotReadGuard(self)
    }

    pub(in crate::scheduler) fn set(
        &self,
        generation: u32,
        mailbox: &SharedMailbox,
        observation: Option<&locks::ContentionCounters>,
    ) {
        let mut guard = self.write_lock(observation);
        *guard = Some(mailbox.clone());
        self.generation.store(generation, Ordering::Release);
    }

    pub(in crate::scheduler) fn clear(&self, observation: Option<&locks::ContentionCounters>) {
        let current = {
            let mut guard = self.write_lock(observation);
            self.generation.store(0, Ordering::Release);
            guard.take()
        };
        drop(current);
    }

    #[inline]
    pub(in crate::scheduler) fn with_mailbox<R>(
        &self,
        generation: u32,
        observation: Option<&locks::ContentionCounters>,
        f: impl FnOnce(&SharedMailbox) -> R,
    ) -> Option<R> {
        if self.generation.load(Ordering::Acquire) != generation {
            return None;
        }
        let guard = self.read_lock(observation);
        if self.generation.load(Ordering::Relaxed) != generation {
            return None;
        }
        let mailbox = guard.as_ref()?;
        if mailbox.is_retired() {
            return None;
        }
        Some(f(mailbox))
    }
}

pub(in crate::scheduler) struct FastSlotReadGuard<'slot>(&'slot FastSlot);

impl std::ops::Deref for FastSlotReadGuard<'_> {
    type Target = Option<SharedMailbox>;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.entry.get() }
    }
}

impl Drop for FastSlotReadGuard<'_> {
    fn drop(&mut self) {
        self.0.state.fetch_sub(1, Ordering::Release);
    }
}

pub(in crate::scheduler) struct FastSlotWriteGuard<'slot>(&'slot FastSlot);

impl std::ops::Deref for FastSlotWriteGuard<'_> {
    type Target = Option<SharedMailbox>;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.entry.get() }
    }
}

impl std::ops::DerefMut for FastSlotWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.0.entry.get() }
    }
}

impl Drop for FastSlotWriteGuard<'_> {
    fn drop(&mut self) {
        // Clear only the writer bit so a racing reader that did `fetch_add(1)`
        // before rolling back with `fetch_sub(1)` cannot underflow `state`.
        self.0.state.fetch_and(!FAST_SLOT_WRITER, Ordering::Release);
    }
}
