use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::super::ready::WakeSignal;
use super::super::*;
use super::thread_request_hint;

impl EffectSendTarget {
    pub(in crate::scheduler) unsafe fn try_actor_or_request_effect(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> Option<u32> {
        match request.operation {
            wings_abi::EFFECT_SEND_ACTOR => {
                Some(unsafe { self.execute_send_actor_inline(context, request, output, budget) })
            }
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR => {
                Some(unsafe { self.execute_request_inline(context, request, output, budget) })
            }
            wings_abi::EFFECT_CANCEL_REQUEST => Some(self.execute_cancel_inline(request, output)),
            _ => None,
        }
    }

    unsafe fn execute_send_actor_inline(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> u32 {
        let reject = || {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else {
                wings_abi::STATUS_SEND_REJECTED
            }
        };
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return reject();
        }
        let (actor_idx, h_idx) = wings_abi::decode_actor_handler(request.handler as usize);
        let Some(reg_mod) = self.shared.registered_module(actor_idx) else {
            return reject();
        };
        let Some((slot, generation)) =
            wings_abi::decode_capability(self.shared.identity, request.target)
        else {
            return reject();
        };
        let mut to_enqueue = None;
        let outcome = self.shared.fast_slots.get(slot).and_then(|entry| {
            entry.with_mailbox(generation, self.shared.fast_slot_contention(), |target| {
                unsafe { crate::aot_heap::AotHeap::sync_from_context_ptr(context) };
                let payload_res =
                    unsafe { crate::execution::copy_effect_payload(context, request) };
                unsafe { crate::aot_heap::AotHeap::sync_to_context_ptr(context) };
                let (arguments, lists, mut bytes) = match payload_res {
                    Ok(p) => p,
                    Err(status) => return status,
                };
                let Ok(handler) = reg_mod.handler_by_index(h_idx) else {
                    return reject();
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
                    || !Arc::ptr_eq(&target.inner.module.inner, &reg_mod.inner)
                    || target.occupancy_hint() >= target.capacity()
                {
                    return reject();
                }
                if bytes.transfer_checked(&target.inner.account).is_err() {
                    return reject();
                }
                let Ok(charge_bytes) = target.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.as_slice().len())
                        + lists.overflow_bytes(),
                ) else {
                    return reject();
                };
                let fast_eligible = envelope_fast_eligible(&handler, &lists, &bytes);
                let Ok(message) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments.as_slice(),
                    budget,
                    box_envelope_payload(lists, bytes),
                    Reply::NONE,
                    charge_bytes,
                    true,
                    false,
                ) else {
                    target
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    return reject();
                };
                match target.try_push_fast(&self.shared.run_queues.closed, message) {
                    Ok(already_active) => {
                        if !already_active {
                            to_enqueue = Some(target.clone());
                        }
                        unsafe { output.write(0) };
                        wings_abi::STATUS_OK
                    }
                    Err(FastPushError::MailboxFull) => reject(),
                    Err(FastPushError::ClosedOrStopped) => {
                        if self.shared.run_queues.closed.load(Ordering::Acquire) {
                            wings_abi::STATUS_CANCELLED
                        } else {
                            reject()
                        }
                    }
                }
            })
        });
        let Some(status) = outcome else {
            return reject();
        };
        if let Some(target) = to_enqueue {
            self.shared
                .run_queues
                .enqueue_lifo_pushed(self.worker_index, target);
        }
        status
    }

    unsafe fn execute_request_inline(
        &self,
        context: &mut wings_abi::ScalarContext,
        request: &wings_abi::EffectRequest,
        output: *mut i64,
        budget: u64,
    ) -> u32 {
        let reject = || {
            if self.shared.run_queues.closed.load(Ordering::Acquire) || self.mailbox.is_retired() {
                wings_abi::STATUS_CANCELLED
            } else {
                wings_abi::STATUS_REQUEST_REJECTED
            }
        };
        if self.mailbox.is_retired()
            || self.mailbox.is_stopping()
            || self.shared.run_queues.closed.load(Ordering::Acquire)
        {
            return reject();
        }
        unsafe { crate::aot_heap::AotHeap::sync_from_context_ptr(context) };
        let payload_res = unsafe { crate::execution::copy_effect_payload(context, request) };
        unsafe { crate::aot_heap::AotHeap::sync_to_context_ptr(context) };
        let (arguments, lists, bytes) = match payload_res {
            Ok(p) => p,
            Err(status) => return status,
        };
        let is_cross = request.operation == wings_abi::EFFECT_REQUEST_ACTOR;
        let (status, cap) = self.shared.execute_request_fast(
            Some(self.worker_index),
            self.mailbox.inner.pid,
            &self.mailbox,
            is_cross,
            request.target,
            request.handler as usize,
            request.callback as usize,
            request.timeout_ms,
            arguments,
            lists,
            bytes,
            budget,
        );
        if status == wings_abi::STATUS_OK {
            unsafe { output.write(cap) };
        }
        status
    }

    fn execute_cancel_inline(&self, request: &wings_abi::EffectRequest, output: *mut i64) -> u32 {
        if request.count != 0
            || request.list_mask != 0
            || request.bytes_mask != 0
            || request.string_mask != 0
        {
            return wings_abi::STATUS_INVALID_CONTROL;
        }
        if self.mailbox.is_retired() || self.shared.run_queues.closed.load(Ordering::Acquire) {
            return wings_abi::STATUS_CANCELLED;
        }
        if self.mailbox.is_stopping() {
            return wings_abi::STATUS_REQUEST_REJECTED;
        }
        match self
            .shared
            .requests
            .cancel_for_fast_delivery(self.mailbox.inner.pid, request.target)
        {
            Ok(maybe_item) => {
                if let Some(item) = maybe_item {
                    self.shared
                        .deliver_ready_completion(Some(self.worker_index), item);
                }
                self.shared.publish_next_deadline();
                unsafe { output.write(0) };
                wings_abi::STATUS_OK
            }
            Err(_) => wings_abi::STATUS_REQUEST_REJECTED,
        }
    }
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::scheduler) fn execute_request_fast(
        &self,
        worker_index: Option<usize>,
        owner_pid: SchedulerPid,
        owner_mb: &SharedMailbox,
        is_cross_actor: bool,
        target_cap: i64,
        raw_handler: usize,
        callback_idx: usize,
        timeout_ms: i64,
        arguments: MessageArguments,
        mut lists: ListPayload,
        mut bytes: BytePayload,
        budget: u64,
    ) -> (u32, i64) {
        if !(0..=86_400_000).contains(&timeout_ms) {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        }
        let owner_module = &owner_mb.inner.module;
        let (target_module, handler_idx) = if is_cross_actor {
            let (actor_idx, h_idx) = wings_abi::decode_actor_handler(raw_handler);
            let Some(reg_mod) = self.registered_module(actor_idx) else {
                return (wings_abi::STATUS_REQUEST_REJECTED, 0);
            };
            (reg_mod, h_idx)
        } else {
            (owner_module.clone(), raw_handler)
        };
        let Ok(handler) = target_module.handler_by_index(handler_idx) else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let schema = handler.schema();
        if handler.fast_meta().is_completion()
            || !schema.reply.is_some_and(|ty| ty.is_supported_reply())
        {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        }
        let Ok(callback) = owner_module.handler_by_index(callback_idx) else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let valid_cb = match (callback.schema().completion_reply(), schema.reply) {
            (Some(cb_ty), Some(rep_ty)) => wings_abi::equivalent_types(
                &owner_module.manifest().records,
                cb_ty,
                &target_module.manifest().records,
                rep_ty,
            ),
            _ => false,
        };
        if !valid_cb
            || crate::message_values::validate_message_payload(
                &schema.parameters,
                arguments.as_slice(),
                false,
                true,
                &lists,
                &bytes,
            )
            .is_err()
        {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        }
        let Some(deadline) = Instant::now().checked_add(Duration::from_millis(timeout_ms as u64))
        else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let Some((slot, generation)) = wings_abi::decode_capability(self.identity, target_cap)
        else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let target_pid = SchedulerPid {
            scheduler: self.identity,
            slot: slot as u32,
            generation,
        };
        let Some(target_entry) = self.fast_slots.get(slot) else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let hint = worker_index.unwrap_or_else(thread_request_hint);
        let Some((req_index, req_gen)) = self.requests.claim_slot(hint) else {
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let Some(capability) =
            wings_abi::encode_request_capability(self.identity, req_index as u32, req_gen)
        else {
            self.requests.abort_claim(req_index);
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let owner_account = &owner_mb.inner.account;
        let Ok(request_charge) = owner_account.reserve_checked(Resources {
            requests: 1,
            ..Resources::default()
        }) else {
            self.requests.abort_claim(req_index);
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };
        let list_overflow = match callback.schema().completion_reply() {
            Some(wings_abi::ValueType::ListRef) | Some(wings_abi::ValueType::RecordRef(_)) => {
                ListPayload::max_overflow_bytes()
            }
            _ => 0,
        };
        let Ok(completion_charge) = owner_account.reserve_checked(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Envelope>() as u64
                + MessageArguments::overflow_bytes(callback.schema().parameters.len())
                + list_overflow,
            ..Resources::default()
        }) else {
            drop(request_charge);
            self.requests.abort_claim(req_index);
            return (wings_abi::STATUS_REQUEST_REJECTED, 0);
        };

        let pending = Pending {
            owner: owner_pid,
            target: target_pid,
            capability,
            deadline,
            outcome: None,
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: Some(Completion {
                owner_account: owner_account.clone(),
                handler: callback.clone(),
                max_steps: budget,
                charge: completion_charge,
            }),
            _charge: request_charge,
        };
        self.requests.stage_claim(req_index, pending);
        let mut to_enqueue = None;

        let pushed = target_entry.with_mailbox(
            generation,
            self.fast_slot_contention(),
            |target_mb| -> Result<(), u32> {
                if self.run_queues.closed.load(Ordering::Acquire) {
                    return Err(wings_abi::STATUS_CANCELLED);
                }
                if target_mb.is_stopping()
                    || target_mb.is_retired()
                    || owner_mb.is_stopping()
                    || owner_mb.is_retired()
                    || !Arc::ptr_eq(&target_mb.inner.module.inner, &target_module.inner)
                    || target_mb.occupancy_hint() >= target_mb.capacity()
                {
                    return Err(wings_abi::STATUS_REQUEST_REJECTED);
                }
                let local_lists = std::mem::take(&mut lists);
                let mut local_bytes = std::mem::take(&mut bytes);
                if local_bytes
                    .transfer_checked(&target_mb.inner.account)
                    .is_err()
                {
                    return Err(wings_abi::STATUS_REQUEST_REJECTED);
                }
                let Ok(charge_bytes) = target_mb.inner.account.reserve_envelope_raw(
                    std::mem::size_of::<Envelope>() as u64
                        + MessageArguments::overflow_bytes(arguments.as_slice().len())
                        + local_lists.overflow_bytes(),
                ) else {
                    return Err(wings_abi::STATUS_REQUEST_REJECTED);
                };
                let fast_eligible = envelope_fast_eligible(&handler, &local_lists, &local_bytes);
                let key = RequestKey {
                    slot: req_index as u32,
                    generation: req_gen,
                };
                let Ok(message) = Envelope::from_parts(
                    handler.index as u16,
                    fast_eligible,
                    arguments.as_slice(),
                    budget,
                    box_envelope_payload(local_lists, local_bytes),
                    Reply::language(key),
                    charge_bytes,
                    true,
                    false,
                ) else {
                    target_mb
                        .inner
                        .account
                        .release_envelope_raw(u64::from(charge_bytes), 1, false);
                    return Err(wings_abi::STATUS_REQUEST_REJECTED);
                };
                match target_mb.try_push_fast(&self.run_queues.closed, message) {
                    Ok(already_active) => {
                        if !already_active {
                            to_enqueue = Some(target_mb.clone());
                        }
                        Ok(())
                    }
                    Err(FastPushError::MailboxFull) => Err(wings_abi::STATUS_REQUEST_REJECTED),
                    Err(FastPushError::ClosedOrStopped) => {
                        if self.run_queues.closed.load(Ordering::Acquire) {
                            Err(wings_abi::STATUS_CANCELLED)
                        } else {
                            Err(wings_abi::STATUS_REQUEST_REJECTED)
                        }
                    }
                }
            },
        );

        match pushed {
            Some(Ok(())) => {
                if let Some(item) = self.requests.finish_stage(req_index) {
                    self.deliver_ready_completion(worker_index, item);
                }
                self.publish_next_deadline();
                if timeout_ms == 0 {
                    self.drain_due_requests(Instant::now());
                } else if timeout_ms < 50 {
                    WakeSignal::ALL.fire(&self.run_queues.changed);
                }
                if let Some(mb) = to_enqueue {
                    if let Some(w) = worker_index {
                        self.run_queues.enqueue_lifo_pushed(w, mb);
                    } else {
                        self.run_queues.enqueue_fast_pushed(mb);
                    }
                }
                (wings_abi::STATUS_OK, capability)
            }
            Some(Err(status)) => {
                let _ = self.requests.disarm_and_abort(req_index);
                (status, 0)
            }
            None => {
                let _ = self.requests.disarm_and_abort(req_index);
                (wings_abi::STATUS_REQUEST_REJECTED, 0)
            }
        }
    }

    pub(in crate::scheduler) fn try_process_request_or_cancel_fast(
        &self,
        pid: SchedulerPid,
        effect: &mut Option<crate::execution::ProcessEffect>,
        budget: u64,
    ) -> Option<(u32, i64)> {
        if self.run_queues.closed.load(Ordering::Acquire) || self.identity != pid.scheduler {
            return None;
        }
        let op = effect.as_ref()?.operation;
        if matches!(
            op,
            wings_abi::EFFECT_REQUEST | wings_abi::EFFECT_REQUEST_ACTOR
        ) {
            let owner_mb = self.fast_slots.get(pid.slot as usize).and_then(|entry| {
                entry
                    .with_mailbox(pid.generation, self.fast_slot_contention(), |mb| {
                        (!mb.is_stopping() && !mb.is_retired()).then(|| mb.clone())
                    })
                    .flatten()
            })?;
            let eff = effect.take().expect("process effect");
            return Some(self.execute_request_fast(
                None,
                pid,
                &owner_mb,
                eff.operation == wings_abi::EFFECT_REQUEST_ACTOR,
                eff.target,
                eff.handler,
                eff.callback,
                eff.timeout_ms,
                eff.arguments,
                eff.lists,
                eff.bytes,
                budget,
            ));
        }
        if op == wings_abi::EFFECT_CANCEL_REQUEST {
            let eff_ref = effect.as_ref().expect("process effect");
            if !eff_ref.arguments.is_empty() || eff_ref.lists.mask != 0 || eff_ref.bytes.mask != 0 {
                return None;
            }
            let live = self.fast_slots.get(pid.slot as usize).and_then(|entry| {
                entry.with_mailbox(pid.generation, self.fast_slot_contention(), |mb| {
                    !mb.is_stopping() && !mb.is_retired()
                })
            });
            if live == Some(true) {
                let target_cap = eff_ref.target;
                let _ = effect.take();
                return Some(
                    match self.requests.cancel_for_fast_delivery(pid, target_cap) {
                        Ok(maybe_item) => {
                            if let Some(item) = maybe_item {
                                self.deliver_ready_completion(None, item);
                            }
                            self.publish_next_deadline();
                            (wings_abi::STATUS_OK, 0)
                        }
                        Err(_) => (wings_abi::STATUS_REQUEST_REJECTED, 0),
                    },
                );
            }
        }
        None
    }
}
