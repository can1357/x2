#![expect(
    clippy::unnecessary_wraps,
    reason = "native method callbacks share one fallible signature"
)]

//! The object model: class creation, MRO, attribute precedence, descriptors, properties,
//! `super`, slots, attribute hooks, `__bases__`/`__class__` assignment, metaclasses,
//! version invalidation and the native calling convention. Method bodies are native
//! functions (no interpreter exists below this crate). Expected messages are CPython
//! 3.14.6's. Run normally and with `X2_GC_STRESS=1`.

mod support;

use abi::Value;
use objects::call::call;
use objects::container;
use objects::dict::{self, Dict};
use objects::number::{binary_op, truthy};
use objects::repr;
use objects::tuple::{self, Tuple};
use objects::{
    BinOp, BuiltinType, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Rt, Slot, Type,
    TypeFlags, attribute, attrs, descr, instance, list, mro, native, string, typeops,
};
use support::{Runtime, text};

// ── helpers ──────────────────────────────────────────────────────────────────────────────

/// A small int.
const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

/// A new str.
fn s(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

/// A tuple of `items`.
fn tuple_of(rt: &mut Rt, items: &[Value]) -> Value {
    tuple::from_slice(rt, items).expect("tuple")
}

/// A namespace dict with `entries`.
fn namespace(rt: &mut Rt, entries: &[(&str, Value)]) -> Value {
    let ns = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(ns).expect("dict");
    for &(key, value) in entries {
        let key = s(rt, key);
        dict::setitem(rt, map, key, value).expect("namespace entry");
    }
    ns
}

/// `metatype(name, bases, ns)`.
fn make_class_with(
    rt: &mut Rt,
    metatype: Value,
    name: &str,
    bases: &[Value],
    ns: Value,
) -> PyResult<Value> {
    let name = s(rt, name);
    let bases = tuple_of(rt, bases);
    let metatype = Gc::<Type>::downcast(metatype).expect("a metatype");
    typeops::call_type(rt, metatype, &[name, bases, ns], Value::NONE)
}

/// `type(name, bases, ns)`.
fn make_class(rt: &mut Rt, name: &str, bases: &[Value], ns: Value) -> PyResult<Value> {
    let metatype = rt.ty(BuiltinType::Type).value(rt);
    make_class_with(rt, metatype, name, bases, ns)
}

/// `type(name, bases, {})`, which must succeed.
fn plain_class(rt: &mut Rt, name: &str, bases: &[Value]) -> Value {
    let ns = namespace(rt, &[]);
    make_class(rt, name, bases, ns).expect("class creation")
}

/// The type behind a class value.
fn class_type(class: Value) -> Gc<Type> {
    Gc::<Type>::downcast(class).expect("a class")
}

/// `cls()`.
fn instantiate(rt: &mut Rt, class: Value) -> Value {
    call(rt, class, &[], Value::NONE).expect("instantiation")
}

/// `getattr(obj, name)`.
fn get(rt: &mut Rt, obj: Value, name: &str) -> PyResult<Value> {
    let name = s(rt, name);
    attribute::getattr(rt, obj, name)
}

/// `setattr(obj, name, value)`.
fn set(rt: &mut Rt, obj: Value, name: &str, value: Value) -> PyResult<()> {
    let name = s(rt, name);
    attribute::setattr(rt, obj, name, value)
}

/// `delattr(obj, name)`.
fn delete(rt: &mut Rt, obj: Value, name: &str) -> PyResult<()> {
    let name = s(rt, name);
    attribute::delattr(rt, obj, name)
}

/// Installs `def` on `class` under its name, as `class.name = <descriptor>`.
fn install(rt: &mut Rt, class: Value, def: &'static MethodDef) {
    let descriptor = descr::from_method_def(rt, class_type(class), def).expect("descriptor");
    set(rt, class, def.name, descriptor).expect("install");
}

/// The class names of `class.__mro__`.
fn mro_names(class: Value) -> Vec<String> {
    let mro = Gc::<Tuple>::downcast(class_type(class).mro.get()).expect("an MRO");
    (0..tuple::len(mro))
        .map(|index| {
            class_type(tuple::item(mro, index))
                .display_name()
                .to_string()
        })
        .collect()
}

/// `"Class: message"` of the exception `result` raised, which is then cleared.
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

/// The text of a str result.
fn text_of(result: PyResult<Value>) -> String {
    text(result.expect("a str result"))
}

// ── native method bodies ─────────────────────────────────────────────────────────────────

const fn forty_two(_rt: &mut Rt, _this: Value, _instance: Value) -> PyResult<Value> {
    Ok(int(42))
}
const fn ninety_nine(_rt: &mut Rt, _this: Value, _name: Value) -> PyResult<Value> {
    Ok(int(99))
}
const fn echo_name(_rt: &mut Rt, _this: Value, name: Value) -> PyResult<Value> {
    Ok(name)
}
const fn echo(_rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}
const fn length_three(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(3))
}
fn who_a(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "A")
}
fn who_b(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "B")
}
fn descriptor_get(rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    string::from_str(rt, "from __get__")
}
const fn descriptor_set(_rt: &mut Rt, _this: Value, _args: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}
fn record_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let last = string::from_str(rt, "last")?;
    attrs::generic_setattr(rt, this, last, Some(args[1]))?;
    Ok(Value::NONE)
}
fn meta_tag(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "meta")
}
const fn always_true(_rt: &mut Rt, _this: Value, _instance: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}
const fn count_args(_rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    Ok(int(args.len() as i64))
}

static GETTER: MethodDef = MethodDef::method("getter", NativeFn::OneArg(forty_two));
static GETATTR: MethodDef = MethodDef::method("__getattr__", NativeFn::OneArg(ninety_nine));
static GETATTRIBUTE: MethodDef = MethodDef::method("__getattribute__", NativeFn::OneArg(echo_name));
static SETATTR: MethodDef = MethodDef::method(
    "__setattr__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: record_setattr,
    },
);
static ECHO: MethodDef = MethodDef::method("echo", NativeFn::OneArg(echo));
static ADD: MethodDef = MethodDef::method("__add__", NativeFn::OneArg(echo));
static LEN: MethodDef = MethodDef::method("__len__", NativeFn::NoArgs(length_three));
static WHO_A: MethodDef = MethodDef::method("who", NativeFn::NoArgs(who_a));
static WHO_B: MethodDef = MethodDef::method("who", NativeFn::NoArgs(who_b));
static DESCR_GET: MethodDef = MethodDef::method(
    "__get__",
    NativeFn::Positional {
        min: 1,
        max: 2,
        f: descriptor_get,
    },
);
static DESCR_SET: MethodDef = MethodDef::method(
    "__set__",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: descriptor_set,
    },
);
static META_TAG: MethodDef = MethodDef::getter("tag", meta_tag);
static INSTANCE_CHECK: MethodDef =
    MethodDef::method("__instancecheck__", NativeFn::OneArg(always_true));
static PAIR: MethodDef = MethodDef::method(
    "pair",
    NativeFn::Positional {
        min: 1,
        max: 2,
        f: count_args,
    },
);
static NO_ARGS: MethodDef = MethodDef::method("nothing", NativeFn::NoArgs(length_three));

/// A `property` whose getter returns 42.
fn answer_property(rt: &mut Rt) -> Value {
    let getter = descr::new_native_function(rt, &GETTER, Value::NONE).expect("getter");
    let class = rt.ty(BuiltinType::Property);
    typeops::call_type(rt, class, &[getter], Value::NONE).expect("property")
}

