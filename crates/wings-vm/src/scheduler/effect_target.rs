use super::*;

const MAX_SYNC_HOSTCALL_TIMEOUT_MS: i64 = 30_000;
const MAX_ASYNC_HOSTCALL_TIMEOUT_MS: i64 = 86_400_000;

impl Shared {
    pub(super) fn execute_hostcall(
        &self,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
    ) -> Result<Box<[u8]>, u32> {
        let args = effect.arguments.as_slice();
        if args.len() != 2
            || effect.timeout_ms < 0
            || effect.timeout_ms > MAX_SYNC_HOSTCALL_TIMEOUT_MS
            || !effect.bytes.valid(args, 0b11)
            || effect.bytes.string_mask != 0b01
        {
            return Err(wings_abi::STATUS_INVALID_CONTROL);
        }
        let cap_raw = effect.bytes.segment_slice(0, args[0]);
        let payload = effect.bytes.segment_slice(1, args[1]);
        let capability =
            std::str::from_utf8(cap_raw).map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
        let (account, grant, cancellation) = {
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
            (
                actor.account().clone(),
                actor
                    .capability_grant
                    .as_deref()
                    .cloned()
                    .unwrap_or_default(),
                actor.mailbox.inner.cancellation.clone(),
            )
        };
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

    pub(super) fn submit_async_io(
        self: &Arc<Self>,
        pid: SchedulerPid,
        callback_handler: usize,
        capability: &str,
        payload: &[u8],
        timeout: Duration,
        max_steps: u64,
    ) -> Result<u64, crate::HostcallError> {
        let (account, grant, cancellation, handler_id) = {
            let state = self.lock();
            if state.closed {
                return Err(crate::HostcallError::Cancelled);
            }
            let Ok(actor) = state.actor(self.identity, pid) else {
                return Err(crate::HostcallError::ExecutionFailed(
                    "stale actor pid".into(),
                ));
            };
            if actor.stopping {
                return Err(crate::HostcallError::Cancelled);
            }
            let handler_id = actor
                .module()
                .handler_by_index(callback_handler)
                .map_err(|_| {
                    crate::HostcallError::ExecutionFailed("invalid callback handler".into())
                })?;
            let schema = handler_id.schema();
            if schema.is_completion()
                || schema.reply.is_some()
                || schema.parameters.len() != 3
                || schema.parameters[0].1 != wings_abi::ValueType::Int
                || schema.parameters[1].1 != wings_abi::ValueType::Int
                || schema.parameters[2].1 != wings_abi::ValueType::BytesRef
            {
                return Err(crate::HostcallError::ExecutionFailed(
                    "async I/O callback must accept (int, int, bytes) with no reply".into(),
                ));
            }
            (
                actor.account().clone(),
                actor
                    .capability_grant
                    .as_deref()
                    .cloned()
                    .unwrap_or_default(),
                actor.mailbox.inner.cancellation.clone(),
                handler_id,
            )
        };
        let shared = Arc::clone(self);
        self.async_driver.submit(
            &grant,
            &account,
            &cancellation,
            timeout,
            capability,
            payload,
            Box::new(move |req_id, status, response| {
                let bytes = response.as_ref().map_or(&[][..], |r| r.as_slice());
                let handle = SchedulerHandle { shared };
                let _ = handle.send_values(
                    pid,
                    &handler_id,
                    &[
                        MessageValue::Int(req_id as i64),
                        MessageValue::Int(i64::from(status)),
                        MessageValue::Bytes(bytes),
                    ],
                    max_steps,
                );
            }),
        )
    }

    pub(super) fn execute_async_hostcall(
        self: &Arc<Self>,
        pid: SchedulerPid,
        effect: crate::execution::ProcessEffect,
        max_steps: u64,
    ) -> (u32, i64) {
        let args = effect.arguments.as_slice();
        if args.len() != 2
            || effect.timeout_ms < 0
            || effect.timeout_ms > MAX_ASYNC_HOSTCALL_TIMEOUT_MS
            || !effect.bytes.valid(args, 0b11)
            || effect.bytes.string_mask != 0b01
        {
            return (wings_abi::STATUS_INVALID_CONTROL, 0);
        }
        let cap_raw = effect.bytes.segment_slice(0, args[0]);
        let payload = effect.bytes.segment_slice(1, args[1]);
        let Ok(capability) = std::str::from_utf8(cap_raw) else {
            return (wings_abi::STATUS_INVALID_STRING, 0);
        };
        let timeout = Duration::from_millis(effect.timeout_ms as u64);
        match self.submit_async_io(
            pid,
            effect.callback,
            capability,
            payload,
            timeout,
            max_steps,
        ) {
            Ok(req_id) => (wings_abi::STATUS_OK, req_id as i64),
            Err(crate::HostcallError::Cancelled) => (wings_abi::STATUS_CANCELLED, 0),
            Err(crate::HostcallError::ResourceExhausted(_)) => {
                (wings_abi::STATUS_HEAP_EXHAUSTED, 0)
            }
            Err(_) => (wings_abi::STATUS_HOSTCALL_REJECTED, 0),
        }
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn fast_slot_contention(&self) -> Option<&locks::ContentionCounters> {
        self.contention_observation
            .as_deref()
            .map(|observation| &observation.fast_slot)
    }

    pub(super) fn registered_module(&self, actor_idx: usize) -> Option<ScalarModule> {
        self.registered_modules
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|mods| mods.get(actor_idx).cloned())
    }

    pub(super) fn publish_signal(&self, state: &mut State) {
        let global = state.global_signal_needed();
        let mask_has_global =
            (self.run_queues.ready_mask.load(Ordering::Acquire) & ready::WAKE_GLOBAL_BIT) != 0;
        if global {
            state.published_signals |= ready::WAKE_GLOBAL_BIT;
            if !mask_has_global {
                self.run_queues
                    .ready_mask
                    .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
            }
        } else {
            state.published_signals &= !ready::WAKE_GLOBAL_BIT;
            if mask_has_global {
                self.run_queues
                    .ready_mask
                    .fetch_and(!ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
                if state.global_signal_needed() {
                    state.published_signals |= ready::WAKE_GLOBAL_BIT;
                    self.run_queues
                        .ready_mask
                        .fetch_or(ready::WAKE_GLOBAL_BIT, Ordering::SeqCst);
                }
            }
        }
        self.publish_next_deadline();
    }

    pub(super) fn next_park_timeout(&self, default: Duration) -> Duration {
        match self.earliest_deadline() {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(default),
            None => default,
        }
    }

    /// Harvests due timers and timed-out requests from sharded hubs and delivers
    /// them through lock-free `FastSlot` mailboxes without global `Mutex<State>`.
    pub(super) fn drain_due_timers(&self, now: Instant) {
        self.drain_due_requests(now);
        if self.timers.is_empty() {
            self.publish_next_deadline();
            return;
        }
        let mut due = Vec::new();
        self.timers.pop_due_into(now, &mut due);
        if due.is_empty() {
            self.publish_next_deadline();
            return;
        }
        let mut deferred = Vec::new();
        for mut entry in due {
            let target = entry.0.target;
            if self.identity != target.scheduler || self.run_queues.closed.load(Ordering::Acquire) {
                drop(entry);
                self.timers.release_slot();
                continue;
            }
            let mut envelope = entry.0.envelope.take();
            let outcome = self.fast_slots.get(target.slot as usize).and_then(|slot| {
                slot.with_mailbox(target.generation, self.fast_slot_contention(), |mailbox| {
                    let msg = envelope.take().expect("timer envelope");
                    match mailbox.try_push_fast_returning(&self.run_queues.closed, msg) {
                        Ok(true) => Ok(None),
                        Ok(false) => Ok(Some(mailbox.clone())),
                        Err((FastPushError::ResourceExhausted, returned)) => Err(Some(returned)),
                        Err((FastPushError::ClosedOrStopped, returned)) => {
                            returned.discard(&mailbox.inner.account, &mailbox.inner.replies);
                            Err(None)
                        }
                    }
                })
            });
            match outcome {
                Some(Ok(Some(mailbox))) => {
                    self.run_queues.enqueue_fast_pushed(mailbox);
                }
                Some(Ok(None)) | Some(Err(None)) => {}
                Some(Err(Some(returned))) => {
                    entry.0.envelope = Some(returned);
                    deferred.push(entry);
                    continue;
                }
                None => entry.0.envelope = envelope,
            }
            drop(entry);
            self.timers.release_slot();
        }
        if !deferred.is_empty() {
            self.timers.requeue_deferred(deferred, now);
        }
        self.publish_next_deadline();
    }

    pub(super) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        self.run_queues.closed.store(true, Ordering::Release);
        let mut detached = Vec::new();
        self.fast_slots.for_each(|_, slot| {
            if let Some(slot) = slot.detach() {
                detached.push(slot);
            }
        });
        state.slots.for_each(|_, slot| {
            if let Some(actor) = slot.actor.as_ref() {
                actor.mailbox.mark_stopping();
                actor.mailbox.inner.cancellation.cancel();
            }
        });
        let wake = state.wake_all_parked();
        self.publish_signal(&mut state);
        drop(state);
        DetachedFastSlot::reclaim_batch(detached, self.fast_slot_contention());
        wake.fire(&self.run_queues.changed);
        self.async_driver.shutdown();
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
    pub(in crate::scheduler) shared: Arc<Shared>,
    pub(in crate::scheduler) mailbox: SharedMailbox,
    pub(in crate::scheduler) capability: i64,
    pub(in crate::scheduler) worker_index: usize,
}

impl EffectSendTarget {
    pub(crate) fn new(
        shared: &Arc<Shared>,
        mailbox: &SharedMailbox,
        capability: i64,
        worker_index: usize,
    ) -> Self {
        Self {
            shared: shared.clone(),
            mailbox: mailbox.clone(),
            capability,
            worker_index,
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
        on_host_stack: bool,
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
            wings_abi::EFFECT_SPAWN_SELF | wings_abi::EFFECT_SPAWN_ACTOR => {
                if !on_host_stack
                    || request.count != 0
                    || request.list_mask != 0
                    || request.bytes_mask != 0
                    || request.string_mask != 0
                {
                    return None;
                }
                if self.mailbox.is_retired()
                    || self.mailbox.is_stopping()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(wings_abi::STATUS_SPAWN_REJECTED);
                }
                let spawned = if request.operation == wings_abi::EFFECT_SPAWN_SELF {
                    self.shared
                        .spawn_child(&self.mailbox.inner.module, &self.mailbox)
                } else {
                    let Some(target_mod) = self.shared.registered_module(request.handler as usize)
                    else {
                        return Some(wings_abi::STATUS_SPAWN_REJECTED);
                    };
                    self.shared.spawn_child(&target_mod, &self.mailbox)
                };
                match spawned {
                    Ok((_, child_capability)) => {
                        unsafe { output.write(child_capability) };
                        Some(wings_abi::STATUS_OK)
                    }
                    Err(_) => Some(wings_abi::STATUS_SPAWN_REJECTED),
                }
            }
            wings_abi::EFFECT_SEND_SELF | wings_abi::EFFECT_SEND => {
                if self.mailbox.is_retired()
                    || self.mailbox.is_stopping()
                    || self.shared.run_queues.closed.load(Ordering::Acquire)
                {
                    return Some(reject());
                }
                let mut deliver = |target: &SharedMailbox| -> (u32, Option<SharedMailbox>) {
                    unsafe { crate::aot_heap::AotHeap::sync_from_context_ptr(context) };
                    let payload_res =
                        unsafe { crate::execution::copy_effect_payload(context, request) };
                    unsafe { crate::aot_heap::AotHeap::sync_to_context_ptr(context) };
                    let (arguments, lists, mut bytes) = match payload_res {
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
                    {
                        return (reject(), None);
                    }
                    if bytes.transfer_checked(&target.inner.account).is_err() {
                        return (reject(), None);
                    }
                    let charge_bytes = match target.inner.account.reserve_envelope_raw(
                        std::mem::size_of::<Envelope>() as u64
                            + MessageArguments::overflow_bytes(arguments.as_slice().len())
                            + lists.overflow_bytes(),
                    ) {
                        Ok(bytes) => bytes,
                        Err(_) => return (reject(), None),
                    };
                    let fast_eligible = envelope_fast_eligible(&handler, &lists, &bytes);
                    let message = match Envelope::from_parts(
                        handler.index as u16,
                        fast_eligible,
                        arguments.as_slice(),
                        budget,
                        box_envelope_payload(lists, bytes),
                        Reply::NONE,
                        charge_bytes,
                        true,
                        false,
                    ) {
                        Ok(message) => message,
                        Err(_) => {
                            target.inner.account.release_envelope_raw(
                                u64::from(charge_bytes),
                                1,
                                false,
                            );
                            return (reject(), None);
                        }
                    };
                    match target.try_push_fast(&self.shared.run_queues.closed, message) {
                        Ok(already_active) => {
                            let to_enqueue = (!already_active).then(|| target.clone());
                            unsafe { output.write(0) };
                            (wings_abi::STATUS_OK, to_enqueue)
                        }
                        Err(FastPushError::ResourceExhausted) => (reject(), None),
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
                    self.shared
                        .run_queues
                        .enqueue_lifo_pushed(self.worker_index, target);
                }
                Some(status)
            }
            _ => unsafe { self.try_actor_or_request_effect(context, request, output, budget) },
        }
    }
}

pub(super) fn next_identity(counter: &AtomicU64) -> Result<u64, String> {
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

pub(super) fn storage<Value>(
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

#[cfg(test)]
mod tests {
    use super::{next_identity, storage};
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn next_identity_hands_out_increasing_ids_and_rejects_exhaustion() {
        let counter = AtomicU64::new(7);
        assert_eq!(next_identity(&counter).unwrap(), 7);
        assert_eq!(next_identity(&counter).unwrap(), 8);
        assert_eq!(counter.load(Ordering::Relaxed), 9);

        let exhausted = AtomicU64::new(i64::MAX as u64);
        assert_eq!(
            next_identity(&exhausted).unwrap_err(),
            "scheduler identity exhausted"
        );
        // The counter is never advanced past the saturation point.
        assert_eq!(exhausted.load(Ordering::Relaxed), i64::MAX as u64);
        assert!(next_identity(&exhausted).is_err());
    }

    #[test]
    fn storage_initializes_exact_capacity_and_zero_capacity_boxes() {
        let mut calls = 0usize;
        let values: Box<[usize]> = storage(3, || {
            calls += 1;
            calls * 10
        })
        .unwrap();
        assert_eq!(values.as_ref(), [10, 20, 30]);
        assert_eq!(calls, 3);

        let empty: Box<[u8]> = storage(0, || 1).unwrap();
        assert!(empty.is_empty());
    }
}
