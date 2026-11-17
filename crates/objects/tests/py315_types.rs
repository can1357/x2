//! CPython 3.15 object-model additions: the `frozendict` storage family and its APIs, the
//! `ImportError` repr and `ImportCycleError`, `bytearray.take_bytes` and the new dunder
//! result messages. Expected values come from CPython 3.15.2.

mod support;

use abi::Value;
use objects::dict::{self, Dict};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, call, container,
    hashing, instance, list, number, repr, string, tuple,
};

const fn int(value: i64) -> Value {
    Value::int(value).expect("small int")
}

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

/// `obj.name(*args)`.
fn method(rt: &mut Rt, obj: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let key = text(rt, name);
    let bound = attribute::getattr(rt, obj, key)?;
    call::call(rt, bound, args, Value::NONE)
}

/// A keyword-name tuple.
fn keywords(rt: &mut Rt, names: &[&str]) -> Value {
    let names: Vec<Value> = names.iter().map(|name| text(rt, name)).collect();
    tuple::from_slice(rt, &names).expect("kwnames")
}

/// `frozendict({'a': 1, 'b': 2})` built through the storage API.
fn sample(rt: &mut Rt) -> Value {
    let source = dict::new(rt).expect("dict");
    let map = Gc::<Dict>::downcast(source).expect("dict");
    let (a, b) = (text(rt, "a"), text(rt, "b"));
    dict::setitem(rt, map, a, int(1)).expect("a");
    dict::setitem(rt, map, b, int(2)).expect("b");
    dict::frozen_from_dict(rt, map).expect("frozendict")
}

#[test]
fn frozendict_is_its_own_storage_family_with_dict_reads() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let frozen = sample(rt);
    assert!(rt.is_exact(frozen, BuiltinType::FrozenDict));
    assert!(rt.has_type_flags(frozen, TypeFlags::FROZENDICT_SUBCLASS));
    assert!(rt.has_type_flags(frozen, TypeFlags::MAPPING));
    assert!(
        Gc::<Dict>::downcast(frozen).is_none(),
        "no mutable dict view"
    );
    let table = dict::frozen_storage(frozen).expect("frozen table");
    assert_eq!(dict::storage(frozen), Some(table));
    assert_eq!(dict::len(table), 2);
    let a = text(rt, "a");
    assert_eq!(dict::lookup(rt, table, a).expect("lookup"), Some(int(1)));
    let mut cursor = 0;
    let first = dict::next_item(table, &mut cursor).expect("first item");
    assert_eq!(support::text(first.0), "a");
    let shown = repr::repr(rt, frozen).expect("repr");
    assert_eq!(support::text(shown), "frozendict({'a': 1, 'b': 2})");
    let plain = dict::new(rt).expect("dict");
    assert!(dict::frozen_storage(plain).is_none());
    assert!(dict::storage(plain).is_some());
    runtime.verify_heap();
}

#[test]
fn frozendict_hash_is_the_frozenset_of_items_hash() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let frozen = sample(rt);
    let (a, b) = (text(rt, "a"), text(rt, "b"));
    let first = tuple::from_slice(rt, &[a, int(1)]).expect("item");
    let second = tuple::from_slice(rt, &[b, int(2)]).expect("item");
    let items = list::from_slice(rt, &[first, second]).expect("items");
    let class = rt.ty(BuiltinType::FrozenSet);
    let set = typeops::call_type(rt, class, &[items], Value::NONE).expect("frozenset");
    let expected = hashing::hash(rt, set).expect("frozenset hash");
    assert_eq!(hashing::hash(rt, frozen), Ok(expected));
    assert_eq!(hashing::hash(rt, frozen), Ok(expected), "cached");
    runtime.verify_heap();
}

#[test]
fn frozendict_rejects_mutation_and_names_itself_for_unhashable_keys() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let frozen = sample(rt);
    let a = text(rt, "a");
    let result = container::setitem(rt, frozen, a, int(3));
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: 'frozendict' object does not support item assignment"
    );
    rt.clear_exception();
    let key = list::from_slice(rt, &[]).expect("list");
    let result = container::getitem(rt, frozen, key);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: cannot use 'list' as a frozendict key (unhashable type: 'list')"
    );
    rt.clear_exception();
    runtime.verify_heap();
}

#[test]
fn frozendict_equals_dicts_and_unions_keep_the_left_kind() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let frozen = sample(rt);
    let table = dict::frozen_storage(frozen).expect("table");
    let plain = dict::copy(rt, table).expect("copy");
    let equal = method(rt, frozen, "__eq__", &[plain]).expect("eq");
    assert_eq!(equal, Value::TRUE);
    let equal = method(rt, plain, "__eq__", &[frozen]).expect("eq");
    assert_eq!(equal, Value::TRUE);
    let union = method(rt, frozen, "__or__", &[plain]).expect("or");
    assert!(rt.is_exact(union, BuiltinType::FrozenDict));
    let union = method(rt, plain, "__or__", &[frozen]).expect("or");
    assert!(rt.is_exact(union, BuiltinType::Dict));
    let other = method(rt, frozen, "__or__", &[int(1)]).expect("or");
    assert!(other.is_not_implemented());
    let copied = method(rt, frozen, "copy", &[]).expect("copy");
    assert_eq!(copied, frozen);
    runtime.verify_heap();
}

