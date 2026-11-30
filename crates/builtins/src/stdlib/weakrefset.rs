//! `_weakrefset`: the port of the pinned library's `_weakrefset.py` (ADR 0217).
//!
//! The module binds `ref` (`_weakref.ref`) and `GenericAlias` (the native
//! `types.GenericAlias`, without importing `types`) and builds `WeakSet` from its upstream
//! class statement, precompiled (`weakrefset/members.py`): the class keeps every behaviour of
//! the source, its generator `__iter__` and the generator arguments its set operations pass to
//! `set` methods included. What the port removes is the import cost: no source file to load and
//! no `types` import, which `threading` (`_dangling = WeakSet()`) and `weakref` pay for.

use objects::{Gc, PyResult, intern, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::members;
use super::threading::{bind, import, read};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "_weakrefset",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// Builds `_weakrefset` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    // `from _weakref import ref`
    let weakref = import(vm, "_weakref")?;
    let reference = read(&mut vm.rt, weakref, "ref")?;
    bind(vm, target, "ref", reference)?;
    // `from types import GenericAlias`: the native type `types` re-exports.
    let alias = vm
        .registered_type(&crate::generics::GENERIC_ALIAS)
        .expect("types.GenericAlias is installed with the builtins")
        .value(&vm.rt);
    bind(vm, target, "GenericAlias", alias)?;
    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    let name = intern::intern_str(&mut vm.rt, "WeakSet")?;
    list::append(&mut vm.rt, items, name)?;
    bind(vm, target, "__all__", all)?;
    members::instantiate(vm, target, &members::WEAKREFSET)
}
