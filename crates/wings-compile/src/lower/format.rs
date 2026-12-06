use super::*;

impl Lowerer<'_> {
    pub(super) fn lower_interpolated_string(
        &mut self,
        parts: &[InterpolatedPart],
    ) -> Result<Register, String> {
        enum RawSeg {
            Lit(String),
            Str(Register),
            Int(Register),
            Bool(Register),
        }
        let mut segs: Vec<RawSeg> = Vec::with_capacity(parts.len());
        for part in parts {
            match part {
                InterpolatedPart::Literal(lit) => {
                    if lit.is_empty() {
                        continue;
                    }
                    if let Some(RawSeg::Lit(prev)) = segs.last_mut() {
                        prev.push_str(lit);
                    } else {
                        segs.push(RawSeg::Lit(lit.clone()));
                    }
                }
                InterpolatedPart::Expr(inner) => {
                    let val = self.expression(inner)?;
                    match self.instructions[val].ty {
                        ValueType::StringRef => segs.push(RawSeg::Str(val)),
                        ValueType::Int => segs.push(RawSeg::Int(val)),
                        ValueType::Bool => segs.push(RawSeg::Bool(val)),
                        _ => return Err("unsupported interpolated value type".into()),
                    }
                }
            }
        }
        if segs.is_empty() {
            return self.push(
                ValueType::StringRef,
                Operation::StringLiteral(String::new()),
            );
        }
        if segs.len() == 1 {
            return match segs.pop().unwrap() {
                RawSeg::Lit(lit) => self.push(ValueType::StringRef, Operation::StringLiteral(lit)),
                RawSeg::Str(reg) => Ok(reg),
                RawSeg::Int(reg) => self.push(ValueType::StringRef, Operation::IntToString(reg)),
                RawSeg::Bool(reg) => self.push(ValueType::StringRef, Operation::BoolToString(reg)),
            };
        }
        let emit_chunk = |lowerer: &mut Self, chunk: &[RawSeg]| -> Result<Register, String> {
            let mut blob = String::new();
            let mut pieces = Vec::with_capacity(chunk.len());
            let mut arguments = Vec::new();
            for seg in chunk {
                match seg {
                    RawSeg::Lit(lit) => {
                        let offset =
                            u32::try_from(blob.len()).map_err(|_| "literal blob overflow")?;
                        let len = u32::try_from(lit.len()).map_err(|_| "literal piece overflow")?;
                        blob.push_str(lit);
                        pieces.push(FormatPiece::Literal { offset, len });
                    }
                    RawSeg::Str(reg) => {
                        let idx = arguments.len();
                        arguments.push(*reg);
                        pieces.push(FormatPiece::String(idx));
                    }
                    RawSeg::Int(reg) => {
                        let idx = arguments.len();
                        arguments.push(*reg);
                        pieces.push(FormatPiece::Int(idx));
                    }
                    RawSeg::Bool(reg) => {
                        let idx = arguments.len();
                        arguments.push(*reg);
                        pieces.push(FormatPiece::Bool(idx));
                    }
                }
            }
            if blob.len() > 65536 {
                return Err("string literal exceeds 64 KiB".into());
            }
            lowerer.push(
                ValueType::StringRef,
                Operation::FormatString {
                    blob,
                    pieces,
                    arguments,
                },
            )
        };
        let max_pieces = wings_abi::MAX_FORMAT_PIECES;
        if segs.len() <= max_pieces {
            return emit_chunk(self, &segs);
        }
        let mut acc = emit_chunk(self, &segs[..max_pieces])?;
        let mut cursor = max_pieces;
        while cursor < segs.len() {
            let take = (segs.len() - cursor).min(max_pieces - 1);
            let mut step = Vec::with_capacity(1 + take);
            step.push(RawSeg::Str(acc));
            for s in &segs[cursor..cursor + take] {
                step.push(match s {
                    RawSeg::Lit(l) => RawSeg::Lit(l.clone()),
                    RawSeg::Str(r) => RawSeg::Str(*r),
                    RawSeg::Int(r) => RawSeg::Int(*r),
                    RawSeg::Bool(r) => RawSeg::Bool(*r),
                });
            }
            acc = emit_chunk(self, &step)?;
            cursor += take;
        }
        Ok(acc)
    }
}
