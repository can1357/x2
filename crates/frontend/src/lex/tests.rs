use std::borrow::Cow;

use super::{
    DecodeError, DecodeOptions, SourceKind, decode, decode_with_options, tokenize, tokenize_prefix,
};
use crate::SyntaxErrorKind;
use crate::ast::{Mod, Mode, Stmt};
use crate::dump::write_tokens;
use crate::parse::parse;
use crate::token::{Keyword, Position, TokenKind};

fn assert_dump(raw: &[u8], expected: &str) {
    let src = decode(raw).expect("valid source encoding");
    let tokens = tokenize(&src).expect("valid tokens");
    assert_eq!(write_tokens(&src, &tokens), expected);
}

#[test]
fn multiple_dedents_blank_comments_and_implicit_newline() {
    assert_dump(
        b"if x:\n\tif y:\n\t\tz\n  \t# ignored\n\tq\nr",
        "\
NAME 1:0-1:2
NAME 1:3-1:4
COLON 1:4-1:5
NEWLINE 1:5-1:6
INDENT 2:0-2:1
NAME 2:1-2:3
NAME 2:4-2:5
COLON 2:5-2:6
NEWLINE 2:6-2:7
INDENT 3:0-3:2
NAME 3:2-3:3
NEWLINE 3:3-3:4
DEDENT 5:1-5:1
NAME 5:1-5:2
NEWLINE 5:2-5:3
DEDENT 6:0-6:0
NAME 6:0-6:1
NEWLINE 6:1-6:1
ENDMARKER 7:0-7:0
",
    );
}

#[test]
fn a_single_line_can_dedent_several_levels() {
    assert_dump(
        b"if x:\n if y:\n  z\nq\n",
        "\
NAME 1:0-1:2
NAME 1:3-1:4
COLON 1:4-1:5
NEWLINE 1:5-1:6
INDENT 2:0-2:1
NAME 2:1-2:3
NAME 2:4-2:5
COLON 2:5-2:6
NEWLINE 2:6-2:7
INDENT 3:0-3:2
NAME 3:2-3:3
NEWLINE 3:3-3:4
DEDENT 4:0-4:0
DEDENT 4:0-4:0
NAME 4:0-4:1
NEWLINE 4:1-4:2
ENDMARKER 5:0-5:0
",
    );
}

#[test]
fn continuation_indent_uses_first_width_and_last_span() {
    assert_dump(
        b"if x:\n    \\\n  y\n    z\n",
        "\
NAME 1:0-1:2
NAME 1:3-1:4
COLON 1:4-1:5
NEWLINE 1:5-1:6
INDENT 3:0-3:2
NAME 3:2-3:3
NEWLINE 3:3-3:4
NAME 4:4-4:5
NEWLINE 4:5-4:6
DEDENT 5:0-5:0
ENDMARKER 5:0-5:0
",
    );
}

#[test]
fn crlf_and_comment_only_lines() {
    assert_dump(
        b"if x:\r\n    y\r\n\r\n    # ignored\r\nz",
        "\
NAME 1:0-1:2
NAME 1:3-1:4
COLON 1:4-1:5
NEWLINE 1:5-1:6
INDENT 2:0-2:4
NAME 2:4-2:5
NEWLINE 2:5-2:6
DEDENT 5:0-5:0
NAME 5:0-5:1
NEWLINE 5:1-5:1
ENDMARKER 6:0-6:0
",
    );
}

#[test]
#[expect(clippy::unicode_not_nfc, reason = "the Kelvin sign is a non-ASCII name that NFKC maps to `K`")]
fn parser_line_index_matches_the_decoded_source() {
    for (source, ascii) in [
        ("x = (1 + \\\n2)\n# trailing comment\n", true),
        ("a = '''a\nb\\\nc'''\nf'''é\n{a}'''\n", true),
        ("if True:\n    \\\n    K = 'é'\n", false),
        ("α = (1\n\x01\nlast\n", false),
    ] {
        let (_, lines, ascii_names) = super::for_parser(source, false);
        assert_eq!(lines, crate::token::LineIndex::new(source), "{source:?}");
        assert_eq!(ascii_names, ascii, "{source:?}");
    }
}

#[test]
fn long_literal_runs_and_unicode_newlines() {
    let raw = format!("'''{}é\r\n{}😀\rfin'''\n", "a".repeat(80), "b".repeat(80));
    let decoded = decode(raw.as_bytes()).unwrap();
    assert!(!decoded.contains('\r'));
    assert!(decoded.contains("é\n"));
    assert!(decoded.contains("😀\nfin"));
    let tokens = tokenize(&decoded).unwrap();
    assert_eq!(tokens[0].kind, TokenKind::String);
    assert_eq!(tokens[0].span.text(&decoded), decoded.trim_end());
    assert_eq!(tokens[1].kind, TokenKind::Newline);
}

