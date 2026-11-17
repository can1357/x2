//! Arity and keyword errors of builtin constructors and bytes methods, worded as CPython
//! 3.14.6 words them (vectorcall checks for exact `int`/`str`, Argument Clinic otherwise).

mod support;

use abi::Value;
use objects::bytes;
use objects::repr;
use objects::string;
use objects::tuple;
use objects::{BuiltinType, PyResult, Rt, attribute, call, intern, typeops};
use support::{Runtime, text};

const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

fn failure<T>(rt: &mut Rt, result: PyResult<T>) -> String {
    assert!(result.is_err(), "expected an exception");
    let class = rt
        .exception_class()
        .expect("pending exception")
        .display_name()
        .to_string();
    let exc = rt.take_exception();
    let message = repr::to_str(rt, exc).map_or_else(|_| "<str failed>".to_owned(), text);
    rt.clear_exception();
    format!("{class}: {message}")
}

/// `builtin(*positional, **{name: value for name in keywords})`.
fn construct(
    rt: &mut Rt,
    builtin: BuiltinType,
    positional: &[Value],
    keywords: &[(&'static str, Value)],
) -> PyResult<Value> {
    let mut args = positional.to_vec();
    let mut names = Vec::new();
    for &(name, value) in keywords {
        names.push(intern::intern_static(rt, name).expect("name"));
        args.push(value);
    }
    let kwnames = if names.is_empty() {
        Value::NONE
    } else {
        tuple::from_slice(rt, &names).expect("kwnames")
    };
    let ty = rt.ty(builtin);
    typeops::call_type(rt, ty, &args, kwnames)
}

/// One constructor call: the type, positional arguments, keyword arguments, the error.
type Case<'a> = (
    BuiltinType,
    &'a [Value],
    &'a [(&'static str, Value)],
    &'a str,
);

#[test]
fn constructors_word_arity_errors_as_cpython() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let cases: [Case<'_>; 9] = [
        (
            BuiltinType::Int,
            &[int(1), int(2), int(3)],
            &[],
            "TypeError: int expected at most 2 arguments, got 3",
        ),
        (
            BuiltinType::Int,
            &[int(1)],
            &[("x", int(2))],
            "TypeError: int() got an unexpected keyword argument 'x'",
        ),
        (
            BuiltinType::Str,
            &[int(1), int(2), int(3), int(4)],
            &[],
            "TypeError: str expected at most 3 arguments, got 4",
        ),
        (
            BuiltinType::Bytes,
            &[int(1), int(2), int(3), int(4), int(5)],
            &[],
            "TypeError: bytes() takes at most 3 arguments (5 given)",
        ),
        (
            BuiltinType::Bytes,
            &[],
            &[("x", int(1))],
            "TypeError: bytes() got an unexpected keyword argument 'x'",
        ),
        (
            BuiltinType::Bytes,
            &[int(1)],
            &[("encoding", int(2)), ("errors", int(3)), ("x", int(4))],
            "TypeError: bytes() takes at most 3 arguments (4 given)",
        ),
        (
            BuiltinType::ByteArray,
            &[],
            &[("x", int(1))],
            "TypeError: bytearray() got an unexpected keyword argument 'x'",
        ),
        (
            BuiltinType::MemoryView,
            &[],
            &[("x", int(1))],
            "TypeError: memoryview() missing required argument 'object' (pos 1)",
        ),
        (
            BuiltinType::MemoryView,
            &[int(1), int(2)],
            &[],
            "TypeError: memoryview() takes at most 1 argument (2 given)",
        ),
    ];
    for (builtin, positional, keywords, expected) in cases {
        let result = construct(rt, builtin, positional, keywords);
        assert_eq!(failure(rt, result), expected, "{builtin:?}");
    }
    runtime.verify_heap();
}

/// `obj.name(*args)`.
fn call_method(rt: &mut Rt, obj: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let key = intern::intern_static(rt, name).expect("name");
    let method = attribute::getattr(rt, obj, key)?;
    call::call(rt, method, args, Value::NONE)
}

