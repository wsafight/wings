use super::*;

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
            return Err(crate::VmError::SchedulerClosed.into());
        }
        state.modules = Some((owned.into_boxed_slice(), charge));
        Ok(())
    }

    pub fn take_slice_sample(&self, worker: usize) -> Result<Option<SchedulerSliceSample>, String> {
        if worker >= self.shared.config.workers {
            return Err(crate::VmError::WorkerIndexOutOfRange.into());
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
            return Err(crate::VmError::WorkerIndexOutOfRange.into());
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
            return Err(crate::VmError::WorkerIndexOutOfRange.into());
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
            return Err(crate::VmError::WorkerIndexOutOfRange.into());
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
            return Err(crate::VmError::WorkerIndexOutOfRange.into());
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

    pub(super) fn spawn_with_options(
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
            // Allocate stash lazily on first prefetch/restore so idle and
            // sparse actors keep 0 bytes of stash heap backing while their
            // worst-case `stash_cap` headroom remains accounted upfront.
            let stash = VecDeque::new();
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
                Err(crate::VmError::SchedulerClosed.into())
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
            self.shared.run_queues.inc_rejected();
            return Err(crate::VmError::SchedulerDraining.into());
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
                                return Some(Err(crate::VmError::OneWayHandlerRequired.into()));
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
                                Err(FastPushError::MailboxFull) => {
                                    Some(Err(crate::VmError::MailboxFull.into()))
                                }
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
            return Err(crate::VmError::OneWayHandlerRequired.into());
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
            self.shared.run_queues.inc_rejected();
            return Err(crate::VmError::SchedulerDraining.into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(crate::VmError::RequestDeadlineOverflow)?;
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
                                    Some(Err(crate::VmError::MailboxFull.into()))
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
            self.shared.run_queues.inc_rejected();
            return Err(crate::VmError::SchedulerDraining.into());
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
            self.shared.run_queues.inc_rejected();
            return Err(crate::VmError::SchedulerDraining.into());
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(crate::VmError::RequestDeadlineOverflow)?;
        let message = self.host_message(pid, handler, values, true)?;
        self.publish_values(pid, handler, message, max_steps, Some(deadline))?
            .ok_or_else(|| "host request result was not created".into())
    }

    pub(super) fn host_message(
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
                return Err(crate::VmError::MailboxFull.into());
            }
            actor.account.clone()
        };
        HostMessage::copy(handler, values, &account)
    }

    pub(super) fn publish_values(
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
            completed_messages: self.shared.run_queues.total_completed(),
            failed_messages: self.shared.run_queues.total_failed(),
            rejected_messages: self.shared.run_queues.total_rejected(),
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
            let remaining = deadline
                .map(|limit| limit.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            self.shared
                .run_queues
                .wait_drain_tick(remaining.min(Duration::from_millis(5)));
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

    /// Reclaims idle heap and scratch-buffer memory for a cold actor
    /// (BEAM-style hibernation): drops cached buffers, sweeps unreachable
    /// burst allocations, and shrinks its elastic heap back toward
    /// `min_capacity`. Returns `Ok(false)` without blocking if the actor is
    /// currently executing or has nothing to reclaim.
    pub fn hibernate(&self, pid: SchedulerPid) -> Result<bool, String> {
        let mailbox = {
            let state = self.shared.lock();
            state.open()?;
            state.actor(self.shared.identity, pid)?.mailbox.clone()
        };
        let mut exec = mailbox.exec_lock();
        if exec.owner.is_some() || exec.retired {
            return Ok(false);
        }
        let Some(image) = exec.image.as_mut() else {
            return Ok(false);
        };
        image.hibernate()
    }
}