#[test]
fn long_formatted_literal_runs_preserve_braces_and_escapes() {
    let src = format!(
        "f\"{}{{{{x}}}}{}{{name}}\"\n",
        "é".repeat(40),
        "a".repeat(80)
    );
    let tokens = tokenize(&src).unwrap();
    let kinds: Vec<_> = tokens.iter().map(|token| token.kind).collect();
    assert_eq!(
        kinds,
        [
            TokenKind::FstringStart,
            TokenKind::FstringMiddle,
            TokenKind::Lbrace,
            TokenKind::Name,
            TokenKind::Rbrace,
            TokenKind::FstringEnd,
            TokenKind::Newline,
            TokenKind::EndMarker
        ]
    );
}

#[test]
fn formfeed_resets_indentation_and_blank_whitespace_is_ignored() {
    assert_dump(
        b"if x:\n    y\n \t \n    \x0c    z\n\n",
        "\
NAME 1:0-1:2
NAME 1:3-1:4
COLON 1:4-1:5
NEWLINE 1:5-1:6
INDENT 2:0-2:4
NAME 2:4-2:5
NEWLINE 2:5-2:6
NAME 4:9-4:10
NEWLINE 4:10-4:11
DEDENT 6:0-6:0
ENDMARKER 6:0-6:0
",
    );
}

#[test]
fn all_numeric_forms_keep_their_source_spelling() {
    assert_dump(
        b"(0, 00_0, 0b_10, 0o7_1, 0x_fF, .5, 1., 1_2.3_4e-5_6, 01j, 2J)\n",
        "\
LPAR 1:0-1:1
NUMBER 1:1-1:2
COMMA 1:2-1:3
NUMBER 1:4-1:8
COMMA 1:8-1:9
NUMBER 1:10-1:15
COMMA 1:15-1:16
NUMBER 1:17-1:22
COMMA 1:22-1:23
NUMBER 1:24-1:29
COMMA 1:29-1:30
NUMBER 1:31-1:33
COMMA 1:33-1:34
NUMBER 1:35-1:37
COMMA 1:37-1:38
NUMBER 1:39-1:51
COMMA 1:51-1:52
NUMBER 1:53-1:56
COMMA 1:56-1:57
NUMBER 1:58-1:60
RPAR 1:60-1:61
NEWLINE 1:61-1:62
ENDMARKER 2:0-2:0
",
    );
}

#[test]
fn nested_same_quote_fstrings_and_format_fields() {
    assert_dump(
        b"f\"a{{b}}{f\"{x}\"!r:>{w}}\"\n",
        "\
FSTRING_START 1:0-1:2
FSTRING_MIDDLE 1:2-1:8
LBRACE 1:8-1:9
FSTRING_START 1:9-1:11
LBRACE 1:11-1:12
NAME 1:12-1:13
RBRACE 1:13-1:14
FSTRING_END 1:14-1:15
EXCLAMATION 1:15-1:16
NAME 1:16-1:17
COLON 1:17-1:18
FSTRING_MIDDLE 1:18-1:19
LBRACE 1:19-1:20
NAME 1:20-1:21
RBRACE 1:21-1:22
RBRACE 1:22-1:23
FSTRING_END 1:23-1:24
NEWLINE 1:24-1:25
ENDMARKER 2:0-2:0
",
    );
}

#[test]
fn template_debug_conversion_and_escaped_braces() {
    assert_dump(
        b"t\"{{{ x = !s:{w}}}}\"\n",
        "\
TSTRING_START 1:0-1:2
TSTRING_MIDDLE 1:2-1:4
LBRACE 1:4-1:5
NAME 1:6-1:7
EQUAL 1:8-1:9
EXCLAMATION 1:10-1:11
NAME 1:11-1:12
COLON 1:12-1:13
LBRACE 1:13-1:14
NAME 1:14-1:15
RBRACE 1:15-1:16
RBRACE 1:16-1:17
TSTRING_MIDDLE 1:17-1:19
TSTRING_END 1:19-1:20
NEWLINE 1:20-1:21
ENDMARKER 2:0-2:0
",
    );
}

#[test]
fn replacement_fields_allow_comments_and_newlines() {
    assert_dump(
        b"f\"{(x # comment\n + y)=!r}\"\n",
        "\
FSTRING_START 1:0-1:2
LBRACE 1:2-1:3
LPAR 1:3-1:4
NAME 1:4-1:5
PLUS 2:1-2:2
NAME 2:3-2:4
RPAR 2:4-2:5
EQUAL 2:5-2:6
EXCLAMATION 2:6-2:7
NAME 2:7-2:8
RBRACE 2:8-2:9
FSTRING_END 2:9-2:10
NEWLINE 2:10-2:11
ENDMARKER 3:0-3:0
",
    );
}

