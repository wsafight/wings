mod wheel;

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(in crate::scheduler) use wheel::TimerWheel;

use super::{Envelope, ScheduledTimer, SchedulerPid, TimerEntry};
use crate::ingress_requests::ReplyTable;
use crate::{Reservation, ResourceAccount};

#[repr(align(64))]
struct TimerShard {
    wheel: Mutex<TimerWheel>,
    earliest_ns: AtomicU64,
    len: AtomicUsize,
}

/// Sharded timing wheel hub decoupled from the global `Mutex<State>`.
///
/// Timers are deterministically partitioned by `target.slot % shards.len()`,
/// preserving strict `(deadline, seq)` FIFO order per target actor while
/// keeping `send_after`, due-timer harvesting, and actor retirement off the
/// global scheduler lock.
pub(super) struct TimerHub {
    shards: Box<[TimerShard]>,
    total_len: AtomicUsize,
    next_seq: AtomicU64,
    epoch: Instant,
}

impl TimerHub {
    pub(super) fn new(shard_count: usize) -> Result<Self, String> {
        let count = shard_count.max(1);
        let mut shards = Vec::new();
        shards
            .try_reserve_exact(count)
            .map_err(|_| "scheduler timer shard allocation failed")?;
        for _ in 0..count {
            shards.push(TimerShard {
                wheel: Mutex::new(TimerWheel::new()),
                earliest_ns: AtomicU64::new(u64::MAX),
                len: AtomicUsize::new(0),
            });
        }
        Ok(Self {
            shards: shards.into_boxed_slice(),
            total_len: AtomicUsize::new(0),
            next_seq: AtomicU64::new(0),
            epoch: Instant::now(),
        })
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.total_len.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn shard_index(&self, target: SchedulerPid) -> usize {
        (target.slot as usize) % self.shards.len()
    }

    #[inline]
    fn deadline_ns(&self, deadline: Instant) -> u64 {
        deadline
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u64::MAX as u128 - 1) as u64
    }

    #[inline]
    fn encode_earliest(&self, earliest: Option<Instant>) -> u64 {
        earliest.map_or(u64::MAX, |deadline| self.deadline_ns(deadline))
    }

    pub(super) fn try_reserve_slot(&self, max_timers: usize) -> bool {
        let mut current = self.total_len.load(Ordering::Acquire);
        loop {
            if current >= max_timers {
                return false;
            }
            match self.total_len.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    pub(super) fn release_slot(&self) {
        self.total_len.fetch_sub(1, Ordering::AcqRel);
    }

    /// Inserts an already-admitted timer (caller must have succeeded in `try_reserve_slot`).
    /// Returns `(inserted_at_global_head, global_earliest_deadline)`.
    pub(super) fn push_admitted(
        &self,
        target: SchedulerPid,
        deadline: Instant,
        envelope: Envelope,
        account: ResourceAccount,
        replies: Arc<ReplyTable>,
        node_charge: Reservation,
    ) -> (bool, Option<Instant>) {
        let prev_global = self.earliest_ns();
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let shard = &self.shards[self.shard_index(target)];
        let mut wheel = shard
            .wheel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wheel.push(TimerEntry(Box::new(ScheduledTimer {
            target,
            deadline,
            seq,
            envelope: Some(envelope),
            account,
            replies,
            _node_charge: node_charge,
            retries: 0,
        })));
        shard.len.store(wheel.len(), Ordering::Release);
        let shard_earliest = self.encode_earliest(wheel.next_deadline());
        shard.earliest_ns.store(shard_earliest, Ordering::Release);
        drop(wheel);
        let next_global = self.earliest_ns();
        let inserted_at_head = self.deadline_ns(deadline) < prev_global;
        (inserted_at_head, self.decode_ns(next_global))
    }

    #[inline]
    fn earliest_ns(&self) -> u64 {
        let mut min_ns = u64::MAX;
        for shard in &self.shards {
            let ns = shard.earliest_ns.load(Ordering::Acquire);
            if ns < min_ns {
                min_ns = ns;
            }
        }
        min_ns
    }

    #[inline]
    fn decode_ns(&self, ns: u64) -> Option<Instant> {
        if ns == u64::MAX {
            None
        } else {
            self.epoch.checked_add(Duration::from_nanos(ns))
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        if self.is_empty() {
            return None;
        }
        self.decode_ns(self.earliest_ns())
    }

    pub(super) fn pop_due_into(&self, now: Instant, out: &mut Vec<TimerEntry>) {
        if self.is_empty() {
            return;
        }
        let now_ns = self.deadline_ns(now);
        for shard in &self.shards {
            if shard.earliest_ns.load(Ordering::Acquire) > now_ns {
                continue;
            }
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut popped = 0usize;
            while let Some(entry) = wheel.pop_due(now) {
                out.push(entry);
                popped += 1;
            }
            if popped > 0 {
                shard.len.store(wheel.len(), Ordering::Release);
                shard.earliest_ns.store(
                    self.encode_earliest(wheel.next_deadline()),
                    Ordering::Release,
                );
                self.total_len.fetch_sub(popped, Ordering::AcqRel);
            }
        }
    }

    /// Reinserts timers whose delivery was deferred because the target mailbox
    /// was full. The deadline advances by an exponential backoff (`1ms << retries`,
    /// capped at 128ms) instead of staying in the past: an unmodified requeue
    /// keeps `timer_due()` permanently true and every worker busy-loops on
    /// `pop_due -> failed push -> requeue` while the congested actor cannot get
    /// the CPU it needs to drain. Equal backoff deadlines still resolve through
    /// the original `(deadline, seq)` ordering.
    pub(super) fn requeue_deferred(&self, entries: Vec<TimerEntry>, now: Instant) {
        for mut entry in entries {
            entry.0.retries = entry.0.retries.saturating_add(1).min(7);
            let backoff = Duration::from_millis(1u64 << entry.0.retries);
            if let Some(deadline) = now.checked_add(backoff) {
                entry.0.deadline = deadline;
            } else {
                entry.0.deadline = now;
            }
            let shard = &self.shards[self.shard_index(entry.0.target)];
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            wheel.push(entry);
            shard.len.store(wheel.len(), Ordering::Release);
            shard.earliest_ns.store(
                self.encode_earliest(wheel.next_deadline()),
                Ordering::Release,
            );
            self.total_len.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) fn drain_for_target(&self, target: SchedulerPid, out: &mut Vec<TimerEntry>) {
        let shard = &self.shards[self.shard_index(target)];
        if shard.len.load(Ordering::Acquire) == 0 {
            return;
        }
        let before = out.len();
        let mut wheel = shard
            .wheel
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        wheel.drain_for_target(target, out);
        let removed = out.len() - before;
        if removed > 0 {
            shard.len.store(wheel.len(), Ordering::Release);
            shard.earliest_ns.store(
                self.encode_earliest(wheel.next_deadline()),
                Ordering::Release,
            );
            self.total_len.fetch_sub(removed, Ordering::AcqRel);
        }
    }

    pub(super) fn clear_all(&self) -> Vec<TimerEntry> {
        let mut out = Vec::new();
        for shard in &self.shards {
            let mut wheel = shard
                .wheel
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            wheel.clear_into(&mut out);
            shard.len.store(0, Ordering::Release);
            shard.earliest_ns.store(u64::MAX, Ordering::Release);
        }
        self.total_len.store(0, Ordering::Release);
        out
    }
}
