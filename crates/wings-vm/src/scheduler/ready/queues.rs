use super::*;

pub(in crate::scheduler) struct RunQueues {
    pub(super) queues: Box<[WorkerRunQueue]>,
    pub(in crate::scheduler) ready_mask: CachePadded<AtomicU32>,
    epoch: Instant,
    pub(in crate::scheduler) next_timer_ns: AtomicU64,
    timer_epoch: AtomicU64,
    pub(in crate::scheduler) draining: AtomicBool,
    pub(in crate::scheduler) closed: AtomicBool,
    rejected_messages: CachePadded<AtomicU64>,
    pub(in crate::scheduler) changed: WorkerWakeHub,
    drain_wait: (std::sync::Mutex<()>, std::sync::Condvar),
}

impl RunQueues {
    pub(in crate::scheduler) fn new(workers: usize) -> Result<Arc<Self>, String> {
        let mut queues = Vec::new();
        queues
            .try_reserve_exact(workers)
            .map_err(|_| "scheduler run queue vector allocation failed")?;
        for _ in 0..workers {
            queues.push(WorkerRunQueue::new());
        }
        Ok(Arc::new(Self {
            queues: queues.into_boxed_slice(),
            ready_mask: CachePadded(AtomicU32::new(0)),
            epoch: Instant::now(),
            next_timer_ns: AtomicU64::new(u64::MAX),
            timer_epoch: AtomicU64::new(0),
            draining: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            rejected_messages: CachePadded(AtomicU64::new(0)),
            changed: WorkerWakeHub::new(),
            drain_wait: (std::sync::Mutex::new(()), std::sync::Condvar::new()),
        }))
    }