#[test]
fn soft_keywords_and_nfkc_identifiers_keep_original_spans() {
    let src = "match = case = type = _ = K = café\n";
    assert_dump(
        src.as_bytes(),
        "\
NAME 1:0-1:5
EQUAL 1:6-1:7
NAME 1:8-1:12
EQUAL 1:13-1:14
NAME 1:15-1:19
EQUAL 1:20-1:21
NAME 1:22-1:23
EQUAL 1:24-1:25
NAME 1:26-1:27
EQUAL 1:28-1:29
NAME 1:30-1:34
NEWLINE 1:34-1:35
ENDMARKER 2:0-2:0
",
    );
    let keywords: Vec<_> = tokenize(src)
        .unwrap()
        .into_iter()
        .filter(|token| token.kind == TokenKind::Name)
        .map(|token| token.keyword)
        .collect();
    assert_eq!(
        keywords,
        [
            Some(Keyword::Match),
            Some(Keyword::Case),
            Some(Keyword::Type),
            Some(Keyword::Underscore),
            None,
            None
        ]
    );
}

#[test]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "Source snippets intentionally contain Python interpolation syntax."
)]
fn lexical_errors_have_the_real_tokenizers_line_and_class() {
    for source in [
        "1__2",
        "1_",
        "0x",
        "0b2",
        "0o8",
        "01",
        "123abc",
        "1e",
        "1e+",
        "a²",
        ")",
        "([)]",
        "(\n\n",
        "\"a\n",
        "\"\"\"a\nb",
        "f\"a\n",
        "f\"}\"",
        "f\"{x",
        "f\"{x:\n}\"",
        "f\"{x:{y:{z:{a}}}}\"",
        "x\\ y",
        "x\\\n",
    ] {
        let source = format!("\n\n{source}");
        let error = tokenize(&source).expect_err(&source);
        assert_eq!(
            (error.kind, error.line),
            (SyntaxErrorKind::Syntax, 3),
            "{source:?}"
        );
    }
    for (source, kind) in [
        ("\n\nif x:\n    y\n  z", SyntaxErrorKind::Indentation),
        ("\n\nif x:\n\ty\n        z", SyntaxErrorKind::Tab),
    ] {
        let error = tokenize(source).unwrap_err();
        assert_eq!((error.kind, error.line), (kind, 5));
    }
}

#[test]
fn nested_templates_use_independent_modes() {
    assert_dump(
        b"t\"{t\"{x}\"}\"\n",
        "\
TSTRING_START 1:0-1:2
LBRACE 1:2-1:3
TSTRING_START 1:3-1:5
LBRACE 1:5-1:6
NAME 1:6-1:7
RBRACE 1:7-1:8
TSTRING_END 1:8-1:9
RBRACE 1:9-1:10
TSTRING_END 1:10-1:11
NEWLINE 1:11-1:12
ENDMARKER 2:0-2:0
",
    );
}

#[test]
fn raw_bytes_and_triple_quoted_strings() {
    assert_dump(
        b"a = r'\\\\'\nb = br\"a\\\"b\"\nc = \"\"\"x\ny\"\"\"\n",
        "\
NAME 1:0-1:1
EQUAL 1:2-1:3
STRING 1:4-1:9
NEWLINE 1:9-1:10
NAME 2:0-2:1
EQUAL 2:2-2:3
STRING 2:4-2:12
NEWLINE 2:12-2:13
NAME 3:0-3:1
EQUAL 3:2-3:3
STRING 3:4-4:4
NEWLINE 4:4-4:5
ENDMARKER 5:0-5:0
",
    );
}

#[test]
fn raw_and_named_unicode_escapes_have_different_braces() {
    assert_dump(
        b"rf\"\\N{x}{{z}}\"\n",
        "\
FSTRING_START 1:0-1:3
FSTRING_MIDDLE 1:3-1:5
LBRACE 1:5-1:6
NAME 1:6-1:7
RBRACE 1:7-1:8
FSTRING_MIDDLE 1:8-1:13
FSTRING_END 1:13-1:14
NEWLINE 1:14-1:15
ENDMARKER 2:0-2:0
",
    );
    assert_dump(
        b"f\"\\N{SPACE}{{a}}{x}\"\n",
        "\
FSTRING_START 1:0-1:2
FSTRING_MIDDLE 1:2-1:16
LBRACE 1:16-1:17
NAME 1:17-1:18
RBRACE 1:18-1:19
FSTRING_END 1:19-1:20
NEWLINE 1:20-1:21
ENDMARKER 2:0-2:0
",
    );
}

#[test]
fn triple_fstring_middle_crosses_line_boundaries() {
    assert_dump(
        b"f\"\"\"first\n{x:>{w}}\nlast\"\"\"\n",
        "\
FSTRING_START 1:0-1:4
FSTRING_MIDDLE 1:4-2:0
LBRACE 2:0-2:1
NAME 2:1-2:2
COLON 2:2-2:3
FSTRING_MIDDLE 2:3-2:4
LBRACE 2:4-2:5
NAME 2:5-2:6
RBRACE 2:6-2:7
RBRACE 2:7-2:8
FSTRING_MIDDLE 2:8-3:4
FSTRING_END 3:4-3:7
NEWLINE 3:7-3:8
ENDMARKER 4:0-4:0
",
    );
}

