//! `functools`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.21; ADR 0217).
//!
//! The source's imports and every function and class it keeps are the members file
//! `functools_/members.py`; the module-level assignments run in Rust (`__all__`,
//! `WRAPPER_ASSIGNMENTS`, `WRAPPER_UPDATES`, `_initial_missing`, `_convert`, `_CacheInfo`,
//! `_NOT_FOUND`), as do the imports from `_functools` (`cmp_to_key`, `partial`, `Placeholder`,
//! `_PlaceholderType`, `_lru_cache_wrapper`, `reduce`). The source's Python versions of those
//! six, which the `_functools` imports replace before the import ends, are not made (nor is
//! `_warn_python_reduce_kwargs`, which the source deletes); their names keep the source's
//! positions in the namespace.

use objects::{PyResult, dict, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, builtin, call, import, lookup, members, reserve, str_list};

/// The `functools` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "functools",
    doc: Some("functools.py - Tools for working with functions and callable objects\n"),
    imports: &[],
    natives: &["_functools"],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 55] = [
    "__all__",
    "get_cache_token",
    "namedtuple",
    "itemgetter",
    "recursive_repr",
    "FunctionType",
    "GenericAlias",
    "MethodType",
    "MappingProxyType",
    "UnionType",
    "RLock",
    "WRAPPER_ASSIGNMENTS",
    "WRAPPER_UPDATES",
    "update_wrapper",
    "wraps",
    "_gt_from_lt",
    "_le_from_lt",
    "_ge_from_lt",
    "_ge_from_le",
    "_lt_from_le",
    "_gt_from_le",
    "_lt_from_gt",
    "_ge_from_gt",
    "_le_from_gt",
    "_le_from_ge",
    "_gt_from_ge",
    "_lt_from_ge",
    "_convert",
    "total_ordering",
    "cmp_to_key",
    "_initial_missing",
    "reduce",
    "_PlaceholderType",
    "Placeholder",
    "_partial_prepare_merger",
    "_partial_new",
    "_partial_repr",
    "partial",
    "partialmethod",
    "_unwrap_partial",
    "_unwrap_partialmethod",
    "_CacheInfo",
    "_make_key",
    "lru_cache",
    "_lru_cache_wrapper",
    "cache",
    "_c3_merge",
    "_c3_mro",
    "_compose_mro",
    "_find_impl",
    "singledispatch",
    "singledispatchmethod",
    "_singledispatchmethod_get",
    "_NOT_FOUND",
    "cached_property",
];

/// `__all__`.
const ALL: [&str; 15] = [
    "update_wrapper",
    "wraps",
    "WRAPPER_ASSIGNMENTS",
    "WRAPPER_UPDATES",
    "total_ordering",
    "cache",
    "cmp_to_key",
    "lru_cache",
    "reduce",
    "partial",
    "partialmethod",
    "singledispatch",
    "singledispatchmethod",
    "cached_property",
    "Placeholder",
];

/// `WRAPPER_ASSIGNMENTS`.
const WRAPPER_ASSIGNMENTS: [&str; 6] =
    ["__module__", "__name__", "__qualname__", "__doc__", "__annotate__", "__type_params__"];

/// `_convert`: for each root comparison, the comparisons `total_ordering` derives from it.
const CONVERT: [(&str, [(&str, &str); 3]); 4] = [
    ("__lt__", [("__gt__", "_gt_from_lt"), ("__le__", "_le_from_lt"), ("__ge__", "_ge_from_lt")]),
    ("__le__", [("__ge__", "_ge_from_le"), ("__lt__", "_lt_from_le"), ("__gt__", "_gt_from_le")]),
    ("__gt__", [("__lt__", "_lt_from_gt"), ("__ge__", "_ge_from_gt"), ("__le__", "_le_from_gt")]),
    ("__ge__", [("__le__", "_le_from_ge"), ("__gt__", "_gt_from_ge"), ("__lt__", "_lt_from_ge")]),
];

/// `_CacheInfo`'s fields.
const CACHE_INFO: [&str; 4] = ["hits", "misses", "maxsize", "currsize"];

/// Builds `functools` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    let assignments = strs(vm, &WRAPPER_ASSIGNMENTS)?;
    bind(vm, namespace, "WRAPPER_ASSIGNMENTS", assignments)?;
    let updates = strs(vm, &["__dict__"])?;
    bind(vm, namespace, "WRAPPER_UPDATES", updates)?;
    // _initial_missing = sentinel('_initial_missing')
    let sentinel = builtin(vm, "sentinel")?;
    let name = string::from_str(&mut vm.rt, "_initial_missing")?;
    let missing = call(vm, sentinel, &[name])?;
    bind(vm, namespace, "_initial_missing", missing)?;
    // _NOT_FOUND = object()
    let object = builtin(vm, "object")?;
    let not_found = call(vm, object, &[])?;
    bind(vm, namespace, "_NOT_FOUND", not_found)?;
    members::instantiate(vm, target, &members::FUNCTOOLS_)?;
    // _convert = frozendict({...}): the pairs' functions are the members, read by name
    let table = dict::new(&mut vm.rt)?;
    let entries = objects::Gc::<dict::Dict>::exact(table).expect("a new dict");
    for (root, derived) in CONVERT {
        let pairs = objects::list::from_slice(&mut vm.rt, &[])?;
        let list = objects::Gc::<objects::list::List>::exact(pairs).expect("a new list");
        for (opname, function) in derived {
            let opname = string::from_str(&mut vm.rt, opname)?;
            let function = lookup(vm, namespace, function)?.expect("a member");
            let pair = tuple::from_slice(&mut vm.rt, &[opname, function])?;
            objects::list::append(&mut vm.rt, list, pair)?;
        }
        let root = string::from_str(&mut vm.rt, root)?;
        dict::setitem(&mut vm.rt, entries, root, pairs)?;
    }
    let frozendict = builtin(vm, "frozendict")?;
    let convert = call(vm, frozendict, &[table])?;
    bind(vm, namespace, "_convert", convert)?;
    let native = import(vm, "_functools")?;
    // from _functools import cmp_to_key; ... partial, Placeholder, _PlaceholderType
    for name in ["cmp_to_key", "partial", "Placeholder", "_PlaceholderType"] {
        let value = attr(vm, native, name)?;
        bind(vm, namespace, name, value)?;
    }
    // _CacheInfo = namedtuple("CacheInfo", ("hits", "misses", "maxsize", "currsize")), made
    // with this module as its `__module__`, as the source's call finds it from its frame
    let namedtuple = lookup(vm, namespace, "namedtuple")?.expect("imported by the members");
    let typename = string::from_str(&mut vm.rt, "CacheInfo")?;
    let fields = strs(vm, &CACHE_INFO)?;
    let module = string::from_str(&mut vm.rt, "functools")?;
    let keyword = string::from_str(&mut vm.rt, "module")?;
    let kwnames = tuple::from_slice(&mut vm.rt, &[keyword])?;
    let cache_info = objects::call::call(&mut vm.rt, namedtuple, &[typename, fields, module], kwnames)?;
    bind(vm, namespace, "_CacheInfo", cache_info)?;
    for name in ["_lru_cache_wrapper", "reduce"] {
        let value = attr(vm, native, name)?;
        bind(vm, namespace, name, value)?;
    }
    Ok(())
}

/// A tuple of the strings `items`.
fn strs(vm: &mut VmThread, items: &[&str]) -> PyResult<Value> {
    let items = str_list(vm, items)?;
    let tuple_type = builtin(vm, "tuple")?;
    call(vm, tuple_type, &[items.value(&vm.rt)])
}