// ── bootstrap ────────────────────────────────────────────────────────────────────────────

#[test]
fn builtin_types_are_ready_with_slots_and_flags() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let object = rt.ty(BuiltinType::Object);
    let ty = rt.ty(BuiltinType::Type);
    assert!(object.slot(Slot::GetAttribute).is_some());
    assert_ne!(object.slot(Slot::GetAttribute), ty.slot(Slot::GetAttribute));
    assert!(!object.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE));
    assert!(
        rt.ty(BuiltinType::Property)
            .has_flags(TypeFlags::DATA_DESCRIPTOR)
    );
    assert!(
        rt.ty(BuiltinType::StaticMethod)
            .has_flags(TypeFlags::DESCRIPTOR)
    );
    assert!(
        !rt.ty(BuiltinType::StaticMethod)
            .has_flags(TypeFlags::DATA_DESCRIPTOR)
    );
    assert_eq!(
        mro_names(rt.ty(BuiltinType::Bool).value(rt)),
        ["bool", "int", "object"]
    );
    let none_type = rt.ty(BuiltinType::NoneType).value(rt);
    assert_eq!(text_of(repr::repr(rt, none_type)), "<class 'NoneType'>");
    let object_value = object.value(rt);
    let doc = get(rt, object_value, "__doc__");
    assert!(text_of(doc).starts_with("The base class of the class hierarchy."));
    let name = rt.ty(BuiltinType::Type).value(rt);
    let name = get(rt, name, "__name__");
    assert_eq!(text_of(name), "type");
    runtime.verify_heap();
}

// ── class creation and MRO ───────────────────────────────────────────────────────────────

#[test]
fn diamond_mro_and_inconsistent_hierarchy() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let b = plain_class(rt, "B", &[a]);
    let c = plain_class(rt, "C", &[a]);
    let d = plain_class(rt, "D", &[b, c]);
    assert_eq!(mro_names(d), ["D", "B", "C", "A", "object"]);
    assert!(mro::is_subtype(class_type(d), class_type(a)));
    assert!(!mro::is_subtype(class_type(a), class_type(d)));

    let ns = namespace(rt, &[]);
    let result = make_class(rt, "X", &[a, b], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: Cannot create a consistent method resolution order (MRO) for bases A, B"
    );
    let ns = namespace(rt, &[]);
    let result = make_class(rt, "X", &[a, a], ns);
    assert_eq!(failure(rt, result), "TypeError: duplicate base class A");
    runtime.verify_heap();
}

#[test]
fn class_creation_errors() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let boolean = rt.ty(BuiltinType::Bool).value(rt);
    let ns = namespace(rt, &[]);
    let result = make_class(rt, "X", &[boolean], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: type 'bool' is not an acceptable base type"
    );

    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let str_type = rt.ty(BuiltinType::Str).value(rt);
    let ns = namespace(rt, &[]);
    let result = make_class(rt, "X", &[int_type, str_type], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: multiple bases have instance lay-out conflict"
    );

    let metatype = rt.ty(BuiltinType::Type);
    let one = int(1);
    let bases = tuple_of(rt, &[]);
    let ns = namespace(rt, &[]);
    let result = typeops::call_type(rt, metatype, &[one, bases, ns], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: type.__new__() argument 1 must be str, not int"
    );
    let result = typeops::call_type(rt, metatype, &[one, bases], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: type() takes 1 or 3 arguments"
    );
    let result = typeops::call_type(rt, metatype, &[one], Value::NONE);
    assert_eq!(result.expect("type(x)"), int_type);

    let qualname = int(5);
    let ns = namespace(rt, &[("__qualname__", qualname)]);
    let result = make_class(rt, "X", &[], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: type __qualname__ must be a str, not int"
    );

    let name = s(rt, "X");
    let ns = namespace(rt, &[]);
    let keyword = s(rt, "flag");
    let kwnames = tuple_of(rt, &[keyword]);
    let result = typeops::call_type(rt, metatype, &[name, bases, ns, int(1)], kwnames);
    assert_eq!(
        failure(rt, result),
        "TypeError: X.__init_subclass__() takes no keyword arguments"
    );
    runtime.verify_heap();
}

