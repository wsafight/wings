//! Scheduler-wide count of enqueued, not yet popped messages.
//!
//! Every mailbox already knows its own backlog (`tail - popped`). Summing that
//! over all actors is O(actors), so each mailbox also adds its changes to a
//! thread-sharded signed counter: a push adds one on the producing thread's
//! shard, a pop subtracts one on the owner's, and the total is the sum of a
//! fixed number of shards.
//!
//! The total is a sampled gauge. Shards are read one after another, so a push
//! and its pop that land on different shards can be seen out of order and the
//! sum may be briefly off by the operations in flight. It is never used to
//! decide that a drain has finished; `drain()` confirms with an exact scan.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

const SHARDS: usize = 32;

#[repr(align(64))]
struct Shard(AtomicI64);

pub(super) struct QueueGauge {
    shards: [Shard; SHARDS],
}

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static SHARD_INDEX: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARDS;
}

impl QueueGauge {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            shards: std::array::from_fn(|_| Shard(AtomicI64::new(0))),
        })
    }

    /// Adds `delta` (negative for pops) on the calling thread's shard.
    #[inline]
    pub(super) fn add(&self, delta: i64) {
        let index = SHARD_INDEX.try_with(|&index| index).unwrap_or(0);
        self.shards[index].0.fetch_add(delta, Ordering::Relaxed);
    }

    /// Sum over all shards, clamped at zero.
    pub(super) fn total(&self) -> usize {
        let sum: i64 = self
            .shards
            .iter()
            .map(|shard| shard.0.load(Ordering::Relaxed))
            .sum();
        usize::try_from(sum).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_from_many_threads_sum_exactly_at_quiescence() {
        let gauge = QueueGauge::new();
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let gauge = &gauge;
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        gauge.add(1);
                    }
                    for _ in 0..(thread * 1000) {
                        gauge.add(-1);
                    }
                });
            }
        });
        assert_eq!(
            gauge.total(),
            8 * 10_000 - (0..8).map(|t| t * 1000).sum::<usize>()
        );
    }

    #[test]
    fn a_net_negative_sum_reads_as_zero() {
        let gauge = QueueGauge::new();
        gauge.add(-5);
        assert_eq!(gauge.total(), 0);
    }
}
