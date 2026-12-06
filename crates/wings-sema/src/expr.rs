use super::*;

impl Checker {
    pub(super) fn expression(&mut self, expression: &Expr, scope: &HashMap<String, usize>) -> Type {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            self.error(
                "T021",
                "expression nesting exceeds the 64-level analysis limit",
                expression.span,
            );
            return Type::Unknown;
        }
        self.expr_depth += 1;
        let ty = self.expression_inner(expression, scope);
        self.expr_depth -= 1;
        ty
    }

    fn expression_inner(&mut self, expression: &Expr, scope: &HashMap<String, usize>) -> Type {
        match &expression.kind {
            ExprKind::Integer(_) => Type::Int,
            ExprKind::String(_) => Type::String,
            ExprKind::InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolatedPart::Expr(inner) = part {
                        let ty = self.expression(inner, scope);
                        if !matches!(ty, Type::String | Type::Int | Type::Bool | Type::Unknown) {
                            self.error(
                                "T005",
                                format!(
                                    "string interpolation supports str, int and bool, found {ty}"
                                ),
                                inner.span,
                            );
                        }
                    }
                }
                Type::String
            }
            ExprKind::Bytes(_) => Type::Bytes,
            ExprKind::Boolean(_) => Type::Bool,
            ExprKind::Unit => Type::Unit,
            ExprKind::Null => Type::NullPid,
            ExprKind::SelfPid => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'self' is only supported in handlers",
                        expression.span,
                    );
                }
                // `self` provably addresses the current actor, so it carries
                // the typed pid instead of erasing into bare `pid`.
                Type::ActorPid(self.current_actor.clone())
            }
            ExprKind::Spawn(target_actor) => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'spawn()' is only supported in handlers",
                        expression.span,
                    );
                }
                match target_actor {
                    None => Type::ActorPid(self.current_actor.clone()),
                    Some(actor_name) => {
                        if actor_name.text.is_empty() {
                            Type::Unknown
                        } else if let Some(&sym) = self.actor_symbols.get(&actor_name.text) {
                            self.references.push(Reference {
                                span: actor_name.span,
                                symbol: sym,
                            });
                            Type::ActorPid(actor_name.text.clone())
                        } else {
                            self.error(
                                "T002",
                                format!("unknown actor '{}'", actor_name.text),
                                actor_name.span,
                            );
                            Type::Unknown
                        }
                    }
                }
            }
            ExprKind::Name(name) => self
                .resolve(name, scope)
                .map_or(Type::Unknown, |symbol| self.symbols[symbol].ty.clone()),
            ExprKind::List { elements, tail } => {
                for elem in elements {
                    let ty = self.expression(elem, scope);
                    self.require(&ty, &Type::Int, elem.span);
                }
                if let Some(tail_expr) = tail {
                    let ty = self.expression(tail_expr, scope);
                    self.require(&ty, &Type::IntList, tail_expr.span);
                }
                Type::IntList
            }
            ExprKind::StructInit { name, base, fields } => {
                let Some((sym, schema)) = self.structs.get(&name.text).cloned() else {
                    self.error("T002", format!("unknown struct '{}'", name.text), name.span);
                    for (_, val) in fields {
                        self.expression(val, scope);
                    }
                    if let Some(b) = base {
                        self.expression(b, scope);
                    }
                    return Type::Unknown;
                };
                self.references.push(Reference {
                    span: name.span,
                    symbol: sym,
                });
                let result_ty = Type::Struct(name.text.clone());
                if let Some(base_expr) = base {
                    let base_ty = self.expression(base_expr, scope);
                    self.require(&base_ty, &result_ty, base_expr.span);
                }
                let mut seen = HashSet::new();
                for (field_name, field_val) in fields {
                    if field_name.span == field_val.span {
                        self.shorthand_spans
                            .insert((field_val.span.start, field_val.span.end));
                    }
                    let val_ty = self.expression(field_val, scope);
                    if !seen.insert(field_name.text.clone()) {
                        self.error(
                            "T004",
                            format!("duplicate field '{}' in struct literal", field_name.text),
                            field_name.span,
                        );
                        continue;
                    }
                    if let Some((_, expected_ty)) =
                        schema.iter().find(|(f, _)| f == &field_name.text)
                    {
                        self.require(&val_ty, expected_ty, field_val.span);
                    } else {
                        self.error(
                            "T019",
                            format!(
                                "unknown field '{}' on struct '{}'",
                                field_name.text, name.text
                            ),
                            field_name.span,
                        );
                    }
                }
                if base.is_none() {
                    for (schema_field, _) in &schema {
                        if !seen.contains(schema_field) {
                            self.error(
                                "T013",
                                format!(
                                    "missing field '{}' in '{}' literal",
                                    schema_field, name.text
                                ),
                                expression.span,
                            );
                        }
                    }
                }
                result_ty
            }
            ExprKind::Field { value, name } => {
                let ty = self.expression(value, scope);
                if let Type::Struct(ref struct_name) = ty {
                    if let Some((_, fields)) = self.structs.get(struct_name) {
                        if let Some((_, field_ty)) = fields.iter().find(|(f, _)| f == &name.text) {
                            return field_ty.clone();
                        }
                    }
                }
                if !matches!(ty, Type::Unknown) {
                    self.error("T019", "unknown field or non-struct value", name.span);
                }
                Type::Unknown
            }
            ExprKind::StaticCall {
                namespace,
                method,
                arguments,
            } => {
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                match (namespace.text.as_str(), method.text.as_str()) {
                    ("bytes", "fill") => {
                        if arguments.len() != 2 {
                            self.error(
                                "T013",
                                format!(
                                    "bytes::fill expects 2 arguments (len, byte), found {}",
                                    arguments.len()
                                ),
                                expression.span,
                            );
                        }
                        for (ty, arg) in arg_types.iter().zip(arguments) {
                            self.require(ty, &Type::Int, arg.span);
                        }
                        Type::Bytes
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!(
                                "unknown static function '{}::{}'",
                                namespace.text, method.text
                            ),
                            expression.span,
                        );
                        Type::Unknown
                    }
                }
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let recv_ty = self.expression(receiver, scope);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if matches!(recv_ty, Type::Unknown) {
                    return Type::Unknown;
                }
                let signature: Option<(&[Type], Type)> = match (&recv_ty, method.text.as_str()) {
                    (Type::Int, "to_str") => Some((&[], Type::String)),
                    (Type::Bool, "to_str") => Some((&[], Type::String)),
                    (Type::IntList, "is_empty") => Some((&[], Type::Bool)),
                    (Type::IntList, "head") => Some((&[], Type::Int)),
                    (Type::IntList, "tail") => Some((&[], Type::IntList)),
                    (Type::IntList, "push") => Some((&[Type::Int], Type::IntList)),
                    (Type::Bytes, "len") => Some((&[], Type::Int)),
                    (Type::Bytes, "is_empty") => Some((&[], Type::Bool)),
                    (Type::Bytes, "at") => Some((&[Type::Int], Type::Int)),
                    (Type::Bytes, "set") => Some((&[Type::Int, Type::Int], Type::Bytes)),
                    (Type::Bytes, "i64_at") => Some((&[Type::Int], Type::Int)),
                    (Type::Bytes, "set_i64") => Some((&[Type::Int, Type::Int], Type::Bytes)),
                    (Type::Bytes, "to_str") => Some((&[], Type::String)),
                    (Type::String, "len") => Some((&[], Type::Int)),
                    (Type::String, "is_empty") => Some((&[], Type::Bool)),
                    (Type::String, "at") => Some((&[Type::Int], Type::Int)),
                    (Type::String, "slice") => Some((&[Type::Int, Type::Int], Type::String)),
                    (Type::String, "bytes") => Some((&[], Type::Bytes)),
                    (Type::Pid | Type::ActorPid(_) | Type::NullPid, "is_null") => {
                        Some((&[], Type::Bool))
                    }
                    (Type::RequestId, "cancel") => {
                        if !self.effects_allowed {
                            self.error(
                                "T018",
                                "'cancel()' is only supported in handlers",
                                expression.span,
                            );
                        }
                        Some((&[], Type::Unit))
                    }
                    _ => None,
                };
                let Some((expected_args, ret_ty)) = signature else {
                    self.error(
                        "T012",
                        format!("unknown method '{}' on type {recv_ty}", method.text),
                        method.span,
                    );
                    return Type::Unknown;
                };
                if arguments.len() != expected_args.len() {
                    self.error(
                        "T013",
                        format!(
                            "method '{}' expects {} argument(s), found {}",
                            method.text,
                            expected_args.len(),
                            arguments.len()
                        ),
                        expression.span,
                    );
                }
                for ((actual, expected), arg) in arg_types.iter().zip(expected_args).zip(arguments)
                {
                    self.require(actual, expected, arg.span);
                }
                ret_ty
            }
            ExprKind::Send { .. }
            | ExprKind::SendAfter { .. }
            | ExprKind::Monitor { .. }
            | ExprKind::Ask { .. } => self.check_effect_expr(expression, scope),
            ExprKind::Call { callee, arguments } => {
                if scope.contains_key(&callee.text) {
                    for argument in arguments {
                        self.expression(argument, scope);
                    }
                    self.error("T012", "local/state bindings are not callable", callee.span);
                    return Type::Unknown;
                }
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();

                if let Some((sym, schema)) = self.structs.get(&callee.text).cloned() {
                    self.references.push(Reference {
                        span: callee.span,
                        symbol: sym,
                    });
                    if arguments.len() != schema.len() {
                        self.error(
                            "T013",
                            format!(
                                "struct '{}' expects {} field(s), found {}",
                                callee.text,
                                schema.len(),
                                arguments.len()
                            ),
                            expression.span,
                        );
                    }
                    for ((actual, (_, expected)), arg) in
                        arg_types.iter().zip(&schema).zip(arguments)
                    {
                        self.require(actual, expected, arg.span);
                    }
                    return Type::Struct(callee.text.clone());
                }

                if let Some(&(sym, fn_idx)) = self.functions.get(&callee.text) {
                    self.references.push(Reference {
                        span: callee.span,
                        symbol: sym,
                    });
                    self.current_call_targets.push(fn_idx);
                    let Type::Function { parameters, result } = self.symbols[sym].ty.clone() else {
                        return Type::Unknown;
                    };
                    if arguments.len() != parameters.len() {
                        self.error(
                            "T013",
                            format!(
                                "{} expects {} argument(s), found {}",
                                callee.text,
                                parameters.len(),
                                arguments.len()
                            ),
                            expression.span,
                        );
                    }
                    for ((actual, (_, expected)), arg) in
                        arg_types.iter().zip(&parameters).zip(arguments)
                    {
                        self.require(actual, expected, arg.span);
                    }
                    return *result;
                }

                match callee.text.as_str() {
                    "gc" => {
                        if !arguments.is_empty() {
                            self.error("T013", "gc() takes no arguments", expression.span);
                        }
                        Type::Unit
                    }
                    "fail" => {
                        if arguments.len() > 1 {
                            self.error(
                                "T013",
                                format!(
                                    "fail expects 0 or 1 argument(s), found {}",
                                    arguments.len()
                                ),
                                expression.span,
                            );
                        } else if let Some(arg) = arguments.first() {
                            self.require(&arg_types[0], &Type::String, arg.span);
                        }
                        Type::Unit
                    }
                    "hostcall" => {
                        if !self.effects_allowed {
                            self.error(
                                "T018",
                                "'hostcall(...)' is only supported in handlers",
                                expression.span,
                            );
                        }
                        if arguments.len() != 3 {
                            self.error(
                                "T013",
                                format!(
                                    "hostcall expects 3 argument(s), found {}",
                                    arguments.len()
                                ),
                                expression.span,
                            );
                        } else {
                            self.require(&arg_types[0], &Type::String, arguments[0].span);
                            self.require(&arg_types[1], &Type::Bytes, arguments[1].span);
                            self.require(&arg_types[2], &Type::Int, arguments[2].span);
                        }
                        Type::Bytes
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!("unknown function '{}'", callee.text),
                            callee.span,
                        );
                        Type::Unknown
                    }
                }
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                // Iteratively walk `else if` chains so valid >64-branch chains
                // folded by the parser do not trip `MAX_EXPR_DEPTH`.
                let mut cur_cond = condition;
                let mut cur_then = then_branch;
                let mut cur_else = else_branch;
                let mut branch_types: Vec<(Type, Span)> = Vec::new();
                loop {
                    let condition_type = self.expression(cur_cond, scope);
                    self.require(&condition_type, &Type::Bool, cur_cond.span);
                    let then_type = self.block(cur_then, &mut scope.clone());
                    branch_types.push((then_type, cur_then.span));
                    let Some(else_block) = cur_else else {
                        let (last_ty, last_span) = branch_types.pop().unwrap();
                        if last_ty != Type::RequestId {
                            self.require(&last_ty, &Type::Unit, last_span);
                        }
                        let mut acc = Type::Unit;
                        for (ty, span) in branch_types.into_iter().rev() {
                            acc = self.join_branch_types(&ty, &acc, span);
                        }
                        break acc;
                    };
                    if else_block.statements.is_empty() {
                        if let Some(tail) = &else_block.tail {
                            if let ExprKind::If {
                                condition: next_cond,
                                then_branch: next_then,
                                else_branch: next_else,
                            } = &tail.kind
                            {
                                cur_cond = next_cond;
                                cur_then = next_then;
                                cur_else = next_else;
                                continue;
                            }
                        }
                    }
                    let mut acc = self.block(else_block, &mut scope.clone());
                    let mut acc_span = else_block.span;
                    for (ty, span) in branch_types.into_iter().rev() {
                        acc = self.join_branch_types(&ty, &acc, acc_span);
                        acc_span = span;
                    }
                    break acc;
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.check_match(scrutinee, arms, expression.span, scope)
            }
            ExprKind::Negate(value) => {
                let actual = self.expression(value, scope);
                self.require(&actual, &Type::Int, value.span);
                Type::Int
            }
            ExprKind::Not(value) => {
                let actual = self.expression(value, scope);
                self.require(&actual, &Type::Bool, value.span);
                Type::Bool
            }
            ExprKind::Binary { .. } => self.check_binary_chain(expression, scope),
            ExprKind::Error => Type::Unknown,
        }
    }

    fn check_binary_chain(&mut self, expression: &Expr, scope: &HashMap<String, usize>) -> Type {
        // Flatten left-associative binary chains iteratively so long flat
        // expressions (e.g. 1 + 1 + ...) do not blow small worker thread stacks.
        let mut chain: Vec<(BinaryOperator, Span, &Expr, Span)> = Vec::new();
        let mut current = expression;
        while let ExprKind::Binary {
            operator,
            left,
            right,
        } = &current.kind
        {
            chain.push((*operator, left.span, right, current.span));
            current = left;
        }
        let mut left_type = self.expression(current, scope);
        for (operator, left_span, right, expr_span) in chain.into_iter().rev() {
            let right_type = self.expression(right, scope);
            left_type = match operator {
                BinaryOperator::And | BinaryOperator::Or => {
                    self.require(&left_type, &Type::Bool, left_span);
                    self.require(&right_type, &Type::Bool, right.span);
                    Type::Bool
                }
                BinaryOperator::Equal | BinaryOperator::NotEqual => {
                    // Equality is symmetric: `a == b` must be well-typed
                    // exactly when `b == a` is. Compatibility in either
                    // direction means the types overlap (identical, null
                    // against any pid, or a typed pid against bare `pid`).
                    if !self.types_compatible(&left_type, &right_type)
                        && !self.types_compatible(&right_type, &left_type)
                    {
                        self.error(
                            "T005",
                            format!("cannot compare {left_type} with {right_type}"),
                            expr_span,
                        );
                    }
                    if matches!(
                        left_type,
                        Type::Struct(_) | Type::IntList | Type::Bytes | Type::RequestId
                    ) || matches!(
                        right_type,
                        Type::Struct(_) | Type::IntList | Type::Bytes | Type::RequestId
                    ) {
                        self.error(
                            "T015",
                            "heap references and request capabilities cannot be compared with == or !=",
                            expr_span,
                        );
                    }
                    Type::Bool
                }
                BinaryOperator::Add => {
                    if left_type == Type::String {
                        self.require(&right_type, &Type::String, right.span);
                        Type::String
                    } else if left_type == Type::Unknown && right_type == Type::String {
                        Type::String
                    } else if left_type == Type::Unknown && right_type == Type::Unknown {
                        Type::Unknown
                    } else {
                        self.require(&left_type, &Type::Int, left_span);
                        self.require(&right_type, &Type::Int, right.span);
                        Type::Int
                    }
                }
                BinaryOperator::Less
                | BinaryOperator::LessEqual
                | BinaryOperator::Greater
                | BinaryOperator::GreaterEqual => {
                    self.require(&left_type, &Type::Int, left_span);
                    self.require(&right_type, &Type::Int, right.span);
                    Type::Bool
                }
                BinaryOperator::Subtract
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Remainder => {
                    self.require(&left_type, &Type::Int, left_span);
                    self.require(&right_type, &Type::Int, right.span);
                    Type::Int
                }
            };
        }
        left_type
    }
}
