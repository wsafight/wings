use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use super::rpc::RouteError;

const SHRINK_CAP: usize = 4096;
const MAX_JSON_NODES: usize = 4096;
const MAX_JSON_OBJECT_FIELDS: usize = 256;

#[derive(Clone, Copy, Debug)]
pub(super) struct StrSpan {
    escaped: bool,
    start: u32,
    len: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum JNode {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float,
    Str(StrSpan),
    Array { start: u32, len: u32 },
    Object { start: u32, len: u32 },
}

/// Reusable arena for zero-allocation JSON-RPC envelope and argument decoding.
///
/// Unescaped strings borrow byte spans directly from the socket `input` slice;
/// escaped strings, array elements, and object entries reuse scratch buffers
/// across requests with `.reset()`, eliminating per-RPC `String`, `Vec<Value>`,
/// and `BTreeMap` heap allocations.
#[derive(Default)]
pub(super) struct JsonScratch {
    strings: String,
    items: Vec<JNode>,
    fields: Vec<(StrSpan, JNode)>,
    nodes: usize,
}

impl JsonScratch {
    #[inline]
    pub(super) fn reset(&mut self) {
        self.nodes = 0;
        self.strings.clear();
        if self.strings.capacity() > SHRINK_CAP {
            self.strings.shrink_to(SHRINK_CAP);
        }
        self.items.clear();
        if self.items.capacity() > 256 {
            self.items.shrink_to(256);
        }
        self.fields.clear();
        if self.fields.capacity() > 256 {
            self.fields.shrink_to(256);
        }
    }

    #[inline]
    fn charge_node<E: de::Error>(&mut self) -> Result<(), E> {
        self.nodes += 1;
        if self.nodes > MAX_JSON_NODES {
            return Err(E::custom("JSON request exceeds node limit"));
        }
        Ok(())
    }

    pub(super) fn parse_envelope<'a>(
        &'a mut self,
        input: &'a [u8],
    ) -> Result<(JsonView<'a>, &'a str, &'a [JNode]), String> {
        self.reset();
        let mut de = serde_json::Deserializer::from_slice(input);
        let (msg_span, args_range) = EnvelopeSeed {
            scratch: self,
            input,
        }
        .deserialize(&mut de)
        .map_err(|e| e.to_string())?;
        de.end().map_err(|e| e.to_string())?;
        let view = JsonView {
            input,
            strings: &self.strings,
            items: &self.items,
            fields: &self.fields,
        };
        let msg = view.resolve_str(msg_span);
        let args = view.slice_items(args_range.0, args_range.1);
        Ok((view, msg, args))
    }

