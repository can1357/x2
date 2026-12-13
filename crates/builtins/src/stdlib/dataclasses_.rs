//! `dataclasses`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): the
//! imports (the lazy `copy` and `re` imports stay lazy, from the members), `__all__`, the
//! sentinels `MISSING` and `KW_ONLY` (which `field`'s and `_FuncBuilder`'s defaults hold),
//! `_EMPTY_METADATA`, the attribute names, `_MODULE_IDENTIFIER_RE`, `_ATOMIC_TYPES` and
//! `_ANY_MARKER` are bound in Rust before the members; `_HAS_DEFAULT_FACTORY`, the `_FIELD*`
//! markers, `_hash_action` and `_auto_docstring`, made of member classes and functions, after.
//! Every function and class is the source's, in `dataclasses_/members.py`. The sentinels get
//! `__module__ = 'dataclasses'`, which the source's frame gives them.

use objects::{PyResult, dict, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, builtin, call, import, lookup, members, module_name, reserve, str_list};

/// The `dataclasses` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "dataclasses",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 69] = [
    "sys",
    "types",
    "keyword",
    "itertools",
    "annotationlib",
    "abc",
    "recursive_repr",
    "copy",
    "re",
    "__all__",
    "FrozenInstanceError",
    "_HAS_DEFAULT_FACTORY_CLASS",
    "_HAS_DEFAULT_FACTORY",
    "MISSING",
    "KW_ONLY",
    "_EMPTY_METADATA",
    "_FIELD_BASE",
    "_FIELD",
    "_FIELD_CLASSVAR",
    "_FIELD_INITVAR",
    "_FIELDS",
    "_PARAMS",
    "_POST_INIT_NAME",
    "_MODULE_IDENTIFIER_RE",
    "_ATOMIC_TYPES",
    "_ANY_MARKER",
    "InitVar",
    "Field",
    "_DataclassParams",
    "field",
    "_fields_in_init_order",
    "_tuple_str",
    "_FuncBuilder",
    "_make_annotate_function",
    "_field_assign",
    "_field_init",
    "_init_param",
    "_init_fn",
    "_frozen_set_del_attr",
    "_is_classvar",
    "_is_initvar",
    "_is_kw_only",
    "_get_type_from_annotation",
    "_get_field",
    "_set_new_attribute",
    "_hash_set_none",
    "_hash_add",
    "_hash_exception",
    "_hash_action",
    "_AutoDocstring",
    "_auto_docstring",
    "_process_class",
    "_dataclass_getstate",
    "_dataclass_setstate",
    "_get_slots",
    "_update_func_cell_for__class__",
    "_create_slots",
    "_add_slots",
    "dataclass",
    "fields",
    "_is_dataclass_instance",
    "is_dataclass",
    "asdict",
    "_asdict_inner",
    "astuple",
    "_astuple_inner",
    "make_dataclass",
    "replace",
    "_replace",
];

/// `__all__`.
const ALL: [&str; 13] = [
    "dataclass",
    "field",
    "Field",
    "FrozenInstanceError",
    "InitVar",
    "KW_ONLY",
    "MISSING",
    "fields",
    "asdict",
    "astuple",
    "make_dataclass",
    "replace",
    "is_dataclass",
];

/// `_ATOMIC_TYPES`' members in the source's order: `types.X` or a builtin.
const ATOMIC_TYPES: [&str; 15] = [
    "types.NoneType", "bool", "int", "float", "str", "complex", "bytes", "types.EllipsisType",
    "types.NotImplementedType", "types.CodeType", "types.BuiltinFunctionType", "types.FunctionType", "type",
    "range", "property",
];

/// `_hash_action`: `(unsafe_hash, eq, frozen, has-explicit-hash)` → the member function that
/// acts, or none.
const HASH_ACTION: [([bool; 4], Option<&str>); 16] = [
    ([false, false, false, false], None),
    ([false, false, false, true], None),
    ([false, false, true, false], None),
    ([false, false, true, true], None),
    ([false, true, false, false], Some("_hash_set_none")),
    ([false, true, false, true], None),
    ([false, true, true, false], Some("_hash_add")),
    ([false, true, true, true], None),
    ([true, false, false, false], Some("_hash_add")),
    ([true, false, false, true], Some("_hash_exception")),
    ([true, false, true, false], Some("_hash_add")),
    ([true, false, true, true], Some("_hash_exception")),
    ([true, true, false, false], Some("_hash_add")),
    ([true, true, false, true], Some("_hash_exception")),
    ([true, true, true, false], Some("_hash_add")),
    ([true, true, true, true], Some("_hash_exception")),
];

