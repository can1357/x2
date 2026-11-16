//! CPython `_string` parser tuples and incremental post-error iterator behavior.

mod support;

use abi::Value;
use objects::string::Str;
use objects::{Exc, Gc, Rt, format, repr, string};

fn text(rt: &mut Rt, input: &str) -> Gc<Str> {
    Gc::<Str>::downcast(string::from_str(rt, input).expect("input")).expect("str")
}

fn parser_repr(rt: &mut Rt, input: Gc<Str>, cursor: &mut usize) -> Option<String> {
    format::formatter_parser_next(rt, input, cursor)
        .expect("parser item")
        .map(|value| {
            let value = repr::repr(rt, value).expect("tuple repr");
            support::text(value)
        })
}

fn field_repr(rt: &mut Rt, input: Gc<Str>, cursor: &mut usize) -> Option<String> {
    format::formatter_field_name_next(rt, input, cursor)
        .expect("field item")
        .map(|value| {
            let value = repr::repr(rt, value).expect("tuple repr");
            support::text(value)
        })
}

#[test]
fn parser_yields_literal_chunks_escaped_braces_and_unevaluated_fields() {
    let mut runtime = support::Runtime::new();
    let input = text(&mut runtime, "a{{{x!r:{w}.{p}f}}}z");
    let mut cursor = 0;
    for expected in [
        "('a{', None, None, None)",
        "('', 'x', '{w}.{p}f', 'r')",
        "('}', None, None, None)",
        "('z', None, None, None)",
    ] {
        assert_eq!(
            parser_repr(&mut runtime, input, &mut cursor).as_deref(),
            Some(expected)
        );
    }
    assert_eq!(cursor, string::len(input));
    assert!(parser_repr(&mut runtime, input, &mut cursor).is_none());
    for (source, expected) in [
        ("{a.}", "('', 'a.', '', None)"),
        ("{a!z}", "('', 'a', '', 'z')"),
        ("{a:{b:{c}}}", "('', 'a', '{b:{c}}', None)"),
        ("{a:{{}}}", "('', 'a', '{{}}', None)"),
        ("{a[foo!r]}", "('', 'a[foo!r]', '', None)"),
        ("{a[x]b}", "('', 'a[x]b', '', None)"),
    ] {
        let input = text(&mut runtime, source);
        let mut cursor = 0;
        assert_eq!(
            parser_repr(&mut runtime, input, &mut cursor).as_deref(),
            Some(expected)
        );
        assert!(parser_repr(&mut runtime, input, &mut cursor).is_none());
    }
}

#[test]
fn parser_terminal_errors_consume_the_input() {
    let mut runtime = support::Runtime::new();
    for (source, message) in [
        ("{", "Single '{' encountered in format string"),
        ("}", "Single '}' encountered in format string"),
        ("{a[}", "expected '}' before end of string"),
        ("{0!}", "unmatched '{' in format spec"),
        (
            "{0!",
            "end of string while looking for conversion specifier",
        ),
    ] {
        let input = text(&mut runtime, source);
        let mut cursor = 0;
        let result = format::formatter_parser_next(&mut runtime, input, &mut cursor);
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        assert_eq!(cursor, string::len(input));
        runtime.expect_err(result, Exc::ValueError);
        assert!(parser_repr(&mut runtime, input, &mut cursor).is_none());
    }
}

#[test]
fn parser_resumes_after_consuming_the_offending_character() {
    let mut runtime = support::Runtime::new();
    let input = text(&mut runtime, "{a{b}}TAIL{x}");
    let mut cursor = 0;
    let result = format::formatter_parser_next(&mut runtime, input, &mut cursor);
    assert_eq!(
        support::describe_pending(&runtime),
        "ValueError: unexpected '{' in field name"
    );
    assert_eq!(cursor, 3);
    runtime.expect_err(result, Exc::ValueError);
    assert_eq!(
        parser_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("('b}', None, None, None)")
    );
    assert_eq!(cursor, 6);
    assert_eq!(
        parser_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("('TAIL', 'x', '', None)")
    );
    let input = text(&mut runtime, "{0!rr}TAIL{x}");
    let mut cursor = 0;
    for (position, message) in [
        (5, "expected ':' after conversion specifier"),
        (6, "Single '}' encountered in format string"),
    ] {
        let result = format::formatter_parser_next(&mut runtime, input, &mut cursor);
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        assert_eq!(cursor, position);
        runtime.expect_err(result, Exc::ValueError);
    }
    assert_eq!(
        parser_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("('TAIL', 'x', '', None)")
    );
    let input = text(&mut runtime, "{a!}TAIL{x}");
    let mut cursor = 0;
    let result = format::formatter_parser_next(&mut runtime, input, &mut cursor);
    runtime.expect_err(result, Exc::ValueError);
    assert_eq!(cursor, 5);
    assert_eq!(
        parser_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("('AIL', 'x', '', None)")
    );
}

