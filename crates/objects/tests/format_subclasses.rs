//! CPython's readonly string-writer identity rules for str subclasses.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, descr, dict, format, repr,
    string, tuple, typeops,
};

fn subclass(rt: &mut Rt, str_method: Option<Value>) -> PyResult<Gc<Type>> {
    let namespace = dict::new(rt)?;
    if let Some(method) = str_method {
        let key = string::from_str(rt, "__str__")?;
        dict::setitem(
            rt,
            Gc::<Dict>::downcast(namespace).expect("dict"),
            key,
            method,
        )?;
    }
    let name = string::from_str(rt, "FormattingString")?;
    let base = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)?;
    Ok(Gc::<Type>::downcast(class).expect("class"))
}

fn instance(rt: &mut Rt, class: Gc<Type>, source: &str) -> Value {
    let source = string::from_str(rt, source).expect("source");
    typeops::call_type(rt, class, &[source], Value::NONE).expect("str subclass")
}

fn template(rt: &mut Rt, source: &str) -> Gc<Str> {
    Gc::<Str>::downcast(string::from_str(rt, source).expect("template")).expect("str")
}

#[test]
fn nonempty_noop_specs_preserve_the_subclass_but_empty_and_changing_specs_do_not() {
    let mut runtime = support::Runtime::new();
    let class = subclass(&mut runtime, None).expect("class");
    let value = instance(&mut runtime, class, "abc");
    for source in [
        "s", "0", "0s", "1s", "2s", "3s", ">3s", "<2", "^1", ".3s", ".10s", "03s",
    ] {
        let spec = string::from_str(&mut runtime, source).expect("spec");
        let result = repr::format(&mut runtime, value, spec).expect("noop spec");
        assert_eq!(result, value, "non-empty subclass, spec {source:?}");
    }
    for (source, expected) in [("", "abc"), (".2s", "ab"), (".0s", ""), ("4s", "abc ")] {
        let spec = string::from_str(&mut runtime, source).expect("spec");
        let result = repr::format(&mut runtime, value, spec).expect("normalizing spec");
        assert!(runtime.is_exact(result, BuiltinType::Str));
        assert_eq!(support::text(result), expected);
    }
    let spec = string::from_str(&mut runtime, "+s").expect("invalid spec");
    let result = repr::format(&mut runtime, value, spec);
    runtime.expect_err(result, Exc::ValueError);
    let empty = instance(&mut runtime, class, "");
    for source in ["", "s", "0", ".0s", ".10s"] {
        let spec = string::from_str(&mut runtime, source).expect("spec");
        let result = repr::format(&mut runtime, empty, spec).expect("empty subclass");
        assert_eq!(
            result,
            runtime.shared().consts.empty_str,
            "empty subclass, spec {source:?}"
        );
        assert!(
            runtime.is_exact(result, BuiltinType::Str),
            "empty subclass, spec {source:?}"
        );
    }
}

#[test]
fn literal_only_format_and_format_map_preserve_only_nonempty_unchanged_templates() {
    let mut runtime = support::Runtime::new();
    let class = subclass(&mut runtime, None).expect("class");
    let mapping = dict::new(&mut runtime).expect("mapping");
    for source in ["abc", "é🦀", "a"] {
        let value = instance(&mut runtime, class, source);
        let text = Gc::<Str>::downcast(value).expect("str");
        let result = format::str_format(&mut runtime, text, &[Value::TRUE], Value::MISSING)
            .expect("literal template");
        assert_eq!(result, value);
        let result =
            format::str_format_map(&mut runtime, text, mapping).expect("literal mapping template");
        assert_eq!(result, value);
    }
    for (source, expected) in [("", ""), ("{{", "{"), ("}}", "}")] {
        let value = instance(&mut runtime, class, source);
        let text = Gc::<Str>::downcast(value).expect("str");
        let result =
            format::str_format(&mut runtime, text, &[], Value::MISSING).expect("changed template");
        assert!(runtime.is_exact(result, BuiltinType::Str));
        assert_eq!(support::text(result), expected);
        let result =
            format::str_format_map(&mut runtime, text, mapping).expect("changed mapping template");
        assert!(runtime.is_exact(result, BuiltinType::Str));
        assert_eq!(support::text(result), expected);
    }
}

#[test]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "these are Python format strings under test"
)]
fn single_field_replacement_and_fstrings_retain_the_format_result_until_another_write() {
    let mut runtime = support::Runtime::new();
    let class = subclass(&mut runtime, None).expect("class");
    let value = instance(&mut runtime, class, "abc");
    let empty = runtime.shared().consts.empty_str;
    for (source, same) in [
        ("{0:s}", true),
        ("{1}{0:s}", true),
        ("{0:s}{1}", false),
        ("{0}", false),
    ] {
        let fmt = template(&mut runtime, source);
        let result = format::str_format(&mut runtime, fmt, &[value, empty], Value::MISSING)
            .expect("field template");
        assert_eq!(support::text(result), "abc");
        assert_eq!(result == value, same, "{source}");
        assert_eq!(runtime.is_exact(result, BuiltinType::Str), !same);
    }
    let spec = string::from_str(&mut runtime, "s").expect("spec");
    let result = format::format_value(&mut runtime, value, spec, 0).expect("single f-string field");
    assert_eq!(result, value);
    let result =
        format::format_value(&mut runtime, value, Value::UNBOUND, 0).expect("empty f-string spec");
    assert!(runtime.is_exact(result, BuiltinType::Str));
    assert_eq!(support::text(result), "abc");
    let fmt = template(&mut runtime, "%s");
    let result = format::percent_str(&mut runtime, fmt, value).expect("percent conversion");
    assert!(runtime.is_exact(result, BuiltinType::Str));
    assert_eq!(support::text(result), "abc");
}

