//! Opt-in, bounded request-phase tracing for benchmark attribution.
//!
//! The disabled path is one branch on `ReplyTable::request_trace` at each
//! phase boundary. Only selected requests read a clock or append an event.
//! These timestamps mark phase boundaries; they are not OS scheduling traces
//! and do not identify runqueue wait or wakeup latency by themselves.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use serde::Serialize;

use crate::{Reservation, ResourceAccount, Resources};

pub(crate) const EVENT_CAPACITY: usize = 24;
pub(crate) const MAX_TARGETS: usize = 64;

pub(crate) const PHASE_ADMISSION: u8 = 1;
pub(crate) const PHASE_SEND_RETURN: u8 = 2;
pub(crate) const PHASE_MAILBOX_PUBLISH: u8 = 3;
pub(crate) const PHASE_READY_NOOP: u8 = 4;
pub(crate) const PHASE_READY_ENQUEUE: u8 = 5;
pub(crate) const PHASE_WORKER_CLAIM: u8 = 6;
pub(crate) const PHASE_ENVELOPE_POP: u8 = 7;
pub(crate) const PHASE_SLICE_BEGIN: u8 = 8;
pub(crate) const PHASE_SLICE_END: u8 = 9;
pub(crate) const PHASE_REPLY_PUBLISH: u8 = 10;
pub(crate) const PHASE_OBSERVED: u8 = 11;

/// Selects external ingress requests by a positive message argument.
///
/// With targets, only those labels are recorded. Otherwise a positive
/// `sample_stride` selects labels divisible by that stride. A zero stride with
/// no targets selects nothing. Enable tracing after setup traffic completes.
#[derive(Clone, Copy, Debug)]
pub struct RequestTraceConfig {
    pub label_argument: usize,
    pub sample_stride: u64,
    pub max_requests: usize,
    target_count: usize,
    targets: [u64; MAX_TARGETS],
}

impl Default for RequestTraceConfig {
    fn default() -> Self {
        Self {
            label_argument: 0,
            sample_stride: 0,
            max_requests: 64,
            target_count: 0,
            targets: [0; MAX_TARGETS],
        }
    }
}

impl RequestTraceConfig {
    pub fn with_targets(mut self, targets: &[u64]) -> Result<Self, String> {
        if targets.len() > MAX_TARGETS {
            return Err("at most 64 request trace targets are supported".into());
        }
        if targets.contains(&0) {
            return Err("request trace labels must be positive".into());
        }
        self.target_count = targets.len();
        self.targets[..targets.len()].copy_from_slice(targets);
        Ok(self)
    }

