use wings_syntax::{TokenKind, lex};

fn kinds(text: &str) -> Vec<TokenKind> {
    lex(text)
        .0
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .map(|token| token.kind)
        .collect()
}

fn all_kinds(text: &str) -> Vec<TokenKind> {
    lex(text).0.iter().map(|token| token.kind).collect()
}

fn lex_clean(text: &str) -> Vec<TokenKind> {
    let (tokens, diagnostics) = lex(text);
    assert!(diagnostics.is_empty(), "{text}: {diagnostics:?}");
    tokens
        .iter()
        .filter(|token| !token.kind.is_trivia())
        .map(|token| token.kind)
        .collect()
}

#[test]
fn every_keyword_lexes_to_its_own_token_kind() {
    for (text, expected) in [
        ("actor", TokenKind::Actor),
        ("struct", TokenKind::Struct),
        ("state", TokenKind::State),
        ("on", TokenKind::On),
        ("fn", TokenKind::Fn),
        ("let", TokenKind::Let),
        ("if", TokenKind::If),
        ("else", TokenKind::Else),
        ("while", TokenKind::While),
        ("for", TokenKind::For),
        ("in", TokenKind::In),
        ("match", TokenKind::Match),
        ("self", TokenKind::SelfKw),
        ("spawn", TokenKind::Spawn),
        ("null", TokenKind::Null),
        ("true", TokenKind::True),
        ("false", TokenKind::False),
    ] {
        assert_eq!(lex_clean(text), vec![expected, TokenKind::Eof], "{text}");
    }
}

#[test]
fn keyword_prefixes_remain_plain_identifiers() {
    for text in [
        "actors",
        "structure",
        "states",
        "only",
        "fnord",
        "letter",
        "iffy",
        "elsewhere",
        "whilst",
        "former",
        "input",
        "matcher",
        "selfish",
        "spawned",
        "nullable",
        "truth",
        "falsehood",
    ] {
        assert_eq!(
            lex_clean(text),
            vec![TokenKind::Identifier, TokenKind::Eof],
            "{text}"
        );
    }
}

#[test]
fn single_character_punctuators_lex_to_their_token_kinds() {
    for (text, expected) in [
        (":", TokenKind::Colon),
        (".", TokenKind::Dot),
        (",", TokenKind::Comma),
        ("=", TokenKind::Equal),
        ("!", TokenKind::Bang),
        ("<", TokenKind::Less),
        (">", TokenKind::Greater),
        (";", TokenKind::Semicolon),
        ("{", TokenKind::LeftBrace),
        ("}", TokenKind::RightBrace),
        ("(", TokenKind::LeftParen),
        (")", TokenKind::RightParen),
        ("[", TokenKind::LeftBracket),
        ("]", TokenKind::RightBracket),
        ("+", TokenKind::Plus),
        ("-", TokenKind::Minus),
        ("*", TokenKind::Star),
        ("/", TokenKind::Slash),
        ("%", TokenKind::Percent),
    ] {
        assert_eq!(lex_clean(text), vec![expected, TokenKind::Eof], "{text}");
    }
}

#[test]
fn multi_character_operators_lex_to_compound_token_kinds() {
    for (text, expected) in [
        ("::", TokenKind::ColonColon),
        ("..", TokenKind::DotDot),
        ("..=", TokenKind::DotDotEqual),
        ("==", TokenKind::EqualEqual),
        ("=>", TokenKind::FatArrow),
        ("!=", TokenKind::NotEqual),
        ("&&", TokenKind::AndAnd),
        ("||", TokenKind::OrOr),
        ("|>", TokenKind::PipeGreater),
        ("<=", TokenKind::LessEqual),
        (">=", TokenKind::GreaterEqual),
        ("->", TokenKind::Arrow),
        ("+=", TokenKind::PlusEqual),
        ("-=", TokenKind::MinusEqual),
        ("*=", TokenKind::StarEqual),
        ("/=", TokenKind::SlashEqual),
        ("%=", TokenKind::PercentEqual),
    ] {
        assert_eq!(lex_clean(text), vec![expected, TokenKind::Eof], "{text}");
    }
}

