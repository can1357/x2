//! Shared-key inline instance attributes, the attribute-cache probes and the method cache
//! (objects-api §15). Run normally and with `X2_GC_STRESS=1`.

mod support;

use abi::Value;
use objects::call::call;
use objects::container;
use objects::dict::{self, Dict};
use objects::repr;
use objects::string::{self, Str};
use objects::tuple;
use objects::{
    BuiltinType, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, Type, attribute, attrs, descr,
    exceptions, instance, intern, mro, slots, typeops,
};
use support::{Runtime, text};

// ── helpers ──────────────────────────────────────────────────────────────────────────────

const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// An interned name, as the compiler produces them.
fn name(rt: &mut Rt, text: &'static str) -> Value {
    intern::intern_static(rt, text).expect("interned name")
}

fn tuple_of(rt: &mut Rt, items: &[Value]) -> Value {
    tuple::from_slice(rt, items).expect("tuple")
}

/// `type(name, bases, ns)` where `ns` holds `__static_attributes__ = statics`.
fn class_with_statics(
    rt: &mut Rt,
    class_name: &str,
    bases: &[Value],
    statics: &[&'static str],
) -> Value {
    let ns = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(ns).expect("dict");
    let names: Vec<Value> = statics.iter().map(|&text| name(rt, text)).collect();
    let statics = tuple_of(rt, &names);
    let key = name(rt, "__static_attributes__");
    dict::setitem(rt, map, key, statics).expect("statics");
    let class_name = string::from_str(rt, class_name).expect("name");
    let bases = tuple_of(rt, bases);
    let metatype = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metatype, &[class_name, bases, ns], Value::NONE).expect("class")
}

fn class_type(class: Value) -> Gc<Type> {
    Gc::<Type>::downcast(class).expect("a class")
}

fn new(rt: &mut Rt, class: Value) -> Value {
    call(rt, class, &[], Value::NONE).expect("instance")
}

fn get(rt: &mut Rt, obj: Value, attr: &'static str) -> PyResult<Value> {
    let key = name(rt, attr);
    attribute::getattr(rt, obj, key)
}

fn set(rt: &mut Rt, obj: Value, attr: &'static str, value: Value) {
    let key = name(rt, attr);
    attribute::setattr(rt, obj, key, value).expect("setattr");
}

fn delete(rt: &mut Rt, obj: Value, attr: &'static str) -> PyResult<()> {
    let key = name(rt, attr);
    attribute::delattr(rt, obj, key)
}

/// The keys of `obj.__dict__`, in order.
fn dict_keys(rt: &mut Rt, obj: Value) -> Vec<String> {
    let namespace = get(rt, obj, "__dict__").expect("__dict__");
    let map = Gc::<Dict>::downcast(namespace).expect("a dict");
    let mut cursor = 0;
    let mut keys = Vec::new();
    while let Some((key, _)) = dict::next_item(map, &mut cursor) {
        keys.push(text(key));
    }
    keys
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

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn echo(_rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn custom_getattribute(_rt: &mut Rt, _this: Value, attr: Value) -> PyResult<Value> {
    Ok(attr)
}

static METHOD: MethodDef = MethodDef::method("m", NativeFn::OneArg(echo));
static GETATTRIBUTE: MethodDef =
    MethodDef::method("__getattribute__", NativeFn::OneArg(custom_getattribute));

fn install(rt: &mut Rt, class: Value, def: &'static MethodDef) {
    let descriptor = descr::from_method_def(rt, class_type(class), def).expect("descriptor");
    let key = string::from_str(rt, def.name).expect("name");
    attribute::setattr(rt, class, key, descriptor).expect("install");
}

// ── layout and behaviour ─────────────────────────────────────────────────────────────────

#[test]
fn attributes_live_inline_and_take_less_memory() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let point = class_with_statics(rt, "Point", &[], &["x", "y"]);
    assert_eq!(instance::capacity(rt, class_type(point)), 2);
    let empty = class_with_statics(rt, "Empty", &[], &[]);
    assert_eq!(
        instance::capacity(rt, class_type(empty)),
        4,
        "default capacity"
    );
    let list_type = rt.ty(BuiltinType::List).value(rt);
    let builtin_based = class_with_statics(rt, "L", &[list_type], &["x"]);
    assert_eq!(class_type(builtin_based).inline_capacity(), Some(0));

    let p = new(rt, point);
    set(rt, p, "x", int(1));
    set(rt, p, "y", int(2));
    assert_eq!(get(rt, p, "x").expect("x"), int(1));
    assert_eq!(get(rt, p, "y").expect("y"), int(2));
    let y = name(rt, "y");
    let index = attrs::probe_load(rt, p, y).expect("probe");
    assert!(
        matches!(index, attrs::LoadPlan::InlineValue { index: 1, .. }),
        "{index:?}"
    );
    assert_eq!(instance::inline_value(p, 1), Some(int(2)));
    // header (holding the inline counts) + two values + the __dict__ field
    assert_eq!(typeops::allocation_size(rt, p), 16 + 2 * 8 + 8);
    set(rt, p, "x", int(3));
    assert_eq!(get(rt, p, "x").expect("overwritten"), int(3));
    let result = get(rt, p, "z");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'Point' object has no attribute 'z'"
    );
    runtime.verify_heap();
}