    pub fn targets(&self) -> &[u64] {
        &self.targets[..self.target_count]
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct RequestTraceEventSnapshot {
    pub phase: &'static str,
    pub at_ns: u64,
    pub tid: u64,
    pub worker: Option<u32>,
    pub detail: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestTraceRequestSnapshot {
    pub trace_id: u32,
    pub label: u64,
    pub slot: u32,
    pub generation: u32,
    pub events_dropped: bool,
    pub events: Vec<RequestTraceEventSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestTraceSnapshot {
    pub version: u32,
    pub clock: &'static str,
    pub label_argument: usize,
    pub sample_stride: u64,
    pub targets: Vec<u64>,
    pub event_capacity_per_request: usize,
    pub requests_truncated: bool,
    pub requests: Vec<RequestTraceRequestSnapshot>,
}

#[repr(align(64))]
struct TraceRequest {
    key: AtomicU64,
    label: AtomicU64,
    count: AtomicU32,
    events: [TraceEvent; EVENT_CAPACITY],
}

struct TraceEvent {
    at_ns: AtomicU64,
    tid: AtomicU64,
    phase_worker: AtomicU64,
    detail: AtomicU64,
}

pub(crate) struct RequestTrace {
    config: RequestTraceConfig,
    enabled: AtomicBool,
    requests: Box<[TraceRequest]>,
    /// Reply-slot index -> trace id + 1. The request key validates generation
    /// before every event, so a lagging publisher cannot contaminate a reused
    /// reply slot or a newly selected request.
    slot_trace: Box<[AtomicU32]>,
    next_request: AtomicU32,
    requests_truncated: AtomicBool,
    _charge: Reservation,
}

impl RequestTrace {
    pub(crate) fn new(
        account: &ResourceAccount,
        request_capacity: usize,
        config: RequestTraceConfig,
    ) -> Result<Arc<Self>, String> {
        if config.label_argument > 16 || !(1..=64).contains(&config.max_requests) {
            return Err("request trace config exceeds diagnostic bounds".into());
        }
        let bytes = (std::mem::size_of::<Self>()
            + config.max_requests * std::mem::size_of::<TraceRequest>()
            + request_capacity * std::mem::size_of::<AtomicU32>()) as u64;
        let charge = account.reserve(Resources {
            bytes,
            ..Resources::default()
        })?;
        let mut requests = Vec::new();
        requests
            .try_reserve_exact(config.max_requests)
            .map_err(|_| "request trace storage allocation failed")?;
        requests.resize_with(config.max_requests, || TraceRequest {
            key: AtomicU64::new(0),
            label: AtomicU64::new(0),
            count: AtomicU32::new(0),
            events: std::array::from_fn(|_| TraceEvent {
                at_ns: AtomicU64::new(0),
                tid: AtomicU64::new(0),
                phase_worker: AtomicU64::new(0),
                detail: AtomicU64::new(0),
            }),
        });
        let mut slot_trace = Vec::new();
        slot_trace
            .try_reserve_exact(request_capacity)
            .map_err(|_| "request trace slot map allocation failed")?;
        slot_trace.resize_with(request_capacity, || AtomicU32::new(0));
        Ok(Arc::new(Self {
            config,
            enabled: AtomicBool::new(false),
            requests: requests.into_boxed_slice(),
            slot_trace: slot_trace.into_boxed_slice(),
            next_request: AtomicU32::new(0),
            requests_truncated: AtomicBool::new(false),
            _charge: charge,
        }))
    }

    pub(crate) fn enable(&self) {
        self.enabled.store(true, Ordering::Release);
    }

    pub(crate) fn label(&self, arguments: &[i64]) -> Option<u64> {
        let value = *arguments.get(self.config.label_argument)?;
        (value > 0).then_some(value as u64)
    }

    fn matches(&self, label: u64) -> bool {
        if self.config.target_count != 0 {
            return self.config.targets().contains(&label);
        }
        self.config.sample_stride > 0 && label % self.config.sample_stride == 0
    }

    pub(crate) fn select(&self, label: u64, slot: usize, generation: u32) {
        if !self.enabled.load(Ordering::Acquire) || !self.matches(label) {
            return;
        }
        let Some(slot_trace) = self.slot_trace.get(slot) else {
            return;
        };
        let Some(index) = increment_until(&self.next_request, u32::MAX) else {
            self.requests_truncated.store(true, Ordering::Relaxed);
            return;
        };
        if index as usize >= self.requests.len() {
            self.requests_truncated.store(true, Ordering::Relaxed);
            return;
        }
        let trace_id = index + 1;
        let request = &self.requests[index as usize];
        request.label.store(label, Ordering::Relaxed);
        request.count.store(0, Ordering::Relaxed);
        request
            .key
            .store(pack_key(slot, generation), Ordering::Release);
        slot_trace.store(trace_id, Ordering::Release);
        self.record(slot, generation, PHASE_ADMISSION, None, 0);
    }

    pub(crate) fn record(
        &self,
        slot: usize,
        generation: u32,
        phase: u8,
        worker: Option<usize>,
        detail: u64,
    ) {
        let Some(trace_id) = self
            .slot_trace
            .get(slot)
            .map(|id| id.load(Ordering::Acquire))
        else {
            return;
        };
        let Some(request) = trace_id
            .checked_sub(1)
            .and_then(|index| self.requests.get(index as usize))
        else {
            return;
        };
        if request.key.load(Ordering::Acquire) != pack_key(slot, generation) {
            return;
        }
        let Some(position) = increment_until(&request.count, (EVENT_CAPACITY + 1) as u32) else {
            return;
        };
        if position as usize >= EVENT_CAPACITY {
            return;
        }
        let at_ns = monotonic_ns();
        let tid = current_tid();
        let event = &request.events[position as usize];
        event.detail.store(detail, Ordering::Relaxed);
        let worker_bits = worker.map_or(u64::from(u32::MAX), |index| index as u64);
        event
            .phase_worker
            .store((u64::from(phase) << 32) | worker_bits, Ordering::Relaxed);
        event.tid.store(tid, Ordering::Relaxed);
        event.at_ns.store(at_ns, Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> RequestTraceSnapshot {
        let mut requests = Vec::new();
        for (index, request) in self.requests.iter().enumerate() {
            let key = request.key.load(Ordering::Acquire);
            if key == 0 {
                continue;
            }
            let count = request.count.load(Ordering::Acquire);
            let retained = (count as usize).min(EVENT_CAPACITY);
            let mut events = Vec::with_capacity(retained);
            for event in &request.events[..retained] {
                let at_ns = event.at_ns.load(Ordering::Acquire);
                if at_ns == 0 {
                    continue;
                }
                let phase_worker = event.phase_worker.load(Ordering::Acquire);
                let worker_bits = phase_worker as u32;
                events.push(RequestTraceEventSnapshot {
                    phase: phase_name((phase_worker >> 32) as u8),
                    at_ns,
                    tid: event.tid.load(Ordering::Relaxed),
                    worker: (worker_bits != u32::MAX).then_some(worker_bits),
                    detail: event.detail.load(Ordering::Relaxed),
                });
            }
            requests.push(RequestTraceRequestSnapshot {
                trace_id: index as u32 + 1,
                label: request.label.load(Ordering::Relaxed),
                slot: (key & 0xffff) as u32,
                generation: (key >> 32) as u32,
                events_dropped: count as usize > EVENT_CAPACITY,
                events,
            });
        }
        RequestTraceSnapshot {
            version: 1,
            clock: "Linux CLOCK_MONOTONIC; macOS for local diagnostics",
            label_argument: self.config.label_argument,
            sample_stride: self.config.sample_stride,
            targets: self.config.targets().to_vec(),
            event_capacity_per_request: EVENT_CAPACITY,
            requests_truncated: self.requests_truncated.load(Ordering::Relaxed),
            requests,
        }
    }
}

/// Atomically reserve a zero-based position while preventing counter wrap.
/// `ceiling` bounds the stored value; the returned previous value is the ticket.
fn increment_until(counter: &AtomicU32, ceiling: u32) -> Option<u32> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= ceiling {
            return None;
        }
        let next = (current + 1).min(ceiling);
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(current),
            Err(actual) => current = actual,
        }
    }
}

#[inline]
fn pack_key(slot: usize, generation: u32) -> u64 {
    (u64::from(generation) << 32) | slot as u64
}

fn phase_name(phase: u8) -> &'static str {
    match phase {
        PHASE_ADMISSION => "admission",
        PHASE_SEND_RETURN => "send_return",
        PHASE_MAILBOX_PUBLISH => "mailbox_publish",
        PHASE_READY_NOOP => "ready_noop",
        PHASE_READY_ENQUEUE => "ready_enqueue",
        PHASE_WORKER_CLAIM => "worker_claim",
        PHASE_ENVELOPE_POP => "envelope_pop",
        PHASE_SLICE_BEGIN => "slice_begin",
        PHASE_SLICE_END => "slice_end",
        PHASE_REPLY_PUBLISH => "reply_publish",
        PHASE_OBSERVED => "observed",
        _ => "unknown",
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn monotonic_ns() -> u64 {
    // SAFETY: `now` is writable and clock_gettime has no other preconditions.
    unsafe {
        let mut now = std::mem::zeroed::<libc::timespec>();
        if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) == 0 {
            return now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64;
        }
    }
    0
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn monotonic_ns() -> u64 {
    0
}

fn current_tid() -> u64 {
    thread_local! {
        static TID: u64 = read_tid();
    }
    TID.with(|tid| *tid)
}

#[cfg(target_os = "linux")]
fn read_tid() -> u64 {
    // SAFETY: gettid is always successful in a live thread.
    unsafe { libc::gettid() as u64 }
}

#[cfg(target_os = "macos")]
fn read_tid() -> u64 {
    let mut tid = 0u64;
    // SAFETY: the output pointer is valid and null thread means the current one.
    unsafe { libc::pthread_threadid_np(0, &mut tid) };
    tid
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_tid() -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> ResourceAccount {
        ResourceAccount::vm(Resources {
            bytes: 1 << 20,
            ..Resources::default()
        })
    }

    #[test]
    fn selection_is_opt_in_and_reused_slots_reject_stale_generations() {
        let account = account();
        let config = RequestTraceConfig::default().with_targets(&[7]).unwrap();
        let trace = RequestTrace::new(&account, 4, config).unwrap();
        trace.select(7, 0, 1);
        assert!(trace.snapshot().requests.is_empty());

        trace.enable();
        trace.select(8, 0, 1);
        assert!(trace.snapshot().requests.is_empty());
        trace.select(7, 0, 1);
        trace.select(7, 0, 2);
        // A lagging generation-1 publisher must not append to generation 2.
        trace.record(0, 1, PHASE_SLICE_BEGIN, Some(1), 0);

        let snapshot = trace.snapshot();
        assert_eq!(snapshot.requests.len(), 2);
        assert_eq!(snapshot.requests[0].generation, 1);
        assert_eq!(snapshot.requests[0].events.len(), 1);
        assert_eq!(snapshot.requests[1].generation, 2);
        assert_eq!(snapshot.requests[1].events.len(), 1);

        trace.record(0, 2, PHASE_SLICE_BEGIN, Some(1), 0);
        let snapshot = trace.snapshot();
        assert_eq!(snapshot.requests[1].events.len(), 2);
        assert_eq!(snapshot.requests[1].events[1].phase, "slice_begin");
        assert_eq!(snapshot.requests[1].events[1].worker, Some(1));
    }

    #[test]
    fn request_and_event_capacities_are_bounded_and_explicit() {
        let account = account();
        let config = RequestTraceConfig {
            sample_stride: 2,
            max_requests: 1,
            ..RequestTraceConfig::default()
        };
        let trace = RequestTrace::new(&account, 4, config).unwrap();
        trace.enable();
        trace.select(2, 0, 1);
        trace.select(4, 1, 1);
        for _ in 0..30 {
            trace.record(0, 1, PHASE_SLICE_BEGIN, None, 0);
        }
        let snapshot = trace.snapshot();
        assert!(snapshot.requests_truncated);
        assert_eq!(snapshot.requests.len(), 1);
        assert_eq!(snapshot.requests[0].events.len(), EVENT_CAPACITY);
        assert!(snapshot.requests[0].events_dropped);
    }
}
