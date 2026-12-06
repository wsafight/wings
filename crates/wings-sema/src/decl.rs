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
            match *kind {
                TypeDeclKind::Struct(idx) => {
                    self.register_struct_decl(&program.structs[idx], file_span);
                }
                TypeDeclKind::Enum(idx) => {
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
}