#[test]
fn join_controls_are_valid_only_inside_identifiers() {
    assert_dump(
        "a\u{200c} = a\u{200d} = 1\n".as_bytes(),
        "\
NAME 1:0-1:2
EQUAL 1:3-1:4
NAME 1:5-1:7
EQUAL 1:8-1:9
NUMBER 1:10-1:11
NEWLINE 1:11-1:12
ENDMARKER 2:0-2:0
",
    );
    assert_eq!(tokenize("\n\u{200c}a").unwrap_err().line, 2);
    assert_eq!(tokenize("\n\u{200d}a").unwrap_err().line, 2);
}

#[test]
fn prefix_preserves_tokens_before_an_invalid_character_on_line_three() {
    let src = "x = 1\ny = 2\n$ trailing\n";
    let lexed = tokenize_prefix(src);
    let error = lexed.error.as_ref().expect("invalid character");
    assert_eq!(error.line, 3);
    assert_eq!(
        write_tokens(src, &lexed.tokens),
        "\
NAME 1:0-1:1
EQUAL 1:2-1:3
NUMBER 1:4-1:5
NEWLINE 1:5-1:6
NAME 2:0-2:1
EQUAL 2:2-2:3
NUMBER 2:4-2:5
NEWLINE 2:5-2:6
ENDMARKER 3:0-3:0
"
    );
    let end = lexed.tokens.last().expect("synthetic end marker");
    assert_eq!(end.span.lo, error.span.lo);
    assert!(end.span.is_empty());
    assert_eq!(tokenize(src).unwrap_err(), *error);
}

#[test]
fn prefix_does_not_emit_an_unterminated_string_or_a_final_newline() {
    let src = "x = 1\nvalue = \"unfinished\n";
    let lexed = tokenize_prefix(src);
    assert_eq!(lexed.error.as_ref().expect("unterminated string").line, 2);
    assert_eq!(
        write_tokens(src, &lexed.tokens),
        "\
NAME 1:0-1:1
EQUAL 1:2-1:3
NUMBER 1:4-1:5
NEWLINE 1:5-1:6
NAME 2:0-2:5
EQUAL 2:6-2:7
ENDMARKER 2:8-2:8
"
    );
}

#[test]
fn prefix_of_an_unclosed_bracket_includes_tokens_through_eof() {
    let src = "x = (\n  1 + 2\n";
    let lexed = tokenize_prefix(src);
    let error = lexed.error.as_ref().expect("unclosed bracket");
    assert_eq!((error.line, error.span.lo), (1, 4));
    assert_eq!(
        write_tokens(src, &lexed.tokens),
        "\
NAME 1:0-1:1
EQUAL 1:2-1:3
LPAR 1:4-1:5
NUMBER 2:2-2:3
PLUS 2:4-2:5
NUMBER 2:6-2:7
ENDMARKER 1:4-1:4
"
    );
    assert_eq!(lexed.tokens.last().unwrap().span.lo, error.span.lo);
}

#[test]
fn successful_prefix_matches_the_complete_token_stream() {
    let src = "if x:\n    y\n";
    let lexed = tokenize_prefix(src);
    assert!(lexed.error.is_none());
    assert_eq!(lexed.tokens, tokenize(src).unwrap());
}

fn assert_decode_error(raw: &[u8], line: u32, message: &str) {
    let error = decode(raw).unwrap_err();
    assert_eq!(error.kind, SyntaxErrorKind::Syntax);
    assert_eq!(error.line, line);
    assert_eq!(error.message.as_ref(), message);
}

#[test]
fn unknown_cookies_preserve_the_written_encoding_name() {
    assert_decode_error(b"# coding: XyZ\nx=1", 0, "unknown encoding: XyZ");
    assert_decode_error(b"#coding:XYZ_UTF\nx=1", 0, "unknown encoding: XYZ_UTF");
    assert_decode_error(
        b"\xef\xbb\xbf#coding:XYZ_UTF\nx=1",
        1,
        "encoding problem: XYZ_UTF with BOM",
    );
}

#[test]
fn bom_conflicts_use_python_cookie_normalization() {
    for (raw, line, message) in [
        (
            &b"\xef\xbb\xbf# coding: latin-1\nx=1"[..],
            1,
            "encoding problem: iso-8859-1 with BOM",
        ),
        (
            &b"\xef\xbb\xbf#coding:LaTiN_1_XYZ\nx=1"[..],
            1,
            "encoding problem: iso-8859-1 with BOM",
        ),
        (
            &b"\xef\xbb\xbf\n# coding: ISO8859-1\nx=1"[..],
            2,
            "encoding problem: ISO8859-1 with BOM",
        ),
        (
            &b"\xef\xbb\xbf# coding: LATIN1\nx=1"[..],
            1,
            "encoding problem: LATIN1 with BOM",
        ),
        (
            &b"\xef\xbb\xbf# coding: UTF8\nx=1"[..],
            1,
            "encoding problem: UTF8 with BOM",
        ),
        (
            &b"\xef\xbb\xbf# coding: US-ASCII\nx=1"[..],
            1,
            "encoding problem: US-ASCII with BOM",
        ),
    ] {
        assert_decode_error(raw, line, message);
    }
}