#[test]
fn bytes_argument_errors_follow_cpython() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let data = bytes::from_bytes(rt, b"ab").expect("bytes");
    let pair = bytes::from_bytes(rt, b"xy").expect("bytes");
    let x = string::from_str(rt, "x").expect("str");
    let empty_list = objects::list::from_slice(rt, &[]).expect("list");
    let one_list = objects::list::from_slice(rt, &[int(1)]).expect("list");
    let array_type = rt.ty(BuiltinType::ByteArray);
    let array = typeops::call_type(rt, array_type, &[], Value::NONE).expect("bytearray");
    let cases: [(Value, &'static str, Vec<Value>, &str); 10] = [
        (
            data,
            "ljust",
            vec![int(3), int(2)],
            "TypeError: ljust() argument 2 must be a byte string of length 1, not int",
        ),
        (
            data,
            "center",
            vec![int(3), Value::NONE],
            "TypeError: center() argument 2 must be a byte string of length 1, not None",
        ),
        (
            data,
            "rjust",
            vec![int(3), pair],
            "TypeError: rjust(): argument 2 must be a byte string of length 1, not a bytes \
             object of length 2",
        ),
        (
            data,
            "hex",
            vec![Value::NONE],
            "TypeError: object of type 'NoneType' has no len()",
        ),
        (
            data,
            "hex",
            vec![empty_list],
            "ValueError: sep must be length 1.",
        ),
        (
            data,
            "hex",
            vec![one_list],
            "TypeError: sep must be str or bytes.",
        ),
        (
            data,
            "join",
            vec![Value::NONE],
            "TypeError: can only join an iterable",
        ),
        (
            data,
            "replace",
            vec![int(1), int(2), int(3), int(4)],
            "TypeError: replace() takes at most 3 arguments (4 given)",
        ),
        (
            array,
            "extend",
            vec![Value::NONE],
            "TypeError: can't extend bytearray with NoneType",
        ),
        (
            array,
            "extend",
            vec![x],
            "TypeError: expected iterable of integers; got: 'str'",
        ),
    ];
    for (receiver, name, args, expected) in cases {
        let result = call_method(rt, receiver, name, &args);
        assert_eq!(failure(rt, result), expected, "{name}");
    }
    let joined = call_method(rt, data, "hex", &[x]).expect("hex with a separator");
    assert_eq!(text(joined), "61x62");
    runtime.verify_heap();
}

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn identity(_rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}

static SIGNATURE_ONLY: objects::MethodDef =
    objects::MethodDef::method("probe", objects::NativeFn::OneArg(identity))
        .with_doc("probe($module, value, /)\n--\n\n");

#[test]
fn a_signature_without_a_body_documents_as_none() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let function =
        objects::descr::new_native_function(rt, &SIGNATURE_ONLY, Value::NONE).expect("builtin");
    let doc = intern::intern_static(rt, "__doc__").expect("name");
    assert_eq!(
        attribute::getattr(rt, function, doc).expect("__doc__"),
        Value::NONE
    );
    let signature = intern::intern_static(rt, "__text_signature__").expect("name");
    let shown = attribute::getattr(rt, function, signature).expect("__text_signature__");
    assert_eq!(text(shown), "($module, value, /)");
    runtime.verify_heap();
}

#[test]
fn bound_builtins_are_named_after_the_receiver_type() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let items = objects::list::from_slice(rt, &[int(1)]).expect("list");
    for (name, args, expected) in [
        (
            "__format__",
            &[][..],
            "TypeError: list.__format__() takes exactly one argument (0 given)",
        ),
        (
            "__format__",
            &[Value::NONE][..],
            "TypeError: __format__() argument must be str, not None",
        ),
        (
            "__getitem__",
            &[][..],
            "TypeError: list.__getitem__() takes exactly one argument (0 given)",
        ),
        (
            "__sizeof__",
            &[int(1)][..],
            "TypeError: list.__sizeof__() takes no arguments (1 given)",
        ),
    ] {
        let result = call_method(rt, items, name, args);
        assert_eq!(failure(rt, result), expected, "{name}");
    }
    runtime.verify_heap();
}

#[test]
fn bytearray_reduces_as_cpython() {
    // The state comes from `object.__getstate__`, which asks `copyreg._slotnames`.
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let source = bytes::from_bytes(rt, b"ab\xff").expect("bytes");
    let ty = rt.ty(BuiltinType::ByteArray);
    let array = typeops::call_type(rt, ty, &[source], Value::NONE).expect("bytearray");
    let reduce_ex = intern::intern_static(rt, "__reduce_ex__").expect("name");
    let method = attribute::getattr(rt, array, reduce_ex).expect("__reduce_ex__");
    for (proto, expected) in [
        (2, "(<class 'bytearray'>, ('ab\u{ff}', 'latin-1'), None)"),
        (4, "(<class 'bytearray'>, (b'ab\\xff',), None)"),
    ] {
        let reduced = call::call(rt, method, &[int(proto)], Value::NONE).expect("reduce");
        let shown = repr::repr(rt, reduced).expect("repr");
        assert_eq!(text(shown), expected);
    }
    let reduce = intern::intern_static(rt, "__reduce__").expect("name");
    let empty = typeops::call_type(rt, ty, &[], Value::NONE).expect("bytearray()");
    let method = attribute::getattr(rt, empty, reduce).expect("__reduce__");
    let reduced = call::call(rt, method, &[], Value::NONE).expect("reduce");
    let shown = repr::repr(rt, reduced).expect("repr");
    assert_eq!(text(shown), "(<class 'bytearray'>, (), None)");
    runtime.verify_heap();
}

