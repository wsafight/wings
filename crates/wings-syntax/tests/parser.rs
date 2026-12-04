use wings_syntax::ast::{
    BinaryOperator, Expr, ExprKind, InterpolatedPart, MatchPattern, Statement, TypeKind,
};
use wings_syntax::parse;

fn expression(text: &str) -> Expr {
    let parsed = parse(&format!(
        "actor P {{ state n = 0; on get -> int {{ {text} }} }}"
    ));
    assert!(
        parsed.diagnostics.is_empty(),
        "{text}: {:?}",
        parsed.diagnostics
    );
    *parsed.program.actors[0].handlers[0]
        .body
        .tail
        .clone()
        .unwrap()
}

fn shape(expression: &Expr) -> String {
    match &expression.kind {
        ExprKind::Integer(value) => value.to_string(),
        ExprKind::Name(name) => name.text.clone(),
        ExprKind::Negate(value) => format!("(-{})", shape(value)),
        ExprKind::Not(value) => format!("(!{})", shape(value)),
        ExprKind::Call { callee, arguments } => {
            let args: Vec<_> = arguments.iter().map(shape).collect();
            format!("{}({})", callee.text, args.join(", "))
        }
        ExprKind::Field { value, name } => format!("{}.{}", shape(value), name.text),
        ExprKind::Binary {
            operator,
            left,
            right,
        } => {
            let operator = match operator {
                BinaryOperator::Add => "+",
                BinaryOperator::Subtract => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::Divide => "/",
                BinaryOperator::Remainder => "%",
                BinaryOperator::Equal => "==",
                BinaryOperator::NotEqual => "!=",
                BinaryOperator::Less => "<",
                BinaryOperator::LessEqual => "<=",
                BinaryOperator::Greater => ">",
                BinaryOperator::GreaterEqual => ">=",
                BinaryOperator::And => "&&",
                BinaryOperator::Or => "||",
            };
            format!("({} {operator} {})", shape(left), shape(right))
        }
        other => panic!("unexpected expression {other:?}"),
    }
}

#[test]
fn comparison_and_equality_operators_share_one_precedence_level() {
    for (text, expected) in [
        ("1 < 2", "(1 < 2)"),
        ("1 <= 2", "(1 <= 2)"),
        ("1 > 2", "(1 > 2)"),
        ("1 >= 2", "(1 >= 2)"),
        ("1 == 2", "(1 == 2)"),
        ("1 != 2", "(1 != 2)"),
        ("a == b != c", "((a == b) != c)"),
        ("1 + 2 < 3 + 4", "((1 + 2) < (3 + 4))"),
        ("a < b == c > d", "(((a < b) == c) > d)"),
        ("x * y >= a - b", "((x * y) >= (a - b))"),
    ] {
        assert_eq!(shape(&expression(text)), expected, "{text}");
    }
}

#[test]
fn logical_operators_are_left_associative_and_and_binds_tighter() {
    for (text, expected) in [
        ("a || b || c", "((a || b) || c)"),
        ("a && b && c", "((a && b) && c)"),
        ("a || b && c", "(a || (b && c))"),
        ("a && b || c && d", "((a && b) || (c && d))"),
        (
            "1 == 1 && 2 == 2 || 3 == 3",
            "(((1 == 1) && (2 == 2)) || (3 == 3))",
        ),
    ] {
        assert_eq!(shape(&expression(text)), expected, "{text}");
    }
}

#[test]
fn unary_operators_compose_with_expected_binding_power() {
    for (text, expected) in [
        ("!!x", "(!(!x))"),
        ("!x == y", "((!x) == y)"),
        ("!x.y", "(!x.y)"),
        ("-x + -y", "((-x) + (-y))"),
        ("-x * -y", "((-x) * (-y))"),
    ] {
        assert_eq!(shape(&expression(text)), expected, "{text}");
    }
    // Doubled unary minus nests rather than folding, since the integer
    // fast path only applies to a single `-` directly before digits.
    let ExprKind::Negate(inner) = &expression("--x").kind else {
        panic!("expected negate")
    };
    assert!(matches!(inner.kind, ExprKind::Negate(_)));
}

