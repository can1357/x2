//! `asyncio`: the port of the pinned library's `asyncio/__init__.py` (ADR 0217, roadmap 3.19).
//!
//! Runs the package's star-imports and builds `__all__` in Rust in upstream order; `__getattr__`
//! (annotated, and counting its Python frame in `warnings._deprecated`) stays precompiled in
//! `package/members.py`.

use objects::compare::RichOp;
use objects::list::{self, List};
use objects::{attribute, compare, dict, intern, typeops};
use vm::VmThread;
use vm::binding::{Gc, PyResult, Value};
use vm::import::{LibraryPort, PortModule};

use super::support::{bind_name, import, lookup, read};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio",
    doc: Some("The asyncio package, tracking PEP 3156."),
    imports: &[],
    natives: &[],
    exec,
};

/// Submodules star-imported in upstream order (lines 8-24).
const STAR_IMPORTS: &[(&str, &str)] = &[
    ("base_events", "asyncio.base_events"),
    ("coroutines", "asyncio.coroutines"),
    ("events", "asyncio.events"),
    ("exceptions", "asyncio.exceptions"),
    ("futures", "asyncio.futures"),
    ("graph", "asyncio.graph"),
    ("locks", "asyncio.locks"),
    ("protocols", "asyncio.protocols"),
    ("runners", "asyncio.runners"),
    ("queues", "asyncio.queues"),
    ("streams", "asyncio.streams"),
    ("subprocess", "asyncio.subprocess"),
    ("tasks", "asyncio.tasks"),
    ("taskgroups", "asyncio.taskgroups"),
    ("timeouts", "asyncio.timeouts"),
    ("threads", "asyncio.threads"),
    ("transports", "asyncio.transports"),
];

/// Submodules concatenated into `__all__` in upstream order (lines 26-42: `threads` before `timeouts`).
const ALL_ORDER: &[&str] = &[
    "base_events",
    "coroutines",
    "events",
    "exceptions",
    "futures",
    "graph",
    "locks",
    "protocols",
    "runners",
    "queues",
    "streams",
    "subprocess",
    "tasks",
    "taskgroups",
    "threads",
    "timeouts",
    "transports",
];

/// `from .<name> import *`: imports `dotted` and copies every name listed in its `__all__`
/// into `target.namespace`, ensuring `<name>` is bound on `target.namespace` as Python does.
fn star_import(
    vm: &mut VmThread,
    target: &PortModule<'_>,
    name: &'static str,
    dotted: &'static str,
) -> PyResult<Value> {
    let module = import(vm, dotted)?;
    let mod_key = intern::intern_static(&mut vm.rt, name)?;
    if dict::lookup(&mut vm.rt, target.namespace, mod_key)?.is_none() {
        dict::setitem(&mut vm.rt, target.namespace, mod_key, module)?;
    }
    let exports = read(&mut vm.rt, module, "__all__")?;
    let iterator = objects::container::iter(&mut vm.rt, exports)?;
    while let Some(export_name) = objects::container::next(&mut vm.rt, iterator)? {
        let value = attribute::getattr(&mut vm.rt, module, export_name)?;
        dict::setitem(&mut vm.rt, target.namespace, export_name, value)?;
    }
    Ok(module)
}

/// Builds `asyncio` in the upstream order of its package `__init__.py`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let sys = import(vm, "sys")?;
    bind_name(vm, target, "sys", sys)?;

    for &(name, dotted) in STAR_IMPORTS {
        star_import(vm, target, name, dotted)?;
    }

    let all_list_val = list::from_slice(&mut vm.rt, &[])?;
    let all_list = Gc::<List>::exact(all_list_val).expect("a new list");
    for &name in ALL_ORDER {
        let sub = lookup(vm, target, name)?;
        let sub_all = read(&mut vm.rt, sub, "__all__")?;
        list::extend(&mut vm.rt, all_list, sub_all)?;
    }
    let all_tuple = typeops::sequence_tuple(&mut vm.rt, all_list_val)?;
    bind_name(vm, target, "__all__", all_tuple)?;

    let platform = read(&mut vm.rt, sys, "platform")?;
    let win32 = intern::intern_static(&mut vm.rt, "win32")?;
    let is_win32 = compare::compare_bool(&mut vm.rt, platform, win32, RichOp::Eq)?;
    let (plat_name, plat_dotted) = if is_win32 {
        ("windows_events", "asyncio.windows_events")
    } else {
        ("unix_events", "asyncio.unix_events")
    };
    let plat_mod = star_import(vm, target, plat_name, plat_dotted)?;
    let plat_all = read(&mut vm.rt, plat_mod, "__all__")?;
    list::extend(&mut vm.rt, all_list, plat_all)?;
    let all_tuple = typeops::sequence_tuple(&mut vm.rt, all_list_val)?;
    bind_name(vm, target, "__all__", all_tuple)?;

    members::instantiate(vm, target, &members::ASYNCIO__PACKAGE)
}
