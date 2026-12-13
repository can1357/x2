//! `asyncio.queues`: the port of the pinned library's `asyncio/queues.py` (ADR 0217, roadmap
//! 3.19).
//!
//! `Queue` and `LifoQueue` are `#[native(py, open)]` classes over upstream's attributes
//! (`_queue`, `_getters`, `_putters`, `_unfinished_tasks`, `_finished`, `_is_shutdown`), with
//! `_init`, `_get`, `_put`, `full`, `empty`, `qsize` and `_wakeup_next` called through the
//! protocol so a subclass's storage runs. `PriorityQueue` is one too, but its `_put` and `_get`
//! stay Python (their defaults capture `heapq.heappush` and `heapq.heappop` when the class is
//! made). The coroutine methods (`put`, `get`, `join`) and the three exceptions are
//! precompiled in `queues/members.py`.

use objects::compare::RichOp;
use objects::number::{self, BinOp};
use objects::{Exc, compare};
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::support::{
    self, bind_name, call, call_method, get, globals, import, import_sibling, names, read, set,
    small, str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort { name: "asyncio.queues", doc: None, imports: &[], natives: &[], exec };

/// The members file's holder classes, while the Rust classes are built.
static HOLDERS: StateKey = StateKey::new("asyncio.queues.holders");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "collections",
    "heapq",
    "GenericAlias",
    "locks",
    "mixins",
    "QueueEmpty",
    "QueueFull",
    "QueueShutDown",
    "Queue",
    "PriorityQueue",
    "LifoQueue",
];

names! {
    MAXSIZE = "_maxsize";
    GETTERS = "_getters";
    PUTTERS = "_putters";
    UNFINISHED = "_unfinished_tasks";
    FINISHED = "_finished";
    IS_SHUTDOWN = "_is_shutdown";
    QUEUE = "_queue";
    INIT_STORAGE = "_init";
    GET_ITEM = "_get";
    PUT_ITEM = "_put";
    WAKEUP_NEXT = "_wakeup_next";
    FORMAT = "_format";
    QSIZE = "qsize";
    EMPTY = "empty";
    FULL = "full";
    DEQUE = "deque";
    EVENT = "Event";
    SET = "set";
    CLEAR = "clear";
    POPLEFT = "popleft";
    APPEND = "append";
    POP = "pop";
    DONE = "done";
    SET_RESULT = "set_result";
    CLASS = "__class__";
    DUNDER_NAME = "__name__";
}

globals! { "asyncio.queues":
    COLLECTIONS = "collections";
    LOCKS = "locks";
    QUEUE_EMPTY = "QueueEmpty";
    QUEUE_FULL = "QueueFull";
    QUEUE_SHUT_DOWN = "QueueShutDown";
}

/// `id`, read from `builtins` as the source's `id(self)` resolves it.
static ID: Global = Global::new("builtins", "id");

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    objects::string::from_str(rt, value)
}

