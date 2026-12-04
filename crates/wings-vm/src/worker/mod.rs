mod effects;
mod runtime;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::host_values::HostMessage;
use crate::ingress::IngressReceiver;
use crate::ingress_requests::ReplyPublisher;
use crate::message_values::{BytePayload, ListPayload};
use crate::timer::DeadlineTimer;
use crate::{
    CancellationToken, ExecutionSnapshot, ExecutionStatus, HandlerId, HeapStats, IngressSender,
    MessageValue, PreemptionToken, Reservation, ResourceAccount, ResourceLevel, Resources,
    ScalarModule, ScalarTask, StackPool,
};

static NEXT_WORKER: AtomicU64 = AtomicU64::new(1);
const MAX_PROCESSES: usize = 256;
const MAX_MAILBOX: usize = 64;
const MAX_ARGUMENTS: usize = 64;
const MAX_TIMERS: usize = 256;
const MAX_MONITORS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pid {
    worker: u64,
    slot: u32,
    generation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId {
    worker: u64,
    slot: u32,
    generation: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestOutcome {
    Reply(i64),
    ReplyList(crate::IntListReply),
    ReplyBytes(crate::BytesReply),
    ReplyString(crate::StringReply),
    ReplyRecord(crate::RecordReply),
    TimedOut,
    Cancelled,
    Failed,
}

impl RequestOutcome {
    pub fn into_reply_value(
        self,
        reply_type: Option<wings_abi::ValueType>,
    ) -> Result<crate::ReplyValue, Self> {
        match (self, reply_type) {
            (Self::Reply(raw), Some(ty)) => {
                crate::ReplyValue::from_scalar(ty, raw).map_err(|_| Self::Failed)
            }
            (Self::ReplyList(v), Some(wings_abi::ValueType::ListRef)) => {
                Ok(crate::ReplyValue::IntList(v))
            }
            (Self::ReplyBytes(v), Some(wings_abi::ValueType::BytesRef)) => {
                Ok(crate::ReplyValue::Bytes(v))
            }
            (Self::ReplyString(v), Some(wings_abi::ValueType::StringRef)) => {
                Ok(crate::ReplyValue::String(v))
            }
            (Self::ReplyRecord(v), Some(wings_abi::ValueType::RecordRef(_))) => {
                Ok(crate::ReplyValue::Record(v))
            }
            (other, _) => Err(other),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerEvent {
    Idle,
    Suspended(Pid),
    Delivered(Pid),
    Exited { pid: Pid, reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerWait {
    Ready,
    Deadline,
    TimedOut,
}

struct IdleWait {
    parker: crate::WorkerParker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessPhase {
    Idle,
    Runnable,
    Suspended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessSnapshot<'module> {
    pub phase: ProcessPhase,
    pub queued: usize,
    pub mailbox_capacity: usize,
    pub active_handler: Option<&'module str>,
    pub state_type: wings_abi::ValueType,
    pub committed_state: Option<i64>,
    pub execution: Option<ExecutionSnapshot>,
    pub heap: Option<HeapStats>,
    pub resources: Resources,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitSnapshot {
    pub pid: Pid,
    pub execution: ExecutionSnapshot,
    pub state_type: wings_abi::ValueType,
    pub committed_state: Option<i64>,
    pub byte_state: Option<crate::ByteStateSnapshot>,
    pub queued: usize,
    pub resources_before_cleanup: Resources,
    handler: [u8; 256],
    handler_len: usize,
}

impl ExitSnapshot {
    pub fn handler(&self) -> &str {
        std::str::from_utf8(&self.handler[..self.handler_len]).expect("validated handler name")
    }
}

pub struct ScalarWorker {
    idle_wait: Option<IdleWait>,
    timer: Option<DeadlineTimer>,
    preemption: PreemptionToken,
    identity: u64,
    slots: Box<[ProcessSlot]>,
    requests: Box<[RequestSlot]>,
    timers: Option<Box<ScheduledTimer>>,
    timer_count: usize,
    monitors: Option<Box<MonitorEntry>>,
    monitor_count: usize,
    recent_exits: [(i64, i64); 32],
    recent_exit_cursor: usize,
    pool: StackPool,
    tenant: ResourceAccount,
    modules: Option<(Box<[ScalarModule]>, Reservation)>,
    cursor: usize,
    last_exit: Option<ExitSnapshot>,
    _charge: Reservation,
}

impl Drop for ScalarWorker {
    fn drop(&mut self) {
        while let Some(mut node) = self.timers.take() {
            self.timers = node.next.take();
        }
        while let Some(mut node) = self.monitors.take() {
            self.monitors = node.next.take();
        }
    }
}

struct ScheduledTimer {
    target: Pid,
    deadline: Instant,
    message: Message,
    _node_charge: Reservation,
    next: Option<Box<ScheduledTimer>>,
}

struct MonitorEntry {
    owner: Pid,
    target_capability: i64,
    handler: HandlerId,
    budget: u64,
    reason: Option<i64>,
    message_charge: Reservation,
    _node_charge: Reservation,
    next: Option<Box<MonitorEntry>>,
}

struct ProcessSlot {
    generation: u32,
    actor: Option<Actor>,
}

struct RequestSlot {
    generation: u32,
    pending: Option<PendingRequest>,
}

struct PendingRequest {
    target: Pid,
    deadline: Instant,
    outcome: Option<RequestOutcome>,
    completion: Option<Completion>,
    result_taken: bool,
    publisher: bool,
    _charge: Reservation,
}

struct Completion {
    owner: Pid,
    capability: i64,
    handler: HandlerId,
    budget: u64,
    charge: Reservation,
}

struct Actor {
    ingress: Option<IngressReceiver>,
    capability: i64,
    heap_records: Option<usize>,
    task: ScalarTask,
    active: Option<ActiveMessage>,
    mailbox: Mailbox,
    pool: StackPool,
    account: ResourceAccount,
    _charge: Reservation,
}

struct ActiveMessage {
    message: Message,
}

struct Message {
    handler: HandlerId,
    arguments: [i64; MAX_ARGUMENTS],
    count: usize,
    max_steps: u64,
    request: Option<RequestId>,
    system: bool,
    external: Option<ReplyPublisher>,
    lists: ListPayload,
    bytes: BytePayload,
    _charge: Reservation,
}

struct Mailbox {
    slots: Box<[Option<Message>]>,
    head: usize,
    count: usize,
}

impl ScalarWorker {
    pub fn new(tenant: &ResourceAccount, capacity: usize) -> Result<Self, String> {
        Self::with_request_capacity(tenant, capacity, capacity)
    }

    pub fn with_request_capacity(
        tenant: &ResourceAccount,
        capacity: usize,
        request_capacity: usize,
    ) -> Result<Self, String> {
        if tenant.level() != ResourceLevel::Tenant || !(1..=MAX_PROCESSES).contains(&capacity) {
            return Err("scalar worker requires a tenant and 1..=256 process slots".into());
        }
        if !(1..=MAX_PROCESSES).contains(&request_capacity) {
            return Err("scalar worker requires 1..=256 request slots".into());
        }
        let bytes = std::mem::size_of::<Self>()
            + capacity * std::mem::size_of::<ProcessSlot>()
            + request_capacity * std::mem::size_of::<RequestSlot>();
        let charge = tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let mut identity = NEXT_WORKER.load(Ordering::Relaxed);
        let identity = loop {
            let next = identity
                .checked_add(1)
                .ok_or("worker identities exhausted")?;
            match NEXT_WORKER.compare_exchange_weak(
                identity,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break identity,
                Err(current) => identity = current,
            }
        };
        let slots = storage(capacity, || ProcessSlot {
            generation: 1,
            actor: None,
        })?;
        let requests = storage(request_capacity, || RequestSlot {
            generation: 1,
            pending: None,
        })?;
        let pool = StackPool::new_accounted(tenant, capacity, 2.min(capacity))?;
        Ok(Self {
            idle_wait: None,
            timer: None,
            preemption: PreemptionToken::new_accounted(tenant)?,
            identity,
            slots,
            requests,
            timers: None,
            timer_count: 0,
            monitors: None,
            monitor_count: 0,
            recent_exits: [(0, 0); 32],
            recent_exit_cursor: 0,
            pool,
            tenant: tenant.clone(),
            modules: None,
            cursor: 0,
            last_exit: None,
            _charge: charge,
        })
    }

    pub fn register_modules(&mut self, modules: &[ScalarModule]) -> Result<(), String> {
        if modules.is_empty() || modules.len() > wings_artifact::MAX_BUNDLE_ACTORS {
            return Err("worker module registry requires 1..=32 modules".into());
        }
        let bytes = std::mem::size_of_val(modules);
        let charge = self.tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(modules.len())
            .map_err(|error| error.to_string())?;
        if owned.capacity() != modules.len() {
            return Err("allocator changed worker module registry capacity".into());
        }
        owned.extend_from_slice(modules);
        self.modules = Some((owned.into_boxed_slice(), charge));
        Ok(())
    }

    pub fn enable_timer(&mut self) -> Result<(), String> {
        if self.timer.is_some() {
            return Err("worker timer is already enabled".into());
        }
        self.timer = Some(DeadlineTimer::new(&self.tenant, &self.preemption)?);
        Ok(())
    }

    pub fn enable_wait(&mut self) -> Result<(), String> {
        if self.idle_wait.is_some() {
            return Err("worker wait is already enabled".into());
        }
        let parker = crate::WorkerParker::new_accounted(&self.tenant)?;
        self.idle_wait = Some(IdleWait { parker });
        Ok(())
    }

    pub fn wait(&mut self, max_wait: Duration) -> Result<WorkerWait, String> {
        let end = Instant::now()
            .checked_add(max_wait)
            .ok_or("worker wait deadline overflow")?;
        if self.idle_wait.is_none() {
            return Err("worker wait is not enabled".into());
        }
        let expired = self.expire_requests();
        let timers_fired = self.flush_timers();
        self.flush_monitors();
        self.flush_completions();
        if self.has_ready() {
            return Ok(WorkerWait::Ready);
        }
        if expired || timers_fired {
            return Ok(WorkerWait::Deadline);
        }
        let mut earliest_timer: Option<Instant> = None;
        let mut timer_ref = self.timers.as_deref();
        while let Some(node) = timer_ref {
            earliest_timer =
                Some(earliest_timer.map_or(node.deadline, |cur| cur.min(node.deadline)));
            timer_ref = node.next.as_deref();
        }
        let deadline = self
            .requests
            .iter()
            .filter_map(|slot| slot.pending.as_ref())
            .filter(|pending| pending.outcome.is_none())
            .map(|pending| pending.deadline)
            .chain(earliest_timer)
            .min()
            .map_or(end, |deadline| deadline.min(end));
        self.idle_wait
            .as_mut()
            .expect("enabled worker wait")
            .parker
            .wait(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| format!("worker wait failed: {error}"))?;
        let expired = self.expire_requests();
        let timers_fired = self.flush_timers();
        self.flush_monitors();
        self.flush_completions();
        Ok(if self.has_ready() {
            WorkerWait::Ready
        } else if expired || timers_fired {
            WorkerWait::Deadline
        } else {
            WorkerWait::TimedOut
        })
    }

    fn has_ready(&self) -> bool {
        self.slots
            .iter()
            .filter_map(|slot| slot.actor.as_ref())
            .any(|actor| {
                actor.active.is_some()
                    || actor.mailbox.count != 0
                    || actor
                        .ingress
                        .as_ref()
                        .is_some_and(IngressReceiver::has_pending)
            })
    }

    pub fn open_ingress(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        capacity: usize,
        max_steps: u64,
    ) -> Result<IngressSender, String> {
        if handler.schema().reply.is_some() {
            return Err("one-way ingress requires a one-way handler".into());
        }
        self.open_ingress_kind(pid, handler, capacity, max_steps)
    }

    pub fn open_request_ingress(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        capacity: usize,
        max_steps: u64,
    ) -> Result<IngressSender, String> {
        if handler.schema().reply.is_none() {
            return Err("request ingress requires a reply handler".into());
        }
        self.open_ingress_kind(pid, handler, capacity, max_steps)
    }

    fn open_ingress_kind(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        capacity: usize,
        max_steps: u64,
    ) -> Result<IngressSender, String> {
        let wait = self
            .idle_wait
            .as_ref()
            .ok_or("worker wait is not enabled")?;
        let actor = self.actor(pid)?;
        if actor.ingress.is_some() {
            return Err("actor ingress is already registered".into());
        }
        if !Arc::ptr_eq(&actor.task.module().inner, &handler.module.inner) {
            return Err("handler ID belongs to a different module".into());
        }
        let (receiver, sender) = IngressReceiver::new(
            &actor.account,
            handler.clone(),
            capacity,
            max_steps,
            std::mem::size_of::<Message>() as u64,
            wait.parker.notifier(),
        )?;
        self.actor_mut(pid)?.ingress = Some(receiver);
        Ok(sender)
    }

    pub fn tick_timed(
        &mut self,
        slice_steps: u64,
        duration: Duration,
    ) -> Result<WorkerEvent, String> {
        if slice_steps == 0 || duration.is_zero() {
            return Err("timed worker slice requires nonzero steps and duration".into());
        }
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or("worker deadline is out of range")?;
        self.timer
            .as_ref()
            .ok_or("worker timer is not enabled")?
            .arm(deadline)?;
        let result = self.tick(slice_steps);
        self.timer.as_ref().expect("enabled worker timer").disarm();
        result
    }

    pub fn spawn(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
    ) -> Result<Pid, String> {
        self.spawn_configured(module, limits, mailbox_capacity, None)
    }

    pub fn spawn_with_heap(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
        heap_records: usize,
    ) -> Result<Pid, String> {
        self.spawn_configured(module, limits, mailbox_capacity, Some(heap_records))
    }

    pub(crate) fn spawn_configured(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox_capacity: usize,
        heap_records: Option<usize>,
    ) -> Result<Pid, String> {
        module.validate_vm(&self.tenant)?;
        if !(1..=MAX_MAILBOX).contains(&mailbox_capacity) {
            return Err("mailbox requires 1..=64 messages".into());
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.actor.is_none() && slot.generation != 0)
            .ok_or("worker process table exhausted")?;
        let capability =
            wings_abi::encode_capability(self.identity, index as u32, self.slots[index].generation)
                .ok_or("process capabilities exhausted")?;
        let bytes = std::mem::size_of::<Actor>()
            + mailbox_capacity * std::mem::size_of::<Option<Message>>();
        let charge = self.tenant.reserve(Resources {
            bytes: bytes as u64,
            processes: 1,
            ..Resources::default()
        })?;
        let account = self.tenant.process_accounted(limits)?;
        let mut charge = charge;
        charge.transfer(&account)?;
        let mailbox = Mailbox {
            slots: storage(mailbox_capacity, || None)?,
            head: 0,
            count: 0,
        };
        let pool = self.pool.for_process(&account)?;
        let process = match heap_records {
            Some(capacity) => module.instantiate_with_heap(&pool, &account, capacity)?,
            None => module.instantiate_in_pool(&pool)?,
        };
        let mut task = ScalarTask::new(process);
        task.enable_effects();
        self.slots[index].actor = Some(Actor {
            ingress: None,
            capability,
            heap_records,
            task,
            active: None,
            mailbox,
            pool,
            account,
            _charge: charge,
        });
        Ok(self.pid(index))
    }

    pub fn send(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<(), String> {
        self.enqueue(pid, handler, arguments, max_steps, None)
    }

    pub fn request(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<RequestId, String> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline is out of range")?;
        let actor = self.actor(pid)?;
        let index = self
            .requests
            .iter()
            .position(|slot| slot.pending.is_none() && slot.generation != 0)
            .ok_or("request_table_full")?;
        let request = RequestId {
            worker: self.identity,
            slot: index as u32,
            generation: self.requests[index].generation,
        };
        let charge = actor.account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        self.enqueue(pid, handler, arguments, max_steps, Some(request))?;
        self.requests[index].pending = Some(PendingRequest {
            target: pid,
            deadline,
            outcome: None,
            completion: None,
            result_taken: false,
            publisher: true,
            _charge: charge,
        });
        Ok(request)
    }

    pub fn send_values(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Result<(), String> {
        let message = self.host_message(pid, handler, values, false)?;
        self.enqueue_payload(
            pid,
            handler,
            &message.arguments[..message.count],
            max_steps,
            None,
            &message.lists,
            message.bytes,
        )
    }

    pub fn request_values(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        timeout: Duration,
    ) -> Result<RequestId, String> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("request deadline is out of range")?;
        let message = self.host_message(pid, handler, values, true)?;
        let index = self
            .requests
            .iter()
            .position(|slot| slot.pending.is_none() && slot.generation != 0)
            .ok_or("request_table_full")?;
        let request = RequestId {
            worker: self.identity,
            slot: index as u32,
            generation: self.requests[index].generation,
        };
        let charge = self.actor(pid)?.account.reserve(Resources {
            requests: 1,
            ..Resources::default()
        })?;
        self.enqueue_payload(
            pid,
            handler,
            &message.arguments[..message.count],
            max_steps,
            Some(request),
            &message.lists,
            message.bytes,
        )?;
        self.requests[index].pending = Some(PendingRequest {
            target: pid,
            deadline,
            outcome: None,
            completion: None,
            result_taken: false,
            publisher: true,
            _charge: charge,
        });
        Ok(request)
    }

    fn host_message(
        &self,
        pid: Pid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        request: bool,
    ) -> Result<HostMessage, String> {
        let actor = self.actor(pid)?;
        if !Arc::ptr_eq(&actor.task.module().inner, &handler.module.inner)
            || handler.schema().is_completion()
            || handler.schema().reply.is_some() != request
        {
            return Err("host message module or handler mode mismatch".into());
        }
        if actor.mailbox.count == actor.mailbox.slots.len() {
            return Err("mailbox_full".into());
        }
        HostMessage::copy(handler, values, &actor.account)
    }

    pub fn take_reply(&mut self, request: RequestId) -> Result<Option<RequestOutcome>, String> {
        self.expire_requests();
        if self.pending(request)?.result_taken {
            return Err("stale or consumed request ID".into());
        }
        if self.pending(request)?.completion.is_some() {
            return Err("language request results require completion events".into());
        }
        let outcome = self.pending(request)?.outcome.clone();
        if outcome.is_some() {
            let slot = &mut self.requests[request.slot as usize];
            slot.pending
                .as_mut()
                .expect("validated request")
                .result_taken = true;
            retire_request(slot);
        }
        Ok(outcome)
    }

    pub fn cancel_request(&mut self, request: RequestId) -> Result<(), String> {
        self.expire_requests();
        if self.pending(request)?.result_taken {
            return Err("stale or consumed request ID".into());
        }
        if self.pending(request)?.completion.is_some() {
            return Err("language request cancellation requires its owner".into());
        }
        self.pending(request)?;
        self.select_request(request, RequestOutcome::Cancelled);
        Ok(())
    }

    fn enqueue(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
    ) -> Result<(), String> {
        self.enqueue_payload(
            pid,
            handler,
            arguments,
            max_steps,
            request,
            &ListPayload::default(),
            BytePayload::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_payload(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), String> {
        self.enqueue_payload_kind(
            pid, handler, arguments, max_steps, request, false, lists, bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_message_payload(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        require_mailbox_slot: bool,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<Message, String> {
        self.prepare_message_payload_checked(
            pid,
            handler,
            arguments,
            max_steps,
            request,
            allow_pid,
            require_mailbox_slot,
            lists,
            bytes,
        )
        .map_err(String::from)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_message_payload_checked(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        require_mailbox_slot: bool,
        lists: &ListPayload,
        mut bytes: BytePayload,
    ) -> Result<Message, crate::VmError> {
        let actor = self.actor_mut(pid).map_err(|_| crate::VmError::StalePid)?;
        if !std::sync::Arc::ptr_eq(&actor.task.module().inner, &handler.module.inner) {
            return Err(crate::VmError::Other(
                "handler ID belongs to a different module",
            ));
        }
        let schema = handler.schema();
        if schema.is_completion() {
            return Err(crate::VmError::Other(
                "completion events cannot be sent directly",
            ));
        }
        if schema.reply.is_some() != request.is_some() {
            return Err(crate::VmError::Other(
                "send requires a one-way handler; request requires a reply handler",
            ));
        }
        crate::message_values::validate_message_payload(
            &schema.parameters,
            arguments,
            false,
            allow_pid,
            lists,
            &bytes,
        )
        .map_err(|_| {
            crate::VmError::InvalidArguments("handler argument count or scalar type mismatch")
        })?;
        if require_mailbox_slot && actor.mailbox.count == actor.mailbox.slots.len() {
            return Err(crate::VmError::MailboxFull);
        }
        bytes.transfer_checked(&actor.account)?;
        let charge = actor.account.reserve_checked(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Message>() as u64,
            ..Resources::default()
        })?;
        let mut owned_arguments = [0; MAX_ARGUMENTS];
        owned_arguments[..arguments.len()].copy_from_slice(arguments);
        Ok(Message {
            handler: handler.clone(),
            arguments: owned_arguments,
            count: arguments.len(),
            max_steps,
            request,
            system: false,
            external: None,
            lists: lists.clone(),
            bytes,
            _charge: charge,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_payload_kind(
        &mut self,
        pid: Pid,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
        request: Option<RequestId>,
        allow_pid: bool,
        lists: &ListPayload,
        bytes: BytePayload,
    ) -> Result<(), String> {
        let message = self.prepare_message_payload(
            pid, handler, arguments, max_steps, request, allow_pid, true, lists, bytes,
        )?;
        let actor = self.actor_mut(pid)?;
        let tail = (actor.mailbox.head + actor.mailbox.count) % actor.mailbox.slots.len();
        actor.mailbox.slots[tail] = Some(message);
        actor.mailbox.count += 1;
        Ok(())
    }
}

fn retire_request(slot: &mut RequestSlot) {
    if slot
        .pending
        .as_ref()
        .is_some_and(|pending| pending.result_taken && !pending.publisher)
    {
        slot.pending.take();
        slot.generation = slot.generation.checked_add(1).unwrap_or(0);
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
        return Err("allocator changed requested fixed capacity".into());
    }
    values.resize_with(capacity, &mut initialize);
    Ok(values.into_boxed_slice())
}
