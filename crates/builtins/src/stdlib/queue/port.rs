//! `queue`: the port of the pinned library's `queue.py` (ADR 0217, roadmap 3.14).
//!
//! `Queue`, `PriorityQueue` and `LifoQueue` are `#[native(py, open)]` classes (ADR 0218)
//! following upstream line by line: their state is the instance attributes upstream keeps
//! (`maxsize`, `queue`, `mutex`, `not_empty`, `not_full`, `all_tasks_done`,
//! `unfinished_tasks`, `is_shutdown`), the conditions are `threading`'s, and `_init`, `_qsize`,
//! `_put` and `_get` are protocol calls, so a subclass's storage runs as it does under the
//! source. `Full`, `ShutDown` and `_PySimpleQueue` stay Python (`queue/members.py`);
//! `SimpleQueue` and `Empty` are `_queue`'s.
//!
//! No native here has a trace body: `put` and `get` may block, and every method calls back into
//! Python through the protocol (`_put`, `_get`, the conditions).

use abi::Value;
use objects::compare::RichOp;
use objects::number::{self, BinOp};
use objects::{BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, Type, call, container, list};
use vm::VmThread;
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{This, native};
use vm::import::{LibraryPort, PortModule};

use crate::stdlib::port::members;
use crate::stdlib::threading::{
    arithmetic, bind, compares, from_import, import, notify_all_on, notify_on, reorder, small,
    wait_on, with_block,
};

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

static MAXSIZE: Name = Name::new("maxsize");
static QUEUE: Name = Name::new("queue");
static MUTEX: Name = Name::new("mutex");
static NOT_EMPTY: Name = Name::new("not_empty");
static NOT_FULL: Name = Name::new("not_full");
static ALL_TASKS_DONE: Name = Name::new("all_tasks_done");
static UNFINISHED_TASKS: Name = Name::new("unfinished_tasks");
static IS_SHUTDOWN: Name = Name::new("is_shutdown");
static INIT_STORAGE: Name = Name::new("_init");
static QSIZE: Name = Name::new("_qsize");
static PUT_ITEM: Name = Name::new("_put");
static GET_ITEM: Name = Name::new("_get");
static PUT: Name = Name::new("put");
static GET: Name = Name::new("get");
static APPEND: Name = Name::new("append");
static POPLEFT: Name = Name::new("popleft");
static POP: Name = Name::new("pop");
static LOCK: Name = Name::new("Lock");
static CONDITION: Name = Name::new("Condition");
static BLOCK: Name = Name::new("block");

static THREADING: Global = Global::new("queue", "threading");
static DEQUE: Global = Global::new("queue", "deque");
static HEAPPUSH: Global = Global::new("queue", "heappush");
static HEAPPOP: Global = Global::new("queue", "heappop");
static TIME: Global = Global::new("queue", "time");
static EMPTY: Global = Global::new("queue", "Empty");
static FULL: Global = Global::new("queue", "Full");
static SHUTDOWN: Global = Global::new("queue", "ShutDown");

/// `raise X` of the global `exception` (a class, or an instance) of `this`'s module.
fn raise_global(rt: &mut Rt, this: Value, exception: &'static Global) -> objects::Raised {
    let value = match exception.get_for(rt, this) {
        Ok(value) => value,
        Err(raised) => return raised,
    };
    match Gc::<Type>::downcast(value) {
        Some(class) => rt.raise_class(class, ErrArg::Empty),
        None => rt.raise_value(value),
    }
}

/// `self._qsize()` through the protocol.
fn qsize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let found = protocol::method(rt, this, &QSIZE)?;
    if found.is(Queue::PY__QSIZE) {
        return Queue::_qsize(This::new(this), rt);
    }
    found.call(rt, &[], Value::NONE)
}

/// `not self._qsize()`.
fn is_empty(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let size = qsize(rt, this)?;
    Ok(!number::truthy(rt, size)?)
}

/// `self._qsize() >= self.maxsize`.
fn at_capacity(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let size = qsize(rt, this)?;
    let maxsize = protocol::getattr(rt, this, &MAXSIZE)?;
    compares(rt, size, RichOp::Ge, maxsize)
}

/// `self.is_shutdown` as a truth value.
fn shut_down(rt: &mut Rt, this: Value) -> PyResult<bool> {
    let flag = protocol::getattr(rt, this, &IS_SHUTDOWN)?;
    number::truthy(rt, flag)
}

