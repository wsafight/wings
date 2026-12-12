use super::ops::{acquire_managed_buffer, heap_mut, heap_ref};
use super::*;

#[inline]
pub(super) fn utf8_chunk_chars(chunk: &[u8], has_more: bool) -> Result<(&str, usize), u32> {
    if chunk.is_ascii() {
        // SAFETY: ASCII bytes (< 0x80) are always valid UTF-8 and 1 char per byte.
        let text = unsafe { std::str::from_utf8_unchecked(chunk) };
        return Ok((text, chunk.len()));
    }
    let valid = match std::str::from_utf8(chunk) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && has_more => {
            std::str::from_utf8(&chunk[..error.valid_up_to()])
                .map_err(|_| wings_abi::STATUS_INVALID_STRING)?
        }
        Err(_) => return Err(wings_abi::STATUS_INVALID_STRING),
    };
    Ok((valid, valid.chars().count()))
}

#[inline]
pub(super) fn count_utf8_slice(bytes: &[u8]) -> Option<usize> {
    if bytes.is_ascii() {
        Some(bytes.len())
    } else {
        std::str::from_utf8(bytes).ok().map(|s| s.chars().count())
    }
}

unsafe fn validate_utf8_bytes_count(
    context: &mut ScalarContext,
    reference: HeapRef,
) -> Result<usize, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut offset = 0;
    let mut count = 0usize;
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        let data = heap
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if offset == data.len() {
            return Ok(count);
        }
        let end = (offset + 256).min(data.len());
        let (valid, chars) = utf8_chunk_chars(&data[offset..end], end < data.len())?;
        count += chars;
        offset += valid.len();
    }
}

unsafe fn string_byte_range(
    context: &mut ScalarContext,
    reference: HeapRef,
    start: usize,
    end: usize,
) -> Result<(usize, usize), u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    {
        let heap = unsafe { heap_ref(pointer) };
        let (data, total_chars) = heap
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if start > end || end > total_chars {
            return Err(wings_abi::STATUS_INVALID_STRING_INDEX);
        }
        if total_chars == data.len() {
            crate::execution::runtime_checkpoint(context, true)?;
            return Ok((start, end));
        }
    }
    let mut byte_offset = 0;
    let mut scalar_index = 0;
    let mut start_offset = (start == 0).then_some(0);
    let mut end_offset = (end == 0).then_some(0);
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let (chunk_bytes, found_start, found_end, total_bytes) = {
            let heap = unsafe { heap_ref(pointer) };
            let data = heap
                .heap
                .string_bytes(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if byte_offset == data.len() {
                (0, None, None, data.len())
            } else {
                let chunk_end = (byte_offset + 256).min(data.len());
                let chunk = &data[byte_offset..chunk_end];
                if chunk.is_ascii() {
                    let next_scalar = scalar_index + chunk.len();
                    let fs = (start >= scalar_index && start <= next_scalar)
                        .then(|| byte_offset + (start - scalar_index));
                    let fe = (end >= scalar_index && end <= next_scalar)
                        .then(|| byte_offset + (end - scalar_index));
                    scalar_index = next_scalar;
                    (chunk.len(), fs, fe, data.len())
                } else {
                    let (text, _) = utf8_chunk_chars(chunk, chunk_end < data.len())?;
                    let mut found_start = None;
                    let mut found_end = None;
                    for (offset, character) in text.char_indices() {
                        if scalar_index == start {
                            found_start = Some(byte_offset + offset);
                        }
                        if scalar_index == end {
                            found_end = Some(byte_offset + offset);
                        }
                        scalar_index += 1;
                        let next_offset = byte_offset + offset + character.len_utf8();
                        if scalar_index == start {
                            found_start = Some(next_offset);
                        }
                        if scalar_index == end {
                            found_end = Some(next_offset);
                        }
                    }
                    (text.len(), found_start, found_end, data.len())
                }
            }
        };
        if let Some(offset) = found_start {
            start_offset = Some(offset);
        }
        if let Some(offset) = found_end {
            end_offset = Some(offset);
        }
        if let (Some(start), Some(end)) = (start_offset, end_offset) {
            return Ok((start, end));
        }
        if byte_offset == total_bytes {
            if scalar_index == start {
                start_offset = Some(total_bytes);
            }
            if scalar_index == end {
                end_offset = Some(total_bytes);
            }
            return match (start_offset, end_offset) {
                (Some(start), Some(end)) => Ok((start, end)),
                _ => Err(wings_abi::STATUS_INVALID_STRING_INDEX),
            };
        }
        byte_offset += chunk_bytes;
    }
}

