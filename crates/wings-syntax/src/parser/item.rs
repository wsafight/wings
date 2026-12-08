use super::*;

const MAX_TYPE_DEPTH: usize = 64;
const MAX_LIST_TYPE_DEPTH: usize = 16;

impl<'source, 'tokens> Parser<'source, 'tokens> {
    pub(super) fn import_decl(&mut self) -> ImportDecl {
        let start = self.bump().start; // 'import'
        let (path, path_span) = if self.at(TokenKind::String) {
            let span = self.bump();
            match crate::string::decode(&self.text[span.start..span.end]) {
                Ok(decoded) => (decoded, span),
                Err(msg) => {
                    self.error_at(msg, span);
                    (String::new(), span)
                }
            }
        } else {
            let span = self.current().span;
            self.error("expected module path string after 'import'");
            (String::new(), span)
        };
        self.expect(TokenKind::LeftBrace, "expected '{' after import path");
        let mut items = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            if self.at(TokenKind::Comma) {
                self.bump();
                continue;
            }
            let prev = self.cursor;
            items.push(self.name());
            if self.at(TokenKind::Comma) {
                self.bump();
            } else if !self.at(TokenKind::RightBrace) && !self.line_break() {
                self.error("expected ',' or '}' in import list");
                if self.cursor == prev {
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after import list")
            .end;
        if items.is_empty() {
            self.error_at("import list cannot be empty", Span::new(start, end));
        }
        ImportDecl {
            path,
            path_span,
            items,
            span: Span::new(start, end),
        }
    }

    pub(super) fn actor(&mut self) -> Actor {
        let start = self.bump().start;
        let name = self.name();
        self.expect(TokenKind::LeftBrace, "expected '{' after actor name");
        let mut states = Vec::new();
        let mut structs = Vec::new();
        let mut enums = Vec::new();
        let mut handlers = Vec::new();
        let mut functions = Vec::new();
        while !matches!(
            self.current().kind,
            TokenKind::RightBrace | TokenKind::Actor | TokenKind::Eof
        ) {
            match self.current().kind {
                TokenKind::Struct => structs.push(self.struct_decl()),
                TokenKind::Enum => enums.push(self.enum_decl()),
                TokenKind::State => states.push(self.state()),
                TokenKind::On => handlers.push(self.handler()),
                TokenKind::Fn => {
                    let function = self.function();
                    if functions.len() == 64 {
                        self.error_at("actor function count exceeds 64", function.name.span);
                    } else {
                        functions.push(function);
                    }
                }
                TokenKind::Semicolon => {
                    self.bump();
                }
                _ => {
                    self.error("expected 'struct', 'enum', 'state', 'fn' or 'on' inside actor");
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after actor")
            .end;
        Actor {
            is_pub: false,
            name,
            structs,
            enums,
            states,
            handlers,
            functions,
            span: Span::new(start, end),
        }
    }

    pub(super) fn parse_type(&mut self) -> TypeExpr {
        self.parse_type_at(0)
    }

    /// List types nest recursively (`[[T]]`), so the recursion depth — and
    /// the matching `Box<TypeExpr>` drop depth — is capped at 16. Beyond the
    /// cap the remaining balanced brackets are consumed in one scan so the
    /// cascade does not re-report every unclosed level as a new statement.
    fn parse_type_at(&mut self, depth: usize) -> TypeExpr {
        let start = self.current().span.start;
        if depth >= MAX_TYPE_DEPTH {
            self.error("type nesting exceeds the 64-level frontend limit");
            return TypeExpr {
                kind: TypeKind::Error,
                span: Span::new(start, start),
            };
        }
        let mut base = match self.current().kind {
            TokenKind::LeftBracket => {
                if depth >= MAX_LIST_TYPE_DEPTH {
                    self.error("list type nesting exceeds the 16-level frontend limit");
                    let mut balance = 0usize;
                    while !self.at(TokenKind::Eof) {
                        match self.current().kind {
                            TokenKind::LeftBracket => balance += 1,
                            TokenKind::RightBracket => {
                                balance = balance.saturating_sub(1);
                                if balance == 0 {
                                    self.bump();
                                    break;
                                }
                            }
                            // Braces, statement separators and arrows never
                            // appear inside a type: an unclosed nested list
                            // resynchronizes there instead of swallowing the
                            // rest of the file.
                            TokenKind::LeftBrace
                            | TokenKind::RightBrace
                            | TokenKind::Semicolon
                            | TokenKind::Equal
                            | TokenKind::FatArrow
                            | TokenKind::Arrow => break,
                            _ => {}
                        }
                        self.bump();
                    }
                    let end = self.tokens[self.cursor.saturating_sub(1)].span.end;
                    return TypeExpr {
                        kind: TypeKind::Error,
                        span: Span::new(start, end),
                    };
                }
                self.bump();
                let inner = self.parse_type_at(depth + 1);
                let end = self
                    .expect(
                        TokenKind::RightBracket,
                        "expected ']' after list element type",
                    )
                    .end;
                TypeExpr {
                    kind: TypeKind::List(Box::new(inner)),
                    span: Span::new(start, end),
                }
            }
            TokenKind::LeftParen => {
                self.bump();
                let end = self
                    .expect(TokenKind::RightParen, "expected ')' for unit type '()'")
                    .end;
                TypeExpr {
                    kind: TypeKind::Unit,
                    span: Span::new(start, end),
                }
            }
            TokenKind::Identifier => {
                let ident = self.name();
                if ident.text == "pid" && self.at(TokenKind::Less) {
                    self.bump();
                    let actor = self.name();
                    let end = self
                        .expect(
                            TokenKind::Greater,
                            "expected '>' after actor name in pid<Actor>",
                        )
                        .end;
                    TypeExpr {
                        kind: TypeKind::ActorPid(actor),
                        span: Span::new(start, end),
                    }
                } else if ident.text == "Reply" && self.at(TokenKind::Less) {
                    self.bump();
                    let inner = self.parse_type_at(depth + 1);
                    let end = self
                        .expect(TokenKind::Greater, "expected '>' after type in Reply<T>")
                        .end;
                    TypeExpr {
                        kind: TypeKind::Reply(Box::new(inner)),
                        span: Span::new(start, end),
                    }
                } else {
                    let span = ident.span;
                    TypeExpr {
                        kind: TypeKind::Named(ident),
                        span,
                    }
                }
            }
            _ => {
                self.error("expected a type");
                let span = Span::new(start, start);
                TypeExpr {
                    kind: TypeKind::Error,
                    span,
                }
            }
        };
        let mut optional_depth = 0usize;
        while (self.at(TokenKind::Question) || self.at(TokenKind::QuestionQuestion))
            && !self.line_break()
        {
            let is_double = self.at(TokenKind::QuestionQuestion);
            let added_depth = if is_double { 2 } else { 1 };
            if depth + optional_depth + added_depth > MAX_TYPE_DEPTH {
                self.error("type nesting exceeds the 64-level frontend limit");
                while (self.at(TokenKind::Question) || self.at(TokenKind::QuestionQuestion))
                    && !self.line_break()
                {
                    self.bump();
                }
                let end = self.tokens[self.cursor.saturating_sub(1)].span.end;
                return TypeExpr {
                    kind: TypeKind::Error,
                    span: Span::new(start, end),
                };
            }
            let q = self.bump();
            let span = Span::new(base.span.start, q.end);
            base = TypeExpr {
                kind: TypeKind::Optional(Box::new(base)),
                span,
            };
            if is_double {
                base = TypeExpr {
                    kind: TypeKind::Optional(Box::new(base)),
                    span,
                };
            }
            optional_depth += added_depth;
        }
        base
    }

    pub(super) fn enum_decl(&mut self) -> EnumDecl {
        let start = self.bump().start;
        let name = self.name();
        self.expect(TokenKind::LeftBrace, "expected '{' after enum name");
        let mut variants = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
                continue;
            }
            let previous = self.cursor;
            let var_name = self.name();
            let var_start = var_name.span.start;
            let (fields, var_end) = if self.at(TokenKind::LeftParen) && !self.line_break() {
                self.bump();
                if self.at(TokenKind::RightParen) {
                    let end = self.bump().end;
                    (EnumVariantFields::Tuple(Vec::new()), end)
                } else if self.at(TokenKind::Identifier) && self.next_is(TokenKind::Colon) {
                    let mut named = Vec::new();
                    while !self.at(TokenKind::RightParen) && !self.boundary() {
                        let prev_f = self.cursor;
                        let field_name = self.name();
                        self.expect(TokenKind::Colon, "expected ':' after variant field name");
                        let ty = self.parse_type();
                        named.push(Parameter {
                            name: field_name,
                            ty,
                        });
                        if self.at(TokenKind::Comma)
                            || (!self.at(TokenKind::RightParen) && self.cursor == prev_f)
                        {
                            self.bump();
                        } else if !self.at(TokenKind::RightParen) {
                            self.error("expected ',' or ')' after variant field");
                            break;
                        }
                    }
                    let end = self
                        .expect(TokenKind::RightParen, "expected ')' after variant fields")
                        .end;
                    (EnumVariantFields::Named(named), end)
                } else {
                    let mut tuple = Vec::new();
                    while !self.at(TokenKind::RightParen) && !self.boundary() {
                        let prev_f = self.cursor;
                        tuple.push(self.parse_type());
                        if self.at(TokenKind::Comma)
                            || (!self.at(TokenKind::RightParen) && self.cursor == prev_f)
                        {
                            self.bump();
                        } else if !self.at(TokenKind::RightParen) {
                            self.error("expected ',' or ')' after variant type");
                            break;
                        }
                    }
                    let end = self
                        .expect(TokenKind::RightParen, "expected ')' after variant fields")
                        .end;
                    (EnumVariantFields::Tuple(tuple), end)
                }
            } else {
                (EnumVariantFields::Unit, var_name.span.end)
            };
            variants.push(EnumVariant {
                name: var_name,
                fields,
                span: Span::new(var_start, var_end),
            });
            if self.at(TokenKind::Comma) {
                self.bump();
            } else if !self.at(TokenKind::RightBrace) && !self.line_break() {
                self.error("expected ',' or newline after enum variant");
                if self.cursor == previous {
                    self.bump();
                }
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after enum body")
            .end;
        EnumDecl {
            is_pub: false,
            name,
            variants,
            span: Span::new(start, end),
        }
    }

    pub(super) fn struct_decl(&mut self) -> StructDecl {
        let start = self.bump().start;
        let name = self.name();
        self.expect(TokenKind::LeftBrace, "expected '{' after struct name");
        let mut fields = Vec::new();
        while !self.at(TokenKind::RightBrace) && !self.boundary() {
            let previous = self.cursor;
            let field_name = self.name();
            self.expect(TokenKind::Colon, "expected ':' after struct field name");
            let ty = self.parse_type();
            fields.push(Parameter {
                name: field_name,
                ty,
            });
            if self.cursor == previous {
                self.bump();
                break;
            }
            if self.at(TokenKind::Comma) || self.at(TokenKind::Semicolon) {
                self.bump();
            } else if !self.line_break() && !self.at(TokenKind::RightBrace) {
                break;
            }
        }
        let end = self
            .expect(TokenKind::RightBrace, "expected '}' after struct fields")
            .end;
        StructDecl {
            is_pub: false,
            name,
            fields,
            span: Span::new(start, end),
        }
    }

    fn state(&mut self) -> State {
        self.bump();
        let name = self.name();
        let ty = if self.at(TokenKind::Colon) {
            self.bump();
            Some(self.parse_type())
        } else {
            None
        };
        self.expect(TokenKind::Equal, "expected '=' before initial state");
        self.expression_nodes = 0;
        self.expression_limit_reported = false;
        let default = self.expression(0, false, true);
        self.separator();
        State { name, ty, default }
    }

    fn parameter_list(&mut self) -> Vec<Parameter> {
        let mut parameters = Vec::new();
        if self.at(TokenKind::LeftParen) {
            self.bump();
            while !self.at(TokenKind::RightParen)
                && !self.at(TokenKind::LeftBrace)
                && !self.at(TokenKind::FatArrow)
                && !self.at(TokenKind::Arrow)
                && !self.boundary()
            {
                let previous = self.cursor;
                let name = self.name();
                self.expect(TokenKind::Colon, "expected ':' after parameter name");
                let ty = self.parse_type();
                parameters.push(Parameter { name, ty });
                if self.cursor == previous || !self.at(TokenKind::Comma) {
                    break;
                }
                self.bump();
            }
            self.expect(TokenKind::RightParen, "expected ')' after parameters");
        }
        parameters
    }

    fn callable_body(&mut self) -> Block {
        if self.at(TokenKind::FatArrow) {
            let arrow = self.bump();
            self.expression_nodes = 0;
            self.expression_limit_reported = false;
            if self.at(TokenKind::LeftBrace) {
                return self.block();
            }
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
                self.separator();
                Block {
                    statements: vec![stmt],
                    tail: None,
                    span: Span::new(arrow.start, end),
                }
            } else {
                let end = value.span.end.max(arrow.end);
                self.separator();
                Block {
                    statements: Vec::new(),
                    tail: Some(Box::new(value)),
                    span: Span::new(arrow.start, end),
                }
            }
        } else {
            self.block()
        }
    }

    fn handler(&mut self) -> Handler {
        let start = self.bump().start;
        let is_reply = self.at(TokenKind::Identifier)
            && &self.text[self.current().span.start..self.current().span.end]
                == crate::REPLY_MODIFIER
            && self.next_is(TokenKind::Identifier);
        if is_reply {
            self.bump();
        }
        let name = self.name();
        let parameters = self.parameter_list();
        let reply_type = if self.at(TokenKind::Arrow) {
            self.bump();
            Some(self.parse_type())
        } else {
            None
        };
        let body = self.callable_body();
        let span = Span::new(start, body.span.end);
        Handler {
            is_reply,
            name,
            parameters,
            reply_type,
            body,
            span,
        }
    }

    pub(super) fn function(&mut self) -> Function {
        let start = self.bump().start;
        let name = self.name();
        let parameters = self.parameter_list();
        if parameters.len() > 64 {
            self.error_at("function parameter count exceeds 64", name.span);
        }
        let result = if self.at(TokenKind::Arrow) {
            self.bump();
            Some(self.parse_type())
        } else {
            None
        };
        let body = self.callable_body();
        let span = Span::new(start, body.span.end);
        Function {
            is_pub: false,
            name,
            parameters,
            result,
            body,
            span,
        }
    }
}
