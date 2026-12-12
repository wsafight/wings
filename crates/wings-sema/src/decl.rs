use super::types::builtin_type;
use super::*;

impl Checker {
    pub(super) fn register_top_level_types(
        &mut self,
        program: &wings_syntax::ast::Program,
        file_span: Span,
    ) -> Vec<TypeDeclKind> {
        self.structs.clear();
        self.enums.clear();
        if program.structs.len() + program.enums.len() > 32 {
            let msg = if program.enums.is_empty() {
                "top-level struct count exceeds 32"
            } else {
                "top-level struct/enum schema count exceeds 32"
            };
            self.error("T019", msg, file_span);
        }
        let mut top_order: Vec<(usize, TypeDeclKind)> = Vec::new();
        for (idx, decl) in program.structs.iter().enumerate() {
            top_order.push((decl.span.start, TypeDeclKind::Struct(idx)));
        }
        for (idx, decl) in program.enums.iter().enumerate() {
            top_order.push((decl.span.start, TypeDeclKind::Enum(idx)));
        }
        top_order.sort_by_key(|(start, _)| *start);
        for (_, kind) in &top_order {
            self.set_top_type_source(*kind);
            match *kind {
                TypeDeclKind::Struct(idx) => {
                    let local = self
                        .visibility
                        .as_ref()
                        .is_some_and(|visibility| idx < visibility.local_struct_count);
                    self.set_type_context(local);
                    self.register_struct_decl(&program.structs[idx], file_span);
                }
                TypeDeclKind::Enum(idx) => {
                    let local = self
                        .visibility
                        .as_ref()
                        .is_some_and(|visibility| idx < visibility.local_enum_count);
                    self.set_type_context(local);
                    self.register_enum_decl(&program.enums[idx], file_span);
                }
            }
        }
        top_order.into_iter().map(|(_, kind)| kind).collect()
    }

