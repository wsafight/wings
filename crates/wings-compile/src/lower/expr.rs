use super::*;

impl Lowerer<'_> {
    pub(super) fn expression(&mut self, expression: &Expr) -> Result<Register, String> {
        if self.expression_depth == 256 {
            return Err("expanded expression depth exceeds 256".into());
        }
        self.expression_depth += 1;
        let result = self.expression_inner(expression);
        self.expression_depth -= 1;
        result
    }

    fn expression_inner(&mut self, expression: &Expr) -> Result<Register, String> {
        match &expression.kind {
            ExprKind::Integer(value) => self.push(ValueType::Int, Operation::Constant(*value)),
            ExprKind::String(value) => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(value.clone()),
            ),
            ExprKind::InterpolatedString(parts) => self.lower_interpolated_string(parts),
            ExprKind::Bytes(bytes) => {
                self.push(ValueType::BytesRef, Operation::BytesLiteral(bytes.clone()))
            }
            ExprKind::Boolean(value) => {
                self.push(ValueType::Bool, Operation::Constant(i64::from(*value)))
            }
            ExprKind::Unit => self.push(ValueType::Unit, Operation::Constant(0)),
            ExprKind::Null => {
                let reg = self.push(ValueType::Pid, Operation::NullPid)?;
                self.null_regs.insert(reg);
                Ok(reg)
            }
            ExprKind::SelfPid => self.push(ValueType::Pid, Operation::SelfPid),
            ExprKind::Spawn(target_actor) => match target_actor {
                None => self.push(ValueType::Pid, Operation::SpawnSelf),
                Some(name) if name.text == self.actor_name => {
                    self.push(ValueType::Pid, Operation::SpawnSelf)
                }
                Some(name) => {
                    let idx = self
                        .external_actors
                        .iter()
                        .position(|ext| ext.name == name.text)
                        .ok_or_else(|| {
                            format!(
                                "cross-actor spawn('{}') requires multi-actor build ('wings-compile build-app')",
                                name.text
                            )
                        })?;
                    self.push(ValueType::Pid, Operation::SpawnActor(idx))
                }
            },
            ExprKind::Name(name) => Ok(self.bindings[&name.text]),
            ExprKind::List { elements, tail } => {
                let mut elem_regs = Vec::with_capacity(elements.len());
                for elem in elements {
                    elem_regs.push(self.expression(elem)?);
                }
                let mut acc = match tail {
                    Some(tail_expr) => self.expression(tail_expr)?,
                    None => self.push(ValueType::ListRef, Operation::EmptyInts)?,
                };
                for &elem in elem_regs.iter().rev() {
                    acc = self.push(ValueType::ListRef, Operation::PrependInt(elem, acc))?;
                }
                Ok(acc)
            }
            ExprKind::StructInit { name, base, fields } => {
                let schema = self
                    .records
                    .iter()
                    .position(|r| r.name == name.text)
                    .ok_or("unknown struct schema")?;
                let mut evaluated_fields = HashMap::with_capacity(fields.len());
                for (field_name, field_expr) in fields {
                    let reg = self.expression(field_expr)?;
                    evaluated_fields.insert(field_name.text.as_str(), reg);
                }
                let base_reg = match base {
                    Some(base_expr) => Some(self.expression(base_expr)?),
                    None => None,
                };
                let schema_fields = self.records[schema].fields.clone();
                let mut arguments = Vec::with_capacity(schema_fields.len());
                for (idx, (field_name, field_ty)) in schema_fields.into_iter().enumerate() {
                    if let Some(&reg) = evaluated_fields.get(field_name.as_str()) {
                        arguments.push(self.coerce_value(reg, field_ty)?);
                    } else if let Some(base_val) = base_reg {
                        arguments.push(self.push(
                            field_ty,
                            Operation::RecordField {
                                value: base_val,
                                field: idx,
                            },
                        )?);
                    } else {
                        return Err(format!("missing field '{field_name}' in struct literal"));
                    }
                }
                self.push(
                    ValueType::RecordRef(schema as u16),
                    Operation::RecordNew {
                        schema: schema as u16,
                        arguments,
                    },
                )
            }
            ExprKind::Field { value, name } => {
                let value = self.expression(value)?;
                let ValueType::RecordRef(schema) = self.instructions[value].ty else {
                    return Err("expected struct value".into());
                };
                let (field, (_, ty)) = self.records[usize::from(schema)]
                    .fields
                    .iter()
                    .enumerate()
                    .find(|(_, (field, _))| field == &name.text)
                    .ok_or("unknown struct field")?;
                self.push(*ty, Operation::RecordField { value, field })
            }
            ExprKind::Path { namespace, member } => {
                self.lower_enum_variant(&namespace.text, &member.text, Vec::new())
            }
            ExprKind::StaticCall {
                namespace,
                method,
                arguments,
            } => {
                if self
                    .enums
                    .is_some_and(|map| map.contains_key(&namespace.text))
                {
                    let variant_fields: Vec<(usize, ValueType)> = {
                        let layout = self.enum_layout(&namespace.text)?;
                        let variant = layout
                            .variants
                            .iter()
                            .find(|v| v.name == method.text)
                            .ok_or("unknown enum variant")?;
                        variant
                            .fields
                            .iter()
                            .map(|(_, slot, vty)| (*slot, *vty))
                            .collect()
                    };
                    let mut slot_values = Vec::with_capacity(arguments.len());
                    for (arg, (slot, vty)) in arguments.iter().zip(variant_fields) {
                        let reg = self.expression(arg)?;
                        slot_values.push((slot, vty, reg));
                    }
                    return self.lower_enum_variant(&namespace.text, &method.text, slot_values);
                }
                match (namespace.text.as_str(), method.text.as_str()) {
                    ("bytes", "fill") => {
                        let len = self.expression(&arguments[0])?;
                        let byte = self.expression(&arguments[1])?;
                        self.push(ValueType::BytesRef, Operation::FillBytes(len, byte))
                    }
                    _ => Err("unsupported static call".into()),
                }
            }
            ExprKind::NamedStaticCall {
                namespace,
                method,
                fields,
            } => {
                let variant_fields = {
                    let layout = self.enum_layout(&namespace.text)?;
                    let variant = layout
                        .variants
                        .iter()
                        .find(|v| v.name == method.text)
                        .ok_or("unknown enum variant")?;
                    variant.fields.clone()
                };
                let mut slot_values = Vec::with_capacity(fields.len());
                for (field_name, value_expr) in fields {
                    let reg = self.expression(value_expr)?;
                    let (_, slot, vty) = variant_fields
                        .iter()
                        .find(|(opt_name, _, _)| {
                            opt_name.as_deref() == Some(field_name.text.as_str())
                        })
                        .ok_or("unknown enum variant field")?;
                    slot_values.push((*slot, *vty, reg));
                }
                self.lower_enum_variant(&namespace.text, &method.text, slot_values)
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let recv = self.expression(receiver)?;
                let recv_ty = self.instructions[recv].ty;
                let args: Vec<Register> = arguments
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                match (recv_ty, method.text.as_str()) {
                    (ValueType::Int, "to_str") => {
                        self.push(ValueType::StringRef, Operation::IntToString(recv))
                    }
                    (ValueType::Bool, "to_str") => {
                        self.push(ValueType::StringRef, Operation::BoolToString(recv))
                    }
                    (ValueType::ListRef, "is_empty") => {
                        self.push(ValueType::Bool, Operation::IsEmptyInts(recv))
                    }
                    (ValueType::ListRef, "head") => {
                        self.push(ValueType::Int, Operation::HeadInt(recv))
                    }
                    (ValueType::ListRef, "tail") => {
                        self.push(ValueType::ListRef, Operation::TailInts(recv))
                    }
                    (ValueType::ListRef, "push") => {
                        self.push(ValueType::ListRef, Operation::PrependInt(args[0], recv))
                    }
                    (ValueType::BytesRef, "len") => {
                        self.push(ValueType::Int, Operation::BytesLen(recv))
                    }
                    (ValueType::BytesRef, "is_empty") => {
                        let len = self.push(ValueType::Int, Operation::BytesLen(recv))?;
                        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                        self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, len, zero),
                        )
                    }
                    (ValueType::BytesRef, "at") => {
                        self.push(ValueType::Int, Operation::ByteAt(recv, args[0]))
                    }
                    (ValueType::BytesRef, "set") => self.push(
                        ValueType::BytesRef,
                        Operation::ReplaceByte([recv, args[0], args[1]]),
                    ),
                    (ValueType::BytesRef, "i64_at") => {
                        self.push(ValueType::Int, Operation::ReadI64Be(recv, args[0]))
                    }
                    (ValueType::BytesRef, "set_i64") => self.push(
                        ValueType::BytesRef,
                        Operation::ReplaceI64Be([recv, args[0], args[1]]),
                    ),
                    (ValueType::BytesRef, "to_str") => {
                        self.push(ValueType::StringRef, Operation::StringFromBytes(recv))
                    }
                    (ValueType::StringRef, "len") => {
                        self.push(ValueType::Int, Operation::StringLen(recv))
                    }
                    (ValueType::StringRef, "is_empty") => {
                        let len = self.push(ValueType::Int, Operation::StringLen(recv))?;
                        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
                        self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, len, zero),
                        )
                    }
                    (ValueType::StringRef, "at") => {
                        self.push(ValueType::Int, Operation::StringAt(recv, args[0]))
                    }
                    (ValueType::StringRef, "slice") => self.push(
                        ValueType::StringRef,
                        Operation::StringSlice([recv, args[0], args[1]]),
                    ),
                    (ValueType::StringRef, "bytes") => {
                        self.push(ValueType::BytesRef, Operation::StringBytes(recv))
                    }
                    (_, "is_null") => self.lower_opt_is_null(recv),
                    (ValueType::RequestId, "cancel") => {
                        self.push(ValueType::Unit, Operation::CancelRequest(recv))
                    }
                    _ => Err(format!("unsupported method '{}'", method.text)),
                }
            }
            ExprKind::Send { .. }
            | ExprKind::SendAfter { .. }
            | ExprKind::Monitor { .. }
            | ExprKind::Ask { .. } => self.lower_effect_expr(expression),
            ExprKind::Call { callee, arguments } => {
                if let Some(schema) = self
                    .records
                    .iter()
                    .position(|record| record.name == callee.text)
                {
                    let arguments = arguments
                        .iter()
                        .map(|value| self.expression(value))
                        .collect::<Result<Vec<_>, _>>()?;
                    return self.push(
                        ValueType::RecordRef(schema as u16),
                        Operation::RecordNew {
                            schema: schema as u16,
                            arguments,
                        },
                    );
                }
                if let Some((function, result, param_types)) =
                    self.functions.get(callee.text.as_str()).cloned()
                {
                    let mut values = Vec::with_capacity(arguments.len());
                    for (argument, expected_ty) in arguments.iter().zip(param_types) {
                        let reg = self.expression(argument)?;
                        values.push(self.coerce_value(reg, expected_ty)?);
                    }
                    return self.push(
                        result,
                        Operation::Call {
                            function,
                            arguments: values,
                        },
                    );
                }
                match callee.text.as_str() {
                    "gc" => self.push(ValueType::Unit, Operation::Collect),
                    "fail" => {
                        if arguments.len() > 1 {
                            return Err("fail expects 0 or 1 arguments".into());
                        }
                        let message = if let Some(arg) = arguments.first() {
                            let reg = self.expression(arg)?;
                            self.retype_diverging(reg, ValueType::StringRef);
                            Some(reg)
                        } else {
                            None
                        };
                        let reg = self.push(ValueType::Unit, Operation::Fail(message))?;
                        self.diverging.insert(reg);
                        Ok(reg)
                    }
                    "hostcall" => {
                        if arguments.len() != 3 {
                            return Err("hostcall expects 3 arguments".into());
                        }
                        let capability = self.expression(&arguments[0])?;
                        let payload = self.expression(&arguments[1])?;
                        let timeout = self.expression(&arguments[2])?;
                        self.push(
                            ValueType::BytesRef,
                            Operation::Hostcall {
                                timeout,
                                arguments: vec![capability, payload],
                            },
                        )
                    }
                    _ => Err(format!("unsupported builtin call '{}'", callee.text)),
                }
            }
            ExprKind::Negate(value) => {
                let register = self.expression(value)?;
                self.retype_diverging(register, ValueType::Int);
                self.push(ValueType::Int, Operation::Negate(register))
            }
            ExprKind::Not(value) => {
                let register = self.expression(value)?;
                self.retype_diverging(register, ValueType::Bool);
                let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, register, zero),
                )
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let expected_opt = self.resolve_optional_span(expression.span)?;
                let cond = self.expression(condition)?;
                let mut mutated = BTreeSet::new();
                collect_assigned_block(then_branch, &mut BTreeSet::new(), &mut mutated);
                if let Some(else_blk) = else_branch {
                    collect_assigned_block(else_blk, &mut BTreeSet::new(), &mut mutated);
                }
                let mutated_keys: Vec<String> = mutated
                    .into_iter()
                    .filter(|k| self.bindings.contains_key(k))
                    .collect();
                self.lower_branch_with(
                    cond,
                    &mutated_keys,
                    |this| {
                        let res = this.block(then_branch)?;
                        if let Some(target_ty) = expected_opt {
                            this.coerce_value(res, target_ty)
                        } else {
                            Ok(res)
                        }
                    },
                    |this| {
                        let res = match else_branch {
                            Some(else_blk) => this.block(else_blk)?,
                            None => this.push(ValueType::Unit, Operation::Constant(0))?,
                        };
                        if let Some(target_ty) = expected_opt {
                            this.coerce_value(res, target_ty)
                        } else {
                            Ok(res)
                        }
                    },
                )
            }
            ExprKind::IfLet {
                binding,
                value,
                then_branch,
                else_branch,
            } => self.lower_if_let_expr(binding, value, then_branch, else_branch, expression.span),
            ExprKind::Match { scrutinee, arms } => {
                let expected_opt = self.resolve_optional_span(expression.span)?;
                let scrut = self.expression(scrutinee)?;
                self.lower_match_arms(scrut, arms, expected_opt)
            }
            ExprKind::Binary {
                operator,
                left,
                right,
            } => {
                if *operator == BinaryOperator::Coalesce {
                    return self.lower_coalesce_expr(left, right, expression.span);
                }
                if matches!(operator, BinaryOperator::And | BinaryOperator::Or) {
                    let left_reg = self.expression(left)?;
                    let mut mutated = BTreeSet::new();
                    collect_assigned_expr(right, &BTreeSet::new(), &mut mutated);
                    let mutated_keys: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    if *operator == BinaryOperator::And {
                        return self.lower_branch_with(
                            left_reg,
                            &mutated_keys,
                            |this| this.expression(right),
                            |this| this.push(ValueType::Bool, Operation::Constant(0)),
                        );
                    } else {
                        return self.lower_branch_with(
                            left_reg,
                            &mutated_keys,
                            |this| this.push(ValueType::Bool, Operation::Constant(1)),
                            |this| this.expression(right),
                        );
                    }
                }
                let mut chain: Vec<(BinaryOperator, &Expr)> = Vec::new();
                let mut current = expression;
                while let ExprKind::Binary {
                    operator,
                    left,
                    right,
                } = &current.kind
                {
                    if matches!(
                        operator,
                        BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Coalesce
                    ) {
                        break;
                    }
                    chain.push((*operator, right));
                    current = left;
                }
                let mut acc = self.expression(current)?;
                for (op, rhs) in chain.into_iter().rev() {
                    let right_reg = self.expression(rhs)?;
                    acc = self.apply_binary_op(op, acc, right_reg)?;
                }
                Ok(acc)
            }
            ExprKind::Error => Err("cannot lower an invalid expression".into()),
        }
    }

    fn lower_interpolated_string(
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
