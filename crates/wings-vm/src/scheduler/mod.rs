mod effect_target;
mod handle;
mod handle_ops;
mod lazy_table;
mod requests;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::host_values::HostMessage;
use crate::ingress_requests::{ReplyPublisher, ReplyTable};
use crate::message_values::{BytePayload, ListPayload, MessageArguments};
use crate::{
    CancellationToken, DetachedProcess, ExecutionFault, ExecutionSnapshot, HandlerId,
    IngressRequest, MessageValue, Reservation, ResourceAccount, ResourceLevel, Resources,
    ScalarModule, StackPool,
};

mod cpu;
mod envelope;
mod handler_latency;
pub(crate) mod locks;
mod mailbox;
mod monitors;
mod queue_gauge;
mod ready;
mod run;
mod shared;
mod slices;
mod slot_pool;
mod spawn;
mod state;
mod supervisor;
mod timing_wheel;
use timing_wheel::{ScheduledTimer, TimerEntry};
mod yields;

pub use cpu::SchedulerWorkerCpu;
use envelope::*;
pub use handler_latency::HandlerLatencySnapshot;
pub use locks::{
    SchedulerContentionMetrics, SchedulerContentionStatistics, SchedulerLockMetrics,
    SchedulerLockStatistics,
};
use mailbox::*;
use monitors::{MonitorArena, MonitorEntry, NO_MONITOR, clear_monitors};
pub use slices::{SchedulerSliceOutcome, SchedulerSliceSample, SchedulerSliceStatistics};
pub use supervisor::{
    SchedulerChildId, SchedulerRestartStatus, SchedulerSupervisor, SchedulerSupervisorEvent,
    SchedulerTermination,
};
pub use yields::{SchedulerYieldSample, SchedulerYieldStatistics};
#[cfg(test)]
mod tests;

/// Per-actor-type configuration applied by language-level `spawn`.
///
/// Any `None` field falls back to the scheduler's bounded child defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActorSpawnPolicy {
    pub heap_records: Option<usize>,
    pub limits: Option<Resources>,
}

/// Default child byte ceiling when no per-actor policy overrides `limits`.
const CHILD_DEFAULT_BYTES: u64 = 4 << 20;
/// Default child request ceiling when no per-actor policy overrides `limits`.
const CHILD_DEFAULT_REQUESTS: u64 = 64;