#[test]
fn dataclass_fields_size_instances_at_the_first_allocation() {
    const FIELDS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    // `__post_init__` stores `total`; `@dataclass` adds `__dataclass_fields__` after the
    // class exists and generates the `__init__` storing the fields.
    let record = class_with_statics(rt, "Record", &[], &["total"]);
    let early = class_with_statics(rt, "Early", &[], &[]);
    new(rt, early);
    for class in [record, early] {
        let fields = dict::new(rt).expect("dict");
        let map = Gc::<Dict>::downcast(fields).expect("dict");
        for field in FIELDS {
            let key = name(rt, field);
            dict::setitem(rt, map, key, Value::NONE).expect("field");
        }
        set(rt, class, "__dataclass_fields__", fields);
    }
    assert_eq!(
        instance::capacity(rt, class_type(early)),
        4,
        "an allocation before decoration fixed the default"
    );

    let r = new(rt, record);
    for (field, index) in FIELDS.into_iter().chain(["total"]).zip(0..) {
        set(rt, r, field, int(index));
    }
    assert_eq!(instance::capacity(rt, class_type(record)), 7);
    assert_eq!(
        instance::inline_value(r, 6),
        Some(int(6)),
        "fields and post-init attributes stay inline"
    );
}

#[test]
fn dict_materialises_in_insertion_order_and_stays_coherent() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["a", "b", "c"]);
    let first = new(rt, class);
    set(rt, first, "a", int(1));
    set(rt, first, "b", int(2));
    let second = new(rt, class);
    set(rt, second, "b", int(2));
    set(rt, second, "a", int(1));
    assert_eq!(
        instance::inline_value(second, 0),
        None,
        "out-of-order insert materialised"
    );
    assert_eq!(dict_keys(rt, second), ["b", "a"]);
    assert_eq!(dict_keys(rt, first), ["a", "b"]);
    assert_eq!(
        instance::inline_value(first, 0),
        None,
        "__dict__ access materialised"
    );
    set(rt, first, "c", int(3));
    assert_eq!(dict_keys(rt, first), ["a", "b", "c"]);
    let namespace = get(rt, first, "__dict__").expect("__dict__");
    let map = Gc::<Dict>::downcast(namespace).expect("dict");
    let key = name(rt, "d");
    dict::setitem(rt, map, key, int(4)).expect("write through the dict");
    assert_eq!(get(rt, first, "d").expect("seen as attribute"), int(4));
    assert_eq!(get(rt, first, "__dict__").expect("same dict"), namespace);
    runtime.verify_heap();
}

