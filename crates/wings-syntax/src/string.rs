use wings_source::Span;

pub(crate) const MAX_STRING_BYTES: usize = 65536;

pub(crate) enum RawSegment<'a> {
    Literal(String),
    Expr {
        slice: &'a str,
        offset: usize,
        span: Span,
    },
}

pub(crate) fn decode(text: &str) -> Result<String, &'static str> {
    let body = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or("unterminated string literal")?;
    decode_segment(body, false)
}

fn decode_segment(body: &str, collapse_double_braces: bool) -> Result<String, &'static str> {
    let mut decoded = String::new();
    let mut chars = body.chars().peekable();
    while let Some(character) = chars.next() {
        let character = if character == '\\' {
            match chars.next() {
                Some('"') => '"',
                Some('\\') => '\\',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('0') => '\0',
                Some('$') => '$',
                Some('{') => '{',
                Some('}') => '}',
                _ => return Err("unsupported or incomplete string escape"),
            }
        } else if collapse_double_braces && character == '{' {
            if chars.peek() == Some(&'{') {
                chars.next();
                '{'
            } else {
                return Err("unclosed '{' in format string");
            }
        } else if collapse_double_braces && character == '}' {
            if chars.peek() == Some(&'}') {
                chars.next();
                '}'
            } else {
                return Err("unmatched '}' in format string; use '}}' to escape");
            }
        } else if character.is_control() {
            return Err("string control characters must use escapes");
        } else {
            character
        };
        if decoded.len() + character.len_utf8() > MAX_STRING_BYTES {
            return Err("string literal exceeds 65536 UTF-8 bytes");
        }
        decoded.push(character);
    }
    Ok(decoded)
}

/// Scans an interpolation expression starting right after `{` until its
/// matching `}`, respecting nested `{...}` blocks and nested `"..."`,
/// `b"..."`, and `f"..."` literals up to 64 frames deep.
///
/// Returns the byte offset of the closing `}` within `text`, or `None` if
/// unbalanced, nesting exceeds 64, or a newline is encountered when
/// `stop_at_newline` is true.
pub(crate) fn scan_brace_expr(
    text: &str,
    expr_start: usize,
    stop_at_newline: bool,
) -> Option<usize> {
    enum NestedString {
        Plain,
        FString,
    }
    enum Frame {
        Brace,
        String { kind: NestedString, escaped: bool },
    }
    let bytes = text.as_bytes();
    let is_f_prefix = |quote_offset: usize| -> bool {
        if quote_offset <= expr_start || bytes[quote_offset - 1] != b'f' {
            return false;
        }
        if quote_offset - 1 == expr_start {
            return true;
        }
        let prev = text[expr_start..quote_offset - 1].chars().next_back();
        !prev.is_some_and(|ch| ch == '_' || ch.is_alphanumeric())
    };
    let mut stack = vec![Frame::Brace];
    let mut offset = expr_start;
    while let Some(top) = stack.last_mut() {
        let ch = text[offset..].chars().next()?;
        if stop_at_newline && matches!(ch, '\n' | '\r') {
            return None;
        }
        let step = ch.len_utf8();
        match top {
            Frame::String { kind, escaped } => {
                if *escaped {
                    *escaped = false;
                    offset += step;
                } else if ch == '\\' {
                    *escaped = true;
                    offset += step;
                } else if ch == '"' {
                    stack.pop();
                    offset += step;
                } else if matches!(kind, NestedString::FString) && ch == '{' {
                    if bytes.get(offset + 1) == Some(&b'{') {
                        offset += 2;
                    } else if stack.len() < 64 {
                        stack.push(Frame::Brace);
                        offset += 1;
                    } else {
                        return None;
                    }
                } else {
                    offset += step;
                }
            }
            Frame::Brace => {
                if ch == '"' {
                    if stack.len() < 64 {
                        let kind = if is_f_prefix(offset) {
                            NestedString::FString
                        } else {
                            NestedString::Plain
                        };
                        stack.push(Frame::String {
                            kind,
                            escaped: false,
                        });
                        offset += step;
                    } else {
                        return None;
                    }
                } else if ch == '{' {
                    if stack.len() < 64 {
                        stack.push(Frame::Brace);
                        offset += step;
                    } else {
                        return None;
                    }
                } else if ch == '/' && bytes.get(offset + 1) == Some(&b'/') {
                    if stop_at_newline {
                        return None;
                    }
                    offset += 2;
                    while let Some(c) = text[offset..].chars().next() {
                        if matches!(c, '\n' | '\r') {
                            break;
                        }
                        offset += c.len_utf8();
                    }
                } else if ch == '}' {
                    stack.pop();
                    if stack.is_empty() {
                        return Some(offset);
                    }
                    offset += step;
                } else {
                    offset += step;
                }
            }
        }
    }
    None
}

