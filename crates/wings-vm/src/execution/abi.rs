use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn new_coroutine(
    entry: ScalarEntry,
    state: i64,
    mut owned_arguments: InvocationArgs,
    max_steps: u64,
    cancellation: &CancellationToken,
    preemption: &PreemptionToken,
    stack: PooledStack,
    heap: &mut Option<Box<AotHeap>>,
    effects_enabled: bool,
    lists: ListPayload,
    bytes: &mut BytePayload,
    module: Option<ScalarModule>,
    output_types: [wings_abi::ValueType; 2],
) -> Result<ExecutionCoroutine, String> {
    let stack_limit = stack.managed_limit();
    let cancellation = cancellation.clone();
    let preemption = preemption.clone();
    let mut heap = heap.take();
    let bytes = std::mem::take(bytes);
    let coroutine = Coroutine::with_stack(stack, move |yielder, command| {
        let ResumeCommand::Run(slice_remaining) = command else {
            let checkpoint = Checkpoint {
                remaining_steps: max_steps,
                heap: heap.as_deref().map(AotHeap::stats),
                effect: None,
                yield_requested: None,
            };
            return (
                STATUS_CANCELLED,
                ScalarOutput::default(),
                heap,
                checkpoint,
                None,
                None,
                None,
            );
        };
        let combined_control = std::sync::atomic::AtomicU32::new(0);
        let mirror_guard = crate::control_flag::ControlMirrorGuard::bind(
            &cancellation.flag,
            &preemption.flag,
            &combined_control,
        );
        let mut control = InvocationControl {
            yielder,
            preemption: &preemption,
        };
        let mut context = ScalarContext {
            control: &combined_control,
            remaining_steps: max_steps,
            slice_remaining,
            slow_path: Some(suspend_scalar),
            data: std::ptr::from_mut(&mut control).cast(),
            stack_limit,
            roots: std::ptr::null(),
            heap_call: heap
                .as_ref()
                .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall),
            heap_data: heap.as_mut().map_or(std::ptr::null_mut(), |heap| {
                std::ptr::from_mut(&mut **heap).cast()
            }),
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            _heap_pad: 0,
            heap_empty_list: 0,
            effect_call: effects_enabled.then_some(send_self as wings_abi::EffectCall),
            output: ScalarOutput::default(),
        };
        let imported = unsafe {
            crate::aot_heap::import_arguments(
                &mut context,
                owned_arguments.as_mut_slice(),
                &lists,
                &bytes,
            )
        };
        drop(bytes);
        let status = match imported {
            Ok(()) => {
                unsafe { AotHeap::sync_to_context_ptr(&mut context) };
                let s = unsafe {
                    wings_abi::call_scalar_entry(
                        entry,
                        state,
                        owned_arguments.as_mut_slice(),
                        &mut context,
                    )
                };
                unsafe { AotHeap::sync_from_context_ptr(&mut context) };
                s
            }
            Err(status) => status,
        };
        let output = context.output;
        let mut status = if context.roots.is_null() {
            status
        } else {
            wings_abi::STATUS_INVALID_ROOT
        };
        let mut list = None;
        let mut bytes = None;
        let mut record = None;
        if status == STATUS_OK && output_types[1] == wings_abi::ValueType::ListRef {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let mut arguments = [output.reply];
            match unsafe { crate::aot_heap::export_lists(&mut context, &mut arguments, 1) } {
                Ok(payload) => {
                    let copied = heap
                        .as_ref()
                        .ok_or(wings_abi::STATUS_INVALID_ROOT)
                        .and_then(|heap| {
                            IntListReply::copy(heap.account(), payload.values.as_slice())
                                .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                        });
                    match copied {
                        Ok(value) => list = Some(value),
                        Err(error) => status = error,
                    }
                }
                Err(wings_abi::STATUS_SEND_REJECTED) => status = wings_abi::STATUS_REPLY_REJECTED,
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        if status == STATUS_OK {
            if let wings_abi::ValueType::RecordRef(schema) = output_types[1] {
                let roots = [output.reply as u64, output.state as u64];
                let frame = wings_abi::ShadowFrame {
                    previous: std::ptr::null(),
                    slots: roots.as_ptr(),
                    count: 1 + usize::from(output_types[0].is_reference()),
                };
                context.roots = &frame;
                let exported = module
                    .as_ref()
                    .ok_or(wings_abi::STATUS_INVALID_ROOT)
                    .and_then(|module| unsafe {
                        crate::aot_heap::export_record_reply(
                            &mut context,
                            output.reply,
                            schema,
                            module.shared_record_schemas(),
                        )
                    });
                match exported {
                    Ok(value) => record = Some(value),
                    Err(error) => status = error,
                }
                context.roots = std::ptr::null();
            }
        }
        if status == STATUS_OK
            && matches!(
                output_types[1],
                wings_abi::ValueType::BytesRef | wings_abi::ValueType::StringRef
            )
        {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let mut arguments = [output.reply];
            let is_string = output_types[1] == wings_abi::ValueType::StringRef;
            match unsafe {
                crate::aot_heap::export_buffers(
                    &mut context,
                    &mut arguments,
                    u64::from(!is_string),
                    u64::from(is_string),
                )
            } {
                Ok(payload) => {
                    let account = heap.as_ref().map(|heap| heap.account().clone());
                    let result =
                        account
                            .ok_or(wings_abi::STATUS_INVALID_ROOT)
                            .and_then(|account| {
                                if is_string {
                                    crate::StringReply::from_validated_payload(&account, payload)
                                        .map(BufferReply::String)
                                } else {
                                    BytesReply::from_payload(&account, payload)
                                        .map(BufferReply::Bytes)
                                        .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                                }
                            });
                    match result {
                        Ok(value) => bytes = Some(value),
                        Err(error) => status = error,
                    }
                }
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        let checkpoint = Checkpoint {
            remaining_steps: context.remaining_steps,
            heap: heap.as_deref().map(AotHeap::stats),
            effect: None,
            yield_requested: None,
        };
        if let Some(heap) = &mut heap {
            heap.clear_incoming();
        }
        drop(mirror_guard);
        (status, output, heap, checkpoint, list, bytes, record)
    });
    Ok(coroutine)
}

pub(super) fn resume_invocation(
    process: &mut ScalarProcess,
    invocation: &mut Option<Invocation>,
    last: &mut Option<ExecutionSnapshot>,
    max_slice_steps: u64,
    fibers: Option<&mut WorkerFibers>,
) -> Result<ExecutionStatus, String> {
    let active = invocation
        .as_mut()
        .ok_or("scalar execution has already completed or was not started")?;
    if max_slice_steps == 0 {
        return Err("execution time slice must contain at least one step".into());
    }
    let acknowledgement = active.acknowledgement.take();
    let backend = active
        .backend
        .as_mut()
        .ok_or("active invocation backend is missing")?;
    match backend {
        InvocationBackend::OneShot(coroutine) => {
            let command = match acknowledgement {
                Some((status, value, bytes)) => {
                    ResumeCommand::Effect(status, value, bytes, max_slice_steps)
                }
                None => ResumeCommand::Run(max_slice_steps),
            };
            match coroutine.resume(command) {
                CoroutineResult::Yield(checkpoint) => {
                    if let Some(requested_at) = checkpoint.yield_requested {
                        active.preemption.confirm_yield(requested_at);
                    }
                    active.snapshot.phase = ExecutionPhase::Suspended;
                    active.snapshot.remaining_steps = checkpoint.remaining_steps;
                    active.snapshot.heap = checkpoint.heap;
                    active.effect = checkpoint.effect;
                    Ok(ExecutionStatus::Suspended)
                }
                CoroutineResult::Return((
                    status,
                    output,
                    heap,
                    checkpoint,
                    list,
                    bytes,
                    record,
                )) => {
                    let handler = active.handler;
                    let mut snapshot = active.snapshot;
                    snapshot.remaining_steps = checkpoint.remaining_steps;
                    snapshot.heap = checkpoint.heap;
                    active.backend.take();
                    invocation.take();
                    process.heap = heap;
                    let result =
                        process.finish_invocation(handler, status, output, list, bytes, record);
                    snapshot.phase = if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    };
                    snapshot.fault = if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    };
                    *last = Some(snapshot);
                    result
                }
            }
        }
        InvocationBackend::Reusable(reusable) => {
            let command = match acknowledgement {
                Some((status, value, bytes)) => {
                    FiberCommand::Effect(status, value, bytes, max_slice_steps)
                }
                None => FiberCommand::Run(max_slice_steps),
            };
            let step = reusable
                .coroutine
                .as_mut()
                .ok_or("active reusable coroutine is missing")?
                .resume(command);
            match step {
                CoroutineResult::Yield(FiberEvent::Suspended(checkpoint)) => {
                    if let Some(requested_at) = checkpoint.yield_requested {
                        active.preemption.confirm_yield(requested_at);
                    }
                    active.snapshot.phase = ExecutionPhase::Suspended;
                    active.snapshot.remaining_steps = checkpoint.remaining_steps;
                    active.snapshot.heap = checkpoint.heap;
                    active.effect = checkpoint.effect;
                    Ok(ExecutionStatus::Suspended)
                }
                CoroutineResult::Yield(FiberEvent::Complete {
                    status,
                    output,
                    heap,
                    checkpoint,
                }) => {
                    let Some(coroutine) = reusable.coroutine.take() else {
                        return Err("completed reusable fiber is missing coroutine".into());
                    };
                    let Some(mut stack_charge) = reusable.stack_charge.take() else {
                        return Err("completed reusable fiber is missing stack charge".into());
                    };
                    if let Some(control) = active._charge.take() {
                        // Fold the invocation overhead into the stack charge so
                        // a parked fiber carries it to its next activation.
                        stack_charge.merge(control);
                    }
                    let pool = reusable.pool.clone();
                    if let Some(fibers) = fibers {
                        fibers.recycle(coroutine, stack_charge, pool);
                    } else {
                        let mut shutdown = coroutine;
                        if shutdown.started()
                            && !shutdown.done()
                            && !matches!(
                                shutdown.resume(FiberCommand::Shutdown),
                                CoroutineResult::Return(())
                            )
                        {
                            std::process::abort();
                        }
                        pool.drop_active_fiber();
                        drop(stack_charge);
                    }
                    let handler = active.handler;
                    let mut snapshot = active.snapshot;
                    snapshot.remaining_steps = checkpoint.remaining_steps;
                    snapshot.heap = checkpoint.heap;
                    active.backend.take();
                    invocation.take();
                    process.heap = heap;
                    let result =
                        process.finish_invocation(handler, status, output, None, None, None);
                    snapshot.phase = if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    };
                    snapshot.fault = if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    };
                    *last = Some(snapshot);
                    result
                }
                CoroutineResult::Yield(FiberEvent::Primed) | CoroutineResult::Return(()) => {
                    let mut snapshot = active.snapshot;
                    snapshot.phase = ExecutionPhase::Failed;
                    snapshot.fault = Some(ExecutionFault::InvalidControl);
                    active.backend.take();
                    invocation.take();
                    *last = Some(snapshot);
                    Err("reusable fiber terminated unexpectedly".into())
                }
            }
        }
    }
}

pub(crate) use super::callbacks::{
    copy_effect_payload, runtime_checkpoint, runtime_checkpoint_batch,
};
pub(super) use super::callbacks::{
    send_self, send_self_reusable, suspend_reusable, suspend_scalar,
};
