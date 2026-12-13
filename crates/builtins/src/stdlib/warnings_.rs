//! `warnings`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): `import sys`,
//! `__all__`, the re-exports from `_py_warnings` and `_warnings`, `_Lock` (in
//! `warnings_/members.py`), `_lock`, `_set_module(sys.modules[__name__])` and
//! `_processoptions(sys.warnoptions)` run in Rust in the source's order. Blocking `_warnings`
//! in `sys.modules` falls back to `warnings.py` (`LibraryPort::natives`).

use objects::PyResult;
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, lookup, members, module_name, reserve, str_list};

/// The `warnings` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "warnings",
    doc: None,
    imports: &[],
    natives: &["_warnings"],
    exec,
};

/// The module's names in the order the source binds them (excluding `_warnings_defaults` and
/// `_setup_defaults`, which the source deletes).
const ORDER: [&str; 48] = [
    "sys",
    "__all__",
    "WarningMessage",
    "_DEPRECATED_MSG",
    "_OptionError",
    "_add_filter",
    "_deprecated",
    "_filters_mutated",
    "_filters_mutated_lock_held",
    "_filters_version",
    "_formatwarning_orig",
    "_formatwarnmsg",
    "_formatwarnmsg_impl",
    "_get_context",
    "_get_filters",
    "_getaction",
    "_getcategory",
    "_is_filename_to_skip",
    "_is_internal_filename",
    "_is_internal_frame",
    "_lock",
    "_new_context",
    "_next_external_frame",
    "_processoptions",
    "_set_context",
    "_set_module",
    "_setoption",
    "_showwarning_orig",
    "_showwarnmsg",
    "_showwarnmsg_impl",
    "_use_context",
    "_warn_unawaited_coroutine",
    "_warnings_context",
    "catch_warnings",
    "defaultaction",
    "deprecated",
    "filters",
    "filterwarnings",
    "formatwarning",
    "onceregistry",
    "resetwarnings",
    "showwarning",
    "simplefilter",
    "warn",
    "warn_explicit",
    "_acquire_lock",
    "_release_lock",
    "_Lock",
];

/// `__all__`.
const ALL: [&str; 9] = [
    "warn",
    "warn_explicit",
    "showwarning",
    "formatwarning",
    "filterwarnings",
    "simplefilter",
    "resetwarnings",
    "catch_warnings",
    "deprecated",
];

/// The names copied from `_py_warnings` that stay bound (all except `_setup_defaults`).
const FROM_PY_WARNINGS: [&str; 43] = [
    "WarningMessage",
    "_DEPRECATED_MSG",
    "_OptionError",
    "_add_filter",
    "_deprecated",
    "_filters_mutated",
    "_filters_mutated_lock_held",
    "_filters_version",
    "_formatwarning_orig",
    "_formatwarnmsg",
    "_formatwarnmsg_impl",
    "_get_context",
    "_get_filters",
    "_getaction",
    "_getcategory",
    "_is_filename_to_skip",
    "_is_internal_filename",
    "_is_internal_frame",
    "_lock",
    "_new_context",
    "_next_external_frame",
    "_processoptions",
    "_set_context",
    "_set_module",
    "_setoption",
    "_showwarning_orig",
    "_showwarnmsg",
    "_showwarnmsg_impl",
    "_use_context",
    "_warn_unawaited_coroutine",
    "_warnings_context",
    "catch_warnings",
    "defaultaction",
    "deprecated",
    "filters",
    "filterwarnings",
    "formatwarning",
    "onceregistry",
    "resetwarnings",
    "showwarning",
    "simplefilter",
    "warn",
    "warn_explicit",
];

/// The names imported from `_warnings`: `(attribute in _warnings, binding in warnings)`.
const FROM_NATIVE: [(&str, &str); 9] = [
    ("_acquire_lock", "_acquire_lock"),
    ("_defaultaction", "defaultaction"),
    ("_filters_mutated_lock_held", "_filters_mutated_lock_held"),
    ("_onceregistry", "onceregistry"),
    ("_release_lock", "_release_lock"),
    ("_warnings_context", "_warnings_context"),
    ("filters", "filters"),
    ("warn", "warn"),
    ("warn_explicit", "warn_explicit"),
];

/// Builds `warnings` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let sys = import(vm, "sys")?;
    bind(vm, namespace, "sys", sys)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    let py_warnings = import(vm, "_py_warnings")?;
    for name in FROM_PY_WARNINGS {
        let value = attr(vm, py_warnings, name)?;
        bind(vm, namespace, name, value)?;
    }
    let native = import(vm, "_warnings")?;
    for (source, destination) in FROM_NATIVE {
        let value = attr(vm, native, source)?;
        bind(vm, namespace, destination, value)?;
    }
    members::instantiate(vm, target, &members::WARNINGS_)?;
    let lock_class = lookup(vm, namespace, "_Lock")?.expect("a member");
    let lock = call(vm, lock_class, &[])?;
    bind(vm, namespace, "_lock", lock)?;
    // _set_module(sys.modules[__name__]); _processoptions(sys.warnoptions)
    let set_module = lookup(vm, namespace, "_set_module")?.expect("bound above");
    let modules = attr(vm, sys, "modules")?;
    let name = module_name(vm, namespace)?;
    let module = objects::container::getitem(&mut vm.rt, modules, name)?;
    call(vm, set_module, &[module])?;
    let process_options = lookup(vm, namespace, "_processoptions")?.expect("bound above");
    let warnoptions = attr(vm, sys, "warnoptions")?;
    call(vm, process_options, &[warnoptions])?;
    Ok(())
}