#[test]
fn field_names_split_numeric_keys_and_unicode_code_point_offsets() {
    let mut runtime = support::Runtime::new();
    let input = text(&mut runtime, "٠١.a[２][-1][x].z");
    let (first, mut cursor) =
        format::formatter_field_name_first(&mut runtime, input).expect("first");
    assert_eq!(first.as_int(), 1);
    assert_eq!(cursor, 2);
    for (expected, position) in [
        ("(True, 'a')", 4),
        ("(False, 2)", 7),
        ("(False, '-1')", 11),
        ("(False, 'x')", 14),
        ("(True, 'z')", 16),
    ] {
        assert_eq!(
            field_repr(&mut runtime, input, &mut cursor).as_deref(),
            Some(expected)
        );
        assert_eq!(cursor, position);
    }
    assert!(field_repr(&mut runtime, input, &mut cursor).is_none());
    for (source, expected) in [("", ""), ("a]b", "a]b")] {
        let input = text(&mut runtime, source);
        let (first, mut cursor) =
            format::formatter_field_name_first(&mut runtime, input).expect("first");
        assert_eq!(support::text(first), expected);
        assert!(field_repr(&mut runtime, input, &mut cursor).is_none());
    }
    let input = text(&mut runtime, "🦀{x[é]!r:>{w}}");
    let mut cursor = 0;
    assert_eq!(
        parser_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("('🦀', 'x[é]', '>{w}', 'r')")
    );
    assert_eq!(cursor, string::len(input));
}

#[test]
fn field_iterator_errors_advance_without_discarding_the_rest() {
    let mut runtime = support::Runtime::new();
    let input = text(&mut runtime, "a[]tail.z");
    let (_, mut cursor) = format::formatter_field_name_first(&mut runtime, input).expect("first");
    for (position, message) in [
        (3, "Empty attribute in format string"),
        (
            4,
            "Only '.' or '[' may follow ']' in format field specifier",
        ),
        (
            5,
            "Only '.' or '[' may follow ']' in format field specifier",
        ),
        (
            6,
            "Only '.' or '[' may follow ']' in format field specifier",
        ),
        (
            7,
            "Only '.' or '[' may follow ']' in format field specifier",
        ),
    ] {
        let result = format::formatter_field_name_next(&mut runtime, input, &mut cursor);
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        assert_eq!(cursor, position);
        runtime.expect_err(result, Exc::ValueError);
    }
    assert_eq!(
        field_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("(True, 'z')")
    );
    for (source, message) in [
        ("a.", "Empty attribute in format string"),
        ("a[", "Missing ']' in format string"),
    ] {
        let input = text(&mut runtime, source);
        let (_, mut cursor) =
            format::formatter_field_name_first(&mut runtime, input).expect("first");
        let result = format::formatter_field_name_next(&mut runtime, input, &mut cursor);
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        assert_eq!(cursor, string::len(input));
        runtime.expect_err(result, Exc::ValueError);
        assert!(field_repr(&mut runtime, input, &mut cursor).is_none());
    }
    let input = text(&mut runtime, "a..b");
    let (_, mut cursor) = format::formatter_field_name_first(&mut runtime, input).expect("first");
    let result = format::formatter_field_name_next(&mut runtime, input, &mut cursor);
    runtime.expect_err(result, Exc::ValueError);
    assert_eq!(cursor, 2);
    assert_eq!(
        field_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("(True, 'b')")
    );
}

#[test]
fn numeric_field_overflow_consumes_the_index_before_reporting_it() {
    let mut runtime = support::Runtime::new();
    let input = text(&mut runtime, "999999999999999999999foo.x");
    let result = format::formatter_field_name_first(&mut runtime, input);
    assert_eq!(
        support::describe_pending(&runtime),
        "ValueError: Too many decimal digits in format string"
    );
    runtime.expect_err(result, Exc::ValueError);
    let input = text(&mut runtime, "0[999999999999999999999].z");
    let (first, mut cursor) =
        format::formatter_field_name_first(&mut runtime, input).expect("first");
    assert_eq!(first.as_int(), 0);
    let result = format::formatter_field_name_next(&mut runtime, input, &mut cursor);
    assert_eq!(
        support::describe_pending(&runtime),
        "ValueError: Too many decimal digits in format string"
    );
    assert_eq!(cursor, 24);
    runtime.expect_err(result, Exc::ValueError);
    assert_eq!(
        field_repr(&mut runtime, input, &mut cursor).as_deref(),
        Some("(True, 'z')")
    );
}

#[test]
fn formatting_evaluates_the_same_lazily_parsed_field_parts() {
    let mut runtime = support::Runtime::new();
    let value = Value::int(1).expect("int");
    for (source, message) in [
        ("{0.}", "Empty attribute in format string"),
        (
            "{0!",
            "end of string while looking for conversion specifier",
        ),
        ("{0!z}", "Unknown conversion specifier z"),
        ("{0:{0:{0}}}", "Max string recursion exceeded"),
    ] {
        let input = text(&mut runtime, source);
        let result = format::str_format(&mut runtime, input, &[value], Value::MISSING);
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {message}")
        );
        runtime.expect_err(result, Exc::ValueError);
    }
}
