use super::ops::{acquire_managed_buffer, heap_mut, heap_ref};
use super::strings::format_i64_decimal;
use super::*;

#[derive(Clone, Copy)]
enum ResolvedPiece {
    Empty,
    Literal {
        offset: usize,
        byte_len: usize,
    },
    String {
        reference: HeapRef,
        byte_len: usize,
        char_len: usize,
    },
    Scalar {
        slot_idx: u8,
        byte_len: u8,
    },
}

pub(super) unsafe fn try_concat_in_place(
    context: &mut ScalarContext,
    arguments: [i64; 3],
) -> Result<Option<u64>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let (left, right, right_len, right_chars) = {
        let heap = unsafe { heap_ref(pointer) };
        let left = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right = heap
            .heap
            .import_reference(arguments[1] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (left_bytes, _) = heap
            .heap
            .string_view(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (right_bytes, right_chars) = heap
            .heap
            .string_view(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if left_bytes
            .len()
            .checked_add(right_bytes.len())
            .is_none_or(|n| n > crate::heap::MAX_BYTES)
        {
            return Err(wings_abi::STATUS_INVALID_STRING);
        }
        if left == right
            || heap.committed == Some(left)
            || !heap.heap.can_append_string_in_place(left)
        {
            return Ok(None);
        }
        (left, right, right_bytes.len(), right_chars)
    };
    if right_len == 0 {
        crate::execution::runtime_checkpoint(context, true)?;
        return Ok(Some(left.encoded()));
    }
    let mut rem_chunks = right_len.div_ceil(256);
    while rem_chunks > 0 {
        let granted = crate::execution::runtime_checkpoint_batch(context, rem_chunks)?;
        rem_chunks = rem_chunks.saturating_sub(granted);
    }
    let mut stack_tmp = [0u8; 512];
    let mut heap_tmp: Vec<u8> = Vec::new();
    let append_slice: &[u8] = {
        let heap = unsafe { heap_ref(pointer) };
        let right_bytes = heap
            .heap
            .string_bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if right_len <= stack_tmp.len() {
            stack_tmp[..right_len].copy_from_slice(right_bytes);
            &stack_tmp[..right_len]
        } else {
            if heap_tmp.try_reserve_exact(right_len).is_err() {
                return Ok(None);
            }
            heap_tmp.extend_from_slice(right_bytes);
            heap_tmp.as_slice()
        }
    };
    let heap = unsafe { heap_mut(pointer) };
    match heap
        .heap
        .try_append_string_in_place(left, append_slice, right_chars)
    {
        Ok(Some(new_ref)) => Ok(Some(new_ref.encoded())),
        Ok(None) | Err(_) => Ok(None),
    }
}

pub(super) unsafe fn format_string(
    context: &mut ScalarContext,
    inplace: bool,
    scratch_ptr: usize,
) -> Result<u64, u32> {
    if scratch_ptr == 0 {
        return Err(STATUS_INVALID_CONTROL);
    }
    let raw = scratch_ptr as *const u64;
    let blob_ptr = unsafe { *raw } as usize;
    let header = unsafe { *raw.add(1) };
    let blob_len = (header & 0xFFFF_FFFF) as usize;
    let piece_count = (header >> 32) as usize;
    if !(1..=wings_abi::MAX_FORMAT_PIECES).contains(&piece_count)
        || blob_len > crate::heap::MAX_BYTES
        || (blob_len > 0 && blob_ptr == 0)
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    let blob: &[u8] = if blob_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(blob_ptr as *const u8, blob_len) }
    };

    let pointer = context.heap_data.cast::<AotHeap>();
    let mut resolved = [ResolvedPiece::Empty; wings_abi::MAX_FORMAT_PIECES];
    let mut scalar_bufs = [[0u8; 24]; wings_abi::MAX_FORMAT_PIECES];
    let mut total_bytes = 0usize;
    let mut total_chars = 0usize;

    for idx in 0..piece_count {
        let desc = unsafe { *raw.add(2 + idx * 2) };
        let val = unsafe { *raw.add(2 + idx * 2 + 1) } as i64;
        let tag = desc & 0xFF;
        let (piece_bytes, piece_chars, item) = match tag {
            wings_abi::FORMAT_PIECE_LITERAL => {
                let offset = ((desc >> 8) & 0x00FF_FFFF) as usize;
                let len = (desc >> 32) as usize;
                let end = offset
                    .checked_add(len)
                    .filter(|&end| end <= blob_len)
                    .ok_or(wings_abi::STATUS_INVALID_STRING)?;
                let slice = &blob[offset..end];
                let chars = if slice.is_ascii() {
                    len
                } else {
                    std::str::from_utf8(slice)
                        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?
                        .chars()
                        .count()
                };
                (
                    len,
                    chars,
                    ResolvedPiece::Literal {
                        offset,
                        byte_len: len,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_STRING => {
                let heap = unsafe { heap_ref(pointer) };
                let reference = heap
                    .heap
                    .import_reference(val as u64)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let (bytes, chars) = heap
                    .heap
                    .string_view(reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                (
                    bytes.len(),
                    chars,
                    ResolvedPiece::String {
                        reference,
                        byte_len: bytes.len(),
                        char_len: chars,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_INT => {
                let formatted = format_i64_decimal(val, &mut scalar_bufs[idx]);
                let len = formatted.len();
                if len < scalar_bufs[idx].len() {
                    scalar_bufs[idx].copy_within(24 - len..24, 0);
                }
                (
                    len,
                    len,
                    ResolvedPiece::Scalar {
                        slot_idx: idx as u8,
                        byte_len: len as u8,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_BOOL => {
                let text: &[u8] = match val {
                    0 => b"false",
                    1 => b"true",
                    _ => return Err(STATUS_INVALID_ROOT),
                };
                scalar_bufs[idx][..text.len()].copy_from_slice(text);
                (
                    text.len(),
                    text.len(),
                    ResolvedPiece::Scalar {
                        slot_idx: idx as u8,
                        byte_len: text.len() as u8,
                    },
                )
            }
            _ => return Err(STATUS_INVALID_CONTROL),
        };
        total_bytes = total_bytes
            .checked_add(piece_bytes)
            .filter(|&total| total <= crate::heap::MAX_BYTES)
            .ok_or(wings_abi::STATUS_INVALID_STRING)?;
        total_chars = total_chars.saturating_add(piece_chars);
        resolved[idx] = item;
    }

    if inplace {
        if let ResolvedPiece::String {
            reference: lhs_ref,
            byte_len: lhs_bytes,
            char_len: lhs_chars,
        } = resolved[0]
        {
            let aliased = resolved[1..piece_count].iter().any(
                |p| matches!(p, ResolvedPiece::String { reference, .. } if *reference == lhs_ref),
            );
            let is_committed = unsafe { heap_ref(pointer) }.committed == Some(lhs_ref);
            if !aliased && !is_committed {
                let append_len = total_bytes - lhs_bytes;
                let append_chars = total_chars - lhs_chars;
                if append_len == 0 {
                    crate::execution::runtime_checkpoint(context, true)?;
                    return Ok(lhs_ref.encoded());
                }
                if append_len <= 1024 {
                    let mut rem_chunks = append_len.div_ceil(256);
                    while rem_chunks > 0 {
                        let granted =
                            crate::execution::runtime_checkpoint_batch(context, rem_chunks)?;
                        rem_chunks = rem_chunks.saturating_sub(granted);
                    }
                    let mut tail_buf = [0u8; 1024];
                    let mut cursor = 0usize;
                    let heap_ro = unsafe { heap_ref(pointer) };
                    for item in &resolved[1..piece_count] {
                        match *item {
                            ResolvedPiece::Empty => {}
                            ResolvedPiece::Literal { offset, byte_len } => {
                                tail_buf[cursor..cursor + byte_len]
                                    .copy_from_slice(&blob[offset..offset + byte_len]);
                                cursor += byte_len;
                            }
                            ResolvedPiece::String { reference, .. } => {
                                let src = heap_ro
                                    .heap
                                    .string_bytes(reference)
                                    .map_err(|_| STATUS_INVALID_ROOT)?;
                                tail_buf[cursor..cursor + src.len()].copy_from_slice(src);
                                cursor += src.len();
                            }
                            ResolvedPiece::Scalar { slot_idx, byte_len } => {
                                let len = usize::from(byte_len);
                                tail_buf[cursor..cursor + len]
                                    .copy_from_slice(&scalar_bufs[usize::from(slot_idx)][..len]);
                                cursor += len;
                            }
                        }
                    }
                    if let Ok(Some(new_ref)) = unsafe { heap_mut(pointer) }
                        .heap
                        .try_append_string_in_place(lhs_ref, &tail_buf[..cursor], append_chars)
                    {
                        return Ok(new_ref.encoded());
                    }
                }
            }
        }
    }

    let mut buffer = unsafe { acquire_managed_buffer(context, total_bytes) }?;
    if total_bytes == 0 {
        crate::execution::runtime_checkpoint(context, true)?;
    }
    for item in &resolved[..piece_count] {
        match *item {
            ResolvedPiece::Empty => {}
            ResolvedPiece::Literal { offset, byte_len } => {
                // Literal slices were already UTF-8 validated during piece
                // resolution above, so copy validated chunks directly.
                let mut pos = 0;
                while pos < byte_len {
                    let granted = crate::execution::runtime_checkpoint_batch(
                        context,
                        (byte_len - pos).div_ceil(256),
                    )?;
                    let end = pos
                        .saturating_add(granted.saturating_mul(256))
                        .min(byte_len);
                    buffer
                        .as_mut_vec()
                        .extend_from_slice(&blob[offset + pos..offset + end]);
                    pos = end;
                }
            }
            ResolvedPiece::String {
                reference,
                byte_len,
                ..
            } => {
                let mut pos = 0;
                while pos < byte_len {
                    let granted = crate::execution::runtime_checkpoint_batch(
                        context,
                        (byte_len - pos).div_ceil(256),
                    )?;
                    let end = pos
                        .saturating_add(granted.saturating_mul(256))
                        .min(byte_len);
                    let src = unsafe { heap_ref(pointer) }
                        .heap
                        .string_bytes(reference)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    buffer.as_mut_vec().extend_from_slice(&src[pos..end]);
                    pos = end;
                }
            }
            ResolvedPiece::Scalar { slot_idx, byte_len } => {
                let len = usize::from(byte_len);
                if len > 0 {
                    crate::execution::runtime_checkpoint(context, true)?;
                    buffer
                        .as_mut_vec()
                        .extend_from_slice(&scalar_bufs[usize::from(slot_idx)][..len]);
                }
            }
        }
    }

    let mut buffer = Some(buffer);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { heap_mut(pointer) }.heap.allocate_string_chunk(
                &mut buffer,
                total_chars,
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
