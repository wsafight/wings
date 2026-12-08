use wings_source::SourceId;
use wings_syntax::ast::Program;

use super::{Checker, TypeDeclKind};

#[derive(Clone, Debug, Default)]
pub(crate) struct ProgramSources {
    pub structs: Vec<SourceId>,
    pub enums: Vec<SourceId>,
    pub functions: Vec<SourceId>,
    pub actors: Vec<SourceId>,
    pub actor_functions: Vec<Vec<SourceId>>,
}

impl ProgramSources {
    pub fn local(program: &Program, source: SourceId) -> Self {
        Self {
            structs: vec![source; program.structs.len()],
            enums: vec![source; program.enums.len()],
            functions: vec![source; program.functions.len()],
            actors: vec![source; program.actors.len()],
            actor_functions: program
                .actors
                .iter()
                .map(|actor| vec![source; actor.functions.len()])
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SourceContext {
    pub program: ProgramSources,
    pub fallback: SourceId,
}

impl Checker {
    pub(super) fn set_actor_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.actors.get(index).copied());
    }

    pub(super) fn set_top_type_source(&mut self, kind: TypeDeclKind) {
        self.current_source = self.source_map.as_ref().and_then(|sources| match kind {
            TypeDeclKind::Struct(index) => sources.structs.get(index).copied(),
            TypeDeclKind::Enum(index) => sources.enums.get(index).copied(),
        });
    }

    pub(super) fn set_function_source(&mut self, actor: Option<usize>, index: usize) {
        self.current_source = self.source_map.as_ref().and_then(|sources| {
            if let Some(actor) = actor {
                sources
                    .actor_functions
                    .get(actor)
                    .and_then(|functions| functions.get(index).copied())
            } else {
                sources.functions.get(index).copied()
            }
        });
    }
}