    pub(super) fn register_actor_types(
        &mut self,
        program: &wings_syntax::ast::Program,
        actor: &wings_syntax::ast::Actor,
        global_structs: &StructMap,
        global_enums: &EnumMap,
    ) -> Vec<TypeDeclKind> {
        self.structs = global_structs.clone();
        self.enums = global_enums.clone();

        let synthetic_state_schemas = usize::from(actor.states.len() >= 2);
        if actor.states.len() > 8 {
            self.error(
                "T001",
                "an actor can declare at most 8 state bindings; group extra fields in a struct",
                actor.name.span,
            );
        }
        if global_structs.len()
            + global_enums.len()
            + actor.structs.len()
            + actor.enums.len()
            + synthetic_state_schemas
            > 32
        {
            self.error(
                "T019",
                "actor struct/enum schema count exceeds 32",
                actor.name.span,
            );
        }
        let mut local_order: Vec<(usize, TypeDeclKind)> = Vec::new();
        for (idx, decl) in actor.structs.iter().enumerate() {
            local_order.push((
                decl.span.start,
                TypeDeclKind::Struct(program.structs.len() + idx),
            ));
        }
        for (idx, decl) in actor.enums.iter().enumerate() {
            local_order.push((
                decl.span.start,
                TypeDeclKind::Enum(program.enums.len() + idx),
            ));
        }
        local_order.sort_by_key(|(start, _)| *start);
        for (_, kind) in &local_order {
            match *kind {
                TypeDeclKind::Struct(idx) => {
                    let local_idx = idx - program.structs.len();
                    self.register_struct_decl(&actor.structs[local_idx], actor.span);
                }
                TypeDeclKind::Enum(idx) => {
                    let local_idx = idx - program.enums.len();
                    self.register_enum_decl(&actor.enums[local_idx], actor.span);
                }
            }
        }
        if !actor.name.text.is_empty() && !self.actor_structs.contains_key(&actor.name.text) {
            self.actor_structs
                .insert(actor.name.text.clone(), self.structs.clone());
            self.actor_enums
                .insert(actor.name.text.clone(), self.enums.clone());
        }
        local_order.into_iter().map(|(_, kind)| kind).collect()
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

    pub(super) fn check_function_group(
        &mut self,
        functions: &[wings_syntax::ast::Function],
        local_count: usize,
        scope_span: Span,
        base_fn_idx: usize,
        base_edges: &[Vec<usize>],
        source_actor: Option<usize>,
    ) -> (Vec<FunctionSignature>, Vec<Vec<usize>>) {
        let mut fn_entries = Vec::new();
        for (idx, function) in functions.iter().enumerate() {
            self.set_function_source(source_actor, idx);
            self.set_type_context(idx < local_count);
            let diag_checkpoint = self.diagnostics.len();
            if !function.name.text.is_empty() && !is_snake_case(&function.name.text) {
                self.error(
                    "T020",
                    "function names must use snake_case",
                    function.name.span,
                );
            }
            let parameters: Vec<_> = function
                .parameters
                .iter()
                .map(|parameter| {
                    if !parameter.name.text.is_empty() && !is_snake_case(&parameter.name.text) {
                        self.error(
                            "T020",
                            "parameter names must use snake_case",
                            parameter.name.span,
                        );
                    }
                    (
                        parameter.name.text.clone(),
                        self.resolve_type(&parameter.ty),
                    )
                })
                .collect();
            let result = function
                .result
                .as_ref()
                .map_or(Type::Unit, |ty| self.resolve_type(ty));
            if crate::types::is_builtin_callable(&function.name.text)
                || self.functions.contains_key(&function.name.text)
                || self.structs.contains_key(&function.name.text)
                || self.enums.contains_key(&function.name.text)
                || self.actor_symbols.contains_key(&function.name.text)
            {
                if idx < local_count {
                    self.error(
                        "T004",
                        format!(
                            "duplicate or reserved function name '{}'",
                            function.name.text
                        ),
                        function.name.span,
                    );
                } else {
                    self.diagnostics.truncate(diag_checkpoint);
                }
                continue;
            }
            let fn_idx = base_fn_idx + fn_entries.len();
            let symbol = self.symbols.len();
            self.symbols.push(Symbol {
                name: function.name.text.clone(),
                kind: SymbolKind::Function,
                ty: Type::Function {
                    parameters: parameters.clone(),
                    result: Box::new(result.clone()),
                },
                span: function.name.span,
                scope: scope_span,
            });
            self.functions
                .insert(function.name.text.clone(), (symbol, fn_idx));
            if idx >= local_count {
                self.diagnostics.truncate(diag_checkpoint);
            }
            fn_entries.push((idx < local_count, idx, function, parameters, result));
        }

        let signatures = fn_entries
            .iter()
            .map(|(_, _, _, parameters, result)| FunctionSignature {
                parameters: parameters.clone(),
                result: result.clone(),
            })
            .collect();

        let mut call_edges = Vec::with_capacity(base_edges.len() + fn_entries.len());
        call_edges.extend_from_slice(base_edges);
        call_edges.resize(base_edges.len() + fn_entries.len(), Vec::new());

        for (offset, (is_local, function_index, function, parameters, result)) in
            fn_entries.iter().enumerate()
        {
            if !*is_local {
                continue;
            }
            self.set_function_source(source_actor, *function_index);
            let mut scope = HashMap::new();
            for (parameter, (_, ty)) in function.parameters.iter().zip(parameters) {
                self.bind(
                    &parameter.name,
                    SymbolKind::Parameter,
                    ty.clone(),
                    function.body.span,
                    &mut scope,
                );
            }
            self.current_call_targets.clear();
            let actual = self.block(&function.body, &mut scope);
            self.require(
                &actual,
                result,
                function
                    .body
                    .tail
                    .as_ref()
                    .map_or(function.body.span, |tail| tail.span),
            );
            let mut targets = std::mem::take(&mut self.current_call_targets);
            targets.sort_unstable();
            targets.dedup();
            call_edges[base_fn_idx + offset] = targets;
        }

        let function_depths = crate::types::check_static_function_depths(&call_edges);
        for (offset, (is_local, function_index, function, _, _)) in fn_entries.iter().enumerate() {
            if !*is_local {
                continue;
            }
            self.set_function_source(source_actor, *function_index);
            if function_depths[base_fn_idx + offset] > 32 {
                self.error("T017", "function call chain exceeds 32", function.name.span);
            }
        }

        (signatures, call_edges)
    }
}
