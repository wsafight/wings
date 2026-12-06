use wings_abi::{MAX_RECORD_REPLY_NODES, RecordSchema, ValueType};

use super::json_arena::{JNode, JsonView};

pub(super) fn extract_bytes_array<'a>(
    view: JsonView<'a>,
    val: JNode,
) -> Result<&'a [JNode], String> {
    if let Some(arr) = view.as_array(val) {
        return Ok(arr);
    }
    if let Some(fields) = view.as_object(val)
        && fields.len() == 1
        && let Some(inner) = view.object_get(fields, "bytes")
        && let Some(arr) = view.as_array(inner)
    {
        return Ok(arr);
    }
    Err("expected byte array or {\"bytes\": [...]} argument".into())
}

pub(super) fn is_struct_object_for_flat_leaf(
    view: JsonView<'_>,
    expected: ValueType,
    val: JNode,
) -> bool {
    let Some(fields) = view.as_object(val) else {
        return false;
    };
    match expected {
        ValueType::RecordRef(_) => false,
        ValueType::BytesRef => !(fields.len() == 1 && view.object_get(fields, "bytes").is_some()),
        _ => true,
    }
}

pub(super) fn match_flattened_args(
    view: JsonView<'_>,
    records: &[RecordSchema],
    params: &[(String, ValueType)],
    raw_args: &[JNode],
    leaves: &mut [(ValueType, JNode); 64],
    leaf_count: &mut usize,
) -> Result<(), String> {
    let mut param_idx = 0usize;
    for &val in raw_args {
        if param_idx >= params.len() {
            return Err("handler argument count mismatch".into());
        }
        let expected_ty = params[param_idx].1;
        if is_struct_object_for_flat_leaf(view, expected_ty, val) {
            let mut matched = false;
            for schema_idx in (0..records.len()).rev() {
                let mut trial_leaves = *leaves;
                let mut trial_count = *leaf_count;
                let mut budget = MAX_RECORD_REPLY_NODES;
                if expand_json_param(
                    view,
                    records,
                    ValueType::RecordRef(schema_idx as u16),
                    val,
                    &mut trial_leaves,
                    &mut trial_count,
                    &mut budget,
                )
                .is_ok()
                {
                    let added = trial_count - *leaf_count;
                    if param_idx + added <= params.len()
                        && trial_leaves[*leaf_count..trial_count]
                            .iter()
                            .zip(&params[param_idx..param_idx + added])
                            .all(|((lty, _), (_, pty))| lty == pty)
                    {
                        *leaves = trial_leaves;
                        *leaf_count = trial_count;
                        param_idx += added;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                return Err(
                    "JSON struct argument does not match any manifest struct schema".into(),
                );
            }
        } else {
            let mut budget = MAX_RECORD_REPLY_NODES;
            expand_json_param(
                view,
                records,
                expected_ty,
                val,
                leaves,
                leaf_count,
                &mut budget,
            )?;
            param_idx += 1;
        }
    }
    if param_idx != params.len() {
        return Err("handler argument count mismatch".into());
    }
    Ok(())
}

pub(super) fn expand_json_param(
    view: JsonView<'_>,
    records: &[RecordSchema],
    ty: ValueType,
    val: JNode,
    leaves: &mut [(ValueType, JNode); 64],
    leaf_count: &mut usize,
    node_budget: &mut usize,
) -> Result<(), String> {
    match ty {
        ValueType::RecordRef(index) => {
            if *node_budget == 0 {
                return Err("struct argument expansion exceeds 64 total nodes".into());
            }
            *node_budget -= 1;
            let schema = records
                .get(usize::from(index))
                .ok_or("unknown struct schema in manifest")?;
            let fields = view
                .as_object(val)
                .ok_or_else(|| format!("expected JSON object for struct '{}'", schema.name))?;
            if fields.len() != schema.fields.len() {
                return Err(format!(
                    "struct '{}' field count mismatch (expected {})",
                    schema.name,
                    schema.fields.len()
                ));
            }
            for (field_name, field_ty) in &schema.fields {
                let field_val = view.object_get(fields, field_name).ok_or_else(|| {
                    format!("missing field '{field_name}' in struct '{}'", schema.name)
                })?;
                expand_json_param(
                    view,
                    records,
                    *field_ty,
                    field_val,
                    leaves,
                    leaf_count,
                    node_budget,
                )?;
            }
            Ok(())
        }
        other => {
            if *leaf_count >= 64 {
                return Err("expanded message parameters exceed 64 values".into());
            }
            leaves[*leaf_count] = (other, val);
            *leaf_count += 1;
            Ok(())
        }
    }
}
