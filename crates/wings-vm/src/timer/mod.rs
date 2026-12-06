mod shared;

pub(crate) use shared::{SharedDeadlineTimer, SharedTimerHandle};

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{PreemptionToken, Reservation, ResourceAccount, Resources};

const TIMER_STACK_BYTES: usize = 256 * 1024;
const TIMER_CONTROL_BYTES: usize = 4096;
const DISARMED_NS: u64 = u64::MAX;
const ARMED_BIT: u64 = 1;
const FIRING_BIT: u64 = 2;
const DEADLINE_SHIFT: u32 = 2;
const PACKED_DEADLINE_MAX: u64 = u64::MAX >> DEADLINE_SHIFT;

struct State {
    startup: Option<Result<(), &'static str>>,
    stopped: bool,
}

fn offset_ns(base: Instant, target: Instant) -> u64 {
    u64::try_from(target.saturating_duration_since(base).as_nanos())
        .unwrap_or(DISARMED_NS - 1)
        .min(DISARMED_NS - 1)
}

fn pack_deadline(deadline_ns: u64) -> u64 {
    deadline_ns.min(PACKED_DEADLINE_MAX) << DEADLINE_SHIFT
}

fn packed_ns(word: u64) -> u64 {
    word >> DEADLINE_SHIFT
}