unsafe fn string_at(
    context: &mut ScalarContext,
    reference: HeapRef,
    index: usize,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let is_ascii = {
        let heap = unsafe { heap_ref(pointer) };
        let (data, total_chars) = heap
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if index >= total_chars {
            return Err(wings_abi::STATUS_INVALID_STRING_INDEX);
        }
        total_chars == data.len()
    };
    if is_ascii {
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        let data = heap
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        return Ok(u64::from(data[index]));
    }
    let end = index
        .checked_add(1)
        .ok_or(wings_abi::STATUS_INVALID_STRING_INDEX)?;
    let (start, end) = unsafe { string_byte_range(context, reference, index, end) }?;
    let heap = unsafe { heap_ref(pointer) };
    let data = heap
        .heap
        .string_bytes(reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let text =
        std::str::from_utf8(&data[start..end]).map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    Ok(text.chars().next().ok_or(wings_abi::STATUS_INVALID_ROOT)? as u32 as u64)
}

pub(super) unsafe fn string_call(
    context: &mut ScalarContext,
    operation: u32,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::{
        HEAP_CONCAT_STRINGS, HEAP_STRING_AT, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN,
        HEAP_STRING_SLICE, STATUS_INVALID_STRING, STATUS_INVALID_STRING_INDEX,
    };
    let pointer = context.heap_data.cast::<AotHeap>();
    let from_bytes = operation == HEAP_STRING_FROM_BYTES;
    let source = unsafe { heap_ref(pointer) }
        .heap
        .import_reference(arguments[0] as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    if operation == HEAP_STRING_LEN {
        let heap = unsafe { heap_ref(pointer) };
        // Same contract as the byte reads: codegen serves `StringLen` inline
        // without published roots, so this path must never allocate (the only
        // GC trigger) or checkpoint.
        let allocated_before = heap.heap.stats().allocated;
        let char_len = heap
            .heap
            .string_char_len(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
        return Ok(char_len as u64);
    }
    if operation == HEAP_STRING_AT {
        let index = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        return unsafe { string_at(context, source, index) };
    }
    let mut sources = [Some(source), None];
    let mut ranges = [(0, 0); 2];
    let mut char_counts = [0usize; 2];
    if from_bytes {
        char_counts[0] = unsafe { validate_utf8_bytes_count(context, source) }?;
    }
    if operation == HEAP_CONCAT_STRINGS {
        sources[1] = Some(
            unsafe { heap_ref(pointer) }
                .heap
                .import_reference(arguments[1] as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?,
        );
    }
    let mut lengths = [0usize; 2];
    for (index, reference) in sources.iter().enumerate() {
        if let Some(reference) = reference {
            let heap = unsafe { heap_ref(pointer) };
            if from_bytes {
                lengths[index] = heap
                    .heap
                    .bytes(*reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?
                    .len();
            } else {
                let (bytes, chars) = heap
                    .heap
                    .string_view(*reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                lengths[index] = bytes.len();
                char_counts[index] = chars;
            }
            ranges[index] = (0, lengths[index]);
        }
    }
    let mut result_chars = char_counts[0].saturating_add(char_counts[1]);
    if operation == HEAP_STRING_SLICE {
        let start = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        let slice_chars = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        let end = start
            .checked_add(slice_chars)
            .ok_or(STATUS_INVALID_STRING_INDEX)?;
        let (byte_start, byte_end) = unsafe { string_byte_range(context, source, start, end) }?;
        ranges[0] = (byte_start, byte_end - byte_start);
        lengths[0] = ranges[0].1;
        result_chars = slice_chars;
    }
    let length = lengths[0]
        .checked_add(lengths[1])
        .filter(|length| *length <= crate::heap::MAX_BYTES)
        .ok_or(STATUS_INVALID_STRING)?;
    let mut buffer = unsafe { acquire_managed_buffer(context, length) }?;
    for (reference, (source_offset, length)) in sources.into_iter().zip(ranges) {
        if let Some(reference) = reference {
            let mut chunk_offset = 0;
            while chunk_offset < length {
                let batch_chunks = crate::execution::runtime_checkpoint_batch(
                    context,
                    (length - chunk_offset).div_ceil(256),
                )?;
                let end = chunk_offset
                    .saturating_add(batch_chunks.saturating_mul(256))
                    .min(length);
                let heap = unsafe { heap_ref(pointer) };
                let data = if from_bytes {
                    heap.heap.bytes(reference)
                } else {
                    heap.heap.string_bytes(reference)
                }
                .map_err(|_| STATUS_INVALID_ROOT)?;
                buffer
                    .as_mut_vec()
                    .extend_from_slice(&data[source_offset + chunk_offset..source_offset + end]);
                chunk_offset = end;
            }
        }
    }
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { heap_mut(pointer) };
            let result = if operation == wings_abi::HEAP_STRING_BYTES {
                heap.heap.allocate_bytes_chunk(&mut buffer, &mut cursor)
            } else {
                heap.heap
                    .allocate_string_chunk(&mut buffer, result_chars, &mut cursor)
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

pub(super) unsafe fn string_literal(
    context: &mut ScalarContext,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let length = usize::try_from(arguments[1])
        .ok()
        .filter(|length| *length <= crate::heap::MAX_BYTES)
        .ok_or(wings_abi::STATUS_INVALID_STRING)?;
    if arguments[0] == 0 {
        return Err(wings_abi::STATUS_INVALID_STRING);
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { acquire_managed_buffer(context, length) }?;
    let mut offset = 0;
    let mut char_len = 0usize;
    while offset < length {
        let batch_chunks =
            crate::execution::runtime_checkpoint_batch(context, (length - offset).div_ceil(256))?;
        let data =
            unsafe { std::slice::from_raw_parts(arguments[0] as usize as *const u8, length) };
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(length);
        let (valid, chars) = utf8_chunk_chars(&data[offset..end], end < length)?;
        buffer.as_mut_vec().extend_from_slice(valid.as_bytes());
        char_len += chars;
        offset += valid.len();
    }
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { heap_mut(pointer) }.heap.allocate_string_chunk(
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

pub(super) fn format_i64_decimal(value: i64, out: &mut [u8; 24]) -> &[u8] {
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    let mut cursor = out.len();
    loop {
        cursor -= 1;
        out[cursor] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        cursor -= 1;
        out[cursor] = b'-';
    }
    &out[cursor..]
}

pub(super) unsafe fn allocate_short_string(
    context: &mut ScalarContext,
    text: &[u8],
) -> Result<u64, u32> {
    let length = text.len();
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { acquire_managed_buffer(context, length) }?;
    crate::execution::runtime_checkpoint(context, true)?;
    buffer.as_mut_vec().extend_from_slice(text);
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { heap_mut(pointer) }.heap.allocate_string_chunk(
                &mut buffer,
                length,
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

pub(super) unsafe fn bytes_literal(
    context: &mut ScalarContext,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let length = usize::try_from(arguments[1])
        .ok()
        .filter(|length| *length <= crate::heap::MAX_BYTES)
        .ok_or(wings_abi::STATUS_INVALID_BYTES)?;
    if arguments[0] == 0 {
        return Err(wings_abi::STATUS_INVALID_BYTES);
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { acquire_managed_buffer(context, length) }?;
    let mut offset = 0;
    while offset < length {
        let batch_chunks =
            crate::execution::runtime_checkpoint_batch(context, (length - offset).div_ceil(256))?;
        let data =
            unsafe { std::slice::from_raw_parts(arguments[0] as usize as *const u8, length) };
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(length);
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { heap_mut(pointer) }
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

pub(super) unsafe fn equal_strings(
    context: &mut ScalarContext,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let (left, right, left_meta, right_meta, same_ptr) = {
        let heap = unsafe { heap_ref(pointer) };
        let left = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right = heap
            .heap
            .import_reference(arguments[1] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (left_bytes, left_chars) = heap
            .heap
            .string_view(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (right_bytes, right_chars) = heap
            .heap
            .string_view(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        (
            left,
            right,
            (left_bytes.len(), left_chars),
            (right_bytes.len(), right_chars),
            std::ptr::eq(left_bytes.as_ptr(), right_bytes.as_ptr()),
        )
    };
    crate::execution::runtime_checkpoint(context, true)?;
    if left_meta != right_meta {
        return Ok(0);
    }
    let length = left_meta.0;
    if left == right || length == 0 || same_ptr {
        return Ok(1);
    }
    let mut start = 0;
    while start < length {
        let batch_chunks =
            crate::execution::runtime_checkpoint_batch(context, (length - start).div_ceil(256))?;
        let heap = unsafe { heap_ref(pointer) };
        let first = heap
            .heap
            .string_bytes(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let second = heap
            .heap
            .string_bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let end = start
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(length);
        if first[start..end] != second[start..end] {
            return Ok(0);
        }
        start = end;
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::{count_utf8_slice, format_i64_decimal, utf8_chunk_chars};

    #[test]
    fn utf8_chunk_chars_counts_ascii_and_multibyte_text_exactly() {
        let (text, chars) = utf8_chunk_chars(b"hello", false).unwrap();
        assert_eq!(text, "hello");
        assert_eq!(chars, 5);

        let multibyte = "héllo→".as_bytes();
        let (text, chars) = utf8_chunk_chars(multibyte, false).unwrap();
        assert_eq!(text, "héllo→");
        assert_eq!(chars, 6);
    }

    #[test]
    fn utf8_chunk_chars_tolerates_truncated_trailer_only_when_more_chunks_follow() {
        // Split "héllo" inside the two-byte `é` (0xC3 0xA9): the leading byte
        // is an incomplete sequence at the chunk end.
        let truncated = &[b'h', 0xC3];
        let (text, chars) = utf8_chunk_chars(truncated, true).unwrap();
        assert_eq!(text, "h");
        assert_eq!(chars, 1);
        // Without a following chunk the same bytes are invalid input.
        assert_eq!(
            utf8_chunk_chars(truncated, false).unwrap_err(),
            wings_abi::STATUS_INVALID_STRING
        );

        // A truncated sequence mid-chunk is never valid, continuation or not.
        let interrupted = &[b'h', 0xC3, b'x'];
        assert!(utf8_chunk_chars(interrupted, true).is_err());
        assert!(utf8_chunk_chars(interrupted, false).is_err());

        // A chunk boundary aligned exactly on a character edge counts fully.
        let exact = "hé".as_bytes();
        let (text, chars) = utf8_chunk_chars(exact, true).unwrap();
        assert_eq!(text, "hé");
        assert_eq!(chars, 2);
    }

    #[test]
    fn count_utf8_slice_counts_scalars_or_rejects_invalid_bytes() {
        assert_eq!(count_utf8_slice(b""), Some(0));
        assert_eq!(count_utf8_slice(b"abc"), Some(3));
        assert_eq!(count_utf8_slice("héllo→".as_bytes()), Some(6));
        assert_eq!(count_utf8_slice(&[0xFF, 0xFE]), None);
        assert_eq!(count_utf8_slice(&[b'a', 0xC3]), None);
    }

    #[test]
    fn format_i64_decimal_renders_zero_signs_and_extremes() {
        let mut out = [0u8; 24];
        assert_eq!(format_i64_decimal(0, &mut out), b"0");
        assert_eq!(format_i64_decimal(7, &mut out), b"7");
        assert_eq!(format_i64_decimal(1234567890, &mut out), b"1234567890");
        assert_eq!(format_i64_decimal(-1, &mut out), b"-1");
        assert_eq!(format_i64_decimal(-987, &mut out), b"-987");
        assert_eq!(
            format_i64_decimal(i64::MAX, &mut out),
            b"9223372036854775807"
        );
        // `unsigned_abs` keeps the minimum value renderable without overflow.
        assert_eq!(
            format_i64_decimal(i64::MIN, &mut out),
            b"-9223372036854775808"
        );
    }
}