/// `format(value, spec)` as Rust text (`spec` empty for `str(value)`).
fn formatted(rt: &mut Rt, value: Value, spec: &str) -> PyResult<String> {
    let spec = if spec.is_empty() { Value::UNBOUND } else { text(rt, spec)? };
    let shown = objects::format::format_value(rt, value, spec, 0)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("format() returns a str");
    Ok(format!("{}", *shown))
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::repr(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("repr() returns a str");
    Ok(format!("{}", *shown))
}

/// `raise X` for the module global exception class `exception` of `this`'s module.
fn raise_global(rt: &mut Rt, this: Value, exception: &'static Global) -> objects::Raised {
    let class = match exception.get_for(rt, this) {
        Ok(class) => class,
        Err(raised) => return raised,
    };
    match Gc::<objects::Type>::downcast(class) {
        Some(class) => rt.raise_class(class, objects::ErrArg::Empty),
        None => rt.raise_value(class),
    }
}

/// `self.method()` of one of the queue's overridable methods, `Queue`'s own run directly.
fn own_or_call(rt: &mut Rt, this: Value, name: &'static Name, own: &'static objects::MethodDef, body: fn(&mut Rt, Value) -> PyResult<Value>) -> PyResult<Value> {
    let found = protocol::method(rt, this, name)?;
    if found.is(own) {
        return body(rt, this);
    }
    found.call(rt, &[], Value::NONE)
}

/// `self.full()` as a truth value.
fn is_full(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let full = own_or_call(rt, this, &FULL, Queue::PY_FULL, Queue::full_value)?;
    truthy(rt, full)
}

/// `self.empty()` as a truth value.
fn is_empty(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let empty = own_or_call(rt, this, &EMPTY, Queue::PY_EMPTY, Queue::empty_value)?;
    truthy(rt, empty)
}

/// `self._wakeup_next(waiters)`.
fn wakeup_next(rt: &mut Rt, this: Value, waiters: Value) -> PyResult<()> {
    let found = protocol::method(rt, this, &WAKEUP_NEXT)?;
    if found.is(Queue::PY__WAKEUP_NEXT) {
        return Queue::wake(rt, waiters);
    }
    found.call(rt, &[waiters], Value::NONE).map(drop)
}

/// `self.<counter> OP 1` stored back.
fn bump(rt: &mut Rt, this: Value, name: &'static Name, op: BinOp) -> PyResult<Value> {
    let count = get(rt, this, name)?;
    let count = number::inplace_op(rt, op, count, small(1))?;
    set(rt, this, name, count)?;
    Ok(count)
}

// ── Queue ────────────────────────────────────────────────────────────────────────────────

/// `asyncio.queues.Queue`.
pub(crate) struct Queue;

#[native(py, open, module = "asyncio.queues", firstlineno = 33, bases = ["asyncio.mixins._LoopBoundMixin"],
         fields = ["_finished", "_getters", "_is_shutdown", "_maxsize", "_putters", "_queue", "_unfinished_tasks"],
         doc = "A queue, useful for coordinating producer and consumer coroutines.\n\nIf maxsize is less than or equal to zero, the queue size is infinite.\nIf it is an integer greater than 0, then \"await put()\" will block when\nthe queue reaches maxsize, until an item is removed by get().\n\nUnlike queue.Queue, you can reliably know this Queue's size\nwith qsize(), since your single-threaded asyncio application won't be\ninterrupted between calling qsize() and doing an operation on the Queue.\n")]
impl Queue {
    #[native(signature = "(self, maxsize=0)")]
    fn __init__(this: This, rt: &mut Rt, maxsize: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let maxsize = maxsize.unwrap_or_else(|| small(0));
        set(rt, this, &MAXSIZE, maxsize)?;
        // Futures.
        let collections = COLLECTIONS.get_for(rt, this)?;
        let getters = call_method(rt, collections, &DEQUE, &[])?;
        set(rt, this, &GETTERS, getters)?;
        // Futures.
        let collections = COLLECTIONS.get_for(rt, this)?;
        let putters = call_method(rt, collections, &DEQUE, &[])?;
        set(rt, this, &PUTTERS, putters)?;
        set(rt, this, &UNFINISHED, small(0))?;
        let locks = LOCKS.get_for(rt, this)?;
        let finished = call_method(rt, locks, &EVENT, &[])?;
        set(rt, this, &FINISHED, finished)?;
        let finished = get(rt, this, &FINISHED)?;
        call_method(rt, finished, &SET, &[])?;
        let found = protocol::method(rt, this, &INIT_STORAGE)?;
        if found.is(Self::PY__INIT) {
            Self::init_storage(rt, this)?;
        } else {
            found.call(rt, &[maxsize], Value::NONE)?;
        }
        set(rt, this, &IS_SHUTDOWN, Value::FALSE)
    }

    fn _init(this: This, rt: &mut Rt, maxsize: Value) -> PyResult<()> {
        let _ = maxsize;
        Self::init_storage(rt, this.value())
    }

    fn _get(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = get(rt, this.value(), &QUEUE)?;
        call_method(rt, storage, &POPLEFT, &[])
    }

    fn _put(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        let storage = get(rt, this.value(), &QUEUE)?;
        call_method(rt, storage, &APPEND, &[item]).map(drop)
    }

    fn _wakeup_next(_this: This, rt: &mut Rt, waiters: Value) -> PyResult<()> {
        Self::wake(rt, waiters)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let name = get(rt, class, &DUNDER_NAME)?;
        let name = formatted(rt, name, "")?;
        let id = ID.get(rt)?;
        let identity = call(rt, id, &[this])?;
        let identity = formatted(rt, identity, "#x")?;
        let format = call_method(rt, this, &FORMAT, &[])?;
        let format = formatted(rt, format, "")?;
        text(rt, &format!("<{name} at {identity} {format}>"))
    }