#[test]
fn negative_integer_literals_fold_only_without_postfix() {
    let expr = expression("-42");
    assert!(matches!(expr.kind, ExprKind::Integer(-42)));
    // `-5.x` avoids the fold: the minus applies to the whole field access.
    let ExprKind::Negate(inner) = &expression("-n.field").kind else {
        panic!("expected negate")
    };
    assert!(matches!(inner.kind, ExprKind::Field { .. }));
}

#[test]
fn boolean_null_unit_and_self_literals_parse_to_their_kinds() {
    assert!(matches!(expression("true").kind, ExprKind::Boolean(true)));
    assert!(matches!(expression("false").kind, ExprKind::Boolean(false)));
    assert!(matches!(expression("null").kind, ExprKind::Null));
    assert!(matches!(expression("()").kind, ExprKind::Unit));
    assert!(matches!(expression("self").kind, ExprKind::SelfPid));
    // Keywords used as expressions keep their literal meaning even in call position.
    let expr = expression("(true)");
    assert!(matches!(expr.kind, ExprKind::Boolean(true)));
}

#[test]
fn list_literals_support_empty_trailing_comma_and_spread_tail() {
    let ExprKind::List { elements, tail } = expression("[]").kind else {
        panic!("expected list")
    };
    assert!(elements.is_empty() && tail.is_none());

    let ExprKind::List { elements, tail } = expression("[1, 2, 3]").kind else {
        panic!("expected list")
    };
    assert_eq!(elements.len(), 3);
    assert!(tail.is_none());

    let ExprKind::List { elements, tail } = expression("[1, 2,]").kind else {
        panic!("expected list")
    };
    assert_eq!(elements.len(), 2);
    assert!(tail.is_none());

    let ExprKind::List { elements, tail } = expression("[1, ..xs]").kind else {
        panic!("expected list")
    };
    assert_eq!(elements.len(), 1);
    assert!(matches!(tail.unwrap().kind, ExprKind::Name(_)));

    let ExprKind::List { elements, tail } = expression("[..xs]").kind else {
        panic!("expected list")
    };
    assert!(elements.is_empty());
    assert!(tail.is_some());
}

#[test]
fn struct_init_supports_colon_values_shorthand_and_functional_update() {
    let ExprKind::StructInit { name, base, fields } = expression("Point { x: 1, y: 2 }").kind
    else {
        panic!("expected struct init")
    };
    assert_eq!(name.text, "Point");
    assert!(base.is_none());
    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].0.text, "x");

    // Bare field names expand to a reference to a binding of the same name.
    let ExprKind::StructInit { fields, .. } = expression("Point { x, y: 2 }").kind else {
        panic!("expected struct init")
    };
    assert!(matches!(fields[0].1.kind, ExprKind::Name(_)));

    let ExprKind::StructInit { base, fields, .. } = expression("Point { x: 9, ..p }").kind else {
        panic!("expected struct init")
    };
    assert_eq!(fields.len(), 1);
    assert!(matches!(base.unwrap().kind, ExprKind::Name(_)));

    let ExprKind::StructInit { fields, base, .. } = expression("Point { ..p }").kind else {
        panic!("expected struct init")
    };
    assert!(fields.is_empty());
    assert!(base.is_some());

    // Trailing commas are accepted.
    let expr = expression("Point { x: 1, }");
    assert!(matches!(expr.kind, ExprKind::StructInit { .. }));
}

#[test]
fn lowercase_names_do_not_open_struct_literals() {
    // Struct literals require an uppercase leading character; lowercase
    // names stay plain references even when a brace follows.
    let expr = expression("point");
    assert!(matches!(expr.kind, ExprKind::Name(_)));
    // `point { x: 1 }` does not parse as a struct literal: the stray brace
    // is diagnosed rather than silently reinterpreted.
    let parsed = parse("actor P { state n = 0; on get -> int { point { x: 1 } } }");
    assert!(!parsed.diagnostics.is_empty());
}