#[test]
fn overflow_and_deletion_fall_back_to_the_dict() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["a"]);
    let value = new(rt, class);
    set(rt, value, "a", int(1));
    set(rt, value, "b", int(2));
    assert_eq!(get(rt, value, "a").expect("a"), int(1));
    assert_eq!(get(rt, value, "b").expect("b"), int(2));
    assert_eq!(dict_keys(rt, value), ["a", "b"]);

    let wide = class_with_statics(rt, "W", &[], &["a", "b"]);
    let value = new(rt, wide);
    set(rt, value, "a", int(1));
    set(rt, value, "b", int(2));
    delete(rt, value, "b").expect("delete the last in place");
    assert_eq!(
        instance::inline_value(value, 0),
        Some(int(1)),
        "still inline"
    );
    set(rt, value, "b", int(3));
    delete(rt, value, "a").expect("delete a middle attribute in place");
    assert_eq!(instance::inline_value(value, 0), None, "cleared");
    assert_eq!(
        instance::inline_value(value, 1),
        Some(int(3)),
        "middle delete keeps inline storage"
    );
    assert!(attrs::existing_dict(rt, value).is_none(), "no dict allocated");
    let result = delete(rt, value, "a");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'W' object has no attribute 'a'"
    );
    // Re-inserting `a` while `b` is set materialises to preserve insertion order (`b`, `a`).
    set(rt, value, "a", int(4));
    assert_eq!(instance::inline_value(value, 1), None, "reinsert materialised");
    assert_eq!(dict_keys(rt, value), ["b", "a"]);

    // Deleting `a` then `b` drops `used` back to 0 so `a` can reuse its inline slot.
    let reused = new(rt, wide);
    set(rt, reused, "a", int(1));
    set(rt, reused, "b", int(2));
    delete(rt, reused, "a").expect("delete middle");
    delete(rt, reused, "b").expect("delete last lowers used past hole");
    set(rt, reused, "a", int(5));
    assert_eq!(instance::inline_value(reused, 0), Some(int(5)), "reused inline slot");
    assert!(attrs::existing_dict(rt, reused).is_none(), "still no dict");
    assert_eq!(dict_keys(rt, reused), ["a"]);
    runtime.verify_heap();
}

#[test]
fn class_assignment_and_state_keep_inline_attributes() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let a = class_with_statics(rt, "A", &[], &["x"]);
    let b = class_with_statics(rt, "B", &[], &["y", "z"]);
    let value = new(rt, a);
    set(rt, value, "x", int(1));
    let state = instance::getstate(rt, value).expect("state");
    let state = Gc::<Dict>::downcast(state).expect("the instance dict");
    let x = name(rt, "x");
    assert_eq!(dict::lookup(rt, state, x).expect("lookup"), Some(int(1)));

    let other = new(rt, a);
    set(rt, other, "x", int(2));
    let key = name(rt, "__class__");
    attribute::setattr(rt, other, key, b).expect("__class__ assignment");
    assert_eq!(
        get(rt, other, "x").expect("kept across the class change"),
        int(2)
    );
    set(rt, other, "y", int(3));
    assert_eq!(dict_keys(rt, other), ["x", "y"]);
    runtime.verify_heap();
}

#[test]
fn dict_replacement_gets_a_fresh_keys_version() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["x"]);
    let value = new(rt, class);
    set(rt, value, "x", int(1));
    let replacement = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(replacement).expect("dict");
    let before = dict::keys_version(rt, map);
    let key = name(rt, "__dict__");
    attribute::setattr(rt, value, key, replacement).expect("replace __dict__");
    assert_ne!(dict::keys_version(rt, map), before);
    let result = get(rt, value, "x");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'A' object has no attribute 'x'"
    );
    runtime.verify_heap();
}

// ── probes, guards and the method cache ──────────────────────────────────────────────────

#[test]
fn method_probe_and_shadowing_invalidate_by_version() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["m"]);
    install(rt, class, &METHOD);
    let value = new(rt, class);
    let m = name(rt, "m");
    let plan = attrs::probe_method(rt, value, m).expect("probe");
    let attrs::MethodPlan::Method {
        type_version,
        shadow,
        ..
    } = plan
    else {
        panic!("expected a method plan, got {plan:?}");
    };
    assert!(attrs::method_hit(rt, value, type_version, shadow));
    set(rt, value, "m", int(5));
    assert_ne!(
        class_type(class).version.get(),
        type_version,
        "shadowing key re-versions the class"
    );
    assert!(!attrs::method_hit(rt, value, type_version, shadow));
    assert_eq!(get(rt, value, "m").expect("instance value wins"), int(5));
    let plan = attrs::probe_method(rt, value, m).expect("probe");
    assert_eq!(
        plan,
        attrs::MethodPlan::Generic,
        "this instance holds `m` inline"
    );
    // Another instance without `m` set (or `value` after deleting `m`) still gets a
    // specialised method plan guarding both no dict and the unset inline slot.
    let sibling = new(rt, class);
    let plan = attrs::probe_method(rt, sibling, m).expect("probe on unshadowed sibling");
    let attrs::MethodPlan::Method {
        type_version: v2,
        shadow: unset_shadow,
        ..
    } = plan
    else {
        panic!("expected NoDictAndUnset method plan, got {plan:?}");
    };
    assert!(matches!(
        unset_shadow,
        attrs::ShadowCheck::NoDictAndUnset { index: 0, .. }
    ));
    assert_eq!(
        attrs::ShadowCheck::decode(unset_shadow.encode()),
        unset_shadow
    );
    assert!(attrs::method_hit(rt, sibling, v2, unset_shadow));
    assert!(
        !attrs::method_hit(rt, value, v2, unset_shadow),
        "shadowed instance misses"
    );
    delete(rt, value, "m").expect("delete shadowing attribute");
    assert!(
        attrs::method_hit(rt, value, v2, unset_shadow),
        "deleting shadowing attribute restores class method hit"
    );
    set(rt, value, "m", int(6));
    assert!(
        !attrs::method_hit(rt, value, v2, unset_shadow),
        "re-shadowing misses again"
    );
    runtime.verify_heap();
}