#[test]
fn slots_declarations_and_their_errors() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a_name = s(rt, "a");
    let b_name = s(rt, "b");
    let slots = tuple_of(rt, &[b_name, a_name]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let point = make_class(rt, "P", &[], ns).expect("slotted class");
    let layout = class_type(point).layout();
    assert_eq!(layout.fields, 2);
    assert!(!layout.has_dict());
    let member = get(rt, point, "a").expect("member descriptor");
    assert_eq!(
        text_of(repr::repr(rt, member)),
        "<member 'a' of 'P' objects>"
    );

    let p = instantiate(rt, point);
    let result = get(rt, p, "a");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'P' object has no attribute 'a'"
    );
    set(rt, p, "a", int(1)).expect("set member");
    assert_eq!(get(rt, p, "a").expect("member"), int(1));
    delete(rt, p, "a").expect("delete member");
    let result = delete(rt, p, "a");
    assert_eq!(failure(rt, result), "AttributeError: a");
    let result = set(rt, p, "c", int(1));
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'P' object has no attribute 'c' and no __dict__ for setting new attributes"
    );

    let dict_name = s(rt, "__dict__");
    let slots = tuple_of(rt, &[dict_name, dict_name]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let result = make_class(rt, "X", &[], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: __dict__ slot disallowed: we already got one"
    );

    let slots = tuple_of(rt, &[a_name]);
    let ns = namespace(rt, &[("__slots__", slots), ("a", int(1))]);
    let result = make_class(rt, "X", &[], ns);
    assert_eq!(
        failure(rt, result),
        "ValueError: 'a' in __slots__ conflicts with class variable"
    );

    let slots = tuple_of(rt, &[int(1)]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let result = make_class(rt, "X", &[], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: __slots__ items must be strings, not 'int'"
    );

    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let slots = tuple_of(rt, &[a_name]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let result = make_class(rt, "X", &[int_type], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: nonempty __slots__ not supported for subtype of 'int'"
    );

    let private = s(rt, "__x");
    let slots = tuple_of(rt, &[private, dict_name]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let mangled = make_class(rt, "_M", &[], ns).expect("mangled slots");
    get(rt, mangled, "_M__x").expect("mangled member");
    let m = instantiate(rt, mangled);
    set(rt, m, "free", int(3)).expect("a __dict__ slot allows new attributes");
    assert_eq!(get(rt, m, "free").expect("dict attribute"), int(3));

    let p_point = plain_class(rt, "Other", &[]);
    let slots = tuple_of(rt, &[a_name]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let q = make_class(rt, "Q", &[], ns).expect("second slotted class");
    let ns = namespace(rt, &[]);
    let result = make_class(rt, "R", &[point, q], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: multiple bases have instance lay-out conflict"
    );
    let ns = namespace(rt, &[]);
    make_class(rt, "S", &[p_point, point], ns).expect("a dict-only base combines with slots");
    runtime.verify_heap();
}

#[test]
fn metaclass_conflict_and_metaclass_attributes() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let type_value = rt.ty(BuiltinType::Type).value(rt);
    let meta_one = plain_class(rt, "M1", &[type_value]);
    let meta_two = plain_class(rt, "M2", &[type_value]);
    install(rt, meta_one, &META_TAG);
    set(rt, meta_one, "info", int(1)).expect("plain metaclass attribute");
    let ns = namespace(rt, &[("tag", int(5))]);
    let a = make_class_with(rt, meta_one, "A", &[], ns).expect("class with metaclass");
    assert_eq!(rt.type_of(a), class_type(meta_one));
    let ns = namespace(rt, &[]);
    let b = make_class_with(rt, meta_two, "B", &[], ns).expect("class with metaclass");
    let ns = namespace(rt, &[]);
    let result = make_class(rt, "C", &[a, b], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: metaclass conflict: the metaclass of a derived class must be a (non-strict) \
         subclass of the metaclasses of all its bases"
    );
    let ns = namespace(rt, &[]);
    let derived = make_class(rt, "D", &[a], ns).expect("metaclass from the base");
    assert_eq!(rt.type_of(derived), class_type(meta_one));

    assert_eq!(text_of(get(rt, a, "tag")), "meta");
    let result = set(rt, a, "tag", int(6));
    assert_eq!(
        failure(rt, result),
        "AttributeError: attribute 'tag' of 'M1' objects is not writable"
    );
    let instance = instantiate(rt, a);
    assert_eq!(get(rt, instance, "tag").expect("class attribute"), int(5));
    assert_eq!(get(rt, a, "info").expect("metaclass attribute"), int(1));
    let result = get(rt, instance, "info");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'A' object has no attribute 'info'"
    );

    install(rt, meta_one, &INSTANCE_CHECK);
    assert!(typeops::isinstance(rt, int(1), a).expect("custom check"));
    let classes = tuple_of(rt, &[b, a]);
    assert!(typeops::isinstance(rt, instance, classes).expect("tuple check"));
    let result = typeops::isinstance(rt, int(1), int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: isinstance() arg 2 must be a type, a tuple of types, or a union"
    );
    let result = typeops::issubclass(rt, int(1), a);
    assert_eq!(
        failure(rt, result),
        "TypeError: issubclass() arg 1 must be a class"
    );
    runtime.verify_heap();
}

#[test]
fn abstract_classes_cannot_be_instantiated() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let g = s(rt, "g");
    let f = s(rt, "f");
    let names = tuple_of(rt, &[g, f]);
    let frozen = rt.ty(BuiltinType::FrozenSet);
    let methods = typeops::call_type(rt, frozen, &[names], Value::NONE).expect("frozenset");
    set(rt, a, "__abstractmethods__", methods).expect("abstract methods");
    assert!(class_type(a).has_flags(TypeFlags::ABSTRACT));
    let result = call(rt, a, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: Can't instantiate abstract class A without an implementation for abstract methods 'f', 'g'"
    );
    let empty = tuple_of(rt, &[]);
    set(rt, a, "__abstractmethods__", empty).expect("no abstract methods");
    instantiate(rt, a);
    let result = call(rt, a, &[int(1)], Value::NONE);
    assert_eq!(failure(rt, result), "TypeError: A() takes no arguments");
    runtime.verify_heap();
}

// ── attribute precedence and descriptors ─────────────────────────────────────────────────

#[test]
fn data_descriptors_beat_the_instance_dict_and_non_data_ones_lose() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let prop = answer_property(rt);
    let ns = namespace(rt, &[("p", prop), ("plain", int(7))]);
    let a = make_class(rt, "A", &[], ns).expect("class");
    install(rt, a, &ECHO);
    let instance = instantiate(rt, a);
    let own = attrs::instance_dict(rt, instance)
        .expect("dict")
        .expect("instances have a dict");
    for name in ["p", "plain", "echo"] {
        let key = s(rt, name);
        dict::setitem(rt, own, key, int(1)).expect("instance entry");
    }
    assert_eq!(get(rt, instance, "p").expect("property"), int(42));
    assert_eq!(get(rt, instance, "plain").expect("instance value"), int(1));
    assert_eq!(get(rt, instance, "echo").expect("instance value"), int(1));
    assert_eq!(get(rt, a, "plain").expect("class value"), int(7));
    assert_eq!(text_of(get(rt, prop, "__name__")), "p");
    let result = set(rt, instance, "p", int(2));
    assert_eq!(
        failure(rt, result),
        "AttributeError: property 'p' of 'A' object has no setter"
    );
    let result = delete(rt, instance, "p");
    assert_eq!(
        failure(rt, result),
        "AttributeError: property 'p' of 'A' object has no deleter"
    );
    let result = delete(rt, instance, "missing");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'A' object has no attribute 'missing'"
    );
    runtime.verify_heap();
}

#[test]
fn descriptor_added_to_a_base_after_instances_exist() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let base = plain_class(rt, "Base", &[]);
    let derived = plain_class(rt, "Derived", &[base]);
    let instance = instantiate(rt, derived);
    set(rt, instance, "x", int(1)).expect("instance attribute");
    let version = class_type(derived).version.get();
    let prop = answer_property(rt);
    set(rt, base, "x", prop).expect("descriptor on the base");
    assert_ne!(
        class_type(derived).version.get(),
        version,
        "subclass version invalidated"
    );
    assert_eq!(get(rt, instance, "x").expect("descriptor wins"), int(42));
    delete(rt, base, "x").expect("remove descriptor");
    assert_eq!(
        get(rt, instance, "x").expect("instance value again"),
        int(1)
    );
    runtime.verify_heap();
}

#[test]
fn a_descriptor_type_gaining_set_becomes_a_data_descriptor() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let descriptor_class = plain_class(rt, "D", &[]);
    install(rt, descriptor_class, &DESCR_GET);
    let descriptor = instantiate(rt, descriptor_class);
    let ns = namespace(rt, &[("d", descriptor)]);
    let owner = make_class(rt, "C", &[], ns).expect("owner class");
    let instance = instantiate(rt, owner);
    let own = attrs::instance_dict(rt, instance)
        .expect("dict")
        .expect("a dict");
    let key = s(rt, "d");
    dict::setitem(rt, own, key, int(5)).expect("shadowing entry");
    assert_eq!(
        get(rt, instance, "d").expect("non-data descriptor loses"),
        int(5)
    );
    assert_eq!(text_of(get(rt, owner, "d")), "from __get__");
    assert!(!class_type(descriptor_class).has_flags(TypeFlags::DATA_DESCRIPTOR));
    install(rt, descriptor_class, &DESCR_SET);
    assert!(class_type(descriptor_class).has_flags(TypeFlags::DATA_DESCRIPTOR));
    assert_eq!(text_of(get(rt, instance, "d")), "from __get__");
    set(rt, instance, "d", int(6)).expect("__set__ handles the store");
    assert_eq!(dict::lookup(rt, own, key).expect("lookup"), Some(int(5)));
    runtime.verify_heap();
}

