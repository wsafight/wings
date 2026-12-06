use super::*;

impl Lowerer<'_> {
    pub(super) fn apply_binary_op(
        &mut self,
        operator: BinaryOperator,
        left: Register,
        right: Register,
    ) -> Result<Register, String> {
        if self.instructions[left].ty == ValueType::StringRef
            || self.instructions[right].ty == ValueType::StringRef
        {
            self.retype_diverging(left, ValueType::StringRef);
            self.retype_diverging(right, ValueType::StringRef);
            match operator {
                BinaryOperator::Add => {
                    return self.push(ValueType::StringRef, Operation::ConcatStrings(left, right));
                }
                BinaryOperator::Equal => {
                    return self.push(ValueType::Bool, Operation::EqualStrings(left, right));
                }
                BinaryOperator::NotEqual => {
                    let equal = self.push(ValueType::Bool, Operation::EqualStrings(left, right))?;
                    let false_value = self.push(ValueType::Bool, Operation::Constant(0))?;
                    return self.push(
                        ValueType::Bool,
                        Operation::Compare(Comparison::Equal, equal, false_value),
                    );
                }
                _ => return Err("unsupported string binary operator".into()),
            }
        }
        if matches!(operator, BinaryOperator::Equal | BinaryOperator::NotEqual) {
            let lt = self.instructions[left].ty;
            let rt = self.instructions[right].ty;
            if self.is_diverging(left) && !self.is_diverging(right) {
                self.retype_diverging(left, rt);
            } else if !self.is_diverging(left) && self.is_diverging(right) {
                self.retype_diverging(right, lt);
            }
        } else {
            self.retype_diverging(left, ValueType::Int);
            self.retype_diverging(right, ValueType::Int);
        }
        let operation = match operator {
            BinaryOperator::Add => Operation::Binary(Operator::Add, left, right),
            BinaryOperator::Subtract => Operation::Binary(Operator::Subtract, left, right),
            BinaryOperator::Multiply => Operation::Binary(Operator::Multiply, left, right),
            BinaryOperator::Divide => Operation::Binary(Operator::Divide, left, right),
            BinaryOperator::Remainder => Operation::Binary(Operator::Remainder, left, right),
            BinaryOperator::Equal => Operation::Compare(Comparison::Equal, left, right),
            BinaryOperator::NotEqual => Operation::Compare(Comparison::NotEqual, left, right),
            BinaryOperator::Less => Operation::Compare(Comparison::Less, left, right),
            BinaryOperator::LessEqual => Operation::Compare(Comparison::LessEqual, left, right),
            BinaryOperator::Greater => Operation::Compare(Comparison::Greater, left, right),
            BinaryOperator::GreaterEqual => {
                Operation::Compare(Comparison::GreaterEqual, left, right)
            }
            BinaryOperator::And | BinaryOperator::Or => unreachable!("short-circuit handled early"),
        };
        let ty = if matches!(operation, Operation::Compare(..)) {
            ValueType::Bool
        } else {
            ValueType::Int
        };
        self.push(ty, operation)
    }

    /// Rebuilds the record chain for `base.fields = rhs` bottom-up.
    ///
    /// `rhs_reg` must already be evaluated: the caller evaluates the
    /// right-hand side before re-reading the base binding so a right-hand
    /// side that itself assigns the same base cannot be overwritten by a
    /// stale pre-evaluation snapshot.
    pub(super) fn lower_deep_assign(
        &mut self,
        base_reg: Register,
        fields: &[Name],
        operator: Option<BinaryOperator>,
        rhs_reg: Register,
    ) -> Result<Register, String> {
        if fields.is_empty() {
            return match operator {
                None => {
                    let target_ty = self.instructions[base_reg].ty;
                    self.retype_diverging(rhs_reg, target_ty);
                    Ok(rhs_reg)
                }
                Some(op) => self.apply_binary_op(op, base_reg, rhs_reg),
            };
        }
        let ValueType::RecordRef(schema) = self.instructions[base_reg].ty else {
            return Err("expected struct value in field assignment".into());
        };
        let schema_fields = self.records[usize::from(schema)].fields.clone();
        let (target_idx, (_, target_ty)) = schema_fields
            .iter()
            .enumerate()
            .find(|(_, (name, _))| name == &fields[0].text)
            .ok_or("unknown struct field in assignment")?;
        let target_ty = *target_ty;

        let new_child = if fields.len() == 1 && operator.is_none() {
            rhs_reg
        } else {
            let old_child = self.push(
                target_ty,
                Operation::RecordField {
                    value: base_reg,
                    field: target_idx,
                },
            )?;
            self.lower_deep_assign(old_child, &fields[1..], operator, rhs_reg)?
        };

        let mut new_args = Vec::with_capacity(schema_fields.len());
        for (idx, (_, f_ty)) in schema_fields.into_iter().enumerate() {
            if idx == target_idx {
                new_args.push(new_child);
            } else {
                new_args.push(self.push(
                    f_ty,
                    Operation::RecordField {
                        value: base_reg,
                        field: idx,
                    },
                )?);
            }
        }
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: new_args,
            },
        )
    }

    pub(super) fn statements(&mut self, statements: &[Statement]) -> Result<(), String> {
        for statement in statements {
            match statement {
                Statement::Let { name, value, .. } => {
                    let register = self.expression(value)?;
                    if name.text != "_" && !name.text.is_empty() {
                        let prev = self.bindings.insert(name.text.clone(), register);
                        if let Some(scope) = self.shadow_scopes.last_mut() {
                            scope.entry(name.text.clone()).or_insert(prev);
                        }
                    }
                }
                Statement::Assign {
                    target,
                    operator,
                    value,
                } => {
                    // Evaluate the right-hand side before reading the target
                    // binding: `p.a = if c { p.b = x; y } else { z }` mutates
                    // `p` during evaluation, and reconstructing the assignment
                    // from the pre-evaluation snapshot would silently discard
                    // that mutation.
                    let rhs = self.expression(value)?;
                    let current = self.bindings[&target.base.text];
                    let updated =
                        self.lower_deep_assign(current, &target.fields, *operator, rhs)?;
                    self.bindings.insert(target.base.text.clone(), updated);
                }
                Statement::Expr(value) => {
                    self.expression(value)?;
                }
                Statement::While { condition, body } => {
                    let mut mutated = BTreeSet::new();
                    collect_assigned_expr(condition, &BTreeSet::new(), &mut mutated);
                    collect_assigned_block(body, &mut BTreeSet::new(), &mut mutated);
                    let carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    self.lower_loop_with(
                        &carried,
                        |this| this.expression(condition),
                        |this| this.unit_block(body),
                    )?;
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    inclusive,
                    body,
                    ..
                } => {
                    let start_reg = self.expression(start)?;
                    let end_reg = self.expression(end)?;
                    let cur_key = self.fresh_temp("for_cur");
                    self.bindings.insert(cur_key.clone(), start_reg);

                    let mut mutated = BTreeSet::new();
                    let mut shadowed = BTreeSet::new();
                    if binding.text != "_" && !binding.text.is_empty() {
                        shadowed.insert(binding.text.clone());
                    }
                    collect_assigned_block(body, &mut shadowed, &mut mutated);
                    let mut carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    carried.push(cur_key.clone());

                    if *inclusive {
                        let init_done = self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Greater, start_reg, end_reg),
                        )?;
                        let done_key = self.fresh_temp("for_done");
                        self.bindings.insert(done_key.clone(), init_done);
                        carried.push(done_key.clone());
                        carried.sort();

                        self.lower_loop_with(
                            &carried,
                            |this| {
                                let done = this.bindings[&done_key];
                                let zero = this.push(ValueType::Bool, Operation::Constant(0))?;
                                this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, done, zero),
                                )
                            },
                            |this| {
                                let cur = this.bindings[&cur_key];
                                let saved_outer = this.bindings.get(&binding.text).copied();
                                if binding.text != "_" && !binding.text.is_empty() {
                                    this.bindings.insert(binding.text.clone(), cur);
                                }
                                this.unit_block(body)?;
                                if let Some(prev) = saved_outer {
                                    this.bindings.insert(binding.text.clone(), prev);
                                } else {
                                    this.bindings.remove(&binding.text);
                                }
                                let at_end = this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, cur, end_reg),
                                )?;
                                let step_keys = vec![cur_key.clone(), done_key.clone()];
                                this.lower_branch_with(
                                    at_end,
                                    &step_keys,
                                    |b| {
                                        let t = b.push(ValueType::Bool, Operation::Constant(1))?;
                                        b.bindings.insert(done_key.clone(), t);
                                        b.push(ValueType::Unit, Operation::Constant(0))
                                    },
                                    |b| {
                                        let one = b.push(ValueType::Int, Operation::Constant(1))?;
                                        let next = b.push(
                                            ValueType::Int,
                                            Operation::Binary(Operator::Add, cur, one),
                                        )?;
                                        b.bindings.insert(cur_key.clone(), next);
                                        b.push(ValueType::Unit, Operation::Constant(0))
                                    },
                                )?;
                                Ok(())
                            },
                        )?;
                        self.bindings.remove(&done_key);
                    } else {
                        carried.sort();
                        self.lower_loop_with(
                            &carried,
                            |this| {
                                let cur = this.bindings[&cur_key];
                                this.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Less, cur, end_reg),
                                )
                            },
                            |this| {
                                let cur = this.bindings[&cur_key];
                                let saved_outer = this.bindings.get(&binding.text).copied();
                                if binding.text != "_" && !binding.text.is_empty() {
                                    this.bindings.insert(binding.text.clone(), cur);
                                }
                                this.unit_block(body)?;
                                if let Some(prev) = saved_outer {
                                    this.bindings.insert(binding.text.clone(), prev);
                                } else {
                                    this.bindings.remove(&binding.text);
                                }
                                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                                let next = this.push(
                                    ValueType::Int,
                                    Operation::Binary(Operator::Add, cur, one),
                                )?;
                                this.bindings.insert(cur_key.clone(), next);
                                Ok(())
                            },
                        )?;
                    }
                    self.bindings.remove(&cur_key);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    let list_reg = self.expression(list)?;
                    let cursor_key = self.fresh_temp("for_list");
                    self.bindings.insert(cursor_key.clone(), list_reg);

                    let mut mutated = BTreeSet::new();
                    let mut shadowed = BTreeSet::new();
                    if binding.text != "_" && !binding.text.is_empty() {
                        shadowed.insert(binding.text.clone());
                    }
                    collect_assigned_block(body, &mut shadowed, &mut mutated);
                    let mut carried: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    carried.push(cursor_key.clone());
                    carried.sort();

                    self.lower_loop_with(
                        &carried,
                        |this| {
                            let cur = this.bindings[&cursor_key];
                            let empty = this.push(ValueType::Bool, Operation::IsEmptyInts(cur))?;
                            let zero = this.push(ValueType::Bool, Operation::Constant(0))?;
                            this.push(
                                ValueType::Bool,
                                Operation::Compare(Comparison::Equal, empty, zero),
                            )
                        },
                        |this| {
                            let cur = this.bindings[&cursor_key];
                            let head = this.push(ValueType::Int, Operation::HeadInt(cur))?;
                            let tail = this.push(ValueType::ListRef, Operation::TailInts(cur))?;
                            this.bindings.insert(cursor_key.clone(), tail);
                            let saved_outer = this.bindings.get(&binding.text).copied();
                            if binding.text != "_" && !binding.text.is_empty() {
                                this.bindings.insert(binding.text.clone(), head);
                            }
                            this.unit_block(body)?;
                            if let Some(prev) = saved_outer {
                                this.bindings.insert(binding.text.clone(), prev);
                            } else {
                                this.bindings.remove(&binding.text);
                            }
                            Ok(())
                        },
                    )?;
                    self.bindings.remove(&cursor_key);
                }
            }
        }
        Ok(())
    }

    pub(super) fn lower_match_arms(
        &mut self,
        scrutinee: Register,
        arms: &[MatchArm],
    ) -> Result<Register, String> {
        // The merge-key set is the union of assignments across every arm and
        // never shrinks as the chain descends, so compute it once here instead
        // of rescanning all remaining arms at each level (O(K^2) -> O(N)).
        let mut mutated = BTreeSet::new();
        for arm in arms {
            collect_assigned_arm(arm, &mut mutated);
        }
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|key| self.bindings.contains_key(key))
            .collect();
        self.lower_match_chain(scrutinee, arms, &mutated_keys)
    }

    fn lower_match_chain(
        &mut self,
        scrutinee: Register,
        arms: &[MatchArm],
        mutated_keys: &[String],
    ) -> Result<Register, String> {
        let [first, rest @ ..] = arms else {
            return Err("empty match arms".into());
        };
        if rest.is_empty() || matches!(first.pattern, MatchPattern::Wildcard(_)) {
            return self.lower_match_arm_body(scrutinee, first);
        }

        let cond = match &first.pattern {
            MatchPattern::Wildcard(_) => unreachable!(),
            MatchPattern::Null(_) => {
                let target = self.push(ValueType::Pid, Operation::NullPid)?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )?
            }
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
                let tag_val = {
                    let layout = self.enum_layout(&enum_name.text)?;
                    layout
                        .variants
                        .iter()
                        .find(|v| v.name == variant.text)
                        .ok_or("unknown enum variant in match")?
                        .tag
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
            |this| this.lower_match_arm_body(scrutinee, first),
            |this| this.lower_match_chain(scrutinee, rest, mutated_keys),
        )
    }

    pub(super) fn lower_match_arm_body(
        &mut self,
        scrutinee: Register,
        arm: &MatchArm,
    ) -> Result<Register, String> {
        if let MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } = &arm.pattern
        {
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