    fn __str__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let class = get(rt, this, &CLASS)?;
        let name = get(rt, class, &DUNDER_NAME)?;
        let name = formatted(rt, name, "")?;
        let format = call_method(rt, this, &FORMAT, &[])?;
        let format = formatted(rt, format, "")?;
        text(rt, &format!("<{name} {format}>"))
    }

    #[native(attr)]
    fn __class_getitem__(rt: &mut Rt) -> PyResult<Value> {
        // __class_getitem__ = classmethod(GenericAlias)
        let alias = support::vm_of(rt).state(&GENERIC_ALIAS);
        let classmethod = rt.ty(objects::BuiltinType::ClassMethod).value(rt);
        call(rt, classmethod, &[alias])
    }

    fn _format(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let maxsize = get(rt, this, &MAXSIZE)?;
        let mut result = format!("maxsize={}", repr_text(rt, maxsize)?);
        let storage = support::get_opt(rt, this, &QUEUE)?.unwrap_or(Value::NONE);
        if truthy(rt, storage)? {
            let items = objects::list::from_slice(rt, &[])?;
            objects::list::extend(rt, Gc::<objects::list::List>::exact(items).expect("a new list"), storage)?;
            result.push_str(&format!(" _queue={}", repr_text(rt, items)?));
        }
        for (name, label) in [(&GETTERS, "_getters"), (&PUTTERS, "_putters")] {
            let waiters = get(rt, this, name)?;
            if truthy(rt, waiters)? {
                let count = objects::container::len(rt, waiters)?;
                result.push_str(&format!(" {label}[{count}]"));
            }
        }
        let unfinished = get(rt, this, &UNFINISHED)?;
        if truthy(rt, unfinished)? {
            result.push_str(&format!(" tasks={}", formatted(rt, unfinished, "")?));
        }
        let shutdown = get(rt, this, &IS_SHUTDOWN)?;
        if truthy(rt, shutdown)? {
            result.push_str(" shutdown");
        }
        text(rt, &result)
    }

    #[native(doc = "Number of items in the queue.")]
    fn qsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::size(rt, this.value())
    }

    #[getter]
    #[native(doc = "Number of items allowed in the queue.")]
    fn maxsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &MAXSIZE)
    }

    #[native(doc = "Return True if the queue is empty, False otherwise.")]
    fn empty(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::empty_value(rt, this.value())
    }

    #[native(doc = "Return True if there are maxsize items in the queue.\n\nNote: if the Queue was initialized with maxsize=0 (the default),\nthen full() is never True.\n")]
    fn full(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::full_value(rt, this.value())
    }

    #[native(attr)]
    fn put(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Queue", "put")
    }

    #[native(doc = "Put an item into the queue without blocking.\n\nIf no free slot is immediately available, raise QueueFull.\n\nRaises QueueShutDown if the queue has been shut down.\n")]
    fn put_nowait(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        let this = this.value();
        let shutdown = get(rt, this, &IS_SHUTDOWN)?;
        if truthy(rt, shutdown)? {
            return Err(raise_global(rt, this, &QUEUE_SHUT_DOWN));
        }
        if is_full(rt, this)? {
            return Err(raise_global(rt, this, &QUEUE_FULL));
        }
        let found = protocol::method(rt, this, &PUT_ITEM)?;
        if found.is(Self::PY__PUT) {
            let storage = get(rt, this, &QUEUE)?;
            call_method(rt, storage, &APPEND, &[item])?;
        } else {
            found.call(rt, &[item], Value::NONE)?;
        }
        bump(rt, this, &UNFINISHED, BinOp::Add)?;
        let finished = get(rt, this, &FINISHED)?;
        call_method(rt, finished, &CLEAR, &[])?;
        let getters = get(rt, this, &GETTERS)?;
        wakeup_next(rt, this, getters)
    }

    #[native(attr)]
    fn get(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Queue", "get")
    }

    #[native(doc = "Remove and return an item from the queue.\n\nReturn an item if one is immediately available, else raise\nQueueEmpty.\n\nRaises QueueShutDown if the queue has been shut down and is empty,\nor if the queue has been shut down immediately.\n")]
    fn get_nowait(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        if is_empty(rt, this)? {
            let shutdown = get(rt, this, &IS_SHUTDOWN)?;
            if truthy(rt, shutdown)? {
                return Err(raise_global(rt, this, &QUEUE_SHUT_DOWN));
            }
            return Err(raise_global(rt, this, &QUEUE_EMPTY));
        }
        let item = Self::take(rt, this)?;
        let putters = get(rt, this, &PUTTERS)?;
        wakeup_next(rt, this, putters)?;
        Ok(item)
    }

    #[native(doc = "Indicate that a formerly enqueued task is complete.\n\nUsed by queue consumers. For each get() used to fetch a task,\na subsequent call to task_done() tells the queue that the processing\non the task is complete.\n\nIf a join() is currently blocking, it will resume when all items\nhave been processed (meaning that a task_done() call was received\nfor every item that had been put() into the queue).\n\nRaises ValueError if called more times than there were items placed\nin the queue.\n")]
    fn task_done(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let unfinished = get(rt, this, &UNFINISHED)?;
        if compare::compare_bool(rt, unfinished, small(0), RichOp::Le)? {
            return Err(rt.raise(Exc::ValueError, "task_done() called too many times"));
        }
        let unfinished = bump(rt, this, &UNFINISHED, BinOp::Sub)?;
        if compare::compare_bool(rt, unfinished, small(0), RichOp::Eq)? {
            let finished = get(rt, this, &FINISHED)?;
            call_method(rt, finished, &SET, &[])?;
        }
        Ok(())
    }

    #[native(attr)]
    fn join(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Queue", "join")
    }

    #[native(signature = "(self, immediate=False)", doc = "Shut-down the queue, making queue gets and puts raise QueueShutDown.\n\nBy default, gets will only raise once the queue is empty. Set\n'immediate' to True to make gets raise immediately instead.\n\nAll blocked callers of put() and get() will be unblocked.\n\nIf 'immediate', the queue is drained and unfinished tasks\nis reduced by the number of drained tasks.  If unfinished tasks\nis reduced to zero, callers of Queue.join are unblocked.\n")]
    fn shutdown(this: This, rt: &mut Rt, immediate: Option<Value>) -> PyResult<()> {
        let this = this.value();
        set(rt, this, &IS_SHUTDOWN, Value::TRUE)?;
        if truthy(rt, immediate.unwrap_or(Value::FALSE))? {
            while !is_empty(rt, this)? {
                Self::take(rt, this)?;
                let unfinished = get(rt, this, &UNFINISHED)?;
                if compare::compare_bool(rt, unfinished, small(0), RichOp::Gt)? {
                    bump(rt, this, &UNFINISHED, BinOp::Sub)?;
                }
            }
            let unfinished = get(rt, this, &UNFINISHED)?;
            if compare::compare_bool(rt, unfinished, small(0), RichOp::Eq)? {
                let finished = get(rt, this, &FINISHED)?;
                call_method(rt, finished, &SET, &[])?;
            }
        }
        // All getters need to re-check queue-empty to raise ShutDown
        for name in [&GETTERS, &PUTTERS] {
            loop {
                let waiters = get(rt, this, name)?;
                if !truthy(rt, waiters)? {
                    break;
                }
                let waiter = call_method(rt, waiters, &POPLEFT, &[])?;
                let done = call_method(rt, waiter, &DONE, &[])?;
                if !truthy(rt, done)? {
                    call_method(rt, waiter, &SET_RESULT, &[Value::NONE])?;
                }
            }
        }
        Ok(())
    }
}

