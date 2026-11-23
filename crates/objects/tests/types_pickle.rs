//! The pickling protocol of `object` (`__getstate__`, `__reduce__`, `__reduce_ex__`),
//! descriptor reductions, `__sizeof__` and docstrings of native types. `copyreg` and
//! `builtins` come from the stand-in import hook of `Runtime::with_pickle_imports`, since no
//! interpreter exists below this crate. Expected values are CPython 3.14.6's.

mod support;

use abi::Value;
use objects::call::call;
use objects::dict::{self, Dict};
use objects::list;
use objects::repr;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, descr,
    instance, string, typeops,
};
use support::{Runtime, text};

// ── helpers ──────────────────────────────────────────────────────────────────────────────

const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

fn s(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

fn tuple_of(rt: &mut Rt, items: &[Value]) -> Value {
    tuple::from_slice(rt, items).expect("tuple")
}

fn namespace(rt: &mut Rt, entries: &[(&str, Value)]) -> Value {
    let ns = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(ns).expect("dict");
    for &(key, value) in entries {
        let key = s(rt, key);
        dict::setitem(rt, map, key, value).expect("namespace entry");
    }
    ns
}

fn make_class(rt: &mut Rt, name: &str, bases: &[Value], ns: Value) -> Value {
    let name = s(rt, name);
    let bases = tuple_of(rt, bases);
    let metatype = rt.ty(BuiltinType::Type);
    typeops::call_type(rt, metatype, &[name, bases, ns], Value::NONE).expect("class")
}

fn class_type(class: Value) -> Gc<Type> {
    Gc::<Type>::downcast(class).expect("a class")
}

fn get(rt: &mut Rt, obj: Value, name: &str) -> PyResult<Value> {
    let name = s(rt, name);
    attribute::getattr(rt, obj, name)
}

fn set(rt: &mut Rt, obj: Value, name: &str, value: Value) {
    let name = s(rt, name);
    attribute::setattr(rt, obj, name, value).expect("setattr");
}

/// `obj.name(*args)`.
fn call_method(rt: &mut Rt, obj: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let method = get(rt, obj, name)?;
    call(rt, method, args, Value::NONE)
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

fn items(value: Value) -> Vec<Value> {
    let items = Gc::<Tuple>::downcast(value).expect("a tuple");
    (0..tuple::len(items))
        .map(|index| tuple::item(items, index))
        .collect()
}

// ── native method bodies ─────────────────────────────────────────────────────────────────

fn custom_reduce(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    string::from_str(rt, "custom")
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn bad_newargs(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(5))
}
fn good_newargs(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    tuple::from_slice(rt, &[int(1), int(2)])
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn custom_state(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(int(7))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn echo(_rt: &mut Rt, _this: Value, value: Value) -> PyResult<Value> {
    Ok(value)
}

static REDUCE: MethodDef = MethodDef::method("__reduce__", NativeFn::NoArgs(custom_reduce));
static BAD_NEWARGS: MethodDef = MethodDef::method("__getnewargs__", NativeFn::NoArgs(bad_newargs));
static GOOD_NEWARGS: MethodDef =
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(good_newargs));
static GETSTATE: MethodDef = MethodDef::method("__getstate__", NativeFn::NoArgs(custom_state));
static ECHO: MethodDef = MethodDef::method("echo", NativeFn::OneArg(echo))
    .with_doc("echo($self, value, /)\n--\n\nReturn the value.");

fn install(rt: &mut Rt, class: Value, def: &'static MethodDef) {
    let descriptor = descr::from_method_def(rt, class_type(class), def).expect("descriptor");
    set(rt, class, def.name, descriptor);
}

// ── tests ────────────────────────────────────────────────────────────────────────────────

#[test]
fn getstate_of_plain_and_slotted_instances() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let plain = namespace(rt, &[]);
    let a = make_class(rt, "A", &[], plain);
    let empty = call(rt, a, &[], Value::NONE).expect("instance");
    assert_eq!(
        instance::getstate(rt, empty).expect("no state"),
        Value::NONE
    );
    let filled = call(rt, a, &[], Value::NONE).expect("instance");
    set(rt, filled, "x", int(1));
    let state = instance::getstate(rt, filled).expect("dict state");
    let own = get(rt, filled, "__dict__").expect("__dict__");
    assert_eq!(state, own);

    let p = s(rt, "p");
    let q = s(rt, "q");
    let slots = tuple_of(rt, &[p, q]);
    let names = list::from_slice(rt, &[p, q]).expect("slot names");
    let ns = namespace(rt, &[("__slots__", slots), ("__slotnames__", names)]);
    let slotted = make_class(rt, "S", &[], ns);
    let value = call(rt, slotted, &[], Value::NONE).expect("instance");
    assert_eq!(
        instance::getstate(rt, value).expect("unset slots"),
        Value::NONE
    );
    set(rt, value, "p", int(1));
    let state = items(instance::getstate(rt, value).expect("slot state"));
    assert_eq!(state[0], Value::NONE);
    let slot_state = Gc::<Dict>::downcast(state[1]).expect("slots dict");
    assert_eq!(dict::len(slot_state), 1);
    assert_eq!(
        dict::lookup(rt, slot_state, p).expect("lookup"),
        Some(int(1))
    );

    let bad = int(5);
    let ns = namespace(rt, &[("__slotnames__", bad)]);
    let broken = make_class(rt, "B", &[], ns);
    let value = call(rt, broken, &[], Value::NONE).expect("instance");
    let result = instance::getstate(rt, value);
    assert_eq!(
        failure(rt, result),
        "TypeError: B.__slotnames__ should be a list or None, not int"
    );

    let custom = namespace(rt, &[]);
    let custom = make_class(rt, "C", &[], custom);
    install(rt, custom, &GETSTATE);
    let value = call(rt, custom, &[], Value::NONE).expect("instance");
    assert_eq!(instance::getstate(rt, value).expect("custom state"), int(7));
    runtime.verify_heap();
}

#[test]
fn reduce_ex_builds_newobj_tuples() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let ns = namespace(rt, &[]);
    let a = make_class(rt, "A", &[], ns);
    let value = call(rt, a, &[], Value::NONE).expect("instance");
    set(rt, value, "x", int(1));
    let reduced = items(call_method(rt, value, "__reduce_ex__", &[int(2)]).expect("protocol 2"));
    assert_eq!(reduced.len(), 5);
    assert_eq!(text(reduced[0]), "copyreg.__newobj__");
    assert_eq!(items(reduced[1]), [a]);
    assert_eq!(reduced[2], get(rt, value, "__dict__").expect("__dict__"));
    assert_eq!((reduced[3], reduced[4]), (Value::NONE, Value::NONE));

    let low = items(call_method(rt, value, "__reduce_ex__", &[int(1)]).expect("protocol 1"));
    assert_eq!(
        (text(low[0]).as_str(), low[1]),
        ("copyreg._reduce_ex", int(1))
    );
    let plain = items(call_method(rt, value, "__reduce__", &[]).expect("__reduce__"));
    assert_eq!(plain[1], int(0));

    let list_type = rt.ty(BuiltinType::List).value(rt);
    let ns = namespace(rt, &[]);
    let l = make_class(rt, "L", &[list_type], ns);
    let value = call(rt, l, &[], Value::NONE).expect("list subclass");
    let reduced = items(call_method(rt, value, "__reduce_ex__", &[int(2)]).expect("list items"));
    assert_eq!(reduced[2], Value::NONE);
    assert_eq!(rt.type_name(reduced[3]).to_string(), "list_iterator");
    assert_eq!(reduced[4], Value::NONE);

    let ns = namespace(rt, &[]);
    let n = make_class(rt, "N", &[], ns);
    install(rt, n, &GOOD_NEWARGS);
    let value = call(rt, n, &[], Value::NONE).expect("instance");
    let reduced = items(call_method(rt, value, "__reduce_ex__", &[int(4)]).expect("newargs"));
    assert_eq!(items(reduced[1]), [n, int(1), int(2)]);
    runtime.verify_heap();
}

#[test]
fn reduce_errors_and_overrides() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let property = rt.ty(BuiltinType::Property);
    let prop = typeops::call_type(rt, property, &[], Value::NONE).expect("property");
    let result = call_method(rt, prop, "__reduce_ex__", &[int(2)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot pickle 'property' object"
    );
    let static_method = rt.ty(BuiltinType::StaticMethod);
    let len = int(1);
    let wrapper = typeops::call_type(rt, static_method, &[len], Value::NONE).expect("staticmethod");
    let result = call_method(rt, wrapper, "__reduce_ex__", &[int(4)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot pickle 'staticmethod' object"
    );

    let spec = typeops::StaticTypeSpec {
        name: "count",
        module: "itertools",
        doc: None,
        layout: instance::layout(2),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let count = typeops::new_static_type(rt, &spec, &[]).expect("static type");
    let value = instance::new(rt, count).expect("instance");
    let result = call_method(rt, value, "__reduce_ex__", &[int(2)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: cannot pickle 'itertools.count' object"
    );

    let ns = namespace(rt, &[]);
    let n = make_class(rt, "N", &[], ns);
    install(rt, n, &BAD_NEWARGS);
    let value = call(rt, n, &[], Value::NONE).expect("instance");
    let result = call_method(rt, value, "__reduce_ex__", &[int(2)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: __getnewargs__ should return a tuple, not 'int'"
    );

    let ns = namespace(rt, &[]);
    let r = make_class(rt, "R", &[], ns);
    install(rt, r, &REDUCE);
    let value = call(rt, r, &[], Value::NONE).expect("instance");
    assert_eq!(
        text(call_method(rt, value, "__reduce_ex__", &[int(2)]).expect("override")),
        "custom"
    );

    let object = rt.ty(BuiltinType::Object);
    let plain = typeops::call_type(rt, object, &[], Value::NONE).expect("object()");
    let word = s(rt, "x");
    let result = call_method(rt, plain, "__reduce_ex__", &[word]);
    assert_eq!(
        failure(rt, result),
        "TypeError: 'str' object cannot be interpreted as an integer"
    );
    let result = call_method(rt, plain, "__reduce_ex__", &[]);
    assert_eq!(
        failure(rt, result),
        "TypeError: object.__reduce_ex__() takes exactly one argument (0 given)"
    );
    let result = call_method(rt, plain, "__getstate__", &[int(1)]);
    assert_eq!(
        failure(rt, result),
        "TypeError: object.__getstate__() takes no arguments (1 given)"
    );
    runtime.verify_heap();
}

#[test]
fn descriptor_and_constant_reductions() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let ns = namespace(rt, &[]);
    let a = make_class(rt, "A", &[], ns);
    install(rt, a, &ECHO);
    let unbound = get(rt, a, "echo").expect("method descriptor");
    let reduced = items(call_method(rt, unbound, "__reduce__", &[]).expect("descriptor reduce"));
    assert_eq!(text(reduced[0]), "builtins.getattr");
    let args = items(reduced[1]);
    assert_eq!((args[0], text(args[1]).as_str()), (a, "echo"));

    let value = call(rt, a, &[], Value::NONE).expect("instance");
    let bound = get(rt, value, "echo").expect("bound builtin");
    let reduced = items(call_method(rt, bound, "__reduce__", &[]).expect("bound reduce"));
    assert_eq!(items(reduced[1])[0], value);

    let free = descr::new_native_function(rt, &ECHO, Value::NONE).expect("free function");
    assert_eq!(
        text(call_method(rt, free, "__reduce__", &[]).expect("free reduce")),
        "echo"
    );
    assert_eq!(
        text(call_method(rt, Value::NOT_IMPLEMENTED, "__reduce__", &[]).expect("reduce")),
        "NotImplemented"
    );
    assert_eq!(
        text(call_method(rt, Value::ELLIPSIS, "__reduce__", &[]).expect("reduce")),
        "Ellipsis"
    );
    runtime.verify_heap();
}

#[test]
fn sizeof_reports_the_allocation() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let object = rt.ty(BuiltinType::Object);
    let plain = typeops::call_type(rt, object, &[], Value::NONE).expect("object()");
    let base = call_method(rt, plain, "__sizeof__", &[]).expect("sizeof");
    let base = base.as_int();
    assert!(base > 0);
    let ns = namespace(rt, &[]);
    let a = make_class(rt, "A", &[], ns);
    let value = call(rt, a, &[], Value::NONE).expect("instance");
    let with_dict = call_method(rt, value, "__sizeof__", &[])
        .expect("sizeof")
        .as_int();
    let inline = i64::from(instance::capacity(rt, class_type(a)));
    assert_eq!(
        inline, 4,
        "a class without __static_attributes__ gets the default capacity"
    );
    assert_eq!(
        with_dict,
        base + inline * 8 + 8,
        "inline value slots and one dict field"
    );
    assert_eq!(typeops::allocation_size(rt, value) as i64, with_dict);
    assert_eq!(
        call_method(rt, Value::NONE, "__sizeof__", &[])
            .expect("sizeof")
            .as_int(),
        8
    );
    runtime.verify_heap();
}

#[test]
fn native_docstrings_drop_their_signature_header() {
    let mut runtime = Runtime::with_pickle_imports();
    let rt = &mut *runtime;
    let spec = typeops::StaticTypeSpec {
        // A type the generated CPython docstring table does not cover, so the spec's own
        // doc is the one parsed.
        name: "count",
        module: "_x2_test",
        doc: Some("count(start=0, step=1)\n--\n\nReturn a count object."),
        layout: instance::layout(0),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let count = typeops::new_static_type(rt, &spec, &[])
        .expect("static type")
        .value(rt);
    assert_eq!(
        text(get(rt, count, "__doc__").expect("doc")),
        "Return a count object."
    );
    assert_eq!(
        text(get(rt, count, "__text_signature__").expect("signature")),
        "(start=0, step=1)"
    );
    let free = descr::new_native_function(rt, &ECHO, Value::NONE).expect("function");
    assert_eq!(
        text(get(rt, free, "__doc__").expect("doc")),
        "Return the value."
    );
    assert_eq!(
        text(get(rt, free, "__text_signature__").expect("signature")),
        "($self, value, /)"
    );
    let list_type = rt.ty(BuiltinType::List).value(rt);
    let doc = get(rt, list_type, "__doc__").expect("list doc");
    assert!(text(doc).starts_with("Built-in mutable sequence."));
    runtime.verify_heap();
}