#[test]
fn native_utf8_errors_use_the_bad_byte_and_its_physical_line() {
    for (raw, line, message) in [
        (
            &b"\xff"[..],
            1,
            "Non-UTF-8 code starting with '\\xff' on line 1, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"\n#\xff"[..],
            2,
            "Non-UTF-8 code starting with '\\xff' on line 2, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"# coding: utf-8\nx=\"\xff\"\n"[..],
            2,
            "Non-UTF-8 code starting with '\\xff' on line 2, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"\xef\xbb\xbf\xff"[..],
            1,
            "Non-UTF-8 code starting with '\\xff' on line 1, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"\n\xc3"[..],
            2,
            "Non-UTF-8 code starting with '\\xc3' on line 2, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"\n\xe2\x82"[..],
            2,
            "Non-UTF-8 code starting with '\\xe2' on line 2, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"\r\n\xff"[..],
            2,
            "Non-UTF-8 code starting with '\\xff' on line 2, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
    ] {
        assert_decode_error(raw, line, message);
    }
}

#[test]
fn recoded_utf8_errors_use_normalized_codec_positions_and_ranges() {
    for (raw, message) in [
        (
            &b"# coding: utf8\nx=\"\xff\"\n"[..],
            "'utf-8' codec can't decode byte 0xff in position 18: invalid start byte",
        ),
        (
            &b"#coding:utf8\r\nx=\"\xff\""[..],
            "'utf-8' codec can't decode byte 0xff in position 16: invalid start byte",
        ),
        (
            &b"#coding:utf8\n\xe2a"[..],
            "'utf-8' codec can't decode byte 0xe2 in position 13: invalid continuation byte",
        ),
        (
            &b"#coding:utf8\n\xe2\x82"[..],
            "'utf-8' codec can't decode bytes in position 13-14: invalid continuation byte",
        ),
        (
            &b"#coding:utf8\nx=\"\xf0\x90\x80"[..],
            "'utf-8' codec can't decode bytes in position 16-18: invalid continuation byte",
        ),
        (
            &b"#coding:utf8\n\xed\xa0\x80"[..],
            "'utf-8' codec can't decode byte 0xed in position 13: invalid continuation byte",
        ),
        (
            &b"#coding:utf8\n\xf4\x90\x80\x80"[..],
            "'utf-8' codec can't decode byte 0xf4 in position 13: invalid continuation byte",
        ),
        (
            &b"#coding:utf--8-sig\n\xff"[..],
            "'utf-8' codec can't decode byte 0xff in position 19: invalid start byte",
        ),
    ] {
        assert_decode_error(raw, 0, message);
    }
}

#[test]
fn ascii_codec_errors_include_the_byte_and_normalized_position() {
    for (raw, message) in [
        (
            &b"# coding: ascii\n#\xff\nx=1"[..],
            "'ascii' codec can't decode byte 0xff in position 17: ordinal not in range(128)",
        ),
        (
            &b"# coding: us-ascii\n#\xff\nx=1"[..],
            "'ascii' codec can't decode byte 0xff in position 20: ordinal not in range(128)",
        ),
        (
            &b"#coding:ascii\r\nx=\"\xff\""[..],
            "'ascii' codec can't decode byte 0xff in position 17: ordinal not in range(128)",
        ),
        (
            &b"#coding:ascii\rx=\"\xff\""[..],
            "'ascii' codec can't decode byte 0xff in position 17: ordinal not in range(128)",
        ),
    ] {
        assert_decode_error(raw, 0, message);
    }
}

#[test]
fn codecs_without_an_injected_lookup_use_unknown_encoding_errors() {
    assert_decode_error(b"# coding: cp1252\nx=1", 0, "unknown encoding: cp1252");
    assert_decode_error(b"# coding: utf-16\nx=1", 0, "unknown encoding: utf-16");
}

fn fake_source_decoder(name: &str, data: &[u8]) -> Result<String, DecodeError> {
    if name != "cp1252" && name != "shift_jis" {
        return Err(DecodeError::UnknownEncoding);
    }
    let mut text = String::new();
    let mut at = 0;
    while let Some(&byte) = data.get(at) {
        if byte.is_ascii() {
            text.push(char::from(byte));
            at += 1;
            continue;
        }
        let ch = if name == "cp1252" {
            match byte {
                0x80 => '€',
                0xe9 => 'é',
                0x81 => {
                    return Err(fake_codec_error(
                        "charmap",
                        byte,
                        at,
                        "character maps to <undefined>",
                    ));
                }
                _ => panic!("unexpected cp1252 fixture byte"),
            }
        } else {
            let Some(&second) = data.get(at + 1) else {
                return Err(fake_codec_error(
                    "shift_jis",
                    byte,
                    at,
                    "incomplete multibyte sequence",
                ));
            };
            let ch = match (byte, second) {
                (0x95, 0xcf) => '変',
                (0x90, 0x94) => '数',
                (0x93, 0xfa) => '日',
                (0x96, 0x7b) => '本',
                (0x82, 0xa0) => 'あ',
                _ => {
                    return Err(fake_codec_error(
                        "shift_jis",
                        byte,
                        at,
                        "illegal multibyte sequence",
                    ));
                }
            };
            at += 1;
            ch
        };
        text.push(ch);
        at += 1;
    }
    Ok(text)
}

fn fake_codec_error(encoding: &str, byte: u8, at: usize, reason: &str) -> DecodeError {
    DecodeError::Invalid {
        message: format!(
            "'{encoding}' codec can't decode byte 0x{byte:02x} in position {at}: {reason}"
        )
        .into(),
        start: at,
        end: at + 1,
    }
}

#[test]
fn injected_encodings_preserve_unicode_source_segments_and_utf8_ast_columns() {
    for (raw, target, literal, target_end, value_start, value_end) in [
        (
            &include_bytes!("fixtures/cp1252_source.py")[..],
            "café",
            "\"€\"",
            5,
            8,
            13,
        ),
        (
            &include_bytes!("fixtures/shift_jis_source.py")[..],
            "変数",
            "\"日本\"",
            6,
            9,
            17,
        ),
    ] {
        let mut decoder = fake_source_decoder;
        let source = decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source: SourceKind::Bytes,
            },
        )
        .unwrap();
        assert!(!source.contains('\r'));
        let ast = parse(&source, Mode::Module).unwrap();
        let Mod::Module { body } = ast.root() else {
            panic!("module root")
        };
        let Stmt::Assign { targets, value, .. } = ast[ast[body][0]] else {
            panic!("assignment")
        };
        let target_span = ast.span(ast[targets][0]);
        let value_span = ast.span(value);
        assert_eq!(target_span.text(&source), target);
        assert_eq!(value_span.text(&source), literal);
        assert_eq!(
            ast.positions(target_span),
            (
                Position { line: 5, col: 0 },
                Position {
                    line: 5,
                    col: target_end
                }
            )
        );
        assert_eq!(
            ast.positions(value_span),
            (
                Position {
                    line: 5,
                    col: value_start
                },
                Position {
                    line: 5,
                    col: value_end
                }
            )
        );
        let mut decoder = fake_source_decoder;
        let file_source = decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source: SourceKind::File {
                    filename: "encoded.py",
                },
            },
        )
        .unwrap();
        assert_eq!(file_source, source);
    }
}

