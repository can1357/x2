//! The objects-side entry points of the wave-8 fast paths (objects-api §17): direct class
//! construction, the dunder post-steps, the `__getattr__` pre-step, the native iterator
//! hooks on `Type`, and the member-descriptor owner check of the attribute probes.

mod support;

use abi::Value;
use objects::call::call;
use objects::compare::{self, RichOp};
use objects::container;
use objects::dict::{self, Dict};
use objects::list;
use objects::number::OperandStage;
use objects::repr;
use objects::string;
use objects::tuple;
use objects::{
    BuiltinType, Gc, PyResult, Rt, Type, attribute, attrs, descr, exceptions, intern, typeops,
};
use support::{Runtime, text};

const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

fn name(rt: &mut Rt, text: &'static str) -> Value {
    intern::intern_static(rt, text).expect("interned name")
}

/// `type(class_name, bases, {key: value, …})`.
fn class(
    rt: &mut Rt,
    class_name: &str,
    bases: &[Value],
    entries: &[(&'static str, Value)],
) -> Value {
    let ns = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(ns).expect("dict");
    for &(key, value) in entries {
        let key = name(rt, key);
        dict::setitem(rt, map, key, value).expect("namespace entry");
    }
    let class_name = string::from_str(rt, class_name).expect("name");
    let bases = tuple::from_slice(rt, bases).expect("bases");
    let metatype = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metatype, &[class_name, bases, ns], Value::NONE).expect("class")
}

fn class_type(class: Value) -> Gc<Type> {
    Gc::<Type>::downcast(class).expect("a class")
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

fn shown(rt: &mut Rt, value: Value) -> String {
    let shown = repr::repr(rt, value).expect("repr");
    text(shown)
}

/// Runs the direct constructor of `ty` on `args`.
fn construct(rt: &mut Rt, ty: Gc<Type>, args: &[Value]) -> PyResult<Value> {
    let entry = typeops::direct_construct(rt, ty).expect("a direct constructor");
    entry(rt, ty, args)
}

#[test]
fn direct_constructors_match_type_call() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    assert!(typeops::direct_construct(rt, rt.ty(BuiltinType::Type)).is_none());
    assert!(
        typeops::direct_construct(rt, rt.ty(BuiltinType::Object)).is_none(),
        "object.__new__ classes take the class-call plan"
    );

    let pair = tuple::from_slice(rt, &[int(1), int(2)]).expect("tuple");
    let list_type = rt.ty(BuiltinType::List);
    let built = construct(rt, list_type, &[pair]).expect("list(pair)");
    assert_eq!(shown(rt, built), "[1, 2]");
    let result = construct(rt, list_type, &[int(1), int(2)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: list expected at most 1 argument, got 2"
    );
    let tuple_type = rt.ty(BuiltinType::Tuple);
    let result = construct(rt, tuple_type, &[int(1)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: 'int' object is not iterable"
    );

    let digits = string::from_str(rt, "12").expect("str");
    let int_type = rt.ty(BuiltinType::Int);
    assert_eq!(
        construct(rt, int_type, &[digits]).expect("int('12')"),
        int(12)
    );
    assert_eq!(
        construct(rt, int_type, &[Value::from_f64(-2.7)]).expect("int(-2.7)"),
        int(-2)
    );
    assert_eq!(
        construct(rt, int_type, &[Value::TRUE]).expect("int(True)"),
        int(1)
    );
    assert_eq!(construct(rt, int_type, &[]).expect("int()"), int(0));
    let result = construct(rt, int_type, &[Value::from_f64(f64::NAN)]);
    assert_eq!(
        failure(rt, result),
        "ValueError: cannot convert float NaN to integer"
    );
    let str_type = rt.ty(BuiltinType::Str);
    let shown_int = construct(rt, str_type, &[int(-42)]).expect("str(-42)");
    assert_eq!(text(shown_int), "-42");
    assert_eq!(text(construct(rt, str_type, &[]).expect("str()")), "");
    let float_type = rt.ty(BuiltinType::Float);
    let converted = construct(rt, float_type, &[int(3)]).expect("float(3)");
    assert!(converted.is_float());
    assert_eq!(converted.as_f64().to_bits(), 3.0_f64.to_bits());
    let digits = string::from_str(rt, "2.5").expect("str");
    let parsed = construct(rt, float_type, &[digits]).expect("float('2.5')");
    assert!(parsed.is_float());
    assert_eq!(parsed.as_f64().to_bits(), 2.5_f64.to_bits());
    let range_type = rt.ty(BuiltinType::Range);
    let result = construct(rt, range_type, &[]);
    assert_eq!(
        failure(rt, result),
        "TypeError: range expected at least 1 argument, got 0"
    );
    let range = construct(rt, range_type, &[int(3)]).expect("range(3)");
    assert_eq!(shown(rt, range), "range(0, 3)");
    for (parts, length) in [
        ([int(10), int(0), int(-3)], 4),
        ([int(0), int(10), int(3)], 4),
        ([int(5), int(5), int(1)], 0),
        ([int(5), int(1), int(1)], 0),
        ([int(-4), int(4), int(2)], 4),
    ] {
        let range = construct(rt, range_type, &parts).expect("range");
        assert_eq!(container::len(rt, range).expect("len"), length, "{parts:?}");
    }
    runtime.verify_heap();
}

#[test]
fn exceptions_construct_directly_with_their_args() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let exception = rt.ty(BuiltinType::Exception).value(rt);
    let signal = class(rt, "Signal", &[exception], &[]);
    let built = construct(rt, class_type(signal), &[int(1), int(2)]).expect("Signal(1, 2)");
    assert_eq!(rt.type_of(built), class_type(signal));
    assert_eq!(shown(rt, built), "Signal(1, 2)");
    let args_name = name(rt, "args");
    let args = attribute::getattr(rt, built, args_name).expect("args");
    assert_eq!(shown(rt, args), "(1, 2)");

    let plan = attrs::probe_load(rt, built, args_name).expect("probe");
    let attrs::LoadPlan::NativeGetter {
        type_version,
        descriptor,
    } = plan
    else {
        panic!("expected a native getter plan, got {plan:?}");
    };
    assert_eq!(type_version, class_type(signal).version.get());
    let read = descr::getset_get(rt, descriptor, built).expect("getter hit");
    assert_eq!(shown(rt, read), "(1, 2)");

    let value_error = rt.ty(BuiltinType::ValueError);
    let message = string::from_str(rt, "bad").expect("str");
    let built = construct(rt, value_error, &[message]).expect("ValueError('bad')");
    assert_eq!(shown(rt, built), "ValueError('bad')");

    let stop = rt.ty(BuiltinType::StopIteration);
    let built = construct(rt, stop, &[int(5)]).expect("StopIteration(5)");
    let value_name = name(rt, "value");
    assert_eq!(
        attribute::getattr(rt, built, value_name).expect("value"),
        int(5)
    );
    let built = construct(rt, stop, &[]).expect("StopIteration()");
    assert_eq!(
        attribute::getattr(rt, built, value_name).expect("value"),
        Value::NONE
    );

    // OSError picks its subclass from errno: the generic path keeps doing that.
    let os_error = rt.ty(BuiltinType::OSError);
    let missing = string::from_str(rt, "missing").expect("str");
    let built = construct(rt, os_error, &[int(2), missing]).expect("OSError(2, 'missing')");
    assert_eq!(
        rt.type_of(built),
        rt.ty(BuiltinType::FileNotFoundError),
        "errno 2 maps to FileNotFoundError"
    );
    runtime.verify_heap();
}

#[test]
fn materialised_builtin_exceptions_keep_their_args() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let key_error = rt.ty(BuiltinType::KeyError);
    let built = exceptions::materialize(rt, key_error, objects::ErrArg::Value(int(7)))
        .expect("KeyError(7)");
    assert_eq!(shown(rt, built), "KeyError(7)");
    let stop = rt.ty(BuiltinType::StopIteration);
    let built = exceptions::materialize(rt, stop, objects::ErrArg::Value(int(3)))
        .expect("StopIteration(3)");
    let value_name = name(rt, "value");
    assert_eq!(
        attribute::getattr(rt, built, value_name).expect("value"),
        int(3)
    );
    let built = exceptions::materialize(rt, stop, objects::ErrArg::Empty).expect("StopIteration()");
    assert_eq!(
        attribute::getattr(rt, built, value_name).expect("value"),
        Value::NONE
    );
    runtime.verify_heap();
}

#[test]
fn post_steps_convert_results_to_truth_values() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    assert!(compare::contains_result(rt, Value::TRUE).expect("bool"));
    assert!(!compare::contains_result(rt, int(0)).expect("int"));
    let empty = list::from_slice(rt, &[]).expect("list");
    assert!(!compare::contains_result(rt, empty).expect("empty list"));
    assert!(
        compare::compare_resume_bool(
            rt,
            int(1),
            int(2),
            RichOp::Lt,
            OperandStage::Forward,
            int(3)
        )
        .expect("result kept")
    );
    let result = compare::compare_resume_bool(
        rt,
        Value::NONE,
        int(2),
        RichOp::Lt,
        OperandStage::Reflected,
        Value::NOT_IMPLEMENTED,
    );
    assert_eq!(
        failure(rt, result),
        "TypeError: '<' not supported between instances of 'NoneType' and 'int'"
    );
    assert!(
        compare::compare_resume_bool(
            rt,
            Value::NONE,
            Value::NONE,
            RichOp::Eq,
            OperandStage::Reflected,
            Value::NOT_IMPLEMENTED
        )
        .expect("identity fallback")
    );
    runtime.verify_heap();
}

