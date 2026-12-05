use super::*;

pub(super) fn collect_actor_records(
    global_structs: &[StructDecl],
    actor_structs: &[StructDecl],
) -> Result<Vec<wings_abi::RecordSchema>, String> {
    let mut records = Vec::new();
    for decl in global_structs.iter().chain(actor_structs.iter()) {
        let fields = decl
            .fields
            .iter()
            .map(|field| {
                Ok((
                    field.name.text.clone(),
                    resolve_value_type(&field.ty, &records)?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        records.push(wings_abi::RecordSchema {
            name: decl.name.text.clone(),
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
    let global_structs = &analysis.parsed.program.structs;
    let mut out = Vec::with_capacity(analysis.parsed.program.actors.len());
    for actor in &analysis.parsed.program.actors {
        let records = collect_actor_records(global_structs, &actor.structs)?;
        let mut handlers = Vec::with_capacity(actor.handlers.len());
        for handler in &actor.handlers {
            let source_params: Vec<(String, ValueType)> = handler
                .parameters
                .iter()
                .map(|p| Ok((p.name.text.clone(), resolve_value_type(&p.ty, &records)?)))
                .collect::<Result<_, String>>()?;
            let expanded = source_params
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
            let is_record_completion = handler.is_reply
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
            let reply = handler
                .reply_type
                .as_ref()
                .map(|ty| resolve_value_type(ty, &records))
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

pub(super) fn resolve_value_type(
    ty_expr: &TypeExpr,
    records: &[wings_abi::RecordSchema],
) -> Result<ValueType, String> {
    match &ty_expr.kind {
        TypeKind::Unit => Ok(ValueType::Unit),
        TypeKind::List(_) => Ok(ValueType::ListRef),
        TypeKind::ActorPid(_) => Ok(ValueType::Pid),
        TypeKind::Named(name) => match name.text.as_str() {
            "int" => Ok(ValueType::Int),
            "bool" => Ok(ValueType::Bool),
            "str" => Ok(ValueType::StringRef),
            "bytes" => Ok(ValueType::BytesRef),
            "pid" => Ok(ValueType::Pid),
            "req" => Ok(ValueType::RequestId),
            "unit" => Ok(ValueType::Unit),
            other => records
                .iter()
                .position(|r| r.name == other)
                .map(|idx| ValueType::RecordRef(idx as u16))
                .ok_or_else(|| format!("unsupported scalar type {other}")),
        },
        TypeKind::Error => Err("cannot lower invalid type".into()),
    }
}