impl Queue {
    /// `Queue._init`: `self._queue = collections.deque()`.
    fn init_storage(rt: &mut Rt, this: Value) -> PyResult<()> {
        let collections = COLLECTIONS.get_for(rt, this)?;
        let storage = call_method(rt, collections, &DEQUE, &[])?;
        set(rt, this, &QUEUE, storage)
    }

    /// `self._get()`.
    fn take(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let found = protocol::method(rt, this, &GET_ITEM)?;
        if found.is(Self::PY__GET) {
            let storage = get(rt, this, &QUEUE)?;
            return call_method(rt, storage, &POPLEFT, &[]);
        }
        found.call(rt, &[], Value::NONE)
    }

    /// `Queue._wakeup_next`: wake up the next waiter (if any) that isn't cancelled.
    fn wake(rt: &mut Rt, waiters: Value) -> PyResult<()> {
        while truthy(rt, waiters)? {
            let waiter = call_method(rt, waiters, &POPLEFT, &[])?;
            let done = call_method(rt, waiter, &DONE, &[])?;
            if !truthy(rt, done)? {
                call_method(rt, waiter, &SET_RESULT, &[Value::NONE])?;
                break;
            }
        }
        Ok(())
    }

    /// `Queue.qsize`: `len(self._queue)`.
    fn size(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let storage = get(rt, this, &QUEUE)?;
        let count = objects::container::len(rt, storage)?;
        objects::int::from_i64(rt, i64::try_from(count).unwrap_or(i64::MAX))
    }

