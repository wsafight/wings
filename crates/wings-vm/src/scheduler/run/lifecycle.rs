use super::*;

pub(super) fn start(
    shared: &Arc<Shared>,
    index: usize,
    mut claim: Claim,
    pool: &StackPool,
    preemption: &PreemptionToken,
    fibers: &mut WorkerFibers,
) -> Option<Running> {
    let pid = claim.mailbox.inner.pid;
    let capability = claim.mailbox.inner.capability();
    if claim.message.fast_eligible() {
        let prepared = match claim.image.attach_trusted_scheduled() {
            Ok(process) => match fibers.prepare(&process, &claim.mailbox.inner.account) {
                Ok(prepared) => {
                    match prepared.into_ready_task(
                        fibers,
                        process,
                        claim.message.handler_index(),
                        claim.message.arguments(),
                        claim.message.max_steps,
                        &claim.mailbox.inner.cancellation,
                        Some(EffectSendTarget::new(
                            shared,
                            &claim.mailbox,
                            capability,
                            index,
                        )),
                    ) {
                        Ok(task) => Ok(task),
                        Err((process, _)) => {
                            claim.image = process.detach();
                            Err(())
                        }
                    }
                }
                Err(_) => {
                    claim.image = process.detach();
                    Err(())
                }
            },
            Err(_) => Err(()),
        };
        return match prepared {
            Ok(task) => {
                let handler = claim.message.handler_index();
                let max_steps = claim.message.max_steps;
                let reply = claim.message.reply;
                let _charge = claim
                    .message
                    .take_charge_handle(&claim.mailbox.inner.account);
                Some(Running {
                    pid,
                    task,
                    mailbox: claim.mailbox,
                    handler,
                    max_steps,
                    reply,
                    snapshot_published: false,
                    _charge,
                })
            }
            Err(()) => {
                rollback_failed_start(shared, index, claim);
                None
            }
        };
    }
    let result = (|| {
        let bound = pool.for_process(&claim.mailbox.inner.account)?;
        let process = claim.image.attach(&bound)?;
        let mut task = ScalarTask::new(process);
        task.enable_effects();
        let handler_index = claim.message.handler_index();
        let max_steps = claim.message.max_steps;
        let mut empty_bytes = BytePayload::default();
        let (args_ref, payload_mut) = claim.message.arguments_and_payload_mut();
        let (lists_ref, bytes_mut) = match payload_mut {
            Some(payload) => (
                payload.lists.as_ref().unwrap_or(ListPayload::empty_ref()),
                payload.bytes.as_mut().unwrap_or(&mut empty_bytes),
            ),
            None => (ListPayload::empty_ref(), &mut empty_bytes),
        };
        match task.start_scheduled(
            handler_index,
            args_ref,
            max_steps,
            || (claim.mailbox.inner.cancellation.clone(), preemption.clone()),
            &bound,
            lists_ref,
            bytes_mut,
        ) {
            Ok(()) => Ok(task),
            Err(error) => {
                claim.image = task.into_process().detach();
                Err(error)
            }
        }
    })();
    match result {
        Ok(task) => {
            let handler = claim.message.handler_index();
            let max_steps = claim.message.max_steps;
            let reply = claim.message.reply;
            let _charge = claim
                .message
                .take_charge_handle(&claim.mailbox.inner.account);
            Some(Running {
                pid,
                task,
                mailbox: claim.mailbox,
                handler,
                max_steps,
                reply,
                snapshot_published: false,
                _charge,
            })
        }
        Err(_) => {
            rollback_failed_start(shared, index, claim);
            None
        }
    }
}

