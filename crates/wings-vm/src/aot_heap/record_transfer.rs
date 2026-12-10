use super::*;

pub(crate) unsafe fn export_record_reply(
    context: &mut ScalarContext,
    encoded: i64,
    root: u16,
    records: Arc<[wings_abi::RecordSchema]>,
) -> Result<RecordReply, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    heap.typed_reference(wings_abi::ValueType::RecordRef(root), encoded)?;
    let account = heap.account().clone();
    let lease = match RecordReply::reserve_shared(&account, root, Arc::clone(&records)) {
        Ok(lease) => lease,
        Err(STATUS_HEAP_EXHAUSTED) => {
            unsafe { &mut *pointer }.heap.drop_spare_buffer();
            RecordReply::reserve_shared(&account, root, Arc::clone(&records))?
        }
        Err(err) => return Err(err),
    };
    let expansion =
        wings_abi::expand_record_schema(&records, root).map_err(|_| STATUS_REPLY_REJECTED)?;
    let mut arguments = [0; 64];
    let mut references = [0; 64];
    let mut lists = ListPayload::default();
    let mut count = 0;
    collect_record_fields(
        context,
        encoded,
        root,
        &records,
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
    let mut refs = [None; 64];
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if !matches!(
            ty,
            wings_abi::ValueType::BytesRef | wings_abi::ValueType::StringRef
        ) {
            continue;
        }
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let reference = heap.typed_reference(*ty, references[index] as i64)?;
        refs[index] = Some(reference);
        if *ty == wings_abi::ValueType::StringRef {
            string_mask |= 1u64 << index;
        } else {
            bytes_mask |= 1u64 << index;
        }
    }
    let bytes = unsafe {
        super::transfer::export_heap_buffers(
            context,
            &mut arguments[..count],
            &refs[..count],
            bytes_mask,
            string_mask,
            STATUS_REPLY_REJECTED,
        )
    }?;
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