#[test]
fn store_and_load_plans() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["x"]);
    let value = new(rt, class);
    set(rt, value, "x", int(1));
    let x = name(rt, "x");
    let plan = attrs::probe_store(rt, value, x).expect("probe");
    let attrs::StorePlan::InlineValue {
        type_version,
        index,
    } = plan
    else {
        panic!("expected an inline store, got {plan:?}");
    };
    assert_eq!(class_type(class).version.get(), type_version);
    assert!(instance::set_inline_value(rt, value, index, int(9)));
    assert_eq!(get(rt, value, "x").expect("x"), int(9));
    let fresh = new(rt, class);
    assert!(
        instance::set_inline_value(rt, fresh, index, int(1)),
        "a fresh instance appends"
    );
    assert_eq!(get(rt, fresh, "x").expect("appended"), int(1));
    assert!(
        !instance::set_inline_value(rt, int(3), index, int(1)),
        "safe on any value"
    );
    assert_eq!(instance::inline_value(Value::NONE, 0), None);

    let class_attr = name(rt, "limit");
    attribute::setattr(rt, class, class_attr, int(10)).expect("class attribute");
    let plan = attrs::probe_load(rt, value, class_attr).expect("probe");
    assert!(
        matches!(plan, attrs::LoadPlan::ClassValue { value, .. } if value == int(10)),
        "{plan:?}"
    );
    let plan = attrs::probe_load(rt, class, class_attr).expect("probe on the class");
    assert!(
        matches!(plan, attrs::LoadPlan::TypeAttribute { value, .. } if value == int(10)),
        "{plan:?}"
    );

    let custom = class_with_statics(rt, "C", &[], &[]);
    install(rt, custom, &GETATTRIBUTE);
    let other = new(rt, custom);
    assert_eq!(
        attrs::probe_load(rt, other, x).expect("probe"),
        attrs::LoadPlan::Generic
    );
    runtime.verify_heap();
}

#[test]
fn method_cache_follows_class_changes() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let base = class_with_statics(rt, "Base", &[], &[]);
    let derived = class_with_statics(rt, "Derived", &[base], &[]);
    let key = name(rt, "attr");
    let key_str = Gc::<Str>::downcast(key).expect("str");
    assert_eq!(mro::lookup_cached(rt, class_type(derived), key_str), None);
    attribute::setattr(rt, base, key, int(1)).expect("set on the base");
    assert_eq!(
        mro::lookup_cached(rt, class_type(derived), key_str),
        Some(int(1))
    );
    assert_eq!(
        mro::lookup_cached(rt, class_type(derived), key_str),
        Some(int(1)),
        "cached hit"
    );
    attribute::setattr(rt, derived, key, int(2)).expect("override");
    assert_eq!(
        mro::lookup_cached(rt, class_type(derived), key_str),
        Some(int(2))
    );
    attribute::delattr(rt, base, key).expect("delete on the base");
    assert_eq!(mro::lookup_cached(rt, class_type(base), key_str), None);
    runtime.verify_heap();
}

// ── instance attributes shadowing class attributes ───────────────────────────────────────

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn eight(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(8))
}
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn three(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(3))
}

