use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::ops::Deref;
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
mod locks;
mod ready;
mod run;
mod slices;
mod state;
mod supervisor;
mod yields;
pub use cpu::SchedulerWorkerCpu;
pub use locks::{
    SchedulerContentionMetrics, SchedulerContentionStatistics, SchedulerLockMetrics,
    SchedulerLockStatistics,
};
pub use slices::{SchedulerSliceOutcome, SchedulerSliceSample, SchedulerSliceStatistics};
pub use supervisor::{
    SchedulerChildId, SchedulerRestartStatus, SchedulerSupervisor, SchedulerSupervisorEvent,
    SchedulerTermination,
};
pub use yields::{SchedulerYieldSample, SchedulerYieldStatistics};
#[cfg(test)]
mod tests;

const MAX_ACTORS: usize = 16384;
const MAX_REQUESTS: usize = 256;
const MAX_MAILBOX: usize = 256;
// Envelopes each claim prefetch drains from the shared ring into the owner
// stash, amortizing `head_atomic` stores across that many messages (the same
// trick BEAM uses when it moves a run of msgin items into the private queue).
const CLAIM_PREFETCH: usize = 8;
const MAX_TIMERS: usize = 1024;
const MAX_MONITORS: usize = 1024;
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
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerPid {
    scheduler: u64,
    slot: u32,
    generation: u32,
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
    _threads_charge: Reservation,
}

#[derive(Clone)]
pub struct SchedulerHandle {
    shared: Arc<Shared>,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    run_queues: Arc<ready::RunQueues>,
    fast_slots: Box<[FastSlot]>,
    tenant: ResourceAccount,
    replies: Arc<ReplyTable>,
    config: SchedulerConfig,
    identity: u64,
    observations: Box<[yields::WorkerObservation]>,
    slice_observations: Box<[slices::WorkerSliceObservation]>,
    lock_observations: Box<[locks::WorkerLockObservation]>,
    contention_observation: Option<Arc<locks::LockContentionObservation>>,
    fault_log: crate::telemetry::FaultLog,
    host_capabilities: crate::HostCapabilityRegistry,
    _charge: Reservation,
}

pub(crate) struct State {
    closed: bool,
    published_signals: u32,
    last_exit: Option<SchedulerExitSnapshot>,
    modules: Option<(Box<[ScalarModule]>, Reservation)>,
    slots: Box<[Slot]>,
    requests: state::RequestTable,
    /// Number of `requests` entries whose `completion` route is set; gates the
    /// completion-delivery scan in `maintain` so plain in-flight requests do
    /// not cost a bitmap sweep per lock acquisition.
    completions_pending: u32,
    timers: Option<Box<ScheduledTimer>>,
    timer_count: usize,
    monitors: Option<Box<MonitorEntry>>,
    pending_monitors: Option<Box<MonitorEntry>>,
    monitor_count: usize,
    recent_exits: [(i64, i64); 32],
    recent_exit_cursor: usize,
    run_queues: Arc<ready::RunQueues>,
    free: Option<usize>,
}

struct ScheduledTimer {
    target: SchedulerPid,
    deadline: Instant,
    envelope: Envelope,
    _node_charge: Reservation,
    next: Option<Box<ScheduledTimer>>,
}

struct MonitorEntry {
    owner: SchedulerPid,
    target_capability: i64,
    handler_index: usize,
    fast_eligible: bool,
    max_steps: u64,
    reason: Option<i64>,
    envelope_charge: crate::resources::EnvelopeCharge,
    _node_charge: Reservation,
    next: Option<Box<MonitorEntry>>,
}

struct RetiredActor {
    actor: Actor,
    timers: Option<Box<ScheduledTimer>>,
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

fn clear_timers(head: &mut Option<Box<ScheduledTimer>>) {
    while let Some(mut node) = head.take() {
        *head = node.next.take();
    }
}

fn clear_monitors(head: &mut Option<Box<MonitorEntry>>) {
    while let Some(mut node) = head.take() {
        *head = node.next.take();
    }
}

struct Slot {
    generation: u32,
    creating: bool,
    actor: Option<Actor>,
    free_next: Option<usize>,
}

struct Actor {
    module: ScalarModule,
    account: ResourceAccount,
    stopping: bool,
    capability: i64,
    capability_grant: crate::CapabilityGrant,
    heap_records: Option<usize>,
    mailbox: ActorMailbox,
    _charge: Reservation,
    termination: Option<supervisor::ExitPublisher>,
}

struct ActorMailbox(SharedMailbox);

impl Deref for ActorMailbox {
    type Target = SharedMailbox;
    fn deref(&self) -> &SharedMailbox {
        &self.0
    }
}

impl Drop for ActorMailbox {
    fn drop(&mut self) {
        self.0.retire_clear();
    }
}

const FAST_SLOT_WRITER: u32 = 1 << 31;

struct FastSlot {
    state: AtomicU32,
    generation: AtomicU32,
    entry: UnsafeCell<Option<SharedMailbox>>,
}

unsafe impl Send for FastSlot {}
unsafe impl Sync for FastSlot {}

impl Default for FastSlot {
    fn default() -> Self {
        Self {
            state: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            entry: UnsafeCell::new(None),
        }
    }
}

impl FastSlot {
    fn write_lock(
        &self,
        observation: Option<&locks::ContentionCounters>,
    ) -> FastSlotWriteGuard<'_> {
        if self
            .state
            .compare_exchange_weak(0, FAST_SLOT_WRITER, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return FastSlotWriteGuard(self);
        }
        let mut spins = 0u32;
        let mut failures = 0u64;
        let mut yields = 0u64;
        let contended_at = observation.map(|_| Instant::now());
        loop {
            let current = self.state.load(Ordering::Relaxed);
            if (current & FAST_SLOT_WRITER) == 0 {
                match self.state.compare_exchange_weak(
                    current,
                    current | FAST_SLOT_WRITER,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(_) => {
                        failures = failures.saturating_add(1);
                        continue;
                    }
                }
            }
            failures = failures.saturating_add(1);
            if spins < 16 {
                std::hint::spin_loop();
                spins += 1;
            } else {
                yields = yields.saturating_add(1);
                std::thread::yield_now();
            }
        }
        while (self.state.load(Ordering::Acquire) & !FAST_SLOT_WRITER) != 0 {
            if spins < 16 {
                std::hint::spin_loop();
                spins += 1;
            } else {
                yields = yields.saturating_add(1);
                std::thread::yield_now();
            }
        }
        if let (Some(counters), Some(started)) = (observation, contended_at) {
            counters.record_contended(failures.max(1), yields, started.elapsed());
        }
        FastSlotWriteGuard(self)
    }

    #[inline]
    fn read_lock(&self, observation: Option<&locks::ContentionCounters>) -> FastSlotReadGuard<'_> {
        let prev = self.state.fetch_add(1, Ordering::Acquire);
        if (prev & FAST_SLOT_WRITER) == 0 && prev < FAST_SLOT_WRITER - 1 {
            return FastSlotReadGuard(self);
        }
        self.state.fetch_sub(1, Ordering::Relaxed);
        self.read_lock_slow(observation)
    }

    #[cold]
    fn read_lock_slow(
        &self,
        observation: Option<&locks::ContentionCounters>,
    ) -> FastSlotReadGuard<'_> {
        let mut spins = 0u32;
        let mut failures = 1u64;
        let mut yields = 0u64;
        let contended_at = observation.map(|_| Instant::now());
        loop {
            while (self.state.load(Ordering::Relaxed) & FAST_SLOT_WRITER) != 0 {
                if spins < 16 {
                    std::hint::spin_loop();
                    spins += 1;
                } else {
                    yields = yields.saturating_add(1);
                    std::thread::yield_now();
                }
            }
            let current = self.state.load(Ordering::Relaxed);
            if (current & FAST_SLOT_WRITER) == 0 && current < FAST_SLOT_WRITER - 1 {
                if self
                    .state
                    .compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    break;
                }
                std::hint::spin_loop();
                continue;
            }
            failures = failures.saturating_add(1);
        }
        if let (Some(counters), Some(started)) = (observation, contended_at) {
            counters.record_contended(failures, yields, started.elapsed());
        }
        FastSlotReadGuard(self)
    }

    fn set(
        &self,
        generation: u32,
        mailbox: &SharedMailbox,
        observation: Option<&locks::ContentionCounters>,
    ) {
        let mut guard = self.write_lock(observation);
        *guard = Some(mailbox.clone());
        self.generation.store(generation, Ordering::Release);
    }

    fn clear(&self, observation: Option<&locks::ContentionCounters>) {
        let current = {
            let mut guard = self.write_lock(observation);
            self.generation.store(0, Ordering::Release);
            guard.take()
        };
        drop(current);
    }

    #[inline]
    fn with_mailbox<R>(
        &self,
        generation: u32,
        observation: Option<&locks::ContentionCounters>,
        f: impl FnOnce(&SharedMailbox) -> R,
    ) -> Option<R> {
        if self.generation.load(Ordering::Acquire) != generation {
            return None;
        }
        let guard = self.read_lock(observation);
        if self.generation.load(Ordering::Relaxed) != generation {
            return None;
        }
        let mailbox = guard.as_ref()?;
        if mailbox.is_retired() {
            return None;
        }
        Some(f(mailbox))
    }
}

struct FastSlotReadGuard<'slot>(&'slot FastSlot);

