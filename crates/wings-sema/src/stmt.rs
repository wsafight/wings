use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PatternCase<'pattern> {
    Fallback,
    Null,
    Integer(i64),
    Boolean(bool),
    String(&'pattern str),
    EmptyList,
    NonemptyList,
}

impl<'pattern> From<&'pattern MatchPattern> for PatternCase<'pattern> {
    fn from(pattern: &'pattern MatchPattern) -> Self {
        match pattern {
            MatchPattern::Wildcard(_) => Self::Fallback,
            MatchPattern::Null(_) => Self::Null,
            MatchPattern::Integer(value, _) => Self::Integer(*value),
            MatchPattern::Boolean(value, _) => Self::Boolean(*value),
            MatchPattern::String(value, _) => Self::String(value),
            MatchPattern::EmptyList(_) => Self::EmptyList,
            MatchPattern::ConsList { .. } => Self::NonemptyList,
        }
    }
}

fn covers_all_cases(cases: &HashSet<PatternCase<'_>>, ty: &Type) -> bool {
    use PatternCase::*;

    cases.contains(&Fallback)
        || match ty {
            Type::Bool => cases.contains(&Boolean(true)) && cases.contains(&Boolean(false)),
            Type::IntList => cases.contains(&EmptyList) && cases.contains(&NonemptyList),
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
                    } else if actual == Type::NullPid {
                        self.error(
                            "T002",
                            "cannot infer pid type from 'null'; add ': pid' or ': pid<Actor>'",
                            name.span,
                        );
                        Type::Unknown
                    } else {
                        actual
                    };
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
                | Type::Pid
                | Type::ActorPid(_)
                | Type::NullPid
                | Type::Unknown
        ) {
            self.error(
                "T005",
                format!("match supports int, bool, str, [int] and pid, found {scrutinee_ty}"),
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
            let already_exhaustive = covers_all_cases(&cases, &scrutinee_ty);
            let duplicate = !cases.insert(PatternCase::from(&arm.pattern));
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
                MatchPattern::Null(pat_span) => {
                    if !matches!(
                        scrutinee_ty,
                        Type::Pid | Type::ActorPid(_) | Type::NullPid | Type::Unknown
                    ) {
                        self.error(
                            "T005",
                            format!("expected pid for 'null' pattern, found {scrutinee_ty}"),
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
            }
            let arm_ty = self.block(&arm.body, &mut arm_scope);
            if let Some(expected) = &mut expected_result {
                *expected = self.join_branch_types(expected, &arm_ty, arm.body.span);
            } else {
                expected_result = Some(arm_ty);
            }
        }

        if scrutinee_ty != Type::Unknown && !covers_all_cases(&cases, &scrutinee_ty) {
            self.error(
                "T005",
                "non-exhaustive match; add missing cases or a '_' fallback arm",
                span,
            );
        }
        expected_result.unwrap_or(Type::Unknown)
    }
}