pub(super) fn rollback_failed_start(shared: &Shared, index: usize, claim: Claim) {
    let pid = claim.mailbox.inner.pid;
    let mut state = shared.worker_lock(index, LockPhase::Start);
    shared.run_queues.dec_active(index);
    let closed = state.closed;
    let Ok(actor) = state.actor_mut(shared.identity, pid) else {
        claim
            .message
            .discard(&claim.mailbox.inner.account, &shared.replies);
        drop(claim.mailbox);
        let wake = state.maintain(shared.identity);
        drop(state);
        wake.fire(&shared.run_queues.changed);
        return;
    };
    // A permanently failed process image can never start again — every fiber
    // preparation path rejects it — so retrying the claim would loop forever.
    // Retire the actor like any other failed execution instead of re-enqueue.
    let image_failed = claim.image.is_failed();
    {
        let mut exec = actor.mailbox.exec_lock();
        exec.set_owner(None);
        exec.image = Some(claim.image);
    }
    actor.mailbox.restore(claim.message);
    let mut closed_termination = if closed {
        actor.termination.take()
    } else {
        None
    };
    let failed = actor.stopping || closed || image_failed;
    let detached = failed
        .then(|| shared.fast_slots[pid.slot as usize].detach())
        .flatten();
    let exit_reason = if closed {
        i64::from(wings_abi::STATUS_CANCELLED)
    } else {
        0
    };
    let retired = if failed {
        state.retire_with_reason(shared.identity, pid, exit_reason)
    } else {
        None
    };
    let wake = state
        .finish_enqueue(pid, failed)
        .combine(state.maintain(shared.identity));
    drop(state);
    if let Some(detached) = detached {
        detached.reclaim(shared.fast_slot_contention());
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
            shared.timers.drain_for_target(pid, &mut retired.timers);
            if !retired.timers.is_empty() {
                shared.publish_next_deadline();
            }
        }
        clear_timers(&mut retired.timers);
        clear_monitors(&mut retired.monitors);
        drop(retired.actor);
    }
    drop(claim.mailbox);
    if let Some(mut publisher) = closed_termination.take() {
        publisher.set(SchedulerTermination::Closed);
    }
    wake.fire(&shared.run_queues.changed);
}

pub(super) fn finish(
    shared: &Arc<Shared>,
    index: usize,
    active: Running,
    result: Result<Option<RequestOutcome>, String>,
    allow_continue: bool,
) -> Option<Claim> {
    let Running {
        pid: _,
        task,
        mailbox,
        handler,
        max_steps: _,
        reply,
        snapshot_published: _,
        _charge,
    } = active;
    mailbox.set_live_execution(None);
    let snapshot = task.snapshot();
    let process = task.into_process();
    let (bytes, has_msg, gated) = _charge.into_raw();
    finish_process(
        shared,
        index,
        mailbox,
        process,
        snapshot,
        handler,
        reply,
        (bytes, u64::from(has_msg), gated),
        result,
        allow_continue,
    )
}

/// Commits one completed message and releases ownership. On the healthy
/// non-Language-reply path, ownership release and re-enqueue stay on the
/// per-actor `exec_lock` and per-worker `RunQueues` without touching the
/// global `Mutex<State>`.
#[allow(clippy::too_many_arguments)]
/// Idle-transition housekeeping: when a completed actor drains its mailbox
/// and is not re-enqueued, release the retained execution snapshot (the
/// `Box` would otherwise stay resident for the actor's entire lifetime).
/// A no-op for busy actors and stopping/retired mailboxes.
pub(super) fn hibernate_idle_actor(mailbox: &SharedMailbox) {
    let mut exec = mailbox.exec_lock();
    if exec.owner().is_none() && !exec.retired && mailbox.owner_is_empty() {
        exec.execution = None;
    }
}