#[test]
fn longest_match_wins_for_operator_lookalikes() {
    assert_eq!(
        kinds("..."),
        vec![TokenKind::DotDot, TokenKind::Dot, TokenKind::Eof]
    );
    assert_eq!(kinds("..="), vec![TokenKind::DotDotEqual, TokenKind::Eof]);
    assert_eq!(
        kinds("...=x"),
        vec![
            TokenKind::DotDot,
            TokenKind::Dot,
            TokenKind::Equal,
            TokenKind::Identifier,
            TokenKind::Eof
        ]
    );
    assert_eq!(
        kinds("=>>"),
        vec![TokenKind::FatArrow, TokenKind::Greater, TokenKind::Eof]
    );
    assert_eq!(
        kinds("<=>"),
        vec![TokenKind::LessEqual, TokenKind::Greater, TokenKind::Eof]
    );
    // `++` has no dedicated token; it lexes as two separate Plus tokens.
    assert_eq!(
        kinds("++"),
        vec![TokenKind::Plus, TokenKind::Plus, TokenKind::Eof]
    );
}

#[test]
fn integer_literals_accept_underscore_separators_and_leading_zeros() {
    for (text, expected) in [
        ("0", "0"),
        ("42", "42"),
        ("1_000_000", "1_000_000"),
        ("00012", "00012"),
        ("9_223_372_036_854_775_807", "9_223_372_036_854_775_807"),
    ] {
        let tokens = lex_clean(text);
        assert_eq!(tokens, vec![TokenKind::Integer, TokenKind::Eof], "{text}");
        let (full, _) = lex(text);
        assert_eq!(&text[full[0].span.start..full[0].span.end], expected);
    }
    // Consecutive underscores do not form a digit separator: `1__000` is
    // the integer `1` followed by the identifier `__000`.
    let (_, diagnostics) = lex("1__000");
    assert!(diagnostics.is_empty());
    assert_eq!(
        kinds("1__000"),
        vec![TokenKind::Integer, TokenKind::Identifier, TokenKind::Eof]
    );
}

#[test]
fn identifiers_accept_underscores_digits_and_unicode_letters() {
    for text in [
        "_",
        "_x",
        "x1",
        "x_1_y",
        "snake_case",
        "PascalCase",
        "漢字",
        "変数",
    ] {
        let tokens = lex_clean(text);
        assert_eq!(
            tokens,
            vec![TokenKind::Identifier, TokenKind::Eof],
            "{text}"
        );
    }
    // Identifiers may not start with a digit: `1abc` splits into integer + identifier.
    assert_eq!(
        kinds("1abc"),
        vec![TokenKind::Integer, TokenKind::Identifier, TokenKind::Eof]
    );
}

#[test]
fn slashslash_comments_run_to_end_of_line() {
    for (text, expected) in [
        ("// note", "// note"),
        ("// 注释 😀 trailing", "// 注释 😀 trailing"),
    ] {
        let (tokens, diagnostics) = lex(text);
        assert!(diagnostics.is_empty());
        assert_eq!(tokens[0].kind, TokenKind::Comment);
        assert_eq!(&text[tokens[0].span.start..tokens[0].span.end], expected);
        assert_eq!(tokens[1].kind, TokenKind::Eof);
    }
    // A comment stops before the newline, which remains whitespace.
    let kinds = all_kinds("// a\nx");
    assert_eq!(
        kinds,
        vec![
            TokenKind::Comment,
            TokenKind::Whitespace,
            TokenKind::Identifier,
            TokenKind::Eof
        ]
    );
}

#[test]
fn whitespace_runs_coalesce_into_single_tokens() {
    let (tokens, diagnostics) = lex("  \t\r\n ");
    assert!(diagnostics.is_empty());
    assert_eq!(tokens.len(), 2);
    assert_eq!(tokens[0].kind, TokenKind::Whitespace);
    assert_eq!(tokens[0].span, wings_source::Span::new(0, 6));
    let kinds = all_kinds("a b");
    assert_eq!(
        kinds,
        vec![
            TokenKind::Identifier,
            TokenKind::Whitespace,
            TokenKind::Identifier,
            TokenKind::Eof
        ]
    );
}

#[test]
fn invalid_characters_report_s001_but_lexing_continues() {
    for character in ['@', '~', '^', '$', '`'] {
        let text = format!("a {character} b");
        let (tokens, diagnostics) = lex(&text);
        assert_eq!(diagnostics.len(), 1, "{character}");
        assert_eq!(diagnostics[0].code, "S001");
        assert_eq!(diagnostics[0].span, wings_source::Span::new(2, 3));
        let non_trivia: Vec<_> = tokens
            .iter()
            .filter(|token| !token.kind.is_trivia())
            .map(|token| token.kind)
            .collect();
        assert_eq!(
            non_trivia,
            vec![
                TokenKind::Identifier,
                TokenKind::Invalid,
                TokenKind::Identifier,
                TokenKind::Eof
            ],
            "{character}"
        );
    }
    // Single `&` and `|` are not operators and are invalid characters.
    for symbol in ["&", "|"] {
        let (_, diagnostics) = lex(symbol);
        assert_eq!(diagnostics.len(), 1, "{symbol}");
        assert_eq!(diagnostics[0].code, "S001");
    }
}