#[test]
fn overridden_attribute_hooks() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let fallback = plain_class(rt, "F", &[]);
    install(rt, fallback, &GETATTR);
    let f = instantiate(rt, fallback);
    set(rt, f, "present", int(1)).expect("set");
    assert_eq!(get(rt, f, "present").expect("found normally"), int(1));
    assert_eq!(get(rt, f, "absent").expect("__getattr__"), int(99));
    assert!(class_type(fallback).has_flags(TypeFlags::HAS_GETATTR));

    let echoing = plain_class(rt, "G", &[]);
    install(rt, echoing, &GETATTRIBUTE);
    assert!(class_type(echoing).has_flags(TypeFlags::CUSTOM_GETATTRIBUTE));
    let g = instantiate(rt, echoing);
    assert_eq!(text_of(get(rt, g, "anything")), "anything");

    let recording = plain_class(rt, "S", &[]);
    install(rt, recording, &SETATTR);
    assert!(class_type(recording).has_flags(TypeFlags::CUSTOM_SETATTR));
    let r = instantiate(rt, recording);
    set(rt, r, "x", int(3)).expect("custom __setattr__");
    assert_eq!(get(rt, r, "last").expect("recorded"), int(3));
    let result = get(rt, r, "x");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'S' object has no attribute 'x'"
    );
    delete(rt, recording, "__setattr__").expect("restore default");
    assert!(!class_type(recording).has_flags(TypeFlags::CUSTOM_SETATTR));
    set(rt, r, "x", int(4)).expect("default __setattr__");
    assert_eq!(get(rt, r, "x").expect("stored"), int(4));
    runtime.verify_heap();
}

#[test]
fn super_finds_the_next_class_in_the_mro() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    install(rt, a, &WHO_A);
    let b = plain_class(rt, "B", &[a]);
    install(rt, b, &WHO_B);
    let instance = instantiate(rt, b);
    let super_type = rt.ty(BuiltinType::Super);
    let bound = typeops::call_type(rt, super_type, &[b, instance], Value::NONE).expect("super");
    let method = get(rt, bound, "who").expect("A.who");
    assert_eq!(text_of(call(rt, method, &[], Value::NONE)), "A");
    assert_eq!(
        text_of(repr::repr(rt, bound)),
        "<super: <class 'B'>, <B object>>"
    );
    let class_super = get(rt, bound, "__class__").expect("__class__ of the super object");
    assert_eq!(class_super, super_type.value(rt));

    let unbound = typeops::call_type(rt, super_type, &[b], Value::NONE).expect("unbound super");
    assert_eq!(
        text_of(repr::repr(rt, unbound)),
        "<super: <class 'B'>, NULL>"
    );
    let result = get(rt, unbound, "who");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'super' object has no attribute 'who'"
    );

    let other = plain_class(rt, "Other", &[]);
    let stranger = instantiate(rt, other);
    let result = typeops::call_type(rt, super_type, &[b, stranger], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: super(type, obj): obj (instance of Other) is not an instance or subtype of type (B)."
    );
    let result = typeops::call_type(rt, super_type, &[], Value::NONE);
    assert_eq!(failure(rt, result), "RuntimeError: super(): no arguments");
    runtime.verify_heap();
}

// ── mutation: versions, slots, bases, __class__ ──────────────────────────────────────────

#[test]
fn class_changes_reach_subclass_slots_and_versions() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let base = plain_class(rt, "Base", &[]);
    let derived = plain_class(rt, "Derived", &[base]);
    let leaf = plain_class(rt, "Leaf", &[derived]);
    let instance = instantiate(rt, leaf);
    let versions = (
        class_type(base).version.get(),
        class_type(leaf).version.get(),
    );
    assert!(class_type(leaf).slot(Slot::Len).is_none());
    install(rt, base, &LEN);
    assert!(class_type(leaf).slot(Slot::Len).is_some());
    assert_eq!(container::len(rt, instance).expect("inherited __len__"), 3);
    assert_ne!(class_type(base).version.get(), versions.0);
    assert_ne!(class_type(leaf).version.get(), versions.1);
    delete(rt, base, "__len__").expect("remove __len__");
    assert!(class_type(leaf).slot(Slot::Len).is_none());
    let result = container::len(rt, instance);
    assert_eq!(
        failure(rt, result),
        "TypeError: object of type 'Leaf' has no len()"
    );

    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let result = set(rt, int_type, "x", int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot set 'x' attribute of immutable type 'int'"
    );
    let result = delete(rt, base, "missing");
    assert_eq!(
        failure(rt, result),
        "AttributeError: type object 'Base' has no attribute 'missing'"
    );
    runtime.verify_heap();
}

#[test]
fn bases_assignment_recomputes_the_hierarchy() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    install(rt, a, &WHO_A);
    let b = plain_class(rt, "B", &[]);
    install(rt, b, &WHO_B);
    let c = plain_class(rt, "C", &[a]);
    let d = plain_class(rt, "D", &[c]);
    let instance = instantiate(rt, d);
    let method = get(rt, instance, "who").expect("A.who");
    assert_eq!(text_of(call(rt, method, &[], Value::NONE)), "A");
    let new_bases = tuple_of(rt, &[b]);
    set(rt, c, "__bases__", new_bases).expect("replace bases");
    assert_eq!(mro_names(d), ["D", "C", "B", "object"]);
    let method = get(rt, instance, "who").expect("B.who");
    assert_eq!(text_of(call(rt, method, &[], Value::NONE)), "B");
    let subclasses = get(rt, a, "__subclasses__").expect("method");
    let subclasses = call(rt, subclasses, &[], Value::NONE).expect("list");
    assert_eq!(container::len(rt, subclasses).expect("len"), 0);

    let cycle = tuple_of(rt, &[d]);
    let result = set(rt, c, "__bases__", cycle);
    assert_eq!(
        failure(rt, result),
        "TypeError: a __bases__ item causes an inheritance cycle"
    );
    let empty = tuple_of(rt, &[]);
    let result = set(rt, c, "__bases__", empty);
    assert_eq!(
        failure(rt, result),
        "TypeError: can only assign non-empty tuple to C.__bases__, not ()"
    );
    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let incompatible = tuple_of(rt, &[int_type]);
    let result = set(rt, a, "__bases__", incompatible);
    assert_eq!(
        failure(rt, result),
        "TypeError: __bases__ assignment: 'int' object layout differs from 'object'"
    );
    assert_eq!(mro_names(d), ["D", "C", "B", "object"]);
    runtime.verify_heap();
}

#[test]
fn class_assignment_requires_compatible_layouts() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let b = plain_class(rt, "B", &[]);
    install(rt, b, &WHO_B);
    let instance = instantiate(rt, a);
    set(rt, instance, "kept", int(1)).expect("set");
    set(rt, instance, "__class__", b).expect("compatible classes");
    assert_eq!(rt.type_of(instance), class_type(b));
    assert_eq!(get(rt, instance, "kept").expect("dict survives"), int(1));
    let method = get(rt, instance, "who").expect("B.who");
    assert_eq!(text_of(call(rt, method, &[], Value::NONE)), "B");

    let x = s(rt, "x");
    let slots = tuple_of(rt, &[x]);
    let ns = namespace(rt, &[("__slots__", slots)]);
    let slotted = make_class(rt, "S", &[], ns).expect("slotted");
    let result = set(rt, instance, "__class__", slotted);
    assert_eq!(
        failure(rt, result),
        "TypeError: __class__ assignment: 'S' object layout differs from 'B'"
    );
    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let result = set(rt, instance, "__class__", int_type);
    assert_eq!(
        failure(rt, result),
        "TypeError: __class__ assignment only supported for mutable types or ModuleType subclasses"
    );
    let result = set(rt, instance, "__class__", int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: __class__ must be set to a class, not 'int' object"
    );
    runtime.verify_heap();
}

// ── native calling convention ────────────────────────────────────────────────────────────

