use std::collections::{BTreeMap, BTreeSet, HashMap};

use wings_abi::ValueType;
use wings_ir::{
    Comparison, ExternalActor, ExternalHandler, FormatPiece, Function, Handler, Instruction,
    MAX_OPERATIONS, Operation, Operator, Procedure, Program, Register,
};
use wings_sema::{Analysis, Type};
use wings_syntax::ast::{
    BinaryOperator, Block, Expr, ExprKind, InterpolatedPart, MatchArm, MatchPattern, Name,
    Statement,
};

mod assigned;
mod builtin_enums;
mod effects;
mod enum_ops;
mod expr;
mod format;
mod match_ops;
mod schema;
mod stmt;

#[cfg(test)]
mod lowering_tests;

use assigned::{collect_assigned_arm, collect_assigned_block, collect_assigned_expr};

use schema::{EnumLayout, build_external_actors, collect_actor_types, sema_type_to_value_type_mut};

pub fn lower(analysis: &Analysis) -> Result<Program, String> {
    if !analysis.diagnostics.is_empty() {
        return Err("lowering requires a diagnostic-free analysis".into());
    }
    if analysis.parsed.program.actors.len() != 1 {
        return Err("scalar AOT requires exactly one actor per source file".into());
    }
    lower_actor(analysis, 0, &[])
}

pub fn lower_app(analysis: &Analysis) -> Result<Vec<Program>, String> {
    if !analysis.diagnostics.is_empty() {
        return Err("lowering requires a diagnostic-free analysis".into());
    }
    let count = analysis.parsed.program.actors.len();
    if !(1..=32).contains(&count) {
        return Err("application bundle requires 1..=32 actors".into());
    }
    let external_actors = build_external_actors(analysis)?;
    let mut programs = Vec::with_capacity(count);
    for idx in 0..count {
        programs.push(lower_actor(analysis, idx, &external_actors)?);
    }
    Ok(programs)
}

/// Parameters named `_` never enter scope, but their declared names still
/// land in handler parameter metadata where duplicates are rejected: several
/// `_` parameters in one signature would otherwise collide. Source
/// identifiers cannot start with `$`, so the positional replacement is
/// collision-proof.
fn positional_parameter_name(name: &str, index: usize) -> String {
    if name == "_" {
        format!("$arg_{index}")
    } else {
        name.to_string()
    }
}

