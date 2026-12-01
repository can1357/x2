//! `copyreg`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.21; ADR 0217).
//!
//! The functions are the members file `copyreg_/members.py`; `__all__`, the tables
//! (`dispatch_table`, the extension registries), `_HEAPTYPE`, `_new_type` and the source's
//! three `pickle(...)` registrations (`complex`, the union type, `super`, in its order, through
//! the module's own `pickle`) run in Rust.

use objects::{PyResult, dict};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, builtin, call, lookup, members, reserve, str_list};

/// The `copyreg` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "copyreg",
    doc: Some("Helper to provide extensibility for pickle.\n\nThis is only useful to add pickle support for extension types defined in\nC, not for instances of user-defined classes.\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 20] = [
    "__all__",
    "dispatch_table",
    "pickle",
    "constructor",
    "pickle_complex",
    "pickle_union",
    "pickle_super",
    "_reconstructor",
    "_HEAPTYPE",
    "_new_type",
    "_reduce_ex",
    "__newobj__",
    "__newobj_ex__",
    "_slotnames",
    "_extension_registry",
    "_inverted_registry",
    "_extension_cache",
    "add_extension",
    "remove_extension",
    "clear_extension_cache",
];

/// `__all__`.
const ALL: [&str; 5] = [
    "pickle",
    "constructor",
    "add_extension",
    "remove_extension",
    "clear_extension_cache",
];

/// Builds `copyreg` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    for name in ["dispatch_table", "_extension_registry", "_inverted_registry", "_extension_cache"] {
        let table = dict::new(&mut vm.rt)?;
        bind(vm, namespace, name, table)?;
    }
    // _HEAPTYPE = 1<<9; _new_type = type(int.__new__)
    bind(vm, namespace, "_HEAPTYPE", Value::int(1 << 9).expect("a small int"))?;
    let int_type = builtin(vm, "int")?;
    let new = attr(vm, int_type, "__new__")?;
    let new_type = vm.rt.type_of(new).value(&vm.rt);
    bind(vm, namespace, "_new_type", new_type)?;
    members::instantiate(vm, target, &members::COPYREG_)?;
    let pickle = lookup(vm, namespace, "pickle")?.expect("a member");
    // pickle(complex, pickle_complex, complex)
    let complex = builtin(vm, "complex")?;
    let pickle_complex = lookup(vm, namespace, "pickle_complex")?.expect("a member");
    call(vm, pickle, &[complex, pickle_complex, complex])?;
    // pickle(type(int | str), pickle_union)
    let str_type = builtin(vm, "str")?;
    let union = objects::number::binary_op(&mut vm.rt, objects::number::BinOp::Or, int_type, str_type)?;
    let union = vm.rt.type_of(union).value(&vm.rt);
    let pickle_union = lookup(vm, namespace, "pickle_union")?.expect("a member");
    call(vm, pickle, &[union, pickle_union])?;
    // pickle(super, pickle_super)
    let super_type = builtin(vm, "super")?;
    let pickle_super = lookup(vm, namespace, "pickle_super")?.expect("a member");
    call(vm, pickle, &[super_type, pickle_super])?;
    Ok(())
}
