use wings_syntax::ast::{BinaryOperator, Expr, ExprKind, Statement, TypeKind};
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
                BinaryOperator::Coalesce => "??",
            };
            format!("({} {operator} {})", shape(left), shape(right))
        }
        other => panic!("unexpected expression {other:?}"),
    }
}

#[test]
fn coalesce_is_left_associative_and_binds_looser_than_or() {
    for (text, expected) in [
        ("a ?? b", "(a ?? b)"),
        ("a ?? b ?? c", "((a ?? b) ?? c)"),
        ("a ?? b || c", "(a ?? (b || c))"),
        ("a || b ?? c", "((a || b) ?? c)"),
        ("a && b ?? c + d", "((a && b) ?? (c + d))"),
    ] {
        assert_eq!(shape(&expression(text)), expected, "{text}");
    }
}

#[test]
fn coalesce_operands_can_be_calls_and_null_literals() {
    let expr = expression("f(1) ?? null ?? 0");
    let ExprKind::Binary {
        operator: BinaryOperator::Coalesce,
        ..
    } = expr.kind
    else {
        panic!("expected coalesce")
    };
}

#[test]
fn if_let_parses_binding_value_and_branches() {
    let expr = expression("if let v = maybe { v } else { 0 }");
    let ExprKind::IfLet {
        binding,
        value,
        then_branch,
        else_branch,
    } = expr.kind
    else {
        panic!("expected if let, got {:?}", expr.kind)
    };
    assert_eq!(binding.text, "v");
    assert!(matches!(value.kind, ExprKind::Name(ref n) if n.text == "maybe"));
    assert!(then_branch.tail.is_some());
    assert!(else_branch.is_some());
}

#[test]
fn if_let_without_else_has_no_else_branch() {
    let expr = expression("if let v = maybe { v }");
    let ExprKind::IfLet { else_branch, .. } = &expr.kind else {
        panic!("expected if let")
    };
    assert!(else_branch.is_none());
}

#[test]
fn else_if_let_chains_nest_inside_the_else_branch() {
    let expr = expression("if let a = x { 1 } else if let b = y { 2 } else { 3 }");
    let ExprKind::IfLet {
        binding,
        else_branch,
        ..
    } = &expr.kind
    else {
        panic!("expected if let")
    };
    assert_eq!(binding.text, "a");
    let else_branch = else_branch.as_ref().expect("else branch");
    let tail = else_branch.tail.as_ref().expect("else tail");
    let ExprKind::IfLet {
        binding: second,
        else_branch: final_else,
        ..
    } = &tail.kind
    else {
        panic!("expected nested if let, got {:?}", tail.kind)
    };
    assert_eq!(second.text, "b");
    assert!(final_else.is_some());
}

#[test]
fn mixed_if_and_if_let_chains_preserve_condition_kinds() {
    let expr = expression("if flag { 1 } else if let v = maybe { 2 } else { 3 }");
    let ExprKind::If { else_branch, .. } = &expr.kind else {
        panic!("expected if")
    };
    let tail = else_branch
        .as_ref()
        .and_then(|branch| branch.tail.as_ref())
        .expect("nested tail");
    assert!(matches!(tail.kind, ExprKind::IfLet { .. }));
}

#[test]
fn nullable_type_annotations_parse_with_question_suffix() {
    let parsed = parse(
        "actor P { state n: int? = null; on get(x: str?) -> int? { if let v = x { 1 } else { null } } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let actor = &parsed.program.actors[0];
    let state_ty = actor.states[0].ty.as_ref().expect("state type");
    assert!(matches!(state_ty.kind, TypeKind::Optional(_)));
    let handler = &actor.handlers[0];
    let param_ty = &handler.parameters[0].ty;
    assert!(matches!(param_ty.kind, TypeKind::Optional(_)));
    let reply_ty = handler.reply_type.as_ref().expect("reply type");
    assert!(matches!(reply_ty.kind, TypeKind::Optional(_)));
}

#[test]
fn if_let_binding_requires_equals_before_value() {
    let parsed = parse("actor P { state n = 0; on get -> int { if let v maybe { 1 } } }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("expected '=' after 'if let' binding")),
        "{:?}",
        parsed.diagnostics
    );
}

#[test]
fn if_let_value_expressions_can_be_composite() {
    let parsed = parse(
        "actor P { state n = 0; on get(maybe: int?) -> int { if let v = maybe ?? f(1) + 2 { v } else { 0 } } }",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let body = &parsed.program.actors[0].handlers[0].body;
    let tail = body.tail.as_ref().expect("tail");
    let ExprKind::IfLet { value, .. } = &tail.kind else {
        panic!("expected if let")
    };
    // `??` binds looser than `+`, so the value is `(maybe ?? f(1)) + 2`? No:
    // coalesce precedence 3 < add precedence 7, so `+` binds tighter and the
    // value is `maybe ?? (f(1) + 2)`.
    let ExprKind::Binary {
        operator: BinaryOperator::Coalesce,
        right,
        ..
    } = &value.kind
    else {
        panic!("expected coalesce, got {:?}", value.kind)
    };
    assert!(matches!(
        right.kind,
        ExprKind::Binary {
            operator: BinaryOperator::Add,
            ..
        }
    ));
}

#[test]
fn null_literal_and_nullable_statements_mix_in_blocks() {
    let parsed = parse("actor P { state n: int? = null; on reset { n = null } }");
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let body = &parsed.program.actors[0].handlers[0].body;
    let Statement::Assign { value, .. } = &body.statements[0] else {
        panic!("expected assignment")
    };
    assert!(matches!(value.kind, ExprKind::Null));
}