#[test]
fn failed_lookups_give_attribute_errors_their_name_and_object() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let items = list::from_slice(rt, &[]).expect("list");
    let missing = name(rt, "appendd");
    assert!(attribute::getattr(rt, items, missing).is_err());
    let exception = rt.take_exception();
    let name_key = name(rt, "name");
    let obj_key = name(rt, "obj");
    assert_eq!(
        attribute::getattr(rt, exception, name_key).expect("name"),
        missing
    );
    assert_eq!(
        attribute::getattr(rt, exception, obj_key).expect("obj"),
        items
    );
    // `getattr(o, n, default)` swallows the miss: nothing is built or pending.
    assert_eq!(
        attribute::getattr_opt(rt, items, missing).expect("default"),
        None
    );
    assert!(rt.exception_class().is_none());
    runtime.verify_heap();
}

#[test]
fn getattribute_step_reports_misses_without_exceptions() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let plain = class(rt, "Plain", &[], &[("limit", int(4))]);
    let object = call(rt, plain, &[], Value::NONE).expect("instance");
    let limit = name(rt, "limit");
    assert_eq!(
        attribute::getattribute_opt(rt, object, limit).expect("found"),
        Some(int(4))
    );
    let other = name(rt, "other");
    assert_eq!(
        attribute::getattribute_opt(rt, object, other).expect("miss"),
        None
    );
    assert!(
        rt.exception_class().is_none(),
        "nothing pending after a miss"
    );
    runtime.verify_heap();
}

