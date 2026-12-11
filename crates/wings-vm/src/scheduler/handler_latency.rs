//! Sampled execution time per actor handler.
//!
//! The execution-slice histogram says how long handlers run overall; this says
//! which handler is the slow one. It is fed only by the sampled slices (one in
//! 64 per worker), so a handler's `samples` are about 1/64 of its real calls
//! and `sum_ns / samples` is its mean over those samples.
//!
//! Each worker owns one table behind its own mutex. A worker takes its lock
//! about once per 64 messages and nothing else touches it except a metrics
//! read, so the lock is effectively uncontended.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

use crate::ScalarModule;

#[derive(Default)]
struct Stat {
    samples: u64,
    sum_ns: u64,
    max_ns: u64,
}

/// One row per (module allocation address, handler index), found by linear
/// search: a worker sees a handful of handlers, so this beats hashing, and the
/// module is kept in the row so names can be read back without a registry.
type Table = Vec<((usize, usize), ScalarModule, Stat)>;

pub(super) struct HandlerLatency {
    workers: Box<[Mutex<Table>]>,
}

/// Aggregated sampled timing for one handler of one actor type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HandlerLatencySnapshot {
    pub actor: String,
    pub handler: String,
    pub samples: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
}

impl HandlerLatency {
    pub(super) fn new(workers: usize) -> Self {
        Self {
            workers: (0..workers).map(|_| Mutex::new(Vec::new())).collect(),
        }
    }

    pub(super) fn record(
        &self,
        worker: usize,
        module: &ScalarModule,
        handler: usize,
        elapsed: Duration,
    ) {
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let key = (std::sync::Arc::as_ptr(&module.inner) as usize, handler);
        let mut table = self.workers[worker]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let row = match table.iter().position(|(existing, _, _)| *existing == key) {
            Some(index) => index,
            None => {
                table.push((key, module.clone(), Stat::default()));
                table.len() - 1
            }
        };
        let stat = &mut table[row].2;
        stat.samples += 1;
        stat.sum_ns = stat.sum_ns.saturating_add(nanos);
        stat.max_ns = stat.max_ns.max(nanos);
    }

    /// Sums every worker's table, one row per (actor, handler), sorted by name.
    pub(super) fn snapshot(&self) -> Vec<HandlerLatencySnapshot> {
        let mut merged: HashMap<(usize, usize), HandlerLatencySnapshot> = HashMap::new();
        for worker in &self.workers {
            let table = worker.lock().unwrap_or_else(|error| error.into_inner());
            for &((module_id, handler), ref module, ref stat) in table.iter() {
                let manifest = module.manifest();
                let row =
                    merged
                        .entry((module_id, handler))
                        .or_insert_with(|| HandlerLatencySnapshot {
                            actor: manifest.process.clone(),
                            handler: manifest
                                .handlers
                                .get(handler)
                                .map_or_else(|| format!("#{handler}"), |h| h.name.clone()),
                            samples: 0,
                            sum_ns: 0,
                            max_ns: 0,
                        });
                row.samples += stat.samples;
                row.sum_ns = row.sum_ns.saturating_add(stat.sum_ns);
                row.max_ns = row.max_ns.max(stat.max_ns);
            }
        }
        let mut rows: Vec<_> = merged.into_values().collect();
        // Two actor types can share a name; fold them together.
        rows.sort_by(|a, b| (&a.actor, &a.handler).cmp(&(&b.actor, &b.handler)));
        rows.dedup_by(|later, kept| {
            let same = later.actor == kept.actor && later.handler == kept.handler;
            if same {
                kept.samples += later.samples;
                kept.sum_ns = kept.sum_ns.saturating_add(later.sum_ns);
                kept.max_ns = kept.max_ns.max(later.max_ns);
            }
            same
        });
        rows
    }
}
