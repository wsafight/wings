use std::collections::{HashMap, HashSet};

use wings_source::{Diagnostic, MAX_DIAGNOSTICS, SourceId, Span};
use wings_syntax::ast::{
    AssignTarget, BinaryOperator, Block, EnumPatternArgs, Expr, ExprKind, InterpolatedPart,
    MatchArm, MatchPattern, Name, Statement, TypeExpr, TypeKind,
};
use wings_syntax::parse;

mod builtin_enums;
mod decl;
mod exhaustiveness;
mod expr;
mod expr_effects;
mod expr_enum;
mod expr_list;
pub mod module;
mod module_support;
mod source_map;
mod stmt;
mod types;

pub use module::{ModuleAnalysis, ModuleDiagnostic, analyze_file, analyze_file_with};
pub use types::BUILTIN_TYPES;

mod model;

use source_map::{ProgramSources, SourceContext};

pub use model::{
    ActorTables, Analysis, EnumSchema, EnumVariantFieldsSchema, EnumVariantSchema,
    FunctionSignature, HandlerSignature, Reference, StructSchema, Symbol, SymbolKind, Type,
    TypeDeclKind,
};
pub fn is_pascal_case(text: &str) -> bool {
    text.as_bytes().first().is_some_and(u8::is_ascii_uppercase) && !text.contains('_')
}

pub fn is_snake_case(text: &str) -> bool {
    !text.chars().any(|ch| ch.is_ascii_uppercase())
}

type HandlerTriple = (Vec<(String, Type, Span)>, Option<Type>);

pub(crate) struct ModuleVisibility {
    local_struct_count: usize,
    local_enum_count: usize,
    layout_only_names: HashSet<String>,
}

pub fn analyze(text: &str) -> Analysis {
    let parsed = parse(text);
    let actor_count = parsed.program.actors.len();
    let fn_count = parsed.program.functions.len();
    analyze_parsed(parsed, text.len(), actor_count, fn_count)
}

pub(crate) fn analyze_parsed(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_function_count: usize,
) -> Analysis {
    analyze_parsed_with_context(
        parsed,
        file_len,
        local_actor_count,
        local_function_count,
        None,
        None,
    )
}

pub(crate) fn analyze_module_parsed(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_function_count: usize,
    visibility: ModuleVisibility,
    sources: ProgramSources,
    fallback: SourceId,
) -> Analysis {
    analyze_parsed_with_context(
        parsed,
        file_len,
        local_actor_count,
        local_function_count,
        Some(visibility),
        Some(SourceContext {
            program: sources,
            fallback,
        }),
    )
}

pub(crate) fn analyze_merged_parsed(
    parsed: wings_syntax::Parse,
    sources: ProgramSources,
    fallback: SourceId,
) -> Analysis {
    let actor_count = parsed.program.actors.len();
    let function_count = parsed.program.functions.len();
    analyze_parsed_with_context(
        parsed,
        0,
        actor_count,
        function_count,
        None,
        Some(SourceContext {
            program: sources,
            fallback,
        }),
    )
}