#[test]
fn native_iterator_hooks_are_never_inherited() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let object = rt.ty(BuiltinType::Object).value(rt);
    let plain = class(rt, "Plain", &[object], &[]);
    assert!(class_type(plain).iternext.get().is_none());
    assert!(class_type(plain).iternext_into.get().is_none());
    assert_eq!(rt.type_of(int(1)), rt.ty(BuiltinType::Int));
    assert_eq!(rt.type_of(Value::TRUE), rt.ty(BuiltinType::Bool));
    assert_eq!(rt.type_of(Value::NONE), rt.ty(BuiltinType::NoneType));
    assert_eq!(rt.type_of(Value::ELLIPSIS), rt.ty(BuiltinType::Ellipsis));
    assert_eq!(
        rt.type_of(Value::NOT_IMPLEMENTED),
        rt.ty(BuiltinType::NotImplementedType)
    );
    runtime.verify_heap();
}

#[test]
fn foreign_member_descriptors_are_not_cached() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let x = string::from_str(rt, "x").expect("str");
    let slots_a = tuple::from_slice(rt, &[x]).expect("slots");
    let a = class(rt, "A", &[], &[("__slots__", slots_a)]);
    let x_name = name(rt, "x");
    let member = attribute::getattr(rt, a, x_name).expect("A.x");
    let y = string::from_str(rt, "y").expect("str");
    let slots_b = tuple::from_slice(rt, &[y]).expect("slots");
    let b = class(rt, "B", &[], &[("__slots__", slots_b), ("y2", member)]);
    let instance = call(rt, b, &[], Value::NONE).expect("B()");
    let y2 = name(rt, "y2");
    assert_eq!(
        attrs::probe_load(rt, instance, y2).expect("probe"),
        attrs::LoadPlan::Generic
    );
    assert_eq!(
        attrs::probe_store(rt, instance, y2).expect("probe"),
        attrs::StorePlan::Generic
    );
    let result = attribute::getattr(rt, instance, y2);
    assert_eq!(
        failure(rt, result),
        "TypeError: descriptor 'x' for 'A' objects doesn't apply to a 'B' object"
    );
    let result = attribute::setattr(rt, instance, y2, int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: descriptor 'x' for 'A' objects doesn't apply to a 'B' object"
    );
    runtime.verify_heap();
}

fn text_hash(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "x")
}

static TEXT_HASH: objects::MethodDef =
    objects::MethodDef::method("__hash__", objects::NativeFn::NoArgs(text_hash));

#[test]
fn bool_none_and_bad_hashes_raise_cpythons_errors() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let bool_none = class(rt, "BoolNone", &[], &[("__bool__", Value::NONE)]);
    let instance = call(rt, bool_none, &[], Value::NONE).expect("BoolNone()");
    let result = objects::number::truthy(rt, instance);
    assert_eq!(
        failure(rt, result),
        "TypeError: 'BoolNone' cannot be interpreted as a boolean"
    );

    let bad_hash = class(rt, "BadHash", &[], &[]);
    let wrapped = descr::from_method_def(rt, class_type(bad_hash), &TEXT_HASH).expect("descriptor");
    let hash_name = name(rt, "__hash__");
    attribute::setattr(rt, bad_hash, hash_name, wrapped).expect("install __hash__");
    let key = call(rt, bad_hash, &[], Value::NONE).expect("BadHash()");
    let map = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(map).expect("dict");
    let result = dict::setitem(rt, map, key, int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot use 'BadHash' as a dict key (__hash__ method should return an \
         integer)"
    );
    let items = list::from_slice(rt, &[]).expect("list");
    let result = dict::setitem(rt, map, items, int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')"
    );
    runtime.verify_heap();
}
