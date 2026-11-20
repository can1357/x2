//! Percent interpolation and replacement fields, including mutation during callbacks.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, complex, descr, dict, format,
    list, string, tuple, typeops,
};

fn template(rt: &mut Rt, text: &str) -> Gc<Str> {
    Gc::<Str>::downcast(string::from_str(rt, text).expect("template")).expect("str")
}

#[test]
fn percent_numeric_flags_and_star_arguments() {
    let mut runtime = support::Runtime::new();
    for (fmt, value, expected) in [
        ("%+08.3d", Value::int(-12).expect("small int"), "-0000012"),
        ("%#08x", Value::int(65).expect("small int"), "0x000041"),
        ("%-08.3f", Value::from_f64(1.25), "1.250   "),
    ] {
        let fmt = template(&mut runtime, fmt);
        let result = format::percent_str(&mut runtime, fmt, value).expect("percent format");
        assert_eq!(support::text(result), expected);
    }
    let args = [
        Value::int(8).expect("width"),
        Value::int(3).expect("precision"),
        Value::from_f64(1.25),
    ];
    let args = tuple::from_slice(&mut runtime, &args).expect("args");
    let fmt = template(&mut runtime, "%*.*f");
    let result = format::percent_str(&mut runtime, fmt, args).expect("star formatting");
    assert_eq!(support::text(result), "   1.250");
}

#[test]
fn percent_text_conversions_truncate_code_points_not_utf8() {
    let mut runtime = support::Runtime::new();
    let value = string::from_str(&mut runtime, "é🦀x").expect("text");
    let fmt = template(&mut runtime, "%.2s");
    let result = format::percent_str(&mut runtime, fmt, value).expect("precision");
    assert_eq!(support::text(result), "é🦀");
    let value = string::from_str(&mut runtime, "é").expect("text");
    let args = tuple::from_slice(&mut runtime, &[value, value]).expect("args");
    let fmt = template(&mut runtime, "%r|%a");
    let result = format::percent_str(&mut runtime, fmt, args).expect("repr conversions");
    assert_eq!(support::text(result), "'é'|'\\xe9'");
    let fmt = template(&mut runtime, "%c");
    let value = Value::int(0xd800).expect("code point");
    let result = format::percent_str(&mut runtime, fmt, value).expect("surrogate character");
    let text = Gc::<Str>::downcast(result).expect("str");
    assert_eq!(string::code_point_at(text, 0), 0xd800);
}

#[test]
fn bytes_and_bytearray_percent_preserve_binary_results() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        roots.set(0, bytes::from_bytes(rt, b"%b:%04x:%a").expect("template"));
        roots.set(1, bytes::from_bytes(rt, &[0, 255]).expect("binary arg"));
        roots.set(2, string::from_str(rt, "é").expect("repr arg"));
        roots.set(
            3,
            tuple::from_slice(rt, &[roots[1], Value::int(15).expect("int"), roots[2]])
                .expect("args"),
        );
        let result = format::percent_bytes(rt, roots[0], roots[3]).expect("bytes interpolation");
        assert_eq!(
            bytes::as_vec(result).expect("bytes"),
            b"\0\xff:000f:'\\xe9'"
        );
        let class = rt.ty(BuiltinType::ByteArray);
        roots.set(
            0,
            typeops::call_type(rt, class, &[roots[0]], Value::NONE).expect("bytearray"),
        );
        let result =
            format::percent_bytes(rt, roots[0], roots[3]).expect("bytearray interpolation");
        assert!(rt.is_exact(result, BuiltinType::ByteArray));
        assert_eq!(
            bytes::as_vec(result).expect("bytearray"),
            b"\0\xff:000f:'\\xe9'"
        );
    });
}

#[test]
fn percent_argument_count_and_unsupported_character_errors() {
    let mut runtime = support::Runtime::new();
    for (fmt, args, expected) in [
        (
            "%q",
            Value::int(0).expect("int"),
            "ValueError: unsupported format %q at position 0",
        ),
        (
            "ab%!",
            Value::int(0).expect("int"),
            "ValueError: stray % at position 2 or unexpected format character '!' at position 3",
        ),
        (
            "%5",
            Value::int(0).expect("int"),
            "ValueError: stray % at position 0",
        ),
        (
            "%d",
            runtime.shared().consts.empty_tuple,
            "TypeError: not enough arguments for format string (got 0)",
        ),
        (
            "%(a)s",
            runtime.shared().consts.empty_tuple,
            "TypeError: format requires a mapping, not tuple",
        ),
        (
            "literal",
            Value::int(0).expect("int"),
            "TypeError: not all arguments converted during string formatting (required 0, got 1)",
        ),
        (
            "%*s",
            Value::from_f64(1.5),
            "TypeError: not enough arguments for format string (got 1)",
        ),
        (
            "%c",
            Value::int(0x11_0000).expect("int"),
            "OverflowError: format argument: %c argument not in range(0x110000)",
        ),
    ] {
        let fmt = template(&mut runtime, fmt);
        let result = format::percent_str(&mut runtime, fmt, args);
        assert!(result.is_err());
        assert_eq!(support::describe_pending(&runtime), expected);
        runtime.clear_exception();
    }
}