#[test]
fn import_error_repr_shows_name_and_path_keywords() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let message = text(rt, "i");
    let (name, path) = (text(rt, "mod"), text(rt, "p"));
    let keywords = keywords(rt, &["name", "path"]);
    let class = rt.ty(BuiltinType::ImportError);
    let error = typeops::call_type(rt, class, &[message, name, path], keywords).expect("error");
    let shown = repr::repr(rt, error).expect("repr");
    assert_eq!(
        support::text(shown),
        "ImportError('i', name='mod', path='p')"
    );
    let name_keyword = self::keywords(rt, &["name"]);
    let class = rt.ty(BuiltinType::ImportCycleError);
    let error = typeops::call_type(rt, class, &[name], name_keyword).expect("error");
    let shown = repr::repr(rt, error).expect("repr");
    assert_eq!(support::text(shown), "ImportCycleError(name='mod')");
    let class = class.value(rt);
    let key = text(rt, "__doc__");
    let doc = attribute::getattr(rt, class, key).expect("doc");
    assert_eq!(support::text(doc), "Import produces a cycle.");
    runtime.verify_heap();
}

#[test]
fn bytearray_take_bytes_removes_a_prefix() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let data = objects::bytes::from_bytes(rt, b"abc").expect("bytes");
    let class = rt.ty(BuiltinType::ByteArray);
    let array = typeops::call_type(rt, class, &[data], Value::NONE).expect("bytearray");
    let taken = method(rt, array, "take_bytes", &[int(2)]).expect("take");
    assert_eq!(objects::bytes::as_vec(taken).expect("bytes"), b"ab");
    assert_eq!(objects::bytes::as_vec(array).expect("bytearray"), b"c");
    let result = method(rt, array, "take_bytes", &[int(5)]);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "IndexError: can't take 5 bytes outside size 1"
    );
    rt.clear_exception();
    let float = Value::from_f64(1.0);
    let result = method(rt, array, "take_bytes", &[float]);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: n must be an integer or None"
    );
    rt.clear_exception();
    let rest = method(rt, array, "take_bytes", &[Value::NONE]).expect("take all");
    assert_eq!(objects::bytes::as_vec(rest).expect("bytes"), b"c");
    runtime.verify_heap();
}

/// `__index__` returning a float.
#[expect(clippy::unnecessary_wraps, reason = "native method signature")]
const fn float_index(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(1.0))
}

static FLOAT_INDEX: &[MethodDef] = &[MethodDef::method(
    "__index__",
    NativeFn::NoArgs(float_index),
)];

#[test]
fn dunder_results_name_the_qualified_type() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let spec = StaticTypeSpec {
        name: "FloatIndex",
        module: "test",
        doc: None,
        layout: instance::layout(0),
        flags: TypeFlags::NONE,
        methods: FLOAT_INDEX,
    };
    let ty = typeops::new_static_type(rt, &spec, &[]).expect("type");
    let object = instance::new(rt, ty).expect("instance");
    let result = number::index(rt, object);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: test.FloatIndex.__index__() must return an int, not float"
    );
    rt.clear_exception();
    runtime.verify_heap();
}

#[test]
fn native_types_may_derive_from_types_classes_cannot() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let keys = rt.ty(BuiltinType::DictKeys);
    let spec = StaticTypeSpec {
        name: "odict_keys",
        module: "builtins",
        doc: None,
        layout: instance::layout(1),
        flags: TypeFlags::NONE,
        methods: &[],
    };
    let ty = typeops::new_static_type(rt, &spec, &[keys]).expect("static subtype");
    assert_eq!(ty.base.get(), Some(keys));
    let name = text(rt, "X");
    let base = keys.value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metatype = rt.ty(BuiltinType::Type);
    let result = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(rt),
        "TypeError: type 'dict_keys' is not an acceptable base type"
    );
    rt.clear_exception();
    runtime.verify_heap();
}

#[test]
fn builtin_type_sizes_are_cpythons() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (builtin, expected) in [
        (BuiltinType::Type, [944, 40, 264, 368]),
        (BuiltinType::Object, [16, 0, 0, 0]),
        (BuiltinType::Int, [24, 4, 0, 0]),
        (BuiltinType::Tuple, [32, 8, 0, 0]),
        (BuiltinType::Float, [24, 0, 0, 0]),
        (BuiltinType::Dict, [48, 0, 0, 0]),
        (BuiltinType::BaseException, [72, 0, 16, 0]),
    ] {
        let class = rt.ty(builtin).value(rt);
        for (name, value) in [
            "__basicsize__",
            "__itemsize__",
            "__dictoffset__",
            "__weakrefoffset__",
        ]
        .into_iter()
        .zip(expected)
        {
            let key = text(rt, name);
            let got = attribute::getattr(rt, class, key).expect("size attribute");
            assert_eq!(got, int(value), "{builtin:?}.{name}");
        }
    }
    runtime.verify_heap();
}
