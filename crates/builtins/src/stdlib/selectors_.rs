//! `selectors`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.13; ADR 0217).
//!
//! The module body runs here in the source's order: the imports, the event constants,
//! `SelectorKey` (made by `collections.namedtuple`, as the source makes it) with its docs, the
//! epoll masks, and the choice of `DefaultSelector` through the source's `_can_use`. Every
//! function and class is the source's, compiled at build time with the source's line numbers
//! (`selectors_/members.py`); the source's own `if hasattr(select, ...)` statements decide
//! which of `PollSelector`, `EpollSelector`, `DevpollSelector` and `KqueueSelector` exist.

use objects::number::{self, UnaryOp};
use objects::{PyResult, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, has_attr, import, lookup, members, reserve, resolve, set_attr, str_list, take};

/// The `selectors` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "selectors",
    doc: Some(
        "Selectors module.\n\nThis module allows high-level and efficient I/O multiplexing, built upon the\n`select` module primitives.\n",
    ),
    imports: &[],
    natives: &[],
    exec,
};

/// Every name the source can bind, in its order; the platform's absent ones are removed.
const ORDER: [&str; 24] = [
    "ABCMeta", "abstractmethod", "namedtuple", "Mapping", "math", "select", "sys",
    "EVENT_READ", "EVENT_WRITE", "_fileobj_to_fd", "SelectorKey", "_SelectorMapping",
    "BaseSelector", "_BaseSelectorImpl", "SelectSelector", "_PollLikeSelector", "PollSelector",
    "_NOT_EPOLLIN", "_NOT_EPOLLOUT", "EpollSelector", "DevpollSelector", "KqueueSelector",
    "_can_use", "DefaultSelector",
];

/// The classes an `if hasattr(select, ...)` of the source defines.
const OPTIONAL: [&str; 4] = ["PollSelector", "EpollSelector", "DevpollSelector", "KqueueSelector"];

/// `DefaultSelector`: the first of these `_can_use` accepts, else `SelectSelector`.
const PREFERRED: [(&str, &str); 4] = [
    ("kqueue", "KqueueSelector"),
    ("epoll", "EpollSelector"),
    ("devpoll", "DevpollSelector"),
    ("poll", "PollSelector"),
];

/// `SelectorKey`'s docstring and its fields' docs.
const KEY_DOC: &str = "SelectorKey(fileobj, fd, events, data)\n\n    Object used to associate a file object to its backing\n    file descriptor, selected event mask, and attached data.\n";
const FIELD_DOCS: [(&str, &str); 4] = [
    ("fileobj", "File object registered."),
    ("fd", "Underlying file descriptor."),
    ("events", "Events that must be waited for on this file object."),
    ("data", "Optional opaque data associated to this file object.\nFor example, this could be used to store a per-client session ID."),
];

/// Builds `selectors` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    // from abc import ABCMeta, abstractmethod
    let abc = import(vm, "abc")?;
    for name in ["ABCMeta", "abstractmethod"] {
        let value = attr(vm, abc, name)?;
        bind(vm, namespace, name, value)?;
    }
    // from collections import namedtuple
    let collections = import(vm, "collections")?;
    let namedtuple = attr(vm, collections, "namedtuple")?;
    bind(vm, namespace, "namedtuple", namedtuple)?;
    // from collections.abc import Mapping
    let abcs = import(vm, "collections.abc")?;
    let mapping = attr(vm, abcs, "Mapping")?;
    bind(vm, namespace, "Mapping", mapping)?;
    for name in ["math", "select", "sys"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    bind(vm, namespace, "EVENT_READ", Value::int(1).expect("a small int"))?;
    bind(vm, namespace, "EVENT_WRITE", Value::int(2).expect("a small int"))?;
    // SelectorKey = namedtuple('SelectorKey', ['fileobj', 'fd', 'events', 'data']); the source's
    // call finds its module from the calling frame, which here is not the module's: name it.
    let fields = str_list(vm, &["fileobj", "fd", "events", "data"])?.value(&vm.rt);
    let name = string::from_str(&mut vm.rt, "SelectorKey")?;
    let module = string::from_str(&mut vm.rt, "selectors")?;
    let keyword = objects::intern::intern_static(&mut vm.rt, "module")?;
    let kwnames = tuple::from_slice(&mut vm.rt, &[keyword])?;
    let key = objects::call::call(&mut vm.rt, namedtuple, &[name, fields, module], kwnames)?;
    bind(vm, namespace, "SelectorKey", key)?;
    let doc = string::from_str(&mut vm.rt, KEY_DOC)?;
    set_attr(vm, key, "__doc__", doc)?;
    for (field, doc) in FIELD_DOCS {
        let descriptor = attr(vm, key, field)?;
        let doc = string::from_str(&mut vm.rt, doc)?;
        set_attr(vm, descriptor, "__doc__", doc)?;
    }
    // if hasattr(select, 'epoll'): _NOT_EPOLLIN = ~select.EPOLLIN; _NOT_EPOLLOUT = ~select.EPOLLOUT
    let select = resolve(vm, namespace, "select")?;
    if has_attr(vm, select, "epoll")? {
        for (name, flag) in [("_NOT_EPOLLIN", "EPOLLIN"), ("_NOT_EPOLLOUT", "EPOLLOUT")] {
            let flag = attr(vm, select, flag)?;
            let inverted = number::unary_op(&mut vm.rt, UnaryOp::Invert, flag)?;
            bind(vm, namespace, name, inverted)?;
        }
    } else {
        take(vm, namespace, "_NOT_EPOLLIN")?;
        take(vm, namespace, "_NOT_EPOLLOUT")?;
    }
    // Every function and class, at its upstream line.
    members::instantiate(vm, target, &members::SELECTORS_)?;
    for name in OPTIONAL {
        if lookup(vm, namespace, name)?.is_some_and(Value::is_none) {
            take(vm, namespace, name)?;
        }
    }
    // if _can_use('kqueue'): DefaultSelector = KqueueSelector / elif ... / else: SelectSelector
    let can_use = resolve(vm, namespace, "_can_use")?;
    let mut chosen = "SelectSelector";
    for (method, class) in PREFERRED {
        let method = string::from_str(&mut vm.rt, method)?;
        let usable = objects::call::call(&mut vm.rt, can_use, &[method], Value::NONE)?;
        if number::truthy(&mut vm.rt, usable)? {
            chosen = class;
            break;
        }
    }
    let default = resolve(vm, namespace, chosen)?;
    bind(vm, namespace, "DefaultSelector", default)
}
