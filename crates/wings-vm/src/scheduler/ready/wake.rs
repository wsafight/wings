use super::*;

impl RunQueues {
    pub(in crate::scheduler) fn claim_local(&self, worker: usize) -> Option<run::AcquiredActor> {
        let bit = 1u32 << worker;
        while let Some(mailbox) = self.queues[worker].pop(&self.ready_mask, bit) {
            if let Some(acquired) = self.try_acquire_mailbox(worker, mailbox) {
                return Some(acquired);
            }
        }
        None
    }

    /// BEAM/Go-style work-stealing claim: pop from this worker's own run queue
    /// first, then non-blockingly batch-steal from the most congested ready
    /// sibling queue into this worker's local run queue.
    pub(in crate::scheduler) fn claim_or_steal(&self, worker: usize) -> Option<run::AcquiredActor> {
        if let Some(acquired) = self.claim_local(worker) {
            return Some(acquired);
        }
        let workers = self.queues.len();
        if workers <= 1 {
            return None;
        }
        let mut remaining_mask =
            self.ready_mask.load(Ordering::Acquire) & !(1u32 << worker) & !WAKE_GLOBAL_BIT;
        if remaining_mask == 0 {
            return None;
        }
        let worker_bit = 1u32 << worker;
        let mut stolen: [Option<SharedMailbox>; MAX_STEAL_BATCH] =
            [const { None }; MAX_STEAL_BATCH];
        while remaining_mask != 0 {
            let victim = if remaining_mask.count_ones() == 1 {
                remaining_mask.trailing_zeros() as usize
            } else {
                let mut scan = remaining_mask;
                let mut best = scan.trailing_zeros() as usize;
                let mut best_len = self
                    .queues
                    .get(best)
                    .map_or(0, |q| q.len(Ordering::Relaxed));
                scan &= scan - 1;
                while scan != 0 {
                    let candidate = scan.trailing_zeros() as usize;
                    scan &= scan - 1;
                    if let Some(queue) = self.queues.get(candidate) {
                        let len = queue.len(Ordering::Relaxed);
                        if len > best_len {
                            best = candidate;
                            best_len = len;
                        }
                    }
                }
                best
            };
            let victim_bit = 1u32 << victim;
            remaining_mask &= !victim_bit;
            if victim >= workers {
                continue;
            }
            loop {
                let count =
                    self.queues[victim].try_steal_batch(&mut stolen, &self.ready_mask, victim_bit);
                if count == 0 {
                    break;
                }
                for idx in 0..count {
                    if let Some(mailbox) = stolen[idx].take() {
                        if let Some(acquired) = self.try_acquire_mailbox(worker, mailbox) {
                            if idx + 1 < count {
                                self.queues[worker].push_batch(
                                    &mut stolen[idx + 1..count],
                                    &self.ready_mask,
                                    worker_bit,
                                );
                            }
                            return Some(acquired);
                        }
                    }
                }
            }
        }
        None
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn pop_ready_slot(&self, worker: usize) -> Option<usize> {
        let bit = 1u32 << worker;
        while let Some(mailbox) = self.queues[worker].pop(&self.ready_mask, bit) {
            let mut exec = mailbox.exec_lock();
            exec.queued = false;
            if exec.retired {
                continue;
            }
            if exec.owner.is_none() {
                mailbox.set_active_or_queued(false);
            }
            let slot = mailbox.inner.pid.slot as usize;
            drop(exec);
            return Some(slot);
        }
        None
    }

    pub(in crate::scheduler) fn remove_ready_slot(&self, slot: usize) {
        for (worker, queue) in self.queues.iter().enumerate() {
            if let Some(mailbox) = queue.remove_slot(slot, &self.ready_mask, 1u32 << worker) {
                let mut exec = mailbox.exec_lock();
                exec.queued = false;
                if exec.owner.is_none() {
                    mailbox.set_active_or_queued(false);
                }
                return;
            }
        }
    }
}

pub(in crate::scheduler) struct WorkerWakeHub {
    parked_mask: CachePadded<AtomicU32>,
    threads: [OnceLock<Thread>; 16],
}

impl WorkerWakeHub {
    pub(in crate::scheduler) fn new() -> Self {
        Self {
            parked_mask: CachePadded(AtomicU32::new(0)),
            threads: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    pub(in crate::scheduler) fn register(&self, worker: usize) {
        if let Some(slot) = self.threads.get(worker) {
            let _ = slot.set(std::thread::current());
        }
    }

    #[inline]
    pub(in crate::scheduler) fn parked_mask(&self) -> u32 {
        self.parked_mask.load(Ordering::Relaxed)
    }

    pub(in crate::scheduler) fn mark_parked(&self, bit: u32) {
        self.parked_mask.fetch_or(bit, Ordering::SeqCst);
    }

    pub(in crate::scheduler) fn clear_parked(&self, bit: u32) {
        self.parked_mask.fetch_and(!bit, Ordering::Release);
    }

    pub(in crate::scheduler) fn wake_bits(&self, bits: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        let mut mask = bits & self.parked_mask.load(Ordering::Relaxed);
        while mask != 0 {
            let worker = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(thread) = self.threads.get(worker).and_then(OnceLock::get) {
                thread.unpark();
            }
        }
    }

    pub(in crate::scheduler) fn wake_one_other(&self, exclude_bit: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        let mask = self.parked_mask.load(Ordering::Relaxed) & !exclude_bit;
        if mask != 0 {
            let worker = mask.trailing_zeros() as usize;
            if let Some(thread) = self.threads.get(worker).and_then(OnceLock::get) {
                thread.unpark();
            }
        }
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn notify_all(&self) {
        self.wake_bits(u32::MAX);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::scheduler) struct WakeSignal(u32);

impl WakeSignal {
    pub(in crate::scheduler) const NONE: Self = Self(0);
    pub(in crate::scheduler) const ALL: Self = Self(u32::MAX);

    pub(in crate::scheduler) fn worker(index: usize) -> Self {
        Self(1u32 << index)
    }

    pub(in crate::scheduler) fn combine(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(in crate::scheduler) fn fire(self, hub: &WorkerWakeHub) {
        if self.0 != 0 {
            hub.wake_bits(self.0);
        }
    }
}

impl State {
    pub(in crate::scheduler) fn global_signal_needed(&self) -> bool {
        self.closed || !self.requests.is_empty_fast() || self.pending_monitors.is_some()
    }

    pub(in crate::scheduler) fn wake_all_parked(&self) -> WakeSignal {
        WakeSignal::ALL
    }

    pub(in crate::scheduler) fn should_park(
        &self,
        worker: usize,
        progress: bool,
        attempted: bool,
    ) -> bool {
        !progress
            && (attempted
                || (self.run_queues.is_empty(worker) && !self.run_queues.has_stealable(worker)))
    }

    pub(in crate::scheduler) fn next_park_timeout(&self, default: Duration) -> Duration {
        match self.timers.peek() {
            Some(head) => head
                .0
                .deadline
                .saturating_duration_since(Instant::now())
                .min(default),
            None => default,
        }
    }

    pub(in crate::scheduler) fn reserve_slot(&mut self) -> Result<usize, String> {
        let index = self.free.ok_or("scheduler process table full")?;
        let slot = &mut self.slots[index];
        self.free = slot.free_next.take();
        assert!(!slot.creating && slot.actor.is_none() && slot.generation != 0);
        slot.creating = true;
        Ok(index)
    }

    pub(in crate::scheduler) fn release_slot(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        assert!(slot.actor.is_none());
        slot.creating = false;
        if slot.generation != 0 {
            slot.free_next = self.free;
            self.free = Some(index);
        }
    }

    pub(in crate::scheduler) fn enqueue(&mut self, pid: SchedulerPid) -> WakeSignal {
        let index = pid.slot as usize;
        let slot = &self.slots[index];
        if self.closed || slot.generation != pid.generation {
            return WakeSignal::NONE;
        }
        let Some(actor) = slot.actor.as_ref() else {
            return WakeSignal::NONE;
        };
        if actor.stopping {
            return WakeSignal::NONE;
        }
        self.run_queues.enqueue_mailbox((*actor.mailbox).clone())
    }

    pub(in crate::scheduler) fn finish_enqueue(
        &mut self,
        pid: SchedulerPid,
        failed: bool,
    ) -> WakeSignal {
        let index = pid.slot as usize;
        let slot = &self.slots[index];
        if slot.generation != pid.generation {
            return WakeSignal::NONE;
        }
        let Some(actor) = slot.actor.as_ref() else {
            return WakeSignal::NONE;
        };
        self.run_queues.finish_enqueue_mailbox(
            (*actor.mailbox).clone(),
            failed || self.closed || actor.stopping,
        )
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn remove_ready(&mut self, index: usize) {
        self.run_queues.remove_ready_slot(index);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn pop_ready(&mut self, worker: usize) -> Option<usize> {
        self.run_queues.pop_ready_slot(worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_run_queue_isolates_telemetry_cache_line_and_aggregates_counters() {
        assert!(std::mem::align_of::<WorkerRunQueue>() >= 64);
        let rq = RunQueues::new(4, 8).expect("run queues");
        let base = std::ptr::from_ref(&rq.queues[0].fast_slot) as usize;
        let telemetry = std::ptr::from_ref(&rq.queues[0].completed_messages) as usize;
        assert!(
            telemetry.abs_diff(base) >= 64,
            "telemetry counters must not share a cache line with fast_slot/lock"
        );
        rq.add_completed(0, 10);
        rq.add_completed(2, 25);
        rq.add_completed(99, 100); // out-of-range worker is ignored safely
        rq.inc_failed(1);
        rq.inc_failed(3);
        rq.inc_rejected();
        assert_eq!(rq.total_completed(), 35);
        assert_eq!(rq.total_failed(), 2);
        assert_eq!(rq.total_rejected(), 1);
    }
}
