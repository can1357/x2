//! The warning hook and the warnings this crate issues (`objects::warnings`), against texts
//! recorded from CPython 3.14.6. Run once normally and once with `X2_GC_STRESS=1`.

mod support;

use std::cell::RefCell;

use abi::Value;
use objects::attribute::getattr;
use objects::call::call;
use objects::compare::rich_compare;
use objects::number::{index, to_int, unary_op};
use objects::repr::to_str;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, RichOp, Rt, Type, TypeFlags, UnaryOp,
    bytes, complex, instance, string,
};
use support::{Runtime, describe_pending, text};

thread_local! {
    /// `(category name, message, stack level)` per warning the recording hook saw.
    static WARNED: RefCell<Vec<(String, String, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Records every warning and lets execution continue (the "always" filter).
#[expect(clippy::unnecessary_wraps, reason = "warning hook signature")]
fn record(_rt: &mut Rt, category: Value, message: &str, stacklevel: usize) -> PyResult<()> {
    let name =
        Gc::<Type>::downcast(category).map_or_else(String::new, |ty| ty.display_name().to_string());
    WARNED.with(|warned| {
        warned
            .borrow_mut()
            .push((name, message.to_owned(), stacklevel));
    });
    Ok(())
}

/// Turns every warning into an error (the "error" filter).
fn raise(rt: &mut Rt, category: Value, message: &str, _stacklevel: usize) -> PyResult<()> {
    let category = Gc::<Type>::downcast(category).expect("a warning category");
    Err(rt.raise_class(category, message.to_owned()))
}

/// The recorded warnings, emptied.
fn warned() -> Vec<(String, String, usize)> {
    WARNED.with(|warned| warned.take())
}

/// One expected warning at stack level 1.
fn warning(category: &str, message: &str) -> (String, String, usize) {
    (category.to_owned(), message.to_owned(), 1)
}

/// An immediate int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("small test int")
}

/// Unwraps `result`, panicking with the pending exception.
#[track_caller]
fn ok<T>(rt: &Rt, result: PyResult<T>) -> T {
    result.unwrap_or_else(|_| panic!("unexpected exception: {}", describe_pending(rt)))
}

/// A runtime with the recording hook and an empty record.
fn recording_runtime() -> Runtime {
    let mut runtime = Runtime::new();
    runtime.set_warning_hook(record);
    warned();
    runtime
}

const BOOL_INVERT: &str = "Bitwise inversion '~' on bool is deprecated and will be removed in \
    Python 3.16. This returns the bitwise inversion of the underlying int object and is usually \
    not what you expect from negating a bool. Use the 'not' operator for boolean negation or \
    ~int(x) if you really want the bitwise inversion of the underlying int.";

#[test]
fn without_a_hook_warnings_are_dropped() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    assert_eq!(rt.warn(Exc::UserWarning, "ignored", 1), Ok(()));
    assert_eq!(unary_op(rt, UnaryOp::Invert, Value::TRUE), Ok(int(-2)));
    assert!(!rt.is_pending());
}

#[test]
fn a_warning_turned_into_an_error_propagates() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    rt.set_warning_hook(raise);
    let result = unary_op(rt, UnaryOp::Invert, Value::TRUE);
    assert!(result.is_err());
    assert_eq!(
        describe_pending(rt),
        format!("DeprecationWarning: {BOOL_INVERT}")
    );
    rt.clear_exception();
}

#[test]
fn bool_inversion() {
    let mut runtime = recording_runtime();
    let rt = &mut *runtime;
    assert_eq!(unary_op(rt, UnaryOp::Invert, Value::TRUE), Ok(int(-2)));
    assert_eq!(unary_op(rt, UnaryOp::Invert, Value::FALSE), Ok(int(-1)));
    assert_eq!(unary_op(rt, UnaryOp::Invert, int(5)), Ok(int(-6)));
    assert_eq!(unary_op(rt, UnaryOp::Neg, Value::TRUE), Ok(int(-1)));
    let expected = warning("DeprecationWarning", BOOL_INVERT);
    assert_eq!(warned(), [expected.clone(), expected]);

    // `True.__invert__()` warns too, and stays an int operation.
    let name = string::from_str(rt, "__invert__");
    let name = ok(rt, name);
    let method = getattr(rt, Value::TRUE, name);
    let method = ok(rt, method);
    assert_eq!(call(rt, method, &[], Value::NONE), Ok(int(-2)));
    assert_eq!(warned(), [warning("DeprecationWarning", BOOL_INVERT)]);
}

/// `__index__` and `__int__` of [`STRICT_SUBCLASS_RESULTS`]: return `True`.
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn returns_true(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}

/// A native type whose `__index__` and `__int__` return a strict subclass of `int`.
static STRICT_SUBCLASS_RESULTS: &[MethodDef] = &[
    MethodDef::method("__index__", NativeFn::NoArgs(returns_true)),
    MethodDef::method("__int__", NativeFn::NoArgs(returns_true)),
];

#[test]
fn strict_int_subclass_results() {
    let mut runtime = recording_runtime();
    let rt = &mut *runtime;
    let spec = StaticTypeSpec {
        name: "TrueNumber",
        module: "test",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::NONE,
        methods: STRICT_SUBCLASS_RESULTS,
    };
    let ty = typeops::new_static_type(rt, &spec, &[]);
    let ty = ok(rt, ty);
    let object = instance::new(rt, ty);
    let object = ok(rt, object);

    assert_eq!(index(rt, object), Ok(int(1)));
    assert_eq!(to_int(rt, object), Ok(int(1)));
    // An int-like value passed in directly is converted silently.
    assert_eq!(index(rt, Value::TRUE), Ok(int(1)));
    let tail = ".  The ability to return an instance of a strict subclass of int is deprecated, \
                and may be removed in a future version of Python.";
    assert_eq!(
        warned(),
        [
            warning(
                "DeprecationWarning",
                &format!("test.TrueNumber.__index__() must return an int, not bool{tail}")
            ),
            warning(
                "DeprecationWarning",
                &format!("test.TrueNumber.__int__() must return an int, not bool{tail}")
            ),
        ]
    );
}

