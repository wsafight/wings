use wings_syntax::ast::{EnumPatternArgs, EnumVariantFields, ExprKind, MatchPattern, TypeKind};
use wings_syntax::parse;

fn parsed(text: &str) -> wings_syntax::Parse {
    let result = parse(text);
    assert!(
        result.diagnostics.is_empty(),
        "{text}: {:?}",
        result.diagnostics
    );
    result
}

fn match_arms(text: &str) -> Vec<wings_syntax::ast::MatchArm> {
    let parsed = parsed(&format!(
        "actor P {{ state n = 0; on work(x: int) -> int {{ match x {{ {text} }} }} }}"
    ));
    let ExprKind::Match { arms, .. } = &parsed.program.actors[0].handlers[0]
        .body
        .tail
        .as_ref()
        .unwrap()
        .kind
    else {
        panic!("expected match")
    };
    arms.clone()
}

#[test]
fn enum_variants_cover_unit_tuple_and_named_field_forms() {
    let result = parsed("enum Status { Ready, Waiting(int, str), Failed(code: int, msg: str) }");
    let decl = &result.program.enums[0];
    assert_eq!(decl.name.text, "Status");
    assert!(!decl.is_pub);
    assert_eq!(decl.variants.len(), 3);
    assert!(matches!(decl.variants[0].fields, EnumVariantFields::Unit));
    let EnumVariantFields::Tuple(types) = &decl.variants[1].fields else {
        panic!("expected tuple variant")
    };
    assert_eq!(types.len(), 2);
    assert!(matches!(types[0].kind, TypeKind::Named(ref name) if name.text == "int"));
    assert!(matches!(types[1].kind, TypeKind::Named(ref name) if name.text == "str"));
    let EnumVariantFields::Named(fields) = &decl.variants[2].fields else {
        panic!("expected named variant")
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].name.text, "code");
    assert_eq!(fields[1].name.text, "msg");
}

#[test]
fn empty_tuple_parentheses_parse_as_empty_tuple_variant() {
    let result = parsed("enum E { A() }");
    let EnumVariantFields::Tuple(types) = &result.program.enums[0].variants[0].fields else {
        panic!("expected tuple variant")
    };
    assert!(types.is_empty());
}

#[test]
fn enum_variants_separate_by_comma_or_newline() {
    let result = parsed("enum E { A, B, C\nD }");
    assert_eq!(result.program.enums[0].variants.len(), 4);
    let names: Vec<_> = result.program.enums[0]
        .variants
        .iter()
        .map(|variant| variant.name.text.as_str())
        .collect();
    assert_eq!(names, vec!["A", "B", "C", "D"]);
    // Stray separators before a variant are skipped without a diagnostic.
    let result = parsed("enum E { , ; A }");
    assert_eq!(result.program.enums[0].variants.len(), 1);
    // A semicolon directly after a variant is not a valid separator.
    let with_error = parse("enum E { A; B }");
    assert!(
        with_error
            .diagnostics
            .iter()
            .any(|d| d.message == "expected ',' or newline after enum variant"),
        "{:?}",
        with_error.diagnostics
    );
    assert_eq!(with_error.program.enums[0].variants.len(), 2);
}

#[test]
fn pub_enum_at_top_level_marks_declaration_as_public() {
    let result = parsed("pub enum Status { Ready } actor P { state n = 0 }");
    assert!(result.program.enums[0].is_pub);
    // Actor-local enums are never public.
    let result = parsed("actor P { enum Inner { A } state n = 0 }");
    assert!(!result.program.actors[0].enums[0].is_pub);
    assert_eq!(result.program.actors[0].enums[0].name.text, "Inner");
}

#[test]
fn enum_variant_spans_cover_names_and_field_lists() {
    let text = "enum E { A, B(int) }";
    let result = parsed(text);
    let decl = &result.program.enums[0];
    assert_eq!(&text[decl.span.start..decl.span.end], text);
    let first = &decl.variants[0];
    assert_eq!(&text[first.span.start..first.span.end], "A");
    let second = &decl.variants[1];
    assert_eq!(&text[second.span.start..second.span.end], "B(int)");
}

