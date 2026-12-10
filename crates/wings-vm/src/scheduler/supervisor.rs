use super::*;
use crate::RestartPolicy;
use crate::supervision::RestartHistory;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerChildId(SchedulerPid, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum SchedulerTermination {
    Failed(SchedulerExitSnapshot),
    Stopped,
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SchedulerRestartStatus {
    Restarted(SchedulerPid),
    Disabled,
    IntensityExceeded,
    Failed(String),
    Stopped,
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SchedulerSupervisorEvent {
    pub child: SchedulerChildId,
    pub pid: SchedulerPid,
    pub termination: SchedulerTermination,
    pub restart: SchedulerRestartStatus,
}

struct ExitTicket {
    published: AtomicBool,
    outcome: Mutex<ExitState>,
    _charge: Reservation,
}

struct ExitState {
    published: bool,
    termination: SchedulerTermination,
}

pub(super) struct ExitPublisher {
    ticket: Arc<ExitTicket>,
    signal: Arc<AtomicBool>,
}

impl ExitPublisher {
    fn new(tenant: &ResourceAccount, signal: Arc<AtomicBool>) -> Result<Self, String> {
        let charge = tenant.reserve(Resources {
            bytes: (std::mem::size_of::<ExitTicket>()
                + 64usize.max(crate::native_sync::shared_bytes(1, 0))) as u64,
            ..Resources::default()
        })?;
        Ok(Self {
            ticket: Arc::new(ExitTicket {
                published: AtomicBool::new(false),
                outcome: crate::native_sync::mutex(ExitState {
                    published: false,
                    termination: SchedulerTermination::Stopped,
                }),
                _charge: charge,
            }),
            signal,
        })
    }

    pub(super) fn set(&mut self, outcome: SchedulerTermination) {
        self.ticket
            .outcome
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .termination = outcome;
    }
}

impl Drop for ExitPublisher {
    fn drop(&mut self) {
        let mut outcome = self
            .ticket
            .outcome
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(!outcome.published, "single termination publisher");
        outcome.published = true;
        drop(outcome);
        self.ticket.published.store(true, Ordering::Release);
        self.signal.store(true, Ordering::Release);
    }
}

pub struct SchedulerSupervisor {
    scheduler: Scheduler,
    children: Box<[ChildSlot]>,
    free: Option<usize>,
    cursor: usize,
    exit_signal: Arc<AtomicBool>,
    tenant: ResourceAccount,
    _charge: Reservation,
}

struct ChildSlot {
    child: Option<Child>,
    next: Option<usize>,
}

struct Child {
    identity: SchedulerChildId,
    pid: SchedulerPid,
    module: ScalarModule,
    limits: Resources,
    mailbox: usize,
    heap: Option<usize>,
    ticket: Arc<ExitTicket>,
    history: RestartHistory,
    _charge: Reservation,
}

impl SchedulerSupervisor {
    pub fn new(tenant: &ResourceAccount, config: SchedulerConfig) -> Result<Self, String> {
        if tenant.level() != ResourceLevel::Tenant || !(1..=MAX_ACTORS).contains(&config.capacity) {
            return Err(format!(
                "scheduler supervisor requires tenant and 1..={MAX_ACTORS} child slots"
            ));
        }
        let charge = tenant.reserve(Resources {
            bytes: (std::mem::size_of::<Self>()
                + config.capacity * std::mem::size_of::<ChildSlot>()) as u64,
            ..Resources::default()
        })?;
        let mut next_slot = 0;
        let children = storage(config.capacity, || {
            next_slot += 1;
            ChildSlot {
                child: None,
                next: (next_slot < config.capacity).then_some(next_slot),
            }
        })?;
        let scheduler = Scheduler::new(tenant, config)?;
        Ok(Self {
            scheduler,
            children,
            free: Some(0),
            cursor: 0,
            exit_signal: Arc::new(AtomicBool::new(false)),
            tenant: tenant.clone(),
            _charge: charge,
        })
    }

    pub fn handle(&self) -> SchedulerHandle {
        self.scheduler.handle()
    }

    pub fn spawn(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        policy: RestartPolicy,
    ) -> Result<SchedulerChildId, String> {
        self.spawn_configured(module, limits, mailbox, None, policy, None)
    }

    pub fn spawn_with_heap(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        records: usize,
        policy: RestartPolicy,
    ) -> Result<SchedulerChildId, String> {
        self.spawn_configured(module, limits, mailbox, Some(records), policy, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_heap_in_pool(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        records: usize,
        policy: RestartPolicy,
        pool: &StackPool,
    ) -> Result<SchedulerChildId, String> {
        self.spawn_configured(module, limits, mailbox, Some(records), policy, Some(pool))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_configured(
        &mut self,
        module: &ScalarModule,
        limits: Resources,
        mailbox: usize,
        heap: Option<usize>,
        policy: RestartPolicy,
        pool: Option<&StackPool>,
    ) -> Result<SchedulerChildId, String> {
        let index = self
            .free
            .ok_or(crate::VmError::SupervisorCapacityExhausted)?;
        let (capacity, _) = RestartHistory::capacity(policy)?;
        let charge = self.tenant.reserve(Resources {
            bytes: (capacity * std::mem::size_of::<Option<Instant>>()) as u64,
            ..Resources::default()
        })?;
        let history = RestartHistory::new(policy)?;
        let publisher = ExitPublisher::new(&self.tenant, Arc::clone(&self.exit_signal))?;
        let ticket = publisher.ticket.clone();
        let pid = self.scheduler.handle.spawn_with_options(
            module,
            limits,
            mailbox,
            heap,
            pool,
            Some(publisher),
        )?;
        let identity = SchedulerChildId(pid, index as u32);
        self.free = self.children[index].next.take();
        self.children[index].child = Some(Child {
            identity,
            pid,
            module: module.clone(),
            limits,
            mailbox,
            heap,
            ticket,
            history,
            _charge: charge,
        });
        Ok(identity)
    }

    pub fn current_pid(&self, child: SchedulerChildId) -> Result<SchedulerPid, String> {
        let index = self.child_index(child)?;
        let Some(entry) = self.children[index].child.as_ref() else {
            return Err(crate::VmError::StaleSupervisorChild.into());
        };
        Ok(entry.pid)
    }

    pub fn stop(&mut self, child: SchedulerChildId) -> Result<(), String> {
        let index = self.child_index(child)?;
        let Some(pid) = self.children[index].child.as_ref().map(|entry| entry.pid) else {
            return Err(crate::VmError::StaleSupervisorChild.into());
        };
        match self.scheduler.handle.stop(pid) {
            Ok(()) => {}
            Err(error) => {
                let Some(entry) = self.children[index].child.as_ref() else {
                    return Err(error);
                };
                if !entry
                    .ticket
                    .outcome
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .published
                {
                    return Err(error);
                }
            }
        }
        self.children[index].child.take();
        self.release_slot(index);
        Ok(())
    }

    fn child_index(&self, child: SchedulerChildId) -> Result<usize, String> {
        let index = child.1 as usize;
        self.children
            .get(index)
            .and_then(|slot| slot.child.as_ref())
            .filter(|entry| entry.identity == child)
            .map(|_| index)
            .ok_or_else(|| crate::VmError::StaleSupervisorChild.into())
    }

    fn release_slot(&mut self, index: usize) {
        assert!(self.children[index].child.is_none());
        self.children[index].next = self.free;
        self.free = Some(index);
    }

    pub fn poll(&mut self) -> Option<SchedulerSupervisorEvent> {
        if !self.exit_signal.swap(false, Ordering::AcqRel) {
            return None;
        }
        for _ in 0..self.children.len() {
            let index = self.cursor;
            self.cursor = (self.cursor + 1) % self.children.len();
            let Some(child) = self.children[index].child.as_ref() else {
                continue;
            };
            if !child.ticket.published.load(Ordering::Acquire) {
                continue;
            }
            let outcome = child
                .ticket
                .outcome
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !outcome.published {
                continue;
            }
            let termination = outcome.termination;
            drop(outcome);
            let Some(mut child) = self.children[index].child.take() else {
                continue;
            };
            let identity = child.identity;
            let pid = child.pid;
            let restart = match termination {
                SchedulerTermination::Stopped => SchedulerRestartStatus::Stopped,
                SchedulerTermination::Closed => SchedulerRestartStatus::Closed,
                SchedulerTermination::Failed(_) if !child.history.enabled() => {
                    SchedulerRestartStatus::Disabled
                }
                SchedulerTermination::Failed(_) if !child.history.admit(Instant::now()) => {
                    SchedulerRestartStatus::IntensityExceeded
                }
                SchedulerTermination::Failed(_) => {
                    let replacement =
                        ExitPublisher::new(&self.tenant, Arc::clone(&self.exit_signal)).and_then(
                            |publisher| {
                                let ticket = publisher.ticket.clone();
                                self.scheduler
                                    .handle
                                    .spawn_with_options(
                                        &child.module,
                                        child.limits,
                                        child.mailbox,
                                        child.heap,
                                        None,
                                        Some(publisher),
                                    )
                                    .map(|pid| (pid, ticket))
                            },
                        );
                    match replacement {
                        Ok((pid, ticket)) => {
                            child.pid = pid;
                            child.ticket = ticket;
                            child.history.record(Instant::now());
                            self.children[index].child = Some(child);
                            SchedulerRestartStatus::Restarted(pid)
                        }
                        Err(error) => SchedulerRestartStatus::Failed(error),
                    }
                }
            };
            if self.children[index].child.is_none() {
                self.release_slot(index);
            }
            // Re-arm so callers keep draining any additional exited children.
            self.exit_signal.store(true, Ordering::Release);
            return Some(SchedulerSupervisorEvent {
                child: identity,
                pid,
                termination,
                restart,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RequestOutcome;
    use wings_abi::ValueType;

    #[test]
    fn exit_ticket_checks_native_storage_and_retains_charge_until_last_owner() {
        let cost = (std::mem::size_of::<ExitTicket>()
            + 64usize.max(crate::native_sync::shared_bytes(1, 0))) as u64;
        for restricted in 0..2 {
            for remaining in [cost - 1, cost] {
                let limits = Resources {
                    bytes: cost,
                    ..Resources::default()
                };
                let restricted_limits = Resources {
                    bytes: remaining,
                    ..limits
                };
                let vm = ResourceAccount::vm(if restricted == 0 {
                    restricted_limits
                } else {
                    limits
                });
                let tenant = vm
                    .tenant(if restricted == 1 {
                        restricted_limits
                    } else {
                        limits
                    })
                    .unwrap();
                let signal = Arc::new(AtomicBool::new(false));
                let publisher = ExitPublisher::new(&tenant, Arc::clone(&signal));
                if remaining < cost {
                    assert!(publisher.is_err());
                } else {
                    let mut publisher = publisher.unwrap();
                    assert_eq!(tenant.used(), limits);
                    assert_eq!(vm.used(), limits);
                    let retained = publisher.ticket.clone();
                    publisher.set(SchedulerTermination::Closed);
                    assert!(!retained.outcome.lock().unwrap().published);
                    drop(publisher);
                    assert_eq!(tenant.used(), limits);
                    assert_eq!(vm.used(), limits);
                    let state = retained.outcome.lock().unwrap();
                    assert!(state.published);
                    assert_eq!(state.termination, SchedulerTermination::Closed);
                    drop(state);
                    drop(retained);
                }
                assert_eq!(tenant.used(), Resources::default());
                assert_eq!(vm.used(), Resources::default());
            }
        }
    }

    #[test]
    fn termination_publication_follows_heap_mailbox_and_actor_charge_cleanup() {
        for workers in [1, 2] {
            for terminal in 0..3 {
                for caller in 0..4 {
                    let limits = Resources {
                        bytes: 32 << 20,
                        processes: 2,
                        messages: 4,
                        requests: 1,
                    };
                    let vm = ResourceAccount::vm(limits);
                    let tenant = vm.tenant_accounted(limits).unwrap();
                    let mut supervisor = SchedulerSupervisor::new(
                        &tenant,
                        SchedulerConfig {
                            workers,
                            capacity: 1,
                            requests: 1,
                            ..SchedulerConfig::default()
                        },
                    )
                    .unwrap();
                    let mut module = super::super::tests::module();
                    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters =
                        vec![("payload".into(), ValueType::BytesRef)];
                    let child = supervisor
                        .spawn_with_heap(&module, limits, 2, 16, RestartPolicy::Never)
                        .unwrap();
                    let pid = supervisor.current_pid(child).unwrap();
                    let ticket = supervisor.children[0]
                        .child
                        .as_ref()
                        .unwrap()
                        .ticket
                        .clone();
                    let handle = supervisor.handle();
                    let mut state = handle.shared.lock();
                    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
                    let account = actor.account().clone();
                    let mut bytes = BytePayload::new(&account, 1, 4096).unwrap();
                    bytes.data.resize(4096, 17);
                    let store = module.handler("Store").unwrap();
                    let arguments = [ListPayload::encode(0, 4096)];
                    validate(
                        actor,
                        &store,
                        &arguments,
                        false,
                        &ListPayload::default(),
                        &bytes,
                    )
                    .unwrap();
                    let payload = envelope(
                        actor,
                        &store,
                        &arguments,
                        32,
                        ListPayload::default(),
                        bytes,
                        false,
                        Reply::NONE,
                    )
                    .unwrap();
                    actor.mailbox.push(payload).unwrap();
                    let deadline = if caller == 2 {
                        Instant::now()
                    } else {
                        Instant::now() + Duration::from_secs(60)
                    };
                    let (request, publisher) = handle
                        .shared
                        .replies
                        .start(deadline, &account, ValueType::Int)
                        .unwrap();
                    let mut request = Some(request);
                    if caller == 1 {
                        request.as_ref().unwrap().cancel().unwrap();
                    }
                    if caller == 1 || caller == 2 {
                        assert_eq!(
                            request.as_mut().unwrap().try_take().unwrap(),
                            Some(if caller == 1 {
                                RequestOutcome::Cancelled
                            } else {
                                RequestOutcome::TimedOut
                            })
                        );
                    }
                    if caller == 3 {
                        drop(request.take());
                    }
                    let message = envelope(
                        actor,
                        &module.handler("Read").unwrap(),
                        &[],
                        32,
                        ListPayload::default(),
                        BytePayload::default(),
                        false,
                        Reply::external(publisher),
                    )
                    .unwrap();
                    actor.mailbox.push(message).unwrap();
                    let termination = match terminal {
                        0 => SchedulerTermination::Stopped,
                        1 => SchedulerTermination::Closed,
                        _ => SchedulerTermination::Failed(SchedulerExitSnapshot {
                            pid,
                            worker: 0,
                            reason: SchedulerExitReason::ExecutionControl,
                            execution: None,
                            state_type: ValueType::Int,
                            committed_state: Some(0),
                            byte_state: None,
                            queued: 2,
                            resources_before_cleanup: account.used(),
                            handler: [0; 256],
                            handler_len: 0,
                        }),
                    };
                    actor.termination.as_mut().unwrap().set(termination);
                    assert_eq!(account.used().processes, 1);
                    assert_eq!(account.used().messages, 2);
                    assert_eq!(account.used().requests, 1);
                    let detached = handle.shared.fast_slots[pid.slot as usize].detach();
                    state.enqueue(pid);
                    let retired = state.retire(handle.shared.identity, pid).unwrap();
                    drop(state);
                    if let Some(detached) = detached {
                        detached.reclaim(handle.shared.fast_slot_contention());
                    }
                    std::thread::scope(|scope| {
                        let outcome = ticket.outcome.lock().unwrap();
                        assert!(!outcome.published);
                        let cleanup = scope.spawn(move || drop(retired));
                        let end = Instant::now() + Duration::from_secs(3);
                        while account.used().processes != 0 {
                            assert!(Instant::now() < end, "termination blocked actor cleanup");
                            std::thread::yield_now();
                        }
                        // A worker that claimed the actor before retirement
                        // finishes its in-flight processing asynchronously:
                        // message and heap refunds can trail the actor charge
                        // release, so poll until the account converges instead
                        // of assuming the refund ordering is instantaneous.
                        let expected = Resources {
                            requests: u64::from(caller == 0),
                            ..Resources::default()
                        };
                        while account.used() != expected {
                            assert!(
                                Instant::now() < end,
                                "termination left trailing charges {:?} (expected {:?})",
                                account.used(),
                                expected
                            );
                            std::thread::yield_now();
                        }
                        if let Some(request) = request.as_mut() {
                            if caller == 0 {
                                assert_eq!(
                                    request.try_take().unwrap(),
                                    Some(RequestOutcome::Failed)
                                );
                            }
                            assert!(request.try_take().is_err());
                        }
                        assert_eq!(account.used(), Resources::default());
                        assert!(!outcome.published);
                        drop(outcome);
                        cleanup.join().unwrap();
                    });
                    let outcome = ticket.outcome.lock().unwrap();
                    assert!(outcome.published);
                    assert_eq!(outcome.termination, termination);
                    drop(outcome);
                    let event = supervisor.poll().unwrap();
                    assert_eq!(event.child, child);
                    assert_eq!(event.pid, pid);
                    assert_eq!(event.termination, termination);
                    assert_eq!(
                        event.restart,
                        match termination {
                            SchedulerTermination::Stopped => SchedulerRestartStatus::Stopped,
                            SchedulerTermination::Closed => SchedulerRestartStatus::Closed,
                            SchedulerTermination::Failed(_) => SchedulerRestartStatus::Disabled,
                        }
                    );
                    assert!(supervisor.poll().is_none());
                    drop((
                        request, account, ticket, handle, supervisor, store, module, tenant,
                    ));
                    assert_eq!(vm.used(), Resources::default());
                }
            }
        }
    }
}
