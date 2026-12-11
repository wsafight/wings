use super::*;

pub(super) unsafe fn collect_managed(context: &mut ScalarContext) -> Result<(), u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let started = std::time::Instant::now();
    let result = unsafe { collect_managed_recycling_inner(context, 0, false, pointer) };
    crate::latency::GC_PAUSE.record(started.elapsed());
    unsafe { &mut *pointer }.roots.replace(&[]);
    result.map(|_| ())
}

pub(super) unsafe fn collect_managed_recycling(
    context: &mut ScalarContext,
    recycle_len: usize,
) -> Result<Option<crate::heap::ByteBuffer>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let started = std::time::Instant::now();
    let result = unsafe { collect_managed_recycling_inner(context, recycle_len, true, pointer) };
    crate::latency::GC_PAUSE.record(started.elapsed());
    // The imported root snapshot is only valid input for this one collection;
    // leaving it populated would permanently disqualify hibernation and
    // sole-leaf recycling (both guard on `roots.is_empty()`) after the first GC.
    unsafe { &mut *pointer }.roots.replace(&[]);
    result
}

unsafe fn collect_managed_recycling_inner(
    context: &mut ScalarContext,
    recycle_len: usize,
    allow_minor: bool,
    pointer: *mut AotHeap,
) -> Result<Option<crate::heap::ByteBuffer>, u32> {
    let mut recycled = None;
    let mut collection = {
        let heap = unsafe { &mut *pointer };
        unsafe { heap.prepare_roots_checked(context.roots) }.map_err(|err| match err {
            ShadowRootError::Exhausted => wings_abi::STATUS_STACK_EXHAUSTED,
            ShadowRootError::Quota => STATUS_HEAP_EXHAUSTED,
            ShadowRootError::Invalid => STATUS_INVALID_ROOT,
        })?;
        if allow_minor && heap.heap.has_young() {
            let stats = heap
                .heap
                .collect_minor_recycling(&heap.roots, recycle_len, &mut recycled)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if stats.reclaimed > 0 {
                heap.refresh_cached_handles();
                let _ = heap.heap.try_shrink();
                return Ok(recycled);
            }
        }
        heap.heap
            .begin_collection(&heap.roots)
            .map_err(|_| STATUS_INVALID_ROOT)?
    };
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let finished = {
            let heap = unsafe { &mut *pointer };
            heap.heap
                .collect_chunk_recycling(&heap.roots, &mut collection, recycle_len, &mut recycled)
                .is_some()
        };
        if finished {
            let heap = unsafe { &mut *pointer };
            heap.refresh_cached_handles();
            let _ = heap.heap.try_shrink();
            return Ok(recycled);
        }
    }
}
