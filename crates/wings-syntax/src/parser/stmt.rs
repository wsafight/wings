use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn compound_assign_op(kind: TokenKind) -> Option<BinaryOperator> {
        match kind {
            TokenKind::PlusEqual => Some(BinaryOperator::Add),
            TokenKind::MinusEqual => Some(BinaryOperator::Subtract),
            TokenKind::StarEqual => Some(BinaryOperator::Multiply),
            TokenKind::SlashEqual => Some(BinaryOperator::Divide),
            TokenKind::PercentEqual => Some(BinaryOperator::Remainder),
            _ => None,
        }
    }

    fn extract_assign_target(&mut self, expr: Expr) -> Option<AssignTarget> {
        let span = expr.span;
        let mut fields = Vec::new();
        let mut cursor = expr;
        loop {
            match cursor.kind {
                ExprKind::Name(base) => {
                    fields.reverse();
                    return Some(AssignTarget { base, fields, span });
                }
                ExprKind::Field { value, name } => {
                    fields.push(name);
                    cursor = *value;
                }
                _ => {
                    self.error_at("invalid assignment target", span);
                    return None;
                }
            }
        }
    }

    pub(super) fn finish_assign(&mut self, lhs: Expr) -> Statement {
        let operator = Self::compound_assign_op(self.current().kind);
        self.bump();
        let value = self.expression(0, false, true);
        if let Some(target) = self.extract_assign_target(lhs) {
            Statement::Assign {
                target,
                operator,
                value,
            }
        } else {
            Statement::Expr(value)
        }
    }

    pub(super) fn block(&mut self) -> Block {
        if self.block_depth == 64 {
            self.error("block nesting exceeds the 64-level frontend limit");
            let start = self.current().span.start;
            if self.at(TokenKind::LeftBrace) {
                self.bump();
                let mut depth = 1;
                while depth != 0 && !self.at(TokenKind::Eof) {
                    match self.current().kind {
                        TokenKind::LeftBrace => depth += 1,
                        TokenKind::RightBrace => depth -= 1,
                        _ => {}
                    }
                    self.bump();
                }
            }
            return Block {
                statements: Vec::new(),
                tail: None,
                span: Span::new(start, self.current().span.start),
            };
        }
        self.block_depth += 1;
        // Statements budget their own expression nodes from zero, but the
        // enclosing expression's budget must survive the block: without a
        // restore, each nested block silently refunded the outer counter and
        // unbounded `else if` chains bypassed the 256-node limit entirely.
        let outer_expression_nodes = self.expression_nodes;
        let outer_limit_reported = self.expression_limit_reported;
        let start = self
            .expect(TokenKind::LeftBrace, "expected '{' before block")
            .start;
        let mut statements = Vec::new();
        let mut tail = None;
        while !self.boundary() {
            if self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let previous = self.cursor;
            self.expression_nodes = 0;
            self.expression_limit_reported = false;
            if self.at(TokenKind::While) {
                self.bump();
                let condition = self.expression(0, true, false);
                let body = self.block();
                statements.push(Statement::While { condition, body });
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::For) {
                let for_start = self.bump().start;
                let binding = self.name();
                self.expect(TokenKind::In, "expected 'in' in for loop");
                let first = self.expression(0, true, false);
                if self.at(TokenKind::DotDot) || self.at(TokenKind::DotDotEqual) {
                    let inclusive = self.at(TokenKind::DotDotEqual);
                    self.bump();
                    let end = self.expression(0, true, false);
                    let body = self.block();
                    let span = Span::new(for_start, body.span.end);
                    statements.push(Statement::ForRange {
                        binding,
                        start: first,
                        end,
                        inclusive,
                        body,
                        span,
                    });
                } else {
                    let body = self.block();
                    let span = Span::new(for_start, body.span.end);
                    statements.push(Statement::ForList {
                        binding,
                        list: first,
                        body,
                        span,
                    });
                }
                if self.at(TokenKind::Semicolon) {
                    self.bump();
                }
                continue;
            } else if self.at(TokenKind::Let) {
                self.bump();
                let name = self.name();
                let ty = if self.at(TokenKind::Colon) {
                    self.bump();
                    Some(self.parse_type())
                } else {
                    None
                };
                self.expect(TokenKind::Equal, "expected '=' in let binding");
                let value = self.expression(0, false, true);
                statements.push(Statement::Let { name, ty, value });
            } else {
                let value = self.expression(0, false, true);
                if !self.line_break()
                    && (self.at(TokenKind::Equal)
                        || Self::compound_assign_op(self.current().kind).is_some())
                {
                    let stmt = self.finish_assign(value);
                    statements.push(stmt);
                } else if self.boundary() {
                    tail = Some(Box::new(value));
                    break;
                } else {
                    let is_block_like =
                        matches!(value.kind, ExprKind::If { .. } | ExprKind::Match { .. });
                    statements.push(Statement::Expr(value));
                    if is_block_like {
                        if self.at(TokenKind::Semicolon) {
                            self.bump();
                        }
                        continue;
                    }
                }
            }
            if self.cursor == previous {
                self.bump();
            }
            self.separator();
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after block")
            .end;
        self.block_depth -= 1;
        self.expression_nodes = outer_expression_nodes;
        self.expression_limit_reported = outer_limit_reported;
        Block {
            statements,
            tail,
            span: Span::new(start, end),
        }
    }
}