#[test]
fn delegated_byte_compilation_normalizes_input_but_does_not_keep_a_virtual_newline() {
    let raw = b"#coding:cp1252\r\nx='\x80'";
    let mut decoder = |name: &str, data: &[u8]| {
        assert_eq!(name, "cp1252");
        assert_eq!(data, b"#coding:cp1252\nx='\x80'\n");
        fake_source_decoder(name, data)
    };
    let source = decode_with_options(
        raw,
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::Bytes,
        },
    )
    .unwrap();
    assert_eq!(source, "#coding:cp1252\nx='€'");
    let mut decoder = |name: &str, data: &[u8]| {
        assert_eq!(data, raw);
        fake_source_decoder(name, data)
    };
    let source = decode_with_options(
        raw,
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::File {
                filename: "source.py",
            },
        },
    )
    .unwrap();
    assert_eq!(source, "#coding:cp1252\nx='€'");
}

#[test]
fn injected_lookup_and_decode_failures_follow_the_selected_entry_point() {
    for (raw, source, line, message) in [
        (
            &b"#coding:XYZ\nx=1\n"[..],
            SourceKind::Bytes,
            0,
            "unknown encoding: XYZ",
        ),
        (
            &b"#coding:XYZ\nx=1\n"[..],
            SourceKind::File {
                filename: "source.py",
            },
            0,
            "unknown encoding: XYZ",
        ),
        (
            &b"#coding:cp1252\nx=\"\x81\"\n"[..],
            SourceKind::Bytes,
            0,
            "'charmap' codec can't decode byte 0x81 in position 18: character maps to <undefined>",
        ),
        (
            &b"#coding:cp1252\nx=\"\x81\"\n"[..],
            SourceKind::File {
                filename: "source.py",
            },
            0,
            "'charmap' codec can't decode byte 0x81 in position 4: character maps to <undefined>",
        ),
        (
            &b"#coding:shift_jis\nx=\"\x82"[..],
            SourceKind::Bytes,
            0,
            "'shift_jis' codec can't decode byte 0x82 in position 21: illegal multibyte sequence",
        ),
        (
            &b"#coding:shift_jis\nx=\"\x82"[..],
            SourceKind::File {
                filename: "source.py",
            },
            1,
            "(unicode error) 'shift_jis' codec can't decode byte 0x82 in position 0: incomplete multibyte sequence",
        ),
        (
            &b"#coding:shift_jis\nx=1\ny=\"\x82"[..],
            SourceKind::File {
                filename: "source.py",
            },
            2,
            "(unicode error) 'shift_jis' codec can't decode byte 0x82 in position 0: incomplete multibyte sequence",
        ),
    ] {
        let mut decoder = fake_source_decoder;
        let error = decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source,
            },
        )
        .unwrap_err();
        assert_eq!(error.line, line);
        assert_eq!(error.message.as_ref(), message);
    }
}

