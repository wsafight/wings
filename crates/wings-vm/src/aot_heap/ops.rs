use super::*;

impl AotHeap {
    pub(super) fn share_bytes_for_transfer(
        &mut self,
        reference: HeapRef,
        is_string: bool,
    ) -> Result<Option<Arc<[u8]>>, u32> {
        if self.has_byte_undos_for(reference) {
            return Ok(None);
        }
        self.heap
            .share_bytes(reference, is_string)
            .map_err(|_| STATUS_INVALID_ROOT)
    }
}

#[inline(always)]
pub(super) unsafe fn heap_ref<'a>(pointer: *mut AotHeap) -> &'a AotHeap {
    unsafe { &*pointer }
}

#[inline(always)]
pub(super) unsafe fn heap_mut<'a>(pointer: *mut AotHeap) -> &'a mut AotHeap {
    unsafe { &mut *pointer }
}
use crate::heap::ByteBuffer;

pub(super) unsafe fn acquire_managed_buffer(
    context: &mut ScalarContext,
    length: usize,
) -> Result<ByteBuffer, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    if !unsafe { heap_ref(pointer) }.heap.has_free_slot() {
        match unsafe { collect_managed_recycling(context, length) }? {
            Some(recycled) => Ok(recycled),
            None => unsafe { heap_ref(pointer) }
                .heap
                .prepare_bytes(length)
                .map_err(|_| STATUS_HEAP_EXHAUSTED),
        }
    } else {
        if let Some(reused) = unsafe { heap_mut(pointer) }.heap.take_spare_bytes(length) {
            return Ok(reused);
        }
        match unsafe { heap_ref(pointer) }.heap.prepare_bytes(length) {
            Ok(buffer) => Ok(buffer),
            Err(_) => {
                let heap = unsafe { heap_mut(pointer) };
                if heap.heap.has_spare_buffers() {
                    heap.heap.drop_spare_buffer();
                    if let Ok(buffer) = heap.heap.prepare_bytes(length) {
                        return Ok(buffer);
                    }
                }
                match unsafe { collect_managed_recycling(context, length) }? {
                    Some(recycled) => Ok(recycled),
                    None => unsafe { heap_ref(pointer) }
                        .heap
                        .prepare_bytes(length)
                        .map_err(|_| STATUS_HEAP_EXHAUSTED),
                }
            }
        }
    }
}

