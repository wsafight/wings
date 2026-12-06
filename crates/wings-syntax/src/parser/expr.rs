use super::*;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn arguments(&mut self) -> (Vec<Expr>, Span) {
        self.bump();
        let mut arguments = Vec::new();
        while !self.at(TokenKind::RightParen) && !self.boundary() {
            let previous = self.cursor;
            arguments.push(self.expression(0, true, true));
            if self.cursor == previous || self.expression_nodes > 256 {
                break;
            }
            if !self.at(TokenKind::Comma) {
                break;
            }
            self.bump();
        }
        let end = self.expect(TokenKind::RightParen, "expected ')' after arguments");
        (arguments, end)
    }

    pub(super) fn send_after_call(&mut self, receiver: Expr, start: usize) -> Expr {
        self.bump(); // '('
        let delay = self.expression(0, true, true);
        self.expect(TokenKind::Comma, "expected ',' after delay in send_after");
        let message = self.name();
        let arguments = if self.at(TokenKind::LeftParen) && !self.line_break() {
            self.arguments().0
        } else {
            Vec::new()
        };
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let close = self.expect(
            TokenKind::RightParen,
            "expected ')' after send_after arguments",
        );
        Expr {
            kind: ExprKind::SendAfter {
                target: Box::new(receiver),
                delay: Box::new(delay),
                message,
                arguments,
            },
            span: Span::new(start, close.end),
        }
    }

    fn monitor_call(&mut self, receiver: Expr, start: usize) -> Expr {
        self.bump(); // '('
        let handler = self.name();
        if self.at(TokenKind::Comma) {
            self.bump();
        }
        let close = self.expect(TokenKind::RightParen, "expected ')' after monitor handler");
        Expr {
            kind: ExprKind::Monitor {
                target: Box::new(receiver),
                handler,
            },
            span: Span::new(start, close.end),
        }
    }

    fn ask_call(&mut self, receiver: Expr) -> Expr {
        let start = receiver.span.start;
        self.bump(); // '('
        let message = self.name();
        let arguments = if self.at(TokenKind::LeftParen) && !self.line_break() {
            self.arguments().0
        } else {
            Vec::new()
        };
        let mut timeout: Option<Expr> = None;
        let mut then: Option<Name> = None;
        while self.at(TokenKind::Comma) && !self.boundary() {
            self.bump();
            if self.at(TokenKind::RightParen) {
                break;
            }
            if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                let label = self.name();
                self.bump(); // ':'
                match label.text.as_str() {
                    "timeout" => {
                        if timeout.is_some() {
                            self.error_at("duplicate 'timeout' argument in ask", label.span);
                        }
                        timeout = Some(self.expression(0, true, true));
                    }
                    "then" => {
                        if then.is_some() {
                            self.error_at("duplicate 'then' argument in ask", label.span);
                        }
                        then = Some(self.name());
                    }
                    _ => {
                        self.error_at(
                            "unknown ask option; expected 'timeout' or 'then'",
                            label.span,
                        );
                        self.expression(0, true, true);
                    }
                }
            } else if timeout.is_none() {
                timeout = Some(self.expression(0, true, true));
            } else if then.is_none() {
                then = Some(self.name());
            } else {
                self.error("unexpected extra argument in ask");
                self.expression(0, true, true);
            }
        }
        let close = self.expect(TokenKind::RightParen, "expected ')' after ask arguments");
        let span = Span::new(start, close.end);
        let timeout = timeout.unwrap_or_else(|| {
            self.error_at("ask requires 'timeout: <ms>'", span);
            Expr {
                kind: ExprKind::Error,
                span,
            }
        });
        let then = then.unwrap_or_else(|| {
            self.error_at("ask requires 'then: <reply_handler>'", span);
            Name {
                text: String::new(),
                span,
            }
        });
        Expr {
            kind: ExprKind::Ask {
                target: Box::new(receiver),
                message,
                arguments,
                timeout: Box::new(timeout),
                then,
            },
            span,
        }
    }

    pub(super) fn expression(
        &mut self,
        minimum: u8,
        multiline: bool,
        allow_struct_init: bool,
    ) -> Expr {
        // The work-limit diagnostic fires once per statement: after recovery
        // consumes the tail, every enclosing frame re-hits the same budget
        // while unwinding, and re-reporting would bury the real error under
        // copies of itself. Silent error nodes still let the structural
        // parser consume brackets the first recovery deliberately left alone.
        if self.expression_depth >= 64 {
            let span = self.current().span;
            if !self.expression_limit_reported {
                self.expression_limit_reported = true;
                self.error("expression nesting exceeds the 64-level frontend limit");
                self.recover_expression_tail();
            }
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        }
        self.expression_nodes += 1;
        if self.expression_nodes > 256 {
            let span = self.current().span;
            if !self.expression_limit_reported {
                self.expression_limit_reported = true;
                self.error("expression exceeds the 256-node frontend limit");
                self.recover_expression_tail();
            }
            return Expr {
                kind: ExprKind::Error,
                span,
            };
        }
        self.expression_depth += 1;
        let mut left = self.primary(multiline, allow_struct_init);
        loop {
            if self.expression_nodes > 256 || (!multiline && self.line_break()) {
                break;
            }
            if self.at(TokenKind::Dot) {
                self.bump();
                let name = self.name();
                if self.at(TokenKind::LeftParen) && !self.line_break() {
                    if name.text == "ask" {
                        left = self.ask_call(left);
                    } else if name.text == "send_after" {
                        let start = left.span.start;
                        left = self.send_after_call(left, start);
                    } else if name.text == "monitor" {
                        let start = left.span.start;
                        left = self.monitor_call(left, start);
                    } else {
                        let (arguments, close) = self.arguments();
                        let span = Span::new(left.span.start, close.end);
                        left = Expr {
                            kind: ExprKind::MethodCall {
                                receiver: Box::new(left),
                                method: name,
                                arguments,
                            },
                            span,
                        };
                    }
                } else {
                    let span = Span::new(left.span.start, name.span.end);
                    left = Expr {
                        kind: ExprKind::Field {
                            value: Box::new(left),
                            name,
                        },
                        span,
                    };
                }
                self.expression_nodes += 1;
                continue;
            }
            if self.at(TokenKind::PipeGreater) {
                if 1 < minimum {
                    break;
                }
                self.bump();
                let right = self.expression(2, multiline, allow_struct_init);
                let span = Span::new(left.span.start, right.span.end);
                left = match right.kind {
                    ExprKind::Name(callee) => Expr {
                        kind: ExprKind::Call {
                            callee,
                            arguments: vec![left],
                        },
                        span,
                    },
                    ExprKind::Call {
                        callee,
                        mut arguments,
                    } => {
                        arguments.insert(0, left);
                        Expr {
                            kind: ExprKind::Call { callee, arguments },
                            span,
                        }
                    }
                    ExprKind::Error => Expr {
                        kind: ExprKind::Error,
                        span,
                    },
                    _ => {
                        self.error_at("expected function name or call after '|>'", right.span);
                        Expr {
                            kind: ExprKind::Error,
                            span,
                        }
                    }
                };
                continue;
            }
            if self.at(TokenKind::Bang) {
                if 2 < minimum {
                    break;
                }
                self.bump();
                let message = self.name();
                let (arguments, end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
                    let (args, close) = self.arguments();
                    (args, close.end)
                } else {
                    (Vec::new(), message.span.end)
                };
                let span = Span::new(left.span.start, end);
                left = Expr {
                    kind: ExprKind::Send {
                        target: Box::new(left),
                        message,
                        arguments,
                    },
                    span,
                };
                self.expression_nodes += 1;
                continue;
            }
            let (operator, precedence) = match self.current().kind {
                TokenKind::OrOr => (BinaryOperator::Or, 3),
                TokenKind::AndAnd => (BinaryOperator::And, 4),
                TokenKind::EqualEqual => (BinaryOperator::Equal, 5),
                TokenKind::NotEqual => (BinaryOperator::NotEqual, 5),
                TokenKind::Less => (BinaryOperator::Less, 5),
                TokenKind::LessEqual => (BinaryOperator::LessEqual, 5),
                TokenKind::Greater => (BinaryOperator::Greater, 5),
                TokenKind::GreaterEqual => (BinaryOperator::GreaterEqual, 5),
                TokenKind::Plus => (BinaryOperator::Add, 6),
                TokenKind::Minus => (BinaryOperator::Subtract, 6),
                TokenKind::Star => (BinaryOperator::Multiply, 7),
                TokenKind::Slash => (BinaryOperator::Divide, 7),
                TokenKind::Percent => (BinaryOperator::Remainder, 7),
                _ => break,
            };
            if precedence < minimum {
                break;
            }
            self.bump();
            let right = self.expression(precedence + 1, multiline, allow_struct_init);
            let span = Span::new(left.span.start, right.span.end);
            left = Expr {
                kind: ExprKind::Binary {
                    operator,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                span,
            };
        }
        self.expression_depth -= 1;
        left
    }
}