#[test]
fn native_arity_and_receiver_errors() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    for def in [&ECHO, &ADD, &PAIR, &NO_ARGS] {
        install(rt, a, def);
    }
    let instance = instantiate(rt, a);
    let bound = get(rt, instance, "echo").expect("bound method");
    assert_eq!(
        rt.type_name(bound).to_string(),
        "builtin_function_or_method"
    );
    let result = call(rt, bound, &[int(1), int(2)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.echo() takes exactly one argument (2 given)"
    );
    let keyword = s(rt, "x");
    let kwnames = tuple_of(rt, &[keyword]);
    let result = call(rt, bound, &[int(1)], kwnames);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.echo() takes no keyword arguments"
    );
    let nothing = get(rt, instance, "nothing").expect("bound method");
    let result = call(rt, nothing, &[int(1)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.nothing() takes no arguments (1 given)"
    );
    let pair = get(rt, instance, "pair").expect("bound method");
    let result = call(rt, pair, &[int(1), int(2), int(3)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: pair expected at most 2 arguments, got 3"
    );
    let result = call(rt, pair, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: pair expected at least 1 argument, got 0"
    );
    assert_eq!(
        call(rt, pair, &[int(1)], Value::NONE).expect("in range"),
        int(1)
    );

    let wrapper = get(rt, instance, "__add__").expect("method-wrapper");
    assert_eq!(rt.type_name(wrapper).to_string(), "method-wrapper");
    let result = call(rt, wrapper, &[], Value::NONE);
    assert_eq!(failure(rt, result), "TypeError: expected 1 argument, got 0");

    let unbound = get(rt, a, "echo").expect("method descriptor");
    assert_eq!(
        text_of(repr::repr(rt, unbound)),
        "<method 'echo' of 'A' objects>"
    );
    let result = call(rt, unbound, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: unbound method A.echo() needs an argument"
    );
    let result = call(rt, unbound, &[int(1), int(2)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: descriptor 'echo' for 'A' objects doesn't apply to a 'int' object"
    );
    assert_eq!(
        call(rt, unbound, &[instance, int(2)], Value::NONE).expect("unbound call"),
        int(2)
    );
    let slot_wrapper = get(rt, a, "__add__").expect("wrapper descriptor");
    assert_eq!(
        text_of(repr::repr(rt, slot_wrapper)),
        "<slot wrapper '__add__' of 'A' objects>"
    );
    let result = call(rt, slot_wrapper, &[int(1), int(2)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: descriptor '__add__' requires a 'A' object but received a 'int'"
    );
    runtime.verify_heap();
}

#[test]
fn new_checks_the_class_it_is_given() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let object = rt.ty(BuiltinType::Object).value(rt);
    let new = get(rt, object, "__new__").expect("object.__new__");
    let int_type = rt.ty(BuiltinType::Int).value(rt);
    let result = call(rt, new, &[int_type], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: object.__new__(int) is not safe, use int.__new__()"
    );
    let result = call(rt, new, &[int(1)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: object.__new__(X): X is not a type object (int)"
    );
    let result = call(rt, new, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: object.__new__(): not enough arguments"
    );
    let builtin_function = rt.ty(BuiltinType::BuiltinFunction).value(rt);
    let result = call(rt, new, &[builtin_function], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'builtin_function_or_method' instances"
    );
    let result = call(rt, builtin_function, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'builtin_function_or_method' instances"
    );
    let a = plain_class(rt, "A", &[]);
    let instance = call(rt, new, &[a], Value::NONE).expect("object.__new__(A)");
    assert_eq!(rt.type_of(instance), class_type(a));
    runtime.verify_heap();
}

#[test]
fn constant_types_and_their_methods() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let none_type = rt.ty(BuiltinType::NoneType);
    assert_eq!(
        typeops::call_type(rt, none_type, &[], Value::NONE).expect("NoneType()"),
        Value::NONE
    );
    let result = typeops::call_type(rt, none_type, &[int(1)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: NoneType takes no arguments"
    );
    let ellipsis = rt.ty(BuiltinType::Ellipsis);
    assert_eq!(
        typeops::call_type(rt, ellipsis, &[], Value::NONE).expect("ellipsis()"),
        Value::ELLIPSIS
    );
    let result = truthy(rt, Value::NOT_IMPLEMENTED);
    assert_eq!(
        failure(rt, result),
        "TypeError: NotImplemented should not be used in a boolean context"
    );
    assert!(!truthy(rt, Value::NONE).expect("bool(None)"));
    assert_eq!(text_of(repr::repr(rt, Value::ELLIPSIS)), "Ellipsis");
    let result = get(rt, Value::NONE, "x");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'NoneType' object has no attribute 'x'"
    );
    let result = delete(rt, int(1), "x");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'int' object has no attribute 'x' and no __dict__ for setting new attributes"
    );
    runtime.verify_heap();
}

#[test]
fn instance_dict_replacement_and_object_defaults() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let instance = instantiate(rt, a);
    let replacement = namespace(rt, &[("x", int(5))]);
    set(rt, instance, "__dict__", replacement).expect("replace __dict__");
    assert_eq!(get(rt, instance, "x").expect("from the new dict"), int(5));
    let result = set(rt, instance, "__dict__", int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: __dict__ must be set to a dictionary, not a 'int'"
    );
    let shown = text_of(repr::repr(rt, instance));
    assert!(shown.starts_with("<A object at 0x"), "{shown}");
    let class_shown = text_of(repr::repr(rt, a));
    assert_eq!(class_shown, "<class 'A'>");
    let module = s(rt, "pkg");
    set(rt, a, "__module__", module).expect("set __module__");
    assert_eq!(text_of(repr::repr(rt, a)), "<class 'pkg.A'>");
    let format = get(rt, instance, "__format__").expect("object.__format__");
    let spec = s(rt, "x");
    let result = call(rt, format, &[spec], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: unsupported format string passed to A.__format__"
    );
    runtime.verify_heap();
}

// ── type names in messages ───────────────────────────────────────────────────────────────

/// A static type `name` of `module`, as another crate would add it.
fn static_type(rt: &mut Rt, module: &'static str, name: &'static str) -> Gc<Type> {
    let spec = typeops::StaticTypeSpec {
        name,
        module,
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::BASE_TYPE,
        methods: &[],
    };
    typeops::new_static_type(rt, &spec, &[]).expect("static type")
}

#[test]
fn static_types_outside_builtins_show_their_module_in_messages() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let deque = static_type(rt, "collections", "deque");
    let class = deque.value(rt);
    assert_eq!(deque.display_name().to_string(), "collections.deque");
    assert_eq!(text_of(get(rt, class, "__name__")), "deque");
    assert_eq!(text_of(get(rt, class, "__qualname__")), "deque");
    assert_eq!(text_of(get(rt, class, "__module__")), "collections");
    assert_eq!(
        text_of(repr::repr(rt, class)),
        "<class 'collections.deque'>"
    );

    let value = instance::new(rt, deque).expect("instance");
    assert_eq!(rt.type_name(value).to_string(), "collections.deque");
    let result = container::len(rt, value);
    assert_eq!(
        failure(rt, result),
        "TypeError: object of type 'collections.deque' has no len()"
    );
    let result = binary_op(rt, BinOp::Add, value, int(1));
    assert_eq!(
        failure(rt, result),
        "TypeError: unsupported operand type(s) for +: 'collections.deque' and 'int'"
    );
    let result = get(rt, value, "x");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'collections.deque' object has no attribute 'x'"
    );

    let heap = plain_class(rt, "X", &[class]);
    let heap_value = instance::new(rt, class_type(heap)).expect("subclass instance");
    assert_eq!(rt.type_name(heap_value).to_string(), "X");
    let module = s(rt, "collections");
    set(rt, heap, "__module__", module).expect("set __module__");
    assert_eq!(rt.type_name(heap_value).to_string(), "X");

    let builtin_static = static_type(rt, "builtins", "enumerate");
    assert_eq!(builtin_static.display_name().to_string(), "enumerate");
    let builtin_class = builtin_static.value(rt);
    assert_eq!(text_of(get(rt, builtin_class, "__name__")), "enumerate");
    assert_eq!(
        text_of(repr::repr(rt, builtin_class)),
        "<class 'enumerate'>"
    );
    runtime.verify_heap();
}

