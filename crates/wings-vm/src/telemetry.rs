use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::ExecutionFault;
use crate::latency::HistogramSnapshot;

pub const MAX_FAULT_REPORTS: usize = 64;

/// Latency histograms, in power-of-two nanosecond buckets (the first holds
/// everything up to 256 ns). Execution slices and schedule delays are sampled
/// (one event in 64 and one in 16); the others record every event.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SchedulerLatencies {
    /// A request made by `.ask`, from the call until its completion (reply,
    /// timeout, cancel or failure) is queued for the owner.
    pub ask_lifecycle: HistogramSnapshot,
    /// How long past its deadline a request was when it was timed out.
    pub ask_timeout_lag: HistogramSnapshot,
    /// A worker running one actor's handler: a fast-path message or one
    /// preemption slice of a longer handler.
    pub execution_slice: HistogramSnapshot,
    /// An actor going from idle to runnable until a worker claims it. This is
    /// how long the message that woke the actor waited in its mailbox, which
    /// is the only queue wait recorded: timing every message would put a clock
    /// read on the per-message path, and stamping a sampled subset cost 5 to
    /// 9% of message throughput in the closed-loop probe.
    pub schedule_delay: HistogramSnapshot,
    /// A garbage collection as seen by the actor. Process-wide, like the
    /// allocator counters.
    pub gc_pause: HistogramSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SchedulerMetrics {
    pub workers: usize,
    pub draining: bool,
    pub closed: bool,
    pub live_actors: usize,
    pub active_actors: usize,
    pub queued_messages: usize,
    pub completed_messages: u64,
    pub failed_messages: u64,
    pub rejected_messages: u64,
    /// In-language `.ask` requests currently pending.
    pub requests_active: usize,
    /// Pending requests whose outcome is set and awaits owner delivery.
    pub requests_ready: usize,
    pub requests_replied: u64,
    pub requests_timed_out: u64,
    pub requests_cancelled: u64,
    pub requests_failed: u64,
    pub timers_pending: usize,
    pub latencies: SchedulerLatencies,
    /// Sampled execution time per actor handler.
    pub handlers: Vec<crate::HandlerLatencySnapshot>,
    pub fault_reports_recorded: u64,
    pub allocator_requested_bytes: u64,
    pub allocator_usable_bytes: u64,
    pub allocator_slack_bytes: u64,
    pub process_rss_bytes: Option<u64>,
}