fn analyze_parsed_with_context(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_function_count: usize,
    visibility: Option<ModuleVisibility>,
    source_context: Option<SourceContext>,
) -> Analysis {
    let file_span = Span::new(0, file_len);
    let current_source = source_context.as_ref().map(|context| context.fallback);
    let source_map = source_context.map(|context| context.program);
    let mut checker = Checker {
        diagnostics: parsed.diagnostics.clone(),
        symbols: Vec::new(),
        references: Vec::new(),
        actor_symbols: HashMap::new(),
        actor_handlers: HashMap::new(),
        actor_structs: HashMap::new(),
        actor_enums: HashMap::new(),
        target_actors: HashMap::new(),
        optional_expr_types: HashMap::new(),
        list_elem_types: HashMap::new(),
        reply_inner_types: HashMap::new(),
        reply_expr_types: HashMap::new(),
        monitor_handlers: HashSet::new(),
        current_actor: String::new(),
        functions: HashMap::new(),
        current_call_targets: Vec::new(),
        handlers: HashMap::new(),
        effects_allowed: false,
        in_state_initializer: false,
        structs: HashMap::new(),
        enums: HashMap::new(),
        shorthand_spans: HashSet::new(),
        expr_depth: 0,
        visibility,
        enforce_type_names: false,
        source_map,
        current_source,
    };
    let mut actor_names = HashMap::new();
    for (actor_index, actor) in parsed.program.actors.iter().enumerate() {
        checker.set_actor_source(actor_index);
        if !actor.name.text.is_empty() && !is_pascal_case(&actor.name.text) {
            checker.error("T020", "actor names must use PascalCase", actor.name.span);
        }
        let before = checker.symbols.len();
        checker.bind(
            &actor.name,
            SymbolKind::Actor,
            Type::ActorPid(actor.name.text.clone()),
            file_span,
            &mut actor_names,
        );
        if checker.symbols.len() != before {
            checker
                .actor_symbols
                .insert(actor.name.text.clone(), before);
        }
    }

    let top_order = checker.register_top_level_types(&parsed.program, file_span);
    let global_structs = checker.structs.clone();
    let global_enums = checker.enums.clone();

    checker.effects_allowed = false;
    let (top_functions, top_fn_edges) = checker.check_function_group(
        &parsed.program.functions,
        local_function_count,
        file_span,
        0,
        &[],
        None,
    );
    let top_fn_map = checker.functions.clone();

    // Pre-pass: resolve per-actor structs/enums and handler signatures across all actors
    type PrecomputedActor = (
        HashMap<String, usize>,
        Vec<HandlerTriple>,
        StructMap,
        EnumMap,
    );
    let mut precomputed_handlers: Vec<PrecomputedActor> =
        Vec::with_capacity(parsed.program.actors.len());
    let mut actor_tables: Vec<ActorTables> = Vec::with_capacity(parsed.program.actors.len());

    for (actor_index, actor) in parsed.program.actors.iter().enumerate() {
        checker.set_actor_source(actor_index);
        checker.set_type_context(actor_index < local_actor_count);
        let diag_checkpoint = checker.diagnostics.len();
        checker.current_actor = actor.name.text.clone();
        let local_order =
            checker.register_actor_types(&parsed.program, actor, &global_structs, &global_enums);

        let mut handler_names = HashMap::new();
        let mut handler_types = Vec::new();
        let mut handler_map = HashMap::new();
        for handler in &actor.handlers {
            if !handler.name.text.is_empty() && !is_snake_case(&handler.name.text) {
                checker.error(
                    "T020",
                    "handler names must use snake_case",
                    handler.name.span,
                );
            }
            let mut parameters = Vec::new();
            if handler.parameters.len() > 64 {
                checker.error(
                    "T016",
                    "too many parameters: message exceeds 64 parameters",
                    handler.name.span,
                );
            }
            for parameter in &handler.parameters {
                if !parameter.name.text.is_empty() && !is_snake_case(&parameter.name.text) {
                    checker.error(
                        "T020",
                        "parameter names must use snake_case",
                        parameter.name.span,
                    );
                }
                parameters.push((
                    parameter.name.text.clone(),
                    checker.resolve_type(&parameter.ty),
                    parameter.ty.span,
                ));
            }
            let reply = handler
                .reply_type
                .as_ref()
                .map(|ty| (checker.resolve_type(ty), ty.span));

            if handler.is_reply {
                checker.validate_reply_handler(handler.name.span, &parameters, reply.as_ref());
            } else {
                for (_, ty, span) in &parameters {
                    if *ty == Type::RequestId {
                        checker.error(
                            "T011",
                            format!(
                                "{ty} is not supported in message parameters (use 'on reply' for request completions)"
                            ),
                            *span,
                        );
                    } else if checker.contains_non_int_list(ty) {
                        checker.error(
                            "T011",
                            format!(
                                "{ty} is not supported in message parameters (only [int] lists can cross actor message boundaries)"
                            ),
                            *span,
                        );
                    }
                }
                let mut total_nodes = 0usize;
                for (_, ty, span) in &parameters {
                    if let Some(nodes) = checker.message_nodes(ty) {
                        total_nodes += nodes;
                        if total_nodes > 64 {
                            checker.error(
                                "T016",
                                "message struct expansion exceeds 64 total nodes",
                                *span,
                            );
                            break;
                        }
                    }
                }
            }

            if let Some((ref ty, span)) = reply {
                if let Type::Struct(name) = ty {
                    if !checker.expandable_struct(name) {
                        checker.error(
                            "T011",
                            "struct reply expansion exceeds 64 total nodes",
                            span,
                        );
                    }
                } else if let Type::Enum(name) = ty {
                    if !checker.expandable_enum(name) {
                        checker.error("T011", "enum reply expansion exceeds 64 total nodes", span);
                    }
                } else if *ty == Type::RequestId {
                    checker.error(
                        "T011",
                        format!("{ty} is not supported as a message reply"),
                        span,
                    );
                } else if checker.contains_non_int_list(ty) {
                    checker.error(
                        "T011",
                        format!(
                            "{ty} is not supported as a message reply (only [int] lists can cross actor message boundaries)"
                        ),
                        span,
                    );
                }
            }

            let message_ty = Type::Message {
                parameters: parameters
                    .iter()
                    .map(|(name, ty, _)| (name.clone(), ty.clone()))
                    .collect(),
                reply: reply.as_ref().map(|(ty, _)| Box::new(ty.clone())),
                is_reply: handler.is_reply,
            };
            let before = checker.symbols.len();
            checker.bind(
                &handler.name,
                SymbolKind::Handler,
                message_ty,
                actor.span,
                &mut handler_names,
            );
            if checker.symbols.len() != before {
                handler_map.insert(handler.name.text.clone(), before);
            }
            handler_types.push((parameters, reply.map(|(ty, _)| ty)));
        }
        if !actor.name.text.is_empty() && !checker.actor_handlers.contains_key(&actor.name.text) {
            checker
                .actor_handlers
                .insert(actor.name.text.clone(), handler_map.clone());
        }
        let structs = parsed
            .program
            .structs
            .iter()
            .chain(actor.structs.iter())
            .map(|decl| StructSchema {
                name: decl.name.text.clone(),
                fields: checker
                    .structs
                    .get(&decl.name.text)
                    .map(|(_, fields)| fields.clone())
                    .unwrap_or_default(),
            })
            .collect();
        let enums = parsed
            .program
            .enums
            .iter()
            .chain(actor.enums.iter())
            .map(|decl| EnumSchema {
                name: decl.name.text.clone(),
                variants: checker
                    .enums
                    .get(&decl.name.text)
                    .map(|entry| entry.variants.clone())
                    .unwrap_or_default(),
            })
            .collect();
        let mut type_order = Vec::with_capacity(top_order.len() + local_order.len());
        type_order.extend_from_slice(&top_order);
        type_order.extend_from_slice(&local_order);
        let handlers = actor
            .handlers
            .iter()
            .zip(&handler_types)
            .map(|(handler, (parameters, reply))| HandlerSignature {
                parameters: parameters
                    .iter()
                    .map(|(name, ty, _)| (name.clone(), ty.clone()))
                    .collect(),
                reply: reply.clone(),
                is_reply: handler.is_reply,
            })
            .collect();
        actor_tables.push(ActorTables {
            structs,
            enums,
            type_order,
            handlers,
            functions: Vec::new(),
        });
        if actor_index >= local_actor_count {
            checker.diagnostics.truncate(diag_checkpoint);
        }
        precomputed_handlers.push((
            handler_map,
            handler_types,
            checker.structs.clone(),
            checker.enums.clone(),
        ));
    }

    let mut actor_states = Vec::with_capacity(parsed.program.actors.len());

    for (actor_index, (actor, (handler_map, handler_types, actor_own_structs, actor_own_enums))) in
        parsed
            .program
            .actors
            .iter()
            .zip(precomputed_handlers)
            .enumerate()
    {
        checker.set_actor_source(actor_index);
        if actor_index >= local_actor_count {
            actor_states.push(Vec::new());
            continue;
        }
        checker.set_type_context(true);
        checker.current_actor = actor.name.text.clone();
        checker.functions = top_fn_map.clone();
        checker.current_call_targets.clear();
        checker.handlers = handler_map;
        checker.effects_allowed = false;
        checker.structs = actor_own_structs;
        checker.enums = actor_own_enums;

        let (actor_fns, _) = checker.check_function_group(
            &actor.functions,
            actor.functions.len(),
            actor.span,
            top_fn_edges.len(),
            &top_fn_edges,
            Some(actor_index),
        );
        actor_tables[actor_index].functions = actor_fns;

        let mut state_scope = HashMap::new();
        let mut resolved_states = Vec::with_capacity(actor.states.len());
        for state in &actor.states {
            if !state.name.text.is_empty() && !is_snake_case(&state.name.text) {
                checker.error("T020", "state names must use snake_case", state.name.span);
            }
            // The wildcard discards its initializer value but nothing can
            // ever read the binding back, and several `state _` entries
            // produce duplicate "_" fields in the synthesized $State record.
            if state.name.text == "_" {
                checker.error(
                    "T004",
                    "state bindings cannot use the wildcard '_'",
                    state.name.span,
                );
            }
            // State initializers may read earlier states, but assigning any
            // state inside one would be silently dropped: the lowering pushes
            // each initializer's value register into the `$State` record once,
            // so intermediate mutations never reach it.
            checker.in_state_initializer = true;
            let actual = checker.expression(&state.default, &state_scope);
            checker.in_state_initializer = false;
            let declared = match &state.ty {
                Some(ty_expr) => {
                    let decl = checker.resolve_type(ty_expr);
                    checker.require(&actual, &decl, state.default.span);
                    if let Type::List(ref elem) = decl {
                        checker.list_elem_types.insert(
                            (state.default.span.start, state.default.span.end),
                            elem.as_ref().clone(),
                        );
                    }
                    decl
                }
                None => {
                    if matches!(
                        actual,
                        Type::Unknown | Type::Null | Type::EmptyList | Type::Never
                    ) {
                        checker.error(
                            "T002",
                            "cannot infer state type; add an explicit ': type' annotation (e.g. ': pid<Actor>')",
                            state.name.span,
                        );
                        Type::Unknown
                    } else {
                        actual
                    }
                }
            };
            if declared == Type::RequestId {
                checker.error(
                    "T018",
                    "req capabilities cannot be stored in actor state",
                    state.ty.as_ref().map_or(state.default.span, |ty| ty.span),
                );
            }
            checker.bind(
                &state.name,
                SymbolKind::State,
                declared.clone(),
                actor.span,
                &mut state_scope,
            );
            resolved_states.push((state.name.text.clone(), declared));
        }
        actor_states.push(resolved_states);

        checker.effects_allowed = true;
        for (handler, (parameters, reply)) in actor.handlers.iter().zip(handler_types) {
            let mut scope = state_scope.clone();
            for (parameter, (_, ty, _)) in handler.parameters.iter().zip(parameters) {
                checker.bind(
                    &parameter.name,
                    SymbolKind::Parameter,
                    ty,
                    handler.body.span,
                    &mut scope,
                );
            }
            let actual = checker.block(&handler.body, &mut scope);
            let span = handler
                .body
                .tail
                .as_ref()
                .map_or(handler.body.span, |tail| tail.span);
            checker.require(&actual, &reply.unwrap_or(Type::Unit), span);
        }
    }

    checker
        .references
        .sort_by_key(|r| (r.span.start, r.span.end));

    Analysis {
        parsed,
        diagnostics: checker.diagnostics,
        symbols: checker.symbols,
        references: checker.references,
        shorthand_spans: checker.shorthand_spans,
        actor_states,
        actor_tables,
        functions: top_functions,
        target_actors: checker.target_actors,
        optional_expr_types: checker.optional_expr_types,
        list_elem_types: checker.list_elem_types,
        reply_inner_types: checker.reply_inner_types,
        reply_expr_types: checker.reply_expr_types,
        monitor_handlers: checker.monitor_handlers,
    }
}