impl std::ops::Deref for FastSlotReadGuard<'_> {
    type Target = Option<SharedMailbox>;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.entry.get() }
    }
}

impl Drop for FastSlotReadGuard<'_> {
    fn drop(&mut self) {
        self.0.state.fetch_sub(1, Ordering::Release);
    }
}

struct FastSlotWriteGuard<'slot>(&'slot FastSlot);

impl std::ops::Deref for FastSlotWriteGuard<'_> {
    type Target = Option<SharedMailbox>;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.0.entry.get() }
    }
}

impl std::ops::DerefMut for FastSlotWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.0.entry.get() }
    }
}

impl Drop for FastSlotWriteGuard<'_> {
    fn drop(&mut self) {
        self.0.state.store(0, Ordering::Release);
    }
}

pub(super) struct ActorExecState {
    pub(super) image: Option<DetachedProcess>,
    pub(super) owner: Option<usize>,
    pub(super) last_worker: Option<usize>,
    pub(super) migrations: u64,
    pub(super) execution: Option<ExecutionSnapshot>,
    pub(super) committed_state: Option<i64>,
    pub(super) queued: bool,
    pub(super) retired: bool,
}

pub(super) struct ActorExecGuard<'mailbox> {
    inner: &'mailbox SharedMailboxInner,
}

impl std::ops::Deref for ActorExecGuard<'_> {
    type Target = ActorExecState;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.inner.exec.get() }
    }
}

impl std::ops::DerefMut for ActorExecGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.inner.exec.get() }
    }
}

