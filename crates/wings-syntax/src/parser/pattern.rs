use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn match_pattern(&mut self) -> MatchPattern {
        if self.expression_depth >= 64 {
            if !self.expression_limit_reported {
                self.error("pattern nesting exceeds maximum depth");
                self.expression_limit_reported = true;
            }
            return MatchPattern::Wildcard(self.bump());
        }
        self.expression_depth += 1;
        let pattern = self.match_pattern_inner();
        self.expression_depth -= 1;
        pattern
    }

    fn match_pattern_inner(&mut self) -> MatchPattern {
        let start = self.current().span.start;
        match self.current().kind {
            TokenKind::Identifier
                if &self.text[self.current().span.start..self.current().span.end] == "_" =>
            {
                MatchPattern::Wildcard(self.bump())
            }
            TokenKind::Identifier if self.next_is(TokenKind::ColonColon) => {
                let enum_name = self.name();
                self.bump(); // ::
                let variant = self.name();
                let (args, end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
                    self.bump();
                    if self.at(TokenKind::RightParen) {
                        let end = self.bump().end;
                        (EnumPatternArgs::Tuple(Vec::new()), end)
                    } else if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                        let mut named = Vec::new();
                        while !self.at(TokenKind::RightParen) && !self.boundary() {
                            let prev = self.cursor;
                            let field = self.name();
                            let binding = if self.at(TokenKind::Colon) {
                                self.bump();
                                self.match_pattern()
                            } else {
                                MatchPattern::Binding(field.clone())
                            };
                            named.push((field, binding));
                            if self.at(TokenKind::Comma)
                                || (!self.at(TokenKind::RightParen) && self.cursor == prev)
                            {
                                self.bump();
                            } else if !self.at(TokenKind::RightParen) {
                                self.error("expected ',' or ')' after enum pattern field");
                                break;
                            }
                        }
                        let end = self
                            .expect(TokenKind::RightParen, "expected ')' after enum pattern")
                            .end;
                        (EnumPatternArgs::Named(named), end)
                    } else {
                        let mut bindings = Vec::new();
                        while !self.at(TokenKind::RightParen) && !self.boundary() {
                            let prev = self.cursor;
                            bindings.push(self.match_pattern());
                            if self.at(TokenKind::Comma)
                                || (!self.at(TokenKind::RightParen) && self.cursor == prev)
                            {
                                self.bump();
                            } else if !self.at(TokenKind::RightParen) {
                                self.error("expected ',' or ')' after enum pattern binding");
                                break;
                            }
                        }
                        let end = self
                            .expect(TokenKind::RightParen, "expected ')' after enum pattern")
                            .end;
                        (EnumPatternArgs::Tuple(bindings), end)
                    }
                } else {
                    (EnumPatternArgs::Unit, variant.span.end)
                };
                MatchPattern::EnumVariant {
                    enum_name,
                    variant,
                    args,
                    span: Span::new(start, end),
                }
            }
            TokenKind::Identifier => MatchPattern::Binding(self.name()),
            TokenKind::True | TokenKind::False => {
                let val = self.at(TokenKind::True);
                MatchPattern::Boolean(val, self.bump())
            }
            TokenKind::Null => MatchPattern::Null(self.bump()),
            TokenKind::Integer => {
                let span = self.bump();
                match self.integer(&self.text[span.start..span.end], span) {
                    ExprKind::Integer(v) => MatchPattern::Integer(v, span),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::Minus if self.next_is(TokenKind::Integer) => {
                let minus = self.bump();
                let num = self.bump();
                let span = Span::new(minus.start, num.end);
                match self.integer(&format!("-{}", &self.text[num.start..num.end]), span) {
                    ExprKind::Integer(v) => MatchPattern::Integer(v, span),
                    _ => MatchPattern::Wildcard(span),
                }
            }
            TokenKind::String => {
                let span = self.bump();
                match crate::string::decode(&self.text[span.start..span.end]) {
                    Ok(s) => MatchPattern::String(s, span),
                    Err(msg) => {
                        let already_reported = self
                            .diagnostics
                            .iter()
                            .any(|d| d.code == "S005" && d.span == span);
                        if !already_reported && self.diagnostics.len() < MAX_DIAGNOSTICS {
                            self.diagnostics.push(Diagnostic::error("S005", msg, span));
                        }
                        MatchPattern::Wildcard(span)
                    }
                }
            }
            TokenKind::LeftBracket => {
                self.bump();
                if self.at(TokenKind::RightBracket) {
                    let end = self.bump().end;
                    MatchPattern::EmptyList(Span::new(start, end))
                } else {
                    let head = self.name();
                    self.expect(TokenKind::Comma, "expected ',' after list head pattern");
                    self.expect(TokenKind::DotDot, "expected '..' before list tail pattern");
                    let tail = self.name();
                    if self.at(TokenKind::Comma) {
                        self.bump();
                    }
                    let end = self
                        .expect(TokenKind::RightBracket, "expected ']' after list pattern")
                        .end;
                    MatchPattern::ConsList {
                        head,
                        tail,
                        span: Span::new(start, end),
                    }
                }
            }
            _ => {
                self.error("expected a match pattern ('_', literal, '[]', or '[head, ..tail]')");
                let span = self.bump();
                MatchPattern::Wildcard(span)
            }
        }
    }

    pub(super) fn match_expr(&mut self, start: usize) -> Expr {
        self.bump(); // 'match'
        let scrutinee = self.expression(0, true, false);
        self.expect(TokenKind::LeftBrace, "expected '{' after match scrutinee");
        let mut arms = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let arm_start = self.current().span.start;
            let previous = self.cursor;
            let pattern = self.match_pattern();
            let arrow = if self.at(TokenKind::Arrow) {
                self.error("expected '=>' after match pattern");
                self.bump()
            } else {
                self.expect(TokenKind::FatArrow, "expected '=>' after match pattern")
            };
            let body = if self.at(TokenKind::LeftBrace) {
                self.block()
            } else {
                let value = self.expression(0, false, true);
                if !self.line_break()
                    && (self.at(TokenKind::Equal)
                        || Self::compound_assign_op(self.current().kind).is_some())
                {
                    let stmt = self.finish_assign(value);
                    let end = match &stmt {
                        Statement::Assign { value, .. } => value.span.end.max(arrow.end),
                        _ => arrow.end,
                    };
                    Block {
                        statements: vec![stmt],
                        tail: None,
                        span: Span::new(arrow.start, end),
                    }
                } else {
                    let end = value.span.end.max(arrow.end);
                    Block {
                        statements: Vec::new(),
                        tail: Some(Box::new(value)),
                        span: Span::new(arrow.start, end),
                    }
                }
            };
            let arm_span = Span::new(arm_start, body.span.end);
            arms.push(MatchArm {
                pattern,
                body,
                span: arm_span,
            });
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
            } else if !self.line_break() && !self.at(TokenKind::RightBrace) {
                self.error("expected ',' or newline between match arms");
                break;
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after match arms")
            .end;
        Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: Span::new(start, end),
        }
    }
}
