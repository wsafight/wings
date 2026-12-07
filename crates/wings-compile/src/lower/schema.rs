use super::*;

#[derive(Clone, Debug)]
pub(super) struct EnumVariantLayout {
    pub(super) name: String,
    pub(super) tag: i64,
    pub(super) fields: Vec<(Option<String>, usize, ValueType)>,
}

#[derive(Clone, Debug)]
pub(super) struct EnumLayout {
    pub(super) schema: u16,
    pub(super) variants: Vec<EnumVariantLayout>,
}

pub(super) fn value_type_key(ty: ValueType) -> String {
    match ty {
        ValueType::Int => "int".into(),
        ValueType::Bool => "bool".into(),
        ValueType::Unit => "unit".into(),
        ValueType::ListRef => "list".into(),
        ValueType::BytesRef => "bytes".into(),
        ValueType::StringRef => "str".into(),
        ValueType::Pid => "pid".into(),
        ValueType::RequestId => "req".into(),
        ValueType::RecordRef(idx) => format!("rec{idx}"),
    }
}

pub(super) fn ensure_exit_reason_record(
    records: &mut Vec<wings_abi::RecordSchema>,
) -> Result<u16, String> {
    if let Some(pos) = records.iter().position(|r| r.name == "ExitReason") {
        return Ok(pos as u16);
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name: "ExitReason".into(),
        fields: vec![
            ("$tag".to_owned(), ValueType::Int),
            ("$p0".to_owned(), ValueType::StringRef),
        ],
    });
    Ok(schema)
}

pub(super) fn ensure_reply_record(
    inner: ValueType,
    records: &mut Vec<wings_abi::RecordSchema>,
) -> Result<u16, String> {
    let exit_schema = ensure_exit_reason_record(records)?;
    let name = format!("$Reply${}", value_type_key(inner));
    if let Some(pos) = records.iter().position(|r| r.name == name) {
        return Ok(pos as u16);
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name,
        fields: vec![
            ("$tag".to_owned(), ValueType::Int),
            ("$p0".to_owned(), inner),
            ("$p1".to_owned(), ValueType::RecordRef(exit_schema)),
        ],
    });
    Ok(schema)
}

pub(super) fn ensure_opt_record(
    inner: ValueType,
    records: &mut Vec<wings_abi::RecordSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<ValueType, String> {
    if inner == ValueType::Pid {
        return Ok(ValueType::Pid);
    }
    if let Some(&(_, schema)) = opt_schemas.iter().find(|(t, _)| *t == inner) {
        return Ok(ValueType::RecordRef(schema));
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name: format!("$Opt${}", value_type_key(inner)),
        fields: vec![
            ("$present".to_owned(), ValueType::Bool),
            ("$value".to_owned(), inner),
        ],
    });
    opt_schemas.push((inner, schema));
    Ok(ValueType::RecordRef(schema))
}

pub(super) type CollectedActorTypes = (
    Vec<wings_abi::RecordSchema>,
    HashMap<String, EnumLayout>,
    Vec<(ValueType, u16)>,
);

