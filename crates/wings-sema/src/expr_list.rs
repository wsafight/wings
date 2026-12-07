use super::*;

impl Checker {
    pub(super) fn check_list_literal(
        &mut self,
        elements: &[Expr],
        tail: Option<&Expr>,
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if elements.is_empty() {
            if let Some(tail_expr) = tail {
                let tail_ty = self.expression(tail_expr, scope);
                return match &tail_ty {
                    Type::List(elem) => {
                        self.list_elem_types
                            .insert((span.start, span.end), elem.as_ref().clone());
                        tail_ty
                    }
                    Type::EmptyList | Type::Unknown => tail_ty,
                    _ => {
                        self.error(
                            "T002",
                            format!("list tail must be a list, found {tail_ty}"),
                            tail_expr.span,
                        );
                        Type::Unknown
                    }
                };
            }
            return Type::EmptyList;
        }
        let mut elem_ty: Option<Type> = None;
        for elem in elements {
            let ty = self.expression(elem, scope);
            if matches!(ty, Type::RequestId | Type::Never) {
                self.error(
                    "T002",
                    format!("type '{ty}' cannot be stored in a list"),
                    elem.span,
                );
                continue;
            }
            elem_ty = Some(match elem_ty {
                None => ty,
                Some(prev) => self.join_branch_types(&prev, &ty, elem.span),
            });
        }
        let mut elem_ty = elem_ty.unwrap_or(Type::Unknown);
        if let Some(tail_expr) = tail {
            let tail_ty = self.expression(tail_expr, scope);
            match &tail_ty {
                Type::List(tail_elem) => {
                    elem_ty = self.join_branch_types(&elem_ty, tail_elem, tail_expr.span);
                }
                Type::EmptyList | Type::Unknown => {}
                _ => {
                    self.error(
                        "T002",
                        format!("list tail must be a list, found {tail_ty}"),
                        tail_expr.span,
                    );
                }
            }
        }
        self.list_elem_types
            .insert((span.start, span.end), elem_ty.clone());
        Type::List(Box::new(elem_ty))
    }

    pub(super) fn check_list_method(
        &mut self,
        recv_ty: &Type,
        method: &Name,
        arguments: &[Expr],
        arg_types: &[Type],
        span: Span,
    ) -> Option<Type> {
        if let (Type::List(elem), "is_empty" | "head" | "tail" | "push") =
            (recv_ty, method.text.as_str())
        {
            let elem = elem.as_ref().clone();
            self.list_elem_types
                .insert((span.start, span.end), elem.clone());
            let (expected_args, result_ty): (Vec<Type>, Type) = match method.text.as_str() {
                "is_empty" => (vec![], Type::Bool),
                "head" => (vec![], elem),
                "tail" => (vec![], Type::List(Box::new(elem))),
                "push" => (vec![elem.clone()], Type::List(Box::new(elem))),
                _ => unreachable!(),
            };
            if arg_types.len() != expected_args.len() {
                self.error(
                    "T013",
                    format!(
                        "method '{}' expects {} argument(s), found {}",
                        method.text,
                        expected_args.len(),
                        arg_types.len()
                    ),
                    span,
                );
            } else {
                for ((actual, expected), arg) in arg_types.iter().zip(&expected_args).zip(arguments)
                {
                    self.require(actual, expected, arg.span);
                }
            }
            return Some(result_ty);
        }
        if let (Type::EmptyList, "is_empty" | "push") = (recv_ty, method.text.as_str()) {
            let result = match method.text.as_str() {
                "is_empty" => {
                    if !arg_types.is_empty() {
                        self.error(
                            "T013",
                            format!(
                                "method 'is_empty' expects 0 argument(s), found {}",
                                arg_types.len()
                            ),
                            span,
                        );
                    }
                    Type::Bool
                }
                "push" => {
                    if arg_types.len() != 1 {
                        self.error(
                            "T013",
                            format!(
                                "method 'push' expects 1 argument(s), found {}",
                                arg_types.len()
                            ),
                            span,
                        );
                        Type::Unknown
                    } else {
                        let elem = arg_types[0].clone();
                        if matches!(elem, Type::RequestId | Type::Never) {
                            self.error(
                                "T002",
                                format!("type '{elem}' cannot be stored in a list"),
                                arguments[0].span,
                            );
                            Type::Unknown
                        } else {
                            self.list_elem_types
                                .insert((span.start, span.end), elem.clone());
                            Type::List(Box::new(elem))
                        }
                    }
                }
                _ => unreachable!(),
            };
            return Some(result);
        }
        None
    }

    pub(super) fn check_list_cons_pattern(
        &mut self,
        scrutinee_ty: &Type,
        pat_span: Span,
    ) -> (Type, Type) {
        match scrutinee_ty {
            Type::List(elem) => {
                self.list_elem_types
                    .insert((pat_span.start, pat_span.end), elem.as_ref().clone());
                (elem.as_ref().clone(), scrutinee_ty.clone())
            }
            Type::EmptyList | Type::Unknown => (Type::Unknown, scrutinee_ty.clone()),
            _ => {
                self.error(
                    "T005",
                    format!("expected list '[T]', found {scrutinee_ty}"),
                    pat_span,
                );
                (Type::Unknown, Type::Unknown)
            }
        }
    }
}
