use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::ExecutionFault;

pub const MAX_FAULT_REPORTS: usize = 64;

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

    pub(crate) fn drain(&self) -> Vec<FaultReport> {
        self.entries
            .lock()
            .map(|mut guard| guard.drain(..).collect())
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
        let drained = log.drain();
        assert_eq!(drained.len(), MAX_FAULT_REPORTS);
        assert!(log.snapshot().is_empty());
    }
}
