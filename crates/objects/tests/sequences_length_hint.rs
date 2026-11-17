//! `PyObject_LengthHint` suppression boundaries, signed defaults and list preallocation.
mod support;

use abi::Value;
use objects::attribute;
use objects::call;
use objects::container;
use objects::descr;
use objects::dict::{self, Dict};
use objects::int;
use objects::list::{self, List};
use objects::string;
use objects::tuple::{self, Tuple};
use objects::typeops;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt};

const fn integer(value: i64) -> Value {
    Value::int(value).expect("small integer")
}
fn object(rt: &mut Rt, entries: &[(&str, Value)]) -> PyResult<Value> {
    let namespace = dict::new(rt)?;
    let dict = Gc::<Dict>::downcast(namespace).expect("dict");
    for &(name, value) in entries {
        let name = string::from_str(rt, name)?;
        dict::setitem(rt, dict, name, value)?;
    }
    let name = string::from_str(rt, "LengthHintObject")?;
    let base = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    call::call(rt, class, &[], Value::NONE)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn bound_value(_rt: &mut Rt, value: Value) -> PyResult<Value> {
    Ok(value)
}
fn type_error(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "call failed"))
}
fn value_error(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "call failed"))
}
fn get_error(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "lookup failed"))
}
static VALUE: MethodDef = MethodDef::method("value", NativeFn::NoArgs(bound_value));
static TYPE_ERROR: MethodDef = MethodDef::method("type_error", NativeFn::NoArgs(type_error));
static VALUE_ERROR: MethodDef = MethodDef::method("value_error", NativeFn::NoArgs(value_error));
static GET_ERROR: MethodDef = MethodDef::method(
    "__get__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: get_error,
    },
);
fn hint_object(rt: &mut Rt, result: Value) -> PyResult<Value> {
    let hint = descr::new_native_function(rt, &VALUE, result)?;
    object(rt, &[("__length_hint__", hint)])
}

#[test]
fn missing_and_not_implemented_hints_preserve_signed_defaults_and_ignore_instance_attributes() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let missing = object(rt, &[]).expect("object");
    assert_eq!(
        container::length_hint(rt, missing, -3).expect("signed default"),
        -3
    );
    assert_eq!(
        container::length_hint(rt, missing, isize::MIN).expect("minimum default"),
        isize::MIN
    );
    let name = string::from_str(rt, "__length_hint__").expect("name");
    let function = descr::new_native_function(rt, &VALUE, integer(9)).expect("function");
    attribute::setattr(rt, missing, name, function).expect("instance attribute");
    assert_eq!(
        container::length_hint(rt, missing, -3).expect("special lookup ignores instance"),
        -3
    );
    let unimplemented = hint_object(rt, Value::NOT_IMPLEMENTED).expect("hint object");
    assert_eq!(
        container::length_hint(rt, unimplemented, -3).expect("not implemented"),
        -3
    );
    let boolean = hint_object(rt, Value::TRUE).expect("hint object");
    assert_eq!(
        container::length_hint(rt, boolean, -3).expect("bool result"),
        1
    );
}

#[test]
fn length_wins_type_errors_fall_back_and_other_length_errors_propagate() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let three = descr::new_native_function(rt, &VALUE, integer(3)).expect("len");
    let fail = descr::new_native_function(rt, &VALUE_ERROR, Value::NONE).expect("hint");
    let value = object(rt, &[("__len__", three), ("__length_hint__", fail)]).expect("object");
    assert_eq!(container::length_hint(rt, value, -3).expect("len wins"), 3);
    let fail = descr::new_native_function(rt, &TYPE_ERROR, Value::NONE).expect("len");
    let four = descr::new_native_function(rt, &VALUE, integer(4)).expect("hint");
    let value = object(rt, &[("__len__", fail), ("__length_hint__", four)]).expect("object");
    assert_eq!(
        container::length_hint(rt, value, -3).expect("len TypeError falls back"),
        4
    );
    let negative = descr::new_native_function(rt, &VALUE, integer(-1)).expect("len");
    let value = object(rt, &[("__len__", negative), ("__length_hint__", four)]).expect("object");
    assert!(container::length_hint(rt, value, -3).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "ValueError: __len__() should return >= 0"
    );
    rt.clear_exception();
}

