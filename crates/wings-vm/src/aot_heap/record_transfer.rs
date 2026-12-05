use super::transfer::message_buffer;
use super::*;

pub(crate) unsafe fn export_record_reply(
    context: &mut ScalarContext,
    encoded: i64,
    root: u16,
    records: &[wings_abi::RecordSchema],
) -> Result<RecordReply, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    heap.typed_reference(wings_abi::ValueType::RecordRef(root), encoded)?;
    let account = heap.account.clone();
    let lease = match RecordReply::reserve(&account, root, records, Some(context)) {
        Ok(lease) => lease,
        Err(STATUS_HEAP_EXHAUSTED) => {
            unsafe { &mut *pointer }.heap.drop_spare_buffer();
            RecordReply::reserve(&account, root, records, Some(context))?
        }
        Err(err) => return Err(err),
    };
    let expansion =
        wings_abi::expand_record_schema(records, root).map_err(|_| STATUS_REPLY_REJECTED)?;
    let mut arguments = [0; 64];
    let mut references = [0; 64];
    let mut lists = ListPayload::default();
    let mut count = 0;
    collect_record_fields(
        context,
        encoded,
        root,
        records,
        &mut arguments,
        &mut references,
        &mut count,
    )?;
    if count != expansion.count {
        return Err(STATUS_INVALID_ROOT);
    }

    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if *ty != wings_abi::ValueType::ListRef {
            continue;
        }
        lists.mask |= 1u64 << index;
        let start = lists.len();
        let mut current = references[index] as i64;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            lists
                .values
                .try_push(value)
                .map_err(|_| STATUS_REPLY_REJECTED)?;
            current = tail;
        }
        arguments[index] = ListPayload::encode(start, lists.len() - start);
    }

    let mut bytes_mask = 0;
    let mut string_mask = 0;
    let mut byte_count = 0usize;
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if !matches!(
            ty,
            wings_abi::ValueType::BytesRef | wings_abi::ValueType::StringRef
        ) {
            continue;
        }
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let reference = heap.typed_reference(*ty, references[index] as i64)?;
        let is_string = *ty == wings_abi::ValueType::StringRef;
        let length = message_buffer(heap, reference, is_string)?.len();
        byte_count = byte_count
            .checked_add(length)
            .filter(|total| *total <= MAX_MESSAGE_BYTES)
            .ok_or(STATUS_REPLY_REJECTED)?;
        bytes_mask |= 1u64 << index;
        if is_string {
            string_mask |= 1u64 << index;
        }
    }
    let mut bytes = if bytes_mask == 0 {
        BytePayload::default()
    } else if bytes_mask.count_ones() == 1 {
        let index = bytes_mask.trailing_zeros() as usize;
        let is_string = string_mask & (1u64 << index) != 0;
        let heap = unsafe { pointer.as_mut() }.ok_or(STATUS_INVALID_ROOT)?;
        let reference = heap.typed_reference(expansion.fields[index], references[index] as i64)?;
        let shared = heap.share_bytes_for_transfer(reference, is_string)?;
        if let Some(shared) = shared {
            let shared_len = shared.len();
            let mut remaining_chunks = shared_len.div_ceil(256);
            while remaining_chunks > 0 {
                let granted =
                    crate::execution::runtime_checkpoint_batch(context, remaining_chunks)?;
                remaining_chunks = remaining_chunks.saturating_sub(granted);
            }
            let payload = match BytePayload::from_shared(
                &account,
                bytes_mask,
                string_mask,
                std::sync::Arc::clone(&shared),
            ) {
                Ok(payload) => payload,
                Err(_) => {
                    unsafe { &mut *pointer }.heap.drop_spare_buffer();
                    BytePayload::from_shared(&account, bytes_mask, string_mask, shared)
                        .map_err(|_| STATUS_HEAP_EXHAUSTED)?
                }
            };
            arguments[index] = ListPayload::encode(0, shared_len);
            let host_payload = crate::host_values::HostMessage {
                arguments,
                count,
                lists,
                bytes: payload,
            };
            return RecordReply::from_parts(lease, host_payload).map_err(|_| STATUS_INVALID_ROOT);
        }
        let mut payload = match BytePayload::new(&account, bytes_mask, byte_count) {
            Ok(payload) => payload,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::new(&account, bytes_mask, byte_count)
                    .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        };
        payload.string_mask = string_mask;
        payload
    } else {
        let mut payload = match BytePayload::new(&account, bytes_mask, byte_count) {
            Ok(payload) => payload,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::new(&account, bytes_mask, byte_count)
                    .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        };
        payload.string_mask = string_mask;
        payload
    };
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if bytes_mask & (1u64 << index) == 0 {
            continue;
        }
        let is_string = *ty == wings_abi::ValueType::StringRef;
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let reference = heap.typed_reference(*ty, references[index] as i64)?;
        let length = message_buffer(heap, reference, is_string)?.len();
        let start = bytes.data.len();
        let mut offset = 0;
        while offset < length {
            let batch_chunks = crate::execution::runtime_checkpoint_batch(
                context,
                (length - offset).div_ceil(256),
            )?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(length);
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let reference = heap.typed_reference(*ty, references[index] as i64)?;
            let source = message_buffer(heap, reference, is_string)?;
            bytes.data.extend_from_slice(&source[offset..end]);
            offset = end;
        }
        arguments[index] = ListPayload::encode(start, length);
    }
    let payload = crate::host_values::HostMessage {
        arguments,
        count,
        lists,
        bytes,
    };
    RecordReply::from_parts(lease, payload).map_err(|_| STATUS_INVALID_ROOT)
}

