//! `threading`: the port of the pinned library's `threading.py` (ADR 0217, roadmap 3.14).
//!
//! The synchronisation classes the rest of the library leans on run in Rust: `Condition`,
//! `Semaphore`, `BoundedSemaphore` and `Event` (`#[native(py, open)]` classes, ADR 0218). They
//! keep upstream's instance attributes (`_lock`, `_waiters`, `_cond`, `_flag`, `_value`,
//! `_initial_value`) and its algorithm line by line, read them through the attribute protocol,
//! and reach `_thread` locks directly when the attribute is one; anything a program replaced
//! (a lock of its own, an overridden `wait` or `notify`, a patched `Lock` or `_time`) is called
//! as the source calls it. Everything else (`Thread`, `Timer`, `Barrier`, the `RLock` factory,
//! the module functions, shutdown and fork handling) is the upstream source, precompiled
//! (`threading/members.py`). The module body's statements run here, in upstream order.
//!
//! No native here has a trace body: each may block, and each calls back into Python through
//! the protocol (overrides, a program's own lock), so traces call them as generic steps.

use abi::Value;
use objects::compare::{self, RichOp};
use objects::number::{self, BinOp};
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, attribute, call, container, descr,
    dict, format, intern, list, repr, string,
};
use vm::VmThread;
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{This, native};
use vm::import::{LibraryPort, PortModule};

use super::port::members;
use super::thread;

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

// Attribute names the classes read and write.
static LOCK_ATTR: Name = Name::new("_lock");
static WAITERS: Name = Name::new("_waiters");
static ACQUIRE: Name = Name::new("acquire");
static RELEASE: Name = Name::new("release");
static LOCKED: Name = Name::new("locked");
static RELEASE_SAVE: Name = Name::new("_release_save");
static ACQUIRE_RESTORE: Name = Name::new("_acquire_restore");
static IS_OWNED: Name = Name::new("_is_owned");
static AT_FORK_REINIT: Name = Name::new("_at_fork_reinit");
static ENTER: Name = Name::new("__enter__");
static EXIT: Name = Name::new("__exit__");
static CLEAR: Name = Name::new("clear");
static APPEND: Name = Name::new("append");
static REMOVE: Name = Name::new("remove");
static WAIT: Name = Name::new("wait");
static NOTIFY: Name = Name::new("notify");
static NOTIFY_ALL: Name = Name::new("notify_all");
static IS_SET: Name = Name::new("is_set");
static COND: Name = Name::new("_cond");
static FLAG: Name = Name::new("_flag");
static VALUE: Name = Name::new("_value");
static INITIAL_VALUE: Name = Name::new("_initial_value");
static INIT: Name = Name::new("__init__");
static MODULE: Name = Name::new("__module__");
static QUALNAME: Name = Name::new("__qualname__");
static CLASS: Name = Name::new("__class__");
static TRACEBACK: Name = Name::new("__traceback__");
static CONTEXT: Name = Name::new("__context__");

// The module globals the source reads at call time.
static RLOCK: Global = Global::new("threading", "RLock");
static LOCK: Global = Global::new("threading", "Lock");
static CONDITION: Global = Global::new("threading", "Condition");
static DEQUE: Global = Global::new("threading", "_deque");
static ALLOCATE_LOCK: Global = Global::new("threading", "_allocate_lock");
static TIME: Global = Global::new("threading", "_time");
static ID: Global = Global::new("builtins", "id");

// ── helpers shared with the `queue` port ────────────────────────────────────────────────

/// The `VmThread` around a native's `rt`.
fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: every runtime handed to a native is the `rt` of a live `VmThread`.
    unsafe { VmThread::from_rt(rt) }
}

