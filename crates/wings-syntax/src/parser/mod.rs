mod expr;
mod item;
mod primary;
mod stmt;

use crate::ast::{
    Actor, AssignTarget, BinaryOperator, Block, Expr, ExprKind, Function, Handler,
    InterpolatedPart, MatchArm, MatchPattern, Name, Parameter, Program, State, Statement,
    StructDecl, TypeExpr, TypeKind,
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
        block_depth: 0,
        diagnostics,
    };
    let mut program = Program::default();
    while !parser.at(TokenKind::Eof) {
        if parser.at(TokenKind::Actor) {
            program.actors.push(parser.actor());
        } else if parser.at(TokenKind::Struct) {
            program.structs.push(parser.struct_decl());
        } else if parser.at(TokenKind::Semicolon) {
            parser.bump();
        } else {
            parser.error("expected 'actor' or 'struct'");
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
    block_depth: usize,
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
}
