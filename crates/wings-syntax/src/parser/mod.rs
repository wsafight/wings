mod expr;
mod item;
mod pattern;
mod primary;
mod stmt;

use crate::ast::{
    Actor, AssignTarget, BinaryOperator, Block, EnumDecl, EnumPatternArgs, EnumVariant,
    EnumVariantFields, Expr, ExprKind, Function, Handler, ImportDecl, InterpolatedPart, MatchArm,
    MatchPattern, Name, Parameter, Program, State, Statement, StructDecl, TypeExpr, TypeKind,
};
use crate::string::RawSegment;
use crate::{Token, TokenKind};
use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};

pub fn parse(
    text: &str,
    tokens: &[Token],
    diagnostics: Vec<Diagnostic>,
) -> (Program, Vec<Diagnostic>) {
    let filtered: Vec<&Token> = tokens
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .collect();
    let mut parser = Parser {
        text,
        tokens: &filtered,
        cursor: 0,
        expression_nodes: 0,
        expression_depth: 0,
        expression_limit_reported: false,
        bracket_depth: 0,
        block_depth: 0,
        diagnostics,
    };
    let mut program = Program::default();
    while !parser.at(TokenKind::Eof) {
        if parser.at(TokenKind::Import) {
            program.imports.push(parser.import_decl());
        } else if parser.at(TokenKind::Pub) {
            let pub_start = parser.bump().start;
            if parser.at(TokenKind::Actor) {
                let mut actor = parser.actor();
                actor.is_pub = true;
                actor.span = Span::new(pub_start, actor.span.end);
                program.actors.push(actor);
            } else if parser.at(TokenKind::Struct) {
                let mut decl = parser.struct_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.structs.push(decl);
            } else if parser.at(TokenKind::Enum) {
                let mut decl = parser.enum_decl();
                decl.is_pub = true;
                decl.span = Span::new(pub_start, decl.span.end);
                program.enums.push(decl);
            } else if parser.at(TokenKind::Fn) {
                let mut func = parser.function();
                func.is_pub = true;
                func.span = Span::new(pub_start, func.span.end);
                program.functions.push(func);
            } else {
                parser.error("expected 'actor', 'struct', 'enum' or 'fn' after 'pub'");
            }
        } else if parser.at(TokenKind::Actor) {
            program.actors.push(parser.actor());
        } else if parser.at(TokenKind::Struct) {
            program.structs.push(parser.struct_decl());
        } else if parser.at(TokenKind::Enum) {
            program.enums.push(parser.enum_decl());
        } else if parser.at(TokenKind::Fn) {
            program.functions.push(parser.function());
        } else if parser.at(TokenKind::Semicolon) {
            parser.bump();
        } else {
            parser.error("expected 'actor', 'struct', 'enum' or 'fn'");
            parser.bump();
        }
    }
    parser.diagnostics.truncate(MAX_DIAGNOSTICS);
    (program, parser.diagnostics)
}

struct Parser<'source, 'tokens> {
    text: &'source str,
    tokens: &'tokens [&'tokens Token],
    cursor: usize,
    expression_nodes: usize,
    expression_depth: usize,
    expression_limit_reported: bool,
    block_depth: usize,
    bracket_depth: usize,
    diagnostics: Vec<Diagnostic>,
}

impl<'source, 'tokens> Parser<'source, 'tokens> {
    fn current(&self) -> &Token {
        self.tokens[self.cursor]
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.current().kind == kind
    }

    fn next_is(&self, kind: TokenKind) -> bool {
        self.tokens
            .get(self.cursor + 1)
            .is_some_and(|token| token.kind == kind)
    }

    fn line_break(&self) -> bool {
        self.cursor > 0
            && self.text[self.tokens[self.cursor - 1].span.end..self.current().span.start]
                .contains(['\n', '\r'])
    }

    fn bump(&mut self) -> Span {
        let span = self.current().span;
        if !self.at(TokenKind::Eof) {
            match self.current().kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => self.bracket_depth += 1,
                TokenKind::RightParen | TokenKind::RightBracket => {
                    self.bracket_depth = self.bracket_depth.saturating_sub(1)
                }
                _ => {}
            }
            self.cursor += 1;
        }
        span
    }

    fn error(&mut self, message: &str) {
        self.error_at(message, self.current().span);
    }

    fn error_at(&mut self, message: &str, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics
                .push(Diagnostic::error("S003", message, span));
        }
    }

    fn expect(&mut self, kind: TokenKind, message: &str) -> Span {
        if self.at(kind) {
            self.bump()
        } else {
            self.error(message);
            Span::new(self.current().span.start, self.current().span.start)
        }
    }

    fn name(&mut self) -> Name {
        if self.at(TokenKind::Identifier) {
            let span = self.bump();
            Name {
                text: self.text[span.start..span.end].to_owned(),
                span,
            }
        } else {
            self.error("expected a name");
            Name {
                text: String::new(),
                span: Span::new(self.current().span.start, self.current().span.start),
            }
        }
    }

    fn boundary(&self) -> bool {
        matches!(
            self.current().kind,
            TokenKind::Struct
                | TokenKind::Enum
                | TokenKind::Pub
                | TokenKind::Import
                | TokenKind::On
                | TokenKind::Fn
                | TokenKind::State
                | TokenKind::Actor
                | TokenKind::RightBrace
                | TokenKind::Eof
        )
    }

    fn separator(&mut self) {
        if self.at(TokenKind::Semicolon) {
            self.bump();
        } else if !self.line_break() && !self.boundary() {
            self.error("expected a newline or ';' between statements");
            self.recover_statement();
        }
    }

    fn recover_statement(&mut self) {
        while !self.boundary() && !self.at(TokenKind::Semicolon) && !self.line_break() {
            self.bump();
        }
        if self.at(TokenKind::Semicolon) {
            self.bump();
        }
    }

    /// Consumes the unread tail of a poisoned expression so its tokens are
    /// not re-parsed as follow-up statements. Newlines only terminate the
    /// scan at bracket depth zero: inside parentheses they are whitespace in
    /// a multiline continuation, and stopping there would strand the rest of
    /// the same expression as phantom statements. Closing brackets at or
    /// below the depth the scan started at belong to the enclosing construct
    /// and are left in place so the caller can close it cleanly.
    fn recover_expression_tail(&mut self) {
        let entry = self.bracket_depth;
        loop {
            if self.at(TokenKind::Eof) || self.boundary() {
                return;
            }
            let at_closer = matches!(
                self.current().kind,
                TokenKind::RightParen | TokenKind::RightBracket
            );
            if at_closer && self.bracket_depth <= entry {
                return;
            }
            if self.bracket_depth == 0 && self.at(TokenKind::Semicolon) {
                self.bump();
                return;
            }
            if self.bracket_depth == 0 && self.line_break() {
                return;
            }
            self.bump();
        }
    }
}