/// `time()` of the current `time` global of `this`'s module.
fn now(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let time = TIME.get_for(rt, this)?;
    call::call(rt, time, &[], Value::NONE)
}

/// `self.name` of a condition attribute.
fn condition(rt: &mut Rt, this: Value, name: &'static Name) -> PyResult<Value> {
    protocol::getattr(rt, this, name)
}

/// `threading.Condition(self.mutex)` through the module's current `threading`.
fn new_condition(rt: &mut Rt, threading: Value, mutex: Value) -> PyResult<Value> {
    let class = protocol::getattr(rt, threading, &CONDITION)?;
    call::call(rt, class, &[mutex], Value::NONE)
}

/// `queue.Queue`.
pub(crate) struct Queue;

#[native(
    py,
    open,
    module = "queue",
    firstlineno = 40,
    fields = ["all_tasks_done", "is_shutdown", "maxsize", "mutex", "not_empty", "not_full", "queue", "unfinished_tasks"],
    doc = "Create a queue object with a given maximum size.\n\nIf maxsize is <= 0, the queue size is infinite.\n"
)]
impl Queue {
    #[native(signature = "(self, maxsize=0)")]
    fn __init__(this: This, rt: &mut Rt, maxsize: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let maxsize = maxsize.unwrap_or_else(|| small(0));
        protocol::setattr(rt, this, &MAXSIZE, maxsize)?;
        let found = protocol::method(rt, this, &INIT_STORAGE)?;
        if found.is(Self::PY__INIT) {
            Self::_init(This::new(this), rt, maxsize)?;
        } else {
            found.call(rt, &[maxsize], Value::NONE)?;
        }
        // mutex must be held whenever the queue is mutating. All methods that acquire mutex
        // must release it before returning. mutex is shared between the three conditions,
        // so acquiring and releasing the conditions also acquires and releases mutex.
        let threading = THREADING.get_for(rt, this)?;
        let lock = protocol::getattr(rt, threading, &LOCK)?;
        let mutex = call::call(rt, lock, &[], Value::NONE)?;
        protocol::setattr(rt, this, &MUTEX, mutex)?;
        // Notify not_empty whenever an item is added to the queue; a thread waiting to get
        // is notified then.
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let threading = THREADING.get_for(rt, this)?;
        let not_empty = new_condition(rt, threading, mutex)?;
        protocol::setattr(rt, this, &NOT_EMPTY, not_empty)?;
        // Notify not_full whenever an item is removed from the queue; a thread waiting to
        // put is notified then.
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let threading = THREADING.get_for(rt, this)?;
        let not_full = new_condition(rt, threading, mutex)?;
        protocol::setattr(rt, this, &NOT_FULL, not_full)?;
        // Notify all_tasks_done whenever the number of unfinished tasks drops to zero;
        // thread waiting to join() is notified to resume
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let threading = THREADING.get_for(rt, this)?;
        let all_tasks_done = new_condition(rt, threading, mutex)?;
        protocol::setattr(rt, this, &ALL_TASKS_DONE, all_tasks_done)?;
        protocol::setattr(rt, this, &UNFINISHED_TASKS, small(0))?;
        // Queue shutdown state
        protocol::setattr(rt, this, &IS_SHUTDOWN, Value::FALSE)
    }

    #[native(doc = "Indicate that a formerly enqueued task is complete.\n\nUsed by Queue consumer threads.  For each get() used to fetch a task,\na subsequent call to task_done() tells the queue that the processing\non the task is complete.\n\nIf a join() is currently blocking, it will resume when all items\nhave been processed (meaning that a task_done() call was received\nfor every item that had been put() into the queue).\n\nRaises a ValueError if called more times than there were items\nplaced in the queue.\n")]
    fn task_done(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let cond = condition(rt, this, &ALL_TASKS_DONE)?;
        with_block(rt, cond, |rt| {
            let unfinished = protocol::getattr(rt, this, &UNFINISHED_TASKS)?;
            let unfinished = arithmetic(rt, unfinished, BinOp::Sub, small(1))?;
            if compares(rt, unfinished, RichOp::Le, small(0))? {
                if compares(rt, unfinished, RichOp::Lt, small(0))? {
                    return Err(rt.raise(Exc::ValueError, "task_done() called too many times"));
                }
                let cond = condition(rt, this, &ALL_TASKS_DONE)?;
                notify_all_on(rt, cond)?;
            }
            protocol::setattr(rt, this, &UNFINISHED_TASKS, unfinished)
        })?;
        Ok(())
    }