#[test]
fn string_token_spans_cover_interpolation_and_embedded_quotes() {
    // Interpolation holes count toward the string token, including nested braces.
    for text in [
        r#""plain""#,
        r#""escaped \" quote""#,
        r#"f"a {b + c} d""#,
        r#"f"nested {f("in } ner")} done""#,
        r#"f"deep {1 + {2}}""#,
    ] {
        let (tokens, diagnostics) = lex(text);
        assert!(diagnostics.is_empty(), "{text}: {diagnostics:?}");
        assert_eq!(tokens.len(), 2, "{text}");
        assert_eq!(
            tokens[0].span,
            wings_source::Span::new(0, text.len()),
            "{text}"
        );
    }
    let (tokens, _) = lex(r#"f"x""#);
    assert_eq!(tokens[0].kind, TokenKind::FormatString);
    let (tokens, _) = lex(r#"b"x""#);
    assert_eq!(tokens[0].kind, TokenKind::Bytes);
    let (tokens, _) = lex(r#""x""#);
    assert_eq!(tokens[0].kind, TokenKind::String);
}

#[test]
fn unterminated_strings_report_distinct_messages_and_stop_at_newline() {
    for (text, message) in [
        ("\"abc", "unterminated string literal"),
        ("f\"abc", "unterminated format string literal"),
        ("b\"abc", "unterminated byte literal"),
    ] {
        let (tokens, diagnostics) = lex(text);
        assert_eq!(diagnostics.len(), 1, "{text}");
        assert_eq!(diagnostics[0].code, "S005");
        assert_eq!(diagnostics[0].message, message);
        assert_eq!(tokens[0].span, wings_source::Span::new(0, text.len()));
    }
    // A newline ends the unterminated string token; scanning continues after it.
    let text = "\"abc\nx";
    let (tokens, diagnostics) = lex(text);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(tokens[0].kind, TokenKind::String);
    assert_eq!(tokens[0].span, wings_source::Span::new(0, 4));
    assert_eq!(
        tokens
            .iter()
            .filter(|token| !token.kind.is_trivia())
            .map(|token| token.kind)
            .collect::<Vec<_>>(),
        vec![TokenKind::String, TokenKind::Identifier, TokenKind::Eof]
    );
}

#[test]
fn doubled_braces_do_not_open_interpolation_during_lexing() {
    // `{{` is the escaped literal brace and must not start brace counting.
    let text = r#"f"{{ not a hole }""#;
    let (tokens, diagnostics) = lex(text);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(tokens[0].kind, TokenKind::FormatString);
    assert_eq!(tokens[0].span, wings_source::Span::new(0, text.len()));
}

#[test]
fn token_stream_is_lossless_and_contiguous_for_mixed_input() {
    let text = "actor P { state n = 1_000 // note\non get -> int { f\"a{b}\" + 1 } }";
    let (tokens, diagnostics) = lex(text);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let mut expected_start = 0;
    for token in &tokens {
        assert_eq!(token.span.start, expected_start, "{token:?}");
        expected_start = token.span.end;
    }
    assert_eq!(expected_start, text.len());
    let concatenated: String = tokens
        .iter()
        .map(|token| &text[token.span.start..token.span.end])
        .collect();
    assert_eq!(concatenated, text);
}

#[test]
fn eof_token_has_empty_span_at_end_of_text() {
    for text in ["", " ", "actor P {}"] {
        let (tokens, diagnostics) = lex(text);
        assert!(diagnostics.is_empty());
        let eof = tokens.last().unwrap();
        assert_eq!(eof.kind, TokenKind::Eof);
        assert_eq!(eof.span, wings_source::Span::new(text.len(), text.len()));
    }
}

#[test]
fn unicode_multibyte_characters_produce_byte_aligned_spans() {
    let text = "😀";
    let (_, diagnostics) = lex(text);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "S001");
    assert_eq!(diagnostics[0].span, wings_source::Span::new(0, 4));
    // An identifier with multibyte letters spans the full byte length.
    let text = "漢字 + 1";
    let (tokens, _) = lex(text);
    assert_eq!(&text[tokens[0].span.start..tokens[0].span.end], "漢字");
    assert_eq!(tokens[0].span, wings_source::Span::new(0, 6));
}

#[test]
fn question_tokens_distinguish_single_and_doubled_forms() {
    assert_eq!(kinds("?"), vec![TokenKind::Question, TokenKind::Eof]);
    assert_eq!(
        kinds("??"),
        vec![TokenKind::QuestionQuestion, TokenKind::Eof]
    );
    assert_eq!(
        kinds("???"),
        vec![
            TokenKind::QuestionQuestion,
            TokenKind::Question,
            TokenKind::Eof
        ]
    );
    assert_eq!(
        kinds("a??b"),
        vec![
            TokenKind::Identifier,
            TokenKind::QuestionQuestion,
            TokenKind::Identifier,
            TokenKind::Eof
        ]
    );
}

#[test]
fn duration_suffixes_extend_integer_tokens_when_not_followed_by_identifier_chars() {
    for (text, literal) in [
        ("10ms", "10ms"),
        ("2s", "2s"),
        ("1m", "1m"),
        ("1h", "1h"),
        ("1_500ms", "1_500ms"),
    ] {
        let (tokens, diagnostics) = lex(text);
        assert!(diagnostics.is_empty(), "{text}: {diagnostics:?}");
        assert_eq!(tokens[0].kind, TokenKind::Integer, "{text}");
        assert_eq!(
            &text[tokens[0].span.start..tokens[0].span.end],
            literal,
            "{text}"
        );
        assert_eq!(tokens[1].kind, TokenKind::Eof);
    }
    // A suffix immediately followed by an identifier character is not a
    // duration: the letters stay part of a separate identifier token.
    for text in ["10msx", "5m2", "3h_", "1s0"] {
        assert_eq!(
            kinds(text),
            vec![TokenKind::Integer, TokenKind::Identifier, TokenKind::Eof],
            "{text}"
        );
    }
    // Punctuation after a suffix still leaves the duration intact.
    assert_eq!(
        kinds("5ms+1"),
        vec![
            TokenKind::Integer,
            TokenKind::Plus,
            TokenKind::Integer,
            TokenKind::Eof
        ]
    );
}

#[test]
fn is_valid_identifier_accepts_unicode_and_rejects_keywords_and_symbols() {
    use wings_syntax::is_valid_identifier;
    for valid in ["_", "_x", "x1", "snake_case", "漢字", "reply"] {
        assert!(is_valid_identifier(valid), "{valid}");
    }
    for invalid in [
        "",
        "1x",
        "with space",
        "kebab-case",
        "actor",
        "struct",
        "enum",
        "pub",
        "import",
        "state",
        "on",
        "fn",
        "let",
        "if",
        "else",
        "while",
        "for",
        "in",
        "match",
        "self",
        "spawn",
        "null",
        "true",
        "false",
    ] {
        assert!(!is_valid_identifier(invalid), "{invalid}");
    }
}

#[test]
fn unterminated_fstring_interpolation_extends_token_to_end_of_line() {
    let text = "f\"a {b + c rest";
    let (tokens, diagnostics) = lex(text);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "S005");
    assert_eq!(tokens[0].kind, TokenKind::FormatString);
    assert_eq!(tokens[0].span, wings_source::Span::new(0, text.len()));
    // A newline terminates the broken string token and scanning continues.
    let text = "f\"a {b\nx";
    let (tokens, diagnostics) = lex(text);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(tokens[0].span, wings_source::Span::new(0, 6));
    assert_eq!(
        tokens
            .iter()
            .filter(|token| !token.kind.is_trivia())
            .map(|token| token.kind)
            .collect::<Vec<_>>(),
        vec![
            TokenKind::FormatString,
            TokenKind::Identifier,
            TokenKind::Eof
        ]
    );
}

#[test]
fn lone_b_or_f_before_quote_is_not_a_string_prefix() {
    // `bf` is one identifier, so `bf"x"` is an identifier followed by a string.
    assert_eq!(
        kinds("bf\"x\""),
        vec![TokenKind::Identifier, TokenKind::String, TokenKind::Eof]
    );
    // `b` used as a plain name next to a string keeps both tokens separate.
    assert_eq!(
        kinds("b \"x\""),
        vec![TokenKind::Identifier, TokenKind::String, TokenKind::Eof]
    );
}