// ── pattern-matching collection flags ────────────────────────────────────────────────────

/// `"S"`, `"M"` or `"-"` for the collection flag of a class.
fn collection(class: Value) -> &'static str {
    let flags = class_type(class).flags();
    match (
        flags.contains(TypeFlags::SEQUENCE),
        flags.contains(TypeFlags::MAPPING),
    ) {
        (true, false) => "S",
        (false, true) => "M",
        (false, false) => "-",
        (true, true) => "SM",
    }
}

/// `Sequence.register(class)` / `Mapping.register(class)` at the flag level.
fn register(rt: &mut Rt, class: Value, flag: TypeFlags) {
    typeops::set_collection_flag(rt, class_type(class), flag).expect("set collection flag");
}

#[test]
fn collection_flags_come_from_the_first_flagged_class_in_the_mro() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let seq = plain_class(rt, "S1", &[]);
    let map = plain_class(rt, "M1", &[]);
    register(rt, seq, TypeFlags::SEQUENCE);
    register(rt, map, TypeFlags::MAPPING);
    let seq_first = plain_class(rt, "X", &[seq, map]);
    let map_first = plain_class(rt, "Y", &[map, seq]);
    assert_eq!((collection(seq_first), collection(map_first)), ("S", "M"));
    let dict_type = rt.ty(BuiltinType::Dict).value(rt);
    let mixed = plain_class(rt, "Z", &[seq, dict_type]);
    assert_eq!(collection(mixed), "S");
    let list_type = rt.ty(BuiltinType::List).value(rt);
    let derived = plain_class(rt, "L", &[list_type]);
    assert_eq!(collection(derived), "S");
    let plain = plain_class(rt, "P", &[]);
    assert_eq!(collection(plain), "-");
    runtime.verify_heap();
}

#[test]
fn registering_replaces_the_collection_flag_of_a_class_and_its_subclasses() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let b = plain_class(rt, "B", &[a]);
    register(rt, a, TypeFlags::SEQUENCE);
    assert_eq!((collection(a), collection(b)), ("S", "S"));
    register(rt, a, TypeFlags::MAPPING);
    assert_eq!((collection(a), collection(b)), ("M", "M"));
    let c = plain_class(rt, "C", &[a]);
    assert_eq!(collection(c), "M");

    let d = plain_class(rt, "D", &[]);
    let e = plain_class(rt, "E", &[d]);
    register(rt, e, TypeFlags::MAPPING);
    register(rt, d, TypeFlags::SEQUENCE);
    assert_eq!((collection(d), collection(e)), ("S", "S"));

    let list_type = rt.ty(BuiltinType::List).value(rt);
    let derived = plain_class(rt, "S2", &[list_type]);
    register(rt, derived, TypeFlags::MAPPING);
    register(rt, list_type, TypeFlags::MAPPING);
    assert_eq!((collection(derived), collection(list_type)), ("M", "S"));

    let result = typeops::set_collection_flag(
        rt,
        class_type(a),
        TypeFlags::SEQUENCE.union(TypeFlags::MAPPING),
    );
    assert_eq!(
        failure(rt, result),
        "SystemError: collection flag must be SEQUENCE or MAPPING"
    );
    assert_eq!(collection(a), "M");
    runtime.verify_heap();
}

// ── struct-sequence members ──────────────────────────────────────────────────────────────

#[test]
fn tuple_members_read_items_and_fields_and_are_read_only() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let tuple_type = rt.ty(BuiltinType::Tuple);
    let spec = typeops::StaticTypeSpec {
        name: "struct_time",
        module: "time",
        doc: None,
        layout: InstanceLayout {
            fields: 1,
            ..tuple_type.layout()
        },
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let owner = typeops::new_static_type(rt, &spec, &[tuple_type]).expect("struct sequence type");
    let ns = Gc::<Dict>::downcast(owner.dict.get()).expect("namespace");
    let doc = s(rt, "year, for example, 1993");
    for (name, index, doc) in [
        ("tm_year", 0, doc),
        ("tm_mon", 1, Value::NONE),
        ("tm_zone", 2, Value::NONE),
    ] {
        let key = s(rt, name);
        let member = descr::new_tuple_member(rt, owner, key, index, 2, doc).expect("tuple member");
        dict::setitem(rt, ns, key, member).expect("install member");
    }
    let items = tuple_of(rt, &[int(1993), int(7)]);
    let value =
        typeops::call_type(rt, owner, &[items], Value::NONE).expect("struct sequence instance");
    assert_eq!(get(rt, value, "tm_year").expect("item 0"), int(1993));
    assert_eq!(get(rt, value, "tm_mon").expect("item 1"), int(7));
    assert_eq!(get(rt, value, "tm_zone").expect("unset field"), Value::NONE);
    let zone = s(rt, "CET");
    rt.fields(value).expect("fields").set(rt, 0, zone);
    assert_eq!(text_of(get(rt, value, "tm_zone")), "CET");

    let class = owner.value(rt);
    let member = get(rt, class, "tm_year").expect("descriptor on the class");
    assert_eq!(rt.type_name(member).to_string(), "member_descriptor");
    assert_eq!(
        text_of(repr::repr(rt, member)),
        "<member 'tm_year' of 'time.struct_time' objects>"
    );
    assert_eq!(
        text_of(get(rt, member, "__doc__")),
        "year, for example, 1993"
    );
    assert_eq!(
        text_of(get(rt, member, "__qualname__")),
        "struct_time.tm_year"
    );
    let result = set(rt, value, "tm_year", int(1));
    assert_eq!(failure(rt, result), "AttributeError: readonly attribute");
    let result = delete(rt, value, "tm_zone");
    assert_eq!(failure(rt, result), "AttributeError: readonly attribute");
    let getter = get(rt, member, "__get__").expect("bound __get__");
    let result = call(rt, getter, &[int(1)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: descriptor 'tm_year' for 'time.struct_time' objects doesn't apply to a 'int' object"
    );
    assert!(descr::member_field(member).is_none());
    runtime.verify_heap();
}

// ── native members ───────────────────────────────────────────────────────────────────────

#[test]
fn native_members_read_none_while_unset_and_honour_their_access() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let spec = typeops::StaticTypeSpec {
        name: "partial",
        module: "functools",
        doc: None,
        layout: instance::layout(2),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let owner = typeops::new_static_type(rt, &spec, &[]).expect("native type");
    let ns = Gc::<Dict>::downcast(owner.dict.get()).expect("namespace");
    let func_name = s(rt, "func");
    let doc = s(rt, "function object to use in future partial calls");
    let func =
        descr::new_native_member(rt, owner, func_name, 0, descr::MemberAccess::ReadOnly, doc)
            .expect("read-only member");
    dict::setitem(rt, ns, func_name, func).expect("install");
    let obj_name = s(rt, "obj");
    let obj = descr::new_native_member(
        rt,
        owner,
        obj_name,
        1,
        descr::MemberAccess::ReadWrite,
        Value::NONE,
    )
    .expect("read-write member");
    dict::setitem(rt, ns, obj_name, obj).expect("install");

    let value = instance::new(rt, owner).expect("instance");
    assert_eq!(
        get(rt, value, "func").expect("unset reads None"),
        Value::NONE
    );
    rt.fields(value).expect("fields").set(rt, 0, int(3));
    assert_eq!(get(rt, value, "func").expect("field"), int(3));
    let result = set(rt, value, "func", int(4));
    assert_eq!(failure(rt, result), "AttributeError: readonly attribute");
    let result = delete(rt, value, "func");
    assert_eq!(failure(rt, result), "AttributeError: readonly attribute");

    set(rt, value, "obj", int(5)).expect("read-write member");
    assert_eq!(get(rt, value, "obj").expect("assigned"), int(5));
    delete(rt, value, "obj").expect("delete clears");
    assert_eq!(
        get(rt, value, "obj").expect("cleared reads None"),
        Value::NONE
    );
    delete(rt, value, "obj").expect("deleting an unset field is allowed");

    assert_eq!(
        text_of(repr::repr(rt, func)),
        "<member 'func' of 'functools.partial' objects>"
    );
    assert_eq!(
        text_of(get(rt, func, "__doc__")),
        "function object to use in future partial calls"
    );
    assert!(descr::member_field(func).is_none());
    runtime.verify_heap();
}

// ── __module__ of static types ───────────────────────────────────────────────────────────

fn defining_module(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "__main__")
}

