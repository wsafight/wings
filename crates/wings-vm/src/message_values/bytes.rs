use std::sync::Arc;

use super::{ListPayload, MAX_MESSAGE_BYTES};
use crate::{Reservation, ResourceAccount, Resources};

#[derive(Clone)]
pub(crate) struct SharedSegment {
    pub(crate) data: Arc<[u8]>,
    pub(crate) char_len: Option<u32>,
}

#[derive(Default)]
pub(crate) struct BytePayload {
    pub mask: u64,
    pub string_mask: u64,
    pub(crate) shared_mask: u64,
    pub(crate) validated_utf8_mask: u64,
    pub data: Vec<u8>,
    pub shared: Option<Arc<[u8]>>,
    /// Cached UTF-8 character count for the payload's string bytes. For a
    /// single-shared layout this describes the shared segment itself and is
    /// valid regardless of how many fields the mask carries (the segment is
    /// per-field metadata). For inline storage it is only meaningful when the
    /// payload carries exactly one byte field — `inline_char_len` enforces
    /// that distinction so a multi-field payload can never confuse one
    /// field's count for another's.
    pub(crate) char_len: Option<u32>,
    pub(crate) shared_segments: Option<Box<[SharedSegment]>>,
    charge: Option<Reservation>,
    reply: Option<crate::BytesReply>,
    record_reply: Option<crate::RecordReply>,
    completion: bool,
}

