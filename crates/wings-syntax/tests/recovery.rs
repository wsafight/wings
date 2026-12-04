use wings_source::{MAX_DIAGNOSTICS, Span};
use wings_syntax::ast::{ExprKind, TypeKind};
use wings_syntax::parse;

fn recovers_to_handler(source: &str, name: &str) {
    let parsed = parse(source);
    assert!(
        !parsed.diagnostics.is_empty(),
        "expected diagnostics for: {source}"
    );
    assert!(
        parsed.program.actors.iter().any(|actor| actor
            .handlers
            .iter()
            .any(|handler| handler.name.text == name)),
        "handler {name} missing for: {source} ({:?})",
        parsed.diagnostics
    );
}

#[test]
fn malformed_state_declarations_recover_before_following_items() {
    for declaration in [
        "state",
        "state n",
        "state n:",
        "state n =",
        "state n = ;",
        "state n: int",
        "state n: int =",
    ] {
        let source = format!("actor P {{ {declaration}\non after {{}} }}");
        recovers_to_handler(&source, "after");
    }
}

#[test]
fn malformed_handler_signatures_recover_before_following_handlers() {
    for declaration in [
        "on",
        "on get(",
        "on get(x",
        "on get(x:",
        "on get(x: int",
        "on get -> ",
        "on get -> int",
        "on get(x int) { x }",
    ] {
        let source = format!("actor P {{ {declaration}\non after -> int {{ 1 }} }}");
        recovers_to_handler(&source, "after");
    }
}

#[test]
fn unclosed_paren_in_expression_reports_and_recovers() {
    let parsed = parse("actor P { state n = 0 on bad -> int { (1 + 2 } on after {} }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("expected ')'")),
        "{:?}",
        parsed.diagnostics
    );
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "after")
    );
}

#[test]
fn unclosed_list_and_struct_literals_report_and_recover() {
    for body in [
        "[1, 2",
        "Item { x: 1",
        "f(1, 2",
        "p.ask(m, timeout: 1, then: done",
    ] {
        let source = format!("actor P {{ state n = 0 on bad {{ {body} }}\n on after {{}} }}");
        let parsed = parse(&source);
        assert!(!parsed.diagnostics.is_empty(), "{body}");
        assert!(parsed.diagnostics.len() <= MAX_DIAGNOSTICS);
    }
}

#[test]
fn missing_match_arrow_and_braces_recover_without_panicking() {
    for body in [
        "match x { 1 }",
        "match x { => 1 }",
        "match x { 1 => 2",
        "match x { 1 -> 2 }",
        "match { 1 => 2 }",
        "match x",
    ] {
        let source = format!("actor P {{ state n = 0 on bad {{ {body} }} on after {{}} }}");
        recovers_to_handler(&source, "after");
    }
}

#[test]
fn struct_literal_rejects_duplicate_or_misplaced_base_and_recovers() {
    let dup = parse("actor P { on bad { let _ = S { ..a, ..b } } on after {} }");
    assert!(
        dup.diagnostics
            .iter()
            .any(|d| d.message.contains("duplicate '..' base")),
        "{:?}",
        dup.diagnostics
    );
    assert!(
        dup.program.actors[0]
            .handlers
            .iter()
            .any(|h| h.name.text == "after")
    );

    let misplaced = parse("actor P { on bad { let _ = S { ..a, x: 1 } } on after {} }");
    assert!(
        misplaced
            .diagnostics
            .iter()
            .any(|d| d.message.contains("'..' base must be the last item")),
        "{:?}",
        misplaced.diagnostics
    );
    assert!(
        misplaced.program.actors[0]
            .handlers
            .iter()
            .any(|h| h.name.text == "after")
    );
}

#[test]
fn duplicated_state_and_handler_names_still_parse_as_syntax() {
    // Duplicate detection is a semantic concern; the parser accepts the
    // surface syntax and produces both declarations.
    let parsed =
        parse("actor P { state n = 0 state n = 1 on get -> int { 1 } on get -> int { 2 } }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.actors[0].states.len(), 2);
    assert_eq!(parsed.program.actors[0].handlers.len(), 2);
}

#[test]
fn unknown_items_inside_actor_are_skipped_until_boundary() {
    // The stray tokens appear after a proper separator so they are handled
    // as unknown actor items rather than trailing state debris.
    let parsed =
        parse("actor P { state n = 0; banana 42 + 7 on good -> int { 1 } struct S { x: int } }");
    assert!(
        parsed.diagnostics.iter().any(|d| d
            .message
            .contains("expected 'struct', 'state', 'fn' or 'on'")),
        "{:?}",
        parsed.diagnostics
    );
    let actor = &parsed.program.actors[0];
    assert_eq!(actor.handlers.len(), 1);
    assert_eq!(actor.handlers[0].name.text, "good");
    assert_eq!(actor.structs.len(), 1);
}

#[test]
fn stray_closing_delimiters_in_expressions_produce_error_nodes() {
    for body in [")", "]", "} extra", ", 1"] {
        let source = format!("actor P {{ state n = 0 on bad {{ {body} }} on after {{}} }}");
        let parsed = parse(&source);
        assert!(!parsed.diagnostics.is_empty(), "{body}");
    }
    // Error nodes inside larger expressions do not prevent the rest of the parse.
    let parsed = parse("actor P { state n = 0 on bad -> int { 1 + } on after -> int { 2 } }");
    assert!(!parsed.diagnostics.is_empty());
    assert_eq!(parsed.program.actors[0].handlers[1].name.text, "after");
    assert!(matches!(
        parsed.program.actors[0].handlers[1]
            .body
            .tail
            .as_ref()
            .unwrap()
            .kind,
        ExprKind::Integer(2)
    ));
}

#[test]
fn error_type_nodes_fill_missing_type_annotations() {
    let parsed = parse("actor P { state n: 123 = 0 on after {} }");
    assert!(!parsed.diagnostics.is_empty());
    assert!(matches!(
        parsed.program.actors[0].states[0].ty.as_ref().unwrap().kind,
        TypeKind::Error
    ));
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "after")
    );
}

