//! `_py_warnings`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217): the
//! imports, `__all__`, `_wm`, `filters`, `defaultaction`, `onceregistry`, `_lock`,
//! `_filters_version`, `_use_context`, `_warnings_context` and `_DEPRECATED_MSG` (which
//! `_deprecated`'s default reads) are bound in Rust before `py_warnings_/members.py`;
//! `_global_context`, `_showwarning_orig` and `_formatwarning_orig` follow.

use objects::{PyResult, dict, list, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, call, import, lookup, members, reserve, str_list};

/// The `_py_warnings` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "_py_warnings",
    doc: Some("Python part of the warnings subsystem."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 53] = [
    "sys",
    "_contextvars",
    "_thread",
    "__all__",
    "_wm",
    "_set_module",
    "filters",
    "defaultaction",
    "onceregistry",
    "_lock",
    "_filters_version",
    "_use_context",
    "_Context",
    "_GlobalContext",
    "_global_context",
    "_warnings_context",
    "_get_context",
    "_set_context",
    "_new_context",
    "_get_filters",
    "_filters_mutated_lock_held",
    "showwarning",
    "formatwarning",
    "_showwarnmsg_impl",
    "_formatwarnmsg_impl",
    "_showwarning_orig",
    "_showwarnmsg",
    "_formatwarning_orig",
    "_formatwarnmsg",
    "filterwarnings",
    "simplefilter",
    "_filters_mutated",
    "_add_filter",
    "resetwarnings",
    "_OptionError",
    "_processoptions",
    "_setoption",
    "_getaction",
    "_getcategory",
    "_is_internal_filename",
    "_is_filename_to_skip",
    "_is_internal_frame",
    "_next_external_frame",
    "warn",
    "_match_filename",
    "warn_explicit",
    "WarningMessage",
    "catch_warnings",
    "deprecated",
    "_DEPRECATED_MSG",
    "_deprecated",
    "_warn_unawaited_coroutine",
    "_setup_defaults",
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

/// Builds `_py_warnings` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    for name in ["sys", "_contextvars", "_thread"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    bind(vm, namespace, "_wm", Value::NONE)?;
    let filters = list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "filters", filters)?;
    let defaultaction = string::from_str(&mut vm.rt, "default")?;
    bind(vm, namespace, "defaultaction", defaultaction)?;
    let onceregistry = dict::new(&mut vm.rt)?;
    bind(vm, namespace, "onceregistry", onceregistry)?;
    let thread = lookup(vm, namespace, "_thread")?.expect("bound above");
    let rlock = attr(vm, thread, "RLock")?;
    let lock = call(vm, rlock, &[])?;
    bind(vm, namespace, "_lock", lock)?;
    bind(vm, namespace, "_filters_version", Value::int(1).expect("a small int"))?;
    let sys = lookup(vm, namespace, "sys")?.expect("bound above");
    let flags = attr(vm, sys, "flags")?;
    let use_context = attr(vm, flags, "context_aware_warnings")?;
    bind(vm, namespace, "_use_context", use_context)?;
    let contextvars = lookup(vm, namespace, "_contextvars")?.expect("bound above");
    let context_var = attr(vm, contextvars, "ContextVar")?;
    let context_name = string::from_str(&mut vm.rt, "warnings_context")?;
    let warnings_context = call(vm, context_var, &[context_name])?;
    bind(vm, namespace, "_warnings_context", warnings_context)?;
    let deprecated_msg = string::from_str(
        &mut vm.rt,
        "{name!r} is deprecated and slated for removal in Python {remove}",
    )?;
    bind(vm, namespace, "_DEPRECATED_MSG", deprecated_msg)?;
    members::instantiate(vm, target, &members::PY_WARNINGS_)?;
    let global_context_class = lookup(vm, namespace, "_GlobalContext")?.expect("a member");
    let global_context = call(vm, global_context_class, &[])?;
    bind(vm, namespace, "_global_context", global_context)?;
    let showwarning = lookup(vm, namespace, "showwarning")?.expect("a member");
    bind(vm, namespace, "_showwarning_orig", showwarning)?;
    let formatwarning = lookup(vm, namespace, "formatwarning")?.expect("a member");
    bind(vm, namespace, "_formatwarning_orig", formatwarning)
}