#[test]
fn bytes_methods_name_themselves_in_errors() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let data = bytes::from_bytes(rt, b"a").expect("bytes");
    let decode = intern::intern_static(rt, "decode").expect("name");
    let method = attribute::getattr(rt, data, decode).expect("decode");
    let result = call::call(rt, method, &[int(1), int(2), int(3)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: decode() takes at most 2 arguments (3 given)"
    );
    let utf8 = string::from_str(rt, "utf-8").expect("str");
    let encoding = intern::intern_static(rt, "encoding").expect("name");
    let kwnames = tuple::from_slice(rt, &[encoding]).expect("kwnames");
    let result = call::call(rt, method, &[utf8, utf8], kwnames);
    assert_eq!(
        failure(rt, result),
        "TypeError: argument for decode() given by name ('encoding') and position (1)"
    );
    let splitlines = intern::intern_static(rt, "splitlines").expect("name");
    let method = attribute::getattr(rt, data, splitlines).expect("splitlines");
    let result = call::call(rt, method, &[int(1), int(2)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: splitlines() takes at most 1 argument (2 given)"
    );
    runtime.verify_heap();
}

#[test]
fn fromhex_reports_a_missing_low_digit_as_odd_length() {
    const ODD: &str = "ValueError: fromhex() arg must contain an even number of hexadecimal digits";
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let bytes_type = rt.ty(BuiltinType::Bytes).value(rt);
    for (source, expected) in [
        ("abc", ODD),
        (" a", ODD),
        (
            "a b",
            "ValueError: non-hexadecimal number found in fromhex() arg at position 1",
        ),
        (
            "zz",
            "ValueError: non-hexadecimal number found in fromhex() arg at position 0",
        ),
    ] {
        let text = string::from_str(rt, source).expect("str");
        let result = call_method(rt, bytes_type, "fromhex", &[text]);
        assert_eq!(failure(rt, result), expected, "{source:?}");
    }
    runtime.verify_heap();
}

#[test]
fn cpython_members_are_member_descriptors_and_read_only() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let slice_type = rt.ty(BuiltinType::Slice);
    let window =
        typeops::call_type(rt, slice_type, &[int(1), int(2)], Value::NONE).expect("slice(1, 2)");
    let start = intern::intern_static(rt, "start").expect("name");
    let result = attribute::setattr(rt, window, start, int(5));
    assert_eq!(failure(rt, result), "AttributeError: readonly attribute");
    assert_eq!(
        attribute::getattr(rt, window, start).expect("start"),
        int(1)
    );
    let namespace =
        objects::Gc::<objects::dict::Dict>::downcast(slice_type.dict.get()).expect("namespace");
    let descriptor = objects::dict::lookup(rt, namespace, start)
        .expect("lookup")
        .expect("start descriptor");
    assert_eq!(rt.type_name(descriptor).to_string(), "member_descriptor");
    runtime.verify_heap();
}

#[test]
fn item_deletion_wording_depends_on_the_sequence_protocol() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let text_value = string::from_str(rt, "abc").expect("str");
    let result = objects::container::delitem(rt, text_value, int(0));
    assert_eq!(
        failure(rt, result),
        "TypeError: 'str' object doesn't support item deletion"
    );
    let slice_type = rt.ty(BuiltinType::Slice);
    let window = typeops::call_type(rt, slice_type, &[int(0), int(1)], Value::NONE).expect("slice");
    let result = objects::container::delitem(rt, text_value, window);
    assert_eq!(
        failure(rt, result),
        "TypeError: 'str' object does not support item deletion"
    );
    let result = objects::container::delitem(rt, int(5), int(0));
    assert_eq!(
        failure(rt, result),
        "TypeError: 'int' object does not support item deletion"
    );
    runtime.verify_heap();
}