    #[native(doc = "Blocks until all items in the Queue have been gotten and processed.\n\nThe count of unfinished tasks goes up whenever an item is added to the\nqueue. The count goes down whenever a consumer thread calls task_done()\nto indicate the item was retrieved and all work on it is complete.\n\nWhen the count of unfinished tasks drops to zero, join() unblocks.\n")]
    fn join(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let cond = condition(rt, this, &ALL_TASKS_DONE)?;
        with_block(rt, cond, |rt| {
            loop {
                let unfinished = protocol::getattr(rt, this, &UNFINISHED_TASKS)?;
                if !number::truthy(rt, unfinished)? {
                    return Ok(());
                }
                let cond = condition(rt, this, &ALL_TASKS_DONE)?;
                wait_on(rt, cond, None)?;
            }
        })?;
        Ok(())
    }

    #[native(doc = "Return the approximate size of the queue (not reliable!).")]
    fn qsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let size = with_block(rt, mutex, |rt| qsize(rt, this))?;
        Ok(size.unwrap_or(Value::NONE))
    }

    #[native(doc = "Return True if the queue is empty, False otherwise (not reliable!).\n\nThis method is likely to be removed at some point.  Use qsize() == 0\nas a direct substitute, but be aware that either approach risks a race\ncondition where a queue can grow before the result of empty() or\nqsize() can be used.\n\nTo create code that needs to wait for all queued tasks to be\ncompleted, the preferred technique is to use the join() method.\n")]
    fn empty(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let empty = with_block(rt, mutex, |rt| is_empty(rt, this))?;
        Ok(empty.map_or(Value::NONE, Value::from_bool))
    }

    #[native(doc = "Return True if the queue is full, False otherwise (not reliable!).\n\nThis method is likely to be removed at some point.  Use qsize() >= n\nas a direct substitute, but be aware that either approach risks a race\ncondition where a queue can shrink before the result of full() or\nqsize() can be used.\n")]
    fn full(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        let full = with_block(rt, mutex, |rt| {
            // 0 < self.maxsize <= self._qsize()
            let maxsize = protocol::getattr(rt, this, &MAXSIZE)?;
            let positive = compare_value(rt, small(0), RichOp::Lt, maxsize)?;
            if !number::truthy(rt, positive)? {
                return Ok(positive);
            }
            let size = qsize(rt, this)?;
            objects::compare::rich_compare(rt, maxsize, size, RichOp::Le)
        })?;
        Ok(full.unwrap_or(Value::NONE))
    }

    #[native(signature = "(self, item, block=True, timeout=None)", doc = "Put an item into the queue.\n\nIf optional args 'block' is true and 'timeout' is None (the default),\nblock if necessary until a free slot is available. If 'timeout' is\na non-negative number, it blocks at most 'timeout' seconds and raises\nthe Full exception if no free slot was available within that time.\nOtherwise ('block' is false), put an item on the queue if a free slot\nis immediately available, else raise the Full exception ('timeout'\nis ignored in that case).\n\nRaises ShutDown if the queue has been shut down.\n")]
    fn put(this: This, rt: &mut Rt, item: Value, block: Option<Value>, timeout: Option<Value>) -> PyResult<()> {
        Self::put_item(rt, this.value(), item, block.unwrap_or(Value::TRUE), timeout.unwrap_or(Value::NONE))
    }

    #[native(signature = "(self, block=True, timeout=None)", doc = "Remove and return an item from the queue.\n\nIf optional args 'block' is true and 'timeout' is None (the default),\nblock if necessary until an item is available. If 'timeout' is\na non-negative number, it blocks at most 'timeout' seconds and raises\nthe Empty exception if no item was available within that time.\nOtherwise ('block' is false), return an item if one is immediately\navailable, else raise the Empty exception ('timeout' is ignored\nin that case).\n\nRaises ShutDown if the queue has been shut down and is empty,\nor if the queue has been shut down immediately.\n")]
    fn get(this: This, rt: &mut Rt, block: Option<Value>, timeout: Option<Value>) -> PyResult<Value> {
        Self::get_item(rt, this.value(), block.unwrap_or(Value::TRUE), timeout.unwrap_or(Value::NONE))
    }

    #[native(signature = "(self, item)", doc = "Put an item into the queue without blocking.\n\nOnly enqueue the item if a free slot is immediately available.\nOtherwise raise the Full exception.\n")]
    fn put_nowait(this: This, rt: &mut Rt, item: Value) -> PyResult<Value> {
        // return self.put(item, block=False)
        let this = this.value();
        let found = protocol::method(rt, this, &PUT)?;
        if found.is(Self::PY_PUT) {
            Self::put_item(rt, this, item, Value::FALSE, Value::NONE)?;
            return Ok(Value::NONE);
        }
        let block = BLOCK.get(rt)?;
        let names = objects::tuple::from_slice(rt, &[block])?;
        found.call(rt, &[item, Value::FALSE], names)
    }

    #[native(doc = "Remove and return an item from the queue without blocking.\n\nOnly get an item if one is immediately available. Otherwise\nraise the Empty exception.\n")]
    fn get_nowait(this: This, rt: &mut Rt) -> PyResult<Value> {
        // return self.get(block=False)
        let this = this.value();
        let found = protocol::method(rt, this, &GET)?;
        if found.is(Self::PY_GET) {
            return Self::get_item(rt, this, Value::FALSE, Value::NONE);
        }
        let block = BLOCK.get(rt)?;
        let names = objects::tuple::from_slice(rt, &[block])?;
        found.call(rt, &[Value::FALSE], names)
    }

    #[native(signature = "(self, immediate=False)", doc = "Shut-down the queue, making queue gets and puts raise ShutDown.\n\nBy default, gets will only raise once the queue is empty. Set\n'immediate' to True to make gets raise immediately instead.\n\nAll blocked callers of put() and get() will be unblocked.\n\nIf 'immediate', the queue is drained and unfinished tasks\nis reduced by the number of drained tasks.  If unfinished tasks\nis reduced to zero, callers of Queue.join are unblocked.\n")]
    fn shutdown(this: This, rt: &mut Rt, immediate: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let immediate = immediate.unwrap_or(Value::FALSE);
        let mutex = protocol::getattr(rt, this, &MUTEX)?;
        with_block(rt, mutex, |rt| {
            protocol::setattr(rt, this, &IS_SHUTDOWN, Value::TRUE)?;
            if number::truthy(rt, immediate)? {
                loop {
                    let size = qsize(rt, this)?;
                    if !number::truthy(rt, size)? {
                        break;
                    }
                    take(rt, this)?;
                    let unfinished = protocol::getattr(rt, this, &UNFINISHED_TASKS)?;
                    if compares(rt, unfinished, RichOp::Gt, small(0))? {
                        let unfinished = protocol::getattr(rt, this, &UNFINISHED_TASKS)?;
                        let unfinished = number::inplace_op(rt, BinOp::Sub, unfinished, small(1))?;
                        protocol::setattr(rt, this, &UNFINISHED_TASKS, unfinished)?;
                    }
                }
                // release all blocked threads in `join()`
                let cond = condition(rt, this, &ALL_TASKS_DONE)?;
                notify_all_on(rt, cond)?;
            }
            // All getters need to re-check queue-empty to raise ShutDown
            let cond = condition(rt, this, &NOT_EMPTY)?;
            notify_all_on(rt, cond)?;
            let cond = condition(rt, this, &NOT_FULL)?;
            notify_all_on(rt, cond)
        })?;
        Ok(())
    }

    // Override these methods to implement other queue organizations (e.g. stack or priority
    // queue). These will only be called with appropriate locks held.

    #[native(signature = "(self, maxsize)")]
    fn _init(this: This, rt: &mut Rt, _maxsize: Value) -> PyResult<()> {
        // Initialize the queue representation
        let deque = DEQUE.get_for(rt, this.value())?;
        let storage = call::call(rt, deque, &[], Value::NONE)?;
        protocol::setattr(rt, this.value(), &QUEUE, storage)
    }

    fn _qsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        length(rt, storage)
    }

    #[native(signature = "(self, item)")]
    fn _put(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        // Put a new item in the queue
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        protocol::call_method(rt, storage, &APPEND, &[item], Value::NONE).map(drop)
    }

    fn _get(this: This, rt: &mut Rt) -> PyResult<Value> {
        // Get an item from the queue
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        protocol::call_method(rt, storage, &POPLEFT, &[], Value::NONE)
    }

    #[native(attr)]
    fn __class_getitem__(rt: &mut Rt) -> PyResult<Value> {
        // classmethod(types.GenericAlias)
        // SAFETY: class attributes are made in a VmThread runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let alias = vm
            .registered_type(&crate::generics::GENERIC_ALIAS)
            .expect("types.GenericAlias installed")
            .value(&vm.rt);
        let classmethod = vm.rt.ty(BuiltinType::ClassMethod).value(&vm.rt);
        call::call(&mut vm.rt, classmethod, &[alias], Value::NONE)
    }
}

