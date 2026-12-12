use super::*;

impl Lowerer<'_> {
    pub(super) fn enum_layout(&self, name: &str) -> Result<&EnumLayout, String> {
        self.enums
            .and_then(|map| map.get(name))
            .ok_or_else(|| format!("unknown enum '{name}'"))
    }

    pub(super) fn default_value_for(&mut self, ty: ValueType) -> Result<Register, String> {
        match ty {
            ValueType::Int => self.push(ValueType::Int, Operation::Constant(0)),
            ValueType::Bool => self.push(ValueType::Bool, Operation::Constant(0)),
            ValueType::Unit => self.push(ValueType::Unit, Operation::Constant(0)),
            ValueType::Pid => self.push(ValueType::Pid, Operation::NullPid),
            ValueType::ListRef => self.push(ValueType::ListRef, Operation::EmptyInts),
            ValueType::StringRef => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(String::new()),
            ),
            ValueType::BytesRef => {
                self.push(ValueType::BytesRef, Operation::BytesLiteral(Vec::new()))
            }
            ValueType::RecordRef(schema) => {
                let fields: Vec<ValueType> = self.records[usize::from(schema)]
                    .fields
                    .iter()
                    .map(|(_, fty)| *fty)
                    .collect();
                let mut args = Vec::with_capacity(fields.len());
                for fty in fields {
                    args.push(self.default_value_for(fty)?);
                }
                self.push(
                    ValueType::RecordRef(schema),
                    Operation::RecordNew {
                        schema,
                        arguments: args,
                    },
                )
            }
            ValueType::RequestId => Err("request capabilities cannot have default values".into()),
        }
    }

    pub(super) fn lower_enum_variant(
        &mut self,
        enum_name: &str,
        variant_name: &str,
        slot_values: Vec<(usize, ValueType, Register)>,
    ) -> Result<Register, String> {
        let (schema, tag, schema_fields) = {
            let layout = self.enum_layout(enum_name)?;
            let variant = layout
                .variants
                .iter()
                .find(|v| v.name == variant_name)
                .ok_or_else(|| format!("unknown variant '{enum_name}::{variant_name}'"))?;
            (
                layout.schema,
                variant.tag,
                self.records[usize::from(layout.schema)].fields.clone(),
            )
        };
        let mut args: Vec<Option<Register>> = vec![None; schema_fields.len()];
        args[0] = Some(self.push(ValueType::Int, Operation::Constant(tag))?);
        for (slot, vty, reg) in slot_values {
            let coerced = self.coerce_value(reg, vty)?;
            args[slot] = Some(coerced);
        }
        let mut final_args = Vec::with_capacity(schema_fields.len());
        for (idx, (_, fty)) in schema_fields.into_iter().enumerate() {
            if let Some(reg) = args[idx] {
                final_args.push(reg);
            } else {
                final_args.push(self.default_value_for(fty)?);
            }
        }
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: final_args,
            },
        )
    }

    pub(super) fn is_diverging(&self, reg: Register) -> bool {
        self.diverging.contains(&reg)
    }

    pub(super) fn retype_diverging(&mut self, reg: Register, target_ty: ValueType) {
        if !self.is_diverging(reg) || self.instructions[reg].ty == target_ty {
            return;
        }
        self.instructions[reg].ty = target_ty;
        if let Some(&(then_val, else_val)) = self.diverging_branch_inputs.get(&reg) {
            self.retype_diverging(then_val, target_ty);
            self.retype_diverging(else_val, target_ty);
        }
    }

    pub(super) fn opt_inner_type(&self, ty: ValueType) -> Option<ValueType> {
        let ValueType::RecordRef(schema) = ty else {
            return None;
        };
        self.opt_schemas
            .iter()
            .find_map(|&(inner, s)| (s == schema).then_some(inner))
    }

    pub(super) fn resolve_optional_span(
        &mut self,
        span: wings_source::Span,
    ) -> Result<Option<ValueType>, String> {
        let Some(ty) = self
            .optional_expr_types
            .and_then(|map| map.get(&(span.start, span.end)))
            .cloned()
        else {
            return Ok(None);
        };
        Ok(Some(schema::sema_type_to_value_type_mut(
            &ty,
            &mut self.records,
            &mut self.opt_schemas,
        )?))
    }

    /// Target type every branch of an `if`/`match`/`if let`/`??` expression
    /// must be coerced into: either the joined optional type or the joined
    /// concrete `Reply<T>` schema recorded by sema. Coercing inside each
    /// branch keeps phi operand types consistent when one arm constructs an
    /// unconstrained `Reply` value and another carries a concrete one.
    pub(super) fn resolve_branch_target_span(
        &mut self,
        span: wings_source::Span,
    ) -> Result<Option<ValueType>, String> {
        if let Some(ty) = self.resolve_optional_span(span)? {
            return Ok(Some(ty));
        }
        let Some(ty) = self
            .reply_expr_types
            .and_then(|map| map.get(&(span.start, span.end)))
            .cloned()
        else {
            return Ok(None);
        };
        Ok(schema::sema_type_to_value_type_mut(&ty, &mut self.records, &mut self.opt_schemas).ok())
    }

    pub(super) fn resolve_list_elem_span(
        &mut self,
        span: wings_source::Span,
    ) -> Result<ValueType, String> {
        let Some(ty) = self
            .list_elem_types
            .and_then(|map| map.get(&(span.start, span.end)))
            .cloned()
        else {
            return Ok(ValueType::Int);
        };
        if matches!(ty, Type::Unknown | Type::EmptyList) {
            return Ok(ValueType::Int);
        }
        schema::sema_type_to_value_type_mut(&ty, &mut self.records, &mut self.opt_schemas)
    }

    /// Inner payload type for `Reply` constructors that cannot infer it from
    /// their own arguments, resolved by sema from the surrounding annotation
    /// or parameter type. Falls back to `Int` for genuinely unconstrained
    /// values: the payload slot of such a record is always a dead zero
    /// immediate because the constructor is never `Reply::Ok`, and an
    /// immediate-typed slot is both GC-correct for those bits and shared with
    /// genuine `Reply<int>` values, so unconstrained replies merge into the
    /// most common concrete use contexts without any conversion.
    pub(super) fn resolve_reply_inner_span(
        &mut self,
        span: wings_source::Span,
    ) -> Result<ValueType, String> {
        let Some(ty) = self
            .reply_inner_types
            .and_then(|map| map.get(&(span.start, span.end)))
            .cloned()
        else {
            return Ok(ValueType::Int);
        };
        if matches!(ty, Type::Unknown) {
            return Ok(ValueType::Int);
        }
        schema::sema_type_to_value_type_mut(&ty, &mut self.records, &mut self.opt_schemas)
            .or(Ok(ValueType::Int))
    }

    pub(super) fn is_reply_schema(&self, schema: u16) -> bool {
        self.records[usize::from(schema)]
            .name
            .starts_with("$Reply$")
    }

    pub(super) fn coerce_value(
        &mut self,
        reg: Register,
        target_ty: ValueType,
    ) -> Result<Register, String> {
        if self.is_diverging(reg) {
            self.retype_diverging(reg, target_ty);
            return Ok(reg);
        }
        let actual_ty = self.instructions[reg].ty;
        if actual_ty == target_ty {
            return Ok(reg);
        }
        if let (ValueType::RecordRef(actual_schema), ValueType::RecordRef(target_schema)) =
            (actual_ty, target_ty)
        {
            if self.is_reply_schema(actual_schema) && self.is_reply_schema(target_schema) {
                // The two `$Reply$` layouts only differ in the payload slot,
                // which is semantically dead whenever the schemas legitimately
                // differ: sema never accepts a live `Ok` payload whose type
                // mismatches the target. The tag and reason are copied
                // faithfully while the payload is rebuilt as a well-typed
                // default so reference-typed slots never hold immediate bits.
                let tag = self.push(
                    ValueType::Int,
                    Operation::RecordField {
                        value: reg,
                        field: 0,
                    },
                )?;
                let reason_ty = self.records[usize::from(target_schema)].fields[2].1;
                let reason = self.push(
                    reason_ty,
                    Operation::RecordField {
                        value: reg,
                        field: 2,
                    },
                )?;
                let payload_ty = self.records[usize::from(target_schema)].fields[1].1;
                let payload = self.default_value_for(payload_ty)?;
                return self.push(
                    target_ty,
                    Operation::RecordNew {
                        schema: target_schema,
                        arguments: vec![tag, payload, reason],
                    },
                );
            }
        }
        if self.null_regs.contains(&reg) {
            if target_ty == ValueType::Pid {
                return Ok(reg);
            }
            if let Some(inner_vty) = self.opt_inner_type(target_ty) {
                let ValueType::RecordRef(schema) = target_ty else {
                    unreachable!();
                };
                let false_reg = self.push(ValueType::Bool, Operation::Constant(0))?;
                let default_val = self.default_value_for(inner_vty)?;
                return self.push(
                    target_ty,
                    Operation::RecordNew {
                        schema,
                        arguments: vec![false_reg, default_val],
                    },
                );
            }
        }
        if let Some(inner_vty) = self.opt_inner_type(target_ty) {
            if actual_ty == inner_vty {
                let ValueType::RecordRef(schema) = target_ty else {
                    unreachable!();
                };
                let true_reg = self.push(ValueType::Bool, Operation::Constant(1))?;
                return self.push(
                    target_ty,
                    Operation::RecordNew {
                        schema,
                        arguments: vec![true_reg, reg],
                    },
                );
            }
        }
        Ok(reg)
    }

    pub(super) fn lower_opt_is_null(&mut self, reg: Register) -> Result<Register, String> {
        let ty = self.instructions[reg].ty;
        if ty == ValueType::Pid {
            let null_reg = self.push(ValueType::Pid, Operation::NullPid)?;
            self.push(
                ValueType::Bool,
                Operation::Compare(Comparison::Equal, reg, null_reg),
            )
        } else if self.null_regs.contains(&reg) {
            self.push(ValueType::Bool, Operation::Constant(1))
        } else if self.opt_inner_type(ty).is_some() {
            let present = self.push(
                ValueType::Bool,
                Operation::RecordField {
                    value: reg,
                    field: 0,
                },
            )?;
            let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
            self.push(
                ValueType::Bool,
                Operation::Compare(Comparison::Equal, present, zero),
            )
        } else {
            Err("expected optional value for null check".into())
        }
    }

    pub(super) fn lower_opt_is_present(&mut self, reg: Register) -> Result<Register, String> {
        let ty = self.instructions[reg].ty;
        if ty == ValueType::Pid {
            let null_reg = self.push(ValueType::Pid, Operation::NullPid)?;
            self.push(
                ValueType::Bool,
                Operation::Compare(Comparison::NotEqual, reg, null_reg),
            )
        } else if self.null_regs.contains(&reg) {
            self.push(ValueType::Bool, Operation::Constant(0))
        } else if self.opt_inner_type(ty).is_some() {
            self.push(
                ValueType::Bool,
                Operation::RecordField {
                    value: reg,
                    field: 0,
                },
            )
        } else {
            Err("expected optional value for presence check".into())
        }
    }

    pub(super) fn lower_opt_unwrap(&mut self, reg: Register) -> Result<Register, String> {
        let ty = self.instructions[reg].ty;
        if ty == ValueType::Pid {
            Ok(reg)
        } else if let Some(inner_vty) = self.opt_inner_type(ty) {
            self.push(
                inner_vty,
                Operation::RecordField {
                    value: reg,
                    field: 1,
                },
            )
        } else {
            Ok(reg)
        }
    }

    pub(super) fn lower_branch_with<FThen, FElse>(
        &mut self,
        condition: Register,
        mutated_keys: &[String],
        mut emit_then: FThen,
        mut emit_else: FElse,
    ) -> Result<Register, String>
    where
        FThen: FnMut(&mut Self) -> Result<Register, String>,
        FElse: FnMut(&mut Self) -> Result<Register, String>,
    {
        let outer = self.bindings.clone();
        self.push(ValueType::Unit, Operation::If(condition))?;

        self.bindings = outer.clone();
        let then_val = emit_then(self)?;
        let then_bindings = self.bindings.clone();

        let mut then_vec = Vec::with_capacity(1 + mutated_keys.len());
        then_vec.push(then_val);
        for key in mutated_keys {
            then_vec.push(then_bindings[key]);
        }
        let else_index = self.push(ValueType::Unit, Operation::Else(then_vec))?;

        self.bindings = outer.clone();
        let else_val = emit_else(self)?;
        let mut else_vec = Vec::with_capacity(1 + mutated_keys.len());
        else_vec.push(else_val);
        for key in mutated_keys {
            else_vec.push(self.bindings[key]);
        }

        let then_diverged = self.is_diverging(then_val);
        let else_diverged = self.is_diverging(else_val);
        if then_diverged && !else_diverged {
            let ty = self.instructions[else_val].ty;
            self.retype_diverging(then_val, ty);
        } else if else_diverged {
            let ty = self.instructions[then_val].ty;
            self.retype_diverging(else_val, ty);
        }

        let then_regs = match &self.instructions[else_index].operation {
            Operation::Else(regs) => regs.clone(),
            _ => unreachable!(),
        };
        for (&t_reg, &e_reg) in then_regs.iter().zip(&else_vec).skip(1) {
            let td = self.is_diverging(t_reg);
            let ed = self.is_diverging(e_reg);
            if td && !ed {
                let ty = self.instructions[e_reg].ty;
                self.retype_diverging(t_reg, ty);
            } else if !td && ed {
                let ty = self.instructions[t_reg].ty;
                self.retype_diverging(e_reg, ty);
            }
        }

        let phi_types: Vec<ValueType> = then_regs
            .iter()
            .map(|&reg| self.instructions[reg].ty)
            .collect();

        let merged_base = self.push(phi_types[0], Operation::EndIf(else_vec))?;
        if then_diverged && else_diverged {
            self.diverging.insert(merged_base);
            self.diverging_branch_inputs
                .insert(merged_base, (then_val, else_val));
        }
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        self.bindings = outer;
        for (idx, key) in mutated_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), merged_base + 1 + idx);
        }
        Ok(merged_base)
    }

    pub(super) fn lower_if_let_expr(
        &mut self,
        binding: &Name,
        value: &Expr,
        then_branch: &Block,
        else_branch: &Option<Block>,
        span: wings_source::Span,
    ) -> Result<Register, String> {
        let expected_opt = self.resolve_branch_target_span(span)?;
        let val_reg = self.expression(value)?;
        let cond = self.lower_opt_is_present(val_reg)?;
        let mut mutated = BTreeSet::new();
        let mut shadowed = BTreeSet::new();
        if binding.text != "_" && !binding.text.is_empty() {
            shadowed.insert(binding.text.clone());
        }
        collect_assigned_block(then_branch, &mut shadowed, &mut mutated);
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
                let unwrapped = this.lower_opt_unwrap(val_reg)?;
                let saved = this.bindings.get(&binding.text).copied();
                if binding.text != "_" && !binding.text.is_empty() {
                    this.bindings.insert(binding.text.clone(), unwrapped);
                }
                let res = this.block(then_branch)?;
                if let Some(prev) = saved {
                    this.bindings.insert(binding.text.clone(), prev);
                } else {
                    this.bindings.remove(&binding.text);
                }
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

    pub(super) fn lower_coalesce_expr(
        &mut self,
        left: &Expr,
        right: &Expr,
        span: wings_source::Span,
    ) -> Result<Register, String> {
        let expected_opt = self.resolve_branch_target_span(span)?;
        let left_reg = self.expression(left)?;
        let cond = self.lower_opt_is_present(left_reg)?;
        let mut mutated = BTreeSet::new();
        collect_assigned_expr(right, &BTreeSet::new(), &mut mutated);
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|k| self.bindings.contains_key(k))
            .collect();
        self.lower_branch_with(
            cond,
            &mutated_keys,
            |this| {
                if let Some(target_ty) = expected_opt {
                    this.coerce_value(left_reg, target_ty)
                } else {
                    this.lower_opt_unwrap(left_reg)
                }
            },
            |this| {
                let rhs = this.expression(right)?;
                if let Some(target_ty) = expected_opt {
                    this.coerce_value(rhs, target_ty)
                } else {
                    Ok(rhs)
                }
            },
        )
    }
}
