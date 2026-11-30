//! `types`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The builtin types come from the native `_types` (`from _types import *`); everything the
//! source defines in Python (`new_class`, `resolve_bases`, `prepare_class`,
//! `_calculate_meta`, `get_original_bases`, `DynamicClassAttribute`, `_GeneratorWrapper`,
//! `coroutine`) is the members file `types_/members.py`, compiled at build time with the
//! source's line numbers. `__all__` is computed from the namespace as the source computes it.

use objects::dict;
use objects::string::Str;
use objects::{Gc, PyResult, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{bind, import, members};

/// The `types` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "types",
    doc: Some("\nDefine names for built-in types that aren't directly accessible as a builtin.\n"),
    imports: &[],
    natives: &["_types"],
    exec,
};

/// Builds `types` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    // from _types import *
    let source = import(vm, "_types")?;
    let source = vm::module::namespace(
        Gc::<vm::module::Module>::downcast(source).expect("_types is a module"),
    );
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        if Gc::<Str>::downcast(key).is_some_and(|name| !name.to_string().starts_with('_')) {
            dict::setitem(&mut vm.rt, namespace, key, value)?;
        }
    }
    members::instantiate(vm, target, &members::TYPES_)?;
    // __all__ = [n for n in globals() if not n.startswith('_')]  # for pydoc
    let names = list::from_slice(&mut vm.rt, &[])?;
    let entries = Gc::<list::List>::exact(names).expect("a new list");
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(namespace, &mut cursor) {
        if Gc::<Str>::downcast(key).is_some_and(|name| !name.to_string().starts_with('_')) {
            list::append(&mut vm.rt, entries, key)?;
        }
    }
    bind(vm, namespace, "__all__", names)
}