fn lower_actor(
    analysis: &Analysis,
    actor_idx: usize,
    external_actors: &[ExternalActor],
) -> Result<Program, String> {
    let actor = &analysis.parsed.program.actors[actor_idx];
    let resolved_states = &analysis.actor_states[actor_idx];
    let tables = &analysis.actor_tables[actor_idx];
    let (mut records, enums, mut opt_schemas) = collect_actor_types(tables)?;

    let state_fields: Vec<(String, ValueType)> = resolved_states
        .iter()
        .map(|(name, ty)| {
            Ok((
                name.clone(),
                sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas)?,
            ))
        })
        .collect::<Result<_, String>>()?;

    let (state_type, multi_state_schema) = match state_fields.as_slice() {
        [] => (ValueType::Unit, None),
        [(_, ty)] => (*ty, None),
        many => {
            let schema_idx = records.len() as u16;
            records.push(wings_abi::RecordSchema {
                name: "$State".into(),
                fields: many.to_vec(),
            });
            (ValueType::RecordRef(schema_idx), Some(schema_idx))
        }
    };

    let all_functions: Vec<(&wings_syntax::ast::Function, &wings_sema::FunctionSignature)> =
        analysis
            .parsed
            .program
            .functions
            .iter()
            .zip(&analysis.functions)
            .chain(actor.functions.iter().zip(&tables.functions))
            .collect();

    let functions: HashMap<&str, (usize, ValueType, Vec<ValueType>)> = all_functions
        .iter()
        .enumerate()
        .map(|(index, (function, signature))| {
            let ret =
                sema_type_to_value_type_mut(&signature.result, &mut records, &mut opt_schemas)?;
            let params = signature
                .parameters
                .iter()
                .map(|(_, ty)| sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((function.name.text.as_str(), (index, ret, params)))
        })
        .collect::<Result<_, String>>()?;

    let mut procedures = Vec::new();
    for (function, signature) in &all_functions {
        let parameters = signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| {
                Ok((
                    positional_parameter_name(name, index),
                    sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas)?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let result_ty =
            sema_type_to_value_type_mut(&signature.result, &mut records, &mut opt_schemas)?;
        let mut lowerer = Lowerer {
            functions: functions.clone(),
            records: std::mem::take(&mut records),
            opt_schemas: std::mem::take(&mut opt_schemas),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            enums: Some(&enums),
            ..Lowerer::default()
        };
        let state = lowerer.push(ValueType::Unit, Operation::Constant(0))?;
        for (index, (name, ty)) in parameters.iter().enumerate() {
            let register = lowerer.push(*ty, Operation::Argument(index))?;
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), register);
            }
        }
        let reply = lowerer.block(&function.body)?;
        let reply = lowerer.coerce_value(reply, result_ty)?;
        records = lowerer.records;
        opt_schemas = lowerer.opt_schemas;
        procedures.push(Procedure {
            name: function.name.text.clone(),
            parameters,
            result: result_ty,
            function: Function {
                instructions: lowerer.instructions,
                state,
                reply,
            },
        });
    }

    let handler_ids: HashMap<&str, usize> = actor
        .handlers
        .iter()
        .enumerate()
        .map(|(index, handler)| (handler.name.text.as_str(), index))
        .collect();

    let mut init_lowerer = Lowerer {
        functions: functions.clone(),
        records: std::mem::take(&mut records),
        opt_schemas: std::mem::take(&mut opt_schemas),
        optional_expr_types: Some(&analysis.optional_expr_types),
        list_elem_types: Some(&analysis.list_elem_types),
        reply_inner_types: Some(&analysis.reply_inner_types),
        reply_expr_types: Some(&analysis.reply_expr_types),
        enums: Some(&enums),
        handlers: handler_ids.clone(),
        ..Lowerer::default()
    };
    let initial_state = match (actor.states.as_slice(), multi_state_schema) {
        ([], None) => init_lowerer.push(ValueType::Unit, Operation::Constant(0))?,
        ([single], None) => {
            let reg = init_lowerer.expression(&single.default)?;
            init_lowerer.coerce_value(reg, state_type)?
        }
        (many, Some(schema)) => {
            let mut init_args = Vec::with_capacity(many.len());
            for (state_decl, (_, field_ty)) in many.iter().zip(&state_fields) {
                let reg = init_lowerer.expression(&state_decl.default)?;
                let reg = init_lowerer.coerce_value(reg, *field_ty)?;
                if state_decl.name.text != "_" {
                    init_lowerer
                        .bindings
                        .insert(state_decl.name.text.clone(), reg);
                }
                init_args.push(reg);
            }
            init_lowerer.push(
                ValueType::RecordRef(schema),
                Operation::RecordNew {
                    schema,
                    arguments: init_args,
                },
            )?
        }
        _ => unreachable!(),
    };
    let initial_reply = init_lowerer.push(ValueType::Unit, Operation::Constant(0))?;
    records = init_lowerer.records;
    opt_schemas = init_lowerer.opt_schemas;
    let initializer = Function {
        instructions: init_lowerer.instructions,
        state: initial_state,
        reply: initial_reply,
    };

    let mut handlers = Vec::new();
    for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
        if signature.parameters.len() > 64 {
            return Err("too many parameters: message exceeds 64 source parameters".into());
        }
        let is_monitor = analysis
            .monitor_handlers
            .contains(&(actor.name.text.clone(), handler.name.text.clone()));
        let builtin_enums::HandlerParamBridge {
            source_parameters,
            reply_bridge,
            monitor_bridge,
        } = builtin_enums::resolve_handler_params(
            signature,
            is_monitor,
            &mut records,
            &mut opt_schemas,
        )?;
        let reply_ty = signature
            .reply
            .as_ref()
            .map(|ty| sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas))
            .transpose()?;
        let mut lowerer = Lowerer {
            actor_name: actor.name.text.as_str(),
            external_actors,
            target_actors: Some(&analysis.target_actors),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            functions: functions.clone(),
            records: std::mem::take(&mut records),
            opt_schemas: std::mem::take(&mut opt_schemas),
            enums: Some(&enums),
            handlers: handler_ids.clone(),
            ..Lowerer::default()
        };
        let raw_state = lowerer.push(state_type, Operation::State)?;
        let mut initial_state_regs = Vec::new();
        match (state_fields.as_slice(), multi_state_schema) {
            ([], None) => {}
            ([(name, _)], None) => {
                lowerer.bindings.insert(name.clone(), raw_state);
            }
            (many, Some(_)) => {
                for (field_idx, (name, ty)) in many.iter().enumerate() {
                    let field_reg = lowerer.push(
                        *ty,
                        Operation::RecordField {
                            value: raw_state,
                            field: field_idx,
                        },
                    )?;
                    lowerer.bindings.insert(name.clone(), field_reg);
                    initial_state_regs.push(field_reg);
                }
            }
            _ => unreachable!(),
        }

        let expanded = source_parameters
            .iter()
            .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
        let completion = if signature.is_reply && source_parameters.len() == 3 {
            match source_parameters[2].1 {
                ValueType::RecordRef(index)
                    if source_parameters[0].1 == ValueType::RequestId
                        && source_parameters[1].1 == ValueType::Int =>
                {
                    Some(ValueType::RecordRef(index))
                }
                _ => None,
            }
        } else {
            None
        };

        let mut parameters = Vec::new();
        let mut nodes = 0;
        let mut param_regs = Vec::with_capacity(source_parameters.len());
        for (index, (name, ty)) in source_parameters.iter().enumerate() {
            if completion.is_some() && index == 2 {
                nodes = 0;
            }
            let register =
                lowerer.message_parameter(*ty, name, expanded, &mut parameters, &mut nodes)?;
            param_regs.push(register);
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), register);
            }
        }
        if let Some((res_name, inner_vty)) = reply_bridge {
            let synth =
                lowerer.synthesize_reply_from_status(param_regs[1], param_regs[2], inner_vty)?;
            if !res_name.starts_with('$') {
                lowerer.bindings.insert(res_name, synth);
            }
        }
        if let Some(reason_name) = monitor_bridge {
            let synth = lowerer.synthesize_exit_reason_from_code(param_regs[1])?;
            if !reason_name.starts_with('$') {
                lowerer.bindings.insert(reason_name, synth);
            }
        }

        let reply = lowerer.block(&handler.body)?;
        let reply = lowerer.coerce_value(reply, reply_ty.unwrap_or(ValueType::Unit))?;

        let final_state = match (state_fields.as_slice(), multi_state_schema) {
            ([], None) => raw_state,
            ([(name, _)], None) => lowerer.bindings[name],
            (many, Some(schema)) => {
                let current_regs: Vec<Register> = many
                    .iter()
                    .map(|(name, _)| lowerer.bindings[name])
                    .collect();
                if current_regs == initial_state_regs {
                    raw_state
                } else {
                    lowerer.push(
                        ValueType::RecordRef(schema),
                        Operation::RecordNew {
                            schema,
                            arguments: current_regs,
                        },
                    )?
                }
            }
            _ => unreachable!(),
        };
        records = lowerer.records;
        opt_schemas = lowerer.opt_schemas;

        handlers.push(Handler {
            name: handler.name.text.clone(),
            parameters,
            source_parameters: (expanded && !signature.is_reply)
                .then(|| source_parameters.iter().map(|(_, ty)| *ty).collect()),
            reply: reply_ty,
            completion,
            function: Function {
                instructions: lowerer.instructions,
                state: final_state,
                reply,
            },
        });
    }

    let program = Program {
        records,
        external_actors: external_actors.to_vec(),
        name: actor.name.text.clone(),
        state: state_type,
        initializer,
        functions: procedures,
        handlers,
    };
    program.validate()?;
    Ok(program)
}

