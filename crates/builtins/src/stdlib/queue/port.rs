//! `queue`: the port of the pinned library's `queue.py` (ADR 0217, roadmap 3.14).
//!
//! The module body runs here, in upstream order, binding the objects of the native modules the
//! source imports from; every class is the upstream source, precompiled (`queue/members.py`):
//! `Queue`, `PriorityQueue` and `LifoQueue` run faster traced as Python (their `with`
//! blocks and lock calls inlined) than as natives calling `threading`'s conditions through the
//! protocol. `SimpleQueue` and `Empty` are `_queue`'s.

use abi::Value;
use objects::{Gc, PyResult, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use crate::stdlib::port::{members, reorder};
use crate::stdlib::threading::{bind, from_import, import};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "queue",
    doc: Some(DOC),
    imports: &[],
    natives: &[],
    exec,
};

/// `queue.__doc__`.
const DOC: &str = "A multi-producer, multi-consumer queue.";

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "threading",
    "types",
    "deque",
    "heappush",
    "heappop",
    "time",
    "SimpleQueue",
    "__all__",
    "Empty",
    "Full",
    "ShutDown",
    "Queue",
    "PriorityQueue",
    "LifoQueue",
    "_PySimpleQueue",
];

/// Builds `queue` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let threading = import(vm, "threading")?;
    bind(vm, target, "threading", threading)?;
    // `_PySimpleQueue`'s class body reads `types.GenericAlias`.
    let types = import(vm, "types")?;
    bind(vm, target, "types", types)?;
    // `from collections import deque` and `from heapq import ...` bind the objects of the
    // native modules those re-export, without importing them.
    let collections = import(vm, "_collections")?;
    let deque = read(vm, collections, "deque")?;
    bind(vm, target, "deque", deque)?;
    let heapq = import(vm, "_heapq")?;
    for name in ["heappush", "heappop"] {
        let function = read(vm, heapq, name)?;
        bind(vm, target, name, function)?;
    }
    let time = import(vm, "time")?;
    let monotonic = read(vm, time, "monotonic")?;
    bind(vm, target, "time", monotonic)?;
    // try: from _queue import SimpleQueue
    // except ImportError: SimpleQueue = None
    let simple = from_import(vm, "_queue", "SimpleQueue")?;
    bind(vm, target, "SimpleQueue", simple.unwrap_or(Value::NONE))?;
    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    for name in ["Empty", "Full", "ShutDown", "Queue", "PriorityQueue", "LifoQueue", "SimpleQueue"] {
        let name = objects::intern::intern_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, items, name)?;
    }
    bind(vm, target, "__all__", all)?;
    // try: from _queue import Empty
    // except ImportError: class Empty(Exception): ... (a member, at its upstream line)
    let empty = from_import(vm, "_queue", "Empty")?;
    // `Empty` (the fallback), `Full`, `ShutDown`, the queues and `_PySimpleQueue`, at their
    // upstream lines.
    members::instantiate(vm, target, &members::QUEUE)?;
    if let Some(empty) = empty {
        bind(vm, target, "Empty", empty)?;
    }
    // if SimpleQueue is None: SimpleQueue = _PySimpleQueue
    if simple.is_none() {
        let fallback = read(vm, target.module, "_PySimpleQueue")?;
        bind(vm, target, "SimpleQueue", fallback)?;
    }
    reorder(vm, target.namespace, ORDER)
}


/// `module.name`.
fn read(vm: &mut VmThread, module: Value, name: &str) -> PyResult<Value> {
    let key = objects::intern::intern_str(&mut vm.rt, name)?;
    objects::attribute::getattr(&mut vm.rt, module, key)
}