/// Commits one completed message and releases ownership. On the healthy
/// non-Language-reply path, ownership release and re-enqueue stay on the
/// per-actor `exec_lock` and per-worker `RunQueues` without touching the
/// global `Mutex<State>`.
#[allow(clippy::too_many_arguments)]
pub(super) fn finish_process(
    shared: &Arc<Shared>,
    index: usize,
    mailbox: SharedMailbox,
    process: ScalarProcess,
    snapshot: Option<ExecutionSnapshot>,
    handler: usize,
    mut reply: Reply,
    raw_charge: (u32, u64, bool),
    result: Result<Option<RequestOutcome>, String>,
    allow_continue: bool,
) -> Option<Claim> {
    let pid = mailbox.inner.pid;
    let committed_state =
        (!process.module().manifest().state.is_reference()).then_some(process.state);
    let mut image = Some(process.detach());
    if result.is_ok() && mailbox.owner_is_empty() {
        if let Some(ref mut detached) = image {
            detached.hibernate_if_expanded();
        }
    }

    // Fast path: healthy completion without actor stop / scheduler close.
    // Both external and language replies complete off global `Mutex<State>`.
    if result.is_ok() && !shared.run_queues.closed.load(Ordering::Acquire) && !mailbox.is_stopping()
    {
        let mut exec = mailbox.exec_lock();
        if !exec.retired
            && !mailbox.is_stopping()
            && !shared.run_queues.closed.load(Ordering::Acquire)
        {
            assert_eq!(exec.owner(), Some(index));
            exec.set_execution(snapshot);
            exec.committed_state = committed_state;
            if allow_continue
                && shared.run_queues.is_empty(index)
                && !mailbox.owner_is_empty()
                && mailbox.front_is_fast()
            {
                if let Some(claim_image) = image.take() {
                    let next_msg = mailbox.pop_for_claim();
                    drop(exec);
                    shared.run_queues.add_completed(index, 1);
                    mailbox.inner.account.release_envelope_raw(
                        u64::from(raw_charge.0),
                        raw_charge.1,
                        raw_charge.2,
                    );
                    if reply.is_some() {
                        let outcome = match result {
                            Ok(Some(value)) => value,
                            _ => RequestOutcome::Failed,
                        };
                        reply.complete_fast(shared, Some(index), outcome);
                    }
                    return Some(Claim {
                        image: claim_image,
                        message: next_msg,
                        mailbox,
                    });
                }
            }
            exec.set_owner(None);
            exec.image = image.take();
            let reenqueued_worker = if !exec.queued && mailbox.release_active_if_empty_owner() {
                exec.queued = true;
                let last_worker = exec.last_worker();
                let slot_index = pid.slot as usize;
                Some(shared.run_queues.select_worker(slot_index, last_worker))
            } else {
                None
            };
            drop(exec);
            shared.run_queues.add_completed(index, 1);
            mailbox.inner.account.release_envelope_raw(
                u64::from(raw_charge.0),
                raw_charge.1,
                raw_charge.2,
            );
            // Reply-before-cleanup: publish the external or language reply as
            // soon as state, metrics, and envelope charge refund are committed,
            // before active-count decrement and mailbox re-enqueue/drop.
            if reply.is_some() {
                let outcome = match result {
                    Ok(Some(value)) => value,
                    _ => RequestOutcome::Failed,
                };
                reply.complete_fast(shared, Some(index), outcome);
            }
            shared.run_queues.dec_active(index);
            if let Some(worker) = reenqueued_worker {
                shared.run_queues.push_and_wake(worker, mailbox);
            } else {
                hibernate_idle_actor(&mailbox);
                drop(mailbox);
            }
            return None;
        }
    }

    let byte_state = result
        .is_err()
        .then(|| image.as_ref().and_then(|image| image.byte_state_snapshot()))
        .flatten();
    let mut state = shared.worker_lock(index, LockPhase::Finish);
    let closed = state.closed;
    let failed = result.is_err()
        || closed
        || state
            .actor(shared.identity, pid)
            .map_or(true, |actor| actor.stopping);
    // Fused continuation: keep `exec.owner()` and pop the next fast message in
    // the same critical section instead of re-linking the ready queue.
    let continuation = if !failed && allow_continue && shared.run_queues.is_empty(index) {
        let exec = mailbox.exec_lock();
        debug_assert_eq!(exec.owner(), Some(index));
        if !mailbox.is_stopping() && mailbox.queued() > 0 && mailbox.front_is_fast() {
            let next_msg = mailbox.pop_for_claim();
            drop(exec);
            Some(next_msg)
        } else {
            None
        }
    } else {
        None
    };
    let exit_reason;
    let mut termination = None;
    let mut detached = None;
    let diagnostic;
    let release;
    {
        let actor = state
            .actor_mut(shared.identity, pid)
            .expect("finishing actor");
        let mut exec = actor.mailbox.exec_lock();
        assert_eq!(exec.owner(), Some(index));
        exit_reason = if closed {
            i64::from(wings_abi::STATUS_CANCELLED)
        } else if actor.stopping {
            0
        } else if result.is_err() {
            snapshot
                .and_then(|execution| execution.fault)
                .map_or(i64::from(wings_abi::STATUS_INVALID_CONTROL), |fault| {
                    fault.exit_code()
                })
        } else {
            0
        };
        diagnostic = if result.is_err() && !actor.stopping && !closed {
            let name = &actor.module().manifest().handlers[handler].name;
            let mut handler_name = [0; 256];
            let mut copy_len = name.len().min(handler_name.len());
            while copy_len > 0 && !name.is_char_boundary(copy_len) {
                copy_len -= 1;
            }
            handler_name[..copy_len].copy_from_slice(&name.as_bytes()[..copy_len]);
            let reason_text = result.as_ref().err().cloned().unwrap_or_default();
            let (fault, steps_consumed, max_steps, heap_allocated, heap_collections) =
                match snapshot {
                    Some(exec_snap) => (
                        exec_snap.fault,
                        exec_snap
                            .max_steps
                            .saturating_sub(exec_snap.remaining_steps),
                        exec_snap.max_steps,
                        exec_snap.heap.map(|h| h.allocated),
                        exec_snap.heap.map(|h| h.collections),
                    ),
                    None => (None, 0, 0, None, None),
                };
            shared.fault_log.record(crate::FaultReport::new(
                pid.slot,
                pid.generation,
                actor.module().manifest().process.clone(),
                Some(name.clone()),
                reason_text,
                fault,
                steps_consumed,
                max_steps,
                heap_allocated,
                heap_collections,
                shared.run_queues.elapsed_ms(),
            ));
            shared.run_queues.inc_failed(index);
            Some(SchedulerExitSnapshot {
                pid,
                worker: index,
                reason: snapshot
                    .and_then(|execution| execution.fault)
                    .map(SchedulerExitReason::Managed)
                    .unwrap_or(SchedulerExitReason::ExecutionControl),
                execution: snapshot,
                state_type: actor.module().manifest().state,
                committed_state,
                byte_state,
                queued: actor.mailbox.queued(),
                resources_before_cleanup: actor.account().used(),
                handler: handler_name,
                handler_len: copy_len,
            })
        } else {
            None
        };
        release = continuation.is_none();
        exec.set_execution(snapshot);
        exec.committed_state = committed_state;
        if release {
            exec.set_owner(None);
            exec.image = image.take();
        }
        drop(exec);
        if failed {
            detached = shared.fast_slots[pid.slot as usize].detach();
            termination = actor.termination.take().map(|publisher| {
                (
                    publisher,
                    if closed {
                        SchedulerTermination::Closed
                    } else if let Some(diagnostic) = diagnostic {
                        SchedulerTermination::Failed(diagnostic)
                    } else {
                        SchedulerTermination::Stopped
                    },
                )
            });
        }
    }
    let mut deferred_charge = Some(raw_charge);
    if failed {
        if let Some((bytes, msgs, gated)) = deferred_charge.take() {
            mailbox
                .inner
                .account
                .release_envelope_raw(u64::from(bytes), msgs, gated);
        }
    } else {
        shared.run_queues.add_completed(index, 1);
    }
    if let Some(diagnostic) = diagnostic {
        state.last_exit = Some(diagnostic);
    }
    let outcome = match result {
        Ok(Some(value)) if !failed => value,
        _ => RequestOutcome::Failed,
    };
    let mut external_reply = None;
    if let Some((slot, generation)) = reply.take_external_parts() {
        external_reply = Some((slot, generation, outcome));
    } else if let Some(key) = reply.take_language() {
        state.finish(key, outcome);
    }
    let retired = if failed {
        state.retire_with_reason(shared.identity, pid, exit_reason)
    } else {
        None
    };
    let wake = if continuation.is_some() {
        state.maintain(shared.identity)
    } else {
        state
            .finish_enqueue(pid, failed)
            .combine(state.maintain(shared.identity))
    };
    drop(state);
    if let Some((bytes, msgs, gated)) = deferred_charge.take() {
        mailbox
            .inner
            .account
            .release_envelope_raw(u64::from(bytes), msgs, gated);
    }
    if let Some(detached) = detached {
        detached.reclaim(shared.fast_slot_contention());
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
            shared.timers.drain_for_target(pid, &mut retired.timers);
            if !retired.timers.is_empty() {
                shared.publish_next_deadline();
            }
        }
        clear_timers(&mut retired.timers);
        clear_monitors(&mut retired.monitors);
        drop(retired.actor);
    }
    let continued = continuation.and_then(|message| {
        image.take().map(|claim_image| Claim {
            image: claim_image,
            message,
            mailbox: mailbox.clone(),
        })
    });
    if !failed && continued.is_none() {
        hibernate_idle_actor(&mailbox);
    }
    drop(mailbox);
    if let Some((slot, generation, outcome)) = external_reply {
        // Failed and stopping actors reach this delayed completion path.
        // Keep its phase ordering identical to the healthy fast path.
        shared.replies.record_trace(
            slot,
            generation,
            crate::request_trace::PHASE_REPLY_PUBLISH,
            Some(index),
            0,
        );
        shared.replies.complete(slot, generation, outcome);
    }
    if let Some((mut publisher, reason)) = termination {
        publisher.set(reason);
    }
    if release {
        shared.run_queues.dec_active(index);
    }
    wake.fire(&shared.run_queues.changed);
    continued
}
