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

        let cond = self.lower_pattern_test(scrutinee, &first.pattern, true)?;

        self.lower_branch_with(
            cond,
            mutated_keys,
            |this| this.lower_match_arm_body(scrutinee, first, expected_opt),
            |this| this.lower_match_chain(scrutinee, rest, mutated_keys, expected_opt),
        )
    }

    fn enum_pattern_fields<'p>(
        &self,
        scrutinee: Register,
        enum_name: &str,
        variant: &str,
        args: &'p wings_syntax::ast::EnumPatternArgs,
    ) -> Result<Vec<(usize, ValueType, &'p MatchPattern)>, String> {
        if matches!(enum_name, "ExitReason" | "Reply") {
            let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                return Err("expected builtin enum record".into());
            };
            let mut out = Vec::new();
            if let wings_syntax::ast::EnumPatternArgs::Tuple(subpats) = args {
                if let Some(subpat) = subpats.first() {
                    let field_idx = match (enum_name, variant) {
                        ("ExitReason", "Fault") | ("Reply", "Ok") => 1,
                        ("Reply", "Failed") => 2,
                        _ => return Err("unexpected binding on unit builtin variant".into()),
                    };
                    let field_ty = self.records[usize::from(schema_idx)].fields[field_idx].1;
                    out.push((field_idx, field_ty, subpat));
                }
            }
            return Ok(out);
        }

        let variant_fields = {
            let layout = self.enum_layout(enum_name)?;
            layout
                .variants
                .iter()
                .find(|v| v.name == variant)
                .ok_or("unknown enum variant in match")?
                .fields
                .clone()
        };
        let mut out = Vec::new();
        match args {
            wings_syntax::ast::EnumPatternArgs::Unit => {}
            wings_syntax::ast::EnumPatternArgs::Tuple(subpats) => {
                for (subpat, (_, slot, vty)) in subpats.iter().zip(&variant_fields) {
                    out.push((*slot, *vty, subpat));
                }
            }
            wings_syntax::ast::EnumPatternArgs::Named(field_pats) => {
                for (field, subpat) in field_pats {
                    let (_, slot, vty) = variant_fields
                        .iter()
                        .find(|(opt_name, _, _)| opt_name.as_deref() == Some(field.text.as_str()))
                        .ok_or("unknown enum field in match")?;
                    out.push((*slot, *vty, subpat));
                }
            }
        }
        Ok(out)
    }

    fn lower_pattern_test(
        &mut self,
        scrutinee: Register,
        pattern: &MatchPattern,
        is_top_level: bool,
    ) -> Result<Register, String> {
        match pattern {
            MatchPattern::Wildcard(_) => self.push(ValueType::Bool, Operation::Constant(1)),
            MatchPattern::Binding(_) => {
                if is_top_level {
                    self.lower_opt_is_present(scrutinee)
                } else {
                    self.push(ValueType::Bool, Operation::Constant(1))
                }
            }
            MatchPattern::Null(_) => self.lower_opt_is_null(scrutinee),
            MatchPattern::Integer(val, _) => {
                let target = self.push(ValueType::Int, Operation::Constant(*val))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )
            }
            MatchPattern::Boolean(val, _) => {
                let target = self.push(ValueType::Bool, Operation::Constant(i64::from(*val)))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )
            }
            MatchPattern::String(lit, _) => {
                let target =
                    self.push(ValueType::StringRef, Operation::StringLiteral(lit.clone()))?;
                self.push(ValueType::Bool, Operation::EqualStrings(scrutinee, target))
            }
            MatchPattern::EmptyList(_) => {
                self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))
            }
            MatchPattern::ConsList { .. } => {
                let empty = self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))?;
                let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, empty, zero),
                )
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                ..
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
                let tag_ok = self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, actual_tag, expected),
                )?;

                let refutable_subs: Vec<_> = self
                    .enum_pattern_fields(scrutinee, &enum_name.text, &variant.text, args)?
                    .into_iter()
                    .filter(|(_, _, p)| {
                        !matches!(p, MatchPattern::Wildcard(_) | MatchPattern::Binding(_))
                    })
                    .collect();

                if refutable_subs.is_empty() {
                    return Ok(tag_ok);
                }

                self.lower_branch_with(
                    tag_ok,
                    &[],
                    |this| this.lower_subpattern_chain(scrutinee, &refutable_subs),
                    |this| this.push(ValueType::Bool, Operation::Constant(0)),
                )
            }
        }
    }

    fn lower_subpattern_chain(
        &mut self,
        parent: Register,
        subs: &[(usize, ValueType, &MatchPattern)],
    ) -> Result<Register, String> {
        let [(slot, vty, pat), rest @ ..] = subs else {
            return self.push(ValueType::Bool, Operation::Constant(1));
        };
        let field_val = self.push(
            *vty,
            Operation::RecordField {
                value: parent,
                field: *slot,
            },
        )?;
        let cond = self.lower_pattern_test(field_val, pat, false)?;
        if rest.is_empty() {
            return Ok(cond);
        }
        self.lower_branch_with(
            cond,
            &[],
            |this| this.lower_subpattern_chain(parent, rest),
            |this| this.push(ValueType::Bool, Operation::Constant(0)),
        )
    }

    pub(super) fn lower_match_arm_body(
        &mut self,
        scrutinee: Register,
        arm: &MatchArm,
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let mut saved: Vec<(String, Option<Register>)> = Vec::new();
        self.bind_pattern(scrutinee, &arm.pattern, true, &mut saved)?;
        let res = self.block(&arm.body)?;
        for (name, prev) in saved.into_iter().rev() {
            if let Some(reg) = prev {
                self.bindings.insert(name, reg);
            } else {
                self.bindings.remove(&name);
            }
        }
        if let Some(target_ty) = expected_opt {
            self.coerce_value(res, target_ty)
        } else {
            Ok(res)
        }
    }

    fn bind_pattern(
        &mut self,
        scrutinee: Register,
        pattern: &MatchPattern,
        is_top_level: bool,
        saved: &mut Vec<(String, Option<Register>)>,
    ) -> Result<(), String> {
        match pattern {
            MatchPattern::Wildcard(_)
            | MatchPattern::Null(_)
            | MatchPattern::Integer(_, _)
            | MatchPattern::Boolean(_, _)
            | MatchPattern::String(_, _)
            | MatchPattern::EmptyList(_) => Ok(()),
            MatchPattern::Binding(name) => {
                if name.text != "_" && !name.text.is_empty() {
                    let bound = if is_top_level {
                        self.lower_opt_unwrap(scrutinee)?
                    } else {
                        scrutinee
                    };
                    saved.push((name.text.clone(), self.bindings.get(&name.text).copied()));
                    self.bindings.insert(name.text.clone(), bound);
                }
                Ok(())
            }
            MatchPattern::ConsList { head, tail, span } => {
                let elem_vty = self.resolve_list_elem_span(*span)?;
                let is_ref = elem_vty.is_reference();
                if head.text != "_" && !head.text.is_empty() {
                    saved.push((head.text.clone(), self.bindings.get(&head.text).copied()));
                    let h = self.push(
                        elem_vty,
                        if is_ref {
                            Operation::HeadRef(scrutinee)
                        } else {
                            Operation::HeadInt(scrutinee)
                        },
                    )?;
                    self.bindings.insert(head.text.clone(), h);
                }
                if tail.text != "_" && !tail.text.is_empty() {
                    saved.push((tail.text.clone(), self.bindings.get(&tail.text).copied()));
                    let t = self.push(
                        ValueType::ListRef,
                        if is_ref {
                            Operation::TailRefs(scrutinee)
                        } else {
                            Operation::TailInts(scrutinee)
                        },
                    )?;
                    self.bindings.insert(tail.text.clone(), t);
                }
                Ok(())
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                ..
            } => {
                let fields =
                    self.enum_pattern_fields(scrutinee, &enum_name.text, &variant.text, args)?;
                for (slot, vty, subpat) in fields {
                    if matches!(subpat, MatchPattern::Wildcard(_)) {
                        continue;
                    }
                    let extracted = self.push(
                        vty,
                        Operation::RecordField {
                            value: scrutinee,
                            field: slot,
                        },
                    )?;
                    self.bind_pattern(extracted, subpat, false, saved)?;
                }
                Ok(())
            }
        }
    }
}
