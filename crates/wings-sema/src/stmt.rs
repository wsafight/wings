use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PatternCase<'pattern> {
    Fallback,
    Null,
    NonNull,
    Integer(i64),
    Boolean(bool),
    String(&'pattern str),
    EmptyList,
    NonemptyList,
    EnumVariant(&'pattern str),
}

fn pattern_case<'pattern>(
    pattern: &'pattern MatchPattern,
    scrutinee_ty: &Type,
) -> PatternCase<'pattern> {
    match pattern {
        MatchPattern::Wildcard(_) => PatternCase::Fallback,
        MatchPattern::Binding(_) => {
            if matches!(scrutinee_ty, Type::Optional(_)) {
                PatternCase::NonNull
            } else {
                PatternCase::Fallback
            }
        }
        MatchPattern::Null(_) => PatternCase::Null,
        MatchPattern::Integer(value, _) => PatternCase::Integer(*value),
        MatchPattern::Boolean(value, _) => PatternCase::Boolean(*value),
        MatchPattern::String(value, _) => PatternCase::String(value),
        MatchPattern::EmptyList(_) => PatternCase::EmptyList,
        MatchPattern::ConsList { .. } => PatternCase::NonemptyList,
        MatchPattern::EnumVariant { variant, .. } => PatternCase::EnumVariant(&variant.text),
    }
}

fn covers_all_cases(cases: &HashSet<PatternCase<'_>>, ty: &Type, enums: &EnumMap) -> bool {
    use PatternCase::*;

    cases.contains(&Fallback)
        || match ty {
            Type::Bool => cases.contains(&Boolean(true)) && cases.contains(&Boolean(false)),
            Type::IntList => cases.contains(&EmptyList) && cases.contains(&NonemptyList),
            Type::Optional(_) => cases.contains(&Null) && cases.contains(&NonNull),
            Type::Enum(name) => enums.get(name).is_some_and(|entry| {
                !entry.variants.is_empty()
                    && entry
                        .variants
                        .iter()
                        .all(|v| cases.contains(&EnumVariant(&v.name)))
            }),
            _ => false,
        }
}

impl Checker {
    pub(super) fn check_assign_target(
        &mut self,
        target: &AssignTarget,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let Some(symbol) = self.resolve(&target.base, scope) else {
            return Type::Unknown;
        };
        if !matches!(
            self.symbols[symbol].kind,
            SymbolKind::State | SymbolKind::Local
        ) {
            self.error(
                "T008",
                "only 'state' and 'let' bindings can be assigned",
                target.base.span,
            );
            return Type::Unknown;
        }
        if self.in_state_initializer && self.symbols[symbol].kind == SymbolKind::State {
            self.error(
                "T008",
                "state initializers cannot assign state bindings",
                target.base.span,
            );
            return Type::Unknown;
        }
        let mut current_ty = self.symbols[symbol].ty.clone();
        for field in &target.fields {
            let next_ty = match &current_ty {
                Type::Struct(struct_name) => self
                    .structs
                    .get(struct_name)
                    .and_then(|(_, fields)| fields.iter().find(|(f, _)| f == &field.text))
                    .map(|(_, field_ty)| field_ty.clone()),
                _ => None,
            };
            if let Some(field_ty) = next_ty {
                current_ty = field_ty;
            } else {
                self.error("T019", "unknown field or non-struct target", field.span);
                return Type::Unknown;
            }
        }
        current_ty
    }

