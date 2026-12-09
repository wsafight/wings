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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PatternCoverage {
    Exhaustive,
    NonExhaustive,
    /// The analysis budget was exhausted. This must not be reported as a
    /// proven missing case or as proof that a later arm is unreachable.
    Unknown,
}

use PatternCoverage::{Exhaustive, NonExhaustive, Unknown};

fn combine_coverage(acc: PatternCoverage, next: PatternCoverage) -> PatternCoverage {
    match (acc, next) {
        (NonExhaustive, _) | (_, NonExhaustive) => NonExhaustive,
        (Unknown, _) | (_, Unknown) => Unknown,
        _ => Exhaustive,
    }
}

fn matrix_coverage<'p>(
    rows: &[Vec<PatCell<'p>>],
    types: &[Type],
    enums: &EnumMap,
    depth: usize,
) -> PatternCoverage {
    if rows.is_empty() {
        return NonExhaustive;
    }
    if types.is_empty() {
        return Exhaustive;
    }
    if depth > 32 {
        return Unknown;
    }
    let ty = &types[0];
    let rest_types = &types[1..];
    match ty {
        Type::Bool => {
            let mut coverage = Exhaustive;
            for b in [true, false] {
                let sub: Vec<_> = rows
                    .iter()
                    .filter(|r| {
                        is_wild_for(r[0], ty)
                            || matches!(r[0], PatCell::Pat(MatchPattern::Boolean(v, _)) if *v == b)
                    })
                    .map(|r| r[1..].to_vec())
                    .collect();
                coverage = combine_coverage(
                    coverage,
                    matrix_coverage(&sub, rest_types, enums, depth + 1),
                );
                if coverage == NonExhaustive {
                    break;
                }
            }
            coverage
        }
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
            combine_coverage(
                matrix_coverage(&empty_sub, rest_types, enums, depth + 1),
                matrix_coverage(&cons_sub, rest_types, enums, depth + 1),
            )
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
            combine_coverage(
                matrix_coverage(&null_sub, rest_types, enums, depth + 1),
                matrix_coverage(&non_null_sub, rest_types, enums, depth + 1),
            )
        }
        Type::Enum(_) | Type::Reply(_) | Type::ExitReason => {
            let Some(variants) = variant_schemas(ty, enums) else {
                return NonExhaustive;
            };
            let mut coverage = Exhaustive;
            for (vname, field_tys, named_fields) in variants {
                let sub: Vec<_> = rows
                    .iter()
                    .filter_map(|r| {
                        specialize_enum_row(r, ty, vname, field_tys.len(), named_fields.as_deref())
                    })
                    .collect();
                let mut sub_types = Vec::with_capacity(field_tys.len() + rest_types.len());
                sub_types.extend(field_tys.iter().cloned());
                sub_types.extend(rest_types.iter().cloned());
                coverage = combine_coverage(
                    coverage,
                    matrix_coverage(&sub, &sub_types, enums, depth + 1),
                );
                if coverage == NonExhaustive {
                    break;
                }
            }
            coverage
        }
        Type::Null => {
            // The null type has exactly one inhabitant, so an explicit `null`
            // pattern covers it completely, just like a wildcard or binding.
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty) || matches!(r[0], PatCell::Pat(MatchPattern::Null(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_coverage(&sub, rest_types, enums, depth + 1)
        }
        _ => {
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| is_wild_for(r[0], ty))
                .map(|r| r[1..].to_vec())
                .collect();
            matrix_coverage(&sub, rest_types, enums, depth + 1)
        }
    }
}

pub(super) fn patterns_coverage(
    patterns: &[&MatchPattern],
    scrutinee_ty: &Type,
    enums: &EnumMap,
) -> PatternCoverage {
    let rows: Vec<Vec<PatCell<'_>>> = patterns.iter().map(|&p| vec![PatCell::Pat(p)]).collect();
    matrix_coverage(&rows, std::slice::from_ref(scrutinee_ty), enums, 0)
}

/// Returns the first exhaustive-prefix length when at least one trailing arm
/// is unreachable. Coverage is monotonic as rows are added, so binary search
/// avoids re-running the matrix for every arm in an ordinary exhaustive match.
pub(super) fn unreachable_after_prefix(
    patterns: &[&MatchPattern],
    scrutinee_ty: &Type,
    enums: &EnumMap,
) -> Option<usize> {
    let mut low = 0;
    let mut high = patterns.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if patterns_coverage(&patterns[..middle], scrutinee_ty, enums) == Exhaustive {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    (low < patterns.len()).then_some(low)
}

#[cfg(test)]
mod tests {
    use crate::analyze;

    #[test]
    fn explicit_null_arm_exhausts_null_scrutinee() {
        let src = r#"
actor NullTest {
  on f -> int {
    match null {
      null => 0,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis.diagnostics.is_empty(),
            "explicit null arm must exhaust a null scrutinee: {:?}",
            analysis.diagnostics
        );

        let trailing = r#"
fn g -> int {
  match null {
    null => 0,
    null => 1,
  }
}
"#;
        let analysis = analyze(trailing);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("unreachable")),
            "duplicate null arm must be unreachable: {:?}",
            analysis.diagnostics
        );
    }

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
    fn deep_match_budget_unknown_does_not_hide_a_definitely_empty_variant() {
        const DEPTH: usize = 32;

        fn deep_source(last_variants: &str) -> String {
            let mut src = String::new();
            src.push_str(&format!("enum E{} {{ {last_variants} }}\n", DEPTH - 1));
            for idx in (0..DEPTH - 1).rev() {
                src.push_str(&format!("enum E{idx} {{ Wrap(E{}, int) }}\n", idx + 1));
            }
            src.push_str("fn check(v: E0) -> int { match v { ");
            for idx in 0..DEPTH - 1 {
                src.push_str(&format!("E{idx}::Wrap("));
            }
            src.push_str(&format!("E{}::End", DEPTH - 1));
            for _ in 0..DEPTH - 1 {
                src.push_str(", _)");
            }
            src.push_str(" => 1, } }");
            src
        }

        let exhaustive = analyze(&deep_source("End"));
        assert!(
            exhaustive.diagnostics.is_empty(),
            "deep exhaustive match was rejected: {:?}",
            exhaustive.diagnostics
        );

        let missing = analyze(&deep_source("End, Missing"));
        assert!(
            missing
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("non-exhaustive")),
            "empty deep variant must remain definitely missing: {:?}",
            missing.diagnostics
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

    #[test]
    fn nested_duplicates_and_trailing_arms_after_full_coverage_are_unreachable() {
        let src = r#"
enum E { A(int), B }

fn duplicate(v: E) -> int {
  match v {
    E::A(1) => 1,
    E::A(1) => 2,
    _ => 0,
  }
}

fn trailing(v: E) -> int {
  match v {
    E::A(1) => 1,
    E::A(n) => n,
    E::B => 0,
    E::A(2) => 3,
  }
}
"#;
        let analysis = analyze(src);
        let unreachable: Vec<_> = analysis
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "T005" && diagnostic.message.contains("unreachable")
            })
            .collect();
        assert_eq!(
            unreachable.len(),
            2,
            "expected one diagnostic in each match: {:?}",
            analysis.diagnostics
        );
    }
}