static LEN: MethodDef = MethodDef::method("__len__", NativeFn::NoArgs(three));
static EIGHT: MethodDef = MethodDef::method("eight", NativeFn::NoArgs(eight));
static PROPERTY_GETTER: MethodDef = MethodDef::method("getter", NativeFn::OneArg(echo));

#[test]
fn inline_instance_attributes_shadow_non_data_descriptors_only() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "C", &[], &[]);
    install(rt, class, &LEN);
    let value = new(rt, class);
    let len_name = name(rt, "__len__");
    assert_eq!(
        attrs::instance_attribute(rt, value, len_name).expect("probe"),
        None
    );
    let replacement = descr::new_native_function(rt, &EIGHT, Value::NONE).expect("function");
    set(rt, value, "__len__", replacement);
    assert_eq!(
        instance::inline_value(value, 0),
        Some(replacement),
        "stored inline"
    );
    assert_eq!(
        attrs::instance_attribute(rt, value, len_name).expect("probe"),
        Some(replacement)
    );
    assert_eq!(
        get(rt, value, "__len__").expect("instance wins"),
        replacement
    );
    assert_eq!(container::len(rt, value).expect("len() uses the class"), 3);
    delete(rt, value, "__len__").expect("delete the shadowing attribute");
    assert_eq!(
        attrs::instance_attribute(rt, value, len_name).expect("probe"),
        None
    );
    let method = get(rt, value, "__len__").expect("the class method reappears");
    assert_eq!(call(rt, method, &[], Value::NONE).expect("bound"), int(3));

    let getter = descr::new_native_function(rt, &PROPERTY_GETTER, Value::NONE).expect("getter");
    let property = rt.ty(BuiltinType::Property);
    let prop = typeops::call_type(rt, property, &[getter], Value::NONE).expect("property");
    let p_name = name(rt, "p");
    attribute::setattr(rt, class, p_name, prop).expect("class property");
    let result = attribute::setattr(rt, value, p_name, int(1));
    assert!(
        result.is_err(),
        "a read-only property is not shadowed by a store"
    );
    rt.clear_exception();
    let own = attrs::instance_dict(rt, value)
        .expect("dict")
        .expect("a dict");
    dict::setitem(rt, own, p_name, int(1)).expect("instance entry");
    assert_eq!(
        get(rt, value, "p").expect("the data descriptor wins"),
        value
    );
    runtime.verify_heap();
}

// ── class-call plans (§16.3) ─────────────────────────────────────────────────────────────

#[test]
fn class_call_plans_and_pre_and_post_steps() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let plain = class_with_statics(rt, "Plain", &[], &["x"]);
    let plan = typeops::class_call_plan(rt, class_type(plain));
    let typeops::ClassCallPlan::AllocateOnly {
        class_version,
        metatype_version,
    } = plan
    else {
        panic!("expected AllocateOnly, got {plan:?}");
    };
    assert_eq!(class_version, class_type(plain).version.get());
    assert_eq!(metatype_version, rt.ty(BuiltinType::Type).version.get());
    let value =
        typeops::allocate_instance(rt, class_type(plain), &[], Value::NONE).expect("allocate");
    assert_eq!(rt.type_of(value), class_type(plain));
    let result = typeops::allocate_instance(rt, class_type(plain), &[int(1)], Value::NONE);
    assert_eq!(failure(rt, result), "TypeError: Plain() takes no arguments");

    let list_type = rt.ty(BuiltinType::List);
    assert_eq!(
        typeops::class_call_plan(rt, list_type),
        typeops::ClassCallPlan::Generic
    );
    let native_init = class_with_statics(rt, "NativeInit", &[], &[]);
    install(rt, native_init, &NATIVE_INIT);
    assert_eq!(
        typeops::class_call_plan(rt, class_type(native_init)),
        typeops::ClassCallPlan::Generic,
        "only exact Python functions are pushed as frames"
    );
    let with_args = typeops::allocate_instance(rt, class_type(native_init), &[int(1)], Value::NONE)
        .expect("excess arguments are fine when __init__ is overridden");
    assert_eq!(rt.type_of(with_args), class_type(native_init));

    assert!(typeops::check_init_result(rt, Value::NONE).is_ok());
    let result = typeops::check_init_result(rt, int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: __init__() should return None, not 'int'"
    );
    assert_eq!(
        slots::python_slot(rt, class_type(native_init), Slot::Init),
        None
    );
    runtime.verify_heap();
}

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn native_init(
    _rt: &mut Rt,
    _this: Value,
    _args: &[Value],
    _kwnames: Value,
) -> PyResult<Value> {
    Ok(Value::NONE)
}

