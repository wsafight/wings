use super::*;

pub const BUILTIN_TYPES: &[(&str, Type)] = &[
    ("int", Type::Int),
    ("bool", Type::Bool),
    ("str", Type::String),
    ("bytes", Type::Bytes),
    ("pid", Type::Pid),
    ("req", Type::RequestId),
    ("ExitReason", Type::ExitReason),
];

pub(super) fn builtin_type(name: &str) -> Option<Type> {
    if name == "Reply" {
        return Some(Type::Reply(Box::new(Type::Unknown)));
    }
    BUILTIN_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == name)
        .map(|(_, ty)| ty.clone())
}

pub(crate) fn check_static_function_depths(edges: &[Vec<usize>]) -> Vec<usize> {
    let weights = vec![1usize; edges.len()];
    wings_analysis::calls::acyclic_chain_costs(edges, &weights)
}

pub(crate) fn is_builtin_callable(name: &str) -> bool {
    matches!(name, "gc" | "fail" | "send_after" | "hostcall")
}

impl Checker {
    pub(super) fn set_type_context(&mut self, local: bool) {
        self.enforce_type_names = local && self.visibility.is_some();
    }

    pub(super) fn type_name_visible(&self, name: &str) -> bool {
        !self.enforce_type_names
            || !self
                .visibility
                .as_ref()
                .is_some_and(|visibility| visibility.layout_only_names.contains(name))
    }

