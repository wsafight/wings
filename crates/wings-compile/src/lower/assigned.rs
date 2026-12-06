use super::*;

pub(super) fn collect_assigned_block(
    block: &Block,
    shadowed: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let mut local_shadow = shadowed.clone();
    for statement in &block.statements {
        match statement {
            Statement::Let { name, value, .. } => {
                collect_assigned_expr(value, &local_shadow, out);
                if name.text != "_" && !name.text.is_empty() {
                    local_shadow.insert(name.text.clone());
                }
            }
            Statement::Assign { target, value, .. } => {
                collect_assigned_expr(value, &local_shadow, out);
                if !local_shadow.contains(&target.base.text) {
                    out.insert(target.base.text.clone());
                }
            }
            Statement::Expr(expr) => collect_assigned_expr(expr, &local_shadow, out),
            Statement::While { condition, body } => {
                collect_assigned_expr(condition, &local_shadow, out);
                collect_assigned_block(body, &mut local_shadow, out);
            }
            Statement::ForRange {
                binding,
                start,
                end,
                body,
                ..
            } => {
                collect_assigned_expr(start, &local_shadow, out);
                collect_assigned_expr(end, &local_shadow, out);
                let mut inner_shadow = local_shadow.clone();
                if binding.text != "_" && !binding.text.is_empty() {
                    inner_shadow.insert(binding.text.clone());
                }
                collect_assigned_block(body, &mut inner_shadow, out);
            }
            Statement::ForList {
                binding,
                list,
                body,
                ..
            } => {
                collect_assigned_expr(list, &local_shadow, out);
                let mut inner_shadow = local_shadow.clone();
                if binding.text != "_" && !binding.text.is_empty() {
                    inner_shadow.insert(binding.text.clone());
                }
                collect_assigned_block(body, &mut inner_shadow, out);
            }
        }
    }
    if let Some(tail) = &block.tail {
        collect_assigned_expr(tail, &local_shadow, out);
    }
}

pub(super) fn collect_assigned_arm(arm: &MatchArm, out: &mut BTreeSet<String>) {
    let mut shadowed = BTreeSet::new();
    match &arm.pattern {
        MatchPattern::Binding(name) => {
            if name.text != "_" && !name.text.is_empty() {
                shadowed.insert(name.text.clone());
            }
        }
        MatchPattern::ConsList { head, tail, .. } => {
            if head.text != "_" && !head.text.is_empty() {
                shadowed.insert(head.text.clone());
            }
            if tail.text != "_" && !tail.text.is_empty() {
                shadowed.insert(tail.text.clone());
            }
        }
        MatchPattern::EnumVariant { args, .. } => match args {
            wings_syntax::ast::EnumPatternArgs::Unit => {}
            wings_syntax::ast::EnumPatternArgs::Tuple(bindings) => {
                for b in bindings {
                    if b.text != "_" && !b.text.is_empty() {
                        shadowed.insert(b.text.clone());
                    }
                }
            }
            wings_syntax::ast::EnumPatternArgs::Named(fields) => {
                for (_, b) in fields {
                    if b.text != "_" && !b.text.is_empty() {
                        shadowed.insert(b.text.clone());
                    }
                }
            }
        },
        _ => {}
    }
    collect_assigned_block(&arm.body, &mut shadowed, out);
}

pub(super) fn collect_assigned_expr(
    expr: &Expr,
    shadowed: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    match &expr.kind {
        ExprKind::InterpolatedString(parts) => {
            for part in parts {
                if let InterpolatedPart::Expr(inner) = part {
                    collect_assigned_expr(inner, shadowed, out);
                }
            }
        }
        ExprKind::List { elements, tail } => {
            for elem in elements {
                collect_assigned_expr(elem, shadowed, out);
            }
            if let Some(t) = tail {
                collect_assigned_expr(t, shadowed, out);
            }
        }
        ExprKind::StructInit { base, fields, .. } => {
            for (_, val) in fields {
                collect_assigned_expr(val, shadowed, out);
            }
            if let Some(b) = base {
                collect_assigned_expr(b, shadowed, out);
            }
        }
        ExprKind::Field { value, .. } | ExprKind::Negate(value) | ExprKind::Not(value) => {
            collect_assigned_expr(value, shadowed, out);
        }
        ExprKind::MethodCall {
            receiver,
            arguments,
            ..
        } => {
            collect_assigned_expr(receiver, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::NamedStaticCall { fields, .. } => {
            for (_, val) in fields {
                collect_assigned_expr(val, shadowed, out);
            }
        }
        ExprKind::StaticCall { arguments, .. } | ExprKind::Call { arguments, .. } => {
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::Send {
            target, arguments, ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::SendAfter {
            target,
            delay,
            arguments,
            ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            collect_assigned_expr(delay, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::Monitor { target, .. } => {
            collect_assigned_expr(target, shadowed, out);
        }
        ExprKind::Ask {
            target,
            arguments,
            timeout,
            ..
        } => {
            collect_assigned_expr(target, shadowed, out);
            collect_assigned_expr(timeout, shadowed, out);
            for arg in arguments {
                collect_assigned_expr(arg, shadowed, out);
            }
        }
        ExprKind::IfLet {
            binding,
            value,
            then_branch,
            else_branch,
        } => {
            collect_assigned_expr(value, shadowed, out);
            let mut inner_shadow = shadowed.clone();
            if binding.text != "_" && !binding.text.is_empty() {
                inner_shadow.insert(binding.text.clone());
            }
            collect_assigned_block(then_branch, &mut inner_shadow, out);
            if let Some(else_blk) = else_branch {
                let mut else_shadow = shadowed.clone();
                collect_assigned_block(else_blk, &mut else_shadow, out);
            }
        }
        ExprKind::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_assigned_expr(condition, shadowed, out);
            collect_assigned_block(then_branch, &mut shadowed.clone(), out);
            if let Some(else_blk) = else_branch {
                collect_assigned_block(else_blk, &mut shadowed.clone(), out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            collect_assigned_expr(scrutinee, shadowed, out);
            for arm in arms {
                let mut arm_shadow = shadowed.clone();
                if let MatchPattern::ConsList { head, tail, .. } = &arm.pattern {
                    if head.text != "_" && !head.text.is_empty() {
                        arm_shadow.insert(head.text.clone());
                    }
                    if tail.text != "_" && !tail.text.is_empty() {
                        arm_shadow.insert(tail.text.clone());
                    }
                }
                collect_assigned_block(&arm.body, &mut arm_shadow, out);
            }
        }
        ExprKind::Binary { .. } => {
            let mut rhs_stack = Vec::new();
            let mut current = expr;
            while let ExprKind::Binary { left, right, .. } = &current.kind {
                rhs_stack.push(right);
                current = left;
            }
            collect_assigned_expr(current, shadowed, out);
            for right in rhs_stack.into_iter().rev() {
                collect_assigned_expr(right, shadowed, out);
            }
        }
        _ => {}
    }
}