impl BytePayload {
    #[cfg(test)]
    pub(crate) fn empty_ref() -> &'static Self {
        static EMPTY: BytePayload = BytePayload {
            mask: 0,
            string_mask: 0,
            shared_mask: 0,
            validated_utf8_mask: 0,
            data: Vec::new(),
            shared: None,
            char_len: None,
            shared_segments: None,
            charge: None,
            reply: None,
            record_reply: None,
            completion: false,
        };
        &EMPTY
    }

    pub(crate) fn new(account: &ResourceAccount, mask: u64, length: usize) -> Result<Self, String> {
        if mask == 0 || length > MAX_MESSAGE_BYTES {
            return Err("invalid byte message capacity or mask".into());
        }
        let charge = account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)
            .map_err(|error| error.to_string())?;
        if data.capacity() != length {
            return Err("allocator changed byte message capacity".into());
        }
        Ok(Self {
            mask,
            string_mask: 0,
            shared_mask: 0,
            validated_utf8_mask: 0,
            data,
            shared: None,
            char_len: None,
            shared_segments: None,
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
        })
    }

    pub(crate) fn from_shared_with_meta(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        shared: Arc<[u8]>,
        char_len: Option<u32>,
    ) -> Result<Self, String> {
        if mask == 0
            || shared_mask.count_ones() != 1
            || (shared_mask & !mask) != 0
            || shared.len() > MAX_MESSAGE_BYTES
        {
            return Err("invalid shared byte message capacity or mask".into());
        }
        let charge = account.reserve(Resources {
            bytes: shared.len() as u64,
            ..Resources::default()
        })?;
        Ok(Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask: string_mask,
            data: Vec::new(),
            shared: Some(shared),
            char_len,
            shared_segments: None,
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
        })
    }

    pub(crate) fn from_mixed_segments(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        inline_length: usize,
        segments: Box<[SharedSegment]>,
    ) -> Result<Self, String> {
        Self::try_from_mixed_segments(
            account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            segments,
        )
        .map_err(|(error, _)| error)
    }

    /// Like `from_mixed_segments`, but hands `segments` back on failure so a
    /// caller can retry (e.g. after releasing spare buffers) without cloning
    /// the segment list up front.
    pub(crate) fn try_from_mixed_segments(
        account: &ResourceAccount,
        mask: u64,
        string_mask: u64,
        shared_mask: u64,
        inline_length: usize,
        segments: Box<[SharedSegment]>,
    ) -> Result<Self, (String, Box<[SharedSegment]>)> {
        // Bill each backing allocation once: several message fields may
        // reference the same source buffer, and promotion hands out clones of
        // one shared `Arc`, so summing segment lengths naively would charge
        // the same bytes multiple times. Use a fixed stack array (at most 64
        // fields per mask) so this path never allocates on the Rust heap.
        let mut unique_ptrs = [0usize; 64];
        let mut unique_len = 0usize;
        let mut shared_bytes = 0usize;
        for segment in segments.iter() {
            let ptr = Arc::as_ptr(&segment.data) as *const () as usize;
            if unique_ptrs[..unique_len].contains(&ptr) {
                continue;
            }
            shared_bytes += segment.data.len();
            if unique_len < unique_ptrs.len() {
                unique_ptrs[unique_len] = ptr;
                unique_len += 1;
            }
        }
        let total = inline_length
            .checked_add(shared_bytes)
            .filter(|&n| n <= MAX_MESSAGE_BYTES)
            .ok_or_else(|| "invalid mixed byte message capacity".to_string());
        let total = match total {
            Ok(total) => total,
            Err(error) => return Err((error, segments)),
        };
        if mask == 0
            || (shared_mask & !mask) != 0
            || segments.len() != shared_mask.count_ones() as usize
        {
            return Err(("invalid mixed byte message mask".into(), segments));
        }
        let charge = match account.reserve(Resources {
            bytes: total as u64,
            ..Resources::default()
        }) {
            Ok(charge) => charge,
            Err(error) => return Err((error, segments)),
        };
        let mut data = Vec::new();
        if inline_length > 0 {
            if let Err(error) = data.try_reserve_exact(inline_length) {
                return Err((error.to_string(), segments));
            }
            if data.capacity() != inline_length {
                return Err(("allocator changed byte message capacity".into(), segments));
            }
        }
        Ok(Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask: string_mask,
            data,
            shared: None,
            char_len: None,
            shared_segments: Some(segments),
            charge: Some(charge),
            reply: None,
            record_reply: None,
            completion: false,
        })
    }

    pub(crate) fn completion(reply: Option<crate::BytesReply>) -> Self {
        Self {
            mask: 4,
            reply,
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn empty_completion(mask: u64, string_mask: u64) -> Self {
        Self {
            mask,
            string_mask,
            validated_utf8_mask: string_mask,
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn record_completion(
        reply: crate::RecordReply,
        mask: u64,
        string_mask: u64,
    ) -> Self {
        let shared_mask = reply.shared_mask() << 2;
        let validated_utf8_mask = reply.validated_utf8_mask() << 2;
        Self {
            mask,
            string_mask,
            shared_mask,
            validated_utf8_mask,
            record_reply: Some(reply),
            completion: true,
            ..Self::default()
        }
    }

    pub(crate) fn string_completion(reply: Option<crate::StringReply>) -> Self {
        let mut payload = Self::completion(reply.map(|reply| reply.storage()));
        payload.string_mask = 4;
        payload.validated_utf8_mask = 4;
        payload
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.shared
            .as_deref()
            .or_else(|| self.reply.as_ref().map(crate::BytesReply::as_slice))
            .or_else(|| self.record_reply.as_ref().map(crate::RecordReply::bytes))
            .unwrap_or(&self.data)
    }

    #[inline]
    pub(crate) fn shared_entry_at(&self, index: usize) -> Option<(&Arc<[u8]>, Option<usize>)> {
        if let Some(reply) = &self.reply {
            return (index == 2).then(|| reply.shared_entry()).flatten();
        }
        if let Some(rec) = &self.record_reply {
            return index
                .checked_sub(2)
                .and_then(|inner| rec.payload_bytes().shared_entry_at(inner));
        }
        let bit = 1u64 << index;
        if (self.shared_mask & bit) == 0 {
            return None;
        }
        if let Some(single) = &self.shared {
            return Some((single, self.char_len.map(|n| n as usize)));
        }
        let seg_idx = (self.shared_mask & (bit - 1)).count_ones() as usize;
        let seg = self.shared_segments.as_deref()?.get(seg_idx)?;
        Some((&seg.data, seg.char_len.map(|n| n as usize)))
    }

    /// Cached character count for an *inline* string field, covering both
    /// direct messages and reply completions. Unlike shared segments — whose
    /// counts are per-segment metadata — one payload-level count can only
    /// describe a payload carrying exactly one byte field, so single-shared
    /// layouts with extra zero-length fields deliberately report `None` here
    /// even though `shared_entry_at` still serves the segment's own count.
    #[inline]
    pub(crate) fn inline_char_len(&self, index: usize) -> Option<usize> {
        if let Some(reply) = &self.reply {
            return (index == 2)
                .then(|| reply.char_len())
                .flatten()
                .map(|n| n as usize);
        }
        if let Some(rec) = &self.record_reply {
            return index
                .checked_sub(2)
                .and_then(|inner| rec.payload_bytes().inline_char_len(inner));
        }
        if self.mask.count_ones() != 1 || (self.shared_mask & (1u64 << index)) != 0 {
            return None;
        }
        self.char_len.map(|n| n as usize)
    }

    #[inline]
    pub(crate) fn segment_slice(&self, index: usize, encoded_arg: i64) -> &[u8] {
        if let Some((shared, _)) = self.shared_entry_at(index) {
            return shared.as_ref();
        }
        let (start, length) = ListPayload::segment(encoded_arg);
        &self.as_slice()[start..start + length]
    }

    pub(crate) fn take_charge(&mut self) -> Option<Reservation> {
        self.charge.take()
    }

    pub(crate) fn is_trivially_empty(&self) -> bool {
        self.mask == 0
            && self.string_mask == 0
            && self.shared_mask == 0
            && self.data.is_empty()
            && self.data.capacity() == 0
            && self.shared.is_none()
            && self.shared_segments.is_none()
            && self.charge.is_none()
            && self.reply.is_none()
            && self.record_reply.is_none()
            && !self.completion
    }

    pub(crate) fn valid(&self, arguments: &[i64], expected_mask: u64) -> bool {
        if arguments.len() > 64
            || self.mask != expected_mask
            || (self.string_mask & !self.mask) != 0
            || (self.shared_mask & !self.mask) != 0
            || (self.validated_utf8_mask & !self.string_mask) != 0
            || self.data.capacity() != self.data.len()
            || (arguments.len() < 64 && self.mask >> arguments.len() != 0)
        {
            return false;
        }
        if self.completion {
            if !self.data.is_empty()
                || self.shared.is_some()
                || self.shared_segments.is_some()
                || self.charge.is_some()
            {
                return false;
            }
            if let Some(reply) = &self.reply {
                if self.record_reply.is_some()
                    || self.mask != 4
                    || self.shared_mask != 0
                    || !matches!(self.string_mask, 0 | 4)
                    || reply.as_slice().len() > MAX_MESSAGE_BYTES
                {
                    return false;
                }
                let Some(&arg2) = arguments.get(2) else {
                    return false;
                };
                return ListPayload::segment(arg2) == (0, reply.as_slice().len());
            }
            if let Some(rec) = &self.record_reply {
                if self.mask != rec.bytes_mask() << 2
                    || self.string_mask != rec.string_mask() << 2
                    || self.shared_mask != rec.shared_mask() << 2
                    || arguments.len() < 2
                {
                    return false;
                }
                return rec.payload_bytes().valid(&arguments[2..], rec.bytes_mask());
            }
            // Empty failed/timed-out completion: all masked segments must be `(0, 0)`.
            if self.shared_mask != 0 {
                return false;
            }
            for (index, &argument) in arguments.iter().enumerate() {
                if (self.mask & (1u64 << index)) != 0 && ListPayload::segment(argument) != (0, 0) {
                    return false;
                }
            }
            return true;
        }
        if self.reply.is_some() || self.record_reply.is_some() {
            return false;
        }
        match (
            self.shared_mask.count_ones(),
            &self.shared,
            &self.shared_segments,
        ) {
            (0, None, None) => {}
            (1, Some(_), None) if self.data.is_empty() => {}
            (n, None, Some(segs)) if n >= 1 && segs.len() == n as usize => {}
            _ => return false,
        }
        let mut inline_cursor = 0usize;
        let mut unique_ptrs = [0usize; 64];
        let mut unique_len = 0usize;
        let mut shared_total = 0usize;
        for (index, &argument) in arguments.iter().enumerate() {
            let bit = 1u64 << index;
            if (self.mask & bit) == 0 {
                continue;
            }
            let (start, length) = ListPayload::segment(argument);
            if (self.shared_mask & bit) != 0 {
                let Some((arc, _)) = self.shared_entry_at(index) else {
                    return false;
                };
                if start != 0 || length != arc.len() {
                    return false;
                }
                let ptr = Arc::as_ptr(arc) as *const () as usize;
                if !unique_ptrs[..unique_len].contains(&ptr) {
                    let Some(next) = shared_total.checked_add(length) else {
                        return false;
                    };
                    shared_total = next;
                    if unique_len < unique_ptrs.len() {
                        unique_ptrs[unique_len] = ptr;
                        unique_len += 1;
                    }
                }
            } else {
                if start != inline_cursor || length > self.data.len().saturating_sub(inline_cursor)
                {
                    return false;
                }
                inline_cursor += length;
            }
        }
        if inline_cursor != self.data.len() {
            return false;
        }
        let Some(total_bytes) = inline_cursor
            .checked_add(shared_total)
            .filter(|&total| total <= MAX_MESSAGE_BYTES)
        else {
            return false;
        };
        self.charge.as_ref().map(|charge| charge.amount().bytes)
            == (self.mask != 0).then_some(total_bytes as u64)
    }

    pub(crate) fn transfer_checked(
        &mut self,
        target: &ResourceAccount,
    ) -> Result<(), crate::VmError> {
        if self.completion {
            return Err(crate::VmError::Other(
                "shared byte completion cannot be transferred as a message",
            ));
        }
        if let Some(charge) = &mut self.charge {
            charge.transfer_checked(target)?;
        }
        Ok(())
    }
}
