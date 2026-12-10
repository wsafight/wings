use super::*;

impl SchedulerHandle {
    pub fn stop(&self, pid: SchedulerPid) -> Result<(), String> {
        let mut state = self.shared.lock();
        state.open()?;
        let actor = state.actor_mut(self.shared.identity, pid)?;
        actor.stopping = true;
        actor.mailbox.mark_stopping();
        actor.mailbox.inner.cancellation.cancel();
        let detached = self.shared.fast_slots[pid.slot as usize].detach();
        let unowned = {
            let mut exec = actor.mailbox.exec_lock();
            if exec.owner().is_none() {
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
        let wake = state
            .maintain(self.shared.identity)
            .combine(state.wake_all_parked());
        self.shared.publish_signal(&mut state);
        drop(state);
        if let Some(detached) = detached {
            detached.reclaim(self.shared.fast_slot_contention());
        }
        if let Some(mut retired) = retired {
            let had_timers = retired
                .actor
                .mailbox
                .inner
                .has_scheduled_timer
                .load(Ordering::Acquire);
            retired.actor.mailbox.retire_clear();
            if had_timers {
                self.shared
                    .timers
                    .drain_for_target(pid, &mut retired.timers);
                if !retired.timers.is_empty() {
                    self.shared.publish_next_deadline();
                }
            }
            clear_timers(&mut retired.timers);
            clear_monitors(&mut retired.monitors);
            drop(retired.actor);
        }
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
        if let Some(result) = self.try_send_values_fast(pid, handler, values, max_steps) {
            let to_enqueue = result?;
            if let Some(mailbox) = to_enqueue {
                self.shared.run_queues.enqueue_fast_pushed(mailbox);
            }
            return Ok(());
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
        if let Some(result) =
            self.try_request_values_fast(pid, handler, values, max_steps, deadline)
        {
            let (request, to_enqueue) = result?;
            if let Some(mailbox) = to_enqueue {
                self.shared.run_queues.enqueue_fast_pushed(mailbox);
            }
            return Ok(request);
        }
        let message = self.host_message(pid, handler, values, true)?;
        self.publish_values(pid, handler, message, max_steps, Some(deadline))?
            .ok_or_else(|| "host request result was not created".into())
    }

    fn try_send_values_fast(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
    ) -> Option<Result<Option<SharedMailbox>, String>> {
        if self.shared.run_queues.closed.load(Ordering::Acquire)
            || self.shared.identity != pid.scheduler
        {
            return None;
        }
        self.shared
            .fast_slots
            .get(pid.slot as usize)?
            .with_mailbox(
                pid.generation,
                self.shared.fast_slot_contention(),
                |mailbox| {
                    let schema = handler.schema();
                    if !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner)
                        || schema.is_completion()
                        || schema.reply.is_some()
                    {
                        return Some(Err(
                            "host message module, phase or handler mode mismatch".into()
                        ));
                    }
                    if mailbox.occupancy_hint() >= mailbox.capacity() {
                        if let Err(err) = HostMessage::validate(handler, values) {
                            return Some(Err(err));
                        }
                        return None;
                    }
                    let message = match HostMessage::copy(handler, values, &mailbox.inner.account) {
                        Ok(message) => message,
                        Err(err) => return Some(Err(err)),
                    };
                    let arguments = &message.arguments[..message.count];
                    let charge_bytes = match mailbox.inner.account.reserve_envelope_raw(
                        std::mem::size_of::<Envelope>() as u64
                            + MessageArguments::overflow_bytes(arguments.len())
                            + message.lists.overflow_bytes(),
                    ) {
                        Ok(bytes) => bytes,
                        Err(err) => return Some(Err(String::from(err))),
                    };
                    let fast_eligible =
                        envelope_fast_eligible(handler, &message.lists, &message.bytes);
                    let envelope = match Envelope::from_parts(
                        handler.index as u16,
                        fast_eligible,
                        arguments,
                        max_steps,
                        box_envelope_payload(message.lists, message.bytes),
                        Reply::NONE,
                        charge_bytes,
                        true,
                        false,
                    ) {
                        Ok(envelope) => envelope,
                        Err(err) => {
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(String::from(err)));
                        }
                    };
                    match mailbox.try_push_fast(&self.shared.run_queues.closed, envelope) {
                        Ok(true) => Some(Ok(None)),
                        Ok(false) => Some(Ok(Some(mailbox.clone()))),
                        Err(FastPushError::MailboxFull) => {
                            Some(Err(crate::VmError::MailboxFull.into()))
                        }
                        Err(FastPushError::ClosedOrStopped) => None,
                    }
                },
            )
            .flatten()
    }

    fn try_request_values_fast(
        &self,
        pid: SchedulerPid,
        handler: &HandlerId,
        values: &[MessageValue<'_>],
        max_steps: u64,
        deadline: Instant,
    ) -> Option<Result<(IngressRequest, Option<SharedMailbox>), String>> {
        if self.shared.run_queues.closed.load(Ordering::Acquire)
            || self.shared.identity != pid.scheduler
        {
            return None;
        }
        self.shared
            .fast_slots
            .get(pid.slot as usize)?
            .with_mailbox(
                pid.generation,
                self.shared.fast_slot_contention(),
                |mailbox| {
                    let schema = handler.schema();
                    if !Arc::ptr_eq(&mailbox.inner.module.inner, &handler.module.inner)
                        || schema.is_completion()
                    {
                        return Some(Err(
                            "host message module, phase or handler mode mismatch".into()
                        ));
                    }
                    let Some(reply_type) = schema.reply else {
                        return Some(Err(
                            "host message module, phase or handler mode mismatch".into()
                        ));
                    };
                    if mailbox.occupancy_hint() >= mailbox.capacity() {
                        if let Err(err) = HostMessage::validate(handler, values) {
                            return Some(Err(err));
                        }
                        return None;
                    }
                    let message = match HostMessage::copy(handler, values, &mailbox.inner.account) {
                        Ok(message) => message,
                        Err(err) => return Some(Err(err)),
                    };
                    let arguments = &message.arguments[..message.count];
                    let (charge_bytes, request_charge) =
                        match mailbox.inner.account.reserve_request_envelope_raw(
                            std::mem::size_of::<Envelope>() as u64
                                + MessageArguments::overflow_bytes(arguments.len())
                                + message.lists.overflow_bytes(),
                        ) {
                            Ok(charges) => charges,
                            Err(err) => return Some(Err(String::from(err))),
                        };
                    let (request, publisher) = match self.shared.replies.start_with_charge(
                        deadline,
                        &mailbox.inner.account,
                        reply_type,
                        request_charge,
                    ) {
                        Ok(pair) => pair,
                        Err(err) => {
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(err));
                        }
                    };
                    let fast_eligible =
                        envelope_fast_eligible(handler, &message.lists, &message.bytes);
                    let reply = Reply::external(publisher);
                    let envelope = match Envelope::from_parts(
                        handler.index as u16,
                        fast_eligible,
                        arguments,
                        max_steps,
                        box_envelope_payload(message.lists, message.bytes),
                        reply,
                        charge_bytes,
                        true,
                        false,
                    ) {
                        Ok(envelope) => envelope,
                        Err(err) => {
                            let mut reply = reply;
                            reply.abandon_external(&self.shared.replies);
                            mailbox.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return Some(Err(String::from(err)));
                        }
                    };
                    match mailbox.try_push_fast(&self.shared.run_queues.closed, envelope) {
                        Ok(true) => Some(Ok((request, None))),
                        Ok(false) => Some(Ok((request, Some(mailbox.clone())))),
                        Err(FastPushError::MailboxFull) => {
                            Some(Err(crate::VmError::MailboxFull.into()))
                        }
                        Err(FastPushError::ClosedOrStopped) => None,
                    }
                },
            )
            .flatten()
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
                || !Arc::ptr_eq(&actor.module().inner, &handler.module.inner)
                || handler.schema().is_completion()
                || handler.schema().reply.is_some() != request
            {
                return Err("host message module, phase or handler mode mismatch".into());
            }
            HostMessage::validate(handler, values)?;
            if actor.mailbox.count() >= actor.mailbox.capacity() {
                return Err(crate::VmError::MailboxFull.into());
            }
            actor.account().clone()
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
            Reply::NONE,
        )?;
        let request = if let Some(deadline) = deadline {
            let Some(reply_type) = handler.schema().reply else {
                envelope.discard(actor.account(), &self.shared.replies);
                return Err("request requires a reply handler".into());
            };
            let (request, publisher) =
                match self
                    .shared
                    .replies
                    .start(deadline, actor.account(), reply_type)
                {
                    Ok(pair) => pair,
                    Err(err) => {
                        envelope.discard(actor.account(), &self.shared.replies);
                        return Err(err);
                    }
                };
            envelope.reply = Reply::external(publisher);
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
        let owner = exec.owner();
        let last_worker = exec.last_worker();
        let migrations = exec.migrations;
        let committed_state = exec.committed_state;
        let exec_snapshot = exec.execution_snapshot();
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
            resources: actor.account().used(),
        })
    }

    pub fn last_exit(&self) -> Option<SchedulerExitSnapshot> {
        self.shared.lock().last_exit
    }

    fn queued_count(&self) -> usize {
        let live_actors = self.shared.slot_pool.live_count();
        if live_actors == 0 || self.shared.tenant.used().messages == 0 {
            0
        } else {
            let mut queued = 0usize;
            self.shared.slot_pool.for_each_live_slot(|slot| {
                let generation = self.shared.slot_pool.generation(slot);
                if let Some(entry) = self.shared.fast_slots.get(slot) {
                    if let Some(count) = entry.with_mailbox(
                        generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| mailbox.count(),
                    ) {
                        queued = queued.saturating_add(count);
                    }
                }
            });
            queued
        }
    }

    /// Above `METRICS_SCAN_CACHE_ACTORS` live actors the exact mailbox scan
    /// costs tens of microseconds or more, so scrapes reuse a scan at most
    /// `METRICS_SCAN_CACHE_TTL` old. Smaller schedulers stay exact.
    fn queued_count_for_metrics(&self, live_actors: usize) -> usize {
        const METRICS_SCAN_CACHE_ACTORS: usize = 10_000;
        const METRICS_SCAN_CACHE_TTL: Duration = Duration::from_secs(1);
        if live_actors < METRICS_SCAN_CACHE_ACTORS {
            return self.queued_count();
        }
        let mut cache = self
            .shared
            .queued_scan_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, value)) = *cache {
            if at.elapsed() < METRICS_SCAN_CACHE_TTL {
                return value;
            }
        }
        let value = self.queued_count();
        *cache = Some((Instant::now(), value));
        value
    }

    pub fn metrics(&self) -> crate::SchedulerMetrics {
        let closed = self.shared.run_queues.closed.load(Ordering::Acquire);
        let live_actors = self.shared.slot_pool.live_count();
        let queued_messages = self.queued_count_for_metrics(live_actors);
        let delivered = self.shared.requests.delivered_totals();
        let alloc = crate::global_allocator_stats();
        let rss = crate::sample_process_memory().map(|m| m.resident_bytes);
        crate::SchedulerMetrics {
            workers: self.shared.run_queues.worker_count(),
            draining: self.shared.run_queues.draining.load(Ordering::Acquire),
            closed,
            live_actors,
            active_actors: self.shared.run_queues.total_active(),
            queued_messages,
            completed_messages: self.shared.run_queues.total_completed(),
            failed_messages: self.shared.run_queues.total_failed(),
            rejected_messages: self.shared.run_queues.total_rejected(),
            requests_active: self.shared.requests.pending_count(),
            requests_ready: self.shared.requests.ready_count(),
            requests_replied: delivered[0],
            requests_timed_out: delivered[1],
            requests_cancelled: delivered[2],
            requests_failed: delivered[3],
            timers_pending: self.shared.timers.pending_count(),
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

    /// Waits for admitted work. Calls racing with `begin_drain` must be
    /// quiesced by the caller before waiting for drain to finish.
    pub fn drain(&self, timeout: Duration) -> crate::DrainReport {
        self.begin_drain();
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let queues = &self.shared.run_queues;
            let before = (queues.total_completed(), queues.total_failed());
            let remaining_monitor_notifications = self.shared.lock().monitors.pending_count();
            let remaining_timers = self.shared.timers.pending_count();
            let remaining_requests = self.shared.requests.pending_count();
            let remaining_active = queues.total_active();
            // The exact mailbox scan is O(live actors), so run it only once
            // every cheaper condition already holds.
            let others_idle = remaining_active == 0
                && remaining_timers == 0
                && remaining_requests == 0
                && remaining_monitor_notifications == 0;
            let remaining_queued = if others_idle || deadline.is_some_and(|l| Instant::now() >= l) {
                self.queued_count()
            } else {
                0
            };
            let drained = others_idle
                && remaining_queued == 0
                && before == (queues.total_completed(), queues.total_failed());
            if drained || deadline.is_none_or(|limit| Instant::now() >= limit) {
                return crate::DrainReport {
                    drained,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    remaining_active,
                    remaining_queued,
                    remaining_timers,
                    remaining_requests,
                    remaining_monitor_notifications,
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
        let grant = actor
            .capability_grant
            .get_or_insert_with(|| Box::new(crate::CapabilityGrant::default()));
        **grant = grant.as_ref().clone().allow(capability);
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
        if exec.owner().is_some() {
            return Err("byte state snapshot requires an idle actor".into());
        }
        Ok(exec
            .image
            .as_ref()
            .and_then(DetachedProcess::byte_state_snapshot))
    }
}
