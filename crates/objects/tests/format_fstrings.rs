//! F-string field conversion and exact-string assembly semantics from CPython 3.14.6.

mod support;

use abi::Value;
use objects::dict::Dict;
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, descr, dict, format, int,
    string, tuple, typeops,
};

#[test]
fn field_conversions_precede_format_dispatch() {
    let mut runtime = support::Runtime::new();
    let spec = string::from_str(&mut runtime, "^10").expect("spec");
    for (conversion, expected) in [
        (0, "    1     "),
        (1, "   True   "),
        (2, "   True   "),
        (3, "   True   "),
    ] {
        let result = format::format_value(&mut runtime, Value::TRUE, spec, conversion)
            .expect("converted field");
        assert_eq!(support::text(result), expected);
    }
    let value = string::from_str(&mut runtime, "é").expect("field");
    for (conversion, expected) in [
        (0, "    é     "),
        (1, "    é     "),
        (2, "   'é'    "),
        (3, "  '\\xe9'  "),
    ] {
        let result =
            format::format_value(&mut runtime, value, spec, conversion).expect("converted field");
        assert_eq!(support::text(result), expected);
    }
}

#[test]
fn omitted_and_empty_specs_use_exact_builtin_fast_paths() {
    let mut runtime = support::Runtime::new();
    let value = string::from_str(&mut runtime, "unchanged").expect("field");
    for spec in [Value::UNBOUND, runtime.shared().consts.empty_str] {
        let result =
            format::format_value(&mut runtime, value, spec, 0).expect("identity fast path");
        assert_eq!(result, value);
    }
    let large = int::from_i64(&mut runtime, 70_368_744_177_664).expect("big int");
    for (value, expected) in [
        (Value::int(-12).expect("int"), "-12"),
        (large, "70368744177664"),
        (Value::from_f64(-0.0), "-0.0"),
        (Value::TRUE, "True"),
    ] {
        let result =
            format::format_value(&mut runtime, value, Value::UNBOUND, 0).expect("omitted spec");
        assert_eq!(support::text(result), expected);
    }
    let result = format::format_value(&mut runtime, value, Value::NONE, 0);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: format() argument 2 must be str, not None"
    );
    runtime.expect_err(result, Exc::TypeError);
}

static RETURN_CAPTURED: MethodDef =
    MethodDef::method("__format__", NativeFn::OneArg(return_captured));
static REJECT_STR: MethodDef = MethodDef::method("__str__", NativeFn::NoArgs(reject_str));

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn return_captured(_rt: &mut Rt, captured: Value, _spec: Value) -> PyResult<Value> {
    Ok(captured)
}

fn reject_str(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "str callback must not run"))
}

fn class_with_method(
    rt: &mut Rt,
    base: BuiltinType,
    method: &'static MethodDef,
    captured: Value,
) -> PyResult<Gc<Type>> {
    let namespace = dict::new(rt)?;
    let namespace_ptr = Gc::<Dict>::downcast(namespace).expect("dict");
    let function = descr::new_native_function(rt, method, captured)?;
    let key = string::from_str(rt, method.name)?;
    dict::setitem(rt, namespace_ptr, key, function)?;
    let name = string::from_str(rt, "FStringTestType")?;
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let type_type = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, type_type, &[name, bases, namespace], Value::NONE)?;
    Ok(Gc::<Type>::downcast(class).expect("class"))
}

#[test]
fn field_preserves_format_result_subclass_but_build_string_copies_it() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        let subclass = class_with_method(rt, BuiltinType::Str, &REJECT_STR, Value::NONE)
            .expect("str subclass");
        roots.set(
            0,
            string::from_code_points(rt, &[0xe9, 0xd800, 0x1f980]).expect("payload"),
        );
        roots.set(
            1,
            typeops::call_type(rt, subclass, &roots[..1], Value::NONE)
                .expect("str subclass instance"),
        );
        let class = class_with_method(rt, BuiltinType::Object, &RETURN_CAPTURED, roots[1])
            .expect("formatter class");
        roots.set(
            2,
            typeops::call_type(rt, class, &[], Value::NONE).expect("formatter"),
        );
        roots.set(
            3,
            format::format_value(rt, roots[2], Value::UNBOUND, 0).expect("subclass result"),
        );
        assert_eq!(roots[3], roots[1]);
        assert!(!rt.is_exact(roots[3], BuiltinType::Str));
        let result = format::build_str(rt, &roots[3..4]).expect("single-part assembly");
        assert!(rt.is_exact(result, BuiltinType::Str));
        assert_ne!(result, roots[3]);
        let text = Gc::<Str>::downcast(result).expect("str");
        assert_eq!(
            string::code_points(text).collect::<Vec<_>>(),
            [0xe9, 0xd800, 0x1f980]
        );
        let result = format::build_str(rt, &[roots[3], roots[3]]).expect("multi-part assembly");
        assert!(rt.is_exact(result, BuiltinType::Str));
        let text = Gc::<Str>::downcast(result).expect("str");
        assert_eq!(
            string::code_points(text).collect::<Vec<_>>(),
            [0xe9, 0xd800, 0x1f980, 0xe9, 0xd800, 0x1f980]
        );
    });
}

