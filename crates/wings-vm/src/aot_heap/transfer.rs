use crate::message_values::SharedSegment;

use super::*;

pub(crate) unsafe fn export_lists(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<ListPayload, u32> {
    let mut payload = ListPayload {
        mask,
        ..ListPayload::default()
    };
    for (index, argument) in arguments.iter_mut().enumerate() {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let start = payload.len();
        let mut current = *argument;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
                .ok_or(STATUS_INVALID_ROOT)?;
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            payload
                .values
                .try_push(value)
                .map_err(|_| wings_abi::STATUS_SEND_REJECTED)?;
            current = tail;
        }
        *argument = ListPayload::encode(start, payload.len() - start);
    }
    Ok(payload)
}

#[cfg(test)]
pub(crate) unsafe fn export_bytes(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<BytePayload, u32> {
    unsafe { export_buffers(context, arguments, mask, 0) }
}

pub(super) fn message_buffer_meta(
    heap: &AotHeap,
    reference: HeapRef,
    is_string: bool,
) -> Result<(&[u8], Option<u32>), u32> {
    if is_string {
        let (bytes, chars) = heap
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        Ok((bytes, Some(chars as u32)))
    } else {
        let bytes = heap
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        Ok((bytes, None))
    }
}

pub(super) unsafe fn export_heap_buffers(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    refs: &[Option<HeapRef>],
    bytes_mask: u64,
    string_mask: u64,
    overflow_status: u32,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut lengths = [0usize; 64];
    let mut char_lens = [None; 64];
    let mut total_bytes = 0usize;

    for (index, slot_ref) in refs.iter().enumerate() {
        if (mask & (1u64 << index)) == 0 {
            continue;
        }
        crate::execution::runtime_checkpoint(context, true)?;
        let reference = slot_ref.ok_or(STATUS_INVALID_ROOT)?;
        let is_string = (string_mask & (1u64 << index)) != 0;
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let (slice, chars) = message_buffer_meta(heap, reference, is_string)?;
        total_bytes = total_bytes
            .checked_add(slice.len())
            .filter(|&sum| sum <= MAX_MESSAGE_BYTES)
            .ok_or(overflow_status)?;
        lengths[index] = slice.len();
        char_lens[index] = chars;
    }

    // Attempt zero-copy `Arc<[u8]>` promotion for every field `>= SHARED_BYTES_THRESHOLD`.
    let mut shared_mask = 0u64;
    let mut shared_segs: Vec<SharedSegment> = Vec::new();
    let mut inline_length = 0usize;

    for (index, slot_ref) in refs.iter().enumerate() {
        let bit = 1u64 << index;
        if (mask & bit) == 0 {
            continue;
        }
        let len = lengths[index];
        let is_string = (string_mask & bit) != 0;
        if len >= crate::heap::SHARED_BYTES_THRESHOLD {
            let reference = slot_ref.expect("validated buffer ref");
            let promoted = unsafe { pointer.as_mut() }
                .ok_or(STATUS_INVALID_ROOT)?
                .share_bytes_for_transfer(reference, is_string)?;
            if let Some(shared) = promoted {
                let mut rem = shared.len().div_ceil(256);
                while rem > 0 {
                    let granted = crate::execution::runtime_checkpoint_batch(context, rem)?;
                    rem = rem.saturating_sub(granted);
                }
                if shared_segs.try_reserve(1).is_err() {
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
                shared_segs.push(SharedSegment {
                    data: shared,
                    char_len: char_lens[index],
                });
                shared_mask |= bit;
                continue;
            }
        }
        inline_length += len;
    }

    let account = unsafe { &*pointer }.account().clone();
    if shared_mask.count_ones() == 1 && inline_length == 0 {
        let seg = shared_segs.pop().expect("single shared segment");
        let shared_len = seg.data.len();
        let payload = match BytePayload::from_shared_with_meta(
            &account,
            mask,
            string_mask,
            shared_mask,
            std::sync::Arc::clone(&seg.data),
            seg.char_len,
        ) {
            Ok(p) => p,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::from_shared_with_meta(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    seg.data,
                    seg.char_len,
                )
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        };
        for (index, argument) in arguments.iter_mut().enumerate() {
            let bit = 1u64 << index;
            if (mask & bit) != 0 {
                *argument = ListPayload::encode(
                    0,
                    if (shared_mask & bit) != 0 {
                        shared_len
                    } else {
                        0
                    },
                );
            }
        }
        return Ok(payload);
    }

    let mut payload = if shared_mask != 0 {
        let boxed = shared_segs.into_boxed_slice();
        match BytePayload::try_from_mixed_segments(
            &account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            boxed,
        ) {
            Ok(p) => p,
            Err((_, boxed)) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::from_mixed_segments(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    inline_length,
                    boxed,
                )
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        }
    } else {
        let mut p = match BytePayload::new(&account, mask, inline_length) {
            Ok(p) => p,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::new(&account, mask, inline_length)
                    .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        };
        p.string_mask = string_mask;
        p.validated_utf8_mask = string_mask;
        // Single-field inline strings keep their export-time character count
        // so receivers over any channel — direct messages, `ask` replies, or
        // record fields — never rescan UTF-8 after copying the bytes.
        if mask.count_ones() == 1 {
            let index = mask.trailing_zeros() as usize;
            p.char_len = char_lens[index];
        }
        p
    };

    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (mask & bit) == 0 {
            continue;
        }
        let len = lengths[index];
        if (shared_mask & bit) != 0 {
            *argument = ListPayload::encode(0, len);
            continue;
        }
        let reference = refs[index].expect("validated inline ref");
        let is_string = (string_mask & bit) != 0;
        let start = payload.data.len();
        let mut offset = 0;
        while offset < len {
            let batch_chunks =
                crate::execution::runtime_checkpoint_batch(context, (len - offset).div_ceil(256))?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(len);
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let (bytes, _) = message_buffer_meta(heap, reference, is_string)?;
            payload.data.extend_from_slice(&bytes[offset..end]);
            offset = end;
        }
        *argument = ListPayload::encode(start, len);
    }
    Ok(payload)
}

pub(crate) unsafe fn export_buffers(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    bytes_mask: u64,
    string_mask: u64,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if arguments.len() > 64
        || (bytes_mask & string_mask) != 0
        || (arguments.len() < 64 && (mask >> arguments.len()) != 0)
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut refs = [None; 64];
    {
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        for (index, &arg) in arguments.iter().enumerate() {
            if (mask & (1u64 << index)) != 0 {
                let reference = heap
                    .heap
                    .import_reference(arg as u64)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                refs[index] = Some(reference);
            }
        }
    }
    unsafe {
        export_heap_buffers(
            context,
            arguments,
            &refs[..arguments.len()],
            bytes_mask,
            string_mask,
            wings_abi::STATUS_SEND_REJECTED,
        )
    }
}

unsafe fn import_bytes(context: &mut ScalarContext, data: &[u8]) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { ops::acquire_managed_buffer(context, data.len()) }?;
    let mut offset = 0;
    while offset < data.len() {
        let batch_chunks = crate::execution::runtime_checkpoint_batch(
            context,
            (data.len() - offset).div_ceil(256),
        )?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(data.len());
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { &mut *pointer }
                .heap
                .allocate_bytes_chunk(&mut buffer, &mut cursor)
            {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if attempt == 0 {
            unsafe { collect_managed(context) }?;
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}

unsafe fn import_validated_string(
    context: &mut ScalarContext,
    data: &[u8],
    cached_chars: Option<usize>,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { ops::acquire_managed_buffer(context, data.len()) }?;
    let mut offset = 0;
    while offset < data.len() {
        let batch_chunks = crate::execution::runtime_checkpoint_batch(
            context,
            (data.len() - offset).div_ceil(256),
        )?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(data.len());
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    let char_len = match cached_chars {
        Some(cached) => {
            debug_assert_eq!(
                Some(cached),
                std::str::from_utf8(data).ok().map(|s| s.chars().count()),
                "cached char_len must match the payload bytes"
            );
            cached
        }
        None if data.is_ascii() => data.len(),
        None => {
            // SAFETY: `validated_utf8_mask` is set exclusively from already-validated
            // managed `STRING_LAYOUT` slots or Rust `&str` host inputs.
            debug_assert!(std::str::from_utf8(data).is_ok());
            unsafe { std::str::from_utf8_unchecked(data) }
                .chars()
                .count()
        }
    };
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { &mut *pointer }.heap.allocate_string_chunk(
                &mut buffer,
                char_len,
                &mut cursor,
            ) {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if attempt == 0 {
            unsafe { collect_managed(context) }?;
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}

unsafe fn import_shared_bytes(
    context: &mut ScalarContext,
    shared: std::sync::Arc<[u8]>,
    is_string: bool,
    cached_chars: Option<usize>,
) -> Result<u64, u32> {
    let char_len = if is_string {
        match cached_chars {
            Some(c) => c,
            None => {
                super::strings::count_utf8_slice(&shared).ok_or(wings_abi::STATUS_INVALID_STRING)?
            }
        }
    } else {
        0
    };
    let pointer = context.heap_data.cast::<AotHeap>();
    let buffer = match unsafe { &*pointer }
        .heap
        .prepare_shared_bytes(std::sync::Arc::clone(&shared))
    {
        Ok(buffer) => buffer,
        Err(_) => {
            unsafe { collect_managed(context) }?;
            unsafe { &*pointer }
                .heap
                .prepare_shared_bytes(shared)
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
        }
    };
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &mut *pointer };
            let result = if is_string {
                heap.heap
                    .allocate_string_chunk(&mut buffer, char_len, &mut cursor)
            } else {
                heap.heap.allocate_bytes_chunk(&mut buffer, &mut cursor)
            };
            match result {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if attempt == 0 {
            unsafe { collect_managed(context) }?;
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}

pub(crate) unsafe fn import_arguments(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), u32> {
    if (lists.mask | bytes.mask) == 0 && lists.is_empty() && bytes.is_trivially_empty() {
        return if arguments.len() <= 64 {
            Ok(())
        } else {
            Err(STATUS_INVALID_CONTROL)
        };
    }
    if !lists.valid(arguments, lists.mask)
        || !bytes.valid(arguments, bytes.mask)
        || lists.mask & bytes.mask != 0
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (lists.mask | bytes.mask) & bit == 0 {
            continue;
        }
        if context.heap_data.is_null() {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
        crate::execution::runtime_checkpoint(context, true)?;
        if bytes.mask & bit != 0 {
            let is_string = bytes.string_mask & bit != 0;
            let encoded = if let Some((shared, cached_chars)) = bytes.shared_entry_at(index) {
                unsafe {
                    import_shared_bytes(
                        context,
                        std::sync::Arc::clone(shared),
                        is_string,
                        cached_chars,
                    )
                }?
            } else {
                let data = bytes.segment_slice(index, *argument);
                if is_string {
                    if (bytes.validated_utf8_mask & bit) != 0 {
                        let cached_chars = bytes.inline_char_len(index);
                        unsafe { import_validated_string(context, data, cached_chars) }?
                    } else {
                        unsafe {
                            string_literal(
                                context,
                                [data.as_ptr() as usize as i64, data.len() as i64, 0],
                            )
                        }?
                    }
                } else {
                    unsafe { import_bytes(context, data) }?
                }
            };
            unsafe { root_incoming(context, index, encoded) }?;
            *argument = encoded as i64;
            continue;
        }
        let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
            .heap
            .layout_for_index(0);
        let mut encoded = unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
        unsafe { root_incoming(context, index, encoded) }?;
        let (start, length) = ListPayload::segment(*argument);
        for value in lists.values[start..start + length].iter().rev() {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &*context.heap_data.cast::<AotHeap>() };
            let tail = heap
                .heap
                .import_reference(encoded)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let layout = heap.heap.layout_for_index(1);
            encoded = unsafe {
                allocate_managed(
                    context,
                    layout,
                    &[RecordValue::Int(*value), RecordValue::Ref(tail)],
                )
            }?;
            unsafe { root_incoming(context, index, encoded) }?;
        }
        *argument = encoded as i64;
    }
    Ok(())
}

unsafe fn root_incoming(
    context: &mut ScalarContext,
    index: usize,
    encoded: u64,
) -> Result<(), u32> {
    let heap = unsafe { &mut *context.heap_data.cast::<AotHeap>() };
    let reference = heap
        .heap
        .import_reference(encoded)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    heap.heap.pin_shared(reference);
    let slots = match heap.incoming.as_mut() {
        Some(slots) => slots,
        None => {
            let layout = std::alloc::Layout::new::<[u64; 64]>();
            let pointer = unsafe { std::alloc::alloc(layout) }.cast::<[u64; 64]>();
            if pointer.is_null() {
                return Err(STATUS_HEAP_EXHAUSTED);
            }
            unsafe { pointer.write([0; 64]) };
            heap.incoming.insert(unsafe { Box::from_raw(pointer) })
        }
    };
    slots[index] = reference.encoded();
    heap.incoming_mask |= 1u64 << index;
    Ok(())
}