unsafe fn byte_call(
    context: &mut ScalarContext,
    operation: u32,
    inplace: bool,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::{
        HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE,
        STATUS_INVALID_BYTES,
    };
    let width = if operation == HEAP_READ_I64_BE || operation == HEAP_REPLACE_I64_BE {
        8
    } else {
        1
    };
    let pointer = context.heap_data.cast::<AotHeap>();
    let (length, source, index, value) = if operation == HEAP_FILL_BYTES {
        let length = usize::try_from(arguments[0])
            .ok()
            .filter(|length| *length <= crate::heap::MAX_BYTES)
            .ok_or(STATUS_INVALID_BYTES)?;
        let value = u8::try_from(arguments[1]).map_err(|_| STATUS_INVALID_BYTES)?;
        (length, None, 0, u64::from(value))
    } else {
        let heap = unsafe { heap_ref(pointer) };
        // Codegen reads length and content bytes inline without publishing GC
        // roots, which is sound only while the read paths below neither
        // allocate nor checkpoint: GC is allocation-triggered, so any future
        // allocation in these branches could collect the very buffer the
        // caller dereferences. The debug assertions pin that invariant.
        let allocated_before = heap.heap.stats().allocated;
        let reference = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let bytes = heap
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if operation == HEAP_BYTES_LEN {
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(bytes.len() as u64);
        }
        let index = usize::try_from(arguments[1])
            .ok()
            .filter(|index| {
                index
                    .checked_add(width)
                    .is_some_and(|end| end <= bytes.len())
            })
            .ok_or(STATUS_INVALID_BYTES)?;
        if operation == HEAP_BYTE_AT {
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(u64::from(bytes[index]));
        }
        if operation == HEAP_READ_I64_BE {
            let value: [u8; 8] = bytes[index..index + 8]
                .try_into()
                .map_err(|_| STATUS_INVALID_BYTES)?;
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(i64::from_be_bytes(value) as u64);
        }
        let value = if operation == HEAP_REPLACE_I64_BE {
            arguments[2] as u64
        } else {
            u64::from(u8::try_from(arguments[2]).map_err(|_| STATUS_INVALID_BYTES)?)
        };
        (bytes.len(), Some(reference), index, value)
    };
    if inplace {
        if let Some(reference) = source {
            let heap = unsafe { heap_mut(pointer) };
            if heap.committed == Some(reference)
                && heap.incoming_mask == 0
                && heap.heap.stats().allocated == 1
                && heap.byte_undo_len < super::MAX_BYTE_UNDOS
            {
                if let Some(saved) = heap
                    .heap
                    .try_replace_bytes_in_place(reference, index, width, value)
                {
                    heap.record_byte_undo(reference, index, width as u8, saved);
                    return Ok(reference.encoded());
                }
            }
        }
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, length) }?;
    let total_chunks = length.div_ceil(256);
    if total_chunks > 0 {
        let first_batch = crate::execution::runtime_checkpoint_batch(context, total_chunks)?;
        if first_batch >= total_chunks {
            if let Some(source) = source {
                let heap = unsafe { heap_ref(pointer) };
                let bytes = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
                buffer.as_mut_vec().extend_from_slice(bytes);
            } else {
                buffer.as_mut_vec().resize(length, value as u8);
            }
        } else {
            let mut end = first_batch.saturating_mul(256).min(length);
            if let Some(source) = source {
                let heap = unsafe { heap_ref(pointer) };
                let bytes = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
                buffer.as_mut_vec().extend_from_slice(&bytes[..end]);
            } else {
                buffer.as_mut_vec().resize(end, value as u8);
            }
            let mut start = end;
            while start < length {
                let batch_chunks = crate::execution::runtime_checkpoint_batch(
                    context,
                    (length - start).div_ceil(256),
                )?;
                end = start
                    .saturating_add(batch_chunks.saturating_mul(256))
                    .min(length);
                if let Some(source) = source {
                    let heap = unsafe { heap_ref(pointer) };
                    let bytes = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
                    buffer.as_mut_vec().extend_from_slice(&bytes[start..end]);
                } else {
                    buffer.as_mut_vec().resize(end, value as u8);
                }
                start = end;
            }
        }
    }
    if source.is_some() {
        let data = buffer.as_mut_vec();
        if width == 8 {
            data[index..index + 8].copy_from_slice(&value.to_be_bytes());
        } else {
            data[index] = value as u8;
        }
    }
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let result = unsafe { heap_mut(pointer) }
                .heap
                .allocate_bytes_chunk(&mut buffer, &mut cursor);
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

pub(crate) unsafe fn allocate_host_bytes(
    context: &mut ScalarContext,
    bytes: &[u8],
) -> Result<u64, u32> {
    if context.heap_data.is_null() {
        return Err(STATUS_INVALID_CONTROL);
    }
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let result = unsafe { allocate_host_bytes_inner(context, bytes) };
    unsafe { AotHeap::sync_to_context_ptr(context) };
    result
}