    pub(super) fn parse_http_route<'a>(
        &'a mut self,
        path: &'a str,
        body: &'a [u8],
    ) -> Result<(JsonView<'a>, &'a str, &'a [JNode]), RouteError> {
        if path == "/" {
            return self.parse_envelope(body).map_err(RouteError::BadRequest);
        }
        let handler_name = path.trim_start_matches('/');
        if handler_name.is_empty() || handler_name.contains('/') {
            return Err(RouteError::NotFound);
        }
        self.reset();
        let trimmed = body.trim_ascii();
        if trimmed.is_empty() {
            let view = JsonView {
                input: trimmed,
                strings: &self.strings,
                items: &self.items,
                fields: &self.fields,
            };
            return Ok((view, handler_name, &[]));
        }
        let mut de = serde_json::Deserializer::from_slice(trimmed);
        let root = NodeSeed {
            scratch: self,
            input: trimmed,
        }
        .deserialize(&mut de)
        .map_err(|e| RouteError::BadRequest(e.to_string()))?;
        de.end()
            .map_err(|e| RouteError::BadRequest(e.to_string()))?;

        let (start, len) = match root {
            JNode::Array { start, len } => (start, len),
            JNode::Object { start, len: 0 } => {
                let _ = start;
                (0, 0)
            }
            JNode::Object { start, len: 1 } => {
                let (key_span, val_node) = self.fields[start as usize];
                let key_str = if key_span.escaped {
                    &self.strings[key_span.start as usize..(key_span.start + key_span.len) as usize]
                } else {
                    unsafe {
                        std::str::from_utf8_unchecked(
                            &trimmed
                                [key_span.start as usize..(key_span.start + key_span.len) as usize],
                        )
                    }
                };
                let args_array = match val_node {
                    JNode::Array {
                        start: a_start,
                        len: a_len,
                    } if key_str == "args" => Some((a_start, a_len)),
                    _ => None,
                };
                if let Some((a_start, a_len)) = args_array {
                    (a_start, a_len)
                } else {
                    let idx = self.items.len() as u32;
                    self.items.push(root);
                    (idx, 1)
                }
            }
            JNode::Object { .. } => {
                let idx = self.items.len() as u32;
                self.items.push(root);
                (idx, 1)
            }
            _ => {
                return Err(RouteError::BadRequest(
                    "expected JSON array or object body".into(),
                ));
            }
        };
        let view = JsonView {
            input: trimmed,
            strings: &self.strings,
            items: &self.items,
            fields: &self.fields,
        };
        let args = view.slice_items(start, len);
        Ok((view, handler_name, args))
    }

    #[inline]
    fn record_borrowed_str(&mut self, s: &str, base: usize, end: usize) -> StrSpan {
        let ptr = s.as_ptr() as usize;
        if ptr >= base && ptr + s.len() <= end {
            StrSpan {
                escaped: false,
                start: (ptr - base) as u32,
                len: s.len() as u32,
            }
        } else {
            self.record_escaped_str(s)
        }
    }

    #[inline]
    fn record_escaped_str(&mut self, s: &str) -> StrSpan {
        let start = self.strings.len() as u32;
        self.strings.push_str(s);
        StrSpan {
            escaped: true,
            start,
            len: s.len() as u32,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct JsonView<'a> {
    input: &'a [u8],
    strings: &'a str,
    items: &'a [JNode],
    fields: &'a [(StrSpan, JNode)],
}

impl<'a> JsonView<'a> {
    #[inline]
    pub(super) fn resolve_str(self, span: StrSpan) -> &'a str {
        let range = span.start as usize..(span.start + span.len) as usize;
        if span.escaped {
            &self.strings[range]
        } else {
            // SAFETY: `span` came directly from a `serde_json` validated `&str` slice of `input`.
            unsafe { std::str::from_utf8_unchecked(&self.input[range]) }
        }
    }

    #[inline]
    pub(super) fn slice_items(self, start: u32, len: u32) -> &'a [JNode] {
        &self.items[start as usize..(start + len) as usize]
    }

    #[inline]
    pub(super) fn as_i64(self, node: JNode) -> Option<i64> {
        match node {
            JNode::Int(v) => Some(v),
            JNode::Uint(v) => i64::try_from(v).ok(),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_u64(self, node: JNode) -> Option<u64> {
        match node {
            JNode::Uint(v) => Some(v),
            JNode::Int(v) => u64::try_from(v).ok(),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_bool(self, node: JNode) -> Option<bool> {
        match node {
            JNode::Bool(v) => Some(v),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn is_null(self, node: JNode) -> bool {
        matches!(node, JNode::Null)
    }

    #[inline]
    pub(super) fn as_str(self, node: JNode) -> Option<&'a str> {
        match node {
            JNode::Str(span) => Some(self.resolve_str(span)),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_array(self, node: JNode) -> Option<&'a [JNode]> {
        match node {
            JNode::Array { start, len } => Some(self.slice_items(start, len)),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn as_object(self, node: JNode) -> Option<&'a [(StrSpan, JNode)]> {
        match node {
            JNode::Object { start, len } => {
                Some(&self.fields[start as usize..(start + len) as usize])
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn object_get(self, fields: &'a [(StrSpan, JNode)], key: &str) -> Option<JNode> {
        fields
            .iter()
            .find(|(k, _)| self.resolve_str(*k) == key)
            .map(|(_, v)| *v)
    }
}

struct StrSeed<'s> {
    scratch: &'s mut JsonScratch,
    input: &'s [u8],
}

impl<'de> DeserializeSeed<'de> for StrSeed<'_> {
    type Value = StrSpan;

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for StrSeed<'_> {
    type Value = StrSpan;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        let base = self.input.as_ptr() as usize;
        let end = base + self.input.len();
        Ok(self.scratch.record_borrowed_str(v, base, end))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(self.scratch.record_escaped_str(v))
    }
}

struct NodeSeed<'s> {
    scratch: &'s mut JsonScratch,
    input: &'s [u8],
}

impl<'de> DeserializeSeed<'de> for NodeSeed<'_> {
    type Value = JNode;

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        self.scratch.charge_node()?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for NodeSeed<'_> {
    type Value = JNode;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(JNode::Null)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(JNode::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(JNode::Int(v))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(JNode::Uint(v))
    }

    fn visit_f64<E: de::Error>(self, _v: f64) -> Result<Self::Value, E> {
        Ok(JNode::Float)
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        let base = self.input.as_ptr() as usize;
        let end = base + self.input.len();
        Ok(JNode::Str(self.scratch.record_borrowed_str(v, base, end)))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(JNode::Str(self.scratch.record_escaped_str(v)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        let (start, len) = collect_seq_nodes(self.scratch, self.input, seq)?;
        Ok(JNode::Array { start, len })
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let dummy = StrSpan {
            escaped: false,
            start: 0,
            len: 0,
        };
        let mut inline = [(dummy, JNode::Null); 16];
        let mut count = 0usize;
        let mut overflow: Option<Vec<(StrSpan, JNode)>> = None;
        fn resolve_span<'a>(s: StrSpan, strings: &'a str, input: &'a [u8]) -> &'a str {
            let r = s.start as usize..(s.start + s.len) as usize;
            if s.escaped {
                &strings[r]
            } else {
                // Safety: `StrSpan` came from a valid UTF-8 `&str` borrowed from `input`.
                unsafe { std::str::from_utf8_unchecked(&input[r]) }
            }
        }
        while let Some(key) = map.next_key_seed(StrSeed {
            scratch: self.scratch,
            input: self.input,
        })? {
            let val = map.next_value_seed(NodeSeed {
                scratch: self.scratch,
                input: self.input,
            })?;
            let entries: &mut [(StrSpan, JNode)] = match overflow.as_mut() {
                Some(vec) => vec.as_mut_slice(),
                None => &mut inline[..count],
            };
            if let Some(existing) = entries.iter_mut().find(|(k, _)| {
                (k.escaped, k.start, k.len) == (key.escaped, key.start, key.len)
                    || resolve_span(*k, &self.scratch.strings, self.input)
                        == resolve_span(key, &self.scratch.strings, self.input)
            }) {
                existing.1 = val;
            } else if let Some(ref mut vec) = overflow {
                if vec.len() >= MAX_JSON_OBJECT_FIELDS {
                    return Err(de::Error::custom("JSON object exceeds field limit"));
                }
                vec.push((key, val));
            } else if count < inline.len() {
                inline[count] = (key, val);
                count += 1;
            } else {
                let mut vec = Vec::with_capacity(32);
                vec.extend_from_slice(&inline);
                vec.push((key, val));
                overflow = Some(vec);
            }
        }
        let start = self.scratch.fields.len() as u32;
        if let Some(vec) = overflow {
            let len = vec.len() as u32;
            self.scratch.fields.extend_from_slice(&vec);
            Ok(JNode::Object { start, len })
        } else {
            self.scratch.fields.extend_from_slice(&inline[..count]);
            Ok(JNode::Object {
                start,
                len: count as u32,
            })
        }
    }
}

fn collect_seq_nodes<'de, A: SeqAccess<'de>>(
    scratch: &mut JsonScratch,
    input: &[u8],
    mut seq: A,
) -> Result<(u32, u32), A::Error> {
    let mut inline = [JNode::Null; 64];
    let mut count = 0usize;
    let mut overflow: Option<Vec<JNode>> = None;
    while let Some(item) = seq.next_element_seed(NodeSeed { scratch, input })? {
        if let Some(ref mut vec) = overflow {
            vec.push(item);
        } else if count < inline.len() {
            inline[count] = item;
            count += 1;
        } else {
            let mut vec = Vec::with_capacity(128);
            vec.extend_from_slice(&inline);
            vec.push(item);
            overflow = Some(vec);
        }
    }
    let start = scratch.items.len() as u32;
    if let Some(vec) = overflow {
        let len = vec.len() as u32;
        scratch.items.extend_from_slice(&vec);
        Ok((start, len))
    } else {
        scratch.items.extend_from_slice(&inline[..count]);
        Ok((start, count as u32))
    }
}

struct ArgsSeqSeed<'s> {
    scratch: &'s mut JsonScratch,
    input: &'s [u8],
}

impl<'de> DeserializeSeed<'de> for ArgsSeqSeed<'_> {
    type Value = (u32, u32);

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for ArgsSeqSeed<'_> {
    type Value = (u32, u32);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an argument array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        collect_seq_nodes(self.scratch, self.input, seq)
    }
}

struct EnvelopeSeed<'s> {
    scratch: &'s mut JsonScratch,
    input: &'s [u8],
}

impl<'de> DeserializeSeed<'de> for EnvelopeSeed<'_> {
    type Value = (StrSpan, (u32, u32));

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for EnvelopeSeed<'_> {
    type Value = (StrSpan, (u32, u32));

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON-RPC envelope {\"message\": ..., \"args\": [...]}")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut message: Option<StrSpan> = None;
        let mut args: Option<(u32, u32)> = None;
        while let Some(key) = map.next_key_seed(StrSeed {
            scratch: self.scratch,
            input: self.input,
        })? {
            let key_str = if key.escaped {
                &self.scratch.strings[key.start as usize..(key.start + key.len) as usize]
            } else {
                // Safety: `StrSpan` came from a valid UTF-8 `&str` borrowed from `input`.
                unsafe {
                    std::str::from_utf8_unchecked(
                        &self.input[key.start as usize..(key.start + key.len) as usize],
                    )
                }
            };
            match key_str {
                "message" => {
                    if message.is_some() {
                        return Err(de::Error::duplicate_field("message"));
                    }
                    message = Some(map.next_value_seed(StrSeed {
                        scratch: self.scratch,
                        input: self.input,
                    })?);
                }
                "args" => {
                    if args.is_some() {
                        return Err(de::Error::duplicate_field("args"));
                    }
                    args = Some(map.next_value_seed(ArgsSeqSeed {
                        scratch: self.scratch,
                        input: self.input,
                    })?);
                }
                unknown => {
                    return Err(de::Error::unknown_field(unknown, &["message", "args"]));
                }
            }
        }
        let msg = message.ok_or_else(|| de::Error::missing_field("message"))?;
        Ok((msg, args.unwrap_or((0, 0))))
    }
}
