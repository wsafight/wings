mod fast;
mod lifecycle;

use fast::run_fast_claim;
use lifecycle::{finish, finish_process, rollback_failed_start, start};

use super::locks::LockPhase;
use super::ready::{WAKE_GLOBAL_BIT, WakeSignal};
use super::*;
use crate::execution::{PreparedDirect, WorkerFibers};
use crate::timer::DeadlineTimer;
use crate::{ExecutionStatus, PreemptionToken, RequestOutcome, ScalarProcess, ScalarTask};
use std::collections::VecDeque;

const MIN_SPIN_WINDOW: Duration = Duration::from_micros(25);
const INITIAL_SPIN_WINDOW: Duration = Duration::from_micros(60);
const PEER_SPIN_WINDOW: Duration = Duration::from_micros(40);
const MAX_SOLO_SPIN_WINDOW: Duration = Duration::from_micros(1500);
const SOLO_SPIN_GROW_STEP: Duration = Duration::from_micros(250);
const SOLO_SPIN_DECAY_IDLE: Duration = Duration::from_micros(3000);
const IDLE_PARK_TIMEOUT: Duration = Duration::from_millis(50);
const SIBLING_BATCH_THRESHOLD: usize = 4;
const MAX_BACKLOG_BATCH: usize = 64;

pub(super) struct Running {
    pid: SchedulerPid,
    task: ScalarTask,
    mailbox: SharedMailbox,
    handler: usize,
    max_steps: u64,
    reply: Reply,
    snapshot_published: bool,
    _charge: crate::resources::EnvelopeCharge,
}

struct Claim {
    image: DetachedProcess,
    message: Envelope,
    mailbox: SharedMailbox,
    fused_direct: Option<PreparedDirect>,
    prechecked_direct: bool,
}

pub(super) struct AcquiredActor {
    pub(super) image: DetachedProcess,
    pub(super) mailbox: SharedMailbox,
}

