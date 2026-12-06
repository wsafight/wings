use super::*;

impl Lowerer<'_> {
    pub(super) fn lower_match_arms(
        &mut self,
        scrutinee: Register,
        arms: &[MatchArm],
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let mut mutated = BTreeSet::new();
        for arm in arms {
            collect_assigned_arm(arm, &mut mutated);
        }
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|key| self.bindings.contains_key(key))
            .collect();
        self.lower_match_chain(scrutinee, arms, &mutated_keys, expected_opt)
    }

    fn lower_match_chain(
        &mut self,
        scrutinee: Register,
        arms: &[MatchArm],
        mutated_keys: &[String],
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let [first, rest @ ..] = arms else {
            return Err("empty match arms".into());
        };
        if rest.is_empty() || matches!(first.pattern, MatchPattern::Wildcard(_)) {
            return self.lower_match_arm_body(scrutinee, first, expected_opt);
        }

        let cond = match &first.pattern {
            MatchPattern::Wildcard(_) => unreachable!(),
            MatchPattern::Binding(_) => self.lower_opt_is_present(scrutinee)?,
            MatchPattern::Null(_) => self.lower_opt_is_null(scrutinee)?,
            MatchPattern::Integer(val, _) => {
                let target = self.push(ValueType::Int, Operation::Constant(*val))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )?
            }
            MatchPattern::Boolean(val, _) => {
                let target = self.push(ValueType::Bool, Operation::Constant(i64::from(*val)))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )?
            }
            MatchPattern::String(lit, _) => {
                let target =
                    self.push(ValueType::StringRef, Operation::StringLiteral(lit.clone()))?;
                self.push(ValueType::Bool, Operation::EqualStrings(scrutinee, target))?
            }
            MatchPattern::EmptyList(_) => {
                self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))?
            }
            MatchPattern::ConsList { .. } => {
                let empty = self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))?;
                let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, empty, zero),
                )?
            }
            MatchPattern::EnumVariant {
                enum_name, variant, ..
            } => {
                let tag_val = match enum_name.text.as_str() {
                    "ExitReason" => builtin_enums::exit_reason_tag(&variant.text)?,
                    "Reply" => builtin_enums::reply_tag(&variant.text)?,
                    _ => {
                        let layout = self.enum_layout(&enum_name.text)?;
                        layout
                            .variants
                            .iter()
                            .find(|v| v.name == variant.text)
                            .ok_or("unknown enum variant in match")?
                            .tag
                    }
                };
                let actual_tag = self.push(
                    ValueType::Int,
                    Operation::RecordField {
                        value: scrutinee,
                        field: 0,
                    },
                )?;
                let expected = self.push(ValueType::Int, Operation::Constant(tag_val))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, actual_tag, expected),
                )?
            }
        };

        self.lower_branch_with(
            cond,
            mutated_keys,
            |this| this.lower_match_arm_body(scrutinee, first, expected_opt),
            |this| this.lower_match_chain(scrutinee, rest, mutated_keys, expected_opt),
        )
    }

    pub(super) fn lower_match_arm_body(
        &mut self,
        scrutinee: Register,
        arm: &MatchArm,
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let res = self.lower_match_arm_body_inner(scrutinee, arm)?;
        if let Some(target_ty) = expected_opt {
            self.coerce_value(res, target_ty)
        } else {
            Ok(res)
        }
    }

    fn lower_match_arm_body_inner(
        &mut self,
        scrutinee: Register,
        arm: &MatchArm,
    ) -> Result<Register, String> {
        if let MatchPattern::Binding(name) = &arm.pattern {
            let saved = self.bindings.get(&name.text).copied();
            if name.text != "_" && !name.text.is_empty() {
                let bound = self.lower_opt_unwrap(scrutinee)?;
                self.bindings.insert(name.text.clone(), bound);
            }
            let res = self.block(&arm.body)?;
            if let Some(prev) = saved {
                self.bindings.insert(name.text.clone(), prev);
            } else {
                self.bindings.remove(&name.text);
            }
            return Ok(res);
        }
        if let MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } = &arm.pattern
        {
            if matches!(enum_name.text.as_str(), "ExitReason" | "Reply") {
                let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                    return Err("expected builtin enum record".into());
                };
                let mut saved: Option<(String, Option<Register>)> = None;
                if let wings_syntax::ast::EnumPatternArgs::Tuple(bindings) = args {
                    if let Some(binding) = bindings.first() {
                        if binding.text != "_" && !binding.text.is_empty() {
                            let field_idx = match (enum_name.text.as_str(), variant.text.as_str()) {
                                ("ExitReason", "Fault") | ("Reply", "Ok") => 1,
                                ("Reply", "Failed") => 2,
                                _ => {
                                    return Err("unexpected binding on unit builtin variant".into());
                                }
                            };
                            let field_ty =
                                self.records[usize::from(schema_idx)].fields[field_idx].1;
                            saved = Some((
                                binding.text.clone(),
                                self.bindings.get(&binding.text).copied(),
                            ));
                            let extracted = self.push(
                                field_ty,
                                Operation::RecordField {
                                    value: scrutinee,
                                    field: field_idx,
                                },
                            )?;
                            self.bindings.insert(binding.text.clone(), extracted);
                        }
                    }
                }
                let res = self.block(&arm.body)?;
                if let Some((name, prev)) = saved {
                    if let Some(reg) = prev {
                        self.bindings.insert(name, reg);
                    } else {
                        self.bindings.remove(&name);
                    }
                }
                return Ok(res);
            }
            let variant_fields = {
                let layout = self.enum_layout(&enum_name.text)?;
                layout
                    .variants
                    .iter()
                    .find(|v| v.name == variant.text)
                    .ok_or("unknown enum variant in match")?
                    .fields
                    .clone()
            };
            let mut saved: Vec<(String, Option<Register>)> = Vec::new();
            match args {
                wings_syntax::ast::EnumPatternArgs::Unit => {}
                wings_syntax::ast::EnumPatternArgs::Tuple(bindings) => {
                    for (binding, (_, slot, vty)) in bindings.iter().zip(&variant_fields) {
                        if binding.text != "_" && !binding.text.is_empty() {
                            saved.push((
                                binding.text.clone(),
                                self.bindings.get(&binding.text).copied(),
                            ));
                            let extracted = self.push(
                                *vty,
                                Operation::RecordField {
                                    value: scrutinee,
                                    field: *slot,
                                },
                            )?;
                            self.bindings.insert(binding.text.clone(), extracted);
                        }
                    }
                }
                wings_syntax::ast::EnumPatternArgs::Named(field_bindings) => {
                    for (field, binding) in field_bindings {
                        if binding.text != "_" && !binding.text.is_empty() {
                            let (_, slot, vty) = variant_fields
                                .iter()
                                .find(|(opt_name, _, _)| {
                                    opt_name.as_deref() == Some(field.text.as_str())
                                })
                                .ok_or("unknown enum field in match")?;
                            saved.push((
                                binding.text.clone(),
                                self.bindings.get(&binding.text).copied(),
                            ));
                            let extracted = self.push(
                                *vty,
                                Operation::RecordField {
                                    value: scrutinee,
                                    field: *slot,
                                },
                            )?;
                            self.bindings.insert(binding.text.clone(), extracted);
                        }
                    }
                }
            }
            let res = self.block(&arm.body)?;
            for (name, prev) in saved.into_iter().rev() {
                if let Some(reg) = prev {
                    self.bindings.insert(name, reg);
                } else {
                    self.bindings.remove(&name);
                }
            }
            return Ok(res);
        }
        if let MatchPattern::ConsList { head, tail, .. } = &arm.pattern {
            let saved_head = self.bindings.get(&head.text).copied();
            let saved_tail = self.bindings.get(&tail.text).copied();
            if head.text != "_" && !head.text.is_empty() {
                let h = self.push(ValueType::Int, Operation::HeadInt(scrutinee))?;
                self.bindings.insert(head.text.clone(), h);
            }
            if tail.text != "_" && !tail.text.is_empty() {
                let t = self.push(ValueType::ListRef, Operation::TailInts(scrutinee))?;
                self.bindings.insert(tail.text.clone(), t);
            }
            let res = self.block(&arm.body)?;
            if let Some(prev) = saved_head {
                self.bindings.insert(head.text.clone(), prev);
            } else {
                self.bindings.remove(&head.text);
            }
            if let Some(prev) = saved_tail {
                self.bindings.insert(tail.text.clone(), prev);
            } else {
                self.bindings.remove(&tail.text);
            }
            Ok(res)
        } else {
            self.block(&arm.body)
        }
    }
}