#[test]
fn complex_arguments_that_are_complex() {
    let mut runtime = recording_runtime();
    let rt = &mut *runtime;
    let unit = complex::new(rt, 0.0, 1.0);
    let unit = ok(rt, unit);
    let class = rt.ty(BuiltinType::Complex).value(rt);

    let single = call(rt, class, &[unit], Value::NONE);
    ok(rt, single);
    assert!(warned().is_empty(), "complex(1j) is silent");

    let pair = call(rt, class, &[unit, int(0)], Value::NONE);
    ok(rt, pair);
    let pair = call(rt, class, &[int(1), unit], Value::NONE);
    ok(rt, pair);
    assert_eq!(
        warned(),
        [
            warning(
                "DeprecationWarning",
                "complex() argument 'real' must be a real number, not complex"
            ),
            warning(
                "DeprecationWarning",
                "complex() argument 'imag' must be a real number, not complex"
            ),
        ]
    );
}

#[test]
fn bytes_warnings_follow_the_switch() {
    let mut runtime = recording_runtime();
    let rt = &mut *runtime;
    let data = bytes::from_bytes(rt, b"x");
    let data = ok(rt, data);
    let letter = string::from_str(rt, "x");
    let letter = ok(rt, letter);
    let array_class = rt.ty(BuiltinType::ByteArray).value(rt);
    let array = call(rt, array_class, &[data], Value::NONE);
    let array = ok(rt, array);

    assert_eq!(rich_compare(rt, data, letter, RichOp::Eq), Ok(Value::FALSE));
    let shown = to_str(rt, data);
    assert_eq!(text(ok(rt, shown)), "b'x'");
    assert!(warned().is_empty(), "silent without -b");

    rt.set_bytes_warning(1);
    assert_eq!(rt.bytes_warning(), 1);
    assert_eq!(rich_compare(rt, data, letter, RichOp::Eq), Ok(Value::FALSE));
    assert_eq!(rich_compare(rt, letter, data, RichOp::Ne), Ok(Value::TRUE));
    assert_eq!(rich_compare(rt, data, int(1), RichOp::Eq), Ok(Value::FALSE));
    assert_eq!(
        rich_compare(rt, array, letter, RichOp::Eq),
        Ok(Value::FALSE)
    );
    assert_eq!(
        rich_compare(rt, array, int(1), RichOp::Eq),
        Ok(Value::FALSE)
    );
    assert_eq!(rich_compare(rt, data, data, RichOp::Eq), Ok(Value::TRUE));
    let ordered = rich_compare(rt, data, letter, RichOp::Lt);
    assert!(ordered.is_err(), "bytes < str raises TypeError");
    rt.clear_exception();
    let shown = to_str(rt, data);
    assert_eq!(text(ok(rt, shown)), "b'x'");
    let shown = to_str(rt, array);
    assert_eq!(text(ok(rt, shown)), "bytearray(b'x')");
    assert_eq!(
        warned(),
        [
            warning("BytesWarning", "Comparison between bytes and string"),
            warning("BytesWarning", "Comparison between bytes and string"),
            warning("BytesWarning", "Comparison between bytes and int"),
            warning("BytesWarning", "Comparison between bytearray and string"),
            warning("BytesWarning", "str() on a bytes instance"),
            warning("BytesWarning", "str() on a bytearray instance"),
        ]
    );
}

#[test]
fn unicode_escape_reports_the_first_invalid_escape() {
    let mut runtime = recording_runtime();
    let rt = &mut *runtime;
    let codec = string::from_str(rt, "unicode_escape");
    let codec = ok(rt, codec);
    let raw = string::from_str(rt, "raw_unicode_escape");
    let raw = ok(rt, raw);

    let decoded = bytes::decode(rt, br"a\qb\w", codec, Value::MISSING);
    assert_eq!(text(ok(rt, decoded)), r"a\qb\w");
    let decoded = bytes::decode(rt, br"\400\q", codec, Value::MISSING);
    assert_eq!(text(ok(rt, decoded)), "\u{100}\\q");
    let decoded = bytes::decode(rt, br"\8", codec, Value::MISSING);
    assert_eq!(text(ok(rt, decoded)), r"\8");
    let decoded = bytes::decode(rt, br"\n\x41\101", codec, Value::MISSING);
    assert_eq!(text(ok(rt, decoded)), "\nAA");
    let decoded = bytes::decode(rt, br"a\qb", raw, Value::MISSING);
    assert_eq!(text(ok(rt, decoded)), r"a\qb");

    let tail = " Such sequences will not work in the future. ";
    assert_eq!(
        warned(),
        [
            warning(
                "DeprecationWarning",
                &format!("\"\\q\" is an invalid escape sequence.{tail}")
            ),
            warning(
                "DeprecationWarning",
                &format!("\"\\400\" is an invalid octal escape sequence.{tail}")
            ),
            warning(
                "DeprecationWarning",
                &format!("\"\\8\" is an invalid escape sequence.{tail}")
            ),
        ]
    );
}
