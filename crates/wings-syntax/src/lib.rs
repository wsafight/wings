pub mod ast;
mod lexer;
mod parser;
mod string;

pub use lexer::{CONTEXTUAL_KEYWORDS, KEYWORDS, Token, TokenKind, is_valid_identifier, lex};
use wings_source::{Diagnostic, Span};

pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Parse {
    pub program: ast::Program,
    pub tokens: Vec<Token>,
    pub diagnostics: Vec<Diagnostic>,
}

pub fn parse(text: &str) -> Parse {
    if text.len() > MAX_SOURCE_BYTES {
        return Parse {
            program: ast::Program::default(),
            tokens: Vec::new(),
            diagnostics: vec![Diagnostic::error(
                "S002",
                "source exceeds the 1 MiB frontend limit",
                Span::new(0, 0),
            )],
        };
    }
    let (tokens, diagnostics) = lex(text);
    let (program, diagnostics) = parser::parse(text, &tokens, diagnostics);
    Parse {
        program,
        tokens,
        diagnostics,
    }
}

#[cfg(test)]
mod duration_tests {
    use super::ast::*;
    use super::*;

    #[test]
    fn parses_duration_literals_to_milliseconds_and_rejects_overflow() {
        let src = r#"
actor Clock {
  state x = 0
  on tick -> int {
    let a = 10ms
    let b = 2s
    let c = 1m
    let d = 1h
    let e = 1_500ms
    a + b + c + d + e
  }
}
"#;
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let values: Vec<i64> = parsed.program.actors[0].handlers[0]
            .body
            .statements
            .iter()
            .map(|stmt| match stmt {
                Statement::Let {
                    value:
                        Expr {
                            kind: ExprKind::Integer(v),
                            ..
                        },
                    ..
                } => *v,
                other => panic!("unexpected stmt: {other:?}"),
            })
            .collect();
        assert_eq!(values, vec![10, 2_000, 60_000, 3_600_000, 1_500]);

        let overflow = parse("actor A { state x = 0\n on go -> int => 9999999999999h }");
        assert!(overflow.diagnostics.iter().any(|d| d.code == "S004"));
    }
}
