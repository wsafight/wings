use wings_abi::{RecordSchema, ValueType};

use super::json_arena::{JNode, JsonView};

pub(super) fn extract_bytes_array<'a>(
    view: JsonView<'a>,
    val: JNode,
) -> Result<&'a [JNode], String> {
    if let Some(arr) = view.as_array(val) {
        return Ok(arr);
    }
    if let Some(arr) = view
        .as_object(val)
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| view.object_get(fields, "bytes"))
        .and_then(|inner| view.as_array(inner))
    {
        return Ok(arr);
    }
    Err("expected byte array or {\"bytes\": [...]} argument".into())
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