#[test]
fn field_rejects_non_string_format_results() {
    let mut runtime = support::Runtime::new();
    let class = class_with_method(
        &mut runtime,
        BuiltinType::Object,
        &RETURN_CAPTURED,
        Value::TRUE,
    )
    .expect("formatter class");
    let value = typeops::call_type(&mut runtime, class, &[], Value::NONE).expect("formatter");
    let result = format::format_value(&mut runtime, value, Value::UNBOUND, 0);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: FStringTestType.__format__() must return a str, not bool"
    );
    runtime.expect_err(result, Exc::TypeError);
}

#[test]
fn build_string_handles_empty_identity_and_all_unicode_widths() {
    let mut runtime = support::Runtime::new();
    let empty = format::build_str(&mut runtime, &[]).expect("empty assembly");
    assert_eq!(empty, runtime.shared().consts.empty_str);
    abi::rooted(&mut *runtime, 5, |rt, roots| {
        for (slot, cp) in roots
            .cells()
            .iter()
            .zip([65, 0xe9, 0x20ac, 0xd800, 0x1f980])
        {
            slot.set(string::from_code_points(rt, &[cp]).expect("part"));
        }
        let single = format::build_str(rt, &roots[..1]).expect("exact single part");
        assert_eq!(single, roots[0]);
        let before = rt.heap().stats().objects_allocated;
        let result = format::build_str(rt, roots).expect("wide assembly");
        assert_eq!(rt.heap().stats().objects_allocated - before, 1);
        assert!(rt.is_exact(result, BuiltinType::Str));
        let text = Gc::<Str>::downcast(result).expect("str");
        assert_eq!(
            string::code_points(text).collect::<Vec<_>>(),
            [65, 0xe9, 0x20ac, 0xd800, 0x1f980]
        );
    });
}

#[test]
fn small_js_templates_keep_canonical_width_and_join_surrogates_across_empty_parts() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, roots| {
        for (slot, cp) in roots.cells().iter().zip([65, 0xe9, 0xd83d, 0xde80]) {
            slot.set(string::from_code_points(rt, &[cp]).expect("part"));
        }
        let empty = rt.shared().consts.empty_str;
        for (parts, expected) in [
            (&[roots[0], roots[0]][..], &b"AA"[..]),
            (&[roots[0], roots[1], roots[0]][..], &b"A\xe9A"[..]),
        ] {
            let value = format::build_js_str(rt, parts).expect("narrow template");
            let text = Gc::<Str>::exact(value).expect("exact string");
            assert_eq!(string::is_ascii(text), expected.is_ascii());
            assert!(string::code_points(text).eq(expected.iter().copied().map(u32::from)));
        }
        assert_eq!(format::build_js_str(rt, &[empty, roots[1], empty]).unwrap(), roots[1]);
        let pair = format::build_js_str(rt, &[roots[2], empty, roots[3]]).expect("surrogate pair");
        assert!(string::code_points(Gc::<Str>::exact(pair).unwrap()).eq([0x1f680]));
        let row = format::build_js_str(rt, &[roots[0], roots[2], roots[3], roots[1]]).expect("mixed template");
        assert!(string::code_points(Gc::<Str>::exact(row).unwrap()).eq([65, 0x1f680, 0xe9]));
        let lone = format::build_js_str(rt, &[empty, roots[2], roots[0], roots[3]]).expect("unpaired");
        assert!(string::code_points(Gc::<Str>::exact(lone).unwrap()).eq([0xd83d, 65, 0xde80]));
    });
}

#[test]
fn build_string_reports_the_first_non_string_with_join_wording() {
    let mut runtime = support::Runtime::new();
    let text = string::from_str(&mut runtime, "prefix").expect("part");
    for (parts, expected) in [
        (
            &[Value::TRUE][..],
            "TypeError: sequence item 0: expected str instance, bool found",
        ),
        (
            &[text, Value::NONE][..],
            "TypeError: sequence item 1: expected str instance, NoneType found",
        ),
    ] {
        let result = format::build_str(&mut runtime, parts);
        assert!(result.is_err());
        assert_eq!(support::describe_pending(&runtime), expected);
        runtime.expect_err(result, Exc::TypeError);
    }
}