struct WorkerExit(Arc<Shared>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn map_outcome(result: Result<ExecutionStatus, String>) -> Result<Option<RequestOutcome>, String> {
    match result {
        Ok(ExecutionStatus::Suspended) => unreachable!(),
        Ok(ExecutionStatus::Complete(reply)) => Ok(reply.map(RequestOutcome::Reply)),
        Ok(ExecutionStatus::CompleteList(reply)) => Ok(Some(RequestOutcome::ReplyList(reply))),
        Ok(ExecutionStatus::CompleteBytes(reply)) => Ok(Some(RequestOutcome::ReplyBytes(reply))),
        Ok(ExecutionStatus::CompleteString(reply)) => Ok(Some(RequestOutcome::ReplyString(reply))),
        Ok(ExecutionStatus::CompleteRecord(reply)) => Ok(Some(RequestOutcome::ReplyRecord(reply))),
        Err(error) => Err(error),
    }
}

fn complete_external(publisher: ReplyPublisher, outcome: RequestOutcome) {
    match outcome {
        RequestOutcome::Reply(value) => publisher.complete(value),
        RequestOutcome::ReplyList(value) => publisher.complete_list(value),
        RequestOutcome::ReplyBytes(value) => publisher.complete_bytes(value),
        RequestOutcome::ReplyString(value) => publisher.complete_string(value),
        RequestOutcome::ReplyRecord(value) => publisher.complete_record(value),
        _ => drop(publisher),
    }
}

pub(super) fn worker(
    shared: Arc<Shared>,
    index: usize,
    ready: mpsc::SyncSender<Result<(), String>>,
    stack_check: fn(usize) -> Result<(), &'static str>,
) {
    let _cpu = shared
        .lock_observations
        .get(index)
        .map(|observer| observer.cpu.begin());
    let _exit = WorkerExit(shared.clone());
    let preemption = shared
        .observations
        .get(index)
        .map(|observer| observer.token.clone())
        .unwrap_or_default();
    let setup = (|| {
        stack_check(THREAD_STACK + 65536)?;
        let native_stack_limit = crate::native_stack::current_managed_limit()?;
        shared.run_queues.changed.register(index);
        let pool = StackPool::new_on_demand(
            &shared.tenant,
            shared.config.capacity,
            2.min(shared.config.capacity),
        )?;
        let timer = DeadlineTimer::new(&shared.tenant, &preemption)?;
        let initial_local_cap = shared.config.capacity.min(64);
        let mut local = VecDeque::new();
        local
            .try_reserve_exact(initial_local_cap)
            .map_err(|_| "scheduler active queue allocation failed")?;
        if local.capacity() != initial_local_cap {
            return Err("allocator changed scheduler active queue capacity".into());
        }
        let fibers = WorkerFibers::new(&pool, &preemption, native_stack_limit);
        Ok::<_, String>((pool, timer, local, fibers))
    })();
    let (pool, timer, mut local, mut fibers): (_, _, VecDeque<Running>, _) = match setup {
        Ok(value) => {
            let _ = ready.send(Ok(()));
            value
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    // `hot` marks that work ran since the last park attempt; the spin deadline
    // is computed lazily when the loop actually goes idle so the per-message
    // path does not pay a clock read. `spin_window` adapts BEAM-style between
    // `MIN_SPIN_WINDOW` (idle) and `MAX_SPIN_WINDOW` (steady medium traffic).
    let mut hot = false;
    let mut spin_window = INITIAL_SPIN_WINDOW;
    // A `finish_process` fused continuation carries the already-claimed next
    // message for the same actor; it is dispatched before touching the state
    // lock on the next iteration.
    let mut pending_claim: Option<Claim> = None;
    // Strict 1:1 interleaving between suspended tasks in `local` and newly
    // ready actors in `run_queues[index]`: after running a `run_queues` claim
    // while `local` is non-empty, `prefer_local` forces the next turn to serve
    // `local.pop_front()` so an unbounded fast-message stream can never starve
    // suspended tasks, while newly woken interactive actors wait at most one
    // slice instead of an entire round of `local.len()` slices.
    let mut prefer_local = false;
    let watch = (1u32 << index) | WAKE_GLOBAL_BIT;
    let yield_observed = !shared.observations.is_empty();
    loop {
        let had_local = !local.is_empty();
        if !had_local {
            prefer_local = false;
        } else if prefer_local && pending_claim.is_none() {
            let mask = shared.run_queues.ready_mask.load(Ordering::Acquire);
            let timer_due = shared.run_queues.timer_due();
            let closed = shared.run_queues.closed.load(Ordering::Acquire);
            if closed || (mask & WAKE_GLOBAL_BIT) != 0 || timer_due {
                let (wake, should_exit) = {
                    let mut state = shared.worker_lock(index, LockPhase::Claim);
                    let wake = state.maintain(shared.identity);
                    let should_exit = state.closed && local.is_empty();
                    shared.publish_signal(&mut state);
                    (wake, should_exit)
                };
                wake.fire(&shared.run_queues.changed);
                if should_exit {
                    break;
                }
            }
            if let Some(active) = local.pop_front() {
                let allow_continue = local.is_empty() && shared.run_queues.local_len(index) == 0;
                if let Some(fused) = run_active_slice(
                    &shared,
                    index,
                    active,
                    &pool,
                    &timer,
                    &mut fibers,
                    &mut local,
                    allow_continue,
                ) {
                    pending_claim = Some(fused);
                }
                prefer_local = false;
                hot = true;
                continue;
            }
        }
        let (mut claim, wake, should_exit) = if let Some(mut fused) = pending_claim.take() {
            // A fused continuation skips the lock entirely; the only state
            // maintenance needed is deferred until the next real acquisition.
            if fibers.can_run_direct_image_index(
                &fused.mailbox.inner.module,
                &fused.image,
                fused.message.handler_index(),
                fused.message.max_steps,
                shared.config.slice_steps,
                yield_observed,
            ) {
                fused.fused_direct = fibers
                    .prepare_direct_account(fused.image.is_failed(), &fused.mailbox.inner.account)
                    .ok();
            }
            (Some(fused), WakeSignal::NONE, false)
        } else {
            let mask = shared.run_queues.ready_mask.load(Ordering::Acquire);
            let timer_due = shared.run_queues.timer_due();
            let can_steal = (mask & !watch) != 0 && shared.run_queues.has_stealable(index);
            if !had_local
                && hot
                && shared.run_queues.is_empty(index)
                && (mask & watch) == 0
                && !can_steal
                && !timer_due
            {
                // Nothing is queued for this worker and no global maintenance bit
                // is set. Skip the empty `Claim` lock and go straight into the
                // bounded hot spin; if the spin expires without work, `hot` clears
                // and the park path checks timers and shutdown under the lock.
                (None, WakeSignal::NONE, false)
            } else {
                let closed = shared.run_queues.closed.load(Ordering::Acquire);
                let (acquired, wake, should_exit) =
                    if !closed && (mask & WAKE_GLOBAL_BIT) == 0 && !timer_due {
                        // BEAM-style per-worker run-queue claim with work stealing:
                        // pop from this worker's queue or steal from a congested peer
                        // without touching the global mutex.
                        (
                            shared.run_queues.claim_or_steal(index),
                            WakeSignal::NONE,
                            false,
                        )
                    } else {
                        let (wake, closed_now, should_exit) = {
                            let mut state = shared.worker_lock(index, LockPhase::Claim);
                            let wake = state.maintain(shared.identity);
                            let closed_now = state.closed;
                            let should_exit = closed_now && local.is_empty();
                            shared.publish_signal(&mut state);
                            (wake, closed_now, should_exit)
                        };
                        let acquired = if closed_now {
                            None
                        } else {
                            shared.run_queues.claim_or_steal(index)
                        };
                        (acquired, wake, should_exit)
                    };
                // Pop from the lock-free mailbox, check direct eligibility, and
                // reserve the direct lease *after* claiming ownership: once
                // `exec.owner = Some(index)` is published, this worker is the
                // exclusive consumer of `mailbox`.
                let claim = acquired.map(|acquired| {
                    let (message, fused_direct) = acquired.mailbox.pop_for_claim_direct(|front| {
                        if fibers.can_run_direct_image_index(
                            &acquired.mailbox.inner.module,
                            &acquired.image,
                            front.handler_index(),
                            front.max_steps,
                            shared.config.slice_steps,
                            yield_observed,
                        ) {
                            fibers
                                .prepare_direct_account(
                                    acquired.image.is_failed(),
                                    &acquired.mailbox.inner.account,
                                )
                                .ok()
                        } else {
                            None
                        }
                    });
                    let prechecked_direct = fused_direct.is_some();
                    Claim {
                        image: acquired.image,
                        message,
                        mailbox: acquired.mailbox,
                        fused_direct,
                        prechecked_direct,
                    }
                });
                (claim, wake, should_exit)
            }
        };
        wake.fire(&shared.run_queues.changed);
        if should_exit {
            break;
        }
        let attempted = claim.is_some();
        if let Some(fast_claim) =
            claim.take_if(|claim| claim.fused_direct.is_some() || claim.message.fast_eligible)
        {
            let max_batch = if had_local { 1 } else { MAX_BACKLOG_BATCH };
            let (progressed, continued) = run_fast_claim(
                &shared,
                index,
                fast_claim,
                &pool,
                &timer,
                &mut fibers,
                &mut local,
                yield_observed,
                max_batch,
            );
            pending_claim = continued;
            if had_local {
                prefer_local = true;
                hot = true;
                continue;
            }
            if !local.is_empty() {
                prefer_local = false;
                hot = true;
                continue;
            }
            if progressed {
                hot = true;
                continue;
            }
        } else {
            let next_active = match claim {
                Some(claim) => {
                    let started = start(&shared, index, claim, &pool, &preemption, &mut fibers);
                    if had_local {
                        if let Some(started) = started {
                            assert!(local.len() < shared.config.capacity);
                            local.push_back(started);
                        }
                        prefer_local = true;
                        hot = true;
                        continue;
                    }
                    started
                }
                None => {
                    prefer_local = false;
                    local.pop_front()
                }
            };
            if let Some(active) = next_active {
                let allow_continue = pending_claim.is_none()
                    && local.is_empty()
                    && shared.run_queues.local_len(index) == 0;
                if let Some(fused) = run_active_slice(
                    &shared,
                    index,
                    active,
                    &pool,
                    &timer,
                    &mut fibers,
                    &mut local,
                    allow_continue,
                ) {
                    pending_claim = Some(fused);
                }
                prefer_local = false;
                hot = true;
                continue;
            }
        }
        let bit = 1u32 << index;
        if !attempted && hot {
            let mut solo = shared.run_queues.is_solo_awake(index);
            let spin_start = Instant::now();
            let window = if solo {
                spin_window
            } else {
                PEER_SPIN_WINDOW.min(spin_window)
            };
            let Some(mut spin_deadline) = spin_start.checked_add(window) else {
                hot = false;
                continue;
            };
            let has_work = || {
                !shared.run_queues.is_empty(index)
                    || {
                        let m = shared.run_queues.ready_mask.load(Ordering::Acquire);
                        (m & bit) != 0
                            || ((m & !watch) != 0 && shared.run_queues.has_stealable(index))
                    }
                    || shared.run_queues.timer_due()
            };
            let mut backoff = super::locks::Backoff::new();
            while !has_work() {
                for _ in 0..8 {
                    if has_work() {
                        break;
                    }
                    backoff.spin();
                }
                if has_work() {
                    break;
                }
                let now = Instant::now();
                if solo && !shared.run_queues.is_solo_awake(index) {
                    solo = false;
                    if let Some(peer_deadline) = spin_start.checked_add(PEER_SPIN_WINDOW) {
                        spin_deadline = spin_deadline.min(peer_deadline);
                    }
                }
                if now >= spin_deadline {
                    hot = false;
                    break;
                }
            }
            if has_work() {
                continue;
            }
        }
        shared.run_queues.changed.mark_parked(bit);
        let (should_break, sleep_duration) = if !attempted
            && (!shared.run_queues.is_empty_seqcst(index)
                || shared.run_queues.ready_mask.load(Ordering::SeqCst) & bit != 0
                || shared.run_queues.has_stealable(index))
        {
            (false, None)
        } else if !shared.run_queues.closed.load(Ordering::SeqCst) {
            match shared.run_queues.next_timer_wait(IDLE_PARK_TIMEOUT) {
                Some(wait) => (false, Some(wait)),
                None => (false, None),
            }
        } else {
            let mut state = shared.lock();
            if state.closed && local.is_empty() {
                shared.publish_signal(&mut state);
                (true, None)
            } else {
                let sleep = state
                    .should_park(index, false, attempted)
                    .then(|| state.next_park_timeout(IDLE_PARK_TIMEOUT));
                shared.publish_signal(&mut state);
                (false, sleep)
            }
        };
        if should_break {
            shared.run_queues.changed.clear_parked(bit);
            break;
        }
        if let Some(mut duration) = sleep_duration.filter(|d| !d.is_zero()) {
            let park_start = Instant::now();
            loop {
                std::thread::park_timeout(duration);
                let woke_for_work = !shared.run_queues.is_empty(index)
                    || (shared.run_queues.ready_mask.load(Ordering::Acquire) & watch) != 0
                    || shared.run_queues.has_stealable(index)
                    || shared.run_queues.timer_due()
                    || shared.run_queues.closed.load(Ordering::Acquire);
                if woke_for_work || attempted {
                    let parked = park_start.elapsed();
                    if woke_for_work && parked < MAX_SOLO_SPIN_WINDOW {
                        spin_window = spin_window
                            .saturating_add(SOLO_SPIN_GROW_STEP)
                            .min(MAX_SOLO_SPIN_WINDOW);
                    } else if parked >= SOLO_SPIN_DECAY_IDLE {
                        spin_window = (spin_window / 2).max(MIN_SPIN_WINDOW);
                    }
                    break;
                }
                // Fallback timeout with no work: decay spin window and stay
                // parked without clearing `parked_mask` so we never disturb a
                // solo-awake sibling worker.
                spin_window = (spin_window / 2).max(MIN_SPIN_WINDOW);
                match shared.run_queues.next_timer_wait(IDLE_PARK_TIMEOUT) {
                    Some(next) if !next.is_zero() => duration = next,
                    _ => break,
                }
            }
        }
        shared.run_queues.changed.clear_parked(bit);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_active_slice(
    shared: &Arc<Shared>,
    index: usize,
    mut active: Running,
    pool: &StackPool,
    timer: &DeadlineTimer,
    fibers: &mut WorkerFibers,
    local: &mut VecDeque<Running>,
    allow_continue: bool,
) -> Option<Claim> {
    match timer.arm_after(shared.config.quantum) {
        Ok(()) => {
            let started_at = shared.slice_observations.get(index).map(|_| Instant::now());
            let result = active
                .task
                .resume_with_fibers(shared.config.slice_steps, fibers);
            if let Some(started_at) = started_at {
                shared.slice_observations[index].record(
                    active.pid,
                    index,
                    started_at,
                    Instant::now(),
                    &result,
                );
            }
            if let Some(observer) = shared.observations.get(index) {
                observer.record(active.pid, index);
            }
            timer.disarm();
            if matches!(result, Ok(ExecutionStatus::Suspended)) {
                if let Some(effect) = active.task.take_effect() {
                    if effect.operation == wings_abi::EFFECT_HOSTCALL {
                        match shared.execute_hostcall(active.pid, effect) {
                            Ok(bytes) => {
                                active
                                    .task
                                    .acknowledge_effect_bytes(wings_abi::STATUS_OK, bytes);
                            }
                            Err(status) => active.task.acknowledge_effect(status, 0),
                        }
                    } else {
                        let (status, value) =
                            shared.effect(active.pid, effect, active.max_steps, pool);
                        active.task.acknowledge_effect(status, value);
                    }
                }
                let snapshot = active.task.snapshot();
                active.mailbox.set_live_execution(snapshot);
                if !active.snapshot_published {
                    active.mailbox.exec_lock().execution = snapshot;
                    active.snapshot_published = true;
                }
                local.push_back(active);
                None
            } else {
                finish(shared, index, active, map_outcome(result), allow_continue)
            }
        }
        Err(_) => finish(
            shared,
            index,
            active,
            Err(crate::VmError::TimerFailure.into()),
            allow_continue,
        ),
    }
}
