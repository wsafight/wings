use super::fibers::{
    DirectFiberLease, FiberCommand, FiberEvent, FiberStart, PreparedDirect, PreparedFiber,
    ReusableControl,
};
use super::*;

impl Drop for PreparedDirect {
    fn drop(&mut self) {
        if let Some(lease) = self.stack_lease.take() {
            match lease {
                DirectFiberLease::Parked(mut parked) => {
                    if let Some(mut coroutine) = parked.coroutine.take() {
                        if coroutine.started()
                            && !coroutine.done()
                            && !matches!(
                                coroutine.resume(FiberCommand::Shutdown),
                                CoroutineResult::Return(())
                            )
                        {
                            std::process::abort();
                        }
                    }
                    parked.pool.drop_active_fiber();
                }
                DirectFiberLease::ParkedBorrowed {
                    mut parked,
                    process,
                    bytes,
                } => {
                    process.sub_bytes_local(bytes);
                    if let Some(mut coroutine) = parked.coroutine.take() {
                        if coroutine.started()
                            && !coroutine.done()
                            && !matches!(
                                coroutine.resume(FiberCommand::Shutdown),
                                CoroutineResult::Return(())
                            )
                        {
                            std::process::abort();
                        }
                    }
                    parked.pool.drop_active_fiber();
                }
                DirectFiberLease::Demand { pool, lease } => {
                    pool.release_direct_stack_charge(lease);
                }
            }
        }
    }
}

pub(super) static DIRECT_NEVER_YIELD: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

pub(super) unsafe extern "C" fn direct_unexpected_slow(context: *mut ScalarContext) -> u32 {
    let context = unsafe { &mut *context };
    if unsafe { &*context.cancellation }.load(Ordering::Acquire) != 0 {
        return STATUS_CANCELLED;
    }
    if context.remaining_steps == 0 {
        return wings_abi::STATUS_BUDGET_EXHAUSTED;
    }
    wings_abi::STATUS_INVALID_CONTROL
}

unsafe extern "C" fn direct_inline_effect(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    let context = unsafe { &mut *context };
    let target_ptr = context.data.cast::<crate::scheduler::EffectSendTarget>();
    if target_ptr.is_null() || request.is_null() || output.is_null() {
        return wings_abi::STATUS_INVALID_CONTROL;
    }
    let target = unsafe { &*target_ptr };
    let request = unsafe { &*request };
    unsafe { target.try_effect(context, request, output, context.remaining_steps, true) }
        .unwrap_or(wings_abi::STATUS_INVALID_CONTROL)
}

pub(crate) struct DirectBatchContext {
    context: ScalarContext,
    initialized: bool,
}

impl DirectBatchContext {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            context: ScalarContext {
                cancellation: &DIRECT_NEVER_YIELD,
                remaining_steps: 0,
                yield_request: &DIRECT_NEVER_YIELD,
                slice_remaining: 0,
                slow_path: Some(direct_unexpected_slow),
                data: std::ptr::null_mut(),
                stack_limit: 0,
                roots: std::ptr::null(),
                heap_call: None,
                heap_data: std::ptr::null_mut(),
                heap_slots: std::ptr::null_mut(),
                heap_free_bits: std::ptr::null_mut(),
                heap_capacity: 0,
                heap_free_hint: 0,
                heap_inline_allocs: 0,
                _heap_pad: 0,
                heap_empty_list: 0,
                effect_call: None,
                output: ScalarOutput::default(),
            },
            initialized: false,
        }
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.initialized = false;
    }
}

