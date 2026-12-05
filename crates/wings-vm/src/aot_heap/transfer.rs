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

unsafe fn try_export_shared_buffer(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    encoded: i64,
    is_string: bool,
    mask: u64,
    string_mask: u64,
) -> Result<Option<(BytePayload, usize)>, u32> {
    let heap = unsafe { pointer.as_mut() }.ok_or(STATUS_INVALID_ROOT)?;
    let reference = heap
        .heap
        .import_reference(encoded as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let Some(shared) = heap.share_bytes_for_transfer(reference, is_string)? else {
        return Ok(None);
    };
    let shared_len = shared.len();
    if shared_len > MAX_MESSAGE_BYTES {
        return Err(wings_abi::STATUS_SEND_REJECTED);
    }
    let mut remaining_chunks = shared_len.div_ceil(256);
    while remaining_chunks > 0 {
        let granted = crate::execution::runtime_checkpoint_batch(context, remaining_chunks)?;
        remaining_chunks = remaining_chunks.saturating_sub(granted);
    }
    let heap = unsafe { pointer.as_mut() }.ok_or(STATUS_INVALID_ROOT)?;
    let account = heap.account.clone();
    let payload =
        match BytePayload::from_shared(&account, mask, string_mask, std::sync::Arc::clone(&shared))
        {
            Ok(payload) => payload,
            Err(_) => {
                heap.heap.drop_spare_buffer();
                BytePayload::from_shared(&account, mask, string_mask, shared)
                    .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        };
    Ok(Some((payload, shared_len)))
}

pub(crate) unsafe fn export_buffers(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    bytes_mask: u64,
    string_mask: u64,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if arguments.len() > 64
        || bytes_mask & string_mask != 0
        || (arguments.len() < 64 && mask >> arguments.len() != 0)
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    if mask.count_ones() == 1 {
        let index = mask.trailing_zeros() as usize;
        crate::execution::runtime_checkpoint(context, true)?;
        let is_string = string_mask & (1u64 << index) != 0;
        if let Some((payload, shared_len)) = unsafe {
            try_export_shared_buffer(
                context,
                pointer,
                arguments[index],
                is_string,
                mask,
                string_mask,
            )?
        } {
            arguments[index] = ListPayload::encode(0, shared_len);
            return Ok(payload);
        }
    }
    let mut length = 0usize;
    let mut non_empty_count = 0usize;
    let mut single_non_empty_index = 0usize;
    for (index, argument) in arguments.iter().enumerate() {
        if mask & (1u64 << index) != 0 {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let reference = heap
                .heap
                .import_reference(*argument as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let bytes = message_buffer(heap, reference, string_mask & (1u64 << index) != 0)?;
            if !bytes.is_empty() {
                non_empty_count += 1;
                single_non_empty_index = index;
            }
            length = length
                .checked_add(bytes.len())
                .filter(|total| *total <= MAX_MESSAGE_BYTES)
                .ok_or(wings_abi::STATUS_SEND_REJECTED)?;
        }
    }
    if non_empty_count == 1 && length >= crate::heap::SHARED_BYTES_THRESHOLD {
        let is_string = string_mask & (1u64 << single_non_empty_index) != 0;
        if let Some((payload, shared_len)) = unsafe {
            try_export_shared_buffer(
                context,
                pointer,
                arguments[single_non_empty_index],
                is_string,
                mask,
                string_mask,
            )?
        } {
            for (index, argument) in arguments.iter_mut().enumerate() {
                if mask & (1u64 << index) != 0 {
                    *argument = ListPayload::encode(
                        0,
                        if index == single_non_empty_index {
                            shared_len
                        } else {
                            0
                        },
                    );
                }
            }
            return Ok(payload);
        }
    }
    let account = unsafe { &*pointer }.account.clone();
    let mut payload = match BytePayload::new(&account, mask, length) {
        Ok(payload) => payload,
        Err(_) => {
            unsafe { &mut *pointer }.heap.drop_spare_buffer();
            BytePayload::new(&account, mask, length).map_err(|_| STATUS_HEAP_EXHAUSTED)?
        }
    };
    payload.string_mask = string_mask;
    for (index, argument) in arguments.iter_mut().enumerate() {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let reference = unsafe { &*pointer }
            .heap
            .import_reference(*argument as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let is_string = string_mask & (1u64 << index) != 0;
        let length = message_buffer(unsafe { &*pointer }, reference, is_string)?.len();
        let start = payload.data.len();
        let mut offset = 0;
        while offset < length {
            let batch_chunks = crate::execution::runtime_checkpoint_batch(
                context,
                (length - offset).div_ceil(256),
            )?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(length);
            let bytes = message_buffer(unsafe { &*pointer }, reference, is_string)?;
            payload.data.extend_from_slice(&bytes[offset..end]);
            offset = end;
        }
        *argument = ListPayload::encode(start, length);
    }
    Ok(payload)
}

pub(super) fn message_buffer(
    heap: &AotHeap,
    reference: HeapRef,
    string: bool,
) -> Result<&[u8], u32> {
    if string {
        heap.heap.string_bytes(reference)
    } else {
        heap.heap.bytes(reference)
    }
    .map_err(|_| STATUS_INVALID_ROOT)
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

unsafe fn import_shared_bytes(
    context: &mut ScalarContext,
    shared: std::sync::Arc<[u8]>,
    is_string: bool,
) -> Result<u64, u32> {
    let char_len = if is_string {
        super::strings::count_utf8_slice(&shared).ok_or(wings_abi::STATUS_INVALID_STRING)?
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
            let (start, length) = ListPayload::segment(*argument);
            let is_string = bytes.string_mask & bit != 0;
            let encoded = if let Some(shared) = bytes
                .shared
                .as_ref()
                .filter(|shared| start == 0 && length == shared.len())
            {
                unsafe { import_shared_bytes(context, std::sync::Arc::clone(shared), is_string) }?
            } else {
                let data = &bytes.as_slice()[start..start + length];
                if is_string {
                    unsafe {
                        string_literal(context, [data.as_ptr() as usize as i64, length as i64, 0])
                    }?
                } else {
                    unsafe { import_bytes(context, data) }?
                }
            };
            unsafe { root_incoming(context, index, encoded) }?;
            *argument = encoded as i64;
            continue;
        }
        let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }.empty_list;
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
            let layout = heap.cons_list;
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