    pub(super) fn block(&mut self, block: &Block, scope: &mut HashMap<String, usize>) -> Type {
        for statement in &block.statements {
            match statement {
                Statement::While { condition, body } => {
                    let condition_type = self.expression(condition, scope);
                    self.require(&condition_type, &Type::Bool, condition.span);
                    let result = self.block(body, &mut scope.clone());
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    body,
                    ..
                } => {
                    if !binding.text.is_empty()
                        && binding.text != "_"
                        && !is_snake_case(&binding.text)
                    {
                        self.error(
                            "T020",
                            "loop variable names must use snake_case",
                            binding.span,
                        );
                    }
                    let start_ty = self.expression(start, scope);
                    self.require(&start_ty, &Type::Int, start.span);
                    let end_ty = self.expression(end, scope);
                    self.require(&end_ty, &Type::Int, end.span);
                    let mut inner_scope = scope.clone();
                    if binding.text != "_" && !binding.text.is_empty() {
                        inner_scope.remove(&binding.text);
                        self.bind(
                            binding,
                            SymbolKind::Local,
                            Type::Int,
                            body.span,
                            &mut inner_scope,
                        );
                    }
                    let result = self.block(body, &mut inner_scope);
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    if !binding.text.is_empty()
                        && binding.text != "_"
                        && !is_snake_case(&binding.text)
                    {
                        self.error(
                            "T020",
                            "loop variable names must use snake_case",
                            binding.span,
                        );
                    }
                    let list_ty = self.expression(list, scope);
                    self.require(&list_ty, &Type::IntList, list.span);
                    let mut inner_scope = scope.clone();
                    if binding.text != "_" && !binding.text.is_empty() {
                        inner_scope.remove(&binding.text);
                        self.bind(
                            binding,
                            SymbolKind::Local,
                            Type::Int,
                            body.span,
                            &mut inner_scope,
                        );
                    }
                    let result = self.block(body, &mut inner_scope);
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::Assign {
                    target,
                    operator,
                    value,
                } => {
                    let target_ty = self.check_assign_target(target, scope);
                    let actual = self.expression(value, scope);
                    match operator {
                        None => self.require(&actual, &target_ty, value.span),
                        Some(BinaryOperator::Add) => {
                            if matches!(target_ty, Type::Int | Type::String) {
                                self.require(&actual, &target_ty, value.span);
                            } else if !matches!(target_ty, Type::Unknown) {
                                self.error(
                                    "T005",
                                    format!("'+=' requires int or str, found {target_ty}"),
                                    target.span,
                                );
                            }
                        }
                        Some(_) => {
                            self.require(&target_ty, &Type::Int, target.span);
                            self.require(&actual, &Type::Int, value.span);
                        }
                    }
                }
                Statement::Let { name, ty, value } => {
                    if !name.text.is_empty() && name.text != "_" && !is_snake_case(&name.text) {
                        self.error(
                            "T020",
                            "local variable names must use snake_case",
                            name.span,
                        );
                    }
                    let actual = self.expression(value, scope);
                    let declared = ty.as_ref().map(|ty_expr| self.resolve_type(ty_expr));
                    let bound_ty = if let Some(declared) = declared {
                        self.require(&actual, &declared, value.span);
                        declared
                    } else if actual == Type::Null {
                        self.error(
                            "T002",
                            "cannot infer optional type from 'null'; add an explicit ': T?' annotation",
                            name.span,
                        );
                        Type::Unknown
                    } else {
                        actual
                    };
                    if matches!(bound_ty, Type::Optional(_)) {
                        self.optional_expr_types
                            .insert((name.span.start, name.span.end), bound_ty.clone());
                    }
                    self.bind(
                        name,
                        SymbolKind::Local,
                        bound_ty,
                        Span::new(value.span.end, block.span.end),
                        scope,
                    );
                }
                Statement::Expr(value) => {
                    self.expression(value, scope);
                }
            }
        }
        block
            .tail
            .as_ref()
            .map_or(Type::Unit, |tail| self.expression(tail, scope))
    }

    fn bind_pattern_name(
        &mut self,
        binding: &Name,
        ty: Type,
        body_span: Span,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        if binding.text != "_" && !binding.text.is_empty() {
            if !is_snake_case(&binding.text) {
                self.error("T020", "pattern bindings must use snake_case", binding.span);
            }
            if !seen_bindings.insert(binding.text.clone()) {
                self.error("T004", "duplicate pattern binding", binding.span);
            } else {
                arm_scope.remove(&binding.text);
                self.bind(binding, SymbolKind::Local, ty, body_span, arm_scope);
            }
        }
    }

    pub(super) fn check_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let scrutinee_ty = self.expression(scrutinee, scope);
        if !matches!(
            scrutinee_ty,
            Type::Int
                | Type::Bool
                | Type::String
                | Type::IntList
                | Type::Enum(_)
                | Type::Optional(_)
                | Type::Null
                | Type::Pid
                | Type::ActorPid(_)
                | Type::Unknown
        ) {
            self.error(
                "T005",
                format!(
                    "match supports int, bool, str, [int], enum, optional and pid, found {scrutinee_ty}"
                ),
                scrutinee.span,
            );
        }
        if arms.is_empty() {
            self.error("T005", "match requires at least one arm", span);
            return Type::Unknown;
        }
        let mut expected_result: Option<Type> = None;
        let mut cases = HashSet::new();

        for arm in arms {
            let already_exhaustive = covers_all_cases(&cases, &scrutinee_ty, &self.enums);
            let duplicate = !cases.insert(pattern_case(&arm.pattern, &scrutinee_ty));
            if already_exhaustive || duplicate {
                self.error(
                    "T005",
                    "unreachable match arm: pattern already covered",
                    arm.span,
                );
            }
            let mut arm_scope = scope.clone();
            match &arm.pattern {
                MatchPattern::Wildcard(_) => {}
                MatchPattern::Binding(name) => {
                    let bound_ty = match &scrutinee_ty {
                        Type::Optional(inner) => (**inner).clone(),
                        other => other.clone(),
                    };
                    let mut seen = HashSet::new();
                    self.bind_pattern_name(
                        name,
                        bound_ty,
                        arm.body.span,
                        &mut seen,
                        &mut arm_scope,
                    );
                }
                MatchPattern::Null(pat_span) => {
                    if !matches!(scrutinee_ty, Type::Optional(_) | Type::Null | Type::Unknown) {
                        self.error(
                            "T005",
                            format!("expected optional type 'T?' for 'null' pattern, found {scrutinee_ty}"),
                            *pat_span,
                        );
                    }
                }
                MatchPattern::Integer(_, pat_span) => {
                    self.require(&Type::Int, &scrutinee_ty, *pat_span);
                }
                MatchPattern::Boolean(_, pat_span) => {
                    self.require(&Type::Bool, &scrutinee_ty, *pat_span);
                }
                MatchPattern::String(_, pat_span) => {
                    self.require(&Type::String, &scrutinee_ty, *pat_span);
                }
                MatchPattern::EmptyList(pat_span) => {
                    self.require(&Type::IntList, &scrutinee_ty, *pat_span);
                }
                MatchPattern::ConsList {
                    head,
                    tail,
                    span: pat_span,
                } => {
                    self.require(&Type::IntList, &scrutinee_ty, *pat_span);
                    if head.text != "_" && !head.text.is_empty() {
                        if !is_snake_case(&head.text) {
                            self.error("T020", "pattern bindings must use snake_case", head.span);
                        }
                        arm_scope.remove(&head.text);
                        self.bind(
                            head,
                            SymbolKind::Local,
                            Type::Int,
                            arm.body.span,
                            &mut arm_scope,
                        );
                    }
                    if tail.text != "_" && !tail.text.is_empty() {
                        if !is_snake_case(&tail.text) {
                            self.error("T020", "pattern bindings must use snake_case", tail.span);
                        }
                        if tail.text == head.text {
                            self.error("T004", "duplicate pattern binding", tail.span);
                        } else {
                            arm_scope.remove(&tail.text);
                            self.bind(
                                tail,
                                SymbolKind::Local,
                                Type::IntList,
                                arm.body.span,
                                &mut arm_scope,
                            );
                        }
                    }
                }
                MatchPattern::EnumVariant {
                    enum_name,
                    variant,
                    args,
                    span: pat_span,
                } => {
                    let expected_enum = Type::Enum(enum_name.text.clone());
                    self.require(&expected_enum, &scrutinee_ty, *pat_span);
                    if let Some(entry) = self.enums.get(&enum_name.text).cloned() {
                        self.references.push(Reference {
                            span: enum_name.span,
                            symbol: entry.symbol,
                        });
                        if let Some(&vsym) = entry.variant_symbols.get(&variant.text) {
                            self.references.push(Reference {
                                span: variant.span,
                                symbol: vsym,
                            });
                        }
                        if let Some(var_schema) =
                            entry.variants.iter().find(|v| v.name == variant.text)
                        {
                            let mut seen_bindings = HashSet::new();
                            match (&var_schema.fields, args) {
                                (EnumVariantFieldsSchema::Unit, EnumPatternArgs::Unit) => {}
                                (EnumVariantFieldsSchema::Unit, _) => {
                                    self.error(
                                        "T013",
                                        format!(
                                            "unit enum variant '{}::{}' has no fields to destructure",
                                            enum_name.text, variant.text
                                        ),
                                        *pat_span,
                                    );
                                }
                                (
                                    EnumVariantFieldsSchema::Tuple(types),
                                    EnumPatternArgs::Tuple(bindings),
                                ) => {
                                    if bindings.len() != types.len() {
                                        self.error(
                                            "T013",
                                            format!(
                                                "enum variant '{}::{}' expects {} binding(s), found {}",
                                                enum_name.text,
                                                variant.text,
                                                types.len(),
                                                bindings.len()
                                            ),
                                            *pat_span,
                                        );
                                    }
                                    for (binding, ty) in bindings.iter().zip(types) {
                                        self.bind_pattern_name(
                                            binding,
                                            ty.clone(),
                                            arm.body.span,
                                            &mut seen_bindings,
                                            &mut arm_scope,
                                        );
                                    }
                                }
                                (
                                    EnumVariantFieldsSchema::Named(fields),
                                    EnumPatternArgs::Tuple(bindings),
                                ) => {
                                    if bindings.len() != fields.len() {
                                        self.error(
                                            "T013",
                                            format!(
                                                "enum variant '{}::{}' expects {} binding(s), found {}",
                                                enum_name.text,
                                                variant.text,
                                                fields.len(),
                                                bindings.len()
                                            ),
                                            *pat_span,
                                        );
                                    }
                                    for (binding, (_, ty)) in bindings.iter().zip(fields) {
                                        self.bind_pattern_name(
                                            binding,
                                            ty.clone(),
                                            arm.body.span,
                                            &mut seen_bindings,
                                            &mut arm_scope,
                                        );
                                    }
                                }
                                (
                                    EnumVariantFieldsSchema::Named(fields),
                                    EnumPatternArgs::Named(field_bindings),
                                ) => {
                                    let mut seen_fields = HashSet::new();
                                    for (field, binding) in field_bindings {
                                        if !seen_fields.insert(field.text.clone()) {
                                            self.error(
                                                "T004",
                                                format!("duplicate pattern field '{}'", field.text),
                                                field.span,
                                            );
                                        }
                                        if let Some((_, ty)) =
                                            fields.iter().find(|(n, _)| n == &field.text)
                                        {
                                            self.bind_pattern_name(
                                                binding,
                                                ty.clone(),
                                                arm.body.span,
                                                &mut seen_bindings,
                                                &mut arm_scope,
                                            );
                                        } else {
                                            self.error(
                                                "T019",
                                                format!(
                                                    "unknown field '{}' on variant '{}::{}'",
                                                    field.text, enum_name.text, variant.text
                                                ),
                                                field.span,
                                            );
                                        }
                                    }
                                    for (fname, _) in fields {
                                        if !seen_fields.contains(fname) {
                                            self.error(
                                                "T019",
                                                format!(
                                                    "missing field '{}' in pattern '{}::{}'",
                                                    fname, enum_name.text, variant.text
                                                ),
                                                *pat_span,
                                            );
                                        }
                                    }
                                }
                                _ => {
                                    self.error(
                                        "T013",
                                        format!(
                                            "pattern shape does not match variant '{}::{}'",
                                            enum_name.text, variant.text
                                        ),
                                        *pat_span,
                                    );
                                }
                            }
                        } else {
                            self.error(
                                "T012",
                                format!(
                                    "unknown variant '{}' on enum '{}'",
                                    variant.text, enum_name.text
                                ),
                                variant.span,
                            );
                        }
                    } else if !enum_name.text.is_empty() {
                        self.error(
                            "T012",
                            format!("unknown enum '{}'", enum_name.text),
                            enum_name.span,
                        );
                    }
                }
            }
            let arm_ty = self.block(&arm.body, &mut arm_scope);
            if let Some(expected) = &mut expected_result {
                *expected = self.join_branch_types(expected, &arm_ty, arm.body.span);
            } else {
                expected_result = Some(arm_ty);
            }
        }

        if scrutinee_ty != Type::Unknown && !covers_all_cases(&cases, &scrutinee_ty, &self.enums) {
            self.error(
                "T005",
                "non-exhaustive match; add missing cases or a '_' fallback arm",
                span,
            );
        }
        expected_result.unwrap_or(Type::Unknown)
    }
}
