use super::*;

pub const BUILTIN_TYPES: &[(&str, Type)] = &[
    ("int", Type::Int),
    ("bool", Type::Bool),
    ("str", Type::String),
    ("bytes", Type::Bytes),
    ("pid", Type::Pid),
    ("req", Type::RequestId),
];

fn builtin_type(name: &str) -> Option<Type> {
    BUILTIN_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == name)
        .map(|(_, ty)| ty.clone())
}

impl Checker {
    pub(super) fn error(&mut self, code: &'static str, message: impl Into<String>, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics
                .push(Diagnostic::error(code, message, span));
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

    pub(super) fn register_enum_decl(
        &mut self,
        decl: &wings_syntax::ast::EnumDecl,
        scope_span: Span,
    ) {
        if !decl.name.text.is_empty() && !is_pascal_case(&decl.name.text) {
            self.error("T020", "enum names must use PascalCase", decl.name.span);
        }
        if self.structs.contains_key(&decl.name.text)
            || self.enums.contains_key(&decl.name.text)
            || self.actor_symbols.contains_key(&decl.name.text)
            || builtin_type(&decl.name.text).is_some()
        {
            self.error(
                "T004",
                format!("duplicate or reserved enum name '{}'", decl.name.text),
                decl.name.span,
            );
            return;
        }
        if decl.variants.is_empty() {
            self.error("T019", "enum must declare at least one variant", decl.span);
        } else if decl.variants.len() > 16 {
            self.error("T019", "enum variant count exceeds 16", decl.span);
        }

        let enum_ty = Type::Enum(decl.name.text.clone());
        let sym = self.symbols.len();
        self.symbols.push(Symbol {
            name: decl.name.text.clone(),
            kind: SymbolKind::Enum,
            ty: enum_ty.clone(),
            span: decl.name.span,
            scope: scope_span,
        });

        let mut variant_names = HashSet::new();
        let mut variants = Vec::with_capacity(decl.variants.len());
        let mut variant_syms = HashMap::new();
        // Track maximum count per distinct payload field type across variants
        // so the merged tagged record layout stays within the 8-field limit
        // (1 tag field + up to 7 merged payload slots).
        let mut merged_type_counts: Vec<(Type, usize)> = Vec::new();

        for variant in &decl.variants {
            if !variant.name.text.is_empty() && !is_pascal_case(&variant.name.text) {
                self.error(
                    "T020",
                    "enum variant names must use PascalCase",
                    variant.name.span,
                );
            }
            if !variant_names.insert(variant.name.text.clone()) {
                self.error("T004", "duplicate enum variant", variant.name.span);
            }
            let mut variant_type_counts: Vec<(Type, usize)> = Vec::new();
            let fields_schema = match &variant.fields {
                wings_syntax::ast::EnumVariantFields::Unit => EnumVariantFieldsSchema::Unit,
                wings_syntax::ast::EnumVariantFields::Tuple(types) => {
                    if types.len() > 7 {
                        self.error("T019", "enum variant field count exceeds 7", variant.span);
                    }
                    let mut resolved = Vec::with_capacity(types.len());
                    for ty_expr in types {
                        let ty = self.resolve_type(ty_expr);
                        if ty == Type::RequestId {
                            self.error(
                                "T019",
                                "request capabilities (req) cannot be stored in enum variants",
                                ty_expr.span,
                            );
                        }
                        if let Some((_, c)) = variant_type_counts.iter_mut().find(|(t, _)| *t == ty)
                        {
                            *c += 1;
                        } else {
                            variant_type_counts.push((ty.clone(), 1));
                        }
                        resolved.push(ty);
                    }
                    EnumVariantFieldsSchema::Tuple(resolved)
                }
                wings_syntax::ast::EnumVariantFields::Named(params) => {
                    if params.len() > 7 {
                        self.error("T019", "enum variant field count exceeds 7", variant.span);
                    }
                    let mut field_names = HashSet::new();
                    let mut resolved = Vec::with_capacity(params.len());
                    for field in params {
                        if !field.name.text.is_empty() && !is_snake_case(&field.name.text) {
                            self.error(
                                "T020",
                                "enum variant field names must use snake_case",
                                field.name.span,
                            );
                        }
                        if !field_names.insert(field.name.text.clone()) {
                            self.error("T004", "duplicate enum variant field", field.name.span);
                        }
                        let ty = self.resolve_type(&field.ty);
                        if ty == Type::RequestId {
                            self.error(
                                "T019",
                                "request capabilities (req) cannot be stored in enum variants",
                                field.ty.span,
                            );
                        }
                        if let Some((_, c)) = variant_type_counts.iter_mut().find(|(t, _)| *t == ty)
                        {
                            *c += 1;
                        } else {
                            variant_type_counts.push((ty.clone(), 1));
                        }
                        resolved.push((field.name.text.clone(), ty));
                    }
                    EnumVariantFieldsSchema::Named(resolved)
                }
            };

            for (ty, count) in variant_type_counts {
                if let Some((_, max_c)) = merged_type_counts.iter_mut().find(|(t, _)| *t == ty) {
                    *max_c = (*max_c).max(count);
                } else {
                    merged_type_counts.push((ty, count));
                }
            }

            let vsym = self.symbols.len();
            self.symbols.push(Symbol {
                name: format!("{}::{}", decl.name.text, variant.name.text),
                kind: SymbolKind::EnumVariant,
                ty: enum_ty.clone(),
                span: variant.name.span,
                scope: scope_span,
            });
            variant_syms.insert(variant.name.text.clone(), vsym);
            variants.push(EnumVariantSchema {
                name: variant.name.text.clone(),
                fields: fields_schema,
            });
        }

        let total_payload_slots: usize = merged_type_counts.iter().map(|(_, c)| *c).sum();
        if total_payload_slots > 7 {
            self.error(
                "T019",
                "enum merged payload slots exceed 7 (8 fields total including discriminant tag)",
                decl.span,
            );
        }

        self.enums.insert(
            decl.name.text.clone(),
            EnumEntry {
                symbol: sym,
                variant_symbols: variant_syms,
                variants,
            },
        );
    }

    pub(super) fn check_cross_actor_struct(&mut self, target_actor: &str, ty: &Type, span: Span) {
        if target_actor == self.current_actor {
            return;
        }
        if let Type::Optional(inner) = ty {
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
                Type::Optional(inner) => {
                    if !matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_)) {
                        // 2-field tagged record: (present: bool, value: T)
                        *nodes += 1;
                        if !visit(structs, enums, inner, nodes) {
                            return false;
                        }
                    }
                }
                _ => {}
            }
            true
        }
        let mut nodes = 0;
        visit(&self.structs, &self.enums, ty, &mut nodes).then_some(nodes)
    }

    pub(super) fn resolve_type(&mut self, ty_expr: &TypeExpr) -> Type {
        match &ty_expr.kind {
            TypeKind::Unit => Type::Unit,
            TypeKind::List(inner) => {
                let elem = self.resolve_type(inner);
                if !matches!(elem, Type::Int | Type::Unknown) {
                    self.error("T002", "only [int] lists are supported", ty_expr.span);
                }
                Type::IntList
            }
            TypeKind::ActorPid(actor_name) => {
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
                } else if let Some(&(sym, _)) = self.structs.get(&name.text) {
                    self.references.push(Reference {
                        span: name.span,
                        symbol: sym,
                    });
                    Type::Struct(name.text.clone())
                } else if let Some(entry) = self.enums.get(&name.text) {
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
            TypeKind::Optional(inner_expr) => {
                let inner = self.resolve_type(inner_expr);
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
            (Type::Optional(a), Type::Optional(b)) => self.types_compatible(a, b),
            (a, Type::Optional(inner)) => self.types_compatible(a, inner),
            _ => false,
        }
    }

    pub(super) fn require(&mut self, actual: &Type, expected: &Type, span: Span) {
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
            (Type::Null, other) if !matches!(other, Type::Unit | Type::RequestId | Type::Null) => {
                Type::Optional(Box::new(other.clone()))
            }
            (other, Type::Null) if !matches!(other, Type::Unit | Type::RequestId | Type::Null) => {
                Type::Optional(Box::new(other.clone()))
            }
            (Type::Optional(a), Type::Optional(b)) => {
                Type::Optional(Box::new(self.join_branch_types(a, b, span)))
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