/// `obj.name`, or `None` where `hasattr(obj, name)` is false (an `AttributeError`; any other
/// exception propagates, as from `hasattr`).
fn optional(rt: &mut Rt, obj: Value, name: &'static Name) -> PyResult<Option<Value>> {
    match protocol::getattr(rt, obj, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// `a OP b` as a truth value.
pub(crate) fn compares(rt: &mut Rt, a: Value, op: RichOp, b: Value) -> PyResult<bool> {
    compare::compare_bool(rt, a, b, op)
}

/// `a OP b`.
pub(crate) fn arithmetic(rt: &mut Rt, a: Value, op: BinOp, b: Value) -> PyResult<Value> {
    number::binary_op(rt, op, a, b)
}

/// The small int `value`.
pub(crate) fn small(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

/// Makes the exception `exc` pending again (the end of a `finally` or of a `with` whose
/// `__exit__` did not suppress it).
fn reraise(rt: &mut Rt, exc: Value) -> objects::Raised {
    rt.raise_value(exc)
}

/// The exception raised while `pending` was being handled gets `pending` as its
/// `__context__`, as the interpreter chains an exception raised in an `except`, `finally` or
/// `__exit__`; the new exception stays pending.
fn chain(rt: &mut Rt, pending: Value) -> objects::Raised {
    let raised = rt.take_exception();
    if raised != pending {
        // The chaining itself must not replace the exception being raised.
        if protocol::setattr(rt, raised, &CONTEXT, pending).is_err() {
            rt.clear_exception();
        }
    }
    rt.raise_value(raised)
}

/// Runs `then` after `body` as `try: body finally: then` does: `then` runs on every exit;
/// its exception replaces `body`'s (chained to it), else `body`'s result or exception stands.
fn finally<R>(
    rt: &mut Rt,
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
    then: impl FnOnce(&mut Rt) -> PyResult<()>,
) -> PyResult<R> {
    match body(rt) {
        Ok(value) => then(rt).map(|()| value),
        Err(_) => {
            let pending = rt.take_exception();
            match then(rt) {
                Ok(()) => Err(reraise(rt, pending)),
                Err(_) => Err(chain(rt, pending)),
            }
        }
    }
}

/// `with cm: body`. `Ok(None)` when `body` raised and `__exit__` suppressed the exception
/// (execution continues after the statement). A `_thread` lock, and a `Condition` whose
/// `__enter__`/`__exit__` are this port's, run them without a call.
pub(crate) fn with_block<R>(
    rt: &mut Rt,
    cm: Value,
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
) -> PyResult<Option<R>> {
    if thread::is_lock(rt, cm) || thread::is_exact_rlock(rt, cm) {
        // The lock's `__enter__` is `acquire()`, its `__exit__` `release()`, which suppresses
        // nothing.
        thread::acquire_lock(rt, cm, true, -1.0)?;
        return finally(rt, |rt| body(rt).map(Some), |rt| thread::release_lock(rt, cm));
    }
    let ty = rt.type_of(cm);
    let (Some(enter), Some(exit)) = (ty.slot(Slot::Enter), ty.slot(Slot::Exit)) else {
        let name = rt.type_name(cm);
        let detail = if ty.slot(Slot::Enter).is_some() { " (missed __exit__ method)" } else { "" };
        return Err(rt.raise(
            Exc::TypeError,
            format!("'{name}' object does not support the context manager protocol{detail}"),
        ));
    };
    let own = |method: Value, def| descr::native_def(method).is_some_and(|found| core::ptr::eq(found, def));
    if own(enter, Condition::PY___ENTER__) {
        Condition::enter(rt, cm)?;
    } else {
        call::call_method_value(rt, enter, cm, &[], Value::NONE)?;
    }
    let exit_own = own(exit, Condition::PY___EXIT__);
    match body(rt) {
        Ok(result) => {
            let none = [Value::NONE; 3];
            if exit_own {
                Condition::exit(rt, cm, &none)?;
            } else {
                call::call_method_value(rt, exit, cm, &none, Value::NONE)?;
            }
            Ok(Some(result))
        }
        Err(_) => {
            let pending = rt.take_exception();
            let kind = rt.type_of(pending).value(rt);
            let traceback = match protocol::getattr(rt, pending, &TRACEBACK) {
                Ok(traceback) => traceback,
                Err(_) => return Err(chain(rt, pending)),
            };
            let args = [kind, pending, traceback];
            let outcome = if exit_own {
                Condition::exit(rt, cm, &args)
            } else {
                call::call_method_value(rt, exit, cm, &args, Value::NONE)
            };
            let suppress = match outcome.and_then(|value| number::truthy(rt, value)) {
                Ok(suppress) => suppress,
                Err(_) => return Err(chain(rt, pending)),
            };
            if suppress { Ok(None) } else { Err(reraise(rt, pending)) }
        }
    }
}

/// `cond.wait()` (`timeout` `None`) or `cond.wait(timeout)` through the protocol, this port's
/// `Condition.wait` without a call.
pub(crate) fn wait_on(rt: &mut Rt, cond: Value, timeout: Option<Value>) -> PyResult<Value> {
    let found = protocol::method(rt, cond, &WAIT)?;
    if found.is(Condition::PY_WAIT) {
        return Condition::wait_for_notify(rt, cond, timeout.unwrap_or(Value::NONE));
    }
    match timeout {
        Some(timeout) => found.call(rt, &[timeout], Value::NONE),
        None => found.call(rt, &[], Value::NONE),
    }
}

/// `cond.notify()` (`n` `None`) or `cond.notify(n)` through the protocol.
pub(crate) fn notify_on(rt: &mut Rt, cond: Value, n: Option<Value>) -> PyResult<()> {
    let found = protocol::method(rt, cond, &NOTIFY)?;
    if found.is(Condition::PY_NOTIFY) {
        return Condition::wake(rt, cond, n.unwrap_or_else(|| small(1)));
    }
    match n {
        Some(n) => found.call(rt, &[n], Value::NONE),
        None => found.call(rt, &[], Value::NONE),
    }
    .map(drop)
}

/// `cond.notify_all()` through the protocol.
pub(crate) fn notify_all_on(rt: &mut Rt, cond: Value) -> PyResult<()> {
    let found = protocol::method(rt, cond, &NOTIFY_ALL)?;
    if found.is(Condition::PY_NOTIFY_ALL) {
        return Condition::wake_all(rt, cond);
    }
    found.call(rt, &[], Value::NONE).map(drop)
}

/// `lock.acquire()`, `lock.acquire(False)` or `lock.acquire(True, timeout)` (`blocking`,
/// `timeout` as the source passes them); a `_thread` lock without a call.
fn lock_acquire(rt: &mut Rt, lock: Value, blocking: bool, timeout: Option<Value>) -> PyResult<Value> {
    if thread::is_lock(rt, lock) || thread::is_exact_rlock(rt, lock) {
        let duration = match timeout {
            Some(timeout) => thread::lock_timeout(rt, timeout)?,
            None => -1.0,
        };
        return thread::acquire_lock(rt, lock, blocking, duration).map(Value::from_bool);
    }
    let found = protocol::method(rt, lock, &ACQUIRE)?;
    match (blocking, timeout) {
        (true, None) => found.call(rt, &[], Value::NONE),
        (_, None) => found.call(rt, &[Value::FALSE], Value::NONE),
        (_, Some(timeout)) => found.call(rt, &[Value::from_bool(blocking), timeout], Value::NONE),
    }
}

/// `lock.release()`; a `_thread` lock without a call.
fn lock_release(rt: &mut Rt, lock: Value) -> PyResult<()> {
    if thread::is_lock(rt, lock) || thread::is_exact_rlock(rt, lock) {
        return thread::release_lock(rt, lock);
    }
    protocol::call_method(rt, lock, &RELEASE, &[], Value::NONE).map(drop)
}

/// Concatenates the strings `parts` (the pieces of an f-string).
fn joined(rt: &mut Rt, parts: &[Value]) -> PyResult<Value> {
    let mut text = string::from_str(rt, "")?;
    for &part in parts {
        let (Some(left), Some(right)) = (Gc::<string::Str>::downcast(text), Gc::<string::Str>::downcast(part)) else {
            unreachable!("f-string pieces are strings");
        };
        text = string::concat(rt, left, right)?;
    }
    Ok(text)
}

/// `format(value, '')`, an f-string field without a spec.
fn field(rt: &mut Rt, value: Value) -> PyResult<Value> {
    format::format_value(rt, value, Value::UNBOUND, 0)
}

/// The start of a repr `f"<{cls.__module__}.{cls.__qualname__} at {id(self):#x}"`.
fn repr_head(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = protocol::getattr(rt, this, &CLASS)?;
    let module = protocol::getattr(rt, class, &MODULE)?;
    let module = field(rt, module)?;
    let qualname = protocol::getattr(rt, class, &QUALNAME)?;
    let qualname = field(rt, qualname)?;
    let id = ID.get(rt)?;
    let identity = call::call(rt, id, &[this], Value::NONE)?;
    let spec = string::from_str(rt, "#x")?;
    let identity = format::format_value(rt, identity, spec, 0)?;
    let open = string::from_str(rt, "<")?;
    let dot = string::from_str(rt, ".")?;
    let at = string::from_str(rt, " at ")?;
    joined(rt, &[open, module, dot, qualname, at, identity])
}

/// Raises the warning `category` with `message` for the caller of the native running.
fn deprecated(rt: &mut Rt, message: &str) -> PyResult<()> {
    let category = rt.ty(BuiltinType::DeprecationWarning).value(rt);
    vm_of(rt).warn(category, message, 1)
}

// ── Condition ──────────────────────────────────────────────────────────────────────────

/// `threading.Condition`.
pub(crate) struct Condition;

#[native(
    py,
    open,
    module = "threading",
    firstlineno = 272,
    fields = ["_acquire_restore", "_is_owned", "_lock", "_release_save", "_waiters", "acquire", "locked", "release"],
    doc = "Class that implements a condition variable.\n\nA condition variable allows one or more threads to wait until they are\nnotified by another thread.\n\nIf the lock argument is given and not None, it must be a Lock or RLock\nobject, and it is used as the underlying lock. Otherwise, a new RLock object\nis created and used as the underlying lock.\n\n"
)]
impl Condition {
    #[native(signature = "(self, lock=None)")]
    fn __init__(this: This, rt: &mut Rt, lock: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let lock = match lock {
            Some(lock) if !lock.is_none() => lock,
            _ => {
                let factory = RLOCK.get_for(rt, this)?;
                call::call(rt, factory, &[], Value::NONE)?
            }
        };
        protocol::setattr(rt, this, &LOCK_ATTR, lock)?;
        // Export the lock's acquire(), release(), and locked() methods.
        for name in [&ACQUIRE, &RELEASE, &LOCKED] {
            let method = protocol::getattr(rt, lock, name)?;
            protocol::setattr(rt, this, name, method)?;
        }
        // The lock's _release_save(), _acquire_restore() and _is_owned() override the
        // class's.
        for name in [&RELEASE_SAVE, &ACQUIRE_RESTORE, &IS_OWNED] {
            if let Some(method) = optional(rt, lock, name)? {
                protocol::setattr(rt, this, name, method)?;
            }
        }
        let deque = DEQUE.get_for(rt, this)?;
        let waiters = call::call(rt, deque, &[], Value::NONE)?;
        protocol::setattr(rt, this, &WAITERS, waiters)
    }

    fn _at_fork_reinit(this: This, rt: &mut Rt) -> PyResult<()> {
        let lock = protocol::getattr(rt, this.value(), &LOCK_ATTR)?;
        protocol::call_method(rt, lock, &AT_FORK_REINIT, &[], Value::NONE)?;
        let waiters = protocol::getattr(rt, this.value(), &WAITERS)?;
        protocol::call_method(rt, waiters, &CLEAR, &[], Value::NONE)?;
        Ok(())
    }

    fn __enter__(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::enter(rt, this.value())
    }

    #[native(signature = "(self, *args)")]
    fn __exit__(this: This, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        Self::exit(rt, this.value(), args)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        // "<Condition(%s, %d)>" % (self._lock, len(self._waiters))
        let lock = protocol::getattr(rt, this.value(), &LOCK_ATTR)?;
        let lock = repr::to_str(rt, lock)?;
        let waiters = protocol::getattr(rt, this.value(), &WAITERS)?;
        let count = container::len(rt, waiters)?;
        let open = string::from_str(rt, "<Condition(")?;
        let tail = string::from_str(rt, &format!(", {count})>"))?;
        joined(rt, &[open, lock, tail])
    }

    fn _release_save(this: This, rt: &mut Rt) -> PyResult<()> {
        // No state to save.
        let lock = protocol::getattr(rt, this.value(), &LOCK_ATTR)?;
        lock_release(rt, lock)
    }

    #[native(signature = "(self, x)")]
    fn _acquire_restore(this: This, rt: &mut Rt, _x: Value) -> PyResult<()> {
        // Ignore saved state.
        let lock = protocol::getattr(rt, this.value(), &LOCK_ATTR)?;
        lock_acquire(rt, lock, true, None).map(drop)
    }

    fn _is_owned(this: This, rt: &mut Rt) -> PyResult<bool> {
        // Return True if lock is owned by current_thread. This method is called only if
        // _lock doesn't have _is_owned().
        let lock = protocol::getattr(rt, this.value(), &LOCK_ATTR)?;
        if thread::is_lock(rt, lock) {
            // `acquire(False)` fails exactly when the lock is held; reading that does not
            // take and release it.
            return Ok(thread::lock_held(rt, lock));
        }
        let acquired = lock_acquire(rt, lock, false, None)?;
        if number::truthy(rt, acquired)? {
            lock_release(rt, lock)?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    #[native(signature = "(self, timeout=None)", doc = "Wait until notified or until a timeout occurs.\n\nIf the calling thread has not acquired the lock when this method is\ncalled, a RuntimeError is raised.\n\nThis method releases the underlying lock, and then blocks until it is\nawakened by a notify() or notify_all() call for the same condition\nvariable in another thread, or until the optional timeout occurs. Once\nawakened or timed out, it re-acquires the lock and returns.\n\nWhen the timeout argument is present and not None, it should be a\nfloating-point number specifying a timeout for the operation in seconds\n(or fractions thereof).\n\nWhen the underlying lock is an RLock, it is not released using its\nrelease() method, since this may not actually unlock the lock when it\nwas acquired multiple times recursively. Instead, an internal interface\nof the RLock class is used, which really unlocks it even when it has\nbeen recursively acquired several times. Another internal interface is\nthen used to restore the recursion level when the lock is reacquired.\n\n")]
    fn wait(this: This, rt: &mut Rt, timeout: Option<Value>) -> PyResult<Value> {
        Self::wait_for_notify(rt, this.value(), timeout.unwrap_or(Value::NONE))
    }

    #[native(signature = "(self, predicate, timeout=None)", doc = "Wait until a condition evaluates to True.\n\npredicate should be a callable which result will be interpreted as a\nboolean value.  A timeout may be provided giving the maximum time to\nwait.\n\n")]
    fn wait_for(this: This, rt: &mut Rt, predicate: Value, timeout: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let mut endtime = None;
        let mut waittime = timeout.unwrap_or(Value::NONE);
        let mut result = call::call(rt, predicate, &[], Value::NONE)?;
        while !number::truthy(rt, result)? {
            if !waittime.is_none() {
                match endtime {
                    None => {
                        let time = TIME.get_for(rt, this)?;
                        let now = call::call(rt, time, &[], Value::NONE)?;
                        endtime = Some(arithmetic(rt, now, BinOp::Add, waittime)?);
                    }
                    Some(end) => {
                        let time = TIME.get_for(rt, this)?;
                        let now = call::call(rt, time, &[], Value::NONE)?;
                        waittime = arithmetic(rt, end, BinOp::Sub, now)?;
                        if compares(rt, waittime, RichOp::Le, small(0))? {
                            break;
                        }
                    }
                }
            }
            wait_on(rt, this, Some(waittime))?;
            result = call::call(rt, predicate, &[], Value::NONE)?;
        }
        Ok(result)
    }

    #[native(signature = "(self, n=1)", doc = "Wake up one or more threads waiting on this condition, if any.\n\nIf the calling thread has not acquired the lock when this method is\ncalled, a RuntimeError is raised.\n\nThis method wakes up at most n of the threads waiting for the condition\nvariable; it is a no-op if no threads are waiting.\n\n")]
    fn notify(this: This, rt: &mut Rt, n: Option<Value>) -> PyResult<()> {
        Self::wake(rt, this.value(), n.unwrap_or_else(|| small(1)))
    }

    #[native(doc = "Wake up all threads waiting on this condition.\n\nIf the calling thread has not acquired the lock when this method\nis called, a RuntimeError is raised.\n\n")]
    fn notify_all(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::wake_all(rt, this.value())
    }

    #[native(py = "notifyAll", doc = "Wake up all threads waiting on this condition.\n\nThis method is deprecated, use notify_all() instead.\n\n")]
    fn notify_all_deprecated(this: This, rt: &mut Rt) -> PyResult<()> {
        deprecated(rt, "notifyAll() is deprecated, use notify_all() instead")?;
        notify_all_on(rt, this.value())
    }
}

impl Condition {
    /// `self._lock.__enter__()`.
    fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let lock = protocol::getattr(rt, this, &LOCK_ATTR)?;
        if thread::is_lock(rt, lock) || thread::is_exact_rlock(rt, lock) {
            thread::acquire_lock(rt, lock, true, -1.0)?;
            return Ok(Value::TRUE);
        }
        protocol::call_method(rt, lock, &ENTER, &[], Value::NONE)
    }

    /// `self._lock.__exit__(*args)`.
    fn exit(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
        let lock = protocol::getattr(rt, this, &LOCK_ATTR)?;
        if args.len() == 3 && (thread::is_lock(rt, lock) || thread::is_exact_rlock(rt, lock)) {
            thread::release_lock(rt, lock)?;
            return Ok(Value::NONE);
        }
        protocol::call_method(rt, lock, &EXIT, args, Value::NONE)
    }

    /// `self._is_owned()` through the protocol: the lock's own method stored on the instance,
    /// or the class's.
    fn owned(rt: &mut Rt, this: Value) -> PyResult<bool> {
        let found = protocol::method(rt, this, &IS_OWNED)?;
        let owned = if found.is(Self::PY__IS_OWNED) {
            Value::from_bool(Self::_is_owned(This::new(this), rt)?)
        } else {
            found.call(rt, &[], Value::NONE)?
        };
        number::truthy(rt, owned)
    }

    /// The body of `Condition.wait(timeout)`.
    fn wait_for_notify(rt: &mut Rt, this: Value, timeout: Value) -> PyResult<Value> {
        if !Self::owned(rt, this)? {
            return Err(rt.raise(Exc::RuntimeError, "cannot wait on un-acquired lock"));
        }
        let allocate = ALLOCATE_LOCK.get_for(rt, this)?;
        let waiter = call::call(rt, allocate, &[], Value::NONE)?;
        lock_acquire(rt, waiter, true, None)?;
        let waiters = protocol::getattr(rt, this, &WAITERS)?;
        protocol::call_method(rt, waiters, &APPEND, &[waiter], Value::NONE)?;
        let saved_state = protocol::call_method(rt, this, &RELEASE_SAVE, &[], Value::NONE)?;
        let gotit = core::cell::Cell::new(false);
        finally(
            rt,
            |rt| {
                // Restore state no matter what (e.g., KeyboardInterrupt).
                let acquired = if timeout.is_none() {
                    lock_acquire(rt, waiter, true, None)?;
                    Value::TRUE
                } else if compares(rt, timeout, RichOp::Le, small(0))? {
                    lock_acquire(rt, waiter, false, None)?
                } else {
                    // A NaN timeout is rejected by acquire().
                    lock_acquire(rt, waiter, true, Some(timeout))?
                };
                gotit.set(number::truthy(rt, acquired)?);
                Ok(acquired)
            },
            |rt| {
                protocol::call_method(rt, this, &ACQUIRE_RESTORE, &[saved_state], Value::NONE)?;
                if !gotit.get() {
                    let waiters = protocol::getattr(rt, this, &WAITERS)?;
                    match protocol::call_method(rt, waiters, &REMOVE, &[waiter], Value::NONE) {
                        Ok(_) => {}
                        Err(_) if rt.catch(Exc::ValueError) => {}
                        Err(raised) => return Err(raised),
                    }
                }
                Ok(())
            },
        )
    }

    /// The body of `Condition.notify(n)`.
    fn wake(rt: &mut Rt, this: Value, mut n: Value) -> PyResult<()> {
        if !Self::owned(rt, this)? {
            return Err(rt.raise(Exc::RuntimeError, "cannot notify on un-acquired lock"));
        }
        let waiters = protocol::getattr(rt, this, &WAITERS)?;
        while number::truthy(rt, waiters)? && compares(rt, n, RichOp::Gt, small(0))? {
            let waiter = container::getitem(rt, waiters, small(0))?;
            match lock_release(rt, waiter) {
                Ok(()) => n = number::inplace_op(rt, BinOp::Sub, n, small(1))?,
                // gh-92530: the previous call of notify() released the lock, but was
                // interrupted before removing it from the queue.
                Err(_) if rt.catch(Exc::RuntimeError) => {}
                Err(raised) => return Err(raised),
            }
            match protocol::call_method(rt, waiters, &REMOVE, &[waiter], Value::NONE) {
                Ok(_) => {}
                Err(_) if rt.catch(Exc::ValueError) => {}
                Err(raised) => return Err(raised),
            }
        }
        Ok(())
    }

    /// The body of `Condition.notify_all()`: `self.notify(len(self._waiters))`.
    fn wake_all(rt: &mut Rt, this: Value) -> PyResult<()> {
        let waiters = protocol::getattr(rt, this, &WAITERS)?;
        let count = container::len(rt, waiters)?;
        let count = objects::int::from_i64(rt, count as i64)?;
        notify_on(rt, this, Some(count))
    }
}

// ── Semaphore, BoundedSemaphore ────────────────────────────────────────────────────────

/// A new `Condition(Lock())` through the current globals of `this`'s module.
fn new_condition(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let lock = LOCK.get_for(rt, this)?;
    let lock = call::call(rt, lock, &[], Value::NONE)?;
    let condition = CONDITION.get_for(rt, this)?;
    call::call(rt, condition, &[lock], Value::NONE)
}

/// `threading.Semaphore`.
pub(crate) struct Semaphore;

#[native(py, open, module = "threading", firstlineno = 454, fields = ["_cond", "_value"], doc = "This class implements semaphore objects.\n\nSemaphores manage a counter representing the number of release() calls minus\nthe number of acquire() calls, plus an initial value. The acquire() method\nblocks if necessary until it can return without making the counter\nnegative. If not given, value defaults to 1.\n\n")]
impl Semaphore {
    #[native(signature = "(self, value=1)")]
    fn __init__(this: This, rt: &mut Rt, value: Option<Value>) -> PyResult<()> {
        let value = value.unwrap_or_else(|| small(1));
        if compares(rt, value, RichOp::Lt, small(0))? {
            return Err(rt.raise(Exc::ValueError, "semaphore initial value must be >= 0"));
        }
        let cond = new_condition(rt, this.value())?;
        protocol::setattr(rt, this.value(), &COND, cond)?;
        protocol::setattr(rt, this.value(), &VALUE, value)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let head = repr_head(rt, this.value())?;
        let label = string::from_str(rt, ": value=")?;
        let value = protocol::getattr(rt, this.value(), &VALUE)?;
        let value = field(rt, value)?;
        let close = string::from_str(rt, ">")?;
        joined(rt, &[head, label, value, close])
    }

    #[native(signature = "(self, blocking=True, timeout=None)", alias = "__enter__", doc = "Acquire a semaphore, decrementing the internal counter by one.\n\nWhen invoked without arguments: if the internal counter is larger than\nzero on entry, decrement it by one and return immediately. If it is zero\non entry, block, waiting until some other thread has called release() to\nmake it larger than zero. This is done with proper interlocking so that\nif multiple acquire() calls are blocked, release() will wake exactly one\nof them up. The implementation may pick one at random, so the order in\nwhich blocked threads are awakened should not be relied on. There is no\nreturn value in this case.\n\nWhen invoked with blocking set to true, do the same thing as when called\nwithout arguments, and return true.\n\nWhen invoked with blocking set to false, do not block. If a call without\nan argument would block, return false immediately; otherwise, do the\nsame thing as when called without arguments, and return true.\n\nWhen invoked with a timeout other than None, it will block for at\nmost timeout seconds.  If acquire does not complete successfully in\nthat interval, return false.  Return true otherwise.\n\n")]
    fn acquire(this: This, rt: &mut Rt, blocking: Option<Value>, timeout: Option<Value>) -> PyResult<bool> {
        let this = this.value();
        let blocking = match blocking {
            Some(blocking) => number::truthy(rt, blocking)?,
            None => true,
        };
        let mut timeout = timeout.unwrap_or(Value::NONE);
        if !blocking && !timeout.is_none() {
            return Err(rt.raise(Exc::ValueError, "can't specify timeout for non-blocking acquire"));
        }
        let mut rc = false;
        let mut endtime: Option<Value> = None;
        let cond = protocol::getattr(rt, this, &COND)?;
        with_block(rt, cond, |rt| {
            loop {
                let value = protocol::getattr(rt, this, &VALUE)?;
                if !compares(rt, value, RichOp::Eq, small(0))? {
                    // The `while ... else` branch: `self._value -= 1`.
                    let value = protocol::getattr(rt, this, &VALUE)?;
                    let value = number::inplace_op(rt, BinOp::Sub, value, small(1))?;
                    protocol::setattr(rt, this, &VALUE, value)?;
                    rc = true;
                    break;
                }
                if !blocking {
                    break;
                }
                if !timeout.is_none() {
                    let time = TIME.get_for(rt, this)?;
                    let now = call::call(rt, time, &[], Value::NONE)?;
                    match endtime {
                        None => endtime = Some(arithmetic(rt, now, BinOp::Add, timeout)?),
                        Some(end) => {
                            timeout = arithmetic(rt, end, BinOp::Sub, now)?;
                            if compares(rt, timeout, RichOp::Le, small(0))? {
                                break;
                            }
                        }
                    }
                }
                let cond = protocol::getattr(rt, this, &COND)?;
                wait_on(rt, cond, Some(timeout))?;
            }
            Ok(())
        })?;
        Ok(rc)
    }

    #[native(signature = "(self, n=1)", doc = "Release a semaphore, incrementing the internal counter by one or more.\n\nWhen the counter is zero on entry and another thread is waiting for it\nto become larger than zero again, wake up that thread.\n\n")]
    fn release(this: This, rt: &mut Rt, n: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let n = n.unwrap_or_else(|| small(1));
        if compares(rt, n, RichOp::Lt, small(1))? {
            return Err(rt.raise(Exc::ValueError, "n must be one or more"));
        }
        let cond = protocol::getattr(rt, this, &COND)?;
        with_block(rt, cond, |rt| {
            let value = protocol::getattr(rt, this, &VALUE)?;
            let value = number::inplace_op(rt, BinOp::Add, value, n)?;
            protocol::setattr(rt, this, &VALUE, value)?;
            let cond = protocol::getattr(rt, this, &COND)?;
            notify_on(rt, cond, Some(n))
        })?;
        Ok(())
    }

    #[native(signature = "(self, t, v, tb)")]
    fn __exit__(this: This, rt: &mut Rt, _t: Value, _v: Value, _tb: Value) -> PyResult<()> {
        protocol::call_method(rt, this.value(), &RELEASE, &[], Value::NONE).map(drop)
    }
}

/// `threading.BoundedSemaphore`.
pub(crate) struct BoundedSemaphore;

#[native(
    py,
    open,
    module = "threading",
    firstlineno = 541,
    bases = [Semaphore],
    fields = ["_initial_value"],
    doc = "Implements a bounded semaphore.\n\nA bounded semaphore checks to make sure its current value doesn't exceed its\ninitial value. If it does, ValueError is raised. In most situations\nsemaphores are used to guard resources with limited capacity.\n\nIf the semaphore is released too many times it's a sign of a bug. If not\ngiven, value defaults to 1.\n\nLike regular semaphores, bounded semaphores manage a counter representing\nthe number of release() calls minus the number of acquire() calls, plus an\ninitial value. The acquire() method blocks if necessary until it can return\nwithout making the counter negative. If not given, value defaults to 1.\n\n"
)]
impl BoundedSemaphore {
    #[native(signature = "(self, value=1)")]
    fn __init__(this: This, rt: &mut Rt, value: Option<Value>) -> PyResult<()> {
        let value = value.unwrap_or_else(|| small(1));
        let init = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this.value(), &INIT)?;
        init.call(rt, &[value], Value::NONE)?;
        protocol::setattr(rt, this.value(), &INITIAL_VALUE, value)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let head = repr_head(rt, this.value())?;
        let label = string::from_str(rt, ": value=")?;
        let value = protocol::getattr(rt, this.value(), &VALUE)?;
        let value = field(rt, value)?;
        let slash = string::from_str(rt, "/")?;
        let initial = protocol::getattr(rt, this.value(), &INITIAL_VALUE)?;
        let initial = field(rt, initial)?;
        let close = string::from_str(rt, ">")?;
        joined(rt, &[head, label, value, slash, initial, close])
    }

    #[native(signature = "(self, n=1)", doc = "Release a semaphore, incrementing the internal counter by one or more.\n\nWhen the counter is zero on entry and another thread is waiting for it\nto become larger than zero again, wake up that thread.\n\nIf the number of releases exceeds the number of acquires,\nraise a ValueError.\n\n")]
    fn release(this: This, rt: &mut Rt, n: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let n = n.unwrap_or_else(|| small(1));
        if compares(rt, n, RichOp::Lt, small(1))? {
            return Err(rt.raise(Exc::ValueError, "n must be one or more"));
        }
        let cond = protocol::getattr(rt, this, &COND)?;
        with_block(rt, cond, |rt| {
            let value = protocol::getattr(rt, this, &VALUE)?;
            let total = arithmetic(rt, value, BinOp::Add, n)?;
            let initial = protocol::getattr(rt, this, &INITIAL_VALUE)?;
            if compares(rt, total, RichOp::Gt, initial)? {
                return Err(rt.raise(Exc::ValueError, "Semaphore released too many times"));
            }
            let value = protocol::getattr(rt, this, &VALUE)?;
            let value = number::inplace_op(rt, BinOp::Add, value, n)?;
            protocol::setattr(rt, this, &VALUE, value)?;
            let cond = protocol::getattr(rt, this, &COND)?;
            notify_on(rt, cond, Some(n))
        })?;
        Ok(())
    }
}