#[test]
fn type_annotations_cover_named_unit_list_and_pid_forms() {
    let parsed = parse(
        "actor P { state a: int = 0\nstate b: () = ()\nstate c: [int] = []\nstate d: [[int]] = []\nstate e: pid = null\nstate f: pid<P> = null\nstate g: str = \"\"\nstate h: bytes = b\"\" }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let states = &parsed.program.actors[0].states;
    assert_eq!(states.len(), 8);
    assert!(matches!(
        states[0].ty.as_ref().unwrap().kind,
        TypeKind::Named(_)
    ));
    assert!(matches!(
        states[1].ty.as_ref().unwrap().kind,
        TypeKind::Unit
    ));
    assert!(matches!(
        states[2].ty.as_ref().unwrap().kind,
        TypeKind::List(_)
    ));
    let TypeKind::List(inner) = &states[3].ty.as_ref().unwrap().kind else {
        panic!("expected nested list type")
    };
    assert!(matches!(inner.kind, TypeKind::List(_)));
    assert!(
        matches!(states[4].ty.as_ref().unwrap().kind, TypeKind::Named(ref name) if name.text == "pid")
    );
    let TypeKind::ActorPid(actor) = &states[5].ty.as_ref().unwrap().kind else {
        panic!("expected pid<P>")
    };
    assert_eq!(actor.text, "P");
}

#[test]
fn malformed_types_recover_to_error_type_nodes() {
    for declaration in [
        "state a: = 0",
        "state a: [int = 0",
        "state a: pid<> = 0",
        "state a: pid<P = 0",
        "state a: ( = 0",
    ] {
        let parsed = parse(&format!("actor P {{ {declaration} on after {{}} }}"));
        assert!(!parsed.diagnostics.is_empty(), "{declaration}");
        assert!(
            parsed.program.actors[0]
                .handlers
                .iter()
                .any(|handler| handler.name.text == "after"),
            "{declaration}"
        );
    }
}

#[test]
fn let_bindings_accept_optional_type_annotations() {
    let parsed = parse(
        "actor P { state n = 0 on work { let a = 1\nlet b: int = 2\nlet c: [int] = [1]\na + b } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let body = &parsed.program.actors[0].handlers[0].body;
    let Statement::Let { name, ty, .. } = &body.statements[0] else {
        panic!("expected let")
    };
    assert_eq!(name.text, "a");
    assert!(ty.is_none());
    let Statement::Let { name, ty, .. } = &body.statements[1] else {
        panic!("expected let")
    };
    assert_eq!(name.text, "b");
    assert!(matches!(ty.as_ref().unwrap().kind, TypeKind::Named(_)));
}

#[test]
fn compound_assignments_map_to_their_binary_operators() {
    for (text, expected) in [
        ("n += 1", BinaryOperator::Add),
        ("n -= 1", BinaryOperator::Subtract),
        ("n *= 1", BinaryOperator::Multiply),
        ("n /= 1", BinaryOperator::Divide),
        ("n %= 1", BinaryOperator::Remainder),
    ] {
        let parsed = parse(&format!("actor P {{ state n = 0 on work {{ {text} }} }}"));
        assert!(
            parsed.diagnostics.is_empty(),
            "{text}: {:?}",
            parsed.diagnostics
        );
        let Statement::Assign {
            operator, target, ..
        } = &parsed.program.actors[0].handlers[0].body.statements[0]
        else {
            panic!("expected assign for {text}")
        };
        assert_eq!(*operator, Some(expected), "{text}");
        assert_eq!(target.base.text, "n");
        assert!(target.fields.is_empty());
    }
}

#[test]
fn plain_assignment_and_nested_field_targets_parse_cleanly() {
    let parsed = parse(
        "actor P { struct Inner { v: int } state n = 0 state rec = Inner { v: 0 } on work { n = 5\nrec.v = 2\nrec.v += 3 } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let statements = &parsed.program.actors[0].handlers[0].body.statements;
    assert_eq!(statements.len(), 3);
    let Statement::Assign {
        target, operator, ..
    } = &statements[0]
    else {
        panic!("expected assign")
    };
    assert!(operator.is_none());
    assert_eq!(target.base.text, "n");
    let Statement::Assign { target, .. } = &statements[1] else {
        panic!("expected assign")
    };
    assert_eq!(target.base.text, "rec");
    assert_eq!(target.fields.len(), 1);
    assert_eq!(target.fields[0].text, "v");
}

#[test]
fn invalid_assignment_target_is_diagnosed_but_does_not_panic() {
    let parsed = parse("actor P { state n = 0 on bad { n() = 5 } on good {} }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message == "invalid assignment target"),
        "{:?}",
        parsed.diagnostics
    );
    assert!(
        parsed.program.actors[0]
            .handlers
            .iter()
            .any(|handler| handler.name.text == "good")
    );
}

#[test]
fn if_else_if_chains_nest_in_the_else_branch() {
    let expr = expression("if a { 1 } else if b { 2 } else { 3 }");
    let ExprKind::If { else_branch, .. } = &expr.kind else {
        panic!("expected if")
    };
    let nested = else_branch.as_ref().unwrap().tail.as_ref().unwrap();
    let ExprKind::If {
        else_branch: inner_else,
        ..
    } = &nested.kind
    else {
        panic!("expected nested if")
    };
    assert!(inner_else.is_some());

    let expr = expression("if a { 1 }");
    let ExprKind::If {
        else_branch,
        then_branch,
        ..
    } = &expr.kind
    else {
        panic!("expected if")
    };
    assert!(else_branch.is_none());
    assert!(then_branch.tail.is_some());
}

#[test]
fn match_patterns_cover_every_form() {
    let parsed = parse(
        r#"actor P { state n = 0 on work(x: int) -> int {
            match x {
              _ => 0,
              null => 1,
              42 => 2,
              -7 => 3,
              true => 4,
              false => 5,
              "hit" => 6,
              [] => 7,
              [head, ..rest] => head,
            }
          } }"#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ExprKind::Match { arms, .. } = &parsed.program.actors[0].handlers[0]
        .body
        .tail
        .as_ref()
        .unwrap()
        .kind
    else {
        panic!("expected match")
    };
    assert_eq!(arms.len(), 9);
    assert!(matches!(arms[0].pattern, MatchPattern::Wildcard(_)));
    assert!(matches!(arms[1].pattern, MatchPattern::Null(_)));
    assert!(matches!(arms[2].pattern, MatchPattern::Integer(42, _)));
    assert!(matches!(arms[3].pattern, MatchPattern::Integer(-7, _)));
    assert!(matches!(arms[4].pattern, MatchPattern::Boolean(true, _)));
    assert!(matches!(arms[5].pattern, MatchPattern::Boolean(false, _)));
    assert!(matches!(arms[6].pattern, MatchPattern::String(ref s, _) if s == "hit"));
    assert!(matches!(arms[7].pattern, MatchPattern::EmptyList(_)));
    assert!(matches!(arms[8].pattern, MatchPattern::ConsList { .. }));
}

#[test]
fn match_arms_accept_block_bodies_and_braceless_expressions() {
    let parsed = parse(
        "actor P { state n = 0 on work(x: int) -> int { match x {\n1 => { n = 1; 10 }\n2 => 20,\n_ => { 30 }\n} } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let ExprKind::Match { arms, .. } = &parsed.program.actors[0].handlers[0]
        .body
        .tail
        .as_ref()
        .unwrap()
        .kind
    else {
        panic!("expected match")
    };
    assert_eq!(arms.len(), 3);
    assert_eq!(arms[0].body.statements.len(), 1);
    assert!(arms[0].body.tail.is_some());
    assert!(arms[1].body.statements.is_empty());
    assert!(arms[1].body.tail.is_some());
}

#[test]
fn spawn_with_and_without_actor_argument_parse_to_distinct_kinds() {
    let ExprKind::Spawn(target) = expression("spawn()").kind else {
        panic!("expected spawn")
    };
    assert!(target.is_none());
    let ExprKind::Spawn(target) = expression("spawn(Worker)").kind else {
        panic!("expected spawn")
    };
    assert_eq!(target.unwrap().text, "Worker");
}

#[test]
fn send_variants_cover_bare_arguments_and_self_targets() {
    let ExprKind::Send {
        message, arguments, ..
    } = expression("self ! ping").kind
    else {
        panic!("expected send")
    };
    assert_eq!(message.text, "ping");
    assert!(arguments.is_empty());

    let ExprKind::Send {
        target,
        message,
        arguments,
    } = expression("p ! notify(1, x + 1)").kind
    else {
        panic!("expected send")
    };
    assert!(matches!(target.kind, ExprKind::Name(_)));
    assert_eq!(message.text, "notify");
    assert_eq!(arguments.len(), 2);
}

#[test]
fn send_after_self_and_receiver_forms_parse_with_delay_and_arguments() {
    // Bare `send_after(delay, msg)` implicitly targets `self`.
    let ExprKind::SendAfter {
        target,
        delay,
        message,
        arguments,
    } = expression("send_after(100, tick(1))").kind
    else {
        panic!("expected send_after")
    };
    assert!(matches!(target.kind, ExprKind::SelfPid));
    assert!(matches!(delay.kind, ExprKind::Integer(100)));
    assert_eq!(message.text, "tick");
    assert_eq!(arguments.len(), 1);

    // Receiver form `target.send_after(delay, msg(args...))`.
    let ExprKind::SendAfter {
        target,
        message,
        arguments,
        ..
    } = expression("p.send_after(50, beat(1, 2))").kind
    else {
        panic!("expected send_after")
    };
    assert!(matches!(target.kind, ExprKind::Name(_)));
    assert_eq!(message.text, "beat");
    assert_eq!(arguments.len(), 2);
}

#[test]
fn monitor_function_and_method_forms_parse_to_the_same_kind() {
    let ExprKind::Monitor { target, handler } = expression("monitor(p, on_down)").kind else {
        panic!("expected monitor")
    };
    assert!(matches!(target.kind, ExprKind::Name(_)));
    assert_eq!(handler.text, "on_down");

    let ExprKind::Monitor { target, handler } = expression("p.monitor(on_down)").kind else {
        panic!("expected monitor")
    };
    assert!(matches!(target.kind, ExprKind::Name(_)));
    assert_eq!(handler.text, "on_down");
}

#[test]
fn ask_accepts_positional_labeled_and_reordered_timeout_then_arguments() {
    for text in [
        "p.ask(compute(7), timeout: 500, then: on_done)",
        "p.ask(compute(7), 500, on_done)",
        "p.ask(compute(7), then: on_done, timeout: 500)",
        "p.ask(compute, timeout: 500, then: on_done)",
    ] {
        let ExprKind::Ask {
            message,
            timeout,
            then,
            ..
        } = expression(text).kind
        else {
            panic!("expected ask for {text}")
        };
        assert_eq!(message.text, "compute", "{text}");
        assert!(matches!(timeout.kind, ExprKind::Integer(500)), "{text}");
        assert_eq!(then.text, "on_done", "{text}");
    }
}

#[test]
fn ask_reports_duplicate_unknown_and_missing_options() {
    for (text, fragment) in [
        (
            "p.ask(m, timeout: 1, timeout: 2, then: done)",
            "duplicate 'timeout'",
        ),
        (
            "p.ask(m, timeout: 1, then: done, then: other)",
            "duplicate 'then'",
        ),
        (
            "p.ask(m, timeout: 1, then: done, bogus: 3)",
            "unknown ask option",
        ),
        ("p.ask(m, then: done)", "ask requires 'timeout: <ms>'"),
        (
            "p.ask(m, timeout: 1)",
            "ask requires 'then: <reply_handler>'",
        ),
    ] {
        let parsed = parse(&format!(
            "actor P {{ state n = 0 on get {{ {text} }} on after {{}} }}"
        ));
        assert!(
            parsed
                .diagnostics
                .iter()
                .any(|d| d.message.contains(fragment)),
            "{text}: {:?}",
            parsed.diagnostics
        );
        assert!(
            parsed.program.actors[0]
                .handlers
                .iter()
                .any(|handler| handler.name.text == "after"),
            "{text}"
        );
    }
}

#[test]
fn static_calls_and_method_calls_have_distinct_kinds() {
    let ExprKind::StaticCall {
        namespace,
        method,
        arguments,
    } = expression("bytes::fill(3, 0)").kind
    else {
        panic!("expected static call")
    };
    assert_eq!(namespace.text, "bytes");
    assert_eq!(method.text, "fill");
    assert_eq!(arguments.len(), 2);

    let ExprKind::MethodCall {
        receiver,
        method,
        arguments,
    } = expression("value.text.len()").kind
    else {
        panic!("expected method call")
    };
    assert!(matches!(receiver.kind, ExprKind::Field { .. }));
    assert_eq!(method.text, "len");
    assert!(arguments.is_empty());
}

#[test]
fn call_expressions_accept_trailing_commas_and_nested_calls() {
    let expr = expression("f()");
    assert!(matches!(expr.kind, ExprKind::Call { .. }));
    let ExprKind::Call { arguments, .. } = expression("f(1, 2,)").kind else {
        panic!("expected call")
    };
    assert_eq!(arguments.len(), 2);
    assert_eq!(shape(&expression("f(g(1), h())")), "f(g(1), h())");
}

#[test]
fn pipe_chains_into_calls_and_rejects_non_call_targets() {
    assert_eq!(shape(&expression("x |> f")), "f(x)");
    assert_eq!(
        shape(&expression("x |> f(1) |> g(2, 3)")),
        "g(f(x, 1), 2, 3)"
    );
    for text in ["x |> 1", "x |> a.b"] {
        let parsed = parse(&format!(
            "actor P {{ state n = 0 on get {{ {text} }} on after {{}} }}"
        ));
        assert!(
            parsed.diagnostics.iter().any(|d| d
                .message
                .contains("expected function name or call after '|>'")),
            "{text}: {:?}",
            parsed.diagnostics
        );
    }
}

#[test]
fn for_loops_distinguish_exclusive_inclusive_and_list_iteration() {
    let parsed = parse(
        "actor P { state n = 0 on work { for i in 0..10 { n += i } for j in 0..=10 { n += j } for x in xs { n += x } } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let statements = &parsed.program.actors[0].handlers[0].body.statements;
    assert!(matches!(
        statements[0],
        Statement::ForRange {
            inclusive: false,
            ..
        }
    ));
    assert!(matches!(
        statements[1],
        Statement::ForRange {
            inclusive: true,
            ..
        }
    ));
    assert!(matches!(statements[2], Statement::ForList { .. }));
    let Statement::ForRange {
        binding,
        start,
        end,
        ..
    } = &statements[0]
    else {
        panic!("expected range")
    };
    assert_eq!(binding.text, "i");
    assert!(matches!(start.kind, ExprKind::Integer(0)));
    assert!(matches!(end.kind, ExprKind::Integer(10)));
}

#[test]
fn reply_handler_detection_requires_a_following_identifier() {
    let parsed = parse(
        "actor P { state n = 0 on reply done(id: req) { n = 1 } on reply(x: int) { n = x } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let handlers = &parsed.program.actors[0].handlers;
    assert!(handlers[0].is_reply);
    assert_eq!(handlers[0].name.text, "done");
    // `on reply(...)` parses as a plain handler named `reply`, since no
    // second identifier follows the word.
    assert!(!handlers[1].is_reply);
    assert_eq!(handlers[1].name.text, "reply");
}

#[test]
fn fat_arrow_bodies_distinguish_expression_tail_from_assignment() {
    let parsed = parse(
        "actor P { state n = 0 on set(x: int) => n = x on bump => n += 1 on read -> int => n }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let handlers = &parsed.program.actors[0].handlers;
    assert_eq!(handlers[0].body.statements.len(), 1);
    assert!(handlers[0].body.tail.is_none());
    let Statement::Assign { operator, .. } = &handlers[0].body.statements[0] else {
        panic!("expected assign")
    };
    assert!(operator.is_none());
    let Statement::Assign { operator, .. } = &handlers[1].body.statements[0] else {
        panic!("expected assign")
    };
    assert_eq!(*operator, Some(BinaryOperator::Add));
    assert!(handlers[2].body.statements.is_empty());
    assert!(handlers[2].body.tail.is_some());
}

#[test]
fn fat_arrow_bodies_accept_braced_blocks() {
    let parsed = parse("actor P { state n = 0 on work -> int => { let x = 1; x + n } }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let body = &parsed.program.actors[0].handlers[0].body;
    assert_eq!(body.statements.len(), 1);
    assert!(body.tail.is_some());
}

#[test]
fn handler_reply_type_forms_cover_omitted_unit_and_named() {
    let parsed = parse(
        "actor P { state n = 0 on a { n } on b -> () { n } on c -> int { 1 } on d -> [int] { [] } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let handlers = &parsed.program.actors[0].handlers;
    assert!(handlers[0].reply_type.is_none());
    assert!(matches!(
        handlers[1].reply_type.as_ref().unwrap().kind,
        TypeKind::Unit
    ));
    assert!(matches!(
        handlers[2].reply_type.as_ref().unwrap().kind,
        TypeKind::Named(_)
    ));
    assert!(matches!(
        handlers[3].reply_type.as_ref().unwrap().kind,
        TypeKind::List(_)
    ));
}

#[test]
fn top_level_structs_and_actor_local_structs_both_parse() {
    let parsed = parse(
        "struct Shared { a: int } actor P { struct Local { b: int } state n = 0 } actor Q { state m = 1 }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.structs.len(), 1);
    assert_eq!(parsed.program.structs[0].name.text, "Shared");
    assert_eq!(parsed.program.actors.len(), 2);
    assert_eq!(parsed.program.actors[0].structs.len(), 1);
    assert_eq!(parsed.program.actors[0].structs[0].name.text, "Local");
    assert!(parsed.program.actors[1].structs.is_empty());
}

#[test]
fn struct_fields_separate_by_comma_semicolon_or_newline() {
    let parsed = parse("struct A { a: int, b: int; c: int\nd: int } actor P { state n = 0 }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.structs[0].fields.len(), 4);
}

#[test]
fn interpolated_string_parts_cover_fstring_dollar_and_escape_forms() {
    let ExprKind::InterpolatedString(parts) = expression(r#"f"{a}{b}""#).kind else {
        panic!("expected interpolation")
    };
    assert_eq!(parts.len(), 2);
    assert!(
        parts
            .iter()
            .all(|part| matches!(part, InterpolatedPart::Expr(_)))
    );

    // An f-string without holes collapses to a plain string literal.
    let ExprKind::String(value) = expression(r#"f"plain""#).kind else {
        panic!("expected plain string")
    };
    assert_eq!(value, "plain");

    // `\$` escapes the dollar and suppresses interpolation in plain strings.
    let ExprKind::String(value) = expression(r#""\${not_a_hole}""#).kind else {
        panic!("expected plain string")
    };
    assert_eq!(value, "${not_a_hole}");

    // Interpolated expressions can themselves be non-trivial expressions.
    let ExprKind::InterpolatedString(parts) = expression(r#""total=${a + b * 2}""#).kind else {
        panic!("expected interpolation")
    };
    let InterpolatedPart::Expr(expr) = &parts[1] else {
        panic!("expected expression hole")
    };
    assert!(matches!(expr.kind, ExprKind::Binary { .. }));
}

#[test]
fn interpolation_holes_report_trailing_tokens() {
    let parsed = parse(r#"actor P { state n = f"{n 1}"; on after {} }"#);
    assert!(
        parsed.diagnostics.iter().any(|d| d
            .message
            .contains("unexpected tokens after interpolated expression")),
        "{:?}",
        parsed.diagnostics
    );
}

#[test]
fn byte_literal_escapes_cover_hex_and_standard_forms() {
    let ExprKind::Bytes(bytes) = expression(r#"b"\x41\x42\0\t\r""#).kind else {
        panic!("expected bytes")
    };
    assert_eq!(bytes, vec![0x41, 0x42, 0x00, b'\t', b'\r']);
    // `\\` and `\"` escapes: hex-encode the quotes to keep the Rust string readable.
    let ExprKind::Bytes(bytes) = expression("b\x22\\\\\x22").kind else {
        panic!("expected bytes")
    };
    assert_eq!(bytes, vec![b'\\']);
    let ExprKind::Bytes(bytes) = expression("b\x22\\\x22\x22").kind else {
        panic!("expected bytes")
    };
    assert_eq!(bytes, vec![b'"']);
    let ExprKind::Bytes(bytes) = expression("b\"\"").kind else {
        panic!("expected bytes")
    };
    assert!(bytes.is_empty());
    // Uppercase hex digits decode identically to lowercase.
    let ExprKind::Bytes(bytes) = expression(r#"b"\xFf""#).kind else {
        panic!("expected bytes")
    };
    assert_eq!(bytes, vec![0xff]);
}

#[test]
fn byte_literal_rejects_non_ascii_and_bad_escapes() {
    for literal in [r#"b"é""#, r#"b"\q""#, r#"b"\x1""#] {
        let parsed = parse(&format!(
            "actor P {{ state data: bytes = {literal}; on after {{}} }}"
        ));
        assert!(
            parsed.diagnostics.iter().any(|d| d.code == "S005"),
            "{literal}: {:?}",
            parsed.diagnostics
        );
        assert!(
            parsed.program.actors[0]
                .handlers
                .iter()
                .any(|handler| handler.name.text == "after"),
            "{literal}"
        );
    }
}

#[test]
fn actor_and_handler_spans_cover_their_full_source_extent() {
    let source = "actor P {\n  state n = 0\n  on get -> int { n }\n}";
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let actor = &parsed.program.actors[0];
    assert_eq!(&source[actor.span.start..actor.span.end], source);
    let handler = &actor.handlers[0];
    assert_eq!(
        &source[handler.span.start..handler.span.end],
        "on get -> int { n }"
    );
    let state = &actor.states[0];
    assert!(source[state.default.span.start..state.default.span.end].starts_with('0'));
}

#[test]
fn semicolons_are_tolerated_at_program_and_actor_item_level() {
    let parsed = parse("; actor P { ; state n = 0; ; on get { } ; } ;");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.actors.len(), 1);
    assert_eq!(parsed.program.actors[0].states.len(), 1);
    assert_eq!(parsed.program.actors[0].handlers.len(), 1);
}

#[test]
fn stray_tokens_before_actor_are_diagnosed_and_skipped() {
    let parsed = parse("garbage 123 actor P { state n = 0 }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message == "expected 'actor' or 'struct'")
    );
    assert_eq!(parsed.program.actors.len(), 1);
    assert_eq!(parsed.program.actors[0].name.text, "P");
}

#[test]
fn postfix_field_and_method_chains_group_left_to_right() {
    // Postfix operators bind tightest of all and associate left-to-right.
    let ExprKind::MethodCall {
        receiver, method, ..
    } = expression("a.b.c(1)").kind
    else {
        panic!("expected method call")
    };
    assert_eq!(method.text, "c");
    let ExprKind::Field { value, name } = &receiver.kind else {
        panic!("expected field")
    };
    assert_eq!(name.text, "b");
    assert!(matches!(value.kind, ExprKind::Name(_)));
    // A trailing field access wraps the whole preceding method call.
    let ExprKind::Field { value, name } = expression("a.b(1).d").kind else {
        panic!("expected field")
    };
    assert_eq!(name.text, "d");
    assert!(matches!(value.kind, ExprKind::MethodCall { .. }));
}
