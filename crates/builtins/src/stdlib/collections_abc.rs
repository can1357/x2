//! `_collections_abc` (`collections.abc`), ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4;
//! ADR 0217).
//!
//! The ABCs and their mixin methods are the source's classes, compiled at build time with the
//! source's line numbers (`collections_abc/members.py`; their metaclass is the Rust
//! `abc.ABCMeta`). The module-level statements run in Rust: the imports, the private names of
//! the builtin iterator and view types (each found as the source finds it, by calling `iter()`
//! or `type()` on an empty object), `__name__ = "collections.abc"` before the classes are
//! made, the registrations of the builtin types and the move of `ByteString` behind the
//! module's `__getattr__`. The registrations follow the classes instead of being interleaved
//! with them: no class creation reads a registry, and the registries and the cache token end
//! as the source leaves them.

use objects::{BuiltinType, Gc, PyResult, dict, list, number};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, import, lookup, members, reserve, take};

/// The `_collections_abc` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "_collections_abc",
    doc: Some("Abstract Base Classes (ABCs) for collections, according to PEP 3119.\n\nUnit tests are in test_collections.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: [&str; 25] = [
    "Awaitable",
    "Coroutine",
    "AsyncIterable",
    "AsyncIterator",
    "AsyncGenerator",
    "Hashable",
    "Iterable",
    "Iterator",
    "Generator",
    "Reversible",
    "Sized",
    "Container",
    "Callable",
    "Collection",
    "Set",
    "MutableSet",
    "Mapping",
    "MutableMapping",
    "MappingView",
    "KeysView",
    "ItemsView",
    "ValuesView",
    "Sequence",
    "MutableSequence",
    "Buffer",
];

/// The module's names in the order the source binds them.
const ORDER: [&str; 58] = [
    "ABCMeta",
    "abstractmethod",
    "sys",
    "GenericAlias",
    "EllipsisType",
    "FunctionType",
    "__all__",
    "bytes_iterator",
    "bytearray_iterator",
    "dict_keyiterator",
    "dict_valueiterator",
    "dict_itemiterator",
    "list_iterator",
    "list_reverseiterator",
    "range_iterator",
    "longrange_iterator",
    "set_iterator",
    "str_iterator",
    "tuple_iterator",
    "zip_iterator",
    "dict_keys",
    "dict_values",
    "dict_items",
    "mappingproxy",
    "framelocalsproxy",
    "generator",
    "coroutine",
    "async_generator",
    "_check_methods",
    "Hashable",
    "Awaitable",
    "Coroutine",
    "AsyncIterable",
    "AsyncIterator",
    "AsyncGenerator",
    "Iterable",
    "Iterator",
    "Reversible",
    "Generator",
    "Sized",
    "Container",
    "Collection",
    "Buffer",
    "_CallableGenericAlias",
    "_is_param_expr",
    "Callable",
    "Set",
    "MutableSet",
    "Mapping",
    "MappingView",
    "KeysView",
    "ItemsView",
    "ValuesView",
    "MutableMapping",
    "Sequence",
    "_DeprecateByteStringMeta",
    "MutableSequence",
    "_deprecated_ByteString",
];

/// The registrations of the source, in its order: `(ABC, builtin)`.
const REGISTER: [(&str, &str); 34] = [
    ("Coroutine", "coroutine"),
    ("AsyncGenerator", "async_generator"),
    ("Iterator", "bytes_iterator"),
    ("Iterator", "bytearray_iterator"),
    ("Iterator", "dict_keyiterator"),
    ("Iterator", "dict_valueiterator"),
    ("Iterator", "dict_itemiterator"),
    ("Iterator", "list_iterator"),
    ("Iterator", "list_reverseiterator"),
    ("Iterator", "range_iterator"),
    ("Iterator", "longrange_iterator"),
    ("Iterator", "set_iterator"),
    ("Iterator", "str_iterator"),
    ("Iterator", "tuple_iterator"),
    ("Iterator", "zip_iterator"),
    ("Generator", "generator"),
    ("Set", "frozenset"),
    ("MutableSet", "set"),
    ("Mapping", "frozendict"),
    ("Mapping", "mappingproxy"),
    ("Mapping", "framelocalsproxy"),
    ("KeysView", "dict_keys"),
    ("ItemsView", "dict_items"),
    ("ValuesView", "dict_values"),
    ("MutableMapping", "dict"),
    ("Sequence", "tuple"),
    ("Sequence", "str"),
    ("Sequence", "bytes"),
    ("Sequence", "range"),
    ("Sequence", "memoryview"),
    ("ByteString", "bytes"),
    ("ByteString", "bytearray"),
    ("MutableSequence", "list"),
    ("MutableSequence", "bytearray"),
];