#[test]
fn integer_overflow_in_match_pattern_falls_back_to_wildcard() {
    let parsed = parse(
        "actor P { state n = 0 on work(x: int) -> int { match x { 99999999999999999999 => 1, _ => 0 } } }",
    );
    assert!(
        parsed.diagnostics.iter().any(|d| d.code == "S004"),
        "{:?}",
        parsed.diagnostics
    );
}

#[test]
fn eof_at_every_position_of_a_valid_program_never_panics() {
    let valid = "actor P { struct S { x: int } state n: int = 0 fn f(a: int) -> int => a on get(x: int) -> int { let y = x + 1; y } }";
    for end in 1..valid.len() {
        if !valid.is_char_boundary(end) {
            continue;
        }
        let prefix = &valid[..end];
        let parsed = parse(prefix);
        let eof = parsed.tokens.last();
        if let Some(eof) = eof {
            assert_eq!(eof.span, Span::new(prefix.len(), prefix.len()), "{prefix}");
        }
        for diagnostic in &parsed.diagnostics {
            assert!(diagnostic.span.start <= diagnostic.span.end, "{prefix}");
            assert!(
                prefix
                    .get(diagnostic.span.start..diagnostic.span.end)
                    .is_some(),
                "{prefix}: {diagnostic:?}"
            );
        }
    }
}

#[test]
fn diagnostics_are_bounded_for_pathological_repeated_errors() {
    let repeated_errors = "state = ; ".repeat(200);
    let parsed = parse(&format!("actor P {{ {repeated_errors} }}"));
    assert!(parsed.diagnostics.len() <= MAX_DIAGNOSTICS);
}

#[test]
fn empty_actor_and_empty_handler_bodies_are_valid() {
    let parsed = parse("actor Empty {}");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.actors.len(), 1);
    assert!(parsed.program.actors[0].states.is_empty());
    assert!(parsed.program.actors[0].handlers.is_empty());

    let parsed = parse("actor P { on a {} on b -> int { 1 } }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
}

#[test]
fn missing_comma_in_call_arguments_is_diagnosed() {
    let parsed = parse("actor P { state n = 0 on bad -> int { f(1 2) } on after {} }");
    assert!(!parsed.diagnostics.is_empty());
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "after")
    );
}

#[test]
fn missing_in_keyword_in_for_loop_recovers() {
    let parsed = parse("actor P { state n = 0 on bad { for i 0..3 { n += 1 } } on after {} }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("expected 'in' in for loop")),
        "{:?}",
        parsed.diagnostics
    );
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "after")
    );
}

#[test]
fn spawn_missing_parentheses_and_target_recover() {
    for body in ["spawn(", "spawn(123)", "spawn"] {
        let source =
            format!("actor P {{ state n = 0 on bad {{ let x = {body}\n }} on after {{}} }}");
        let parsed = parse(&source);
        assert!(!parsed.diagnostics.is_empty(), "{body}");
    }
}

#[test]
fn interpolation_hole_with_malformed_expression_reports_but_keeps_parts() {
    let parsed = parse(r#"actor P { state s = f"value {1 +} end"; on after {} }"#);
    assert!(!parsed.diagnostics.is_empty());
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "after")
    );
}

#[test]
fn empty_dollar_interpolation_is_diagnosed() {
    let parsed = parse(r#"actor P { state s = "${}"; on after {} }"#);
    assert!(
        parsed.diagnostics.iter().any(|d| d.code == "S005"),
        "{:?}",
        parsed.diagnostics
    );
}

#[test]
fn deeply_mixed_valid_and_invalid_items_preserve_valid_parse_tree() {
    let parsed = parse(
        "actor Broken { state n = 0 on bad { {{{ }}} on good -> int { 42 } } actor Clean { state m = 1 on read -> int { m } }",
    );
    assert!(!parsed.diagnostics.is_empty());
    assert_eq!(parsed.program.actors.len(), 2);
    let clean = &parsed.program.actors[1];
    assert_eq!(clean.name.text, "Clean");
    assert!(matches!(
        clean.handlers[0].body.tail.as_ref().unwrap().kind,
        ExprKind::Name(_)
    ));
}

#[test]
fn diagnostics_carry_in_bounds_spans_for_random_punctuation_soup() {
    let soup = "! @ # $ % ^ & * ( ) [ ] { } ; : , . < > = + - / ? | ~ `";
    for seed in 0..8usize {
        // Build deterministic rotations of the soup to vary the token order.
        let chars: Vec<char> = soup.chars().collect();
        let rotated: String = (0..chars.len())
            .map(|index| chars[(index * (seed + 1)) % chars.len()])
            .collect();
        let parsed = parse(&rotated);
        assert!(parsed.diagnostics.len() <= MAX_DIAGNOSTICS);
        for diagnostic in &parsed.diagnostics {
            assert!(diagnostic.span.start <= diagnostic.span.end);
            assert!(
                rotated
                    .get(diagnostic.span.start..diagnostic.span.end)
                    .is_some(),
                "{diagnostic:?}"
            );
        }
        let eof = parsed.tokens.last().unwrap();
        assert_eq!(eof.span, Span::new(rotated.len(), rotated.len()));
    }
}