#[test]
fn fields_resolve_indices_keywords_conversions_and_nested_specs() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        roots.set(
            0,
            list::from_slice(
                rt,
                &[Value::int(10).expect("int"), Value::int(20).expect("int")],
            )
            .expect("list"),
        );
        roots.set(1, dict::new(rt).expect("kwargs"));
        let map = Gc::<Dict>::downcast(roots[1]).expect("dict");
        roots.set(2, string::from_str(rt, "name").expect("key"));
        roots.set(3, string::from_str(rt, "é").expect("value"));
        dict::setitem(rt, map, roots[2], roots[3]).expect("keyword");
        let fmt = template(rt, "{0[1]}:{name!a}");
        let result = format::str_format(rt, fmt, &roots[..1], roots[1]).expect("field traversal");
        assert_eq!(support::text(result), "20:'\\xe9'");
        roots.set(0, Value::from_f64(1.25));
        roots.set(1, Value::int(8).expect("width"));
        roots.set(2, Value::int(3).expect("precision"));
        let fmt = template(rt, "{0:0{1}.{2}f}");
        let result =
            format::str_format(rt, fmt, &roots[..3], Value::MISSING).expect("nested specs");
        assert_eq!(support::text(result), "0001.250");
        let fmt = template(rt, "{{{0!r}}}");
        let result =
            format::str_format(rt, fmt, &roots[3..4], Value::MISSING).expect("escaped braces");
        assert_eq!(support::text(result), "{'é'}");
        roots.set(0, complex::new(rt, 1.0, 2.0).expect("complex"));
        let fmt = template(rt, "{0.real:+.1f}");
        let result =
            format::str_format(rt, fmt, &roots[..1], Value::MISSING).expect("attribute field");
        assert_eq!(support::text(result), "+1.0");
    });
}

#[test]
fn invalid_fields_and_numbering_errors() {
    let mut runtime = support::Runtime::new();
    for (fmt, expected) in [
        (
            "{} {0}",
            "cannot switch from automatic field numbering to manual field specification",
        ),
        (
            "{0} {}",
            "cannot switch from manual field specification to automatic field numbering",
        ),
        ("{0:{1:{2}}}", "Max string recursion exceeded"),
        ("{", "Single '{' encountered in format string"),
        ("}", "Single '}' encountered in format string"),
        ("{0!z}", "Unknown conversion specifier z"),
        ("{0!rr}", "expected ':' after conversion specifier"),
        ("{0.}", "Empty attribute in format string"),
    ] {
        let fmt = template(&mut runtime, fmt);
        let args = [
            Value::int(1).expect("int"),
            Value::int(2).expect("int"),
            Value::int(3).expect("int"),
        ];
        let result = format::str_format(&mut runtime, fmt, &args, Value::MISSING);
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            format!("ValueError: {expected}")
        );
        runtime.expect_err(result, Exc::ValueError);
    }
}

static MUTATING_FORMAT: MethodDef =
    MethodDef::method("mutating_format", NativeFn::OneArg(mutate_mapping));

fn mutate_mapping(rt: &mut Rt, map: Value, _spec: Value) -> PyResult<Value> {
    let map = Gc::<Dict>::downcast(map).expect("captured dict");
    let key = string::from_str(rt, "later")?;
    let value = string::from_str(rt, "changed")?;
    dict::setitem(rt, map, key, value)?;
    string::from_str(rt, "first")
}

#[test]
fn format_map_reacquires_values_after_format_callback_mutates_mapping() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, roots| {
        roots.set(0, dict::new(rt).expect("mapping"));
        roots.set(1, dict::new(rt).expect("class namespace"));
        roots.set(
            2,
            descr::new_native_function(rt, &MUTATING_FORMAT, roots[0]).expect("callback"),
        );
        let key = string::from_str(rt, "__format__").expect("slot name");
        let namespace = Gc::<Dict>::downcast(roots[1]).expect("dict");
        dict::setitem(rt, namespace, key, roots[2]).expect("slot");
        roots.set(
            3,
            string::from_str(rt, "MutatingFormatter").expect("class name"),
        );
        let object = rt.ty(BuiltinType::Object).value(rt);
        roots.set(4, tuple::from_slice(rt, &[object]).expect("bases"));
        let class = rt.ty(BuiltinType::Type);
        roots.set(
            5,
            typeops::call_type(rt, class, &[roots[3], roots[4], roots[1]], Value::NONE)
                .expect("class"),
        );
        let class = Gc::downcast(roots[5]).expect("type");
        roots.set(
            6,
            typeops::call_type(rt, class, &[], Value::NONE).expect("instance"),
        );
        let map = Gc::<Dict>::downcast(roots[0]).expect("dict");
        let key = string::from_str(rt, "first").expect("key");
        dict::setitem(rt, map, key, roots[6]).expect("first");
        let key = string::from_str(rt, "later").expect("key");
        let old = string::from_str(rt, "old").expect("old value");
        dict::setitem(rt, map, key, old).expect("later");
        let fmt = template(rt, "{first} {later}");
        let result = format::str_format_map(rt, fmt, roots[0]).expect("reentrant format_map");
        assert_eq!(support::text(result), "first changed");
        rt.collect();
    });
}

#[test]
fn format_map_rejects_positional_fields_before_index_lookup() {
    let mut runtime = support::Runtime::new();
    let fmt = template(&mut runtime, "{0}");
    let result = format::str_format_map(&mut runtime, fmt, Value::NONE);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "ValueError: Format string contains positional fields"
    );
    runtime.expect_err(result, Exc::ValueError);
}

#[test]
fn percent_errors_name_the_argument() {
    let mut runtime = support::Runtime::new();
    let one = Value::int(1).expect("int");
    let text = string::from_str(&mut runtime, "y").expect("text");
    let args = tuple::from_slice(&mut runtime, &[one, text]).expect("args");
    let fmt = template(&mut runtime, "%x %d");
    let result = format::percent_str(&mut runtime, fmt, args);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: format argument 2: %d requires a real number, not str"
    );
    runtime.clear_exception();
    let args = tuple::from_slice(&mut runtime, &[text, one]).expect("args");
    let fmt = template(&mut runtime, "%*d");
    let result = format::percent_str(&mut runtime, fmt, args);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: format argument 1: * requires int, not str"
    );
    runtime.clear_exception();
}
