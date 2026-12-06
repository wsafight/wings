use super::*;

struct BatchTimerGuard<'a>(&'a SharedTimerHandle);

impl Drop for BatchTimerGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.disarm();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_fast_claim(
    shared: &Arc<Shared>,
    index: usize,
    mut claim: Claim,
    pool: &StackPool,
    timer: &SharedTimerHandle,
    fibers: &mut WorkerFibers,
    local: &mut VecDeque<Running>,
    yield_observed: bool,
    max_batch: usize,
) -> (bool, Option<Claim>) {
    let mut process = match claim.image.attach_trusted_scheduled() {
        Ok(process) => process,
        Err(_) => {
            if let Some(prepared) = claim.fused_direct.take() {
                prepared.release(fibers);
            }
            rollback_failed_start(shared, index, claim);
            return (false, None);
        }
    };
    let mailbox = claim.mailbox;
    let pid = mailbox.inner.pid;
    let capability = mailbox.inner.capability;
    let mut inline: Option<EffectSendTarget> = None;
    let mut cached_direct = claim.fused_direct;
    let mut batch_ctx = crate::execution::DirectBatchContext::new();
    let mut current_message = Some(claim.message);
    let mut prechecked_direct = claim.prechecked_direct;
    // Envelope charges of messages that complete inside this batch are accumulated
    // in stack registers and released in one call when the batch ends.
    let mut batch_bytes: u64 = 0;
    let mut batch_msgs: u64 = 0;
    let mut batch_gated = false;
    let _batch_timer = BatchTimerGuard(timer);
    let mut batch_completed: u64 = 0;
    // `closed` only transitions once; hoisting the load out of the batch loop
    // lets a closed scheduler finish the current batch (bounded by
    // `max_batch`) before the worker unwinds through `finish_process`.
    let scheduler_open = !shared.run_queues.closed.load(Ordering::Acquire);
    for batch_step in 0..max_batch {
        let Some(mut message) = current_message.take() else {
            break;
        };
        // The direct gate is re-checked for every message — including the
        // first, which may carry a `fused_direct` lease from the claim —
        // unless `try_pop_batch_fast_with` already verified `can_run_direct`
        // with an active `cached_direct` lease and skipped the `claimed` RMW.
        let flush_batch = |batch_bytes: &mut u64,
                           batch_msgs: &mut u64,
                           batch_gated: &mut bool,
                           batch_completed: &mut u64| {
            if *batch_completed > 0 {
                shared.run_queues.add_completed(index, *batch_completed);
                *batch_completed = 0;
            }
            if *batch_bytes != 0 || *batch_msgs != 0 {
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(*batch_bytes, *batch_msgs, *batch_gated);
                *batch_bytes = 0;
                *batch_msgs = 0;
                *batch_gated = false;
            }
        };
        let run_direct = if prechecked_direct {
            true
        } else if fibers.can_run_direct(
            &process,
            message.handler_index(),
            message.max_steps,
            shared.config.slice_steps,
            yield_observed,
        ) {
            if cached_direct.is_none() {
                match fibers.prepare_direct(&process, &mailbox.inner.account) {
                    Ok(prepared) => cached_direct = Some(prepared),
                    Err(_) => {
                        flush_batch(
                            &mut batch_bytes,
                            &mut batch_msgs,
                            &mut batch_gated,
                            &mut batch_completed,
                        );
                        rollback_failed_start(
                            shared,
                            index,
                            Claim {
                                image: process.detach(),
                                message,
                                mailbox,
                                fused_direct: None,
                                prechecked_direct: false,
                            },
                        );
                        return (batch_step > 0, None);
                    }
                }
            }
            true
        } else {
            if let Some(prepared) = cached_direct.take() {
                prepared.release(fibers);
            }
            false
        };

        let step = if let Some(direct) = run_direct.then_some(cached_direct.as_ref()).flatten() {
            // Claim → handler start: the message stops counting against
            // admission capacity only now, matching the old `in_flight`
            // reservation released by `mark_started`. Pre-checked batch
            // messages bypassed the `claimed` increment entirely.
            if !prechecked_direct {
                mailbox.mark_started();
            }
            prechecked_direct = false;
            let handler = message.handler_index();
            let max_steps = message.max_steps;
            let reply = message.reply;
            let raw_charge = message.take_charge();
            let direct_inline = process.module.direct_uses_inline_effects(handler).then(|| {
                &*inline.get_or_insert_with(|| {
                    EffectSendTarget::new(shared, &mailbox, capability, index)
                })
            });
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            let (next_process, snapshot, result) = direct.run(
                process,
                handler,
                message.arguments(),
                max_steps,
                shared.config.slice_steps,
                &mailbox.inner.cancellation,
                direct_inline,
                &mut batch_ctx,
            );
            let returned_at = started_at.map(|_| Instant::now());
            (
                Ok((next_process, snapshot, result)),
                handler,
                max_steps,
                reply,
                raw_charge,
                started_at,
                returned_at,
            )
        } else {
            batch_ctx.invalidate();
            let prepared = match fibers.prepare(&process, &mailbox.inner.account) {
                Ok(prepared) => prepared,
                Err(_) => {
                    flush_batch(
                        &mut batch_bytes,
                        &mut batch_msgs,
                        &mut batch_gated,
                        &mut batch_completed,
                    );
                    rollback_failed_start(
                        shared,
                        index,
                        Claim {
                            image: process.detach(),
                            message,
                            mailbox,
                            fused_direct: None,
                            prechecked_direct: false,
                        },
                    );
                    return (batch_step > 0, None);
                }
            };
            let inline_target = inline
                .get_or_insert_with(|| EffectSendTarget::new(shared, &mailbox, capability, index));
            let handler = message.handler_index();
            let max_steps = message.max_steps;
            let reply = message.reply;
            let raw_charge = message.take_charge();
            mailbox.mark_started();
            let arm_result = if yield_observed {
                timer.arm_after(shared.config.quantum)
            } else {
                timer.ensure_armed_for_batch(shared.config.quantum)
            };
            if arm_result.is_err() {
                drop(prepared);
                flush_batch(
                    &mut batch_bytes,
                    &mut batch_msgs,
                    &mut batch_gated,
                    &mut batch_completed,
                );
                finish_process(
                    shared,
                    index,
                    mailbox,
                    process,
                    None,
                    handler,
                    reply,
                    raw_charge,
                    Err(crate::VmError::TimerFailure.into()),
                    false,
                );
                return (true, None);
            }
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            let outcome = prepared.run_first_slice(
                fibers,
                process,
                handler,
                message.arguments(),
                max_steps,
                shared.config.slice_steps,
                &mailbox.inner.cancellation,
                Some(inline_target.clone()),
            );
            let returned_at = started_at.map(|_| Instant::now());
            if yield_observed {
                timer.disarm();
            }
            (
                outcome,
                handler,
                max_steps,
                reply,
                raw_charge,
                started_at,
                returned_at,
            )
        };

        let (step_result, handler, max_steps, mut reply, raw_charge, started_at, returned_at) =
            step;

        match step_result {
            Ok((next_process, mut snapshot, result)) => {
                process = next_process;
                if let (Some(started_at), Some(returned_at)) = (started_at, returned_at) {
                    shared.slice_observations[index].record(
                        pid,
                        index,
                        started_at,
                        returned_at,
                        &result,
                    );
                }
                if let Some(observer) = shared.observations.get(index) {
                    observer.record(pid, index);
                }
                let mapped = map_outcome(result);
                if batch_step + 1 < max_batch && mapped.is_ok() && !timer.preemption_triggered() {
                    // Sibling pressure only counts actors queued for *this*
                    // worker; the global bit merely signals pending request
                    // completions and must not suppress batching.
                    let sibling_ready = !shared.run_queues.is_empty(index);
                    let can_batch_fast =
                        scheduler_open && (!sibling_ready || batch_step < SIBLING_BATCH_THRESHOLD);
                    let fast_threshold = if sibling_ready {
                        SIBLING_BATCH_THRESHOLD
                    } else {
                        1
                    };
                    if let Some((next_msg, direct)) = can_batch_fast
                        .then(|| {
                            let has_direct_lease = cached_direct.is_some();
                            mailbox.try_pop_batch_fast_with(fast_threshold, |front| {
                                has_direct_lease
                                    && fibers.can_run_direct(
                                        &process,
                                        front.handler_index(),
                                        front.max_steps,
                                        shared.config.slice_steps,
                                        yield_observed,
                                    )
                            })
                        })
                        .flatten()
                    {
                        if reply.is_some() {
                            if raw_charge.0 != 0 || raw_charge.1 != 0 {
                                mailbox.inner.account.release_envelope_raw(
                                    u64::from(raw_charge.0),
                                    raw_charge.1,
                                    raw_charge.2,
                                );
                            }
                            let outcome = match mapped {
                                Ok(Some(value)) => value,
                                _ => RequestOutcome::Failed,
                            };
                            reply.complete_fast(shared, Some(index), outcome);
                        } else {
                            batch_bytes += u64::from(raw_charge.0);
                            batch_msgs += raw_charge.1;
                            batch_gated |= raw_charge.2;
                        }
                        batch_completed += 1;
                        prechecked_direct = direct;
                        current_message = Some(next_msg);
                        continue;
                    }

                    // Fused finish + claim for a non-empty mailbox: when
                    // replying to an in-VM `ask` (Language reply) or when no
                    // sibling is ready, keep ownership and pop the next message
                    // in place without touching `Mutex<State>`.
                    let can_fuse = scheduler_open
                        && (!sibling_ready || reply.is_language())
                        && !mailbox.is_stopping()
                        && mailbox.count() > 0
                        && mailbox.front_is_fast();
                    if can_fuse
                        && !shared.run_queues.closed.load(Ordering::Acquire)
                        && (!sibling_ready || reply.is_language())
                        && !mailbox.is_stopping()
                        && mailbox.count() > 0
                    {
                        let committed_state = (!process.module().manifest().state.is_reference())
                            .then_some(process.state);
                        let next_msg = mailbox.pop_for_claim();
                        if snapshot.heap.is_none() {
                            snapshot.heap = process.heap_stats();
                        }
                        {
                            let mut exec = mailbox.exec_lock();
                            exec.set_execution(Some(snapshot));
                            exec.committed_state = committed_state;
                        }
                        if reply.is_some() {
                            if raw_charge.0 != 0 || raw_charge.1 != 0 {
                                mailbox.inner.account.release_envelope_raw(
                                    u64::from(raw_charge.0),
                                    raw_charge.1,
                                    raw_charge.2,
                                );
                            }
                            let outcome = match mapped {
                                Ok(Some(value)) => value,
                                _ => RequestOutcome::Failed,
                            };
                            reply.complete_fast(shared, Some(index), outcome);
                        } else {
                            batch_bytes += u64::from(raw_charge.0);
                            batch_msgs += raw_charge.1;
                            batch_gated |= raw_charge.2;
                        }
                        batch_completed += 1;
                        current_message = Some(next_msg);
                        continue;
                    }
                }
                if batch_completed > 0 {
                    shared.run_queues.add_completed(index, batch_completed);
                }
                if let Some(prepared) = cached_direct.take() {
                    prepared.release(fibers);
                }
                drop(inline);
                // Refund accumulated envelope charges from earlier messages in this
                // batch before `finish_process` publishes the final reply so a
                // woken caller observes zero residual message charge.
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(batch_bytes, batch_msgs, batch_gated);
                // Suspended work in `local` must interleave with the hot
                // actor, so only fuse when no older task is queued behind it.
                if snapshot.heap.is_none() {
                    snapshot.heap = process.heap_stats();
                }
                let continued = finish_process(
                    shared,
                    index,
                    mailbox,
                    process,
                    Some(snapshot),
                    handler,
                    reply,
                    raw_charge,
                    mapped,
                    local.is_empty(),
                );
                return (true, continued);
            }
            Err(boxed_task) => {
                if batch_completed > 0 {
                    shared.run_queues.add_completed(index, batch_completed);
                }
                mailbox
                    .inner
                    .account
                    .release_envelope_raw(batch_bytes, batch_msgs, batch_gated);
                let mut task = *boxed_task;
                if let (Some(started_at), Some(returned_at)) = (started_at, returned_at) {
                    let suspended_status = Ok(ExecutionStatus::Suspended);
                    shared.slice_observations[index].record(
                        pid,
                        index,
                        started_at,
                        returned_at,
                        &suspended_status,
                    );
                }
                if let Some(observer) = shared.observations.get(index) {
                    observer.record(pid, index);
                }
                if let Some(effect) = task.take_effect() {
                    if effect.operation == wings_abi::EFFECT_HOSTCALL {
                        match shared.execute_hostcall(pid, effect) {
                            Ok(bytes) => {
                                task.acknowledge_effect_bytes(wings_abi::STATUS_OK, bytes);
                            }
                            Err(status) => task.acknowledge_effect(status, 0),
                        }
                    } else {
                        let (status, value) = shared.effect(pid, effect, max_steps, pool);
                        task.acknowledge_effect(status, value);
                    }
                }
                let snapshot = task.snapshot();
                mailbox.set_live_execution(snapshot);
                mailbox.exec_lock().set_execution(snapshot);
                let charge = crate::resources::EnvelopeCharge::from_raw(
                    &mailbox.inner.account,
                    raw_charge.0,
                    raw_charge.1 != 0,
                    raw_charge.2,
                );
                local.push_back(Running {
                    pid,
                    task,
                    mailbox,
                    handler,
                    max_steps,
                    reply,
                    snapshot_published: true,
                    _charge: charge,
                });
                return (true, None);
            }
        }
    }
    unreachable!("batch loop exits via finish_process or suspension")
}