/// Builds `_collections_abc` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    // from abc import ABCMeta, abstractmethod
    let abc = import(vm, "abc")?;
    for name in ["ABCMeta", "abstractmethod"] {
        let value = attr(vm, abc, name)?;
        bind(vm, namespace, name, value)?;
    }
    // import sys
    let sys = import(vm, "sys")?;
    bind(vm, namespace, "sys", sys)?;
    // GenericAlias = type(list[int]); EllipsisType = type(...); FunctionType = type(_f)
    let list_type = builtin(vm, BuiltinType::List);
    let int_type = builtin(vm, BuiltinType::Int);
    let alias = objects::container::getitem(&mut vm.rt, list_type, int_type)?;
    let alias = type_value(vm, alias);
    bind(vm, namespace, "GenericAlias", alias)?;
    let ellipsis = type_value(vm, Value::ELLIPSIS);
    bind(vm, namespace, "EllipsisType", ellipsis)?;
    let function = builtin(vm, BuiltinType::Function);
    bind(vm, namespace, "FunctionType", function)?;
    let mut names = Vec::with_capacity(ALL.len());
    for name in ALL {
        names.push(objects::string::from_str(&mut vm.rt, name)?);
    }
    let all = list::from_slice(&mut vm.rt, &names)?;
    bind(vm, namespace, "__all__", all)?;
    // This module has been renamed from collections.abc to _collections_abc to
    // speed up interpreter startup.
    let renamed = objects::string::from_str(&mut vm.rt, "collections.abc")?;
    bind(vm, namespace, "__name__", renamed)?;
    // Private list of types that we want to register with the various ABCs.
    let empty_bytes = objects::bytes::from_bytes(&mut vm.rt, &[])?;
    let bytes_iterator = iterator_type(vm, empty_bytes)?;
    bind(vm, namespace, "bytes_iterator", bytes_iterator)?;
    let empty_bytearray = call_builtin(vm, "bytearray", &[])?;
    let bytearray_iterator = iterator_type(vm, empty_bytearray)?;
    bind(vm, namespace, "bytearray_iterator", bytearray_iterator)?;
    for (name, view) in [("dict_keyiterator", "keys"), ("dict_valueiterator", "values"), ("dict_itemiterator", "items")] {
        let empty = dict::new(&mut vm.rt)?;
        let view = attr(vm, empty, view)?;
        let view = objects::call::call(&mut vm.rt, view, &[], Value::NONE)?;
        let found = iterator_type(vm, view)?;
        bind(vm, namespace, name, found)?;
    }
    let empty_list = list::from_slice(&mut vm.rt, &[])?;
    let list_iterator = iterator_type(vm, empty_list)?;
    bind(vm, namespace, "list_iterator", list_iterator)?;
    let reversed = call_builtin(vm, "reversed", &[empty_list])?;
    let list_reverseiterator = iterator_type(vm, reversed)?;
    bind(vm, namespace, "list_reverseiterator", list_reverseiterator)?;
    let zero = Value::int(0).expect("a small int");
    let short = call_builtin(vm, "range", &[zero])?;
    let range_iterator = iterator_type(vm, short)?;
    bind(vm, namespace, "range_iterator", range_iterator)?;
    let one = Value::int(1).expect("a small int");
    let thousand = Value::int(1000).expect("a small int");
    let huge = number::binary_op(&mut vm.rt, number::BinOp::LShift, one, thousand)?;
    let long = call_builtin(vm, "range", &[huge])?;
    let longrange_iterator = iterator_type(vm, long)?;
    bind(vm, namespace, "longrange_iterator", longrange_iterator)?;
    let empty_set = call_builtin(vm, "set", &[])?;
    let set_iterator = iterator_type(vm, empty_set)?;
    bind(vm, namespace, "set_iterator", set_iterator)?;
    let empty_str = objects::string::from_str(&mut vm.rt, "")?;
    let str_iterator = iterator_type(vm, empty_str)?;
    bind(vm, namespace, "str_iterator", str_iterator)?;
    let empty_tuple = objects::tuple::from_slice(&mut vm.rt, &[])?;
    let tuple_iterator = iterator_type(vm, empty_tuple)?;
    bind(vm, namespace, "tuple_iterator", tuple_iterator)?;
    let zip = call_builtin(vm, "zip", &[])?;
    let zip_iterator = iterator_type(vm, zip)?;
    bind(vm, namespace, "zip_iterator", zip_iterator)?;
    // views
    for (name, view) in [("dict_keys", "keys"), ("dict_values", "values"), ("dict_items", "items")] {
        let empty = dict::new(&mut vm.rt)?;
        let view = attr(vm, empty, view)?;
        let view = objects::call::call(&mut vm.rt, view, &[], Value::NONE)?;
        let found = type_value(vm, view);
        bind(vm, namespace, name, found)?;
    }
    // misc
    let type_type = builtin(vm, BuiltinType::Type);
    let proxy = attr(vm, type_type, "__dict__")?;
    let mappingproxy = type_value(vm, proxy);
    bind(vm, namespace, "mappingproxy", mappingproxy)?;
    members::instantiate(vm, target, &members::COLLECTIONS_ABC)?;
    // framelocalsproxy = _get_framelocalsproxy(); del _get_framelocalsproxy
    let helper = take(vm, namespace, "_get_framelocalsproxy")?.unwrap_or(Value::NONE);
    let framelocalsproxy = objects::call::call(&mut vm.rt, helper, &[], Value::NONE)?;
    bind(vm, namespace, "framelocalsproxy", framelocalsproxy)?;
    for (name, builtin_type) in [
        ("generator", BuiltinType::Generator),
        ("coroutine", BuiltinType::Coroutine),
        ("async_generator", BuiltinType::AsyncGenerator),
    ] {
        let value = builtin(vm, builtin_type);
        bind(vm, namespace, name, value)?;
    }
    for (abc, registered) in REGISTER {
        let abc = lookup(vm, namespace, abc)?.expect("the members file defines the ABCs");
        let registered = resolve(vm, namespace, registered)?;
        let register = attr(vm, abc, "register")?;
        objects::call::call(&mut vm.rt, register, &[registered], Value::NONE)?;
    }
    // _deprecated_ByteString = globals().pop("ByteString")
    let byte_string = take(vm, namespace, "ByteString")?.unwrap_or(Value::NONE);
    bind(vm, namespace, "_deprecated_ByteString", byte_string)
}

