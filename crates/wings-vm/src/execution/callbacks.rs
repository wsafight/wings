use super::*;

pub(super) unsafe extern "C" fn suspend_reusable(context: *mut ScalarContext) -> u32 {
    let context = unsafe { &mut *context };
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
    let yield_requested = control.preemption.take_request();
    let checkpoint = Checkpoint {
        remaining_steps: context.remaining_steps,
        heap: unsafe { context.heap_data.cast::<AotHeap>().as_ref() }.map(AotHeap::stats),
        effect: None,
        yield_requested,
    };
    match control.yielder.suspend(FiberEvent::Suspended(checkpoint)) {
        FiberCommand::Run(steps) => {
            context.slice_remaining = steps;
            STATUS_OK
        }
        _ => STATUS_CANCELLED,
    }
}

pub(super) unsafe extern "C" fn suspend_scalar(context: *mut ScalarContext) -> u32 {
    let context = unsafe { &mut *context };
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let control = unsafe { &*context.data.cast::<InvocationControl<'_>>() };
    let yield_requested = control.preemption.take_request();
    let checkpoint = Checkpoint {
        remaining_steps: context.remaining_steps,
        heap: unsafe { context.heap_data.cast::<AotHeap>().as_ref() }.map(AotHeap::stats),
        effect: None,
        yield_requested,
    };
    match control.yielder.suspend(checkpoint) {
        ResumeCommand::Run(steps) => {
            context.slice_remaining = steps;
            STATUS_OK
        }
        ResumeCommand::Cancel | ResumeCommand::Effect(_, _, _, _) => STATUS_CANCELLED,
    }
}

pub(crate) fn runtime_checkpoint(context: &mut ScalarContext, consume: bool) -> Result<(), u32> {
    if context.cancellation.is_null() || context.yield_request.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    loop {
        if unsafe { &*context.cancellation }.load(Ordering::Acquire) != 0 {
            return Err(STATUS_CANCELLED);
        }
        if context.remaining_steps == 0 {
            return Err(wings_abi::STATUS_BUDGET_EXHAUSTED);
        }
        if context.slice_remaining == 0
            || unsafe { &*context.yield_request }.load(Ordering::Acquire) != 0
        {
            let callback = context.slow_path.ok_or(wings_abi::STATUS_INVALID_CONTROL)?;
            let status = unsafe { callback(context) };
            if status != STATUS_OK {
                return Err(status);
            }
            continue;
        }
        if consume {
            context.remaining_steps -= 1;
            context.slice_remaining -= 1;
        }
        return Ok(());
    }
}

pub(crate) fn runtime_checkpoint_batch(
    context: &mut ScalarContext,
    max_steps: usize,
) -> Result<usize, u32> {
    if context.cancellation.is_null() || context.yield_request.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    if unsafe { &*context.cancellation }.load(Ordering::Acquire) == 0
        && unsafe { &*context.yield_request }.load(Ordering::Acquire) == 0
        && context.remaining_steps > 0
        && context.slice_remaining > 0
    {
        let steps = max_steps
            .max(1)
            .min(usize::try_from(context.remaining_steps).unwrap_or(usize::MAX))
            .min(usize::try_from(context.slice_remaining).unwrap_or(usize::MAX));
        context.remaining_steps -= steps as u64;
        context.slice_remaining -= steps as u64;
        return Ok(steps);
    }
    runtime_checkpoint(context, true)?;
    Ok(1)
}

/// Validates an effect request and copies its scalar arguments plus any
/// exported list/byte payloads out of the managed heap. Shared by the
/// suspend-to-scheduler path and the inline reusable-fiber fast path; both
/// perform the same validations so either path returns identical statuses.
pub(crate) unsafe fn copy_effect_payload(
    context: &mut ScalarContext,
    request: &wings_abi::EffectRequest,
) -> Result<(MessageArguments, ListPayload, BytePayload), u32> {
    let count = request.count;
    let arguments = request.arguments;
    if count > 64
        || (count != 0 && arguments.is_null())
        || ((request.list_mask | request.bytes_mask | request.string_mask) != 0
            && !matches!(
                request.operation,
                wings_abi::EFFECT_SEND_SELF
                    | wings_abi::EFFECT_SEND_AFTER_SELF
                    | wings_abi::EFFECT_SEND
                    | wings_abi::EFFECT_SEND_ACTOR
                    | wings_abi::EFFECT_SEND_AFTER
                    | wings_abi::EFFECT_SEND_AFTER_ACTOR
                    | wings_abi::EFFECT_REQUEST
                    | wings_abi::EFFECT_REQUEST_ACTOR
                    | wings_abi::EFFECT_HOSTCALL
            ))
    {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let mut copied = if count == 0 {
        MessageArguments::default()
    } else {
        MessageArguments::try_from_slice(unsafe { std::slice::from_raw_parts(arguments, count) })
            .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?
    };
    let buffer_mask = request.bytes_mask | request.string_mask;
    if request.bytes_mask & request.string_mask != 0
        || request.list_mask & buffer_mask != 0
        || (count < 64 && (request.list_mask | buffer_mask) >> count != 0)
    {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let lists = unsafe {
        crate::aot_heap::export_lists(context, copied.as_mut_slice(), request.list_mask)
    }?;
    let bytes = unsafe {
        crate::aot_heap::export_buffers(
            context,
            copied.as_mut_slice(),
            request.bytes_mask,
            request.string_mask,
        )
    }?;
    Ok((copied, lists, bytes))
}

unsafe fn prepare_effect_checkpoint(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> Result<Checkpoint, u32> {
    let Some(request) = (unsafe { request.as_ref() }) else {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    };
    if output.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let context = unsafe { &mut *context };
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let (copied, lists, bytes) = unsafe { copy_effect_payload(context, request) }?;
    let boxed_effect = {
        let layout = std::alloc::Layout::new::<ProcessEffect>();
        let pointer = unsafe { std::alloc::alloc(layout) }.cast::<ProcessEffect>();
        if pointer.is_null() {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        unsafe {
            pointer.write(ProcessEffect {
                operation: request.operation,
                target: request.target,
                handler: request.handler as usize,
                arguments: copied,
                callback: request.callback as usize,
                timeout_ms: request.timeout_ms,
                lists,
                bytes,
            });
            Box::from_raw(pointer)
        }
    };
    Ok(Checkpoint {
        remaining_steps: context.remaining_steps,
        heap: unsafe { context.heap_data.cast::<AotHeap>().as_ref() }.map(AotHeap::stats),
        effect: Some(boxed_effect),
        yield_requested: None,
    })
}

pub(super) unsafe extern "C" fn send_self(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    let checkpoint = match unsafe { prepare_effect_checkpoint(context, request, output) } {
        Ok(checkpoint) => checkpoint,
        Err(status) => return status,
    };
    let context = unsafe { &mut *context };
    let control = unsafe { &*context.data.cast::<InvocationControl<'_>>() };
    match control.yielder.suspend(checkpoint) {
        ResumeCommand::Effect(status, value, host_bytes, steps) => {
            context.slice_remaining = steps;
            if status == STATUS_OK {
                let resolved = if let Some(bytes) = host_bytes {
                    match unsafe { crate::aot_heap::allocate_host_bytes(context, &bytes) } {
                        Ok(encoded) => encoded as i64,
                        Err(err_status) => return err_status,
                    }
                } else {
                    value
                };
                unsafe {
                    output.write(resolved);
                }
            }
            status
        }
        _ => STATUS_CANCELLED,
    }
}

pub(super) unsafe extern "C" fn send_self_reusable(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    let context = unsafe { &mut *context };
    if output.is_null() {
        return wings_abi::STATUS_INVALID_CONTROL;
    }
    if let Some(request) = unsafe { request.as_ref() } {
        let (inline, budget) = {
            let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
            (control.inline, control.budget)
        };
        if let Some(inline) = inline {
            if let Some(status) =
                unsafe { inline.try_effect(context, request, output, budget, false) }
            {
                return status;
            }
        }
    }
    let checkpoint = match unsafe { prepare_effect_checkpoint(context, request, output) } {
        Ok(checkpoint) => checkpoint,
        Err(status) => return status,
    };
    let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
    match control.yielder.suspend(FiberEvent::Suspended(checkpoint)) {
        FiberCommand::Effect(status, value, host_bytes, steps) => {
            context.slice_remaining = steps;
            if status == STATUS_OK {
                let resolved = if let Some(bytes) = host_bytes {
                    match unsafe { crate::aot_heap::allocate_host_bytes(context, &bytes) } {
                        Ok(encoded) => encoded as i64,
                        Err(err_status) => return err_status,
                    }
                } else {
                    value
                };
                unsafe {
                    output.write(resolved);
                }
            }
            status
        }
        _ => STATUS_CANCELLED,
    }
}