type StructMap = HashMap<String, (usize, Vec<(String, Type)>)>;

#[derive(Clone)]
struct EnumEntry {
    symbol: usize,
    variant_symbols: HashMap<String, usize>,
    variants: Vec<EnumVariantSchema>,
}

type EnumMap = HashMap<String, EnumEntry>;

const MAX_EXPR_DEPTH: usize = 64;

struct Checker {
    diagnostics: Vec<Diagnostic>,
    symbols: Vec<Symbol>,
    references: Vec<Reference>,
    actor_symbols: HashMap<String, usize>,
    actor_handlers: HashMap<String, HashMap<String, usize>>,
    actor_structs: HashMap<String, StructMap>,
    actor_enums: HashMap<String, EnumMap>,
    target_actors: HashMap<(usize, usize), String>,
    optional_expr_types: HashMap<(usize, usize), Type>,
    list_elem_types: HashMap<(usize, usize), Type>,
    reply_inner_types: HashMap<(usize, usize), Type>,
    reply_expr_types: HashMap<(usize, usize), Type>,
    monitor_handlers: HashSet<(String, String)>,
    current_actor: String,
    functions: HashMap<String, (usize, usize)>,
    current_call_targets: Vec<usize>,
    handlers: HashMap<String, usize>,
    effects_allowed: bool,
    in_state_initializer: bool,
    structs: StructMap,
    enums: EnumMap,
    shorthand_spans: HashSet<(usize, usize)>,
    expr_depth: usize,
    visibility: Option<ModuleVisibility>,
    enforce_type_names: bool,
    source_map: Option<ProgramSources>,
    current_source: Option<SourceId>,
}