static OVERRIDE_STR: MethodDef = MethodDef::method("__str__", NativeFn::NoArgs(captured_str));
static SELF_STR: MethodDef = MethodDef::method("__str__", NativeFn::NoArgs(self_str));

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn captured_str(_rt: &mut Rt, captured: Value) -> PyResult<Value> {
    Ok(captured)
}

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn self_str(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

#[test]
fn empty_specs_and_percent_s_call_str_but_noop_nonempty_specs_and_literal_templates_do_not() {
    let mut runtime = support::Runtime::new();
    let replacement = string::from_str(&mut runtime, "override").expect("override text");
    let method =
        descr::new_native_function(&mut runtime, &OVERRIDE_STR, replacement).expect("str override");
    let class = subclass(&mut runtime, Some(method)).expect("class");
    let value = instance(&mut runtime, class, "abc");
    let spec = string::from_str(&mut runtime, "s").expect("spec");
    let result = repr::format(&mut runtime, value, spec).expect("noop spec");
    assert_eq!(result, value);
    let result =
        format::format_value(&mut runtime, value, Value::UNBOUND, 0).expect("str normalization");
    assert_eq!(result, replacement);
    let text = Gc::<Str>::downcast(value).expect("str");
    let result =
        format::str_format(&mut runtime, text, &[], Value::MISSING).expect("literal template");
    assert_eq!(result, value);
    let fmt = template(&mut runtime, "%s");
    let result = format::percent_str(&mut runtime, fmt, value).expect("percent str override");
    assert_eq!(result, replacement);
}

#[test]
fn empty_specs_canonicalize_empty_subclasses_returned_by_str_overrides() {
    let mut runtime = support::Runtime::new();
    let base = runtime.ty(BuiltinType::Str);
    let method =
        descr::from_method_def(&mut runtime, base, &SELF_STR).expect("binding str descriptor");
    let class = subclass(&mut runtime, Some(method)).expect("self-returning class");
    let empty = instance(&mut runtime, class, "");
    let result =
        format::format_value(&mut runtime, empty, Value::UNBOUND, 0).expect("empty self result");
    assert_eq!(
        result,
        runtime.shared().consts.empty_str,
        "__str__ returning the empty receiver"
    );

    let plain_class = subclass(&mut runtime, None).expect("plain class");
    let captured_empty = instance(&mut runtime, plain_class, "");
    let method = descr::new_native_function(&mut runtime, &OVERRIDE_STR, captured_empty)
        .expect("captured empty result");
    let class = subclass(&mut runtime, Some(method)).expect("empty-returning class");
    let nonempty = instance(&mut runtime, class, "abc");
    let spec = runtime.shared().consts.empty_str;
    let result = repr::format(&mut runtime, nonempty, spec).expect("empty captured result");
    assert_eq!(
        result,
        runtime.shared().consts.empty_str,
        "__str__ returning a different empty subclass"
    );
}

#[test]
fn percent_writer_preserves_an_unchanged_str_subclass_conversion_and_literal_template() {
    let mut runtime = support::Runtime::new();
    let base = runtime.ty(BuiltinType::Str);
    let method =
        descr::from_method_def(&mut runtime, base, &SELF_STR).expect("binding str descriptor");
    let class = subclass(&mut runtime, Some(method)).expect("class");
    let value = instance(&mut runtime, class, "abc");
    for source in ["%s", "%.3s", "%3s"] {
        let fmt = template(&mut runtime, source);
        let result =
            format::percent_str(&mut runtime, fmt, value).expect("unchanged percent field");
        assert_eq!(result, value, "{source}");
    }
    for (source, expected) in [("%4s", " abc"), ("%.2s", "ab")] {
        let fmt = template(&mut runtime, source);
        let result = format::percent_str(&mut runtime, fmt, value).expect("changed percent field");
        assert!(runtime.is_exact(result, BuiltinType::Str));
        assert_eq!(support::text(result), expected);
    }
    for (values, same) in [
        ([value, runtime.shared().consts.empty_str], false),
        ([runtime.shared().consts.empty_str, value], true),
    ] {
        let args = tuple::from_slice(&mut runtime, &values).expect("args");
        let fmt = template(&mut runtime, "%s%s");
        let result = format::percent_str(&mut runtime, fmt, args).expect("multiple percent fields");
        assert_eq!(result == value, same);
        assert_eq!(support::text(result), "abc");
    }
    let args = runtime.shared().consts.empty_tuple;
    let fmt = Gc::<Str>::downcast(value).expect("template");
    let result = format::percent_str(&mut runtime, fmt, args).expect("literal percent template");
    assert_eq!(result, value);
    let empty = instance(&mut runtime, class, "");
    let fmt = Gc::<Str>::downcast(empty).expect("template");
    let result = format::percent_str(&mut runtime, fmt, args).expect("empty percent template");
    assert_eq!(result, runtime.shared().consts.empty_str);
}