    #[inline]
    pub(in crate::scheduler) fn add_completed(&self, worker: usize, count: u64) {
        if let Some(queue) = self.queues.get(worker) {
            queue
                .completed_messages
                .0
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn inc_failed(&self, worker: usize) {
        if let Some(queue) = self.queues.get(worker) {
            queue.failed_messages.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn inc_rejected(&self) {
        self.rejected_messages.0.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn total_completed(&self) -> u64 {
        self.queues
            .iter()
            .map(|q| q.completed_messages.0.load(Ordering::Relaxed))
            .sum()
    }

    #[inline]
    pub(in crate::scheduler) fn total_failed(&self) -> u64 {
        self.queues
            .iter()
            .map(|q| q.failed_messages.load(Ordering::Relaxed))
            .sum()
    }

    #[inline]
    pub(in crate::scheduler) fn total_rejected(&self) -> u64 {
        self.rejected_messages.0.load(Ordering::Relaxed)
    }

    #[inline]
    pub(in crate::scheduler) fn worker_count(&self) -> usize {
        self.queues.len()
    }

    #[inline]
    pub(in crate::scheduler) fn elapsed_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis().min(u64::MAX as u128) as u64
    }

    #[inline]
    pub(in crate::scheduler) fn total_active(&self) -> usize {
        self.queues
            .iter()
            .map(|q| q.active.load(Ordering::Acquire) as usize)
            .sum()
    }

    #[inline]
    fn encode_deadline(&self, deadline: Option<Instant>) -> u64 {
        match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(self.epoch)
                .as_nanos()
                .min((u64::MAX - 1) as u128) as u64,
            None => u64::MAX,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn timer_epoch(&self) -> u64 {
        self.timer_epoch.load(Ordering::SeqCst)
    }

    /// Publishes a newly inserted deadline without rescanning all shards.
    /// Returns `true` if `deadline` became strictly earlier than the previous
    /// global deadline.
    #[inline]
    pub(in crate::scheduler) fn publish_earlier_timer(&self, deadline: Instant) -> bool {
        let next = self.encode_deadline(Some(deadline));
        self.timer_epoch.fetch_add(1, Ordering::SeqCst);
        let prev = self.next_timer_ns.fetch_min(next, Ordering::SeqCst);
        next < prev
    }

    /// Publishes a rescanned global deadline only if no concurrent insertion
    /// bumped `timer_epoch` in the meantime. Returns `false` if the caller
    /// should rescan and retry.
    #[inline]
    pub(in crate::scheduler) fn publish_next_timer_checked(
        &self,
        expected_epoch: u64,
        deadline: Option<Instant>,
    ) -> bool {
        let next = self.encode_deadline(deadline);
        let cur = self.next_timer_ns.load(Ordering::Acquire);
        if next < cur {
            self.next_timer_ns.fetch_min(next, Ordering::SeqCst);
            return true;
        }
        if next == cur {
            return self.timer_epoch.load(Ordering::SeqCst) == expected_epoch;
        }
        if self.timer_epoch.load(Ordering::SeqCst) != expected_epoch {
            return false;
        }
        if self
            .next_timer_ns
            .compare_exchange(cur, next, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.timer_epoch.load(Ordering::SeqCst) == expected_epoch
    }

    #[inline]
    pub(in crate::scheduler) fn timer_due(&self) -> bool {
        let next = self.next_timer_ns.load(Ordering::Acquire);
        next != u64::MAX && self.elapsed_ns() >= next
    }

    #[inline]
    pub(in crate::scheduler) fn next_timer_wait(&self, default: Duration) -> Option<Duration> {
        let next = self.next_timer_ns.load(Ordering::SeqCst);
        if next == u64::MAX {
            return Some(default);
        }
        let now = self.elapsed_ns();
        if now >= next {
            None
        } else {
            Some(Duration::from_nanos(next - now).min(default))
        }
    }

    #[inline]
    fn elapsed_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min((u64::MAX - 1) as u128) as u64
    }

    #[inline]
    pub(in crate::scheduler) fn is_empty(&self, worker: usize) -> bool {
        self.queues[worker].is_empty()
    }

    #[inline]
    pub(in crate::scheduler) fn is_empty_seqcst(&self, worker: usize) -> bool {
        self.queues[worker].is_empty_seqcst()
    }

    #[inline]
    pub(in crate::scheduler) fn local_len(&self, worker: usize) -> usize {
        self.queues[worker].len(Ordering::Acquire)
    }

    #[inline]
    pub(in crate::scheduler) fn inc_active(&self, worker: usize) {
        let atomic = &self.queues[worker].active;
        atomic.store(atomic.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn dec_active(&self, worker: usize) {
        let atomic = &self.queues[worker].active;
        let next = atomic.load(Ordering::Relaxed).saturating_sub(1);
        atomic.store(next, Ordering::Release);
        if next == 0 && self.draining.load(Ordering::Acquire) {
            self.notify_drain();
        }
    }

    pub(in crate::scheduler) fn notify_drain(&self) {
        let _guard = self
            .drain_wait
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.drain_wait.1.notify_all();
    }

    pub(in crate::scheduler) fn wait_drain_tick(&self, timeout: Duration) {
        let guard = self
            .drain_wait
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.drain_wait.1.wait_timeout(guard, timeout);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn set_active(&self, worker: usize, value: u32) {
        self.queues[worker].active.store(value, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn is_solo_awake(&self, worker: usize) -> bool {
        let workers = self.queues.len();
        if workers <= 1 {
            return true;
        }
        let all = if workers >= 32 {
            u32::MAX
        } else {
            (1u32 << workers) - 1
        };
        let others = all & !(1u32 << worker);
        (self.changed.parked_mask() & others) == others
    }

    pub(in crate::scheduler) fn select_worker(
        &self,
        slot_index: usize,
        last_worker: Option<usize>,
    ) -> usize {
        let workers = self.queues.len();
        if workers <= 1 {
            return 0;
        }
        let parked = self.changed.parked_mask();
        let all_workers_mask = if workers >= 32 {
            u32::MAX
        } else {
            (1u32 << workers) - 1
        };
        if let Some(preferred) = last_worker.filter(|&w| w < workers) {
            if (parked & (1u32 << preferred)) == 0
                && self.queues[preferred].active.load(Ordering::Relaxed) == 0
            {
                return preferred;
            }
            // BEAM-style scheduler compaction (+scl true): never wake a parked
            // worker when another awake worker is completely idle, so low-rate
            // traffic stays compacted on the active worker(s) without futex
            // ping-pong.
            for candidate in 0..workers {
                if (parked & (1u32 << candidate)) == 0
                    && self.queues[candidate].active.load(Ordering::Relaxed) == 0
                    && self.queues[candidate].len(Ordering::Relaxed) == 0
                {
                    return candidate;
                }
            }
            if (parked & all_workers_mask) == all_workers_mask
                && self.queues[0].active.load(Ordering::Relaxed) == 0
                && self.queues[0].len(Ordering::Relaxed) == 0
            {
                return 0;
            }
            if self.queues[preferred].active.load(Ordering::Relaxed) == 0 {
                return preferred;
            }
            for offset in 1..workers {
                let candidate = (preferred + offset) % workers;
                if self.queues[candidate].active.load(Ordering::Relaxed) == 0
                    && self.queues[candidate].len(Ordering::Relaxed) == 0
                {
                    return candidate;
                }
            }
            let mut best = preferred;
            let mut best_load = self.queues[preferred].load();
            for offset in 1..workers {
                let candidate = (preferred + offset) % workers;
                let load = self.queues[candidate].load();
                if load < best_load {
                    best = candidate;
                    best_load = load;
                }
            }
            return best;
        }
        // BEAM-style scheduler compaction (+scl true) on initial placement:
        // when all workers are completely idle (or when any worker is parked),
        // compact onto the lowest-numbered awake idle worker (or worker 0) so
        // sequential / low-concurrency actors stay on worker 0 and keep sibling
        // workers parked. When multiple workers are already active/queued and
        // all awake, preserve slot affinity.
        let all_idle = self
            .queues
            .iter()
            .all(|q| q.active.load(Ordering::Relaxed) == 0 && q.len(Ordering::Relaxed) == 0);
        if all_idle || (parked & all_workers_mask) != 0 {
            for candidate in 0..workers {
                if (parked & (1u32 << candidate)) == 0
                    && self.queues[candidate].active.load(Ordering::Relaxed) == 0
                    && self.queues[candidate].len(Ordering::Relaxed) == 0
                {
                    return candidate;
                }
            }
            if self.queues[0].active.load(Ordering::Relaxed) == 0
                && self.queues[0].len(Ordering::Relaxed) == 0
            {
                return 0;
            }
        }
        let preferred = slot_index % workers;
        if self.queues[preferred].active.load(Ordering::Relaxed) == 0 {
            return preferred;
        }
        for offset in 1..workers {
            let candidate = (preferred + offset) % workers;
            if self.queues[candidate].active.load(Ordering::Relaxed) == 0
                && self.queues[candidate].len(Ordering::Relaxed) == 0
            {
                return candidate;
            }
        }
        let mut best = preferred;
        let mut best_load = self.queues[preferred].load();
        for offset in 1..workers {
            let candidate = (preferred + offset) % workers;
            let load = self.queues[candidate].load();
            if load < best_load {
                best = candidate;
                best_load = load;
            }
        }
        best
    }

    pub(in crate::scheduler) fn push_and_wake(&self, worker: usize, mailbox: SharedMailbox) {
        let bit = 1u32 << worker;
        let (was_empty, congested) = self.queues[worker].push(mailbox, &self.ready_mask, bit);
        if was_empty {
            self.changed.wake_bits(bit);
        }
        if congested {
            self.changed.wake_one_other(bit);
        }
    }

    pub(in crate::scheduler) fn push_lifo_and_wake(&self, worker: usize, mailbox: SharedMailbox) {
        let bit = 1u32 << worker;
        let (was_empty, congested) = self.queues[worker].push_lifo(mailbox, &self.ready_mask, bit);
        if was_empty {
            self.changed.wake_bits(bit);
        }
        if congested {
            self.changed.wake_one_other(bit);
        }
    }

    pub(in crate::scheduler) fn push_deferred(
        &self,
        worker: usize,
        mailbox: SharedMailbox,
    ) -> WakeSignal {
        let bit = 1u32 << worker;
        let (_, congested) = self.queues[worker].push(mailbox, &self.ready_mask, bit);
        if congested {
            WakeSignal::ALL
        } else {
            WakeSignal::worker(worker)
        }
    }

    #[inline]
    pub(in crate::scheduler) fn has_stealable(&self, worker: usize) -> bool {
        let mut mask =
            self.ready_mask.load(Ordering::Acquire) & !(1u32 << worker) & !WAKE_GLOBAL_BIT;
        while mask != 0 {
            let other = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(queue) = self.queues.get(other) {
                let len = queue.len(Ordering::Relaxed);
                if len > 1 || (len > 0 && queue.active.load(Ordering::Relaxed) > 0) {
                    return true;
                }
            }
        }
        false
    }

    /// Lock-free (wrt global `Mutex<State>`) enqueue for a fast-pushed mailbox
    /// whose producer transitioned `active_or_queued` from `false` to `true`.
    pub(in crate::scheduler) fn enqueue_fast_pushed(&self, mailbox: SharedMailbox) {
        if self.closed.load(Ordering::Acquire) || mailbox.is_retired() || mailbox.is_stopping() {
            let exec = mailbox.exec_lock();
            if exec.owner.is_none() && !exec.queued {
                mailbox.set_active_or_queued(false);
            }
            return;
        }
        // `try_push_fast` exclusively won the `active_or_queued: false -> true`
        // transition, but that atomic does not synchronize with the
        // control-plane `exec.queued` marker a `State::enqueue` /
        // `finish_enqueue` push sets, nor with a concurrent ownership change.
        // Without coordinating on `exec_lock` here the same mailbox node can be
        // linked into a run queue twice (once by this winner, once by the
        // control plane or a worker release) — corrupting the intrusive
        // `next_ready` list. Validate and mark under `exec_lock` so the
        // queueing transition is exactly-once across every enqueue path.
        let (last_worker, proceed) = {
            let mut exec = mailbox.exec_lock();
            if self.closed.load(Ordering::Acquire)
                || exec.retired
                || mailbox.is_stopping()
                || exec.queued
                || exec.owner.is_some()
            {
                if exec.owner.is_none() && !exec.queued && !exec.retired && !mailbox.is_stopping() {
                    mailbox.set_active_or_queued(false);
                }
                return;
            }
            exec.queued = true;
            (exec.last_worker, true)
        };
        debug_assert!(proceed);
        let slot_index = mailbox.inner.pid.slot as usize;
        let worker = self.select_worker(slot_index, last_worker);
        self.push_and_wake(worker, mailbox);
    }

    /// Lock-free enqueue for an in-VM actor-to-actor send originating from
    /// `origin_worker`: when routed back to `origin_worker`, places the newly
    /// woken actor into the bounded LIFO slot for L1 cache locality.
    pub(in crate::scheduler) fn enqueue_lifo_pushed(
        &self,
        origin_worker: usize,
        mailbox: SharedMailbox,
    ) {
        if self.closed.load(Ordering::Acquire) || mailbox.is_retired() || mailbox.is_stopping() {
            let exec = mailbox.exec_lock();
            if exec.owner.is_none() && !exec.queued {
                mailbox.set_active_or_queued(false);
            }
            return;
        }
        let (last_worker, proceed) = {
            let mut exec = mailbox.exec_lock();
            if self.closed.load(Ordering::Acquire)
                || exec.retired
                || mailbox.is_stopping()
                || exec.queued
                || exec.owner.is_some()
            {
                if exec.owner.is_none() && !exec.queued && !exec.retired && !mailbox.is_stopping() {
                    mailbox.set_active_or_queued(false);
                }
                return;
            }
            exec.queued = true;
            (exec.last_worker, true)
        };
        debug_assert!(proceed);
        let slot_index = mailbox.inner.pid.slot as usize;
        let worker = self.select_worker(slot_index, last_worker);
        if worker == origin_worker {
            self.push_lifo_and_wake(worker, mailbox);
        } else {
            self.push_and_wake(worker, mailbox);
        }
    }

    /// Enqueue a mailbox from the control plane (`State::enqueue`), returning
    /// a `WakeSignal` to fire after `Mutex<State>` is released.
    pub(in crate::scheduler) fn enqueue_mailbox(&self, mailbox: SharedMailbox) -> WakeSignal {
        let mut exec = mailbox.exec_lock();
        if self.closed.load(Ordering::Acquire)
            || exec.retired
            || mailbox.is_stopping()
            || exec.queued
            || exec.owner.is_some()
        {
            return WakeSignal::NONE;
        }
        if !mailbox.mark_enqueued_if_nonempty() {
            return WakeSignal::NONE;
        }
        exec.queued = true;
        let last_worker = exec.last_worker;
        let slot_index = mailbox.inner.pid.slot as usize;
        drop(exec);
        let worker = self.select_worker(slot_index, last_worker);
        self.push_deferred(worker, mailbox)
    }

    pub(in crate::scheduler) fn finish_enqueue_mailbox(
        &self,
        mailbox: SharedMailbox,
        failed: bool,
    ) -> WakeSignal {
        let mut exec = mailbox.exec_lock();
        assert!(exec.owner.is_none());
        if failed || self.closed.load(Ordering::Acquire) || exec.retired || mailbox.is_stopping() {
            mailbox.set_active_or_queued(false);
            return WakeSignal::NONE;
        }
        if exec.queued {
            return WakeSignal::NONE;
        }
        if !mailbox.keep_active_if_nonempty() {
            return WakeSignal::NONE;
        }
        exec.queued = true;
        let last_worker = exec.last_worker;
        let slot_index = mailbox.inner.pid.slot as usize;
        drop(exec);
        let worker = self.select_worker(slot_index, last_worker);
        self.push_deferred(worker, mailbox)
    }

    pub(super) fn try_acquire_mailbox(
        &self,
        worker: usize,
        mailbox: SharedMailbox,
    ) -> Option<run::AcquiredActor> {
        let mut exec = mailbox.exec_lock();
        exec.queued = false;
        if exec.retired
            || mailbox.is_stopping()
            || self.closed.load(Ordering::Acquire)
            || exec.owner.is_some()
        {
            if exec.owner.is_none() {
                mailbox.set_active_or_queued(false);
            }
            return None;
        }
        if mailbox.owner_is_empty() && !mailbox.release_active_if_empty_owner() {
            return None;
        }
        exec.owner = Some(worker);
        if exec.last_worker != Some(worker) {
            if exec.last_worker.is_some() {
                exec.migrations += 1;
            }
            exec.last_worker = Some(worker);
        }
        let image = exec.image.take().expect("unowned actor image");
        drop(exec);
        self.inc_active(worker);
        Some(run::AcquiredActor { image, mailbox })
    }
}