impl Drop for ActorExecGuard<'_> {
    fn drop(&mut self) {
        self.inner.exec_locked.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub(crate) struct SharedMailbox {
    inner: Arc<SharedMailboxInner>,
}

#[repr(align(64))]
pub(super) struct CachePadded<T>(pub(super) T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

struct SharedMailboxInner {
    pid: SchedulerPid,
    capability: i64,
    module: ScalarModule,
    account: ResourceAccount,
    cancellation: CancellationToken,
    capacity: usize,
    // MPSC bounded ring: producers reserve a position with a `tail` CAS and
    // publish through the per-slot sequence; the owning worker is the only
    // consumer, so `head` lives in a plain cell mirrored by `head_atomic` for
    // capacity/emptiness readers. A slot holding position `p` reads `seq ==
    // p` when free and `seq == p + 1` once its envelope is visible.
    // `tail` sits on its own cache line so producer CAS traffic does not false-
    // share with the consumer's `head`/`stash`/`claimed` fields.
    slots: Box<[SeqSlot]>,
    // Daniel Lemire FastMod reciprocal: `ceil(2^64 / slots.len())` so hot-path
    // ring indexing compiles to two multiplies instead of a 64-bit hardware div.
    slot_recip: u64,
    tail: CachePadded<AtomicUsize>,
    head: UnsafeCell<usize>,
    head_atomic: AtomicUsize,
    // Owner-side stash for `restore` and prefetch: rolled-back messages are
    // the next head without occupying ring slots, and `pop_for_claim` drains
    // a small run of published envelopes into the same deque so later claims
    // pop local memory instead of touching the shared `head_atomic` line per
    // message. Only the owner writes; `stash_count` publishes the length for
    // capacity/emptiness readers.
    stash: UnsafeCell<VecDeque<Envelope>>,
    stash_count: AtomicUsize,
    // Messages popped into a claim whose handler has not started yet. Counted
    // toward occupancy so a claim → rollback cycle cannot widen admission
    // beyond `capacity` (the legacy `in_flight` reservation's role).
    claimed: AtomicUsize,
    // Separate the producer/scheduler control flags from the consumer's
    // `head`/`stash`/`claimed` cache line so ring pops do not invalidate
    // producers polling `active_or_queued` or `last_worker_hint`.
    active_or_queued: CachePadded<AtomicBool>,
    stopping: AtomicBool,
    retired: AtomicBool,
    last_worker_hint: AtomicUsize,
    live_execution_locked: AtomicBool,
    live_execution: UnsafeCell<Option<ExecutionSnapshot>>,
    exec_locked: AtomicBool,
    exec: UnsafeCell<ActorExecState>,
    contention_observation: Option<Arc<locks::LockContentionObservation>>,
}

unsafe impl Send for SharedMailboxInner {}
unsafe impl Sync for SharedMailboxInner {}

impl SharedMailboxInner {
    #[inline(always)]
    fn slot_index(&self, pos: usize) -> usize {
        let n = self.slots.len();
        if pos <= u32::MAX as usize && n <= u32::MAX as usize {
            let lowbits = self.slot_recip.wrapping_mul(pos as u64);
            ((u128::from(lowbits) * u128::from(n as u64)) >> 64) as usize
        } else {
            pos % n
        }
    }
}

struct SeqSlot {
    seq: AtomicUsize,
    data: UnsafeCell<std::mem::MaybeUninit<Envelope>>,
}

unsafe impl Send for SeqSlot {}
unsafe impl Sync for SeqSlot {}

impl Drop for SharedMailboxInner {
    /// `MaybeUninit` slots never run destructors, so any envelope left
    /// published-but-unpopped (retired mailbox dropped without a prior
    /// `retire_clear`, e.g. a teardown path that only removed the actor)
    /// would leak its reservation. Dropping the inner value means no
    /// concurrent access remains, so drain what is left here.
    fn drop(&mut self) {
        let mut stash = std::mem::take(self.stash.get_mut());
        stash.clear();
        let head = *self.head.get_mut();
        let tail = *self.tail.get_mut();
        let mut pending = None;
        for pos in head..tail {
            let slot = &self.slots[self.slot_index(pos)];
            if slot.seq.load(Ordering::Relaxed) == pos + 1 {
                let message = unsafe { (*slot.data.get()).assume_init_read() };
                pending = Some(message);
            }
            if let Some(message) = pending.take() {
                drop(message);
            }
        }
    }
}

pub(crate) struct EnvelopePayload {
    pub(crate) lists: Option<ListPayload>,
    pub(crate) bytes: Option<BytePayload>,
}

pub(crate) struct Envelope {
    handler: u16,
    fast_eligible: bool,
    arguments: MessageArguments,
    max_steps: u64,
    // List/byte payloads stay boxed behind `None` for scalar messages so the
    // envelope copies at claim, restore, and batch-pop time stay small.
    payload: Option<Box<EnvelopePayload>>,
    reply: Reply,
    _charge: crate::resources::EnvelopeCharge,
}

impl Envelope {
    #[inline]
    pub(crate) fn handler_index(&self) -> usize {
        usize::from(self.handler)
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn lists(&self) -> &ListPayload {
        self.payload
            .as_deref()
            .and_then(|p| p.lists.as_ref())
            .unwrap_or(ListPayload::empty_ref())
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn bytes(&self) -> &BytePayload {
        self.payload
            .as_deref()
            .and_then(|p| p.bytes.as_ref())
            .unwrap_or(BytePayload::empty_ref())
    }
}

fn box_envelope_payload(lists: ListPayload, bytes: BytePayload) -> Option<Box<EnvelopePayload>> {
    let has_lists = lists.mask != 0 || !lists.is_empty();
    let has_bytes = !bytes.is_trivially_empty();
    if !has_lists && !has_bytes {
        return None;
    }
    Some(Box::new(EnvelopePayload {
        lists: has_lists.then_some(lists),
        bytes: has_bytes.then_some(bytes),
    }))
}

fn envelope_fast_eligible(handler: &HandlerId, lists: &ListPayload, bytes: &BytePayload) -> bool {
    crate::execution::WorkerFibers::can_run_fast(handler, lists, bytes)
}

enum Reply {
    None,
    External(ReplyPublisher),
    Language(RequestKey),
}

#[derive(Clone, Copy)]
struct RequestKey {
    slot: usize,
    generation: u64,
}

struct RequestSlot {
    generation: u64,
    pending: Option<Pending>,
}

struct Pending {
    owner: SchedulerPid,
    target: SchedulerPid,
    capability: i64,
    deadline: Instant,
    outcome: Option<crate::RequestOutcome>,
    publisher: bool,
    completion: Option<Completion>,
    _charge: Reservation,
}

struct Completion {
    handler: HandlerId,
    max_steps: u64,
    charge: Reservation,
}

impl Scheduler {
    pub fn new(tenant: &ResourceAccount, config: SchedulerConfig) -> Result<Self, String> {
        Self::new_with_stack_check(tenant, config, crate::native_stack::check_current)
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
        {
            return Err("scheduler requires a tenant, 1..=16 workers, 1..=16384 actor slots, 1..=256 request slots, nonzero bounded slices and 0..=65536 yield/slice samples per worker".into());
        }
        let bytes = std::mem::size_of::<Shared>()
            + std::mem::size_of::<ready::RunQueues>()
            + config.capacity * (std::mem::size_of::<Slot>() + std::mem::size_of::<FastSlot>())
            + config.requests * std::mem::size_of::<RequestSlot>()
            + config.workers
                * (std::mem::size_of::<ready::WorkerRunQueue>()
                    + config.capacity * std::mem::size_of::<SharedMailbox>())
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
                + config.capacity * std::mem::size_of::<Option<run::Running>>());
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
        let mut next_slot = 0;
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
        let run_queues = ready::RunQueues::new(config.workers, config.capacity)?;
        let shared = Arc::new(Shared {
            state: crate::native_sync::mutex(State {
                closed: false,
                published_signals: 0,
                last_exit: None,
                modules: None,
                slots: storage(config.capacity, || {
                    next_slot += 1;
                    Slot {
                        generation: 1,
                        creating: false,
                        actor: None,
                        free_next: (next_slot < config.capacity).then_some(next_slot),
                    }
                })?,
                requests: state::RequestTable::new(storage(config.requests, || RequestSlot {
                    generation: 1,
                    pending: None,
                })?),
                completions_pending: 0,
                timers: None,
                timer_count: 0,
                monitors: None,
                pending_monitors: None,
                monitor_count: 0,
                recent_exits: [(0, 0); 32],
                recent_exit_cursor: 0,
                run_queues: run_queues.clone(),
                free: Some(0),
            }),
            run_queues,
            fast_slots: storage(config.capacity, FastSlot::default)?,
            tenant: tenant.clone(),
            replies: ReplyTable::new(tenant, config.requests)?,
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
                locks::WorkerLockObservation::default,
            )?,
            contention_observation,
            fault_log: crate::telemetry::FaultLog::default(),
            host_capabilities: crate::HostCapabilityRegistry::with_builtins(),
            _charge: charge,
        });
        let mut scheduler = Self {
            handle: SchedulerHandle { shared },
            threads: Vec::new(),
            _threads_charge: threads_charge,
        };
        scheduler
            .threads
            .try_reserve_exact(config.workers)
            .map_err(|error| error.to_string())?;
        let (ready_sender, ready_receiver) = mpsc::sync_channel(config.workers);
        for index in 0..config.workers {
            let shared = scheduler.handle.shared.clone();
            let ready = ready_sender.clone();
            let thread = std::thread::Builder::new()
                .name(format!("wings-worker-{index}"))
                .stack_size(THREAD_STACK)
                .spawn(move || run::worker(shared, index, ready, stack_check))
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
        for index in 0..state.slots.len() {
            self.handle.shared.fast_slots[index].clear(self.handle.shared.fast_slot_contention());
            let mut actor = state.slots[index].actor.take();
            if let Some(actor_ref) = actor.as_ref() {
                actor_ref.mailbox.retire_clear();
            }
            if let Some(publisher) = actor.as_mut().and_then(|actor| actor.termination.as_mut()) {
                publisher.set(SchedulerTermination::Closed);
            }
            state.slots[index].creating = false;
            drop(state);
            drop(actor);
            state = self
                .handle
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
        }
        let mut timers = state.timers.take();
        state.timer_count = 0;
        let mut monitors = state.monitors.take();
        let mut pending_monitors = state.pending_monitors.take();
        state.monitor_count = 0;
        state.requests.clear_all();
        state.completions_pending = 0;
        drop(state);
        clear_timers(&mut timers);
        clear_monitors(&mut monitors);
        clear_monitors(&mut pending_monitors);
        let mut state = self
            .handle
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.modules = None;
    }
}

impl SchedulerHandle {
    pub fn register_modules(&self, modules: &[ScalarModule]) -> Result<(), String> {
        if modules.is_empty() || modules.len() > wings_artifact::MAX_BUNDLE_ACTORS {
            return Err("scheduler module registry requires 1..=32 modules".into());
        }
        let bytes = std::mem::size_of_val(modules);
        let charge = self.shared.tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(modules.len())
            .map_err(|error| error.to_string())?;
        if owned.capacity() != modules.len() {
            return Err("allocator changed scheduler module registry capacity".into());
        }
        owned.extend_from_slice(modules);
        let mut state = self.shared.lock();
        if state.closed {
            return Err("scheduler is closed".into());
        }
        state.modules = Some((owned.into_boxed_slice(), charge));
        Ok(())
    }

    pub fn take_slice_sample(&self, worker: usize) -> Result<Option<SchedulerSliceSample>, String> {
        if worker >= self.shared.config.workers {
            return Err("scheduler worker index out of range".into());
        }
        Ok(self
            .shared
            .slice_observations
            .get(worker)
            .and_then(slices::WorkerSliceObservation::take))
    }

    pub fn slice_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerSliceStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err("scheduler worker index out of range".into());
        }
        Ok(self
            .shared
            .slice_observations
            .get(worker)
            .map(slices::WorkerSliceObservation::statistics))
    }

    pub fn lock_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerLockStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err("scheduler worker index out of range".into());
        }
        Ok(self
            .shared
            .lock_observations
            .get(worker)
            .map(locks::WorkerLockObservation::snapshot))
    }

    pub fn contention_statistics(&self) -> Option<SchedulerContentionStatistics> {
        self.shared
            .contention_observation
            .as_deref()
            .map(locks::LockContentionObservation::snapshot)
    }

    pub fn take_yield_sample(&self, worker: usize) -> Result<Option<SchedulerYieldSample>, String> {
        if worker >= self.shared.config.workers {
            return Err("scheduler worker index out of range".into());
        }
        Ok(self
            .shared
            .observations
            .get(worker)
            .and_then(yields::WorkerObservation::take))
    }

    pub fn yield_statistics(
        &self,
        worker: usize,
    ) -> Result<Option<SchedulerYieldStatistics>, String> {
        if worker >= self.shared.config.workers {
            return Err("scheduler worker index out of range".into());
        }
        Ok(self
            .shared
            .observations
            .get(worker)
            .map(yields::WorkerObservation::statistics))
    }

    pub fn spawn(
        &self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
    ) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, mailbox, None, None, None)
    }

    pub fn spawn_with_heap(
        &self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        records: usize,
    ) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, mailbox, Some(records), None, None)
    }

    pub fn spawn_with_heap_in_pool(
        &self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        records: usize,
        pool: &StackPool,
    ) -> Result<SchedulerPid, String> {
        self.spawn_with_options(module, limits, mailbox, Some(records), Some(pool), None)
    }

    fn spawn_with_options(
        &self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        heap_records: Option<usize>,
        pool: Option<&StackPool>,
        termination: Option<supervisor::ExitPublisher>,
    ) -> Result<SchedulerPid, String> {
        if !(1..=MAX_MAILBOX).contains(&mailbox) {
            return Err("scheduler mailbox requires 1..=256 slots".into());
        }
        module.validate_vm(&self.shared.tenant)?;
        let pid = {
            let mut state = self.shared.lock();
            state.open()?;
            let index = state.reserve_slot()?;
            state.pid(self.shared.identity, index)
        };
        let result = (|| {
            let account = self.shared.tenant.process_accounted(limits)?;
            let stash_cap = if mailbox > 1 {
                mailbox.min(CLAIM_PREFETCH)
            } else {
                1
            };
            let charge = account.reserve(Resources {
                processes: 1,
                bytes: (std::mem::size_of::<Actor>()
                    + std::mem::size_of::<SharedMailboxInner>()
                    + 2 * std::mem::size_of::<usize>()
                    + (mailbox + 1) * std::mem::size_of::<SeqSlot>()
                    + stash_cap * std::mem::size_of::<Envelope>()) as u64,
                ..Resources::default()
            })?;
            // One spare ring slot over the advertised capacity preserves the
            // headroom the owner stash gives a rolled-back message; each
            // slot's sequence starts at its index so position `p` is free
            // iff `seq == p`.
            let mut slots = storage(mailbox + 1, || SeqSlot {
                seq: AtomicUsize::new(usize::MAX),
                data: UnsafeCell::new(std::mem::MaybeUninit::uninit()),
            })?;
            for (index, slot) in slots.iter_mut().enumerate() {
                slot.seq = AtomicUsize::new(index);
            }
            let mut stash = VecDeque::new();
            stash
                .try_reserve_exact(stash_cap)
                .map_err(|_| "scheduler mailbox stash allocation failed")?;
            let temporary;
            let pool = if let Some(pool) = pool {
                pool
            } else {
                temporary = StackPool::new_accounted(&self.shared.tenant, 1, 0)?;
                &temporary
            };
            let bound = pool.for_process(&account)?;
            let process = if let Some(records) = heap_records {
                module.instantiate_with_heap(&bound, &account, records)?
            } else {
                module.instantiate_in_pool(&bound)?
            };
            let committed_state =
                (!module.manifest().state.is_reference()).then_some(process.state);
            let image = process.detach();
            let cancellation = CancellationToken::new_accounted(&account)?;
            let capability =
                wings_abi::encode_capability(self.shared.identity, pid.slot, pid.generation)
                    .ok_or("scheduler actor capabilities exhausted")?;
            let shared_mailbox = SharedMailbox::new(
                pid,
                capability,
                module.clone(),
                account.clone(),
                cancellation,
                image,
                committed_state,
                slots,
                stash,
                self.shared.contention_observation.clone(),
            );
            Ok::<_, String>(Actor {
                module: module.clone(),
                account,
                stopping: false,
                capability,
                capability_grant: crate::CapabilityGrant::default(),
                heap_records,
                mailbox: ActorMailbox(shared_mailbox),
                _charge: charge,
                termination,
            })
        })();
        let mut state = self.shared.lock();
        state.slots[pid.slot as usize].creating = false;
        match result {
            Ok(actor) if !state.closed => {
                self.shared.fast_slots[pid.slot as usize].set(
                    pid.generation,
                    &actor.mailbox,
                    self.shared.fast_slot_contention(),
                );
                state.slots[pid.slot as usize].actor = Some(actor);
                drop(state);
                Ok(pid)
            }
            Ok(actor) => {
                actor.mailbox.retire_clear();
                state.release_slot(pid.slot as usize);
                drop(state);
                drop(actor);
                Err("scheduler is closed".into())
            }
            Err(error) => {
                state.release_slot(pid.slot as usize);
                Err(error)
            }
        }
    }

    pub fn send(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), String> {
        if self.shared.run_queues.draining.load(Ordering::Acquire) {
            self.shared
                .run_queues
                .rejected_messages
                .fetch_add(1, Ordering::Relaxed);
            return Err("scheduler is draining".into());
        }
        if !self.shared.run_queues.closed.load(Ordering::Acquire)
            && self.shared.identity == pid.scheduler
        {
            let fast_outcome = self
                .shared
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(
                        pid.generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| {
                            if let Err(error) = validate_scalar_module(
                                &mailbox.inner.module,
                                false,
                                handler,
                                arguments,
                            ) {
                                return Some(Err(error));
                            }
                            let meta = handler.fast_meta();
                            if meta.reply.is_some() {
                                return Some(Err("send requires a one-way handler".into()));
                            }
                            if mailbox.occupancy_hint() >= mailbox.capacity() {
                                return None;
                            }
                            let charge = match mailbox.inner.account.reserve_envelope(
                                std::mem::size_of::<Envelope>() as u64
                                    + MessageArguments::overflow_bytes(arguments.len()),
                            ) {
                                Ok(charge) => charge,
                                Err(error) => return Some(Err(String::from(error))),
                            };
                            let message_arguments =
                                match MessageArguments::try_from_slice(arguments) {
                                    Ok(arguments) => arguments,
                                    Err(error) => return Some(Err(String::from(error))),
                                };
                            let message = Envelope {
                                handler: handler.index as u16,
                                fast_eligible: meta.fast_scalar(),
                                arguments: message_arguments,
                                max_steps,
                                payload: None,
                                reply: Reply::None,
                                _charge: charge,
                            };
                            match mailbox.try_push_fast(&self.shared.run_queues.closed, message) {
                                Ok(true) => Some(Ok(None)),
                                Ok(false) => Some(Ok(Some(mailbox.clone()))),
                                Err(FastPushError::MailboxFull) => Some(Err("mailbox_full".into())),
                                Err(FastPushError::ClosedOrStopped) => None,
                            }
                        },
                    )
                })
                .flatten();
            if let Some(result) = fast_outcome {
                let to_enqueue = result?;
                if let Some(mailbox) = to_enqueue {
                    self.shared.run_queues.enqueue_fast_pushed(mailbox);
                }
                return Ok(());
            }
        }
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        validate_scalar(actor, handler, arguments)?;
        if handler.fast_meta().reply.is_some() {
            return Err("send requires a one-way handler".into());
        }
        let message = envelope_precopied(actor, handler, arguments, max_steps, Reply::None)?;
        actor.mailbox.push(message)?;
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(())
    }

    pub fn request(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, String> {
        if self.shared.run_queues.draining.load(Ordering::Acquire) {
            self.shared
                .run_queues
                .rejected_messages
                .fetch_add(1, Ordering::Relaxed);
            return Err("scheduler is draining".into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline overflow")?;
        if !self.shared.run_queues.closed.load(Ordering::Acquire)
            && self.shared.identity == pid.scheduler
        {
            let fast_outcome = self
                .shared
                .fast_slots
                .get(pid.slot as usize)
                .and_then(|slot| {
                    slot.with_mailbox(
                        pid.generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| {
                            if let Err(error) = validate_scalar_module(
                                &mailbox.inner.module,
                                false,
                                handler,
                                arguments,
                            ) {
                                return Some(Err(error));
                            }
                            let meta = handler.fast_meta();
                            let Some(reply) = meta.reply.filter(|_| meta.has_supported_reply())
                            else {
                                return Some(Err(
                                    "request requires a scalar, Pid, IntList, Bytes, String or Record reply".into(),
                                ));
                            };
                            if mailbox.occupancy_hint() >= mailbox.capacity() {
                                return None;
                            }
                            let message_arguments =
                                match MessageArguments::try_from_slice(arguments) {
                                    Ok(arguments) => arguments,
                                    Err(error) => return Some(Err(String::from(error))),
                                };
                            let (charge, request_charge) = match mailbox
                                .inner
                                .account
                                .reserve_request_envelope(
                                    std::mem::size_of::<Envelope>() as u64
                                        + MessageArguments::overflow_bytes(arguments.len()),
                                ) {
                                Ok(charges) => charges,
                                Err(error) => return Some(Err(String::from(error))),
                            };
                            let (request, publisher) = match self.shared.replies.start_with_charge(
                                deadline,
                                &mailbox.inner.account,
                                reply,
                                request_charge,
                            ) {
                                Ok(pair) => pair,
                                Err(error) => return Some(Err(error)),
                            };
                            let message = Envelope {
                                handler: handler.index as u16,
                                fast_eligible: meta.fast_scalar(),
                                arguments: message_arguments,
                                max_steps,
                                payload: None,
                                reply: Reply::External(publisher),
                                _charge: charge,
                            };
                            match mailbox.try_push_fast(&self.shared.run_queues.closed, message) {
                                Ok(true) => Some(Ok((request, None))),
                                Ok(false) => Some(Ok((request, Some(mailbox.clone())))),
                                Err(FastPushError::MailboxFull) => {
                                    Some(Err("mailbox_full".into()))
                                }
                                Err(FastPushError::ClosedOrStopped) => None,
                            }
                        },
                    )
                })
                .flatten();
            if let Some(result) = fast_outcome {
                let (request, to_enqueue) = result?;
                if let Some(mailbox) = to_enqueue {
                    self.shared.run_queues.enqueue_fast_pushed(mailbox);
                }
                return Ok(request);
            }
        }
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        validate_scalar(actor, handler, arguments)?;
        let meta = handler.fast_meta();
        let Some(reply) = meta.reply.filter(|_| meta.has_supported_reply()) else {
            return Err(
                "request requires a scalar, Pid, IntList, Bytes, String or Record reply".into(),
            );
        };
        let mut message = envelope_precopied(actor, handler, arguments, max_steps, Reply::None)?;
        let (request, publisher) = self.shared.replies.start(deadline, &actor.account, reply)?;
        message.reply = Reply::External(publisher);
        actor.mailbox.push(message)?;
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(request)
    }

    pub fn stop(&self, pid: SchedulerPid) -> Result<(), String> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        actor.stopping = true;
        actor.mailbox.mark_stopping();
        actor.mailbox.inner.cancellation.cancel();
        self.shared.fast_slots[pid.slot as usize].clear(self.shared.fast_slot_contention());
        let unowned = {
            let mut exec = actor.mailbox.exec_lock();
            if exec.owner.is_none() {
                exec.retired = true;
                true
            } else {
                false
            }
        };
        let retired = if unowned {
            state.retire_with_reason(self.shared.identity, pid, 0)
        } else {
            None
        };
        if let Some(mut retired) = retired {
            retired.actor.mailbox.retire_clear();
            clear_timers(&mut retired.timers);
            clear_monitors(&mut retired.monitors);
            drop(retired.actor);
        }
        let wake = state
            .maintain(self.shared.identity)
            .combine(state.wake_all_parked());
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(())
    }

    pub fn send_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Result<(), String> {
        if self.shared.run_queues.draining.load(Ordering::Acquire) {
            self.shared
                .run_queues
                .rejected_messages
                .fetch_add(1, Ordering::Relaxed);
            return Err("scheduler is draining".into());
        }
        let message = self.host_message(pid, handler, values, false)?;
        self.publish_values(pid, handler, message, max_steps, None)?;
        Ok(())
    }

    pub fn request_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<IngressRequest, String> {
        if self.shared.run_queues.draining.load(Ordering::Acquire) {
            self.shared
                .run_queues
                .rejected_messages
                .fetch_add(1, Ordering::Relaxed);
            return Err("scheduler is draining".into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline overflow")?;
        let message = self.host_message(pid, handler, values, true)?;
        self.publish_values(pid, handler, message, max_steps, Some(deadline))?
            .ok_or_else(|| "host request result was not created".into())
    }

    fn host_message(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        request: bool,
    ) -> Result<HostMessage, String> {
        let account = {
            let state = self.shared.lock();
            state.open()?;
            let actor = state.actor(self.shared.identity, pid)?;
            if actor.stopping
                || !Arc::ptr_eq(&actor.module.inner, &handler.module.inner)
                || handler.schema().is_completion()
                || handler.schema().reply.is_some() != request
            {
                return Err("host message module, phase or handler mode mismatch".into());
            }
            HostMessage::validate(handler, values)?;
            if actor.mailbox.count() >= actor.mailbox.capacity() {
                return Err("mailbox_full".into());
            }
            actor.account.clone()
        };
        HostMessage::copy(handler, values, &account)
    }

    fn publish_values(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        message: HostMessage,
        max_steps: u64,
        deadline: Option<Instant>,
    ) -> Result<Option<IngressRequest>, String> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        let arguments = &message.arguments[..message.count];
        validate(
            actor,
            handler,
            arguments,
            false,
            &message.lists,
            &message.bytes,
        )?;
        let mut envelope = envelope(
            actor,
            handler,
            arguments,
            max_steps,
            message.lists,
            message.bytes,
            false,
            Reply::None,
        )?;
        let request = if let Some(deadline) = deadline {
            let reply_type = handler
                .schema()
                .reply
                .ok_or("request requires a reply handler")?;
            let (request, publisher) =
                self.shared
                    .replies
                    .start(deadline, &actor.account, reply_type)?;
            envelope.reply = Reply::External(publisher);
            Some(request)
        } else {
            None
        };
        actor.mailbox.push(envelope)?;
        let wake = state.enqueue(pid);
        self.shared.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.shared.run_queues.changed);
        Ok(request)
    }

    pub fn snapshot(&self, pid: SchedulerPid) -> Result<SchedulerSnapshot, String> {
        let state = self.shared.lock();
        state.open()?;
        let actor = state.actor(self.shared.identity, pid)?;
        let exec = actor.mailbox.exec_lock();
        let owner = exec.owner;
        let last_worker = exec.last_worker;
        let migrations = exec.migrations;
        let committed_state = exec.committed_state;
        let exec_snapshot = exec.execution;
        drop(exec);
        let execution = if owner.is_some() {
            actor.mailbox.live_execution().or(exec_snapshot)
        } else {
            exec_snapshot
        };
        Ok(SchedulerSnapshot {
            owner,
            last_worker,
            migrations,
            queued: actor.mailbox.count(),
            stopping: actor.stopping,
            execution,
            committed_state,
            resources: actor.account.used(),
        })
    }

    pub fn last_exit(&self) -> Option<SchedulerExitSnapshot> {
        self.shared.lock().last_exit
    }

    pub fn metrics(&self) -> crate::SchedulerMetrics {
        let (live_actors, queued_messages, closed) = {
            let state = self.shared.lock();
            let mut live = 0usize;
            let mut queued = 0usize;
            for slot in &state.slots {
                if let Some(actor) = &slot.actor {
                    live += 1;
                    queued = queued.saturating_add(actor.mailbox.count());
                }
            }
            (live, queued, state.closed)
        };
        let alloc = crate::global_allocator_stats();
        let rss = crate::sample_process_memory().map(|m| m.resident_bytes);
        crate::SchedulerMetrics {
            workers: self.shared.run_queues.worker_count(),
            draining: self.shared.run_queues.draining.load(Ordering::Acquire),
            closed: closed || self.shared.run_queues.closed.load(Ordering::Acquire),
            live_actors,
            active_actors: self.shared.run_queues.total_active(),
            queued_messages,
            completed_messages: self
                .shared
                .run_queues
                .completed_messages
                .load(Ordering::Relaxed),
            failed_messages: self
                .shared
                .run_queues
                .failed_messages
                .load(Ordering::Relaxed),
            rejected_messages: self
                .shared
                .run_queues
                .rejected_messages
                .load(Ordering::Relaxed),
            fault_reports_recorded: self.shared.fault_log.total(),
            allocator_requested_bytes: alloc.requested_bytes,
            allocator_usable_bytes: alloc.usable_bytes,
            allocator_slack_bytes: alloc.fragmentation_bytes,
            process_rss_bytes: rss,
        }
    }

    pub fn begin_drain(&self) {
        self.shared
            .run_queues
            .draining
            .store(true, Ordering::Release);
    }

    pub fn is_draining(&self) -> bool {
        self.shared.run_queues.draining.load(Ordering::Acquire)
    }

    pub fn drain(&self, timeout: Duration) -> crate::DrainReport {
        self.begin_drain();
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let snapshot = self.metrics();
            if snapshot.active_actors == 0 && snapshot.queued_messages == 0 {
                return crate::DrainReport {
                    drained: true,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    remaining_active: 0,
                    remaining_queued: 0,
                };
            }
            if deadline.is_none_or(|limit| Instant::now() >= limit) {
                return crate::DrainReport {
                    drained: false,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    remaining_active: snapshot.active_actors,
                    remaining_queued: snapshot.queued_messages,
                };
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn recent_faults(&self) -> Vec<crate::FaultReport> {
        self.shared.fault_log.snapshot()
    }

    pub fn drain_faults(&self) -> Vec<crate::FaultReport> {
        self.shared.fault_log.drain()
    }

    pub fn register_host_capability(&self, capability: Arc<dyn crate::HostCapability>) {
        self.shared.host_capabilities.register(capability);
    }

    pub fn grant_actor_capability(
        &self,
        pid: SchedulerPid,
        capability: &str,
    ) -> Result<(), String> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        actor.capability_grant = actor.capability_grant.clone().allow(capability);
        Ok(())
    }

    pub fn byte_state_snapshot(
        &self,
        pid: SchedulerPid,
    ) -> Result<Option<crate::ByteStateSnapshot>, String> {
        let state = self.shared.lock();
        state.open()?;
        let actor = state.actor(self.shared.identity, pid)?;
        let exec = actor.mailbox.exec_lock();
        if exec.owner.is_some() {
            return Err("byte state snapshot requires an idle actor".into());
        }
        Ok(exec
            .image
            .as_ref()
            .and_then(DetachedProcess::byte_state_snapshot))
    }
}

impl Shared {
    pub(super) fn execute_hostcall(
        &self,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
    ) -> Result<Box<[u8]>, u32> {
        let args = effect.arguments.as_slice();
        if args.len() != 2
            || effect.timeout_ms < 0
            || !effect.bytes.valid(args, 0b11)
            || effect.bytes.string_mask != 0b01
        {
            return Err(wings_abi::STATUS_INVALID_CONTROL);
        }
        let raw = effect.bytes.as_slice();
        let (cap_start, cap_len) = ListPayload::segment(args[0]);
        let (pay_start, pay_len) = ListPayload::segment(args[1]);
        let capability = std::str::from_utf8(&raw[cap_start..cap_start + cap_len])
            .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
        let payload = &raw[pay_start..pay_start + pay_len];
        let (account, grant) = {
            let state = self.lock();
            if state.closed {
                return Err(wings_abi::STATUS_CANCELLED);
            }
            let Ok(actor) = state.actor(self.identity, pid) else {
                return Err(wings_abi::STATUS_HOSTCALL_REJECTED);
            };
            if actor.stopping {
                return Err(wings_abi::STATUS_CANCELLED);
            }
            (actor.account.clone(), actor.capability_grant.clone())
        };
        let cancellation = crate::CancellationToken::default();
        let timeout = Duration::from_millis(effect.timeout_ms as u64);
        match self.host_capabilities.call(
            &grant,
            &account,
            &cancellation,
            timeout,
            capability,
            payload,
        ) {
            Ok(response) => Ok(response.as_slice().to_vec().into_boxed_slice()),
            Err(crate::HostcallError::Cancelled) => Err(wings_abi::STATUS_CANCELLED),
            Err(crate::HostcallError::ResourceExhausted(_)) => {
                Err(wings_abi::STATUS_HEAP_EXHAUSTED)
            }
            Err(_) => Err(wings_abi::STATUS_HOSTCALL_REJECTED),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn fast_slot_contention(&self) -> Option<&locks::ContentionCounters> {
        self.contention_observation
            .as_deref()
            .map(|observation| &observation.fast_slot)
    }

    pub(super) fn publish_signal(&self, state: &mut State) {
        let global = state.global_signal_needed();
        let prev = (state.published_signals & ready::WAKE_GLOBAL_BIT) != 0;
        if global != prev {
            if global {
                state.published_signals |= ready::WAKE_GLOBAL_BIT;
                self.run_queues
                    .ready_mask
                    .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
            } else {
                state.published_signals &= !ready::WAKE_GLOBAL_BIT;
                self.run_queues
                    .ready_mask
                    .fetch_and(!ready::WAKE_GLOBAL_BIT, Ordering::Release);
            }
        }
        self.run_queues
            .publish_next_timer(state.timers.as_ref().map(|head| head.deadline));
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        self.run_queues.closed.store(true, Ordering::Release);
        for index in 0..self.fast_slots.len() {
            self.fast_slots[index].clear(self.fast_slot_contention());
        }
        for actor in state.slots.iter().filter_map(|slot| slot.actor.as_ref()) {
            actor.mailbox.mark_stopping();
            actor.mailbox.inner.cancellation.cancel();
        }
        let wake = state.wake_all_parked();
        self.publish_signal(&mut state);
        drop(state);
        wake.fire(&self.run_queues.changed);
    }
}

/// Lock-free effect context for a claimed actor: `EFFECT_SELF_PID`,
/// `EFFECT_SEND_SELF`, and `EFFECT_SEND` resolve through the fast slot table
/// and the target mailbox's atomics instead of suspending to the global
/// `Mutex<State>` effect path. Every returned status is identical to what
/// `Shared::effect` would produce; requests for other effects return `None`
/// and suspend as before.
#[derive(Clone)]
pub(crate) struct EffectSendTarget {
    shared: Arc<Shared>,
    mailbox: SharedMailbox,
    capability: i64,
}

impl EffectSendTarget {
    pub(crate) fn new(shared: &Arc<Shared>, mailbox: &SharedMailbox, capability: i64) -> Self {
        Self {
            shared: shared.clone(),
            mailbox: mailbox.clone(),
            capability,
        }
    }

    /// Returns `Some(status)` when the effect completed inline, or `None` to
    /// fall back to the suspended scheduler path.
    pub(crate) unsafe fn try_effect(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> Option<u32> {
        let reject = || {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else {
                wings_abi::STATUS_SEND_REJECTED
            }
        };
        match request.operation {
            wings_abi::EFFECT_SELF_PID => {
                if request.count != 0
                    || request.list_mask != 0
                    || request.bytes_mask != 0
                    || request.string_mask != 0
                {
                    // Mirrors the slow path: a `self_pid` carrying arguments is
                    // not a send, so it reports the generic control status.
                    return Some(wings_abi::STATUS_INVALID_CONTROL);
                }
                if self.mailbox.is_retired()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(wings_abi::STATUS_CANCELLED);
                }
                if self.mailbox.is_stopping() {
                    return Some(wings_abi::STATUS_INVALID_CONTROL);
                }
                unsafe { output.write(self.capability) };
                Some(wings_abi::STATUS_OK)
            }
            wings_abi::EFFECT_SEND_SELF | wings_abi::EFFECT_SEND => {
                if self.mailbox.is_retired()
                    || self.mailbox.is_stopping()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(reject());
                }
                let mut deliver = |target: &SharedMailbox| -> (u32, Option<SharedMailbox>) {
                    let (arguments, lists, mut bytes) =
                        match unsafe { crate::execution::copy_effect_payload(context, request) } {
                            Ok(payload) => payload,
                            Err(status) => return (status, None),
                        };
                    let handler = match target
                        .inner
                        .module
                        .handler_by_index(request.handler as usize)
                    {
                        Ok(handler) => handler,
                        Err(_) => return (reject(), None),
                    };
                    let schema = handler.schema();
                    if handler.fast_meta().is_completion()
                        || schema.reply.is_some()
                        || crate::message_values::validate_message_payload(
                            &schema.parameters,
                            arguments.as_slice(),
                            false,
                            true,
                            &lists,
                            &bytes,
                        )
                        .is_err()
                        || target.is_stopping()
                        || target.is_retired()
                        || !Arc::ptr_eq(
                            &target.inner.module.inner,
                            &self.mailbox.inner.module.inner,
                        )
                        || target.occupancy_hint() >= target.capacity()
                    {
                        return (reject(), None);
                    }
                    if bytes.transfer_checked(&target.inner.account).is_err() {
                        return (reject(), None);
                    }
                    let charge = match target.inner.account.reserve_envelope(
                        std::mem::size_of::<Envelope>() as u64
                            + MessageArguments::overflow_bytes(arguments.as_slice().len())
                            + lists.overflow_bytes(),
                    ) {
                        Ok(charge) => charge,
                        Err(_) => return (reject(), None),
                    };
                    let fast_eligible = envelope_fast_eligible(&handler, &lists, &bytes);
                    let message = Envelope {
                        handler: handler.index as u16,
                        fast_eligible,
                        arguments,
                        max_steps: budget,
                        payload: box_envelope_payload(lists, bytes),
                        reply: Reply::None,
                        _charge: charge,
                    };
                    match target.try_push_fast(&self.shared.run_queues.closed, message) {
                        Ok(already_active) => {
                            let to_enqueue = (!already_active).then(|| target.clone());
                            unsafe { output.write(0) };
                            (wings_abi::STATUS_OK, to_enqueue)
                        }
                        Err(FastPushError::MailboxFull) => (reject(), None),
                        Err(FastPushError::ClosedOrStopped) => {
                            if self.shared.run_queues.closed.load(Ordering::Acquire) {
                                (wings_abi::STATUS_CANCELLED, None)
                            } else {
                                (reject(), None)
                            }
                        }
                    }
                };
                let (status, to_enqueue) = if request.operation == wings_abi::EFFECT_SEND_SELF {
                    deliver(&self.mailbox)
                } else {
                    let Some((slot, generation)) =
                        wings_abi::decode_capability(self.shared.identity, request.target)
                    else {
                        return Some(reject());
                    };
                    let Some(outcome) = self.shared.fast_slots.get(slot).and_then(|entry| {
                        entry.with_mailbox(generation, self.shared.fast_slot_contention(), deliver)
                    }) else {
                        return Some(reject());
                    };
                    outcome
                };
                if let Some(target) = to_enqueue {
                    self.shared.run_queues.enqueue_fast_pushed(target);
                }
                Some(status)
            }
            _ => None,
        }
    }
}

fn next_identity(counter: &AtomicU64) -> Result<u64, String> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= i64::MAX as u64 {
            return Err("scheduler identity exhausted".into());
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Ok(current),
            Err(value) => current = value,
        }
    }
}

fn storage<Value>(
    capacity: usize,
    mut initialize: impl FnMut() -> Value,
) -> Result<Box<[Value]>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|error| error.to_string())?;
    if values.capacity() != capacity {
        return Err("allocator changed scheduler fixed capacity".into());
    }
    values.resize_with(capacity, &mut initialize);
    Ok(values.into_boxed_slice())
}

