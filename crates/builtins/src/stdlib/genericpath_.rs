//! `genericpath`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The imports and `__all__` are bound in Rust; every function and the `ALL_BUT_LAST` and
//! `ALLOW_MISSING` singletons are the source's, in `genericpath_/members.py`.

use objects::PyResult;
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{bind, import, members, str_list};

/// The `genericpath` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "genericpath",
    doc: Some("\nPath operations common to more than one OS\nDo not use directly.  The OS specific modules import the appropriate\nfunctions from this module themselves.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: [&str; 17] = [
    "commonprefix",
    "exists",
    "getatime",
    "getctime",
    "getmtime",
    "getsize",
    "isdevdrive",
    "isdir",
    "isfile",
    "isjunction",
    "islink",
    "lexists",
    "samefile",
    "sameopenfile",
    "samestat",
    "ALL_BUT_LAST",
    "ALLOW_MISSING",
];

/// Builds `genericpath` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    for name in ["os", "stat"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::GENERICPATH_)
}