#[test]
fn enum_expressions_cover_path_static_and_named_static_calls() {
    for (text, expect_path) in [
        ("Status::Ready", true),
        ("Status::Waiting(1, \"x\")", false),
        ("Shape::Circle(radius: 2)", false),
    ] {
        let result = parsed(&format!(
            "enum Status {{ Ready, Waiting(int, str) }} enum Shape {{ Circle(radius: int) }} actor P {{ state n = 0; on get -> int {{ let v = {text}; 1 }} }}"
        ));
        let wings_syntax::ast::Statement::Let { value, .. } =
            &result.program.actors[0].handlers[0].body.statements[0]
        else {
            panic!("expected let")
        };
        if expect_path {
            let ExprKind::Path { namespace, member } = &value.kind else {
                panic!("expected path, got {:?}", value.kind)
            };
            assert_eq!(namespace.text, "Status");
            assert_eq!(member.text, "Ready");
        }
    }
    // Named static call keeps field order with explicit `name: value` pairs.
    let result = parsed(
        "enum Shape { Circle(radius: int) } actor P { state n = 0; on get(radius: int) -> int { let v = Shape::Circle(radius: radius); 1 } }",
    );
    let wings_syntax::ast::Statement::Let { value, .. } =
        &result.program.actors[0].handlers[0].body.statements[0]
    else {
        panic!("expected let")
    };
    let ExprKind::NamedStaticCall { fields, .. } = &value.kind else {
        panic!("expected named static call, got {:?}", value.kind)
    };
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].0.text, "radius");
    assert!(matches!(fields[0].1.kind, ExprKind::Name(ref n) if n.text == "radius"));
    // Without `name:` the same parentheses parse as positional tuple arguments.
    let result = parsed(
        "enum Shape { Circle(radius: int) } actor P { state n = 0; on get(radius: int) -> int { let v = Shape::Circle(radius); 1 } }",
    );
    let wings_syntax::ast::Statement::Let { value, .. } =
        &result.program.actors[0].handlers[0].body.statements[0]
    else {
        panic!("expected let")
    };
    assert!(matches!(value.kind, ExprKind::StaticCall { .. }));
}

#[test]
fn enum_match_patterns_cover_unit_tuple_named_and_nested_forms() {
    let arms = match_arms(
        "Status::Ready => 0,
         Status::Waiting(n, _) => n,
         Status::Failed(code: c, msg: _) => c,
         Wrap::Inner(Status::Ready) => 9",
    );
    assert_eq!(arms.len(), 4);

    let MatchPattern::EnumVariant {
        enum_name,
        variant,
        args,
        ..
    } = &arms[0].pattern
    else {
        panic!("expected enum variant pattern")
    };
    assert_eq!(enum_name.text, "Status");
    assert_eq!(variant.text, "Ready");
    assert!(matches!(args, EnumPatternArgs::Unit));

    let MatchPattern::EnumVariant { args, .. } = &arms[1].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Tuple(bindings) = args else {
        panic!("expected tuple args")
    };
    assert_eq!(bindings.len(), 2);
    assert!(matches!(&bindings[0], MatchPattern::Binding(n) if n.text == "n"));
    assert!(matches!(bindings[1], MatchPattern::Wildcard(_)));

    let MatchPattern::EnumVariant { args, .. } = &arms[2].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Named(fields) = args else {
        panic!("expected named args")
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].0.text, "code");
    assert!(matches!(&fields[0].1, MatchPattern::Binding(n) if n.text == "c"));
    assert!(matches!(fields[1].1, MatchPattern::Wildcard(_)));

    let MatchPattern::EnumVariant { args, .. } = &arms[3].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Tuple(bindings) = args else {
        panic!("expected tuple args")
    };
    assert!(matches!(bindings[0], MatchPattern::EnumVariant { .. }));
}