static ALIAS_METHODS: &[MethodDef] = &[MethodDef::getter("__module__", defining_module)];

#[test]
fn static_type_module_comes_from_its_qualified_name() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let spec = typeops::StaticTypeSpec {
        name: "TypeAliasType",
        module: "typing",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::NONE,
        methods: ALIAS_METHODS,
    };
    let alias_type = typeops::new_static_type(rt, &spec, &[]).expect("static type");
    let class = alias_type.value(rt);
    assert_eq!(text_of(get(rt, class, "__module__")), "typing");
    assert_eq!(
        text_of(repr::repr(rt, class)),
        "<class 'typing.TypeAliasType'>"
    );
    let alias = instance::new(rt, alias_type).expect("instance");
    assert_eq!(text_of(get(rt, alias, "__module__")), "__main__");
    let ns = Gc::<Dict>::downcast(alias_type.dict.get()).expect("namespace");
    let key = s(rt, "__module__");
    let entry = dict::lookup(rt, ns, key)
        .expect("lookup")
        .expect("own entry kept");
    assert_eq!(rt.type_name(entry).to_string(), "getset_descriptor");

    let spec = typeops::StaticTypeSpec {
        name: "count",
        module: "itertools",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let count = typeops::new_static_type(rt, &spec, &[]).expect("static type");
    let class = count.value(rt);
    assert_eq!(text_of(get(rt, class, "__module__")), "itertools");
    let ns = Gc::<Dict>::downcast(count.dict.get()).expect("namespace");
    let entry = dict::lookup(rt, ns, key)
        .expect("lookup")
        .expect("module entry");
    assert_eq!(text(entry), "itertools");
    let value = instance::new(rt, count).expect("instance");
    assert_eq!(text_of(get(rt, value, "__module__")), "itertools");
    let int_type = rt.ty(BuiltinType::Int).value(rt);
    assert_eq!(text_of(get(rt, int_type, "__module__")), "builtins");
    runtime.verify_heap();
}

// ── sys._clear_type_descriptors ──────────────────────────────────────────────────────────

#[test]
fn clearing_type_descriptors_keeps_the_layout() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let a = plain_class(rt, "A", &[]);
    let b = plain_class(rt, "B", &[a]);
    let instance = instantiate(rt, a);
    set(rt, instance, "x", int(1)).expect("set");
    let layout = class_type(a).layout();
    let versions = (class_type(a).version.get(), class_type(b).version.get());
    typeops::clear_type_descriptors(rt, class_type(a)).expect("clear");
    let ns = Gc::<Dict>::downcast(class_type(a).dict.get()).expect("namespace");
    for name in ["__dict__", "__weakref__"] {
        let key = s(rt, name);
        assert_eq!(
            dict::lookup(rt, ns, key).expect("lookup"),
            None,
            "{name} removed"
        );
    }
    assert_eq!(class_type(a).layout(), layout);
    assert_ne!(class_type(a).version.get(), versions.0);
    assert_ne!(class_type(b).version.get(), versions.1);
    assert_eq!(
        get(rt, instance, "x").expect("attributes still work"),
        int(1)
    );
    let result = get(rt, instance, "__dict__");
    assert_eq!(
        failure(rt, result),
        "AttributeError: 'A' object has no attribute '__dict__'"
    );
    let fresh = instantiate(rt, a);
    set(rt, fresh, "y", int(2)).expect("new instances still take attributes");
    assert_eq!(get(rt, fresh, "y").expect("y"), int(2));

    let version = class_type(a).version.get();
    typeops::clear_type_descriptors(rt, class_type(a)).expect("nothing left to remove");
    assert_ne!(
        class_type(a).version.get(),
        version,
        "invalidated even without removals"
    );

    let parent = plain_class(rt, "P", &[]);
    let child = plain_class(rt, "C", &[parent]);
    typeops::clear_type_descriptors(rt, class_type(child)).expect("clear");
    let value = instantiate(rt, child);
    let own = get(rt, value, "__dict__").expect("the base class's descriptor still applies");
    assert_eq!(rt.type_name(own).to_string(), "dict");

    let int_type = rt.ty(BuiltinType::Int);
    let result = typeops::clear_type_descriptors(rt, int_type);
    assert_eq!(failure(rt, result), "TypeError: argument is immutable");
    runtime.verify_heap();
}

// ── native payload identity ──────────────────────────────────────────────────────────────

/// The payload of the shared native base and of the types that inherit its `__new__`.
struct SharedPayload;
/// The payload of `First`.
struct FirstPayload;
/// The payload of `Second`, laid out like `FirstPayload`.
struct SecondPayload;

// SAFETY: the payloads hold no GC edges and own nothing to destroy.
unsafe impl native::NativeObject for SharedPayload {}
// SAFETY: as above.
unsafe impl native::NativeObject for FirstPayload {}
// SAFETY: as above.
unsafe impl native::NativeObject for SecondPayload {}

fn shared_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    native::alloc(rt, class_type(cls), SharedPayload)
}
fn first_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    native::alloc(rt, class_type(cls), FirstPayload)
}
fn second_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    native::alloc(rt, class_type(cls), SecondPayload)
}

static SHARED_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(shared_new))];
static FIRST_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(first_new))];
static SECOND_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(second_new))];

/// A subclassable static native type `_test.name` with no fields.
fn native_type(
    rt: &mut Rt,
    name: &'static str,
    methods: &'static [MethodDef],
    bases: &[Gc<Type>],
) -> Value {
    let spec = typeops::StaticTypeSpec {
        name,
        module: "_test",
        doc: None,
        layout: native::layout(0),
        flags: TypeFlags::BASE_TYPE,
        methods,
    };
    typeops::new_static_type(rt, &spec, bases)
        .expect("native type")
        .value(rt)
}