/// The builtin class `builtin`.
fn builtin(vm: &VmThread, builtin: BuiltinType) -> Value {
    vm.rt.ty(builtin).value(&vm.rt)
}

/// `type(value)`.
fn type_value(vm: &VmThread, value: Value) -> Value {
    vm.rt.type_of(value).value(&vm.rt)
}

/// `type(iter(value))`.
fn iterator_type(vm: &mut VmThread, value: Value) -> PyResult<Value> {
    let iterator = objects::container::iter(&mut vm.rt, value)?;
    Ok(type_value(vm, iterator))
}

/// The builtin `name` of the interpreter's `builtins`.
fn builtin_named(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let builtins = Gc::<dict::Dict>::downcast(vm.builtins()).expect("the builtins namespace is a dict");
    let key = objects::intern::intern_static(&mut vm.rt, name)?;
    dict::lookup(&mut vm.rt, builtins, key)?
        .ok_or_else(|| vm.rt.raise(objects::Exc::NameError, format!("name '{name}' is not defined")))
}

/// `name(*args)` for the builtin `name`.
fn call_builtin(vm: &mut VmThread, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let callable = builtin_named(vm, name)?;
    objects::call::call(&mut vm.rt, callable, args, Value::NONE)
}

/// `name` as the module's code resolves it: a global, else a builtin.
fn resolve(vm: &mut VmThread, namespace: Gc<dict::Dict>, name: &'static str) -> PyResult<Value> {
    match lookup(vm, namespace, name)? {
        Some(value) => Ok(value),
        None => builtin_named(vm, name),
    }
}