enum FastPushError {
    MailboxFull,
    ClosedOrStopped,
}

impl SharedMailbox {
    #[allow(clippy::too_many_arguments)]
    fn new(
        pid: SchedulerPid,
        capability: i64,
        module: ScalarModule,
        account: ResourceAccount,
        cancellation: CancellationToken,
        image: DetachedProcess,
        committed_state: Option<i64>,
        slots: Box<[SeqSlot]>,
        stash: VecDeque<Envelope>,
        contention_observation: Option<Arc<locks::LockContentionObservation>>,
    ) -> Self {
        // `count()` derives as `tail - head + stash_len`. The ring physically
        // holds `slots.len()` envelopes and the stash a small prefetch/restore
        // run, so the worst case exceeds the advertised capacity only by the
        // stash bound — the same headroom the legacy `count + in_flight`
        // reservation reserved for a message between pop and handler start.
        let capacity = slots.len() - 1;
        let slot_recip = (u64::MAX / (slots.len() as u64)).wrapping_add(1);
        Self {
            inner: Arc::new(SharedMailboxInner {
                pid,
                capability,
                module,
                account,
                cancellation,
                capacity,
                slots,
                slot_recip,
                tail: CachePadded(AtomicUsize::new(0)),
                head: UnsafeCell::new(0),
                head_atomic: AtomicUsize::new(0),
                stash: UnsafeCell::new(stash),
                stash_count: AtomicUsize::new(0),
                claimed: AtomicUsize::new(0),
                active_or_queued: CachePadded(AtomicBool::new(false)),
                stopping: AtomicBool::new(false),
                retired: AtomicBool::new(false),
                last_worker_hint: AtomicUsize::new(usize::MAX),
                live_execution_locked: AtomicBool::new(false),
                live_execution: UnsafeCell::new(None),
                exec_locked: AtomicBool::new(false),
                exec: UnsafeCell::new(ActorExecState {
                    image: Some(image),
                    owner: None,
                    last_worker: None,
                    migrations: 0,
                    execution: None,
                    committed_state,
                    queued: false,
                    retired: false,
                }),
                contention_observation,
            }),
        }
    }