/// `len(x)`.
fn length(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let count = container::len(rt, value)?;
    objects::int::from_i64(rt, count as i64)
}

/// `a OP b` as a value (the operand chain of `0 < self.maxsize <= self._qsize()`).
fn compare_value(rt: &mut Rt, a: Value, op: RichOp, b: Value) -> PyResult<Value> {
    objects::compare::rich_compare(rt, a, b, op)
}

/// `self._put(item)` through the protocol.
fn store(rt: &mut Rt, this: Value, item: Value) -> PyResult<()> {
    let found = protocol::method(rt, this, &PUT_ITEM)?;
    if found.is(Queue::PY__PUT) {
        return Queue::_put(This::new(this), rt, item);
    }
    found.call(rt, &[item], Value::NONE).map(drop)
}

/// `self._get()` through the protocol.
fn take(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let found = protocol::method(rt, this, &GET_ITEM)?;
    if found.is(Queue::PY__GET) {
        return Queue::_get(This::new(this), rt);
    }
    found.call(rt, &[], Value::NONE)
}

/// Waits on `cond` for at most what is left until `endtime`; raises `exception` when nothing
/// is left (the timed loops of `put` and `get`).
fn wait_until(
    rt: &mut Rt,
    cond: &'static Name,
    this: Value,
    endtime: Value,
    exception: &'static Global,
) -> PyResult<()> {
    let current = now(rt, this)?;
    let remaining = arithmetic(rt, endtime, BinOp::Sub, current)?;
    if compares(rt, remaining, RichOp::Le, Value::from_f64(0.0))? {
        return Err(raise_global(rt, this, exception));
    }
    let cond = condition(rt, this, cond)?;
    wait_on(rt, cond, Some(remaining)).map(drop)
}

