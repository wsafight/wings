//! Completion counters and latency histograms of the request hub.

use super::*;

impl RequestHub {
    pub(in crate::scheduler) fn ready_count(&self) -> usize {
        self.ready_total.load(Ordering::Acquire)
    }

    /// Which `delivered` counter an outcome belongs to: replied, timed out,
    /// cancelled, failed.
    #[inline]
    pub(in crate::scheduler) fn outcome_kind(outcome: &RequestOutcome) -> usize {
        match outcome {
            RequestOutcome::TimedOut => 1,
            RequestOutcome::Cancelled => 2,
            RequestOutcome::Failed => 3,
            _ => 0,
        }
    }

    /// Counts one completion that reached its owner's mailbox, and the time
    /// since the request was made (`created_ns == 0` when unknown).
    #[inline]
    pub(in crate::scheduler) fn record_delivered(&self, kind: usize, created_ns: u64) {
        self.delivered[kind].fetch_add(1, Ordering::Relaxed);
        if created_ns != 0 {
            self.ask_latency
                .record_ns(crate::latency::monotonic_ns().saturating_sub(created_ns));
        }
    }

    /// A request's deadline passed `lag` ago and the sweep just timed it out.
    #[inline]
    pub(in crate::scheduler) fn record_timeout_lag(&self, lag: Duration) {
        self.timeout_lag.record(lag);
    }

    pub(in crate::scheduler) fn latency_snapshots(
        &self,
    ) -> (
        crate::latency::HistogramSnapshot,
        crate::latency::HistogramSnapshot,
    ) {
        (self.ask_latency.snapshot(), self.timeout_lag.snapshot())
    }

    /// `[replied, timed_out, cancelled, failed]` completion totals.
    pub(in crate::scheduler) fn delivered_totals(&self) -> [u64; 4] {
        std::array::from_fn(|i| self.delivered[i].load(Ordering::Relaxed))
    }
}