#[test]
fn injected_codec_names_preserve_non_native_cookie_spelling() {
    let raw = b"#coding:ShIfT_JiS\nx=1";
    let mut decoder = |name: &str, data: &[u8]| {
        assert_eq!(name, "ShIfT_JiS");
        Ok(String::from_utf8(data.to_vec()).unwrap())
    };
    assert_eq!(
        decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source: SourceKind::Bytes,
            }
        )
        .unwrap(),
        "#coding:ShIfT_JiS\nx=1"
    );
}

#[test]
fn codec_value_errors_use_the_original_message() {
    for (source, message) in [
        (SourceKind::Bytes, "bad codec value"),
        (
            SourceKind::File {
                filename: "source.py",
            },
            "bad codec value",
        ),
    ] {
        let mut decoder = |_: &str, _: &[u8]| {
            Err(DecodeError::Other {
                message: "bad codec value".into(),
            })
        };
        let error = decode_with_options(
            b"#coding:custom\nx=1\n",
            DecodeOptions {
                decoder: Some(&mut decoder),
                source,
            },
        )
        .unwrap_err();
        assert_eq!(error.line, 0);
        assert_eq!(error.message.as_ref(), message);
    }
}

#[test]
fn codec_generated_nul_truncates_byte_source_but_is_a_located_file_error() {
    let raw = b"#coding:unicode_escape\nx='\\0'\n";
    let mut decoder = |_: &str, _: &[u8]| Ok("#coding:unicode_escape\nx='\0'\n".to_owned());
    let source = decode_with_options(
        raw,
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::Bytes,
        },
    )
    .unwrap();
    assert_eq!(source, "#coding:unicode_escape\nx='");
    let error = parse(&source, Mode::Module).unwrap_err();
    assert_eq!(error.line, 2);
    assert!(error.message.starts_with("unterminated string literal"));
    let error = decode_with_options(
        raw,
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::File {
                filename: "source.py",
            },
        },
    )
    .unwrap_err();
    assert_eq!(
        error.message.as_ref(),
        "source code cannot contain null bytes"
    );
    assert_eq!(error.line, 2);
    assert_eq!(error.span.text("#coding:unicode_escape\nx='\0'\n"), "x='");
}

#[test]
fn file_native_encoding_errors_differ_from_byte_compilation() {
    for (raw, line, message) in [
        (
            &b"x=\"\xff\"\n"[..],
            1,
            "Non-UTF-8 code starting with '\\xff' in file source.py on line 1, but no encoding declared; see https://peps.python.org/pep-0263/ for details",
        ),
        (
            &b"#coding:utf-8\nx=\"\xff\"\n"[..],
            2,
            "(unicode error) 'utf-8' codec can't decode byte 0xff in position 3: invalid start byte",
        ),
        (
            &b"#coding:utf-8\nx=\"\xe2\x82"[..],
            2,
            "(unicode error) 'utf-8' codec can't decode bytes in position 3-4: invalid continuation byte",
        ),
        (
            &b"#coding:utf8\nx=\"\xc3"[..],
            1,
            "(unicode error) 'utf-8' codec can't decode byte 0xc3 in position 0: unexpected end of data",
        ),
        (
            &b"#coding:ascii\nx=\"\xff\"\n"[..],
            0,
            "'ascii' codec can't decode byte 0xff in position 4: ordinal not in range(128)",
        ),
    ] {
        let error = decode_with_options(
            raw,
            DecodeOptions {
                source: SourceKind::File {
                    filename: "source.py",
                },
                ..DecodeOptions::default()
            },
        )
        .unwrap_err();
        assert_eq!(error.line, line);
        assert_eq!(error.message.as_ref(), message);
    }
}