    #[inline]
    pub(super) fn exec_lock(&self) -> ActorExecGuard<'_> {
        locks::spin_lock(&self.inner.exec_locked, None);
        ActorExecGuard { inner: &self.inner }
    }

    pub(super) fn set_live_execution(&self, snapshot: Option<ExecutionSnapshot>) {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        unsafe {
            *self.inner.live_execution.get() = snapshot;
        }
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
    }

    pub(super) fn live_execution(&self) -> Option<ExecutionSnapshot> {
        locks::spin_lock(&self.inner.live_execution_locked, None);
        let snapshot = unsafe { *self.inner.live_execution.get() };
        self.inner
            .live_execution_locked
            .store(false, Ordering::Release);
        snapshot
    }

    pub(super) fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// Logical occupancy: published queue length, the owner stash, and
    /// popped-but-not-started claim messages. `tail` counts producer
    /// reservations, so this is conservative (never under-counts) while a
    /// producer is between its CAS and slot publish.
    pub(super) fn count(&self) -> usize {
        self.inner
            .tail
            .load(Ordering::Acquire)
            .saturating_sub(self.inner.head_atomic.load(Ordering::Acquire))
            + self.inner.stash_count.load(Ordering::Acquire)
            + self.inner.claimed.load(Ordering::Acquire)
    }

    pub(super) fn occupancy_hint(&self) -> usize {
        self.count()
    }

    pub(super) fn is_retired(&self) -> bool {
        self.inner.retired.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn is_active_or_queued(&self) -> bool {
        self.inner.active_or_queued.load(Ordering::Acquire)
    }

    #[inline]
    pub(super) fn last_worker_hint(&self) -> Option<usize> {
        let worker = self.inner.last_worker_hint.load(Ordering::Relaxed);
        (worker != usize::MAX).then_some(worker)
    }

    #[inline]
    pub(super) fn set_last_worker_hint(&self, worker: usize) {
        self.inner.last_worker_hint.store(worker, Ordering::Relaxed);
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }

    pub(super) fn mark_stopping(&self) {
        self.inner.stopping.store(true, Ordering::Release);
    }

    /// Drains every published envelope plus the owner stash. Callers
    /// (`finish_process` on the owner, `Scheduler::drop` after join, the
    /// `stop`/`retire` path with no owner) guarantee no consumer is active;
    /// producers may still be finishing a CAS, so the drain waits for any
    /// reserved-but-unpublished slot instead of losing it.
    pub(super) fn retire_clear(&self) {
        self.inner.retired.store(true, Ordering::Release);
        self.inner.stopping.store(true, Ordering::Relaxed);
        self.inner.active_or_queued.store(false, Ordering::Relaxed);
        let dropped_image = {
            let mut exec = self.exec_lock();
            exec.retired = true;
            exec.queued = false;
            exec.image.take()
        };
        drop(dropped_image);
        self.inner.stash_count.store(0, Ordering::Relaxed);
        unsafe {
            (*self.inner.stash.get()).clear();
        }
        let n = self.inner.slots.len();
        let head = unsafe { *self.inner.head.get() };
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut drained = Vec::new();
        let _ = drained.try_reserve_exact(tail - head);
        for pos in head..tail {
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            // A live producer that reserved `pos` publishes imminently; spin
            // until the envelope is visible rather than dropping it silently.
            while slot.seq.load(Ordering::Acquire) != pos + 1 {
                std::hint::spin_loop();
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Relaxed);
            drained.push(message);
        }
        unsafe {
            *self.inner.head.get() = tail;
        }
        self.inner.head_atomic.store(tail, Ordering::Release);
        drop(drained);
    }

    pub(super) fn set_active_or_queued(&self, active: bool) {
        self.inner.active_or_queued.store(active, Ordering::Release);
    }

    pub(super) fn mark_enqueued_if_nonempty(&self) -> bool {
        if !self.inner.stopping.load(Ordering::Acquire) && self.count() > 0 {
            self.inner.active_or_queued.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Owner-only: fast emptiness check using owner-private `head` and `stash`
    /// plus a single `tail` load, avoiding the 4-atomic `count()` path.
    #[inline]
    pub(super) fn owner_is_empty(&self) -> bool {
        let stash_empty = unsafe { (*self.inner.stash.get()).is_empty() };
        if !stash_empty {
            return false;
        }
        let head = unsafe { *self.inner.head.get() };
        self.inner.tail.load(Ordering::Acquire) == head
    }

    /// Owner-only Dekker handoff when releasing actor ownership: clears
    /// `active_or_queued` before re-checking `tail` with `SeqCst` so a racing
    /// `try_push_fast` cannot observe `active_or_queued == true` while this
    /// worker observes an empty mailbox and strands the new message.
    #[inline]
    pub(super) fn release_active_if_empty_owner(&self) -> bool {
        if self.inner.stopping.load(Ordering::Acquire) {
            self.inner.active_or_queued.store(false, Ordering::Release);
            return false;
        }
        if !self.owner_is_empty() {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        self.inner.active_or_queued.store(false, Ordering::SeqCst);
        let head = unsafe { *self.inner.head.get() };
        if self.inner.tail.load(Ordering::SeqCst) != head {
            self.inner.active_or_queued.store(true, Ordering::Release);
            return true;
        }
        false
    }

    pub(super) fn keep_active_if_nonempty(&self) -> bool {
        // `count()` includes producer reservations, so a mailbox that only
        // looks non-empty while a push is mid-publish stays active and the
        // producer's own enqueue keeps it scheduled.
        let keep = !self.inner.stopping.load(Ordering::Acquire) && self.count() > 0;
        self.inner.active_or_queued.store(keep, Ordering::Release);
        keep
    }

    /// Reserves a ring position for `message`; returns the claimed position or
    /// `None` when every slot is reserved or published.
    fn reserve_position(&self) -> Option<usize> {
        let observation = self
            .inner
            .contention_observation
            .as_deref()
            .map(|observation| &observation.mailbox);
        let mut pos = self.inner.tail.load(Ordering::Relaxed);
        let mut failures = 0u64;
        let mut contended_at = None;
        let result = loop {
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            let seq = slot.seq.load(Ordering::Acquire);
            if seq == pos {
                match self.inner.tail.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break Some(pos),
                    Err(actual) => {
                        failures = failures.saturating_add(1);
                        contended_at.get_or_insert_with(Instant::now);
                        pos = actual;
                        continue;
                    }
                }
            }
            if seq < pos {
                break None;
            }
            pos += 1;
        };
        if let Some((observation, contended_at)) = observation.zip(contended_at) {
            observation.record_contended(failures, 0, contended_at.elapsed());
        }
        result
    }

    /// Publishes an envelope into a previously reserved position.
    ///
    /// # Safety
    /// `pos` must come from a successful `reserve_position` on this mailbox.
    unsafe fn publish_position(&self, pos: usize, message: Envelope) {
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        unsafe {
            (*slot.data.get()).write(message);
        }
        slot.seq.store(pos + 1, Ordering::Release);
    }

    fn try_push_fast(&self, closed: &AtomicBool, message: Envelope) -> Result<bool, FastPushError> {
        if closed.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
            || self.is_retired()
        {
            return Err(FastPushError::ClosedOrStopped);
        }
        let Some(pos) = self.reserve_position() else {
            return Err(FastPushError::MailboxFull);
        };
        unsafe {
            self.publish_position(pos, message);
        }
        // Pair with `release_active_if_empty_owner`'s `SeqCst` store/load so a
        // push cannot observe `active_or_queued == true` while the finishing
        // owner observes the old `tail` and strands this envelope.
        std::sync::atomic::fence(Ordering::SeqCst);
        // Under sustained load the flag stays set; a plain load avoids an
        // RMW on this contended line for every hot push. The swap below still
        // publishes for the (rare) clear-and-set transition.
        if self.inner.active_or_queued.load(Ordering::Relaxed) {
            return Ok(true);
        }
        Ok(self.inner.active_or_queued.swap(true, Ordering::AcqRel))
    }

    pub(super) fn push(&self, message: Envelope) -> Result<(), String> {
        self.push_admitted(message)
            .map_or_else(|| Ok(()), |_| Err("mailbox_full".into()))
    }

    pub(super) fn push_checked(&self, message: Envelope) -> Result<(), crate::VmError> {
        self.push_admitted(message)
            .map_or_else(|| Ok(()), |_| Err(crate::VmError::MailboxFull))
    }

    /// Atomically admits and enqueues one envelope; returns it back when the
    /// mailbox has no free (unreserved) slot left.
    pub(super) fn push_admitted(&self, message: Envelope) -> Option<Envelope> {
        let pos = self.reserve_position()?;
        unsafe {
            self.publish_position(pos, message);
        }
        None
    }

    /// Owner-only: returns the next envelope. Restored and prefetched
    /// (stashed) messages come out first in original queue order; a producer
    /// that reserved but has not published yet is waited on briefly — the
    /// claim path only runs here once a completed push made the actor ready,
    /// so the wait is bounded by the publishing store itself. Ring pops
    /// opportunistically drain a short run into the stash so subsequent
    /// claims touch no shared line at all (BEAM's msgin → private-queue move).
    pub(super) fn pop_for_claim(&self) -> Envelope {
        self.inner.claimed.fetch_add(1, Ordering::Acquire);
        self.pop_owner_unchecked()
    }

    /// Owner-only: pops the next envelope and optionally prepares direct
    /// execution before popping. When `try_direct` returns `Some(direct)`,
    /// the caller guarantees immediate direct execution with no rollback path,
    /// bypassing the paired `claimed` fetch_add/fetch_sub RMWs.
    pub(super) fn pop_for_claim_direct<T>(
        &self,
        try_direct: impl FnOnce(&Envelope) -> Option<T>,
    ) -> (Envelope, Option<T>) {
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len > 0 {
            let stash = unsafe { &mut *self.inner.stash.get() };
            if let Some(front) = stash.front() {
                let direct = try_direct(front);
                if direct.is_none() {
                    self.inner.claimed.fetch_add(1, Ordering::Acquire);
                }
                self.inner
                    .stash_count
                    .store(stash_len - 1, Ordering::Relaxed);
                let message = stash.pop_front().expect("checked stashed message");
                return (message, direct);
            }
        }
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        let mut spins = 0u32;
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            std::hint::spin_loop();
            spins += 1;
            if spins > 256 {
                std::thread::yield_now();
                spins = 0;
            }
        }
        let front = unsafe { (*slot.data.get()).assume_init_ref() };
        let direct = try_direct(front);
        if direct.is_none() {
            self.inner.claimed.fetch_add(1, Ordering::Acquire);
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Relaxed);
        self.prefetch(pos + 1);
        (message, direct)
    }

    fn pop_owner_unchecked(&self) -> Envelope {
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len > 0 {
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            let stashed = unsafe { (*self.inner.stash.get()).pop_front() };
            if let Some(stashed) = stashed {
                return stashed;
            }
        }
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        let mut spins = 0u32;
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            std::hint::spin_loop();
            spins += 1;
            if spins > 256 {
                std::thread::yield_now();
                spins = 0;
            }
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Relaxed);
        self.prefetch(pos + 1);
        message
    }

    /// Owner-only: moves up to `CLAIM_PREFETCH` published envelopes starting
    /// at ring position `head` into the stash and advances `head_atomic` once.
    /// `stash_count` is stored before `head_atomic` so `count()` readers can
    /// only ever over-count during the move, never drop envelopes that still
    /// occupy admission capacity.
    fn prefetch(&self, head: usize) {
        if self.inner.capacity <= 1 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        let n = self.inner.slots.len();
        let tail = self.inner.tail.load(Ordering::Acquire);
        let mut moved = 0usize;
        let stash = unsafe { &mut *self.inner.stash.get() };
        let limit = self.inner.capacity.min(CLAIM_PREFETCH);
        for pos in head..head.saturating_add(limit).min(tail) {
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                break;
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Relaxed);
            stash.push_back(message);
            moved += 1;
        }
        if moved == 0 {
            unsafe {
                *self.inner.head.get() = head;
            }
            self.inner.head_atomic.store(head, Ordering::Release);
            return;
        }
        unsafe {
            *self.inner.head.get() = head + moved;
        }
        self.inner.stash_count.fetch_add(moved, Ordering::Relaxed);
        self.inner
            .head_atomic
            .store(head + moved, Ordering::Release);
    }

    #[cfg(test)]
    /// Test-only pop that also drops the admission claim, mirroring the
    /// accounting the claim path performs when its handler starts.
    pub(super) fn pop(&self) -> Envelope {
        let message = self.pop_for_claim();
        self.mark_started();
        message
    }

    /// Owner-only: the claimed message reached handler start (or is otherwise
    /// done being counted as in-flight), so it stops occupying admission
    /// capacity. Balanced by `restore`, which releases the claim back to the
    /// stash instead.
    pub(super) fn mark_started(&self) {
        self.inner.claimed.fetch_sub(1, Ordering::AcqRel);
    }

    /// Owner-only: metadata for the front envelope (stash first), or `None`
    /// when nothing is published at the head.
    fn front_message(&self) -> Option<&Envelope> {
        if self.inner.stash_count.load(Ordering::Acquire) > 0 {
            if let Some(stashed) = unsafe { (*self.inner.stash.get()).front() } {
                return Some(stashed);
            }
        }
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        if slot.seq.load(Ordering::Acquire) != pos + 1 {
            return None;
        }
        Some(unsafe { (*slot.data.get()).assume_init_ref() })
    }

    pub(super) fn front_is_fast(&self) -> bool {
        self.front_message()
            .is_some_and(|message| message.fast_eligible)
    }

    /// Owner-only batch pop: same rules as `pop_for_claim` plus the fast-path
    /// eligibility check and the `stopping` guard. When `stash_count >= threshold`,
    /// stays purely on the owner's local stash without touching producer-contended
    /// `tail`/`head_atomic`. When `is_direct(front)` is true, the caller guarantees
    /// immediate direct execution without any fallible setup, skipping the
    /// paired `claimed` fetch_add/fetch_sub RMWs.
    pub(super) fn try_pop_batch_fast_with(
        &self,
        threshold: usize,
        is_direct: impl FnOnce(&Envelope) -> bool,
    ) -> Option<(Envelope, bool)> {
        if self.inner.stopping.load(Ordering::Relaxed) {
            return None;
        }
        let stash_len = self.inner.stash_count.load(Ordering::Relaxed);
        if stash_len >= threshold {
            let stash = unsafe { &mut *self.inner.stash.get() };
            let front = stash.front()?;
            if !front.fast_eligible {
                return None;
            }
            let direct = is_direct(front);
            if !direct {
                self.inner.claimed.fetch_add(1, Ordering::Acquire);
            }
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            return stash.pop_front().map(|message| (message, direct));
        }
        if stash_len == 0 && threshold == 1 {
            let n = self.inner.slots.len();
            let pos = unsafe { *self.inner.head.get() };
            let slot = &self.inner.slots[self.inner.slot_index(pos)];
            if slot.seq.load(Ordering::Acquire) != pos + 1 {
                return None;
            }
            let front = unsafe { (*slot.data.get()).assume_init_ref() };
            if !front.fast_eligible {
                return None;
            }
            let direct = is_direct(front);
            if !direct {
                return Some((self.pop_for_claim(), false));
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            slot.seq.store(pos + n, Ordering::Release);
            self.prefetch(pos + 1);
            return Some((message, true));
        }
        if self.count() < threshold {
            return None;
        }
        let front = self.front_message()?;
        if !front.fast_eligible {
            return None;
        }
        let direct = is_direct(front);
        if !direct {
            return Some((self.pop_for_claim(), false));
        }
        if stash_len > 0 {
            self.inner
                .stash_count
                .store(stash_len - 1, Ordering::Relaxed);
            if let Some(stashed) = unsafe { (*self.inner.stash.get()).pop_front() } {
                return Some((stashed, true));
            }
        }
        let n = self.inner.slots.len();
        let pos = unsafe { *self.inner.head.get() };
        let slot = &self.inner.slots[self.inner.slot_index(pos)];
        let mut spins = 0u32;
        while slot.seq.load(Ordering::Acquire) != pos + 1 {
            std::hint::spin_loop();
            spins += 1;
            if spins > 256 {
                std::thread::yield_now();
                spins = 0;
            }
        }
        let message = unsafe { (*slot.data.get()).assume_init_read() };
        slot.seq.store(pos + n, Ordering::Relaxed);
        self.prefetch(pos + 1);
        Some((message, true))
    }

    /// Owner-only: reinserts a popped message at the head via the stash. The
    /// restored message lands ahead of any prefetched ones because it was
    /// popped before them in queue order.
    pub(super) fn restore(&self, message: Envelope) {
        unsafe {
            (*self.inner.stash.get()).push_front(message);
        }
        // The stash publishes before the claim releases so `count()` never
        // briefly under-counts the restored message.
        self.inner.stash_count.fetch_add(1, Ordering::Release);
        self.inner.claimed.fetch_sub(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(super) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let slot = &self.inner.slots[0];
        f(&unsafe { (*slot.data.get()).assume_init_ref() }.bytes().data)
    }
}

fn validate_scalar_module(
    module: &ScalarModule,
    stopping: bool,
    handler: &HandlerId,
    arguments: &[i64],
) -> Result<(), String> {
    if stopping || !Arc::ptr_eq(&module.inner, &handler.module.inner) {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    let meta = handler.fast_meta();
    if meta.is_completion() {
        return Err("scheduler handler identity, phase or arguments mismatch".into());
    }
    if meta.all_plain_int() && arguments.len() == usize::from(meta.param_count) {
        return Ok(());
    }
    crate::message_values::validate_scalar_arguments(&handler.schema().parameters, arguments)
        .map_err(|err| format!("scheduler {err}"))
}

fn validate_scalar(actor: &Actor, handler: &HandlerId, arguments: &[i64]) -> Result<(), String> {
    validate_scalar_module(&actor.module, actor.stopping, handler, arguments)
}

fn validate(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), String> {
    validate_checked(actor, handler, arguments, system, lists, bytes).map_err(|err| match err {
        crate::VmError::InvalidArguments(msg) => format!("scheduler {msg}"),
        other => String::from(other),
    })
}

fn validate_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    system: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), crate::VmError> {
    let schema = handler.schema();
    if actor.stopping
        || !Arc::ptr_eq(&actor.module.inner, &handler.module.inner)
        || schema.is_completion() != system
    {
        return Err(crate::VmError::Other(
            "scheduler handler identity, phase or arguments mismatch",
        ));
    }
    crate::message_values::validate_message_payload(
        &schema.parameters,
        arguments,
        system,
        true,
        lists,
        bytes,
    )
    .map_err(crate::VmError::InvalidArguments)
}

fn envelope_precopied(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    reply: Reply,
) -> Result<Envelope, String> {
    if actor.mailbox.count() >= actor.mailbox.capacity() {
        return Err(crate::VmError::MailboxFull.into());
    }
    let charge = actor.account.reserve_envelope(
        std::mem::size_of::<Envelope>() as u64 + MessageArguments::overflow_bytes(arguments.len()),
    )?;
    let arguments = MessageArguments::try_from_slice(arguments).map_err(String::from)?;
    let fast_eligible = handler.fast_meta().fast_scalar();
    Ok(Envelope {
        handler: handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        payload: None,
        reply,
        _charge: charge,
    })
}

#[allow(clippy::too_many_arguments)]
fn envelope(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    system: bool,
    reply: Reply,
) -> Result<Envelope, String> {
    envelope_checked(
        actor, handler, arguments, max_steps, lists, bytes, system, reply,
    )
    .map_err(String::from)
}

#[allow(clippy::too_many_arguments)]
fn envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    bytes: BytePayload,
    _system: bool,
    reply: Reply,
) -> Result<Envelope, crate::VmError> {
    if actor.mailbox.count() >= actor.mailbox.capacity() {
        return Err(crate::VmError::MailboxFull);
    }
    delayed_envelope_checked(actor, handler, arguments, max_steps, lists, bytes, reply)
}

fn delayed_envelope_checked(
    actor: &Actor,
    handler: &HandlerId,
    arguments: &[i64],
    max_steps: u64,
    lists: ListPayload,
    mut bytes: BytePayload,
    reply: Reply,
) -> Result<Envelope, crate::VmError> {
    bytes.transfer_checked(&actor.account)?;
    let charge = actor.account.reserve_envelope(
        std::mem::size_of::<Envelope>() as u64
            + MessageArguments::overflow_bytes(arguments.len())
            + lists.overflow_bytes(),
    )?;
    let arguments = MessageArguments::try_from_slice(arguments).map_err(crate::VmError::Other)?;
    let fast_eligible = envelope_fast_eligible(handler, &lists, &bytes);
    Ok(Envelope {
        handler: handler.index as u16,
        fast_eligible,
        arguments,
        max_steps,
        payload: box_envelope_payload(lists, bytes),
        reply,
        _charge: charge,
    })
}
