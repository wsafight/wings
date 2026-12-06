mod bytes;
#[cfg(test)]
mod tests;

pub(crate) use bytes::{BytePayload, SharedSegment};

use wings_abi::ValueType;

pub(crate) const MAX_ARGUMENTS: usize = 64;
pub(crate) const MAX_LIST_ELEMENTS: usize = 64;
pub(crate) const MAX_MESSAGE_BYTES: usize = 65536;
pub(crate) const INLINE_MESSAGE_ARGUMENTS: usize = 4;

pub(crate) enum MessageArguments {
    Inline {
        values: [i64; INLINE_MESSAGE_ARGUMENTS],
        len: u8,
    },
    Overflow(Box<[i64]>),
}

impl MessageArguments {
    pub(crate) fn from_inline(arguments: &[i64]) -> Self {
        assert!(arguments.len() <= INLINE_MESSAGE_ARGUMENTS);
        let mut values = [0; INLINE_MESSAGE_ARGUMENTS];
        values[..arguments.len()].copy_from_slice(arguments);
        Self::Inline {
            values,
            len: arguments.len() as u8,
        }
    }

    pub(crate) fn try_from_slice(arguments: &[i64]) -> Result<Self, &'static str> {
        if arguments.len() > MAX_ARGUMENTS {
            return Err("message argument limit exceeded");
        }
        if arguments.len() <= INLINE_MESSAGE_ARGUMENTS {
            return Ok(Self::from_inline(arguments));
        }
        let mut overflow = Vec::new();
        overflow
            .try_reserve_exact(arguments.len())
            .map_err(|_| "message argument allocation failed")?;
        if overflow.capacity() != arguments.len() {
            return Err("allocator changed message argument capacity");
        }
        overflow.extend_from_slice(arguments);
        Ok(Self::Overflow(overflow.into_boxed_slice()))
    }

    pub(crate) fn overflow_bytes(argument_count: usize) -> u64 {
        if argument_count <= INLINE_MESSAGE_ARGUMENTS {
            0
        } else {
            argument_count.saturating_mul(std::mem::size_of::<i64>()) as u64
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[i64] {
        match self {
            Self::Inline { values, len } => &values[..usize::from(*len)],
            Self::Overflow(overflow) => overflow,
        }
    }

    #[inline]
    pub(crate) fn as_mut_slice(&mut self) -> &mut [i64] {
        match self {
            Self::Inline { values, len } => &mut values[..usize::from(*len)],
            Self::Overflow(overflow) => overflow,
        }
    }
}

impl Default for MessageArguments {
    fn default() -> Self {
        Self::from_inline(&[])
    }
}

impl std::ops::Deref for MessageArguments {
    type Target = [i64];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

pub(crate) fn validate_scalar_types(
    types: &[ValueType],
    arguments: &[i64],
) -> Result<(), &'static str> {
    if arguments.len() != types.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("handler argument count mismatch");
    }
    for (value, ty) in arguments.iter().zip(types) {
        if ty.is_reference() {
            return Err("reference payload mismatch");
        }
        if !ty.accepts(*value) {
            return Err("scalar argument mismatch");
        }
    }
    Ok(())
}

pub(crate) fn validate_scalar_arguments(
    parameters: &[(String, ValueType)],
    arguments: &[i64],
) -> Result<(), &'static str> {
    if arguments.len() != parameters.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("handler argument count mismatch");
    }
    for (value, (_, ty)) in arguments.iter().zip(parameters) {
        if ty.is_reference() {
            return Err("reference payload mismatch");
        }
        if !ty.accepts(*value) {
            return Err("scalar argument mismatch");
        }
    }
    Ok(())
}

pub(crate) fn validate_message_payload(
    parameters: &[(String, ValueType)],
    arguments: &[i64],
    system: bool,
    allow_pid: bool,
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), &'static str> {
    if arguments.len() != parameters.len() || arguments.len() > MAX_ARGUMENTS {
        return Err("handler argument count mismatch");
    }
    let mut expected_list = 0u64;
    let mut expected_bytes = 0u64;
    let mut expected_strings = 0u64;
    for (index, (value, (_, ty))) in arguments.iter().zip(parameters).enumerate() {
        match ty {
            ValueType::ListRef => expected_list |= 1u64 << index,
            ValueType::BytesRef => expected_bytes |= 1u64 << index,
            ValueType::StringRef => {
                expected_bytes |= 1u64 << index;
                expected_strings |= 1u64 << index;
            }
            ValueType::RequestId if system && *value > 0 => {}
            ValueType::Pid if allow_pid && *value >= 0 => {}
            _ if ty.accepts(*value) => {}
            _ => return Err("scalar argument mismatch"),
        }
    }
    if !lists.valid(arguments, expected_list)
        || !bytes.valid(arguments, expected_bytes)
        || bytes.string_mask != expected_strings
    {
        return Err("reference payload mismatch");
    }
    Ok(())
}