impl SchedulerMetrics {
    pub fn to_prometheus_text(&self) -> String {
        let mut out = String::with_capacity(1024);
        let _ = writeln!(out, "# TYPE wings_vm_workers gauge");
        let _ = writeln!(out, "wings_vm_workers {}", self.workers);
        let _ = writeln!(out, "# TYPE wings_vm_draining gauge");
        let _ = writeln!(out, "wings_vm_draining {}", u8::from(self.draining));
        let _ = writeln!(out, "# TYPE wings_vm_closed gauge");
        let _ = writeln!(out, "wings_vm_closed {}", u8::from(self.closed));
        let _ = writeln!(out, "# TYPE wings_vm_live_actors gauge");
        let _ = writeln!(out, "wings_vm_live_actors {}", self.live_actors);
        let _ = writeln!(out, "# TYPE wings_vm_active_actors gauge");
        let _ = writeln!(out, "wings_vm_active_actors {}", self.active_actors);
        let _ = writeln!(out, "# TYPE wings_vm_queued_messages gauge");
        let _ = writeln!(out, "wings_vm_queued_messages {}", self.queued_messages);
        let _ = writeln!(out, "# TYPE wings_vm_completed_messages_total counter");
        let _ = writeln!(
            out,
            "wings_vm_completed_messages_total {}",
            self.completed_messages
        );
        let _ = writeln!(out, "# TYPE wings_vm_failed_messages_total counter");
        let _ = writeln!(
            out,
            "wings_vm_failed_messages_total {}",
            self.failed_messages
        );
        let _ = writeln!(out, "# TYPE wings_vm_rejected_messages_total counter");
        let _ = writeln!(
            out,
            "wings_vm_rejected_messages_total {}",
            self.rejected_messages
        );
        let _ = writeln!(out, "# TYPE wings_vm_requests_active gauge");
        let _ = writeln!(out, "wings_vm_requests_active {}", self.requests_active);
        let _ = writeln!(out, "# TYPE wings_vm_requests_ready gauge");
        let _ = writeln!(out, "wings_vm_requests_ready {}", self.requests_ready);
        let _ = writeln!(out, "# TYPE wings_vm_requests_completed_total counter");
        for (outcome, total) in [
            ("replied", self.requests_replied),
            ("timed_out", self.requests_timed_out),
            ("cancelled", self.requests_cancelled),
            ("failed", self.requests_failed),
        ] {
            let _ = writeln!(
                out,
                "wings_vm_requests_completed_total{{outcome=\"{outcome}\"}} {total}"
            );
        }
        let _ = writeln!(out, "# TYPE wings_vm_timers_pending gauge");
        let _ = writeln!(out, "wings_vm_timers_pending {}", self.timers_pending);
        let _ = writeln!(out, "# TYPE wings_vm_fault_reports_total counter");
        let _ = writeln!(
            out,
            "wings_vm_fault_reports_total {}",
            self.fault_reports_recorded
        );
        let _ = writeln!(out, "# TYPE wings_vm_allocator_requested_bytes gauge");
        let _ = writeln!(
            out,
            "wings_vm_allocator_requested_bytes {}",
            self.allocator_requested_bytes
        );
        let _ = writeln!(out, "# TYPE wings_vm_allocator_usable_bytes gauge");
        let _ = writeln!(
            out,
            "wings_vm_allocator_usable_bytes {}",
            self.allocator_usable_bytes
        );
        let _ = writeln!(out, "# TYPE wings_vm_allocator_slack_bytes gauge");
        let _ = writeln!(
            out,
            "wings_vm_allocator_slack_bytes {}",
            self.allocator_slack_bytes
        );
        let latencies = &self.latencies;
        latencies.ask_lifecycle.write_prometheus(
            &mut out,
            "wings_vm_ask_lifecycle_seconds",
            "Time from an .ask call until its completion is queued for the owner.",
        );
        latencies.ask_timeout_lag.write_prometheus(
            &mut out,
            "wings_vm_ask_timeout_lag_seconds",
            "How long past its deadline a request was when it was timed out.",
        );
        latencies.execution_slice.write_prometheus(
            &mut out,
            "wings_vm_execution_slice_seconds",
            "Time a worker spends running one actor handler or slice (sampled 1 in 64).",
        );
        latencies.schedule_delay.write_prometheus(
            &mut out,
            "wings_vm_schedule_delay_seconds",
            "Time from an actor becoming runnable until a worker claims it (sampled 1 in 16).",
        );
        if !self.handlers.is_empty() {
            let _ = writeln!(
                out,
                "# HELP wings_vm_handler_execution_seconds Sampled handler execution time (about one call in 64)."
            );
            let _ = writeln!(out, "# TYPE wings_vm_handler_execution_seconds summary");
            for row in &self.handlers {
                let labels = format!("actor=\"{}\",handler=\"{}\"", row.actor, row.handler);
                let _ = writeln!(
                    out,
                    "wings_vm_handler_execution_seconds_sum{{{labels}}} {:e}",
                    row.sum_ns as f64 / 1e9
                );
                let _ = writeln!(
                    out,
                    "wings_vm_handler_execution_seconds_count{{{labels}}} {}",
                    row.samples
                );
                let _ = writeln!(
                    out,
                    "wings_vm_handler_execution_max_seconds{{{labels}}} {:e}",
                    row.max_ns as f64 / 1e9
                );
            }
        }
        latencies.gc_pause.write_prometheus(
            &mut out,
            "wings_vm_gc_pause_seconds",
            "Garbage collection duration, process-wide.",
        );
        if let Some(rss) = self.process_rss_bytes {
            let _ = writeln!(out, "# TYPE wings_vm_process_rss_bytes gauge");
            let _ = writeln!(out, "wings_vm_process_rss_bytes {rss}");
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct DrainReport {
    pub drained: bool,
    pub elapsed_ms: u64,
    pub remaining_active: usize,
    pub remaining_queued: usize,
    pub remaining_timers: usize,
    pub remaining_requests: usize,
    pub remaining_monitor_notifications: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FaultReport {
    pub pid_slot: u32,
    pub pid_generation: u32,
    pub actor: String,
    pub handler: Option<String>,
    pub reason: String,
    pub fault: Option<String>,
    pub steps_consumed: u64,
    pub max_steps: u64,
    pub heap_allocated: Option<usize>,
    pub heap_collections: Option<u64>,
    pub elapsed_ms: u64,
}

impl FaultReport {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        pid_slot: u32,
        pid_generation: u32,
        actor: String,
        handler: Option<String>,
        reason: String,
        fault: Option<ExecutionFault>,
        steps_consumed: u64,
        max_steps: u64,
        heap_allocated: Option<usize>,
        heap_collections: Option<u64>,
        elapsed_ms: u64,
    ) -> Self {
        Self {
            pid_slot,
            pid_generation,
            actor,
            handler,
            reason,
            fault: fault.map(|f| format!("{f:?}")),
            steps_consumed,
            max_steps,
            heap_allocated,
            heap_collections,
            elapsed_ms,
        }
    }
}

pub(crate) struct FaultLog {
    entries: Mutex<VecDeque<FaultReport>>,
    total: AtomicU64,
}

impl Default for FaultLog {
    fn default() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(MAX_FAULT_REPORTS)),
            total: AtomicU64::new(0),
        }
    }
}