const MAX_ACTORS: usize = wings_abi::MAX_ACTOR_SLOTS as usize;
/// Suspended tasks a worker can hold at once; each pins a coroutine stack
/// from the worker's `StackPool`, whose capacity is capped at this value.
const MAX_SUSPENDED_PER_WORKER: usize = crate::stack_pool::MAX_STACK_POOL_SLOTS;
const MAX_REQUESTS: usize = wings_abi::MAX_REQUEST_SLOTS as usize;
// Envelopes each claim prefetch drains from the shared ring into the owner
// stash, amortizing `head_atomic` stores across that many messages (the same
// trick BEAM uses when it moves a run of msgin items into the private queue).
const CLAIM_PREFETCH: usize = 8;
/// Default message quota for actors created by language `spawn` when no
/// policy sets `limits`: the parent's quota clamped to this, so a wide entry
/// quota (such as the `serve` gateway's) is not copied into every leaf actor.
const CHILD_DEFAULT_MESSAGES: u64 = 16;
/// Heap records given to a spawned child whose actor type needs a heap when
/// its parent has none to copy.
const CHILD_HEAP_RECORDS: usize = 64;
const THREAD_STACK: usize = 2 << 20;
static NEXT_SCHEDULER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
pub struct SchedulerConfig {
    pub workers: usize,
    pub capacity: usize,
    pub requests: usize,
    pub slice_steps: u64,
    pub quantum: Duration,
    pub yield_samples: usize,
    pub slice_samples: usize,
    pub lock_statistics: bool,
    pub lock_statistics_sample_stride: u64,
    /// Scheduler-wide ceiling for `send_after` timers; scales with the
    /// actor fleet a deployment supervises instead of staying hard-coded.
    pub max_timers: usize,
    /// Scheduler-wide ceiling for live `monitor` entries.
    pub max_monitors: usize,
    /// Opt-in diagnostic tracing for selected external requests. Disabled by
    /// default and never used by the normal benchmark measurement path.
    pub request_trace: Option<crate::RequestTraceConfig>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            workers: 2,
            capacity: 64,
            requests: 64,
            slice_steps: 64,
            quantum: Duration::from_millis(1),
            yield_samples: 0,
            slice_samples: 0,
            lock_statistics: false,
            lock_statistics_sample_stride: 1,
            max_timers: 1024,
            max_monitors: 1024,
            request_trace: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerPid {
    scheduler: u64,
    slot: u32,
    generation: u32,
}

#[cfg(test)]
impl SchedulerPid {
    pub(crate) fn slot_index(&self) -> usize {
        self.slot as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerSnapshot {
    pub owner: Option<usize>,
    pub last_worker: Option<usize>,
    pub migrations: u64,
    pub queued: usize,
    pub stopping: bool,
    pub execution: Option<ExecutionSnapshot>,
    pub committed_state: Option<i64>,
    pub resources: Resources,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulerExitReason {
    Managed(ExecutionFault),
    ExecutionControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerExitSnapshot {
    pub pid: SchedulerPid,
    pub worker: usize,
    pub reason: SchedulerExitReason,
    pub execution: Option<ExecutionSnapshot>,
    pub state_type: wings_abi::ValueType,
    pub committed_state: Option<i64>,
    pub byte_state: Option<crate::ByteStateSnapshot>,
    pub queued: usize,
    pub resources_before_cleanup: Resources,
    handler: [u8; 256],
    handler_len: usize,
}

impl SchedulerExitSnapshot {
    pub fn handler(&self) -> &str {
        std::str::from_utf8(&self.handler[..self.handler_len]).expect("validated handler name")
    }
}

pub struct Scheduler {
    handle: SchedulerHandle,
    threads: Vec<JoinHandle<()>>,
    _shared_timer: crate::timer::SharedDeadlineTimer,
    _threads_charge: Reservation,
}

#[derive(Clone)]
pub struct SchedulerHandle {
    shared: Arc<Shared>,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    slot_pool: Arc<slot_pool::SlotPool>,
    run_queues: Arc<ready::RunQueues>,
    timers: timing_wheel::TimerHub,
    requests: Arc<requests::RequestHub>,
    registered_modules: std::sync::RwLock<Option<Arc<[ScalarModule]>>>,
    actor_policies: std::sync::RwLock<Vec<(ScalarModule, ActorSpawnPolicy)>>,
    fast_slots: lazy_table::LazyTable<FastSlot>,
    tenant: ResourceAccount,
    replies: Arc<ReplyTable>,
    config: SchedulerConfig,
    identity: u64,
    observations: Box<[yields::WorkerObservation]>,
    slice_observations: Box<[slices::WorkerSliceObservation]>,
    lock_observations: Box<[locks::WorkerLockObservation]>,
    contention_observation: Option<Arc<locks::LockContentionObservation>>,
    fault_log: crate::telemetry::FaultLog,
    /// Backlog of every mailbox, summed in O(shards) for `metrics()`.
    queue_gauge: Arc<queue_gauge::QueueGauge>,
    /// Sampled execution-slice and schedule-delay histograms.
    latency: crate::latency::SchedulerLatency,
    /// Sampled execution time of each actor handler.
    handler_latency: handler_latency::HandlerLatency,
    host_capabilities: crate::HostCapabilityRegistry,
    async_driver: crate::async_driver::AsyncDriver,
    suspended_steal: Mutex<std::collections::VecDeque<run::Running>>,
    suspended_steal_count: AtomicUsize,
    _charge: Reservation,
}

pub(crate) struct State {
    closed: bool,
    published_signals: u32,
    last_exit: Option<SchedulerExitSnapshot>,
    modules: Option<(Arc<[ScalarModule]>, Reservation)>,
    slots: lazy_table::LazyTable<Slot>,
    slot_pool: Arc<slot_pool::SlotPool>,
    requests: Arc<requests::RequestHub>,
    monitors: MonitorArena,
    recent_exits: [(i64, i64); 32],
    recent_exit_cursor: usize,
    run_queues: Arc<ready::RunQueues>,
}

struct RetiredActor {
    actor: Actor,
    timers: Vec<TimerEntry>,
    monitors: Option<Box<MonitorEntry>>,
}

#[cfg(test)]
impl RetiredActor {
    fn into_actor(mut self) -> Actor {
        clear_timers(&mut self.timers);
        clear_monitors(&mut self.monitors);
        self.actor
    }
}

fn clear_timers(timers: &mut Vec<TimerEntry>) {
    timers.clear();
}

struct Slot {
    generation: u32,
    watchers_head: u32,
    owned_monitors_head: u32,
    creating: bool,
    actor: Option<Actor>,
}

/// Non-`Clone` wrapper around `ManuallyDrop<SharedMailbox>` so `actor.mailbox.clone()`
/// always derefs to `SharedMailbox::clone` (never cloning a `ManuallyDrop`) while
/// letting `Actor::drop` release the `SharedMailbox` before refunding actor quota.
struct ActorMailbox(std::mem::ManuallyDrop<SharedMailbox>);

impl ActorMailbox {
    #[inline]
    fn new(mailbox: SharedMailbox) -> Self {
        Self(std::mem::ManuallyDrop::new(mailbox))
    }
}

impl std::ops::Deref for ActorMailbox {
    type Target = SharedMailbox;

    #[inline]
    fn deref(&self) -> &SharedMailbox {
        &self.0
    }
}

struct Actor {
    mailbox: ActorMailbox,
    capability_grant: Option<Box<crate::CapabilityGrant>>,
    termination: Option<supervisor::ExitPublisher>,
    charge_bytes: u32,
    stopping: bool,
}

const _: () = assert!(std::mem::size_of::<Slot>() <= 64);

impl Actor {
    #[inline]
    fn module(&self) -> &ScalarModule {
        &self.mailbox.inner.module
    }

    #[inline]
    fn account(&self) -> &ResourceAccount {
        &self.mailbox.inner.account
    }

    #[inline]
    fn capability(&self) -> i64 {
        self.mailbox.inner.capability()
    }
}

impl Drop for Actor {
    fn drop(&mut self) {
        // Retire mailbox/heap, release grants, and drop the `SharedMailbox`
        // (releasing `exec`/`cancellation` reservations) BEFORE refunding the
        // actor's process charge and BEFORE `termination` drops to publish exit.
        self.mailbox.retire_clear();
        self.capability_grant = None;
        let account = self.mailbox.inner.account.clone();
        unsafe { std::mem::ManuallyDrop::drop(&mut self.mailbox.0) };
        account.refund_actor(u64::from(self.charge_bytes));
    }
}

impl Scheduler {
    pub fn new(tenant: &ResourceAccount, config: SchedulerConfig) -> Result<Self, String> {
        Self::new_with_stack_check(tenant, config, crate::native_stack::check_worker_current)
    }

    fn new_with_stack_check(
        tenant: &ResourceAccount,
        config: SchedulerConfig,
        stack_check: fn(usize) -> Result<(), &'static str>,
    ) -> Result<Self, String> {
        if tenant.level() != ResourceLevel::Tenant
            || !(1..=16).contains(&config.workers)
            || !(1..=MAX_ACTORS).contains(&config.capacity)
            || !(1..=MAX_REQUESTS).contains(&config.requests)
            || config.slice_steps == 0
            || config.quantum.is_zero()
            || config.quantum > Duration::from_secs(1)
            || config.yield_samples > 65536
            || config.slice_samples > 65536
            || config.max_timers == 0
            || config.max_monitors == 0
        {
            return Err(format!(
                "scheduler requires a tenant, 1..=16 workers, 1..={MAX_ACTORS} actor slots, 1..={MAX_REQUESTS} request slots, nonzero bounded slices, 0..=65536 yield/slice samples per worker and nonzero timer/monitor ceilings"
            ));
        }
        let bytes = std::mem::size_of::<Shared>()
            + std::mem::size_of::<slot_pool::SlotPool>()
            + slot_pool::SlotPool::accounting_bytes(config.capacity)
            + std::mem::size_of::<ready::RunQueues>()
            + lazy_table::LazyTable::<Slot>::directory_bytes(config.capacity)
            + lazy_table::LazyTable::<FastSlot>::directory_bytes(config.capacity)
            + requests::RequestHub::accounting_bytes(config.requests, config.workers)
            + config.workers * std::mem::size_of::<ready::WorkerRunQueue>()
            + if config.yield_samples == 0 {
                0
            } else {
                config.workers * std::mem::size_of::<yields::WorkerObservation>()
            }
            + if config.lock_statistics {
                config.workers * std::mem::size_of::<locks::WorkerLockObservation>()
                    + std::mem::size_of::<locks::LockContentionObservation>()
                    + 2 * std::mem::size_of::<usize>()
            } else {
                0
            }
            + if config.slice_samples == 0 {
                0
            } else {
                config.workers * std::mem::size_of::<slices::WorkerSliceObservation>()
            }
            + 256usize.max(crate::native_sync::shared_bytes(1, 1));
        let charge = tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let thread_bytes = config.workers
            * (THREAD_STACK
                + 65536
                + config.capacity.min(MAX_SUSPENDED_PER_WORKER)
                    * std::mem::size_of::<Option<run::Running>>());
        let threads_charge = tenant.reserve(Resources {
            bytes: thread_bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity(&NEXT_SCHEDULER)?;
        let contention_observation = config
            .lock_statistics
            .then(|| Arc::new(locks::LockContentionObservation::default()));
        let mut observations = Vec::new();
        if config.yield_samples != 0 {
            observations
                .try_reserve_exact(config.workers)
                .map_err(|error| error.to_string())?;
            if observations.capacity() != config.workers {
                return Err("allocator changed scheduler observer capacity".into());
            }
            for _ in 0..config.workers {
                observations.push(yields::WorkerObservation::new(
                    tenant,
                    config.yield_samples,
                )?);
            }
        }
        let mut slice_observations = Vec::new();
        if config.slice_samples != 0 {
            slice_observations
                .try_reserve_exact(config.workers)
                .map_err(|_| "scheduler slice observer allocation failed")?;
            if slice_observations.capacity() != config.workers {
                return Err("allocator changed scheduler slice observer capacity".into());
            }
            for _ in 0..config.workers {
                slice_observations.push(slices::WorkerSliceObservation::new(
                    tenant,
                    config.slice_samples,
                )?);
            }
        }
        let run_queues = ready::RunQueues::new(config.workers)?;
        let timers = timing_wheel::TimerHub::new(config.workers)?;
        let requests = requests::RequestHub::new(config.requests, config.workers)?;
        let slot_pool = Arc::new(slot_pool::SlotPool::new(tenant, config.capacity)?);
        let shared = Arc::new(Shared {
            state: crate::native_sync::mutex(State {
                closed: false,
                published_signals: 0,
                last_exit: None,
                modules: None,
                slots: lazy_table::LazyTable::new(tenant, config.capacity, || Slot {
                    generation: 1,
                    creating: false,
                    actor: None,
                    watchers_head: NO_MONITOR,
                    owned_monitors_head: NO_MONITOR,
                })?,
                slot_pool: slot_pool.clone(),
                requests: requests.clone(),
                monitors: MonitorArena::new(),
                recent_exits: [(0, 0); 32],
                recent_exit_cursor: 0,
                run_queues: run_queues.clone(),
            }),
            slot_pool,
            run_queues,
            timers,
            requests,
            registered_modules: std::sync::RwLock::new(None),
            actor_policies: std::sync::RwLock::new(Vec::new()),
            fast_slots: lazy_table::LazyTable::new(tenant, config.capacity, FastSlot::default)?,
            tenant: tenant.clone(),
            replies: ReplyTable::new_with_trace(tenant, config.requests, config.request_trace)?,
            config,
            identity,
            observations: observations.into_boxed_slice(),
            slice_observations: slice_observations.into_boxed_slice(),
            lock_observations: storage(
                if config.lock_statistics {
                    config.workers
                } else {
                    0
                },
                || {
                    let observer = locks::WorkerLockObservation::default();
                    observer.set_sample_stride(config.lock_statistics_sample_stride);
                    observer
                },
            )?,
            contention_observation,
            fault_log: crate::telemetry::FaultLog::default(),
            queue_gauge: queue_gauge::QueueGauge::new(),
            latency: crate::latency::SchedulerLatency::new(config.workers),
            handler_latency: handler_latency::HandlerLatency::new(config.workers),
            host_capabilities: crate::HostCapabilityRegistry::with_builtins(),
            async_driver: crate::async_driver::AsyncDriver::new(crate::AsyncDriverConfig::default()),
            suspended_steal: crate::native_sync::mutex(std::collections::VecDeque::new()),
            suspended_steal_count: AtomicUsize::new(0),
            _charge: charge,
        });
        let shared_timer = crate::timer::SharedDeadlineTimer::new(tenant, config.workers)?;
        let mut scheduler = Self {
            handle: SchedulerHandle { shared },
            threads: Vec::new(),
            _shared_timer: shared_timer,
            _threads_charge: threads_charge,
        };
        scheduler
            .threads
            .try_reserve_exact(config.workers)
            .map_err(|error| error.to_string())?;
        let (ready_sender, ready_receiver) = mpsc::sync_channel(config.workers);
        for index in 0..config.workers {
            let shared = scheduler.handle.shared.clone();
            let preemption = shared
                .observations
                .get(index)
                .map(|observer| observer.token.clone())
                .unwrap_or_default();
            let timer = scheduler._shared_timer.handle(index, preemption.clone());
            let ready = ready_sender.clone();
            let thread = std::thread::Builder::new()
                .name(format!("wings-worker-{index}"))
                .stack_size(THREAD_STACK)
                .spawn(move || run::worker(shared, index, preemption, timer, ready, stack_check))
                .map_err(|error| format!("scheduler thread startup: {error}"))?;
            scheduler.threads.push(thread);
        }
        drop(ready_sender);
        for _ in 0..config.workers {
            ready_receiver
                .recv()
                .map_err(|_| "scheduler worker failed during startup")??;
        }
        Ok(scheduler)
    }

    pub fn handle(&self) -> SchedulerHandle {
        self.handle.clone()
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.handle.shared.close();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let mut state = self
            .handle
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut index = 0;
        while index < state.slots.len() {
            if state.slots.get(index).is_none() {
                index = (index | (lazy_table::LAZY_SEGMENT_LEN - 1)) + 1;
                continue;
            }
            if let Some(fast) = self.handle.shared.fast_slots.get(index) {
                fast.clear(self.handle.shared.fast_slot_contention());
            }
            let mut actor = state.slots[index].actor.take();
            if let Some(actor_ref) = actor.as_ref() {
                actor_ref.mailbox.retire_clear();
            }
            if let Some(publisher) = actor.as_mut().and_then(|actor| actor.termination.as_mut()) {
                publisher.set(SchedulerTermination::Closed);
            }
            state.slots[index].creating = false;
            index += 1;
            if actor.is_none() {
                continue;
            }
            drop(state);
            drop(actor);
            state = self
                .handle
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
        }
        self.handle.shared.slot_pool.clear_all_live();
        let mut timers = self.handle.shared.timers.clear_all();
        let mut monitors = {
            let st = &mut *state;
            st.monitors.drain_all(&mut st.slots)
        };
        state.requests.clear_all();
        drop(state);
        clear_timers(&mut timers);
        clear_monitors(&mut monitors);
        *self
            .handle
            .shared
            .registered_modules
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.handle
            .shared
            .actor_policies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut state = self
            .handle
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.modules = None;
    }
}

pub(crate) use effect_target::EffectSendTarget;
use effect_target::{next_identity, storage};