impl PreparedDirect {
    pub(crate) fn release(mut self, fibers: &mut WorkerFibers) {
        if let Some(lease) = self.stack_lease.take() {
            match lease {
                DirectFiberLease::Parked(mut parked) => {
                    if let (Some(coroutine), Some(mut stack_charge)) =
                        (parked.coroutine.take(), parked.stack_charge.take())
                    {
                        if let Some(control) = self._control_charge.take() {
                            // Fold the invocation overhead into the stack charge so
                            // the parked fiber carries it and the next direct
                            // activation skips its own reservation.
                            stack_charge.merge(control);
                        }
                        let pool = parked.pool.clone();
                        fibers.recycle(coroutine, stack_charge, pool);
                    }
                }
                DirectFiberLease::ParkedBorrowed {
                    mut parked,
                    process,
                    bytes,
                } => {
                    if fibers
                        .pool
                        .return_borrowed_parked_fiber(&process, bytes, fibers.limit > 0)
                    {
                        for slot in &mut fibers.slots[..fibers.limit] {
                            if slot.is_none() {
                                *slot = Some(parked);
                                return;
                            }
                        }
                        drop(parked);
                        return;
                    }
                    if let Some(mut coroutine) = parked.coroutine.take() {
                        if coroutine.started()
                            && !coroutine.done()
                            && !matches!(
                                coroutine.resume(FiberCommand::Shutdown),
                                CoroutineResult::Return(())
                            )
                        {
                            std::process::abort();
                        }
                    }
                }
                DirectFiberLease::Demand { pool, lease } => {
                    pool.release_direct_stack_charge(lease);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(
        &self,
        mut process: ScalarProcess,
        handler: usize,
        arguments: &[i64],
        max_steps: u64,
        slice_steps: u64,
        cancellation: &CancellationToken,
        inline: Option<&crate::scheduler::EffectSendTarget>,
        batch_ctx: &mut DirectBatchContext,
    ) -> (
        ScalarProcess,
        ExecutionSnapshot,
        Result<ExecutionStatus, String>,
    ) {
        if let Some(direct_entry) = process
            .module
            .inner
            .direct_entries
            .get(handler)
            .copied()
            .flatten()
        {
            let initial_budget = max_steps.min(slice_steps);
            let mut io = wings_abi::DirectScalarIo {
                output: ScalarOutput::default(),
                budget: initial_budget,
                args_ptr: arguments.as_ptr(),
            };
            let status = unsafe {
                wings_abi::call_direct_scalar_entry(
                    direct_entry,
                    process.state,
                    arguments,
                    &*cancellation.flag,
                    &mut io,
                )
            };
            let remaining_steps =
                max_steps.saturating_sub(initial_budget.saturating_sub(io.budget));
            let result = process.finish_invocation(handler, status, io.output, None, None, None);
            let snapshot = ExecutionSnapshot {
                phase: if result.is_ok() {
                    ExecutionPhase::Complete
                } else {
                    ExecutionPhase::Failed
                },
                fault: if result.is_err() {
                    Some(
                        ExecutionFault::from_status(status)
                            .unwrap_or(ExecutionFault::InvalidOutput),
                    )
                } else {
                    None
                },
                max_steps,
                remaining_steps,
                heap: None,
            };
            return (process, snapshot, result);
        }
        let old_state = process.state;
        let ctx = &mut batch_ctx.context;
        if !batch_ctx.initialized {
            ctx.cancellation = &*cancellation.flag;
            ctx.yield_request = &DIRECT_NEVER_YIELD;
            ctx.slow_path = Some(direct_unexpected_slow);
            ctx.stack_limit = self.native_stack_limit;
            ctx.heap_call = process
                .heap
                .as_ref()
                .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall);
            ctx.heap_data = process
                .heap
                .as_deref_mut()
                .map_or(std::ptr::null_mut(), |heap| std::ptr::from_mut(heap).cast());
            unsafe { AotHeap::sync_to_context_ptr(ctx) };
            batch_ctx.initialized = true;
        }
        ctx.remaining_steps = max_steps;
        ctx.slice_remaining = slice_steps;
        ctx.roots = std::ptr::null();
        ctx.data = inline.map_or(std::ptr::null_mut(), |target| {
            std::ptr::from_ref(target).cast_mut().cast()
        });
        ctx.effect_call = inline.map(|_| direct_inline_effect as wings_abi::EffectCall);
        ctx.output = ScalarOutput::default();
        let entry = process.module.inner.entries[handler];
        let status = unsafe { wings_abi::call_scalar_entry(entry, old_state, arguments, ctx) };
        let output = ctx.output;
        if ctx.heap_inline_allocs != 0 {
            unsafe { AotHeap::sync_from_context_ptr(ctx) };
        }
        let status = if ctx.roots.is_null() {
            status
        } else {
            wings_abi::STATUS_INVALID_ROOT
        };
        let remaining_steps = ctx.remaining_steps;
        let result = process.finish_invocation(handler, status, output, None, None, None);
        if output.state != old_state && process.heap.is_some() {
            // Non-FBIP state replacement may have recycled a sole leaf slot;
            // re-sync `heap_free_hint` / table pointers for the next batch step.
            unsafe { AotHeap::sync_to_context_ptr(ctx) };
        }
        let snapshot = ExecutionSnapshot {
            phase: if result.is_ok() {
                ExecutionPhase::Complete
            } else {
                ExecutionPhase::Failed
            },
            fault: if result.is_err() {
                Some(ExecutionFault::from_status(status).unwrap_or(ExecutionFault::InvalidOutput))
            } else {
                None
            },
            max_steps,
            remaining_steps,
            heap: None,
        };
        (process, snapshot, result)
    }
}

impl PreparedFiber {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn into_ready_task(
        mut self,
        fibers: &WorkerFibers,
        mut process: ScalarProcess,
        handler: usize,
        arguments: &[i64],
        max_steps: u64,
        cancellation: &CancellationToken,
        inline: Option<crate::scheduler::EffectSendTarget>,
    ) -> Result<ScalarTask, (ScalarProcess, String)> {
        let snapshot = ExecutionSnapshot {
            phase: ExecutionPhase::Ready,
            fault: None,
            max_steps,
            remaining_steps: max_steps,
            heap: process.heap_stats(),
        };
        let entry = process.module.inner.entries[handler];
        let start = FiberStart {
            entry,
            state: process.state,
            arguments: arguments.as_ptr(),
            argument_count: arguments.len(),
            max_steps,
            slice_remaining: None,
            cancellation: &*cancellation.flag,
            heap: process.heap.take(),
            effects_enabled: true,
            inline,
        };
        self.active._cancellation = Some(cancellation.clone());
        let Some(coroutine) = self.active.coroutine.as_mut() else {
            process.heap = start.heap;
            return Err((process, "prepared reusable coroutine is missing".into()));
        };
        let primed = coroutine.resume(FiberCommand::Start(start));
        if !matches!(primed, CoroutineResult::Yield(FiberEvent::Primed)) {
            return Err((process, "reusable fiber failed to prime".into()));
        }
        let invocation = Invocation {
            handler,
            backend: Some(InvocationBackend::Reusable(self.active)),
            snapshot,
            effect: None,
            acknowledgement: None,
            preemption: fibers.preemption.clone(),
            _charge: self.control_charge,
        };
        Ok(ScalarTask {
            invocation: Some(invocation),
            process,
            last: None,
            effects_enabled: true,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_first_slice(
        mut self,
        fibers: &mut WorkerFibers,
        mut process: ScalarProcess,
        handler: usize,
        arguments: &[i64],
        max_steps: u64,
        slice_steps: u64,
        cancellation: &CancellationToken,
        inline: Option<crate::scheduler::EffectSendTarget>,
    ) -> Result<
        (
            ScalarProcess,
            ExecutionSnapshot,
            Result<ExecutionStatus, String>,
        ),
        Box<ScalarTask>,
    > {
        let initial_heap = process.heap_stats();
        let entry = process.module.inner.entries[handler];
        let start = FiberStart {
            entry,
            state: process.state,
            arguments: arguments.as_ptr(),
            argument_count: arguments.len(),
            max_steps,
            slice_remaining: Some(slice_steps),
            cancellation: &*cancellation.flag,
            heap: process.heap.take(),
            effects_enabled: true,
            inline,
        };
        let Some(coroutine) = self.active.coroutine.as_mut() else {
            process.heap = start.heap;
            let snapshot = ExecutionSnapshot {
                phase: ExecutionPhase::Failed,
                fault: Some(ExecutionFault::InvalidControl),
                max_steps,
                remaining_steps: max_steps,
                heap: initial_heap,
            };
            return Ok((
                process,
                snapshot,
                Err("prepared reusable coroutine is missing".into()),
            ));
        };
        let step = coroutine.resume(FiberCommand::Start(start));
        match step {
            CoroutineResult::Yield(FiberEvent::Complete {
                status,
                output,
                heap,
                checkpoint,
            }) => {
                if let (Some(coroutine), Some(mut stack_charge)) = (
                    self.active.coroutine.take(),
                    self.active.stack_charge.take(),
                ) {
                    if let Some(control) = self.control_charge.take() {
                        stack_charge.merge(control);
                    }
                    let pool = self.active.pool.clone();
                    fibers.recycle(coroutine, stack_charge, pool);
                }
                process.heap = heap;
                let result = process.finish_invocation(handler, status, output, None, None, None);
                let snapshot = ExecutionSnapshot {
                    phase: if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    },
                    fault: if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    },
                    max_steps,
                    remaining_steps: checkpoint.remaining_steps,
                    heap: checkpoint.heap,
                };
                Ok((process, snapshot, result))
            }
            CoroutineResult::Yield(FiberEvent::Suspended(checkpoint)) => {
                if let Some(requested_at) = checkpoint.yield_requested {
                    fibers.preemption.confirm_yield(requested_at);
                }
                self.active._cancellation = Some(cancellation.clone());
                let snapshot = ExecutionSnapshot {
                    phase: ExecutionPhase::Suspended,
                    fault: None,
                    max_steps,
                    remaining_steps: checkpoint.remaining_steps,
                    heap: checkpoint.heap.or(initial_heap),
                };
                let invocation = Invocation {
                    handler,
                    backend: Some(InvocationBackend::Reusable(self.active)),
                    snapshot,
                    effect: checkpoint.effect,
                    acknowledgement: None,
                    preemption: fibers.preemption.clone(),
                    _charge: self.control_charge,
                };
                Err(Box::new(ScalarTask {
                    invocation: Some(invocation),
                    process,
                    last: None,
                    effects_enabled: true,
                }))
            }
            CoroutineResult::Yield(FiberEvent::Primed) | CoroutineResult::Return(()) => {
                let snapshot = ExecutionSnapshot {
                    phase: ExecutionPhase::Failed,
                    fault: Some(ExecutionFault::InvalidControl),
                    max_steps,
                    remaining_steps: max_steps,
                    heap: initial_heap,
                };
                Ok((
                    process,
                    snapshot,
                    Err("reusable fiber terminated unexpectedly".into()),
                ))
            }
        }
    }
}

pub(super) fn new_reusable_coroutine(
    stack: FiberStack,
    preemption: PreemptionToken,
) -> ReusableCoroutine {
    let stack_limit = stack.managed_limit();
    Coroutine::with_stack(stack, move |yielder, mut command| {
        let mut arguments = [0i64; 64];
        loop {
            let FiberCommand::Start(mut start) = command else {
                return;
            };
            if start.argument_count != 0 {
                arguments[..start.argument_count].copy_from_slice(unsafe {
                    std::slice::from_raw_parts(start.arguments, start.argument_count)
                });
            }
            let mut output = ScalarOutput::default();
            let slice_remaining = match start.slice_remaining {
                Some(steps) => steps,
                None => match yielder.suspend(FiberEvent::Primed) {
                    FiberCommand::Run(steps) => steps,
                    _ => {
                        let checkpoint = Checkpoint {
                            remaining_steps: start.max_steps,
                            heap: start.heap.as_deref().map(AotHeap::stats),
                            effect: None,
                            yield_requested: None,
                        };
                        command = yielder.suspend(FiberEvent::Complete {
                            status: STATUS_CANCELLED,
                            output,
                            heap: start.heap,
                            checkpoint,
                        });
                        continue;
                    }
                },
            };
            let mut control = ReusableControl {
                yielder,
                preemption: &preemption,
                inline: start.inline.as_ref(),
                budget: start.max_steps,
            };
            let mut context = ScalarContext {
                cancellation: start.cancellation,
                remaining_steps: start.max_steps,
                yield_request: &*preemption.flag,
                slice_remaining,
                slow_path: Some(suspend_reusable),
                data: std::ptr::from_mut(&mut control).cast(),
                stack_limit,
                roots: std::ptr::null(),
                heap_call: start
                    .heap
                    .as_ref()
                    .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall),
                heap_data: start.heap.as_mut().map_or(std::ptr::null_mut(), |heap| {
                    std::ptr::from_mut(&mut **heap).cast()
                }),
                heap_slots: std::ptr::null_mut(),
                heap_free_bits: std::ptr::null_mut(),
                heap_capacity: 0,
                heap_free_hint: 0,
                heap_inline_allocs: 0,
                _heap_pad: 0,
                heap_empty_list: 0,
                effect_call: start
                    .effects_enabled
                    .then_some(send_self_reusable as wings_abi::EffectCall),
                output: ScalarOutput::default(),
            };
            unsafe { AotHeap::sync_to_context_ptr(&mut context) };
            let raw_status = unsafe {
                wings_abi::call_scalar_entry(
                    start.entry,
                    start.state,
                    &arguments[..start.argument_count],
                    &mut context,
                )
            };
            output = context.output;
            unsafe { AotHeap::sync_from_context_ptr(&mut context) };
            let status = if context.roots.is_null() {
                raw_status
            } else {
                wings_abi::STATUS_INVALID_ROOT
            };
            let checkpoint = Checkpoint {
                remaining_steps: context.remaining_steps,
                heap: start.heap.as_deref().map(AotHeap::stats),
                effect: None,
                yield_requested: None,
            };
            if let Some(heap) = &mut start.heap {
                heap.clear_incoming();
            }
            command = yielder.suspend(FiberEvent::Complete {
                status,
                output,
                heap: start.heap,
                checkpoint,
            });
        }
    })
}
