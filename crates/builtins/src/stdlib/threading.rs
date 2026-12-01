//! `threading`: the port of the pinned library's `threading.py` (ADR 0217, roadmap 3.14).
//!
//! The module body's statements run here, in upstream order, binding `_thread`'s objects;
//! every function and class is the upstream source, precompiled (`threading/members.py`).
//! `Condition`, `Semaphore`, `BoundedSemaphore` and `Event` among them run faster traced as
//! Python (their `with` blocks, lock calls and bound lock methods inlined) than they ran as
//! natives, which called the locks and each other through the protocol.

use abi::Value;
use objects::number::{self, BinOp};
use objects::{Exc, Gc, PyResult, Rt, attribute, call, dict, intern, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "threading",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// `threading.__doc__`.
const DOC: &str = "Thread module emulating a subset of Java's threading model.";

/// The module's names in the order its source binds them; [`exec`] leaves the namespace in
/// this order after the names the import system set.
const ORDER: &[&str] = &[
    "_os",
    "_sys",
    "_contextvars",
    "_time",
    "WeakSet",
    "_count",
    "_deque",
    "__all__",
    "_start_joinable_thread",
    "_daemon_threads_allowed",
    "_allocate_lock",
    "_LockType",
    "_thread_shutdown",
    "_make_thread_handle",
    "_ThreadHandle",
    "get_ident",
    "_get_main_thread_ident",
    "_is_main_interpreter",
    "get_native_id",
    "_HAVE_THREAD_NATIVE_ID",
    "_set_name",
    "ThreadError",
    "_CRLock",
    "TIMEOUT_MAX",
    "local",
    "_profile_hook",
    "_trace_hook",
    "setprofile",
    "setprofile_all_threads",
    "getprofile",
    "settrace",
    "settrace_all_threads",
    "gettrace",
    "Lock",
    "RLock",
    "_RLock",
    "_PyRLock",
    "Condition",
    "Semaphore",
    "BoundedSemaphore",
    "Event",
    "Barrier",
    "BrokenBarrierError",
    "serialize_iterator",
    "synchronized_iterator",
    "concurrent_tee",
    "_concurrent_tee",
    "_counter",
    "_newname",
    "_active_limbo_lock",
    "_active",
    "_limbo",
    "_dangling",
    "Thread",
    "excepthook",
    "ExceptHookArgs",
    "__excepthook__",
    "_make_invoke_excepthook",
    "Timer",
    "_MainThread",
    "_thread_local_info",
    "_DeleteDummyThreadOnDel",
    "_DummyThread",
    "current_thread",
    "currentThread",
    "active_count",
    "activeCount",
    "_enumerate",
    "enumerate",
    "_threading_atexits",
    "_SHUTTING_DOWN",
    "_register_atexit",
    "stack_size",
    "_main_thread",
    "_shutdown",
    "main_thread",
    "_after_fork",
];

/// `__all__` before `get_native_id` is appended.
const ALL: &[&str] = &[
    "get_ident",
    "active_count",
    "Condition",
    "current_thread",
    "enumerate",
    "main_thread",
    "TIMEOUT_MAX",
    "Event",
    "Lock",
    "RLock",
    "Semaphore",
    "BoundedSemaphore",
    "Thread",
    "Barrier",
    "BrokenBarrierError",
    "Timer",
    "ThreadError",
    "setprofile",
    "settrace",
    "local",
    "stack_size",
    "excepthook",
    "ExceptHookArgs",
    "gettrace",
    "getprofile",
    "serialize_iterator",
    "synchronized_iterator",
    "concurrent_tee",
    "setprofile_all_threads",
    "settrace_all_threads",
];

/// `a OP b`.
pub(crate) fn arithmetic(rt: &mut Rt, a: Value, op: BinOp, b: Value) -> PyResult<Value> {
    number::binary_op(rt, op, a, b)
}

/// The small int `value`.
pub(crate) fn small(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

// ── the module ─────────────────────────────────────────────────────────────────────────

/// `module.name` of an imported module, for the module body's `from ... import ...` and
/// `_thread.x` reads.
pub(crate) fn read(rt: &mut Rt, module: Value, name: &str) -> PyResult<Value> {
    let key = intern::intern_str(rt, name)?;
    attribute::getattr(rt, module, key)
}

/// `module.name`, or `None` when the module lacks it (an `AttributeError`).
fn read_optional(rt: &mut Rt, module: Value, name: &str) -> PyResult<Option<Value>> {
    match read(rt, module, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// Imports the module `name` (dotted names return the submodule).
pub(crate) fn import(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    let key = intern::intern_str(&mut vm.rt, name)?;
    vm::import::import_module(vm, key)
}

/// `from module import name`, or `None` where the source's `except ImportError` takes over:
/// the module cannot be imported (missing, or blocked as `sys.modules[module] = None`) or has
/// no such name.
pub(crate) fn from_import(vm: &mut VmThread, module: &str, name: &str) -> PyResult<Option<Value>> {
    let module = match import(vm, module) {
        Ok(module) => module,
        Err(_) if vm.rt.catch(Exc::ImportError) => return Ok(None),
        Err(raised) => return Err(raised),
    };
    match read(&mut vm.rt, module, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if vm.rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `namespace[name] = value`.
pub(crate) fn bind(vm: &mut VmThread, target: &PortModule<'_>, name: &str, value: Value) -> PyResult<()> {
    let key = intern::intern_str(&mut vm.rt, name)?;
    dict::setitem(&mut vm.rt, target.namespace, key, value)
}

/// `namespace[name]`.
fn lookup(vm: &mut VmThread, target: &PortModule<'_>, name: &str) -> PyResult<Value> {
    let key = intern::intern_str(&mut vm.rt, name)?;
    match dict::lookup(&mut vm.rt, target.namespace, key)? {
        Some(value) => Ok(value),
        None => Err(vm.rt.raise(Exc::NameError, format!("name '{name}' is not defined"))),
    }
}

/// Calls the module global `name` with `args`.
fn call_global(vm: &mut VmThread, target: &PortModule<'_>, name: &str, args: &[Value]) -> PyResult<Value> {
    let function = lookup(vm, target, name)?;
    call::call(&mut vm.rt, function, args, Value::NONE)
}

/// Leaves the namespace in source order: the names the port did not bind (the import
/// system's, and those a reload keeps) first as they were, then `order`.
pub(crate) fn reorder(vm: &mut VmThread, target: &PortModule<'_>, order: &[&str]) -> PyResult<()> {
    let namespace = target.namespace;
    let mut ordered = Vec::with_capacity(order.len());
    for name in order {
        let key = intern::intern_str(&mut vm.rt, name)?;
        if let Some(value) = dict::lookup(&mut vm.rt, namespace, key)? {
            ordered.push((key, value));
            dict::delitem(&mut vm.rt, namespace, key)?;
        }
    }
    for (key, value) in ordered {
        dict::setitem(&mut vm.rt, namespace, key, value)?;
    }
    Ok(())
}

/// Builds `threading` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let os = import(vm, "os")?;
    bind(vm, target, "_os", os)?;
    let sys = import(vm, "sys")?;
    bind(vm, target, "_sys", sys)?;
    let thread_module = import(vm, "_thread")?;
    let contextvars = import(vm, "_contextvars")?;
    bind(vm, target, "_contextvars", contextvars)?;
    let time = import(vm, "time")?;
    let monotonic = read(&mut vm.rt, time, "monotonic")?;
    bind(vm, target, "_time", monotonic)?;
    let weakrefset = import(vm, "_weakrefset")?;
    let weakset = read(&mut vm.rt, weakrefset, "WeakSet")?;
    bind(vm, target, "WeakSet", weakset)?;
    let itertools = import(vm, "itertools")?;
    let count = read(&mut vm.rt, itertools, "count")?;
    bind(vm, target, "_count", count)?;
    // try: from _collections import deque as _deque
    // except ImportError: from collections import deque as _deque
    let deque = match from_import(vm, "_collections", "deque")? {
        Some(deque) => deque,
        None => {
            let collections = import(vm, "collections")?;
            read(&mut vm.rt, collections, "deque")?
        }
    };
    bind(vm, target, "_deque", deque)?;

    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    for name in ALL {
        let name = intern::intern_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, items, name)?;
    }
    bind(vm, target, "__all__", all)?;

    for (name, attribute) in [
        ("_start_joinable_thread", "start_joinable_thread"),
        ("_daemon_threads_allowed", "daemon_threads_allowed"),
        ("_allocate_lock", "allocate_lock"),
        ("_LockType", "LockType"),
        ("_thread_shutdown", "_shutdown"),
        ("_make_thread_handle", "_make_thread_handle"),
        ("_ThreadHandle", "_ThreadHandle"),
        ("get_ident", "get_ident"),
        ("_get_main_thread_ident", "_get_main_thread_ident"),
        ("_is_main_interpreter", "_is_main_interpreter"),
    ] {
        let value = read(&mut vm.rt, thread_module, attribute)?;
        bind(vm, target, name, value)?;
    }
    match read_optional(&mut vm.rt, thread_module, "get_native_id")? {
        Some(get_native_id) => {
            bind(vm, target, "get_native_id", get_native_id)?;
            bind(vm, target, "_HAVE_THREAD_NATIVE_ID", Value::TRUE)?;
            let name = intern::intern_str(&mut vm.rt, "get_native_id")?;
            list::append(&mut vm.rt, items, name)?;
        }
        None => bind(vm, target, "_HAVE_THREAD_NATIVE_ID", Value::FALSE)?,
    }
    let set_name = read_optional(&mut vm.rt, thread_module, "set_name")?.unwrap_or(Value::NONE);
    bind(vm, target, "_set_name", set_name)?;
    let error = read(&mut vm.rt, thread_module, "error")?;
    bind(vm, target, "ThreadError", error)?;
    // x2's `_thread` always has `RLock`: `_CRLock` is never `None`.
    let rlock = read(&mut vm.rt, thread_module, "RLock")?;
    bind(vm, target, "_CRLock", rlock)?;
    let timeout_max = read(&mut vm.rt, thread_module, "TIMEOUT_MAX")?;
    bind(vm, target, "TIMEOUT_MAX", timeout_max)?;
    // try: from _thread import _local as local
    // except ImportError: from _threading_local import local
    let local = match read_optional(&mut vm.rt, thread_module, "_local")? {
        Some(local) => local,
        None => {
            let fallback = import(vm, "_threading_local")?;
            read(&mut vm.rt, fallback, "local")?
        }
    };
    bind(vm, target, "local", local)?;
    bind(vm, target, "_profile_hook", Value::NONE)?;
    bind(vm, target, "_trace_hook", Value::NONE)?;
    let lock_type = read(&mut vm.rt, thread_module, "LockType")?;
    bind(vm, target, "Lock", lock_type)?;

    // `_active_limbo_lock = RLock()` (that is `_CRLock()`) and `_active = {}` come before the
    // members: `_DeleteDummyThreadOnDel.__del__` takes both as defaults.
    let limbo_lock = call::call(&mut vm.rt, rlock, &[], Value::NONE)?;
    bind(vm, target, "_active_limbo_lock", limbo_lock)?;
    let active = dict::new(&mut vm.rt)?;
    bind(vm, target, "_active", active)?;

    // Every function and class that stays Python, at its upstream line.
    members::instantiate(vm, target, &members::THREADING)?;

    let py_rlock = lookup(vm, target, "_RLock")?;
    bind(vm, target, "_PyRLock", py_rlock)?;
    let counter = call::call(&mut vm.rt, count, &[small(1)], Value::NONE)?;
    let next = read(&mut vm.rt, counter, "__next__")?;
    bind(vm, target, "_counter", next)?;
    let limbo = dict::new(&mut vm.rt)?;
    bind(vm, target, "_limbo", limbo)?;
    let dangling = call::call(&mut vm.rt, weakset, &[], Value::NONE)?;
    bind(vm, target, "_dangling", dangling)?;

    // `from _thread import _excepthook as excepthook, _ExceptHookArgs as ExceptHookArgs`.
    let excepthook = read(&mut vm.rt, thread_module, "_excepthook")?;
    bind(vm, target, "excepthook", excepthook)?;
    let args = read(&mut vm.rt, thread_module, "_ExceptHookArgs")?;
    bind(vm, target, "ExceptHookArgs", args)?;
    // Original value of threading.excepthook.
    bind(vm, target, "__excepthook__", excepthook)?;

    let info = call::call(&mut vm.rt, local, &[], Value::NONE)?;
    bind(vm, target, "_thread_local_info", info)?;
    let atexits = list::from_slice(&mut vm.rt, &[])?;
    bind(vm, target, "_threading_atexits", atexits)?;
    bind(vm, target, "_SHUTTING_DOWN", Value::FALSE)?;
    let stack_size = read(&mut vm.rt, thread_module, "stack_size")?;
    bind(vm, target, "stack_size", stack_size)?;
    // Create the main thread object, and make it available for the interpreter (Py_Main)
    // as threading._shutdown.
    let main_thread = call_global(vm, target, "_MainThread", &[])?;
    bind(vm, target, "_main_thread", main_thread)?;

    reorder(vm, target, ORDER)?;

    if let Some(register) = read_optional(&mut vm.rt, os, "register_at_fork")? {
        let after_fork = lookup(vm, target, "_after_fork")?;
        let keyword = intern::intern_str(&mut vm.rt, "after_in_child")?;
        let names = objects::tuple::from_slice(&mut vm.rt, &[keyword])?;
        call::call(&mut vm.rt, register, &[after_fork], names)?;
    }
    Ok(())
}