pub(crate) const INLINE_LIST_ELEMENTS: usize = 8;

#[derive(Clone)]
pub(crate) struct ListValues {
    inline: [i64; INLINE_LIST_ELEMENTS],
    overflow: Option<Vec<i64>>,
    pub(crate) len: usize,
}

impl ListValues {
    fn try_reserve(&mut self, additional: usize) -> Result<(), &'static str> {
        if self.len + additional > MAX_LIST_ELEMENTS {
            return Err("list element limit exceeded");
        }
        if let Some(overflow) = self.overflow.as_mut() {
            overflow
                .try_reserve(additional)
                .map_err(|_| "list element allocation failed")
        } else if self.len + additional <= INLINE_LIST_ELEMENTS {
            Ok(())
        } else {
            let mut overflow = Vec::new();
            overflow
                .try_reserve_exact(self.len + additional)
                .map_err(|_| "list element allocation failed")?;
            if overflow.capacity() != self.len + additional {
                return Err("allocator changed list element capacity");
            }
            overflow.extend_from_slice(&self.inline[..self.len]);
            self.overflow = Some(overflow);
            Ok(())
        }
    }

    pub(crate) fn try_push(&mut self, value: i64) -> Result<(), &'static str> {
        self.try_reserve(1)?;
        if let Some(overflow) = self.overflow.as_mut() {
            overflow.push(value);
        } else {
            self.inline[self.len] = value;
        }
        self.len += 1;
        Ok(())
    }

    pub(crate) fn try_extend(&mut self, values: &[i64]) -> Result<(), &'static str> {
        self.try_reserve(values.len())?;
        if let Some(overflow) = self.overflow.as_mut() {
            overflow.extend_from_slice(values);
        } else {
            self.inline[self.len..self.len + values.len()].copy_from_slice(values);
        }
        self.len += values.len();
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[i64] {
        match &self.overflow {
            Some(overflow) => overflow.as_slice(),
            None => &self.inline[..self.len],
        }
    }

    fn overflow_bytes(&self) -> u64 {
        if self.len > INLINE_LIST_ELEMENTS {
            self.len as u64 * std::mem::size_of::<i64>() as u64
        } else {
            0
        }
    }
}

impl Default for ListValues {
    fn default() -> Self {
        Self {
            inline: [0; INLINE_LIST_ELEMENTS],
            overflow: None,
            len: 0,
        }
    }
}

impl std::ops::Deref for ListValues {
    type Target = [i64];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

#[derive(Clone, Default)]
pub(crate) struct ListPayload {
    pub mask: u64,
    pub values: ListValues,
}

impl ListPayload {
    pub(crate) fn empty_ref() -> &'static Self {
        static EMPTY: ListPayload = ListPayload {
            mask: 0,
            values: ListValues {
                inline: [0; INLINE_LIST_ELEMENTS],
                overflow: None,
                len: 0,
            },
        };
        &EMPTY
    }

    pub(crate) fn len(&self) -> usize {
        self.values.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.len == 0
    }

    pub(crate) fn overflow_bytes(&self) -> u64 {
        self.values.overflow_bytes()
    }

    pub(crate) fn max_overflow_bytes() -> u64 {
        MAX_LIST_ELEMENTS as u64 * std::mem::size_of::<i64>() as u64
    }

    pub(crate) fn valid(&self, arguments: &[i64], expected_mask: u64) -> bool {
        if arguments.len() > 64
            || self.mask != expected_mask
            || self.len() > MAX_LIST_ELEMENTS
            || (arguments.len() < 64 && self.mask >> arguments.len() != 0)
        {
            return false;
        }
        let mut cursor = 0;
        for (index, argument) in arguments.iter().enumerate() {
            if self.mask & (1u64 << index) != 0 {
                let (start, length) = Self::segment(*argument);
                if start != cursor || length > self.len() - cursor {
                    return false;
                }
                cursor += length;
            }
        }
        cursor == self.len()
    }

    pub(crate) fn segment(encoded: i64) -> (usize, usize) {
        (encoded as u32 as usize, ((encoded as u64) >> 32) as usize)
    }

    pub(crate) fn encode(start: usize, length: usize) -> i64 {
        ((length as u64) << 32 | start as u64) as i64
    }
}