#[test]
fn enum_pattern_named_fields_require_explicit_colon_patterns() {
    // `Status::Failed(code)` without a colon is a positional tuple binding,
    // not a named-field shorthand.
    let arms = match_arms("Status::Failed(code) => 1");
    let MatchPattern::EnumVariant { args, .. } = &arms[0].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Tuple(bindings) = args else {
        panic!("expected tuple args")
    };
    assert_eq!(bindings.len(), 1);
    assert!(matches!(&bindings[0], MatchPattern::Binding(n) if n.text == "code"));
    // Nested patterns may appear after the colon in named positions.
    let arms = match_arms("Wrap::Inner(inner: Status::Ready) => 1");
    let MatchPattern::EnumVariant { args, .. } = &arms[0].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Named(fields) = args else {
        panic!("expected named args")
    };
    assert!(matches!(fields[0].1, MatchPattern::EnumVariant { .. }));
}

#[test]
fn enum_pattern_empty_parentheses_parse_as_empty_tuple_args() {
    let arms = match_arms("Status::Ready() => 1");
    let MatchPattern::EnumVariant { args, .. } = &arms[0].pattern else {
        panic!("expected enum variant pattern")
    };
    let EnumPatternArgs::Tuple(bindings) = args else {
        panic!("expected tuple args")
    };
    assert!(bindings.is_empty());
}

#[test]
fn malformed_enum_variants_diagnose_and_recover() {
    let parsed = parse("enum E { A(int str) B } actor P { state n = 0 }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("expected ',' or ')' after variant type")),
        "{:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.program.actors.len(), 1);
}

#[test]
fn import_declarations_capture_decoded_path_and_items() {
    let result = parsed("import \"lib/types\" { Item, Status }\nactor P { state n = 0 }");
    let import = &result.program.imports[0];
    assert_eq!(import.path, "lib/types");
    let items: Vec<_> = import.items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(items, vec!["Item", "Status"]);
    assert_eq!(result.program.actors.len(), 1);
}

#[test]
fn import_items_separate_by_comma_or_newline_and_escape_in_path_decodes() {
    let result = parsed("import \"a\\nb\" { X\nY, } actor P { state n = 0 }");
    let import = &result.program.imports[0];
    assert_eq!(import.path, "a\nb");
    assert_eq!(import.items.len(), 2);
}

#[test]
fn empty_import_list_is_diagnosed() {
    let parsed = parse("import \"lib\" {} actor P { state n = 0 }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message == "import list cannot be empty"),
        "{:?}",
        parsed.diagnostics
    );
    // The following actor still parses.
    assert_eq!(parsed.program.actors.len(), 1);
}

#[test]
fn malformed_imports_diagnose_and_recover_before_actors() {
    for (text, message) in [
        (
            "import lib { X }",
            "expected module path string after 'import'",
        ),
        ("import \"lib\" X", "expected '{' after import path"),
    ] {
        let parsed = parse(&format!("{text} actor P {{ state n = 0 }}"));
        assert!(
            parsed.diagnostics.iter().any(|d| d.message == message),
            "{text}: {:?}",
            parsed.diagnostics
        );
    }
}

#[test]
fn pub_actor_pub_struct_and_pub_fn_are_marked_public() {
    let result =
        parsed("pub actor W { state n = 0 } pub struct S { x: int } pub fn helper() -> int => 1");
    assert!(result.program.actors[0].is_pub);
    assert!(result.program.structs[0].is_pub);
    assert!(result.program.functions[0].is_pub);
    assert_eq!(result.program.functions[0].name.text, "helper");
}

#[test]
fn pub_before_invalid_item_is_diagnosed() {
    let parsed = parse("pub state n = 0 actor P { state n = 0 }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message == "expected 'actor', 'struct', 'enum' or 'fn' after 'pub'"),
        "{:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.program.actors.len(), 1);
}