    pub(super) fn error(&mut self, code: &'static str, message: impl Into<String>, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            let mut diagnostic = Diagnostic::error(code, message, span);
            diagnostic.source = self.current_source;
            self.diagnostics.push(diagnostic);
        }
    }

    pub(super) fn register_struct_decl(
        &mut self,
        decl: &wings_syntax::ast::StructDecl,
        scope_span: Span,
    ) {
        if !decl.name.text.is_empty() && !is_pascal_case(&decl.name.text) {
            self.error("T020", "struct names must use PascalCase", decl.name.span);
        }
        if self.structs.contains_key(&decl.name.text)
            || self.enums.contains_key(&decl.name.text)
            || self.actor_symbols.contains_key(&decl.name.text)
            || builtin_type(&decl.name.text).is_some()
        {
            self.error(
                "T004",
                format!("duplicate or reserved struct name '{}'", decl.name.text),
                decl.name.span,
            );
            return;
        }
        if decl.fields.len() > 8 {
            self.error("T019", "struct field count exceeds 8", decl.span);
        }
        let mut field_names = HashSet::new();
        let mut fields = Vec::new();
        for field in &decl.fields {
            if !field.name.text.is_empty() && !is_snake_case(&field.name.text) {
                self.error(
                    "T020",
                    "struct field names must use snake_case",
                    field.name.span,
                );
            }
            if !field_names.insert(field.name.text.clone()) {
                self.error("T004", "duplicate struct field", field.name.span);
            }
            let ty = self.resolve_type(&field.ty);
            if ty == Type::RequestId {
                self.error(
                    "T019",
                    "request capabilities (req) cannot be stored in struct fields",
                    field.ty.span,
                );
            }
            fields.push((field.name.text.clone(), ty));
        }
        let sym = self.symbols.len();
        self.symbols.push(Symbol {
            name: decl.name.text.clone(),
            kind: SymbolKind::Struct,
            ty: Type::Struct(decl.name.text.clone()),
            span: decl.name.span,
            scope: scope_span,
        });
        self.structs.insert(decl.name.text.clone(), (sym, fields));
    }

    pub(super) fn check_cross_actor_struct(&mut self, target_actor: &str, ty: &Type, span: Span) {
        if target_actor == self.current_actor {
            return;
        }
        if let Type::Optional(inner) | Type::Reply(inner) | Type::List(inner) = ty {
            self.check_cross_actor_struct(target_actor, inner, span);
            return;
        }
        if let Type::Struct(struct_name) = ty {
            let caller_fields = self.structs.get(struct_name).map(|(_, f)| f);
            let target_fields = self
                .actor_structs
                .get(target_actor)
                .and_then(|s| s.get(struct_name))
                .map(|(_, f)| f);
            match (caller_fields, target_fields) {
                (Some(cf), Some(tf)) if cf == tf => {
                    let fields_clone = cf.clone();
                    for (_, field_ty) in &fields_clone {
                        self.check_cross_actor_struct(target_actor, field_ty, span);
                    }
                }
                _ => {
                    self.error(
                        "T019",
                        format!(
                            "cross-actor message struct '{struct_name}' must be declared as a shared top-level struct"
                        ),
                        span,
                    );
                }
            }
        } else if let Type::Enum(enum_name) = ty {
            let caller_variants = self.enums.get(enum_name).map(|e| &e.variants);
            let target_variants = self
                .actor_enums
                .get(target_actor)
                .and_then(|e| e.get(enum_name))
                .map(|e| &e.variants);
            match (caller_variants, target_variants) {
                (Some(cv), Some(tv)) if cv == tv => {
                    let variants_clone = cv.clone();
                    for v in &variants_clone {
                        match &v.fields {
                            EnumVariantFieldsSchema::Unit => {}
                            EnumVariantFieldsSchema::Tuple(ts) => {
                                for t in ts {
                                    self.check_cross_actor_struct(target_actor, t, span);
                                }
                            }
                            EnumVariantFieldsSchema::Named(fs) => {
                                for (_, t) in fs {
                                    self.check_cross_actor_struct(target_actor, t, span);
                                }
                            }
                        }
                    }
                }
                _ => {
                    self.error(
                        "T019",
                        format!(
                            "cross-actor message enum '{enum_name}' must be declared as a shared top-level enum"
                        ),
                        span,
                    );
                }
            }
        }
    }

    pub(super) fn expandable_struct(&self, root: &str) -> bool {
        self.message_nodes(&Type::Struct(root.to_owned()))
            .is_some_and(|nodes| nodes <= 64)
    }

    pub(super) fn expandable_enum(&self, root: &str) -> bool {
        self.message_nodes(&Type::Enum(root.to_owned()))
            .is_some_and(|nodes| nodes <= 64)
    }

    pub(super) fn message_nodes(&self, ty: &Type) -> Option<usize> {
        // Saturate at 65 nodes once the budget is exceeded instead of reporting
        // the type as unresolvable: `None` is reserved for struct/enum types
        // missing from the schema map, so oversized expansions still surface at
        // the call site as T016 rather than being silently skipped.
        pub(super) fn visit(
            structs: &StructMap,
            enums: &EnumMap,
            ty: &Type,
            nodes: &mut usize,
        ) -> bool {
            if *nodes > 64 {
                return true;
            }
            *nodes += 1;
            match ty {
                Type::Struct(name) => {
                    let Some((_, fields)) = structs.get(name) else {
                        return false;
                    };
                    for (_, field_ty) in fields {
                        if !visit(structs, enums, field_ty, nodes) {
                            return false;
                        }
                    }
                }
                Type::Enum(name) => {
                    let Some(entry) = enums.get(name) else {
                        return false;
                    };
                    // 1 tag node + merged payload slots (same layout as lowering)
                    *nodes += 1;
                    let mut merged: Vec<(Type, usize)> = Vec::new();
                    for variant in &entry.variants {
                        let mut counts: Vec<(Type, usize)> = Vec::new();
                        let field_iter: Vec<&Type> = match &variant.fields {
                            EnumVariantFieldsSchema::Unit => Vec::new(),
                            EnumVariantFieldsSchema::Tuple(ts) => ts.iter().collect(),
                            EnumVariantFieldsSchema::Named(fs) => {
                                fs.iter().map(|(_, t)| t).collect()
                            }
                        };
                        for field_ty in field_iter {
                            if let Some((_, c)) = counts.iter_mut().find(|(t, _)| t == field_ty) {
                                *c += 1;
                            } else {
                                counts.push((field_ty.clone(), 1));
                            }
                        }
                        for (t, c) in counts {
                            if let Some((_, mc)) = merged.iter_mut().find(|(mt, _)| *mt == t) {
                                *mc = (*mc).max(c);
                            } else {
                                merged.push((t, c));
                            }
                        }
                    }
                    for (slot_ty, count) in merged {
                        for _ in 0..count {
                            if !visit(structs, enums, &slot_ty, nodes) {
                                return false;
                            }
                        }
                    }
                }
                Type::ExitReason => {
                    *nodes += 2;
                }
                Type::Reply(inner) => {
                    *nodes += 4;
                    if !visit(structs, enums, inner, nodes) {
                        return false;
                    }
                }
                Type::Optional(inner)
                    if !matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_)) =>
                {
                    // 2-field tagged record: (present: bool, value: T)
                    *nodes += 1;
                    if !visit(structs, enums, inner, nodes) {
                        return false;
                    }
                }
                _ => {}
            }
            true
        }
        let mut nodes = 0;
        visit(&self.structs, &self.enums, ty, &mut nodes).then_some(nodes)
    }

    pub(super) fn contains_non_int_list(&self, ty: &Type) -> bool {
        fn visit(structs: &StructMap, enums: &EnumMap, ty: &Type, depth: usize) -> bool {
            if depth > 64 {
                return false;
            }
            match ty {
                Type::List(inner) => !matches!(inner.as_ref(), Type::Int | Type::Unknown),
                Type::Optional(inner) | Type::Reply(inner) => {
                    visit(structs, enums, inner, depth + 1)
                }
                Type::Struct(name) => structs.get(name).is_some_and(|(_, fields)| {
                    fields
                        .iter()
                        .any(|(_, field_ty)| visit(structs, enums, field_ty, depth + 1))
                }),
                Type::Enum(name) => enums.get(name).is_some_and(|entry| {
                    entry.variants.iter().any(|v| match &v.fields {
                        EnumVariantFieldsSchema::Unit => false,
                        EnumVariantFieldsSchema::Tuple(ts) => {
                            ts.iter().any(|t| visit(structs, enums, t, depth + 1))
                        }
                        EnumVariantFieldsSchema::Named(fs) => {
                            fs.iter().any(|(_, t)| visit(structs, enums, t, depth + 1))
                        }
                    })
                }),
                _ => false,
            }
        }
        visit(&self.structs, &self.enums, ty, 0)
    }

    pub(super) fn resolve_type(&mut self, ty_expr: &TypeExpr) -> Type {
        self.resolve_type_at(ty_expr, 0)
    }

    fn resolve_type_at(&mut self, ty_expr: &TypeExpr, depth: usize) -> Type {
        if depth >= 128 {
            self.error(
                "T002",
                "type nesting exceeds the 128-level semantic limit",
                ty_expr.span,
            );
            return Type::Unknown;
        }
        match &ty_expr.kind {
            TypeKind::Unit => Type::Unit,
            TypeKind::List(inner) => {
                let elem = self.resolve_type_at(inner, depth + 1);
                if matches!(elem, Type::RequestId | Type::Never) {
                    self.error(
                        "T002",
                        format!("type '{elem}' cannot be stored in a list"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::List(Box::new(elem))
                }
            }
            TypeKind::ActorPid(actor_name) => {
                if actor_name.text.is_empty() {
                    Type::Unknown
                } else if let Some(&sym) = self
                    .actor_symbols
                    .get(&actor_name.text)
                    .filter(|_| self.type_name_visible(&actor_name.text))
                {
                    self.references.push(Reference {
                        span: actor_name.span,
                        symbol: sym,
                    });
                    Type::ActorPid(actor_name.text.clone())
                } else {
                    self.error(
                        "T002",
                        format!(
                            "unknown actor '{}' in pid<{}>",
                            actor_name.text, actor_name.text
                        ),
                        actor_name.span,
                    );
                    Type::Unknown
                }
            }
            TypeKind::Named(name) => {
                if name.text.is_empty() {
                    Type::Unknown
                } else if let Some(ty) = builtin_type(&name.text) {
                    ty
                } else if let Some(&(sym, _)) = self
                    .structs
                    .get(&name.text)
                    .filter(|_| self.type_name_visible(&name.text))
                {
                    self.references.push(Reference {
                        span: name.span,
                        symbol: sym,
                    });
                    Type::Struct(name.text.clone())
                } else if let Some(entry) = self
                    .enums
                    .get(&name.text)
                    .filter(|_| self.type_name_visible(&name.text))
                {
                    self.references.push(Reference {
                        span: name.span,
                        symbol: entry.symbol,
                    });
                    Type::Enum(name.text.clone())
                } else {
                    self.error(
                        "T002",
                        format!(
                            "unknown type '{}'; built-in types are int, bool, (), str, bytes, [int], pid and req",
                            name.text
                        ),
                        name.span,
                    );
                    Type::Unknown
                }
            }
            TypeKind::Reply(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                if matches!(inner, Type::RequestId | Type::Never) {
                    self.error(
                        "T002",
                        format!("type '{inner}' cannot be inside Reply<T>"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::Reply(Box::new(inner))
                }
            }
            TypeKind::Optional(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                match inner {
                    Type::Optional(_) => {
                        self.error(
                            "T002",
                            "nested optional types 'T??' are not supported",
                            ty_expr.span,
                        );
                        Type::Unknown
                    }
                    Type::Unit | Type::RequestId | Type::Never => {
                        self.error(
                            "T002",
                            format!("type '{inner}' cannot be optional"),
                            ty_expr.span,
                        );
                        Type::Unknown
                    }
                    Type::Unknown => Type::Unknown,
                    other => Type::Optional(Box::new(other)),
                }
            }
            TypeKind::Error => Type::Unknown,
        }
    }

    pub(super) fn bind(
        &mut self,
        name: &Name,
        kind: SymbolKind,
        ty: Type,
        scope_span: Span,
        scope: &mut HashMap<String, usize>,
    ) {
        if name.text.is_empty() || name.text == "_" {
            return;
        }
        if scope.contains_key(&name.text) {
            self.error("T004", format!("duplicate name '{}'", name.text), name.span);
            return;
        }
        scope.insert(name.text.clone(), self.symbols.len());
        self.symbols.push(Symbol {
            name: name.text.clone(),
            kind,
            ty,
            span: name.span,
            scope: scope_span,
        });
    }

    pub(super) fn resolve(&mut self, name: &Name, scope: &HashMap<String, usize>) -> Option<usize> {
        if let Some(&symbol) = scope.get(&name.text) {
            self.references.push(Reference {
                span: name.span,
                symbol,
            });
            Some(symbol)
        } else {
            self.error("T006", format!("unknown name '{}'", name.text), name.span);
            None
        }
    }

    pub(super) fn types_compatible(&self, actual: &Type, expected: &Type) -> bool {
        if matches!(actual, Type::Unknown | Type::Never) || matches!(expected, Type::Unknown) {
            return true;
        }
        if actual == expected {
            return true;
        }
        match (actual, expected) {
            (Type::ActorPid(_), Type::Pid) => true,
            (Type::Null, Type::Optional(_)) => true,
            (Type::EmptyList, Type::List(_)) => true,
            (Type::List(a), Type::List(b)) => self.types_compatible(a, b),
            (Type::Optional(a), Type::Optional(b)) => self.types_compatible(a, b),
            (Type::Reply(a), Type::Reply(b)) => self.types_compatible(a, b),
            (a, Type::Optional(inner)) => self.types_compatible(a, inner),
            _ => false,
        }
    }

    pub(super) fn require(&mut self, actual: &Type, expected: &Type, span: Span) {
        // A `Reply` constructor without an `Ok` payload cannot infer its
        // inner type on its own. When the value is checked against a concrete
        // `Reply<T>` annotation or parameter, record the resolution keyed by
        // the value expression span so lowering can build the matching
        // `$Reply$` record schema instead of the unknown fallback. The whole
        // expression resolution is recorded as well: when the value is itself
        // a branch join of unconstrained constructors, lowering coerces every
        // arm into this annotated layout.
        if let (Type::Reply(inner), Type::Reply(inner2)) = (actual, expected) {
            if matches!(inner.as_ref(), Type::Unknown) && !matches!(inner2.as_ref(), Type::Unknown)
            {
                self.reply_inner_types
                    .insert((span.start, span.end), inner2.as_ref().clone());
                self.reply_expr_types
                    .insert((span.start, span.end), expected.clone());
            }
        }
        if !self.types_compatible(actual, expected) {
            self.error("T005", format!("expected {expected}, found {actual}"), span);
        }
    }

    pub(super) fn join_branch_types(&mut self, first: &Type, second: &Type, span: Span) -> Type {
        if matches!(first, Type::Unknown | Type::Never) {
            return second.clone();
        }
        if matches!(second, Type::Unknown | Type::Never) {
            return first.clone();
        }
        if first == second {
            return first.clone();
        }
        match (first, second) {
            (Type::Null, Type::Optional(_)) => second.clone(),
            (Type::Optional(_), Type::Null) => first.clone(),
            (Type::EmptyList, Type::List(_)) => second.clone(),
            (Type::List(_), Type::EmptyList) => first.clone(),
            (Type::List(a), Type::List(b)) => {
                Type::List(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Null, other) if !matches!(other, Type::Unit | Type::RequestId | Type::Null) => {
                Type::Optional(Box::new(other.clone()))
            }
            (other, Type::Null) if !matches!(other, Type::Unit | Type::RequestId | Type::Null) => {
                Type::Optional(Box::new(other.clone()))
            }
            (Type::Optional(a), Type::Optional(b)) => {
                Type::Optional(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Reply(a), Type::Reply(b)) => {
                Type::Reply(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Optional(a), b) if self.types_compatible(b, a) => first.clone(),
            (a, Type::Optional(b)) if self.types_compatible(a, b) => second.clone(),
            (Type::Pid, Type::ActorPid(_)) | (Type::ActorPid(_), Type::Pid) => Type::Pid,
            _ => {
                self.require(second, first, span);
                first.clone()
            }
        }
    }
}