impl Queue {
    /// The body of `Queue.put(item, block, timeout)`.
    fn put_item(rt: &mut Rt, this: Value, item: Value, block: Value, timeout: Value) -> PyResult<()> {
        let cond = condition(rt, this, &NOT_FULL)?;
        with_block(rt, cond, |rt| {
            if shut_down(rt, this)? {
                return Err(raise_global(rt, this, &SHUTDOWN));
            }
            let maxsize = protocol::getattr(rt, this, &MAXSIZE)?;
            if compares(rt, maxsize, RichOp::Gt, small(0))? {
                if !number::truthy(rt, block)? {
                    if at_capacity(rt, this)? {
                        return Err(raise_global(rt, this, &FULL));
                    }
                } else if timeout.is_none() {
                    while at_capacity(rt, this)? {
                        let cond = condition(rt, this, &NOT_FULL)?;
                        wait_on(rt, cond, None)?;
                        if shut_down(rt, this)? {
                            return Err(raise_global(rt, this, &SHUTDOWN));
                        }
                    }
                } else if compares(rt, timeout, RichOp::Lt, small(0))? {
                    return Err(rt.raise(Exc::ValueError, "'timeout' must be a non-negative number"));
                } else {
                    let current = now(rt, this)?;
                    let endtime = arithmetic(rt, current, BinOp::Add, timeout)?;
                    while at_capacity(rt, this)? {
                        wait_until(rt, &NOT_FULL, this, endtime, &FULL)?;
                        if shut_down(rt, this)? {
                            return Err(raise_global(rt, this, &SHUTDOWN));
                        }
                    }
                }
            }
            store(rt, this, item)?;
            let unfinished = protocol::getattr(rt, this, &UNFINISHED_TASKS)?;
            let unfinished = number::inplace_op(rt, BinOp::Add, unfinished, small(1))?;
            protocol::setattr(rt, this, &UNFINISHED_TASKS, unfinished)?;
            let cond = condition(rt, this, &NOT_EMPTY)?;
            notify_on(rt, cond, None)
        })?;
        Ok(())
    }

