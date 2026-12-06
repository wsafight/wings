use super::*;

impl Checker {
    pub(super) fn check_path_expr(&mut self, namespace: &Name, member: &Name, span: Span) -> Type {
        if let Some(entry) = self.enums.get(&namespace.text).cloned() {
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
        if let Some(entry) = self.enums.get(&namespace.text).cloned() {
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
        if let Some(entry) = self.enums.get(&namespace.text).cloned() {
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
}
