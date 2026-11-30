//! `collections`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.2; ADR 0217).
//!
//! The source's imports (the lazy `copy` and `heapq` ones included) and every function and
//! class it keeps are the members file `collections_/members.py`; `__all__`, the
//! `collections.abc` alias and the imports from `_collections` (`deque`, registered as a
//! `MutableSequence`, `_deque_iterator`, `defaultdict`, `OrderedDict`, `_tuplegetter`,
//! `_count_elements`) run in Rust. The source's Python `OrderedDict` and `_count_elements`,
//! which the `_collections` imports replace before the import ends, are not made; their names
//! keep the source's positions in the namespace.

use objects::PyResult;
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, lookup, members, reserve, str_list};

/// The `collections` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "collections",
    doc: Some("This module implements specialized container datatypes providing\nalternatives to Python's general purpose built-in containers, dict,\nlist, set, and tuple.\n\n* namedtuple   factory function for creating tuple subclasses with named fields\n* deque        list-like container with fast appends and pops on either end\n* ChainMap     dict-like class for creating a single view of multiple mappings\n* Counter      dict subclass for counting hashable objects\n* OrderedDict  dict subclass that remembers the order entries were added\n* defaultdict  dict subclass that calls a factory function to supply missing values\n* UserDict     wrapper around dictionary objects for easier dict subclassing\n* UserList     wrapper around list objects for easier list subclassing\n* UserString   wrapper around string objects for easier string subclassing\n\n"),
    imports: &[],
    natives: &["_collections"],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 30] = [
    "__all__",
    "_collections_abc",
    "_sys",
    "abc",
    "_copy",
    "_nlargest",
    "_chain",
    "_repeat",
    "_starmap",
    "_iskeyword",
    "_eq",
    "_itemgetter",
    "_recursive_repr",
    "_proxy",
    "deque",
    "_deque_iterator",
    "defaultdict",
    "_OrderedDictKeysView",
    "_OrderedDictItemsView",
    "_OrderedDictValuesView",
    "_Link",
    "OrderedDict",
    "_tuplegetter",
    "namedtuple",
    "_count_elements",
    "Counter",
    "ChainMap",
    "UserDict",
    "UserList",
    "UserString",
];

/// `__all__`.
const ALL: [&str; 9] = [
    "ChainMap",
    "Counter",
    "OrderedDict",
    "UserDict",
    "UserList",
    "UserString",
    "defaultdict",
    "deque",
    "namedtuple",
];

/// Builds `collections` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::COLLECTIONS_)?;
    // _sys.modules['collections.abc'] = _collections_abc; abc = _collections_abc
    let abc = lookup(vm, namespace, "_collections_abc")?.expect("imported by the members");
    let sys = lookup(vm, namespace, "_sys")?.expect("imported by the members");
    let modules = attr(vm, sys, "modules")?;
    let key = objects::string::from_str(&mut vm.rt, "collections.abc")?;
    objects::container::setitem(&mut vm.rt, modules, key, abc)?;
    bind(vm, namespace, "abc", abc)?;
    let native = import(vm, "_collections")?;
    // from _collections import deque; _collections_abc.MutableSequence.register(deque)
    let deque = attr(vm, native, "deque")?;
    bind(vm, namespace, "deque", deque)?;
    let mutable_sequence = attr(vm, abc, "MutableSequence")?;
    let register = attr(vm, mutable_sequence, "register")?;
    call(vm, register, &[deque])?;
    for name in ["_deque_iterator", "defaultdict", "OrderedDict", "_tuplegetter", "_count_elements"] {
        let value = attr(vm, native, name)?;
        bind(vm, namespace, name, value)?;
    }
    Ok(())
}