static NATIVE_INIT: MethodDef = MethodDef::method("__init__", NativeFn::Keywords(native_init));

#[test]
fn dict_value_plans_guard_on_the_keys_version() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "A", &[], &["x"]);
    let value = new(rt, class);
    set(rt, value, "x", int(1));
    get(rt, value, "__dict__").expect("materialise");
    let x = name(rt, "x");
    let plan = attrs::probe_load(rt, value, x).expect("probe");
    let attrs::LoadPlan::DictValue {
        type_version,
        keys_version,
        index,
    } = plan
    else {
        panic!("expected a dict plan, got {plan:?}");
    };
    assert_eq!(
        attrs::dict_value(rt, value, type_version, keys_version, index),
        Some(int(1))
    );
    let store = attrs::probe_store(rt, value, x).expect("probe");
    assert_eq!(
        store,
        attrs::StorePlan::DictValue {
            type_version,
            keys_version,
            index
        }
    );
    assert!(attrs::set_dict_value(
        rt,
        value,
        (type_version, keys_version),
        index,
        int(2)
    ));
    assert_eq!(get(rt, value, "x").expect("x"), int(2));
    set(rt, value, "y", int(3));
    assert_eq!(
        attrs::dict_value(rt, value, type_version, keys_version, index),
        None,
        "keys changed"
    );
    assert!(!attrs::set_dict_value(
        rt,
        value,
        (type_version, keys_version),
        index,
        int(4)
    ));
    assert_eq!(
        attrs::dict_value(rt, int(1), type_version, keys_version, index),
        None
    );
    runtime.verify_heap();
}

#[test]
fn class_attributes_of_mutable_types_are_never_cached() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let marker_class = class_with_statics(rt, "Marker", &[], &[]);
    let marker = new(rt, marker_class);
    let class = class_with_statics(rt, "A", &[], &["x"]);
    let x = name(rt, "x");
    attribute::setattr(rt, class, x, marker).expect("class attribute of a heap type");
    let value = new(rt, class);
    assert_eq!(
        attrs::probe_load(rt, value, x).expect("probe"),
        attrs::LoadPlan::Generic
    );
    set(rt, value, "x", int(1));
    assert_eq!(
        attrs::probe_load(rt, value, x).expect("probe"),
        attrs::LoadPlan::Generic,
        "Marker could gain __set__"
    );
    assert_eq!(
        attrs::probe_store(rt, value, x).expect("probe"),
        attrs::StorePlan::Generic
    );
    assert_eq!(
        attrs::probe_load(rt, class, x).expect("probe"),
        attrs::LoadPlan::Generic
    );
    runtime.verify_heap();
}

// ── performance entry points ─────────────────────────────────────────────────────────────

#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn setter(_rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

static SETTER: MethodDef = MethodDef::method(
    "setter",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: setter,
    },
);