#[test]
fn native_payload_types_are_distinct_solid_bases() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let base = native_type(rt, "Base", SHARED_METHODS, &[]);
    let first = native_type(rt, "First", FIRST_METHODS, &[class_type(base)]);
    let second = native_type(rt, "Second", SECOND_METHODS, &[class_type(base)]);
    let sibling = native_type(rt, "Sibling", &[], &[class_type(base)]);

    let value = instantiate(rt, first);
    assert!(native::get::<FirstPayload>(&value).is_some());

    let ns = namespace(rt, &[]);
    let result = make_class(rt, "X", &[first, second], ns);
    assert_eq!(
        failure(rt, result),
        "TypeError: multiple bases have instance lay-out conflict"
    );
    let ns = namespace(rt, &[]);
    make_class(rt, "Y", &[first, sibling], ns).expect("a payload shared with the base combines");

    let a1 = plain_class(rt, "A1", &[first]);
    let b1 = plain_class(rt, "B1", &[second]);
    let instance = instantiate(rt, a1);
    assert!(native::get::<FirstPayload>(&instance).is_some());
    let result = set(rt, instance, "__class__", b1);
    assert_eq!(
        failure(rt, result),
        "TypeError: __class__ assignment: 'B1' object layout differs from 'A1'"
    );
    assert_eq!(rt.type_of(instance), class_type(a1));

    let c = plain_class(rt, "C", &[a1]);
    let new_bases = tuple_of(rt, &[b1]);
    let result = set(rt, c, "__bases__", new_bases);
    assert_eq!(
        failure(rt, result),
        "TypeError: __bases__ assignment: 'B1' object layout differs from 'A1'"
    );

    let shared_new = get(rt, base, "__new__").expect("Base.__new__");
    let result = call(rt, shared_new, &[a1], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: _test.Base.__new__(A1) is not safe, use A1.__new__()"
    );
    let s1 = plain_class(rt, "S1", &[sibling]);
    let shared = call(rt, shared_new, &[s1], Value::NONE).expect("same payload");
    assert!(native::get::<SharedPayload>(&shared).is_some());
    let plain = instantiate(rt, s1);
    assert!(native::get::<SharedPayload>(&plain).is_some());
    runtime.verify_heap();
}

// ── names in native argument errors ──────────────────────────────────────────────────────

const fn static_echo(_rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}

static STATIC_ECHO: MethodDef = MethodDef::static_method("make", NativeFn::OneArg(static_echo));
static CLASS_ECHO: MethodDef = MethodDef::class_method("build", NativeFn::OneArg(static_echo));

#[test]
fn native_argument_errors_name_the_callee_like_cpython() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let free = descr::new_native_function(rt, &ECHO, Value::NONE).expect("free function");
    let result = call(rt, free, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: echo() takes exactly one argument (0 given)"
    );

    let a = plain_class(rt, "A", &[]);
    for def in [&ECHO, &STATIC_ECHO, &CLASS_ECHO] {
        install(rt, a, def);
    }
    let instance = instantiate(rt, a);
    let bound = get(rt, instance, "echo").expect("bound");
    let result = call(rt, bound, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.echo() takes exactly one argument (0 given)"
    );
    let make = get(rt, a, "make").expect("static method");
    let keyword = s(rt, "x");
    let kwnames = tuple_of(rt, &[keyword]);
    let result = call(rt, make, &[int(1)], kwnames);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.make() takes no keyword arguments"
    );
    let build = get(rt, a, "build").expect("class method");
    let result = call(rt, build, &[int(1), int(2)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: A.build() takes exactly one argument (2 given)"
    );

    let list_type = rt.ty(BuiltinType::List).value(rt);
    let items = list::from_slice(rt, &[]).expect("list");
    let clear = get(rt, items, "clear").expect("list.clear");
    let result = call(rt, clear, &[int(1)], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: list.clear() takes no arguments (1 given)"
    );
    let append = get(rt, list_type, "append").expect("list.append");
    let result = call(rt, append, &[items], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: list.append() takes exactly one argument (0 given)"
    );
    runtime.verify_heap();
}

// ── DISALLOW_INSTANTIATION ───────────────────────────────────────────────────────────────

fn plain_new(rt: &mut Rt, cls: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    instance::new(rt, class_type(cls))
}

static PLAIN_NEW_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(plain_new))];

#[test]
fn disallowed_instantiation_covers_the_type_and_subclasses_without_new() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let spec = typeops::StaticTypeSpec {
        name: "frozen",
        module: "_test",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::BASE_TYPE.union(TypeFlags::DISALLOW_INSTANTIATION),
        methods: PLAIN_NEW_METHODS,
    };
    let frozen = typeops::new_static_type(rt, &spec, &[]).expect("static type");
    let class = frozen.value(rt);
    let result = call(rt, class, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create '_test.frozen' instances"
    );
    let new = get(rt, class, "__new__").expect("__new__");
    let result = call(rt, new, &[class], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create '_test.frozen' instances"
    );

    let derived = plain_class(rt, "Derived", &[class]);
    assert!(
        !class_type(derived).has_flags(TypeFlags::DISALLOW_INSTANTIATION),
        "not inherited"
    );
    let result = call(rt, derived, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'Derived' instances"
    );

    let open = plain_class(rt, "Open", &[class]);
    let open_new =
        descr::from_method_def(rt, class_type(open), &PLAIN_NEW_METHODS[0]).expect("own __new__");
    set(rt, open, "__new__", open_new).expect("define __new__");
    let value = instantiate(rt, open);
    assert_eq!(rt.type_of(value), class_type(open));
    runtime.verify_heap();
}

#[test]
fn disallowed_instantiation_survives_base_mutation_and_explicit_new() {
    let mut runtime = Runtime::new();
    let rt = &mut *runtime;
    let base = plain_class(rt, "Base", &[]);
    install(rt, base, &PLAIN_NEW_METHODS[0]);
    let spec = typeops::StaticTypeSpec {
        name: "version_info",
        module: "sys",
        doc: None,
        layout: class_type(base).layout(),
        flags: TypeFlags::DISALLOW_INSTANTIATION,
        methods: &[],
    };
    let flagged = typeops::new_static_type(rt, &spec, &[class_type(base)]).expect("static type");
    let class = flagged.value(rt);
    let flags = get(rt, class, "__flags__").expect("__flags__").as_int();
    assert_ne!(
        flags & (1 << 7),
        0,
        "CPython's Py_TPFLAGS_DISALLOW_INSTANTIATION bit"
    );

    set(rt, base, "marker", int(1)).expect("mutate the base");
    let replacement =
        descr::from_method_def(rt, class_type(base), &PLAIN_NEW_METHODS[0]).expect("new __new__");
    set(rt, base, "__new__", replacement).expect("replace the base's __new__");
    assert!(
        flagged.has_flags(TypeFlags::DISALLOW_INSTANTIATION),
        "the flag survives slot refreshes"
    );

    let result = call(rt, class, &[], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    let base_new = get(rt, base, "__new__").expect("Base.__new__");
    let result = call(rt, base_new, &[class], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    let object = rt.ty(BuiltinType::Object).value(rt);
    let object_new = get(rt, object, "__new__").expect("object.__new__");
    let result = call(rt, object_new, &[class], Value::NONE);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot create 'sys.version_info' instances"
    );
    instantiate(rt, base);
    runtime.verify_heap();
}
