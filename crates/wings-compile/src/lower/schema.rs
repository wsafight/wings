use super::*;

pub(super) fn collect_actor_records(
    schemas: &[wings_sema::StructSchema],
) -> Result<Vec<wings_abi::RecordSchema>, String> {
    let mut records = Vec::new();
    for decl in schemas {
        let fields = decl
            .fields
            .iter()
            .map(|(name, ty)| Ok((name.clone(), sema_type_to_value_type(ty, &records)?)))
            .collect::<Result<Vec<_>, String>>()?;
        records.push(wings_abi::RecordSchema {
            name: decl.name.clone(),
            fields,
        });
    }
    Ok(records)
}

fn expand_external_param(
    ty: ValueType,
    name: &str,
    expanded: bool,
    records: &[wings_abi::RecordSchema],
    parameters: &mut Vec<(String, ValueType)>,
    nodes: &mut usize,
) -> Result<(), String> {
    *nodes += 1;
    if *nodes > 64 {
        return Err("message struct expansion exceeds 64 total nodes".into());
    }
    if let ValueType::RecordRef(schema) = ty {
        let fields = records[usize::from(schema)].fields.clone();
        for (field, field_ty) in fields {
            expand_external_param(field_ty, &field, expanded, records, parameters, nodes)?;
        }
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
    }
    Ok(())
}

pub(super) fn build_external_actors(analysis: &Analysis) -> Result<Vec<ExternalActor>, String> {
    let mut out = Vec::with_capacity(analysis.parsed.program.actors.len());
    for (actor, tables) in analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
    {
        let records = collect_actor_records(&tables.structs)?;
        let mut handlers = Vec::with_capacity(tables.handlers.len());
        for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
            let source_params: Vec<(String, ValueType)> = signature
                .parameters
                .iter()
                .map(|(name, ty)| Ok((name.clone(), sema_type_to_value_type(ty, &records)?)))
                .collect::<Result<_, String>>()?;
            let expanded = source_params
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
            let is_record_completion = signature.is_reply
                && source_params.len() == 3
                && source_params[0].1 == ValueType::RequestId
                && source_params[1].1 == ValueType::Int
                && matches!(source_params[2].1, ValueType::RecordRef(_));
            let mut parameters = Vec::new();
            let mut nodes = 0usize;
            for (idx, (name, ty)) in source_params.iter().enumerate() {
                if is_record_completion && idx == 2 {
                    nodes = 0;
                }
                expand_external_param(*ty, name, expanded, &records, &mut parameters, &mut nodes)?;
            }
            let reply = signature
                .reply
                .as_ref()
                .map(|ty| sema_type_to_value_type(ty, &records))
                .transpose()?;
            handlers.push(ExternalHandler {
                name: handler.name.text.clone(),
                parameters,
                reply,
            });
        }
        out.push(ExternalActor {
            name: actor.name.text.clone(),
            records,
            handlers,
        });
    }
    Ok(out)
}

pub(super) fn sema_type_to_value_type(
    ty: &Type,
    records: &[wings_abi::RecordSchema],
) -> Result<ValueType, String> {
    match ty {
        Type::Int => Ok(ValueType::Int),
        Type::Bool => Ok(ValueType::Bool),
        Type::Unit => Ok(ValueType::Unit),
        Type::IntList => Ok(ValueType::ListRef),
        Type::Bytes => Ok(ValueType::BytesRef),
        Type::String => Ok(ValueType::StringRef),
        Type::Pid | Type::ActorPid(_) | Type::NullPid => Ok(ValueType::Pid),
        Type::RequestId => Ok(ValueType::RequestId),
        Type::Struct(name) => records
            .iter()
            .position(|r| &r.name == name)
            .map(|idx| ValueType::RecordRef(idx as u16))
            .ok_or_else(|| format!("unknown struct schema '{name}'")),
        _ => Err(format!("unsupported value type {ty}")),
    }
}