#[test]
fn property_store_plan_and_native_entries() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let getter = descr::new_native_function(rt, &PROPERTY_GETTER, Value::NONE).expect("getter");
    let set_fn = descr::new_native_function(rt, &SETTER, Value::NONE).expect("setter");
    let property = rt.ty(BuiltinType::Property);
    let prop = typeops::call_type(rt, property, &[getter, set_fn], Value::NONE).expect("property");
    let class = class_with_statics(rt, "A", &[], &[]);
    let p = name(rt, "p");
    attribute::setattr(rt, class, p, prop).expect("class property");
    let value = new(rt, class);
    let plan = attrs::probe_store(rt, value, p).expect("probe");
    assert!(
        matches!(plan, attrs::StorePlan::Property { setter, .. } if setter == set_fn),
        "{plan:?}"
    );
    let plan = attrs::probe_load(rt, value, p).expect("probe");
    assert!(
        matches!(plan, attrs::LoadPlan::Property { getter: g, .. } if g == getter),
        "{plan:?}"
    );

    install(rt, class, &METHOD);
    let m = name(rt, "m");
    let descriptor = attribute::getattr(rt, class, m).expect("method descriptor");
    let Some(descr::NativeEntry::Unbound { def, owner }) = descr::native_entry(descriptor) else {
        panic!("expected an unbound entry");
    };
    assert!(descr::receiver_fits(rt.type_of(value), owner));
    let result = descr::call_def(rt, def, value, &[int(4)])
        .expect("fits")
        .expect("ran");
    assert_eq!(result, int(4));
    assert!(
        descr::call_def(rt, def, value, &[]).is_none(),
        "arity mismatch runs nothing"
    );
    let bound = attribute::getattr(rt, value, m).expect("bound builtin");
    let Some(descr::NativeEntry::Bound {
        def,
        bound: receiver,
    }) = descr::native_entry(bound)
    else {
        panic!("expected a bound entry");
    };
    assert_eq!(receiver, value);
    assert_eq!(
        descr::call_def(rt, def, receiver, &[int(5)])
            .expect("fits")
            .expect("ran"),
        int(5)
    );
    let object = rt.ty(BuiltinType::Object).value(rt);
    let new_name = name(rt, "__new__");
    let new_builtin = attribute::getattr(rt, object, new_name).expect("object.__new__");
    assert!(
        descr::native_entry(new_builtin).is_none(),
        "__new__ keeps the generic path"
    );
    runtime.verify_heap();
}

#[test]
fn exception_chain_fields_read_the_struct_and_validate_writes() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let key_error = rt.ty(BuiltinType::KeyError);
    let error = typeops::call_type(rt, key_error, &[int(1)], Value::NONE).expect("KeyError(1)");
    assert_eq!(
        exceptions::chain_field(error, Name::Traceback),
        Some(Value::NONE)
    );
    assert_eq!(
        exceptions::chain_field(error, Name::SuppressContext),
        Some(Value::FALSE)
    );
    assert_eq!(exceptions::chain_field(int(1), Name::Cause), None);
    let value_error = rt.ty(BuiltinType::ValueError);
    let cause = typeops::call_type(rt, value_error, &[], Value::NONE).expect("ValueError()");
    exceptions::set_chain_field(rt, error, Name::Cause, cause)
        .expect("an exception")
        .expect("valid cause");
    assert_eq!(exceptions::chain_field(error, Name::Cause), Some(cause));
    assert_eq!(
        exceptions::chain_field(error, Name::SuppressContext),
        Some(Value::TRUE)
    );
    let result =
        exceptions::set_chain_field(rt, error, Name::Context, int(3)).expect("an exception");
    assert_eq!(
        failure(rt, result),
        "TypeError: exception context must be None or derive from BaseException"
    );
    runtime.verify_heap();
}

#[test]
fn first_stores_of_a_fresh_class_are_cacheable_appends() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let class = class_with_statics(rt, "P", &[], &["x", "y"]);
    let first = new(rt, class);
    let y = name(rt, "y");
    let plan = attrs::probe_store(rt, first, y).expect("probe before any store");
    let attrs::StorePlan::InlineValue {
        type_version,
        index,
    } = plan
    else {
        panic!("expected an inline store, got {plan:?}");
    };
    assert_eq!(index, 0, "the first name the class stores gets key 0");
    assert_eq!(class_type(class).version.get(), type_version);
    assert!(
        instance::set_inline_value(rt, first, index, int(2)),
        "appends"
    );
    assert_eq!(get(rt, first, "y").expect("y"), int(2));
    let x = name(rt, "x");
    let plan = attrs::probe_store(rt, first, x).expect("probe");
    assert!(
        matches!(plan, attrs::StorePlan::InlineValue { index: 1, .. }),
        "{plan:?}"
    );
    set(rt, first, "x", int(1));
    assert_eq!(dict_keys(rt, first), ["y", "x"]);

    let second = new(rt, class);
    assert!(
        instance::set_inline_value(rt, second, 1, int(10)),
        "append past a gap"
    );
    assert!(
        !instance::set_inline_value(rt, second, 0, int(20)),
        "an earlier slot would break order"
    );
    assert_eq!(get(rt, second, "x").expect("x"), int(10));
    set(rt, second, "y", int(20));
    assert_eq!(dict_keys(rt, second), ["x", "y"]);
    runtime.verify_heap();
}
