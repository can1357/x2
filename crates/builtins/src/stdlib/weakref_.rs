//! `weakref`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.21; ADR 0217).
//!
//! The source's imports and classes (`WeakMethod`, `WeakValueDictionary`, `KeyedRef`,
//! `WeakKeyDictionary`, `finalize`) are the members file `weakref_/members.py`; `ProxyTypes`,
//! `__all__` and the registration of `WeakSet` as a `MutableSet` run in Rust.

use objects::{PyResult, tuple};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, lookup, members, reserve, str_list};

/// The `weakref` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "weakref",
    doc: Some("Weak reference support for Python.\n\nThis module is an implementation of PEP 205:\n\nhttps://peps.python.org/pep-0205/\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 19] = [
    "getweakrefcount",
    "getweakrefs",
    "ref",
    "proxy",
    "CallableProxyType",
    "ProxyType",
    "ReferenceType",
    "_remove_dead_weakref",
    "WeakSet",
    "_collections_abc",
    "sys",
    "itertools",
    "ProxyTypes",
    "__all__",
    "WeakMethod",
    "WeakValueDictionary",
    "KeyedRef",
    "WeakKeyDictionary",
    "finalize",
];

/// `__all__`.
const ALL: [&str; 13] = [
    "ref",
    "proxy",
    "getweakrefcount",
    "getweakrefs",
    "WeakKeyDictionary",
    "ReferenceType",
    "ProxyType",
    "CallableProxyType",
    "ProxyTypes",
    "WeakValueDictionary",
    "WeakSet",
    "WeakMethod",
    "finalize",
];

/// Builds `weakref` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::WEAKREF_)?;
    // ProxyTypes = (ProxyType, CallableProxyType)
    let proxy = lookup(vm, namespace, "ProxyType")?.expect("imported by the members");
    let callable = lookup(vm, namespace, "CallableProxyType")?.expect("imported by the members");
    let types = tuple::from_slice(&mut vm.rt, &[proxy, callable])?;
    bind(vm, namespace, "ProxyTypes", types)?;
    // _collections_abc.MutableSet.register(WeakSet)
    let abc = lookup(vm, namespace, "_collections_abc")?.expect("imported by the members");
    let weak_set = lookup(vm, namespace, "WeakSet")?.expect("imported by the members");
    let mutable_set = attr(vm, abc, "MutableSet")?;
    let register = attr(vm, mutable_set, "register")?;
    call(vm, register, &[weak_set])?;
    Ok(())
}