#[derive(Default)]
struct Lowerer<'program> {
    actor_name: &'program str,
    external_actors: &'program [ExternalActor],
    target_actors: Option<&'program HashMap<(usize, usize), String>>,
    optional_expr_types: Option<&'program HashMap<(usize, usize), Type>>,
    list_elem_types: Option<&'program HashMap<(usize, usize), Type>>,
    reply_inner_types: Option<&'program HashMap<(usize, usize), Type>>,
    reply_expr_types: Option<&'program HashMap<(usize, usize), Type>>,
    records: Vec<wings_abi::RecordSchema>,
    opt_schemas: Vec<(ValueType, u16)>,
    enums: Option<&'program HashMap<String, EnumLayout>>,
    bindings: BTreeMap<String, Register>,
    shadow_scopes: Vec<BTreeMap<String, Option<Register>>>,
    instructions: Vec<Instruction>,
    functions: HashMap<&'program str, (usize, ValueType, Vec<ValueType>)>,
    expression_depth: usize,
    handlers: HashMap<&'program str, usize>,
    temp_counter: usize,
    diverging: std::collections::HashSet<Register>,
    diverging_branch_inputs: HashMap<Register, (Register, Register)>,
    null_regs: std::collections::HashSet<Register>,
}

impl Lowerer<'_> {
    fn fresh_temp(&mut self, prefix: &str) -> String {
        let id = self.temp_counter;
        self.temp_counter += 1;
        format!("${prefix}_{id}")
    }

    fn message_parameter(
        &mut self,
        ty: ValueType,
        name: &str,
        expanded: bool,
        parameters: &mut Vec<(String, ValueType)>,
        nodes: &mut usize,
    ) -> Result<Register, String> {
        *nodes += 1;
        if *nodes > 64 {
            return Err("message struct expansion exceeds 64 total nodes".into());
        }
        if let ValueType::RecordRef(schema) = ty {
            let fields = self.records[usize::from(schema)].fields.clone();
            let mut arguments = Vec::new();
            for (field, ty) in fields {
                arguments.push(self.message_parameter(ty, &field, expanded, parameters, nodes)?);
            }
            self.push(ty, Operation::RecordNew { schema, arguments })
        } else {
            let index = parameters.len();
            parameters.push((
                if expanded {
                    format!("field_{index}")
                } else {
                    name.into()
                },
                ty,
            ));
            self.push(ty, Operation::Argument(index))
        }
    }

    fn message_arguments(&mut self, arguments: Vec<Register>) -> Result<Vec<Register>, String> {
        let mut flattened = Vec::new();
        let mut nodes = 0;
        for value in arguments {
            self.message_argument(value, &mut flattened, &mut nodes)?;
        }
        Ok(flattened)
    }

    fn message_argument(
        &mut self,
        value: Register,
        flattened: &mut Vec<Register>,
        nodes: &mut usize,
    ) -> Result<(), String> {
        *nodes += 1;
        if *nodes > 64 {
            return Err("message struct expansion exceeds 64 total nodes".into());
        }
        if let ValueType::RecordRef(schema) = self.instructions[value].ty {
            let fields = self.records[usize::from(schema)].fields.clone();
            for (field, (_, ty)) in fields.into_iter().enumerate() {
                let field_reg = self.push(ty, Operation::RecordField { value, field })?;
                self.message_argument(field_reg, flattened, nodes)?;
            }
        } else {
            flattened.push(value);
        }
        Ok(())
    }

    fn push(&mut self, ty: ValueType, operation: Operation) -> Result<Register, String> {
        if self.instructions.len() >= MAX_OPERATIONS {
            return Err("scalar AOT exceeds 4096 operations per entry".into());
        }
        let register = self.instructions.len();
        self.instructions.push(Instruction { ty, operation });
        Ok(register)
    }

    fn pop_shadow_scope(&mut self) {
        if let Some(scope) = self.shadow_scopes.pop() {
            for (name, previous) in scope {
                match previous {
                    Some(reg) => {
                        self.bindings.insert(name, reg);
                    }
                    None => {
                        self.bindings.remove(&name);
                    }
                }
            }
        }
    }

    fn block(&mut self, block: &Block) -> Result<Register, String> {
        self.shadow_scopes.push(BTreeMap::new());
        let outcome = (|| {
            self.statements(&block.statements)?;
            match &block.tail {
                Some(tail) => self.expression(tail),
                None => self.push(ValueType::Unit, Operation::Constant(0)),
            }
        })();
        self.pop_shadow_scope();
        outcome
    }

    fn unit_block(&mut self, block: &Block) -> Result<(), String> {
        self.shadow_scopes.push(BTreeMap::new());
        let outcome = (|| {
            self.statements(&block.statements)?;
            if let Some(tail) = &block.tail {
                self.expression(tail)?;
            }
            Ok(())
        })();
        self.pop_shadow_scope();
        outcome
    }

    fn lower_loop_with<FCond, FBody>(
        &mut self,
        carried_keys: &[String],
        mut emit_cond: FCond,
        mut emit_body: FBody,
    ) -> Result<(), String>
    where
        FCond: FnMut(&mut Self) -> Result<Register, String>,
        FBody: FnMut(&mut Self) -> Result<(), String>,
    {
        let outer = self.bindings.clone();
        if carried_keys.is_empty() {
            let dummy = self.push(ValueType::Unit, Operation::Constant(0))?;
            let header = self.push(ValueType::Unit, Operation::Loop(vec![dummy]))?;
            let cond = emit_cond(self)?;
            self.push(ValueType::Unit, Operation::While(cond, vec![header]))?;
            emit_body(self)?;
            self.push(ValueType::Unit, Operation::EndLoop(vec![header]))?;
            self.bindings = outer;
            return Ok(());
        }

        let initials: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        let phi_types: Vec<ValueType> = initials
            .iter()
            .map(|&reg| self.instructions[reg].ty)
            .collect();
        let header = self.push(phi_types[0], Operation::Loop(initials))?;
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        for (idx, key) in carried_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), header + idx);
        }

        let cond = emit_cond(self)?;
        let exit_vals: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        self.push(ValueType::Unit, Operation::While(cond, exit_vals))?;
        emit_body(self)?;

        let next_vals: Vec<Register> = carried_keys.iter().map(|k| self.bindings[k]).collect();
        let after = self.push(phi_types[0], Operation::EndLoop(next_vals))?;
        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
            self.push(ty, Operation::PhiValue(idx))?;
        }
        self.bindings = outer;
        for (idx, key) in carried_keys.iter().enumerate() {
            self.bindings.insert(key.clone(), after + idx);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