pub(crate) fn split_fstring(
    text: &str,
    token_start: usize,
) -> Result<Vec<RawSegment<'_>>, (&'static str, Span)> {
    let token_span = Span::new(token_start, token_start + text.len());
    let Some(body) = text.strip_prefix("f\"").and_then(|s| s.strip_suffix('"')) else {
        return Err(("unterminated format string literal", token_span));
    };
    let body_offset = token_start + 2;
    let bytes = body.as_bytes();

    let mut segments = Vec::new();
    let mut lit_start = 0usize;
    let mut cursor = 0usize;
    let mut escaped = false;
    while let Some(ch) = body[cursor..].chars().next() {
        let step = ch.len_utf8();
        if escaped {
            escaped = false;
            cursor += step;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            cursor += step;
            continue;
        }
        if ch == '{' {
            if bytes.get(cursor + 1) == Some(&b'{') {
                cursor += 2;
                continue;
            }
            if cursor > lit_start {
                let decoded = decode_segment(&body[lit_start..cursor], true)
                    .map_err(|msg| (msg, token_span))?;
                if !decoded.is_empty() {
                    segments.push(RawSegment::Literal(decoded));
                }
            }
            let expr_start = cursor + 1;
            let Some(expr_end) = scan_brace_expr(body, expr_start, false) else {
                return Err(("unclosed interpolation '{' in string literal", token_span));
            };
            let expr_slice = &body[expr_start..expr_end];
            let abs_start = body_offset + expr_start;
            let abs_end = body_offset + expr_end;
            if expr_slice.trim().is_empty() {
                return Err((
                    "empty interpolation hole in string literal",
                    Span::new(body_offset + cursor, abs_end + 1),
                ));
            }
            segments.push(RawSegment::Expr {
                slice: expr_slice,
                offset: abs_start,
                span: Span::new(abs_start, abs_end),
            });
            cursor = expr_end + 1;
            lit_start = cursor;
            continue;
        }
        cursor += step;
    }

    if lit_start < body.len() {
        let decoded = decode_segment(&body[lit_start..], true).map_err(|msg| (msg, token_span))?;
        if !decoded.is_empty() {
            segments.push(RawSegment::Literal(decoded));
        }
    }

    Ok(segments)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn decode_bytes(text: &str) -> Result<Vec<u8>, &'static str> {
    let body = text
        .strip_prefix("b\"")
        .and_then(|text| text.strip_suffix('"'))
        .ok_or("unterminated byte literal")?;
    let mut decoded = Vec::new();
    let raw = body.as_bytes();
    let mut idx = 0;
    while idx < raw.len() {
        let byte = raw[idx];
        idx += 1;
        let out = if byte == b'\\' {
            let Some(&esc) = raw.get(idx) else {
                return Err("incomplete byte escape");
            };
            idx += 1;
            match esc {
                b'"' => b'"',
                b'\\' => b'\\',
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0' => 0,
                b'x' => {
                    let (Some(&hi), Some(&lo)) = (raw.get(idx), raw.get(idx + 1)) else {
                        return Err("incomplete \\xHH byte escape");
                    };
                    let (Some(hi), Some(lo)) = (hex_nibble(hi), hex_nibble(lo)) else {
                        return Err("invalid hex digit in \\xHH byte escape");
                    };
                    idx += 2;
                    (hi << 4) | lo
                }
                _ => return Err("unsupported byte escape"),
            }
        } else if !(0x20..=0x7E).contains(&byte) {
            return Err("byte literals require printable ASCII or \\xHH escapes");
        } else {
            byte
        };
        if decoded.len() == MAX_STRING_BYTES {
            return Err("byte literal exceeds 65536 bytes");
        }
        decoded.push(out);
    }
    Ok(decoded)
}