pub(super) fn collect_actor_types(
    tables: &wings_sema::ActorTables,
) -> Result<CollectedActorTypes, String> {
    let mut records = Vec::new();
    let mut enums = HashMap::new();
    let mut opt_schemas = Vec::new();
    for kind in &tables.type_order {
        match *kind {
            wings_sema::TypeDeclKind::Struct(idx) => {
                let decl = &tables.structs[idx];
                let fields = decl
                    .fields
                    .iter()
                    .map(|(name, ty)| {
                        Ok((
                            name.clone(),
                            sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas)?,
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                records.push(wings_abi::RecordSchema {
                    name: decl.name.clone(),
                    fields,
                });
            }
            wings_sema::TypeDeclKind::Enum(idx) => {
                let decl = &tables.enums[idx];
                let mut record_fields = vec![("$tag".to_owned(), ValueType::Int)];
                let mut payload_slots: Vec<ValueType> = Vec::new();
                let mut variants = Vec::with_capacity(decl.variants.len());
                for (v_idx, variant) in decl.variants.iter().enumerate() {
                    let mut used = vec![false; payload_slots.len()];
                    let source_fields: Vec<(Option<String>, &Type)> = match &variant.fields {
                        wings_sema::EnumVariantFieldsSchema::Unit => Vec::new(),
                        wings_sema::EnumVariantFieldsSchema::Tuple(types) => {
                            types.iter().map(|t| (None, t)).collect()
                        }
                        wings_sema::EnumVariantFieldsSchema::Named(fields) => {
                            fields.iter().map(|(n, t)| (Some(n.clone()), t)).collect()
                        }
                    };
                    let mut mapped_fields = Vec::with_capacity(source_fields.len());
                    for (opt_name, ty) in source_fields {
                        let vty = sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas)?;
                        let slot = if let Some(pos) = payload_slots
                            .iter()
                            .enumerate()
                            .find_map(|(i, &st)| (st == vty && !used[i]).then_some(i))
                        {
                            used[pos] = true;
                            1 + pos
                        } else {
                            let pos = payload_slots.len();
                            payload_slots.push(vty);
                            used.push(true);
                            record_fields.push((format!("$p{pos}"), vty));
                            1 + pos
                        };
                        mapped_fields.push((opt_name, slot, vty));
                    }
                    variants.push(EnumVariantLayout {
                        name: variant.name.clone(),
                        tag: v_idx as i64,
                        fields: mapped_fields,
                    });
                }
                let schema =
                    u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
                records.push(wings_abi::RecordSchema {
                    name: decl.name.clone(),
                    fields: record_fields,
                });
                enums.insert(decl.name.clone(), EnumLayout { schema, variants });
            }
        }
    }
    Ok((records, enums, opt_schemas))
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
        let (mut records, _, mut opt_schemas) = collect_actor_types(tables)?;
        let mut handlers = Vec::with_capacity(tables.handlers.len());
        for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
            let is_monitor = analysis
                .monitor_handlers
                .contains(&(actor.name.text.clone(), handler.name.text.clone()));
            let source_params: Vec<(String, ValueType)> =
                if signature.is_reply && signature.parameters.len() == 2 {
                    if let Type::Reply(inner) = &signature.parameters[1].1 {
                        let inner_vty =
                            sema_type_to_value_type_mut(inner, &mut records, &mut opt_schemas)?;
                        vec![
                            (signature.parameters[0].0.clone(), ValueType::RequestId),
                            ("$status".to_owned(), ValueType::Int),
                            (signature.parameters[1].0.clone(), inner_vty),
                        ]
                    } else {
                        return Err("on reply handler requires Reply<T> second parameter".into());
                    }
                } else if is_monitor && signature.parameters.len() == 2 {
                    vec![
                        (signature.parameters[0].0.clone(), ValueType::Pid),
                        ("$reason_code".to_owned(), ValueType::Int),
                    ]
                } else {
                    signature
                        .parameters
                        .iter()
                        .map(|(name, ty)| {
                            Ok((
                                name.clone(),
                                sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas)?,
                            ))
                        })
                        .collect::<Result<_, String>>()?
                };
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
                .map(|ty| sema_type_to_value_type_mut(ty, &mut records, &mut opt_schemas))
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

pub(super) fn sema_type_to_value_type_mut(
    ty: &Type,
    records: &mut Vec<wings_abi::RecordSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<ValueType, String> {
    match ty {
        Type::Int => Ok(ValueType::Int),
        Type::Bool => Ok(ValueType::Bool),
        Type::Unit => Ok(ValueType::Unit),
        Type::List(_) | Type::EmptyList => Ok(ValueType::ListRef),
        Type::Bytes => Ok(ValueType::BytesRef),
        Type::String => Ok(ValueType::StringRef),
        Type::Pid | Type::ActorPid(_) | Type::Null => Ok(ValueType::Pid),
        Type::RequestId => Ok(ValueType::RequestId),
        Type::ExitReason => Ok(ValueType::RecordRef(ensure_exit_reason_record(records)?)),
        Type::Reply(inner) => {
            let inner_vty = sema_type_to_value_type_mut(inner, records, opt_schemas)?;
            Ok(ValueType::RecordRef(ensure_reply_record(
                inner_vty, records,
            )?))
        }
        Type::Optional(inner) => {
            if matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_)) {
                Ok(ValueType::Pid)
            } else {
                let inner_vty = sema_type_to_value_type_mut(inner, records, opt_schemas)?;
                ensure_opt_record(inner_vty, records, opt_schemas)
            }
        }
        Type::Struct(name) | Type::Enum(name) => records
            .iter()
            .position(|r| &r.name == name)
            .map(|idx| ValueType::RecordRef(idx as u16))
            .ok_or_else(|| format!("unknown struct schema '{name}'")),
        _ => Err(format!("unsupported value type {ty}")),
    }
}
