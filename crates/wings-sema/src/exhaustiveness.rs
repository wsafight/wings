use super::builtin_enums::{EXIT_REASON_VARIANTS, REPLY_VARIANTS};
use super::*;

#[derive(Clone, Copy)]
enum PatCell<'p> {
    Wild,
    Pat(&'p MatchPattern),
}

fn is_wild_for(cell: PatCell<'_>, ty: &Type) -> bool {
    match cell {
        PatCell::Wild => true,
        PatCell::Pat(MatchPattern::Wildcard(_)) => true,
        PatCell::Pat(MatchPattern::Binding(_)) => !matches!(ty, Type::Optional(_)),
        _ => false,
    }
}

type VariantSchema<'a> = (&'a str, Vec<Type>, Option<Vec<&'a str>>);

fn variant_schemas<'a>(ty: &'a Type, enums: &'a EnumMap) -> Option<Vec<VariantSchema<'a>>> {
    match ty {
        Type::ExitReason => Some(
            EXIT_REASON_VARIANTS
                .iter()
                .map(|&name| {
                    let fields = if name == "Fault" {
                        vec![Type::String]
                    } else {
                        Vec::new()
                    };
                    (name, fields, None)
                })
                .collect(),
        ),
        Type::Reply(inner) => Some(
            REPLY_VARIANTS
                .iter()
                .map(|&name| {
                    let fields = match name {
                        "Ok" => vec![(**inner).clone()],
                        "Failed" => vec![Type::ExitReason],
                        _ => Vec::new(),
                    };
                    (name, fields, None)
                })
                .collect(),
        ),
        Type::Enum(name) => {
            let entry = enums.get(name)?;
            if entry.variants.is_empty() {
                return None;
            }
            Some(
                entry
                    .variants
                    .iter()
                    .map(|v| match &v.fields {
                        EnumVariantFieldsSchema::Unit => (v.name.as_str(), Vec::new(), None),
                        EnumVariantFieldsSchema::Tuple(ts) => (v.name.as_str(), ts.clone(), None),
                        EnumVariantFieldsSchema::Named(fs) => (
                            v.name.as_str(),
                            fs.iter().map(|(_, t)| t.clone()).collect(),
                            Some(fs.iter().map(|(n, _)| n.as_str()).collect()),
                        ),
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

fn specialize_enum_row<'p>(
    row: &[PatCell<'p>],
    ty: &Type,
    variant_name: &str,
    field_count: usize,
    named_fields: Option<&[&str]>,
) -> Option<Vec<PatCell<'p>>> {
    if is_wild_for(row[0], ty) {
        let mut next = Vec::with_capacity(field_count + row.len() - 1);
        next.resize(field_count, PatCell::Wild);
        next.extend_from_slice(&row[1..]);
        return Some(next);
    }
    let PatCell::Pat(MatchPattern::EnumVariant { variant, args, .. }) = row[0] else {
        return None;
    };
    if variant.text != variant_name {
        return None;
    }
    let mut next = Vec::with_capacity(field_count + row.len() - 1);
    match args {
        EnumPatternArgs::Unit if field_count == 0 => {}
        EnumPatternArgs::Tuple(pats) if pats.len() == field_count => {
            for p in pats {
                next.push(PatCell::Pat(p));
            }
        }
        EnumPatternArgs::Named(fields) => {
            let schema_names = named_fields?;
            for &fname in schema_names {
                if let Some((_, p)) = fields.iter().find(|(n, _)| n.text == fname) {
                    next.push(PatCell::Pat(p));
                } else {
                    next.push(PatCell::Wild);
                }
            }
        }
        _ => return None,
    }
    next.extend_from_slice(&row[1..]);
    Some(next)
}

fn matrix_is_exhaustive<'p>(
    rows: &[Vec<PatCell<'p>>],
    types: &[Type],
    enums: &EnumMap,
    depth: usize,
) -> bool {
    if rows.is_empty() {
        return false;
    }
    if types.is_empty() {
        return true;
    }
    if depth > 32 {
        return false;
    }
    let ty = &types[0];
    let rest_types = &types[1..];
    match ty {
        Type::Bool => [true, false].iter().all(|&b| {
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty)
                        || matches!(r[0], PatCell::Pat(MatchPattern::Boolean(v, _)) if *v == b)
                })
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_is_exhaustive(&sub, rest_types, enums, depth + 1)
        }),
        Type::List(_) | Type::EmptyList => {
            let empty_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty)
                        || matches!(r[0], PatCell::Pat(MatchPattern::EmptyList(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            let cons_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty)
                        || matches!(r[0], PatCell::Pat(MatchPattern::ConsList { .. }))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_is_exhaustive(&empty_sub, rest_types, enums, depth + 1)
                && matrix_is_exhaustive(&cons_sub, rest_types, enums, depth + 1)
        }
        Type::Optional(_) => {
            let null_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty) || matches!(r[0], PatCell::Pat(MatchPattern::Null(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            let non_null_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty) || matches!(r[0], PatCell::Pat(MatchPattern::Binding(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_is_exhaustive(&null_sub, rest_types, enums, depth + 1)
                && matrix_is_exhaustive(&non_null_sub, rest_types, enums, depth + 1)
        }
        Type::Enum(_) | Type::Reply(_) | Type::ExitReason => {
            let Some(variants) = variant_schemas(ty, enums) else {
                return false;
            };
            variants.iter().all(|(vname, field_tys, named_fields)| {
                let sub: Vec<_> = rows
                    .iter()
                    .filter_map(|r| {
                        specialize_enum_row(r, ty, vname, field_tys.len(), named_fields.as_deref())
                    })
                    .collect();
                let mut sub_types = Vec::with_capacity(field_tys.len() + rest_types.len());
                sub_types.extend(field_tys.iter().cloned());
                sub_types.extend(rest_types.iter().cloned());
                matrix_is_exhaustive(&sub, &sub_types, enums, depth + 1)
            })
        }
        _ => {
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| is_wild_for(r[0], ty))
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_is_exhaustive(&sub, rest_types, enums, depth + 1)
        }
    }
}

pub(super) fn patterns_cover_type(
    patterns: &[&MatchPattern],
    scrutinee_ty: &Type,
    enums: &EnumMap,
) -> bool {
    let rows: Vec<Vec<PatCell<'_>>> = patterns.iter().map(|&p| vec![PatCell::Pat(p)]).collect();
    matrix_is_exhaustive(&rows, std::slice::from_ref(scrutinee_ty), enums, 0)
}

#[cfg(test)]
mod tests {
    use crate::analyze;

    #[test]
    fn deeply_nested_and_multi_payload_exhaustive_matches_are_accepted() {
        let src = r#"
enum C { X, Y }
enum B { W(C), Z }
enum A { T(B), U }
enum Outer2 { Wrap2(int, C), None }

actor MatchTest {
  state v = 0

  on check_deep(a: A) -> int {
    match a {
      A::T(B::W(C::X)) => 1,
      A::T(B::W(C::Y)) => 2,
      A::T(B::Z) => 3,
      A::U => 4,
    }
  }

  on check_multi(o: Outer2) -> int {
    match o {
      Outer2::Wrap2(n, C::X) => n + 1,
      Outer2::Wrap2(n, C::Y) => n + 2,
      Outer2::None => 0,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn missing_deep_or_multi_payload_branch_is_still_rejected() {
        let src = r#"
enum C { X, Y }
enum B { W(C), Z }
enum A { T(B), U }

actor MatchTest {
  state v = 0

  on check_missing(a: A) -> int {
    match a {
      A::T(B::W(C::X)) => 1,
      A::T(B::Z) => 3,
      A::U => 4,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("non-exhaustive")),
            "expected non-exhaustive diagnostic, got: {:?}",
            analysis.diagnostics
        );
    }
}