#[allow(clippy::too_many_arguments)]
fn collect_record_fields(
    context: &mut ScalarContext,
    encoded: i64,
    schema: u16,
    records: &[wings_abi::RecordSchema],
    arguments: &mut [i64; 64],
    references: &mut [u64; 64],
    count: &mut usize,
) -> Result<(), u32> {
    crate::execution::runtime_checkpoint(context, true)?;
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    let reference = heap.typed_reference(wings_abi::ValueType::RecordRef(schema), encoded)?;
    let record = records
        .get(usize::from(schema))
        .ok_or(STATUS_INVALID_ROOT)?;
    heap.named
        .get(usize::from(schema))
        .filter(|layout| layout.count == record.fields.len())
        .ok_or(STATUS_INVALID_ROOT)?;
    for (field_index, (_, ty)) in record.fields.iter().enumerate() {
        crate::execution::runtime_checkpoint(context, true)?;
        let value = unsafe { pointer.as_ref() }
            .ok_or(STATUS_INVALID_ROOT)?
            .heap
            .get(reference, field_index)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if let wings_abi::ValueType::RecordRef(nested) = ty {
            let RecordValue::Ref(nested_value) = value else {
                return Err(STATUS_INVALID_ROOT);
            };
            collect_record_fields(
                context,
                nested_value.encoded() as i64,
                *nested,
                records,
                arguments,
                references,
                count,
            )?;
            continue;
        }
        if *count == wings_abi::MAX_RECORD_REPLY_NODES {
            return Err(STATUS_REPLY_REJECTED);
        }
        let index = *count;
        match (*ty, value) {
            (wings_abi::ValueType::Int, RecordValue::Int(value)) => arguments[index] = value,
            (wings_abi::ValueType::Pid, RecordValue::Int(value)) if value >= 0 => {
                arguments[index] = value
            }
            (wings_abi::ValueType::Bool, RecordValue::Bool(value)) => {
                arguments[index] = i64::from(value)
            }
            (wings_abi::ValueType::Unit, RecordValue::Unit) => arguments[index] = 0,
            (
                ty @ (wings_abi::ValueType::ListRef
                | wings_abi::ValueType::BytesRef
                | wings_abi::ValueType::StringRef),
                RecordValue::Ref(value),
            ) => {
                unsafe { pointer.as_ref() }
                    .ok_or(STATUS_INVALID_ROOT)?
                    .typed_reference(ty, value.encoded() as i64)?;
                references[index] = value.encoded();
            }
            _ => return Err(STATUS_INVALID_ROOT),
        }
        *count += 1;
    }
    Ok(())
}