unsafe fn allocate_host_bytes_inner(context: &mut ScalarContext, bytes: &[u8]) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { acquire_managed_buffer(context, bytes.len()) }?;
    buffer.as_mut_vec().extend_from_slice(bytes);
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let result = unsafe { heap_mut(pointer) }
                .heap
                .allocate_bytes_chunk(&mut buffer, &mut cursor);
            match result {
                Ok(Some(reference)) => {
                    return Ok(reference.encoded());
                }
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

pub(super) use super::strings::string_literal;
use super::strings::{
    allocate_short_string, bytes_literal, equal_strings, format_i64_decimal, string_call,
};

pub(crate) unsafe extern "C" fn heap_call(
    context: *mut ScalarContext,
    operation: u32,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if context.is_null() || output.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    let context = unsafe { &mut *context };
    if context.heap_data.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let status = unsafe { heap_call_inner(context, operation, argument, output) };
    unsafe { AotHeap::sync_to_context_ptr(context) };
    status
}

unsafe fn heap_call_inner(
    context: &mut ScalarContext,
    operation: u32,
    argument: u64,
    output: *mut u64,
) -> u32 {
    let pointer = context.heap_data.cast::<AotHeap>();
    if operation == wings_abi::HEAP_EQUAL_STRINGS {
        if argument == 0 {
            return STATUS_INVALID_ROOT;
        }
        let arguments = unsafe { *(argument as usize as *const [i64; 3]) };
        return match unsafe { equal_strings(context, arguments) } {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if matches!(
        operation,
        wings_abi::HEAP_RECORD_NEW | wings_abi::HEAP_RECORD_FIELD
    ) {
        if argument == 0 {
            return STATUS_INVALID_ROOT;
        }
        let arguments = argument as usize as *const u64;
        let schema = unsafe { *arguments };
        let Some(named) = usize::try_from(schema)
            .ok()
            .and_then(|index| unsafe { heap_ref(pointer) }.named.get(index))
            .copied()
        else {
            return STATUS_INVALID_ROOT;
        };
        let result = if operation == wings_abi::HEAP_RECORD_NEW {
            let mut values = [RecordValue::Unit; 8];
            for (index, value) in values[..named.count].iter_mut().enumerate() {
                let encoded = unsafe { *arguments.add(index + 1) } as i64;
                let ty = named.types[index];
                *value = if ty.is_reference() {
                    match unsafe { heap_ref(pointer) }.typed_reference(ty, encoded) {
                        Ok(reference) => RecordValue::Ref(reference),
                        Err(status) => return status,
                    }
                } else if ty == wings_abi::ValueType::Pid && encoded >= 0 {
                    RecordValue::Int(encoded)
                } else if ty.accepts(encoded) {
                    match ty {
                        wings_abi::ValueType::Int => RecordValue::Int(encoded),
                        wings_abi::ValueType::Bool => RecordValue::Bool(encoded != 0),
                        _ => RecordValue::Unit,
                    }
                } else {
                    return STATUS_INVALID_ROOT;
                };
            }
            let layout = unsafe { heap_ref(pointer) }
                .heap
                .layout_for_index(named.layout_index);
            unsafe { allocate_managed(context, layout, &values[..named.count]) }
        } else {
            let reference = unsafe { *arguments.add(1) };
            let field = unsafe { *arguments.add(2) };
            let Ok(index) = usize::try_from(field) else {
                return STATUS_INVALID_ROOT;
            };
            if index >= named.count {
                return STATUS_INVALID_ROOT;
            }
            let heap = unsafe { heap_ref(pointer) };
            let Ok(reference) = heap.typed_reference(
                wings_abi::ValueType::RecordRef(schema as u16),
                reference as i64,
            ) else {
                return STATUS_INVALID_ROOT;
            };
            heap.heap
                .get(reference, index)
                .map(|value| match value {
                    RecordValue::Int(value) => value as u64,
                    RecordValue::Bool(value) => u64::from(value),
                    RecordValue::Unit => 0,
                    RecordValue::Ref(value) => value.encoded(),
                })
                .map_err(|_| STATUS_INVALID_ROOT)
        };
        return match result {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    let inplace = (operation & wings_abi::HEAP_OP_INPLACE_FLAG) != 0;
    let base_op = operation & !wings_abi::HEAP_OP_INPLACE_FLAG;
    if base_op == wings_abi::HEAP_FORMAT_STRING {
        return match unsafe { super::format::format_string(context, inplace, argument as usize) } {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if (wings_abi::HEAP_STRING_FROM_BYTES..=wings_abi::HEAP_STRING_LITERAL).contains(&base_op)
        || matches!(
            base_op,
            wings_abi::HEAP_STRING_AT | wings_abi::HEAP_STRING_SLICE
        )
    {
        if argument == 0 {
            return STATUS_INVALID_ROOT;
        }
        let arguments = unsafe { *(argument as usize as *const [i64; 3]) };
        if inplace && base_op == wings_abi::HEAP_CONCAT_STRINGS {
            match unsafe { super::format::try_concat_in_place(context, arguments) } {
                Ok(Some(value)) => {
                    unsafe { *output = value };
                    return STATUS_OK;
                }
                Ok(None) => {}
                Err(status) => return status,
            }
        }
        let result = if base_op == wings_abi::HEAP_STRING_LITERAL {
            unsafe { string_literal(context, arguments) }
        } else {
            unsafe { string_call(context, base_op, arguments) }
        };
        return match result {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if operation == wings_abi::HEAP_BYTES_LITERAL {
        if argument == 0 {
            return STATUS_INVALID_ROOT;
        }
        let arguments = unsafe { *(argument as usize as *const [i64; 3]) };
        return match unsafe { bytes_literal(context, arguments) } {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if matches!(
        operation,
        wings_abi::HEAP_INT_TO_STRING | wings_abi::HEAP_BOOL_TO_STRING
    ) {
        let mut decimal = [0u8; 24];
        let text: &[u8] = if operation == wings_abi::HEAP_INT_TO_STRING {
            format_i64_decimal(argument as i64, &mut decimal)
        } else {
            match argument {
                0 => b"false",
                1 => b"true",
                _ => return STATUS_INVALID_ROOT,
            }
        };
        return match unsafe { allocate_short_string(context, text) } {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if (wings_abi::HEAP_FILL_BYTES..=wings_abi::HEAP_REPLACE_I64_BE).contains(&base_op) {
        if argument == 0 {
            return STATUS_INVALID_ROOT;
        }
        let arguments = unsafe { *(argument as usize as *const [i64; 3]) };
        return match unsafe { byte_call(context, base_op, inplace, arguments) } {
            Ok(value) => {
                unsafe { *output = value };
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if operation == wings_abi::HEAP_FAIL_MESSAGE {
        let heap = unsafe { heap_mut(pointer) };
        let Ok(reference) = heap.heap.import_reference(argument) else {
            return STATUS_INVALID_ROOT;
        };
        let Ok((bytes, _)) = heap.heap.string_view(reference) else {
            return STATUS_INVALID_ROOT;
        };
        let Ok(text) = std::str::from_utf8(bytes) else {
            return wings_abi::STATUS_INVALID_STRING;
        };
        let mut len = text.len().min(wings_abi::MAX_FAULT_MESSAGE_BYTES);
        while len > 0 && !text.is_char_boundary(len) {
            len -= 1;
        }
        let message: Box<str> = Box::from(&text[..len]);
        heap.fault_message = Some(message);
        unsafe {
            *output = 0;
        }
        return wings_abi::STATUS_FAILED;
    }
    if operation == HEAP_COLLECT {
        if let Err(status) = unsafe { collect_managed(context) } {
            return status;
        }
        unsafe {
            *output = 0;
        }
        return STATUS_OK;
    }
    if operation == HEAP_EMPTY_INTS {
        if let Some(reference) = unsafe { heap_ref(pointer) }.valid_cached_empty_list() {
            unsafe {
                *output = reference.encoded();
            }
            return STATUS_OK;
        }
        let layout = unsafe { heap_ref(pointer) }.heap.layout_for_index(0);
        return match unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) } {
            Ok(value) => {
                let heap = unsafe { heap_mut(pointer) };
                heap.cached_empty_list = heap.heap.import_reference(value).ok();
                unsafe {
                    *output = value;
                }
                STATUS_OK
            }
            Err(status) => status,
        };
    }
    if operation == HEAP_PREPEND_INT || operation == HEAP_PREPEND_REF {
        let (layout, values) = {
            let heap = unsafe { heap_ref(pointer) };
            let Ok(tail) = heap.list_reference(unsafe { *output }) else {
                return STATUS_INVALID_ROOT;
            };
            let (layout, values) = if operation == HEAP_PREPEND_INT {
                (
                    heap.heap.layout_for_index(1),
                    [RecordValue::Int(argument as i64), RecordValue::Ref(tail)],
                )
            } else {
                let Ok(head) = heap.heap.import_reference(argument) else {
                    return STATUS_INVALID_ROOT;
                };
                (
                    heap.heap.layout_for_index(2),
                    [RecordValue::Ref(head), RecordValue::Ref(tail)],
                )
            };
            (layout, values)
        };
        match unsafe { allocate_managed(context, layout, &values) } {
            Ok(value) => {
                unsafe {
                    *output = value;
                }
                return STATUS_OK;
            }
            Err(status) => return status,
        }
    }
    let heap = unsafe { heap_mut(pointer) };
    let value = match operation {
        HEAP_HEAD_INT | HEAP_TAIL_INTS | HEAP_HEAD_REF | HEAP_TAIL_REFS | HEAP_IS_EMPTY_INTS => {
            let Ok(reference) = heap.list_reference(argument) else {
                return STATUS_INVALID_ROOT;
            };
            let empty = heap
                .heap
                .has_layout(reference, heap.heap.layout_for_index(0))
                .unwrap_or(false);
            if operation == HEAP_IS_EMPTY_INTS {
                u64::from(empty)
            } else if empty {
                return STATUS_EMPTY_LIST;
            } else {
                let expected = if matches!(operation, HEAP_HEAD_INT | HEAP_TAIL_INTS) {
                    heap.heap.layout_for_index(1)
                } else {
                    heap.heap.layout_for_index(2)
                };
                if !heap.heap.has_layout(reference, expected).unwrap_or(false) {
                    return STATUS_INVALID_ROOT;
                }
                let field = usize::from(matches!(operation, HEAP_TAIL_INTS | HEAP_TAIL_REFS));
                match heap.heap.get(reference, field) {
                    Ok(RecordValue::Int(value)) if operation == HEAP_HEAD_INT => value as u64,
                    Ok(RecordValue::Ref(r)) if operation != HEAP_HEAD_INT => r.encoded(),
                    _ => return STATUS_INVALID_ROOT,
                }
            }
        }
        _ => return STATUS_INVALID_CONTROL,
    };
    unsafe { *output = value };
    STATUS_OK
}