#[test]
fn file_nul_errors_locate_the_decoded_line_prefix() {
    for (raw, text, line, prefix) in [
        (&b"x=\0"[..], "x=\0", 1, "x="),
        (&b"\nabc\0tail\n"[..], "\nabc\0tail\n", 2, "abc"),
        (&b"x=1\r\ny=\0z"[..], "x=1\ny=\0z", 2, "y="),
        (
            &b"#coding:cp1252\ncaf\xe9=\"\0\"\n"[..],
            "#coding:cp1252\ncafé=\"\0\"\n",
            2,
            "café=\"",
        ),
        (&b"#\0coding:XYZ\nx=1"[..], "#\0coding:XYZ\nx=1", 1, "#"),
        (&b"x=\0\xff\n"[..], "x=\0", 1, "x="),
        (
            &b"#coding:utf-8\nx=\0\xff\n"[..],
            "#coding:utf-8\nx=\0",
            2,
            "x=",
        ),
        (
            &b"#coding:shift_jis\nx=\0\n\x82"[..],
            "#coding:shift_jis\nx=\0",
            2,
            "x=",
        ),
    ] {
        let mut decoder = fake_source_decoder;
        let error = decode_with_options(
            raw,
            DecodeOptions {
                decoder: Some(&mut decoder),
                source: SourceKind::File { filename: "nul.py" },
            },
        )
        .unwrap_err();
        assert_eq!(
            error.message.as_ref(),
            "source code cannot contain null bytes"
        );
        assert_eq!(error.line, line);
        assert_eq!(error.span.text(text), prefix);
    }
    let mut decoder = fake_source_decoder;
    let error = decode_with_options(
        b"#coding:XYZ\nx=\0",
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::File { filename: "nul.py" },
        },
    )
    .unwrap_err();
    assert_eq!(error.message.as_ref(), "unknown encoding: XYZ");
    assert_eq!(error.line, 0);
}

#[test]
fn native_and_unicode_sources_do_not_consult_the_registry() {
    let mut decoder = |_: &str, _: &[u8]| -> Result<String, DecodeError> {
        panic!("native source must not use the registry")
    };
    let source = decode_with_options(
        include_bytes!("fixtures/utf8_sig_conflicting_cookie.py"),
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::Bytes,
        },
    )
    .unwrap();
    assert!(source.starts_with("# tier: 4\n# coding: utf-8-sig\n"));
    let source = decode_with_options(
        "\u{feff}# coding: cp1252\r\né=1\r".as_bytes(),
        DecodeOptions {
            decoder: Some(&mut decoder),
            source: SourceKind::Unicode,
        },
    )
    .unwrap();
    assert_eq!(source, "\u{feff}# coding: cp1252\né=1\n");
    let error = decode_with_options(
        b"# coding: cp1252\n\0",
        DecodeOptions {
            source: SourceKind::Unicode,
            ..DecodeOptions::default()
        },
    )
    .unwrap_err();
    assert_eq!(error.line, 0);
}

#[test]
fn all_python_aliases_of_the_supported_source_encodings_are_accepted() {
    for alias in [
        "cp65001",
        "u8",
        "utf",
        "utf8",
        "utf8_ucs2",
        "utf8_ucs4",
        "utf_8",
        "utf-8-sig",
        "utf-8-foo",
        "UTF--8-SIG",
        "646",
        "ansi_x3.4_1968",
        "ansi_x3.4_1986",
        "ansi_x3_4_1968",
        "ascii",
        "cp367",
        "csascii",
        "ibm367",
        "iso646_us",
        "iso_646.irv_1991",
        "iso_ir_6",
        "us",
        "us_ascii",
        "us-ascii",
    ] {
        let source = format!("# coding: {alias}\nx=1\n");
        assert_eq!(decode(source.as_bytes()).unwrap(), source);
    }
    for alias in [
        "8859",
        "cp819",
        "csisolatin1",
        "ibm819",
        "iso8859",
        "iso8859_1",
        "iso_8859_1",
        "iso_8859_1_1987",
        "iso_ir_100",
        "l1",
        "latin",
        "latin1",
        "latin_1",
        "latin-1",
        "iso-8859-1",
        "iso8859-1",
        "latin-1-foo",
    ] {
        let header = format!("# coding: {alias}\n");
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(b"\xff=1\n");
        assert_eq!(decode(&raw).unwrap(), format!("{header}ÿ=1\n"));
    }
}

#[test]
fn decoding_bom_aliases_cookies_and_universal_newlines() {
    assert!(matches!(decode(b"x\n").unwrap(), Cow::Borrowed(_)));
    assert_eq!(decode(b"\xef\xbb\xbfx\r\ny\rz\n").unwrap(), "x\ny\nz\n");
    assert_eq!(
        decode(b"# coding: latin_1\r\n\xff = 1\r").unwrap(),
        "# coding: latin_1\nÿ = 1\n"
    );
    assert_eq!(
        decode(b"# hi\r# coding: iso-8859-1\r\xe9=1").unwrap(),
        "# hi\n# coding: iso-8859-1\né=1"
    );
    assert!(decode(b"x=1\n# coding: unknown\n").is_ok());
    assert!(decode(b"\n\n# coding: unknown\n").is_ok());
    for (raw, line) in [
        (&b"x=1\n\0"[..], 0),
        (&b"# coding: unknown\nx=1"[..], 0),
        (&b"\xef\xbb\xbf# coding: latin-1\nx=1"[..], 1),
        (&b"\xef\xbb\xbf\n# coding: utf8\nx=1"[..], 2),
        (&b"\n\xff"[..], 2),
        (&b"# coding: utf-8\n\xff"[..], 2),
        (&b"# coding: utf8\n\xff"[..], 0),
        (&b"# coding: ascii\n\xff"[..], 0),
    ] {
        assert_eq!(decode(raw).unwrap_err().line, line, "{raw:?}");
    }
}
