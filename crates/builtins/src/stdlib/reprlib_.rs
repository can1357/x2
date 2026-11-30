//! `reprlib`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.21; ADR 0217): the source's
//! imports, `recursive_repr`, `Repr` and `_possibly_sorted` are the members file
//! `reprlib_/members.py`; `__all__`, `aRepr = Repr()` and `repr = aRepr.repr` run in Rust.

use objects::PyResult;
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, lookup, members, str_list};

/// The `reprlib` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "reprlib",
    doc: Some("Redo the builtin repr() (representation) but with limits on most sizes."),
    imports: &[],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: [&str; 3] = ["Repr", "repr", "recursive_repr"];

/// Builds `reprlib` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    members::instantiate(vm, target, &members::REPRLIB_)?;
    // aRepr = Repr(); repr = aRepr.repr
    let class = lookup(vm, namespace, "Repr")?.expect("a member");
    let instance = call(vm, class, &[])?;
    bind(vm, namespace, "aRepr", instance)?;
    let method = attr(vm, instance, "repr")?;
    bind(vm, namespace, "repr", method)
}