// ── Event ──────────────────────────────────────────────────────────────────────────────

/// `threading.Event`.
pub(crate) struct Event;

#[native(py, open, module = "threading", firstlineno = 586, fields = ["_cond", "_flag"], doc = "Class implementing event objects.\n\nEvents manage a flag that can be set to true with the set() method and reset\nto false with the clear() method. The wait() method blocks until the flag is\ntrue.  The flag is initially false.\n\n")]
impl Event {
    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let cond = new_condition(rt, this.value())?;
        protocol::setattr(rt, this.value(), &COND, cond)?;
        protocol::setattr(rt, this.value(), &FLAG, Value::FALSE)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let flag = protocol::getattr(rt, this.value(), &FLAG)?;
        let status = if number::truthy(rt, flag)? { ": set>" } else { ": unset>" };
        let head = repr_head(rt, this.value())?;
        let tail = string::from_str(rt, status)?;
        joined(rt, &[head, tail])
    }

    fn _at_fork_reinit(this: This, rt: &mut Rt) -> PyResult<()> {
        // Private method called by Thread._after_fork().
        let cond = protocol::getattr(rt, this.value(), &COND)?;
        protocol::call_method(rt, cond, &AT_FORK_REINIT, &[], Value::NONE).map(drop)
    }

    #[native(doc = "Return true if and only if the internal flag is true.")]
    fn is_set(this: This, rt: &mut Rt) -> PyResult<Value> {
        protocol::getattr(rt, this.value(), &FLAG)
    }

    #[native(py = "isSet", doc = "Return true if and only if the internal flag is true.\n\nThis method is deprecated, use is_set() instead.\n\n")]
    fn is_set_deprecated(this: This, rt: &mut Rt) -> PyResult<Value> {
        deprecated(rt, "isSet() is deprecated, use is_set() instead")?;
        protocol::call_method(rt, this.value(), &IS_SET, &[], Value::NONE)
    }

    #[native(doc = "Set the internal flag to true.\n\nAll threads waiting for it to become true are awakened. Threads\nthat call wait() once the flag is true will not block at all.\n\n")]
    fn set(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let cond = protocol::getattr(rt, this, &COND)?;
        with_block(rt, cond, |rt| {
            protocol::setattr(rt, this, &FLAG, Value::TRUE)?;
            let cond = protocol::getattr(rt, this, &COND)?;
            notify_all_on(rt, cond)
        })?;
        Ok(())
    }

    #[native(doc = "Reset the internal flag to false.\n\nSubsequently, threads calling wait() will block until set() is called to\nset the internal flag to true again.\n\n")]
    fn clear(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let cond = protocol::getattr(rt, this, &COND)?;
        with_block(rt, cond, |rt| protocol::setattr(rt, this, &FLAG, Value::FALSE))?;
        Ok(())
    }

    #[native(signature = "(self, timeout=None)", doc = "Block until the internal flag is true.\n\nIf the internal flag is true on entry, return immediately. Otherwise,\nblock until another thread calls set() to set the flag to true, or until\nthe optional timeout occurs.\n\nWhen the timeout argument is present and not None, it should be a\nfloating-point number specifying a timeout for the operation in seconds\n(or fractions thereof).\n\nThis method returns the internal flag on exit, so it will always return\n``True`` except if a timeout is given and the operation times out, when\nit will return ``False``.\n\n")]
    fn wait(this: This, rt: &mut Rt, timeout: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let cond = protocol::getattr(rt, this, &COND)?;
        let signaled = with_block(rt, cond, |rt| {
            let mut signaled = protocol::getattr(rt, this, &FLAG)?;
            if !number::truthy(rt, signaled)? {
                let cond = protocol::getattr(rt, this, &COND)?;
                signaled = wait_on(rt, cond, Some(timeout.unwrap_or(Value::NONE)))?;
            }
            Ok(signaled)
        })?;
        // An exception the condition's __exit__ suppressed leaves the method without a value.
        Ok(signaled.unwrap_or(Value::NONE))
    }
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

    for (name, class) in [
        ("Condition", Condition::PY),
        ("Semaphore", Semaphore::PY),
        ("BoundedSemaphore", BoundedSemaphore::PY),
        ("Event", Event::PY),
    ] {
        let made = class.create(vm, target)?;
        bind(vm, target, name, made)?;
    }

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