#[test]
fn hint_call_type_errors_use_default_but_descriptor_lookup_errors_propagate() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let fail = descr::new_native_function(rt, &TYPE_ERROR, Value::NONE).expect("hint");
    let value = object(rt, &[("__length_hint__", fail)]).expect("object");
    assert_eq!(
        container::length_hint(rt, value, -3).expect("call TypeError default"),
        -3
    );
    let fail = descr::new_native_function(rt, &VALUE_ERROR, Value::NONE).expect("hint");
    let value = object(rt, &[("__length_hint__", fail)]).expect("object");
    assert!(container::length_hint(rt, value, -3).is_err());
    assert_eq!(support::describe_pending(rt), "ValueError: call failed");
    rt.clear_exception();
    let getter =
        descr::new_native_function(rt, &GET_ERROR, Value::NONE).expect("descriptor getter");
    let descriptor = object(rt, &[("__get__", getter)]).expect("descriptor");
    let value = object(rt, &[("__length_hint__", descriptor)]).expect("object");
    assert!(container::length_hint(rt, value, -3).is_err());
    assert_eq!(support::describe_pending(rt), "TypeError: lookup failed");
    rt.clear_exception();
}

#[test]
fn hint_results_require_ints_and_validate_overflow_before_negative_values() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let text = string::from_str(rt, "x").expect("str");
    let huge = int::from_str_radix(rt, "1267650600228229401496703205376", 10).expect("big int");
    let negative_huge =
        int::from_str_radix(rt, "-1267650600228229401496703205376", 10).expect("big int");
    for (result, expected) in [
        (
            Value::NONE,
            "TypeError: LengthHintObject.__length_hint__() must return an int, not NoneType",
        ),
        (
            text,
            "TypeError: LengthHintObject.__length_hint__() must return an int, not str",
        ),
        (
            integer(-1),
            "ValueError: LengthHintObject.__length_hint__() must return a non-negative int",
        ),
        (
            huge,
            "OverflowError: Python int too large to convert to C ssize_t",
        ),
        (
            negative_huge,
            "OverflowError: Python int too large to convert to C ssize_t",
        ),
    ] {
        let value = hint_object(rt, result).expect("object");
        assert!(container::length_hint(rt, value, -3).is_err());
        assert_eq!(support::describe_pending(rt), expected);
        rt.clear_exception();
    }
    let index = descr::new_native_function(rt, &VALUE, integer(3)).expect("index");
    let index_only = object(rt, &[("__index__", index)]).expect("index object");
    let value = hint_object(rt, index_only).expect("hint object");
    assert!(container::length_hint(rt, value, -3).is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: LengthHintObject.__length_hint__() must return an int, not LengthHintObject"
    );
    rt.clear_exception();
}

fn iterate_bound(rt: &mut Rt, sequence: Value) -> PyResult<Value> {
    tuple::iter(rt, Gc::<Tuple>::downcast(sequence).expect("bound tuple"))
}
fn mutating_hint(rt: &mut Rt, list: Value) -> PyResult<Value> {
    list::append(
        rt,
        Gc::<List>::downcast(list).expect("bound list"),
        integer(9),
    )?;
    Ok(integer(2))
}
static ITERATE: MethodDef = MethodDef::method("__iter__", NativeFn::NoArgs(iterate_bound));
static MUTATING_HINT: MethodDef =
    MethodDef::method("__length_hint__", NativeFn::NoArgs(mutating_hint));

#[test]
fn list_preallocation_uses_shared_lookup_rules_and_reloads_length_after_the_hint() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let value = list::from_slice(rt, &[]).expect("list");
    let list = Gc::<List>::downcast(value).expect("list");
    let sequence = tuple::from_slice(rt, &[integer(1), integer(2)]).expect("tuple");
    let iterator = descr::new_native_function(rt, &ITERATE, sequence).expect("iter");
    let hint = descr::new_native_function(rt, &MUTATING_HINT, value).expect("hint");
    let iterable =
        object(rt, &[("__iter__", iterator), ("__length_hint__", hint)]).expect("iterable");
    list::extend(rt, list, iterable).expect("extend after hint mutation");
    assert_eq!(
        support::text(list::repr(rt, list).expect("repr")),
        "[9, 1, 2]"
    );
    let getter = descr::new_native_function(rt, &GET_ERROR, Value::NONE).expect("getter");
    let descriptor = object(rt, &[("__get__", getter)]).expect("descriptor");
    let iterable = object(
        rt,
        &[("__iter__", iterator), ("__length_hint__", descriptor)],
    )
    .expect("iterable");
    assert!(list::extend(rt, list, iterable).is_err());
    assert_eq!(support::describe_pending(rt), "TypeError: lookup failed");
    rt.clear_exception();
    runtime.verify_heap();
}
