use super::*;

impl Checker {
    pub(super) fn check_path_expr(&mut self, namespace: &Name, member: &Name, span: Span) -> Type {
        if let Some(ty) = self.check_builtin_enum_path(namespace, member, span) {
            return ty;
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&member.text) {
                self.references.push(Reference {
                    span: member.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == member.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Unit => {}
                    EnumVariantFieldsSchema::Tuple(types) => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' expects {} argument(s)",
                                namespace.text,
                                member.text,
                                types.len()
                            ),
                            span,
                        );
                    }
                    EnumVariantFieldsSchema::Named(fields) => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' expects {} field(s)",
                                namespace.text,
                                member.text,
                                fields.len()
                            ),
                            span,
                        );
                    }
                }
                Type::Enum(namespace.text.clone())
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        member.text, namespace.text
                    ),
                    member.span,
                );
                Type::Enum(namespace.text.clone())
            }
        } else {
            self.error(
                "T012",
                format!("unknown enum '{}'", namespace.text),
                namespace.span,
            );
            Type::Unknown
        }
    }

    pub(super) fn check_static_call_expr(
        &mut self,
        namespace: &Name,
        method: &Name,
        arguments: &[Expr],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let arg_types: Vec<Type> = arguments
            .iter()
            .map(|arg| self.expression(arg, scope))
            .collect();
        if let Some(ty) =
            self.check_builtin_enum_call(namespace, method, arguments, &arg_types, span)
        {
            return ty;
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&method.text) {
                self.references.push(Reference {
                    span: method.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == method.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Unit => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant '{}::{}' takes no arguments",
                                namespace.text, method.text
                            ),
                            span,
                        );
                    }
                    EnumVariantFieldsSchema::Tuple(expected_types) => {
                        if arguments.len() != expected_types.len() {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant '{}::{}' expects {} argument(s), found {}",
                                    namespace.text,
                                    method.text,
                                    expected_types.len(),
                                    arguments.len()
                                ),
                                span,
                            );
                        }
                        for ((actual, expected), arg) in
                            arg_types.iter().zip(expected_types).zip(arguments)
                        {
                            self.require(actual, expected, arg.span);
                        }
                    }
                    EnumVariantFieldsSchema::Named(expected_fields) => {
                        if arguments.len() != expected_fields.len() {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant '{}::{}' expects {} argument(s), found {}",
                                    namespace.text,
                                    method.text,
                                    expected_fields.len(),
                                    arguments.len()
                                ),
                                span,
                            );
                        }
                        for ((actual, (_, expected)), arg) in
                            arg_types.iter().zip(expected_fields).zip(arguments)
                        {
                            self.require(actual, expected, arg.span);
                        }
                    }
                }
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        method.text, namespace.text
                    ),
                    method.span,
                );
            }
            return Type::Enum(namespace.text.clone());
        }
        match (namespace.text.as_str(), method.text.as_str()) {
            ("bytes", "fill") => {
                if arguments.len() != 2 {
                    self.error(
                        "T013",
                        format!(
                            "bytes::fill expects 2 arguments (len, byte), found {}",
                            arguments.len()
                        ),
                        span,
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
                    span,
                );
                Type::Unknown
            }
        }
    }

    pub(super) fn check_named_static_call_expr(
        &mut self,
        namespace: &Name,
        method: &Name,
        fields: &[(Name, Expr)],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let mut evaluated = Vec::with_capacity(fields.len());
        for (field_name, value) in fields {
            if field_name.span == value.span {
                self.shorthand_spans
                    .insert((field_name.span.start, field_name.span.end));
            }
            evaluated.push((field_name, value.span, self.expression(value, scope)));
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&method.text) {
                self.references.push(Reference {
                    span: method.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == method.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Named(expected_fields) => {
                        let mut seen = HashSet::new();
                        for (field_name, value_span, actual) in evaluated {
                            if !seen.insert(field_name.text.clone()) {
                                self.error(
                                    "T004",
                                    format!("duplicate variant field '{}'", field_name.text),
                                    field_name.span,
                                );
                            }
                            if let Some((_, expected)) = expected_fields
                                .iter()
                                .find(|(name, _)| name == &field_name.text)
                            {
                                self.require(&actual, expected, value_span);
                            } else {
                                self.error(
                                    "T019",
                                    format!(
                                        "unknown field '{}' on variant '{}::{}'",
                                        field_name.text, namespace.text, method.text
                                    ),
                                    field_name.span,
                                );
                            }
                        }
                        for (expected_name, _) in expected_fields {
                            if !seen.contains(expected_name) {
                                self.error(
                                    "T019",
                                    format!(
                                        "missing field '{}' in '{}::{}'",
                                        expected_name, namespace.text, method.text
                                    ),
                                    span,
                                );
                            }
                        }
                    }
                    _ => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' does not have named fields",
                                namespace.text, method.text
                            ),
                            span,
                        );
                    }
                }
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        method.text, namespace.text
                    ),
                    method.span,
                );
            }
            Type::Enum(namespace.text.clone())
        } else {
            self.error(
                "T012",
                format!("unknown enum '{}'", namespace.text),
                namespace.span,
            );
            Type::Unknown
        }
    }

    pub(super) fn check_if_chain(
        &mut self,
        expression: &Expr,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let mut current = expression;
        let mut branch_types: Vec<(Type, Span)> = Vec::new();
        loop {
            let (then_branch, else_branch, then_type) = match &current.kind {
                ExprKind::If {
                    condition,
                    then_branch,
                    else_branch,
                } => {
                    let cond_ty = self.expression(condition, scope);
                    self.require(&cond_ty, &Type::Bool, condition.span);
                    let ty = self.block(then_branch, &mut scope.clone());
                    (then_branch, else_branch, ty)
                }
                ExprKind::IfLet {
                    binding,
                    value,
                    then_branch,
                    else_branch,
                } => {
                    let val_ty = self.expression(value, scope);
                    let unwrapped = match val_ty {
                        Type::Optional(inner) => *inner,
                        Type::Null | Type::Unknown | Type::Never => Type::Unknown,
                        other => {
                            self.error(
                                "T005",
                                format!("'if let' requires an optional type 'T?', found {other}"),
                                value.span,
                            );
                            Type::Unknown
                        }
                    };
                    let mut then_scope = scope.clone();
                    if binding.text != "_" && !binding.text.is_empty() {
                        if !is_snake_case(&binding.text) {
                            self.error(
                                "T020",
                                "local variable names must use snake_case",
                                binding.span,
                            );
                        }
                        then_scope.remove(&binding.text);
                        self.bind(
                            binding,
                            SymbolKind::Local,
                            unwrapped,
                            then_branch.span,
                            &mut then_scope,
                        );
                    }
                    let ty = self.block(then_branch, &mut then_scope);
                    (then_branch, else_branch, ty)
                }
                _ => unreachable!(),
            };
            branch_types.push((then_type, then_branch.span));
            let Some(else_block) = else_branch else {
                for (ty, span) in branch_types {
                    self.require(&ty, &Type::Unit, span);
                }
                return Type::Unit;
            };
            if let Some(next_if) = else_block.sole_if_expression() {
                current = next_if;
                continue;
            }
            let mut acc = self.block(else_block, &mut scope.clone());
            let mut acc_span = else_block.span;
            for (ty, span) in branch_types.into_iter().rev() {
                acc = self.join_branch_types(&ty, &acc, acc_span);
                acc_span = span;
            }
            return acc;
        }
    }
}