/// Builds `dataclasses` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for name in ["sys", "types", "keyword", "itertools", "annotationlib", "abc"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    // from reprlib import recursive_repr
    let reprlib = import(vm, "reprlib")?;
    let recursive_repr = attr(vm, reprlib, "recursive_repr")?;
    bind(vm, namespace, "recursive_repr", recursive_repr)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // MISSING = sentinel("MISSING"); KW_ONLY = sentinel("KW_ONLY")
    let module = module_name(vm, namespace)?;
    let sentinel = builtin(vm, "sentinel")?;
    let module_key = objects::intern::intern_static(&mut vm.rt, "__module__")?;
    for name in ["MISSING", "KW_ONLY"] {
        let label = string::from_str(&mut vm.rt, name)?;
        let made = call(vm, sentinel, &[label])?;
        objects::attribute::setattr(&mut vm.rt, made, module_key, module)?;
        bind(vm, namespace, name, made)?;
    }
    // _EMPTY_METADATA = frozendict()
    let frozendict = builtin(vm, "frozendict")?;
    let empty = call(vm, frozendict, &[])?;
    bind(vm, namespace, "_EMPTY_METADATA", empty)?;
    for (name, value) in [("_FIELDS", "__dataclass_fields__"), ("_PARAMS", "__dataclass_params__"), ("_POST_INIT_NAME", "__post_init__")] {
        let value = string::from_str(&mut vm.rt, value)?;
        bind(vm, namespace, name, value)?;
    }
    bind(vm, namespace, "_MODULE_IDENTIFIER_RE", Value::NONE)?;
    // _ATOMIC_TYPES = frozenset({...})
    let types = lookup(vm, namespace, "types")?.expect("bound above");
    let atomic = objects::list::with_capacity(&mut vm.rt, ATOMIC_TYPES.len())?;
    for path in ATOMIC_TYPES {
        let value = match path.strip_prefix("types.") {
            Some(name) => attr(vm, types, name)?,
            None => builtin(vm, path)?,
        };
        objects::list::append(&mut vm.rt, atomic, value)?;
    }
    let frozenset = builtin(vm, "frozenset")?;
    let atomic = call(vm, frozenset, &[atomic.value(&vm.rt)])?;
    bind(vm, namespace, "_ATOMIC_TYPES", atomic)?;
    // _ANY_MARKER = object()
    let object = builtin(vm, "object")?;
    let marker = call(vm, object, &[])?;
    bind(vm, namespace, "_ANY_MARKER", marker)?;
    members::instantiate(vm, target, &members::DATACLASSES_)?;
    // _HAS_DEFAULT_FACTORY = _HAS_DEFAULT_FACTORY_CLASS()
    let factory_class = lookup(vm, namespace, "_HAS_DEFAULT_FACTORY_CLASS")?.expect("a member");
    let factory = call(vm, factory_class, &[])?;
    bind(vm, namespace, "_HAS_DEFAULT_FACTORY", factory)?;
    // _FIELD = _FIELD_BASE('_FIELD'), ...
    let field_base = lookup(vm, namespace, "_FIELD_BASE")?.expect("a member");
    for name in ["_FIELD", "_FIELD_CLASSVAR", "_FIELD_INITVAR"] {
        let label = string::from_str(&mut vm.rt, name)?;
        let marker = call(vm, field_base, &[label])?;
        bind(vm, namespace, name, marker)?;
    }
    let actions = dict::with_capacity(&mut vm.rt, HASH_ACTION.len())?;
    for (key, action) in HASH_ACTION {
        let key = key.map(Value::from_bool);
        let key = tuple::from_slice(&mut vm.rt, &key)?;
        let action = match action {
            Some(name) => lookup(vm, namespace, name)?.expect("a member"),
            None => Value::NONE,
        };
        dict::setitem(&mut vm.rt, actions, key, action)?;
    }
    bind(vm, namespace, "_hash_action", actions.value(&vm.rt))?;
    // _auto_docstring = _AutoDocstring()
    let docstring_class = lookup(vm, namespace, "_AutoDocstring")?.expect("a member");
    let docstring = call(vm, docstring_class, &[])?;
    bind(vm, namespace, "_auto_docstring", docstring)
}