impl FaultLog {
    pub(crate) fn record(&self, report: FaultReport) {
        self.total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.entries.lock() {
            if guard.len() == MAX_FAULT_REPORTS {
                guard.pop_front();
            }
            guard.push_back(report);
        }
    }

    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub(crate) fn snapshot(&self) -> Vec<FaultReport> {
        self.entries
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prometheus_text_includes_core_gauges_and_counters() {
        let metrics = SchedulerMetrics {
            workers: 4,
            draining: false,
            closed: false,
            live_actors: 12,
            active_actors: 2,
            queued_messages: 5,
            completed_messages: 100,
            failed_messages: 1,
            rejected_messages: 3,
            requests_active: 7,
            requests_ready: 1,
            requests_replied: 20,
            requests_timed_out: 4,
            requests_cancelled: 2,
            requests_failed: 1,
            timers_pending: 6,
            latencies: SchedulerLatencies::default(),
            handlers: vec![crate::HandlerLatencySnapshot {
                actor: "Counter".into(),
                handler: "inc".into(),
                samples: 3,
                sum_ns: 3000,
                max_ns: 2000,
            }],
            fault_reports_recorded: 1,
            allocator_requested_bytes: 1024,
            allocator_usable_bytes: 1280,
            allocator_slack_bytes: 256,
            process_rss_bytes: Some(4096),
        };
        let text = metrics.to_prometheus_text();
        assert!(text.contains("wings_vm_workers 4"));
        assert!(text.contains("wings_vm_completed_messages_total 100"));
        assert!(text.contains("wings_vm_rejected_messages_total 3"));
        assert!(text.contains("wings_vm_requests_active 7"));
        assert!(text.contains("wings_vm_requests_completed_total{outcome=\"timed_out\"} 4"));
        assert!(text.contains("wings_vm_timers_pending 6"));
        for name in [
            "wings_vm_ask_lifecycle_seconds",
            "wings_vm_ask_timeout_lag_seconds",
            "wings_vm_execution_slice_seconds",
            "wings_vm_schedule_delay_seconds",
            "wings_vm_gc_pause_seconds",
        ] {
            assert!(text.contains(&format!("# TYPE {name} histogram")), "{name}");
            assert!(text.contains(&format!("{name}_count 0")), "{name}");
        }
        assert!(text.contains(
            "wings_vm_handler_execution_seconds_count{actor=\"Counter\",handler=\"inc\"} 3"
        ));
        assert!(text.contains("wings_vm_process_rss_bytes 4096"));
    }

    #[test]
    fn fault_log_is_bounded_and_tracks_total_count() {
        let log = FaultLog::default();
        for i in 0..(MAX_FAULT_REPORTS + 10) {
            log.record(FaultReport::new(
                0,
                1,
                "Counter".into(),
                Some("Add".into()),
                format!("err-{i}"),
                Some(ExecutionFault::Overflow),
                10,
                100,
                Some(2),
                Some(0),
                i as u64,
            ));
        }
        assert_eq!(log.total(), (MAX_FAULT_REPORTS + 10) as u64);
        let snap = log.snapshot();
        assert_eq!(snap.len(), MAX_FAULT_REPORTS);
        assert_eq!(snap.first().unwrap().reason, "err-10");
    }
}
