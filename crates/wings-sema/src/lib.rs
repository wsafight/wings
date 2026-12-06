use std::collections::{HashMap, HashSet};

use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};
use wings_syntax::ast::{
    AssignTarget, BinaryOperator, Block, EnumPatternArgs, Expr, ExprKind, InterpolatedPart,
    MatchArm, MatchPattern, Name, Statement, TypeExpr, TypeKind,
};
use wings_syntax::parse;

mod decl;
mod expr;
mod expr_effects;
mod expr_enum;
mod stmt;
mod types;

pub use types::BUILTIN_TYPES;

mod model;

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

fn check_static_function_depths(edges: &[Vec<usize>]) -> Vec<usize> {
    // Depths come from the SCC-condensed call DAG: edges inside a strongly
    // connected component are recursion (bounded dynamically at runtime) and
    // contribute a single entry, while edges between components accumulate
    // exactly. Plain depth-first accounting instead infects every caller of a
    // recursive leaf with "reaches a cycle", skipping the depth check for
    // arbitrarily long acyclic chains that merely end in recursion.
    let weights = vec![1usize; edges.len()];
    wings_analysis::calls::acyclic_chain_costs(edges, &weights)
}

pub fn analyze(text: &str) -> Analysis {
    let parsed = parse(text);
    let file_span = Span::new(0, text.len());
    let mut checker = Checker {
        diagnostics: parsed.diagnostics.clone(),
        symbols: Vec::new(),
        references: Vec::new(),
        actor_symbols: HashMap::new(),
        actor_handlers: HashMap::new(),
        actor_structs: HashMap::new(),
        actor_enums: HashMap::new(),
        target_actors: HashMap::new(),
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
    };
    let mut actor_names = HashMap::new();
    for actor in &parsed.program.actors {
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

    // Pre-pass: resolve per-actor structs/enums and handler signatures across all actors
    let mut precomputed_handlers: Vec<(
        HashMap<String, usize>,
        Vec<HandlerTriple>,
        StructMap,
        EnumMap,
    )> = Vec::with_capacity(parsed.program.actors.len());
    let mut actor_tables: Vec<ActorTables> = Vec::with_capacity(parsed.program.actors.len());

    for actor in &parsed.program.actors {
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
                if let Some((_, span)) = &reply {
                    checker.error(
                        "T018",
                        "'on reply' completion handlers cannot return a reply value",
                        *span,
                    );
                }
                let valid_sig = parameters.len() == 3
                    && parameters[0].1 == Type::RequestId
                    && parameters[1].1 == Type::Int
                    && matches!(
                        parameters[2].1,
                        Type::Int
                            | Type::Bool
                            | Type::Unit
                            | Type::IntList
                            | Type::Bytes
                            | Type::String
                            | Type::Struct(_)
                            | Type::Enum(_)
                            | Type::Pid
                            | Type::ActorPid(_)
                    );
                if !valid_sig {
                    checker.error(
                        "T018",
                        "'on reply' requires (id: req, status: int, value: <reply_type>)",
                        handler.name.span,
                    );
                } else if matches!(
                    &parameters[2].1,
                    Type::Struct(name) if !checker.expandable_struct(name)
                ) {
                    checker.error(
                        "T011",
                        "struct completion expansion exceeds 64 total nodes",
                        parameters[2].2,
                    );
                } else if matches!(
                    &parameters[2].1,
                    Type::Enum(name) if !checker.expandable_enum(name)
                ) {
                    checker.error(
                        "T011",
                        "enum completion expansion exceeds 64 total nodes",
                        parameters[2].2,
                    );
                }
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
        checker.current_actor = actor.name.text.clone();
        checker.functions.clear();
        checker.current_call_targets.clear();
        checker.handlers = handler_map;
        checker.effects_allowed = false;
        checker.structs = actor_own_structs;
        checker.enums = actor_own_enums;

        // Pass 1: register all function signatures up-front (supporting forward & recursive calls)
        let mut fn_entries = Vec::new();
        for function in &actor.functions {
            if !function.name.text.is_empty() && !is_snake_case(&function.name.text) {
                checker.error(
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
                        checker.error(
                            "T020",
                            "parameter names must use snake_case",
                            parameter.name.span,
                        );
                    }
                    (
                        parameter.name.text.clone(),
                        checker.resolve_type(&parameter.ty),
                    )
                })
                .collect();
            let result = function
                .result
                .as_ref()
                .map_or(Type::Unit, |ty| checker.resolve_type(ty));
            if is_builtin_callable(&function.name.text)
                || checker.functions.contains_key(&function.name.text)
                || checker.structs.contains_key(&function.name.text)
                || checker.enums.contains_key(&function.name.text)
                || checker.actor_symbols.contains_key(&function.name.text)
            {
                checker.error(
                    "T004",
                    format!(
                        "duplicate or reserved function name '{}'",
                        function.name.text
                    ),
                    function.name.span,
                );
                continue;
            }
            let fn_idx = fn_entries.len();
            let symbol = checker.symbols.len();
            checker.symbols.push(Symbol {
                name: function.name.text.clone(),
                kind: SymbolKind::Function,
                ty: Type::Function {
                    parameters: parameters.clone(),
                    result: Box::new(result.clone()),
                },
                span: function.name.span,
                scope: actor.span,
            });
            checker
                .functions
                .insert(function.name.text.clone(), (symbol, fn_idx));
            fn_entries.push((function, parameters, result));
        }
        actor_tables[actor_index].functions = fn_entries
            .iter()
            .map(|(_, parameters, result)| FunctionSignature {
                parameters: parameters.clone(),
                result: result.clone(),
            })
            .collect();

        // Pass 2: check all function bodies and collect call-graph edges
        let mut call_edges = vec![Vec::new(); fn_entries.len()];
        for (fn_idx, (function, parameters, result)) in fn_entries.iter().enumerate() {
            let mut scope = HashMap::new();
            for (parameter, (_, ty)) in function.parameters.iter().zip(parameters) {
                checker.bind(
                    &parameter.name,
                    SymbolKind::Parameter,
                    ty.clone(),
                    function.body.span,
                    &mut scope,
                );
            }
            checker.current_call_targets.clear();
            let actual = checker.block(&function.body, &mut scope);
            checker.require(
                &actual,
                result,
                function
                    .body
                    .tail
                    .as_ref()
                    .map_or(function.body.span, |tail| tail.span),
            );
            let mut targets = std::mem::take(&mut checker.current_call_targets);
            targets.sort_unstable();
            targets.dedup();
            call_edges[fn_idx] = targets;
        }

        for (fn_idx, depth) in check_static_function_depths(&call_edges)
            .into_iter()
            .enumerate()
        {
            if depth > 32 {
                checker.error(
                    "T017",
                    "function call chain exceeds 32",
                    fn_entries[fn_idx].0.name.span,
                );
            }
        }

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
                    decl
                }
                None => {
                    if matches!(actual, Type::Unknown | Type::NullPid | Type::Never) {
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
        target_actors: checker.target_actors,
    }
}

fn is_builtin_callable(name: &str) -> bool {
    matches!(name, "gc" | "fail" | "send_after" | "hostcall")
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
}