    /// The body of `Queue.get(block, timeout)`.
    fn get_item(rt: &mut Rt, this: Value, block: Value, timeout: Value) -> PyResult<Value> {
        let cond = condition(rt, this, &NOT_EMPTY)?;
        let item = with_block(rt, cond, |rt| {
            if shut_down(rt, this)? && is_empty(rt, this)? {
                return Err(raise_global(rt, this, &SHUTDOWN));
            }
            if !number::truthy(rt, block)? {
                if is_empty(rt, this)? {
                    return Err(raise_global(rt, this, &EMPTY));
                }
            } else if timeout.is_none() {
                while is_empty(rt, this)? {
                    let cond = condition(rt, this, &NOT_EMPTY)?;
                    wait_on(rt, cond, None)?;
                    if shut_down(rt, this)? && is_empty(rt, this)? {
                        return Err(raise_global(rt, this, &SHUTDOWN));
                    }
                }
            } else if compares(rt, timeout, RichOp::Lt, small(0))? {
                return Err(rt.raise(Exc::ValueError, "'timeout' must be a non-negative number"));
            } else {
                let current = now(rt, this)?;
                let endtime = arithmetic(rt, current, BinOp::Add, timeout)?;
                while is_empty(rt, this)? {
                    wait_until(rt, &NOT_EMPTY, this, endtime, &EMPTY)?;
                    if shut_down(rt, this)? && is_empty(rt, this)? {
                        return Err(raise_global(rt, this, &SHUTDOWN));
                    }
                }
            }
            let item = take(rt, this)?;
            let cond = condition(rt, this, &NOT_FULL)?;
            notify_on(rt, cond, None)?;
            Ok(item)
        })?;
        Ok(item.unwrap_or(Value::NONE))
    }
}

/// `queue.PriorityQueue`.
pub(crate) struct PriorityQueue;

#[native(py, open, module = "queue", firstlineno = 280, bases = [Queue], fields = ["queue"], doc = "Variant of Queue that retrieves open entries in priority order (lowest first).\n\nEntries are typically tuples of the form:  (priority number, data).\n")]
impl PriorityQueue {
    #[native(signature = "(self, maxsize)")]
    fn _init(this: This, rt: &mut Rt, _maxsize: Value) -> PyResult<()> {
        let storage = list::from_slice(rt, &[])?;
        protocol::setattr(rt, this.value(), &QUEUE, storage)
    }

    fn _qsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        length(rt, storage)
    }

    #[native(signature = "(self, item)")]
    fn _put(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        let push = HEAPPUSH.get_for(rt, this.value())?;
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        call::call(rt, push, &[storage, item], Value::NONE).map(drop)
    }

    fn _get(this: This, rt: &mut Rt) -> PyResult<Value> {
        let pop = HEAPPOP.get_for(rt, this.value())?;
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        call::call(rt, pop, &[storage], Value::NONE)
    }
}

/// `queue.LifoQueue`.
pub(crate) struct LifoQueue;

#[native(py, open, module = "queue", firstlineno = 299, bases = [Queue], fields = ["queue"], doc = "Variant of Queue that retrieves most recently added entries first.")]
impl LifoQueue {
    #[native(signature = "(self, maxsize)")]
    fn _init(this: This, rt: &mut Rt, _maxsize: Value) -> PyResult<()> {
        let storage = list::from_slice(rt, &[])?;
        protocol::setattr(rt, this.value(), &QUEUE, storage)
    }

    fn _qsize(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        length(rt, storage)
    }

    #[native(signature = "(self, item)")]
    fn _put(this: This, rt: &mut Rt, item: Value) -> PyResult<()> {
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        protocol::call_method(rt, storage, &APPEND, &[item], Value::NONE).map(drop)
    }

    fn _get(this: This, rt: &mut Rt) -> PyResult<Value> {
        let storage = protocol::getattr(rt, this.value(), &QUEUE)?;
        protocol::call_method(rt, storage, &POP, &[], Value::NONE)
    }
}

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
    for (name, class) in [("Queue", Queue::PY), ("PriorityQueue", PriorityQueue::PY), ("LifoQueue", LifoQueue::PY)] {
        let made = class.create(vm, target)?;
        bind(vm, target, name, made)?;
    }
    // `Empty` (the fallback), `Full`, `ShutDown` and `_PySimpleQueue`, at their upstream lines.
    members::instantiate(vm, target, &members::QUEUE)?;
    if let Some(empty) = empty {
        bind(vm, target, "Empty", empty)?;
    }
    // if SimpleQueue is None: SimpleQueue = _PySimpleQueue
    if simple.is_none() {
        let fallback = read(vm, target.module, "_PySimpleQueue")?;
        bind(vm, target, "SimpleQueue", fallback)?;
    }
    reorder(vm, target, ORDER)
}


/// `module.name`.
fn read(vm: &mut VmThread, module: Value, name: &str) -> PyResult<Value> {
    let key = objects::intern::intern_str(&mut vm.rt, name)?;
    objects::attribute::getattr(&mut vm.rt, module, key)
}