    /// `Queue.empty`: `not self._queue`.
    fn empty_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let storage = get(rt, this, &QUEUE)?;
        Ok(Value::from_bool(!truthy(rt, storage)?))
    }

    /// `Queue.full`.
    fn full_value(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let maxsize = get(rt, this, &MAXSIZE)?;
        if compare::compare_bool(rt, maxsize, small(0), RichOp::Le)? {
            return Ok(Value::FALSE);
        }
        let size = own_or_call(rt, this, &QSIZE, Self::PY_QSIZE, Self::size)?;
        let maxsize = get(rt, this, &MAXSIZE)?;
        compare::rich_compare(rt, size, maxsize, RichOp::Ge)
    }
}

/// `types.GenericAlias`, while `Queue` is built.
static GENERIC_ALIAS: StateKey = StateKey::new("asyncio.queues.GenericAlias");

/// `asyncio.queues.PriorityQueue`.
pub(crate) struct PriorityQueue;

#[native(py, open, module = "asyncio.queues", firstlineno = 283, bases = [Queue], fields = ["_queue"],
         doc = "A subclass of Queue; retrieves entries in priority order (lowest first).\n\nEntries are typically tuples of the form: (priority number, data).\n")]
impl PriorityQueue {
    fn _init(this: This, rt: &mut Rt, maxsize: Value) -> PyResult<()> {
        let _ = maxsize;
        let storage = objects::list::from_slice(rt, &[])?;
        set(rt, this.value(), &QUEUE, storage)
    }

    #[native(attr)]
    fn _put(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "PriorityQueue", "_put")
    }

    #[native(attr)]
    fn _get(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "PriorityQueue", "_get")
    }
}

/// `asyncio.queues.LifoQueue`.
pub(crate) struct LifoQueue;

#[native(py, open, module = "asyncio.queues", firstlineno = 299, bases = [Queue], fields = ["_queue"],
         doc = "A subclass of Queue that retrieves most recently added entries first.")]
impl LifoQueue {
    fn _init(this: This, rt: &mut Rt, maxsize: Value) -> PyResult<()> {
        let _ = maxsize;
        let storage = objects::list::from_slice(rt, &[])?;
        set(rt, this.value(), &QUEUE, storage)
    }

    fn _put(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        let storage = get(rt, this.value(), &QUEUE)?;
        call_method(rt, storage, &APPEND, &[item]).map(drop)
    }

    fn _get(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = get(rt, this.value(), &QUEUE)?;
        call_method(rt, storage, &POP, &[])
    }
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.queues` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["Queue", "PriorityQueue", "LifoQueue", "QueueFull", "QueueEmpty", "QueueShutDown"])?;
    bind_name(vm, target, "__all__", all)?;
    for name in ["collections", "heapq"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    let types = import(vm, "types")?;
    let alias = read(&mut vm.rt, types, "GenericAlias")?;
    bind_name(vm, target, "GenericAlias", alias)?;
    import_sibling(vm, target, "locks", "asyncio.locks")?;
    import_sibling(vm, target, "mixins", "asyncio.mixins")?;
    members::instantiate(vm, target, &members::ASYNCIO__QUEUES)?;
    take_holders(vm, target, &HOLDERS, &["Queue", "PriorityQueue"])?;
    vm.set_state(&GENERIC_ALIAS, alias);
    for (name, class) in [("Queue", Queue::PY), ("PriorityQueue", PriorityQueue::PY), ("LifoQueue", LifoQueue::PY)] {
        let made = class.create(vm, target)?;
        bind_name(vm, target, name, made)?;
    }
    vm.set_state(&GENERIC_ALIAS, Value::UNBOUND);
    vm.set_state(&HOLDERS, Value::UNBOUND);
    Ok(())
}
