//! `asyncio.locks`: the port of the pinned library's `asyncio/locks.py` (ADR 0217, roadmap
//! 3.19).
//!
//! `Lock`, `Event`, `Condition`, `Semaphore` and `BoundedSemaphore` are `#[native(py, open)]`
//! classes over upstream's attributes (`_waiters` a `deque` of futures, `_locked`, `_value`,
//! `_bound_value`): their synchronous methods are Rust, every coroutine method (`acquire`,
//! `wait`, `wait_for`) stays Python in `locks/members.py`, as do `_ContextManagerMixin`,
//! `_BarrierState` and `Barrier`.

use objects::compare::RichOp;
use objects::number::{self, BinOp};
use objects::{Exc, compare};
use vm::binding::protocol;
use vm::binding::{Gc, PyOpenClass, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::support::{
    self, bind_name, call, call_method, get, globals, import, import_sibling, names, set, small,
    str_tuple, take_holders, truthy,
};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.locks",
    doc: Some("Synchronization primitives."),
    imports: &[],
    natives: &[],
    exec,
};

/// The members file's holder classes, while the Rust classes are built.
static HOLDERS: StateKey = StateKey::new("asyncio.locks.holders");

/// The function `name` of the members' holder `class`.
fn held(rt: &mut Rt, class: &'static str, name: &'static str) -> PyResult<Value> {
    support::held(rt, &HOLDERS, class, name)
}

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "collections",
    "enum",
    "exceptions",
    "mixins",
    "_ContextManagerMixin",
    "Lock",
    "Event",
    "Condition",
    "Semaphore",
    "BoundedSemaphore",
    "_BarrierState",
    "Barrier",
];

names! {
    WAITERS = "_waiters";
    LOCKED_ATTR = "_locked";
    VALUE = "_value";
    BOUND_VALUE = "_bound_value";
    LOCK = "_lock";
    LOCKED = "locked";
    ACQUIRE = "acquire";
    RELEASE = "release";
    REPR = "__repr__";
    INIT = "__init__";
    DONE = "done";
    CANCELLED = "cancelled";
    SET_RESULT = "set_result";
    DEQUE = "deque";
    WAKE_UP_FIRST = "_wake_up_first";
    WAKE_UP_NEXT = "_wake_up_next";
    NOTIFY = "notify";
    NOTIFY_INNER = "_notify";
}

globals! { "asyncio.locks":
    COLLECTIONS = "collections";
    LOCK_CLASS = "Lock";
}

/// A new `str` from Rust text.
fn text(rt: &mut Rt, value: &str) -> PyResult<Value> {
    objects::string::from_str(rt, value)
}

/// `str(value)` as Rust text.
fn to_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = objects::repr::to_str(rt, value)?;
    let shown = Gc::<objects::string::Str>::downcast(shown).expect("str() returns a str");
    Ok(format!("{}", *shown))
}

/// `f'<{super().__repr__()[1:-1]} [{extra}]>'` with `, waiters:N` added when `_waiters` is
/// not empty, as the classes' `__repr__` builds it.
fn repr_with(rt: &mut Rt, class: &'static PyOpenClass, def: &'static objects::MethodDef, this: Value, extra: &str) -> PyResult<Value> {
    let found = protocol::super_method(rt, class, def, this, &REPR)?;
    let res = found.call(rt, &[], Value::NONE)?;
    let res = to_text(rt, res)?;
    let inner: String = {
        let chars: Vec<char> = res.chars().collect();
        let end = chars.len().saturating_sub(1);
        chars.get(1..end.max(1)).map_or_else(String::new, |slice| slice.iter().collect())
    };
    let mut extra = extra.to_owned();
    let waiters = get(rt, this, &WAITERS)?;
    if truthy(rt, waiters)? {
        let count = objects::container::len(rt, waiters)?;
        extra = format!("{extra}, waiters:{count}");
    }
    text(rt, &format!("<{inner} [{extra}]>"))
}

/// `fut.done()` as a truth value.
fn done(rt: &mut Rt, fut: Value) -> PyResult<bool> {
    let value = call_method(rt, fut, &DONE, &[])?;
    truthy(rt, value)
}

/// `collections.deque()` through the module's current `collections`.
fn new_deque(rt: &mut Rt, owner: Value) -> PyResult<Value> {
    let collections = COLLECTIONS.get_for(rt, owner)?;
    call_method(rt, collections, &DEQUE, &[])
}

// ── Lock ─────────────────────────────────────────────────────────────────────────────────

/// `asyncio.locks.Lock`.
pub(crate) struct Lock;

#[native(py, open, module = "asyncio.locks", firstlineno = 23,
         bases = ["asyncio.locks._ContextManagerMixin", "asyncio.mixins._LoopBoundMixin"], fields = ["_locked", "_waiters"],
         doc = "Primitive lock objects.\n\nA primitive lock is a synchronization primitive that is not owned\nby a particular task when locked.  A primitive lock is in one\nof two states, 'locked' or 'unlocked'.\n\nIt is created in the unlocked state.  It has two basic methods,\nacquire() and release().  When the state is unlocked, acquire()\nchanges the state to locked and returns immediately.  When the\nstate is locked, acquire() blocks until a call to release() in\nanother task changes it to unlocked, then the acquire() call\nresets it to locked and returns.  The release() method should only\nbe called in the locked state; it changes the state to unlocked\nand returns immediately.  If an attempt is made to release an\nunlocked lock, a RuntimeError will be raised.\n\nWhen more than one task is blocked in acquire() waiting for\nthe state to turn to unlocked, only one task proceeds when a\nrelease() call resets the state to unlocked; successive release()\ncalls will unblock tasks in FIFO order.\n\nLocks also support the asynchronous context management protocol.\n'async with lock' statement should be used.\n\nUsage:\n\n    lock = Lock()\n    ...\n    await lock.acquire()\n    try:\n        ...\n    finally:\n        lock.release()\n\nContext manager usage:\n\n    lock = Lock()\n    ...\n    async with lock:\n         ...\n\nLock objects can be tested for locking state:\n\n    if not lock.locked():\n       await lock.acquire()\n    else:\n       # lock is acquired\n       ...\n\n")]
impl Lock {
    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        set(rt, this, &WAITERS, Value::NONE)?;
        set(rt, this, &LOCKED_ATTR, Value::FALSE)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let locked = get(rt, this, &LOCKED_ATTR)?;
        let extra = if truthy(rt, locked)? { "locked" } else { "unlocked" };
        repr_with(rt, Self::PY, Self::PY___REPR__, this, extra)
    }

    #[native(doc = "Return True if lock is acquired.")]
    fn locked(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &LOCKED_ATTR)
    }

    #[native(attr)]
    fn acquire(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Lock", "acquire")
    }

    #[native(doc = "Release a lock.\n\nWhen the lock is locked, reset it to unlocked, and return.\nIf any other tasks are blocked waiting for the lock to become\nunlocked, allow exactly one of them to proceed.\n\nWhen invoked on an unlocked lock, a RuntimeError is raised.\n\nThere is no return value.\n")]
    fn release(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let locked = get(rt, this, &LOCKED_ATTR)?;
        if !truthy(rt, locked)? {
            return Err(rt.raise(Exc::RuntimeError, "Lock is not acquired."));
        }
        set(rt, this, &LOCKED_ATTR, Value::FALSE)?;
        let found = protocol::method(rt, this, &WAKE_UP_FIRST)?;
        if found.is(Self::PY__WAKE_UP_FIRST) {
            return Self::wake_up_first(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    #[native(doc = "Ensure that the first waiter will wake up.")]
    fn _wake_up_first(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::wake_up_first(rt, this.value())
    }
}

impl Lock {
    /// `Lock._wake_up_first`.
    fn wake_up_first(rt: &mut Rt, this: Value) -> PyResult<()> {
        let waiters = get(rt, this, &WAITERS)?;
        if !truthy(rt, waiters)? {
            return Ok(());
        }
        let iterator = objects::container::iter(rt, waiters)?;
        let Some(fut) = objects::container::next(rt, iterator)? else {
            return Ok(());
        };
        // .done() means that the waiter is already set to wake up.
        if !done(rt, fut)? {
            call_method(rt, fut, &SET_RESULT, &[Value::TRUE])?;
        }
        Ok(())
    }
}

// ── Event ────────────────────────────────────────────────────────────────────────────────

/// `asyncio.locks.Event`.
pub(crate) struct Event;

#[native(py, open, module = "asyncio.locks", firstlineno = 158, bases = ["asyncio.mixins._LoopBoundMixin"],
         fields = ["_value", "_waiters"],
         doc = "Asynchronous equivalent to threading.Event.\n\nClass implementing event objects.  An event manages a flag that can be\nset to true with the set() method and reset to false with the clear()\nmethod.  The wait() method blocks until the flag is true.  The flag is\ninitially false.\n")]
impl Event {
    fn __init__(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let waiters = new_deque(rt, this)?;
        set(rt, this, &WAITERS, waiters)?;
        set(rt, this, &VALUE, Value::FALSE)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let value = get(rt, this, &VALUE)?;
        let extra = if truthy(rt, value)? { "set" } else { "unset" };
        repr_with(rt, Self::PY, Self::PY___REPR__, this, extra)
    }

    #[native(doc = "Return True if and only if the internal flag is true.")]
    fn is_set(this: This, rt: &mut Rt) -> PyResult<Value> {
        get(rt, this.value(), &VALUE)
    }

    #[native(doc = "Set the internal flag to true. All tasks waiting for it to\nbecome true are awakened. Tasks that call wait() once the flag is\ntrue will not block at all.\n")]
    fn set(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let value = get(rt, this, &VALUE)?;
        if !truthy(rt, value)? {
            set(rt, this, &VALUE, Value::TRUE)?;
            let waiters = get(rt, this, &WAITERS)?;
            let iterator = objects::container::iter(rt, waiters)?;
            while let Some(fut) = objects::container::next(rt, iterator)? {
                if !done(rt, fut)? {
                    call_method(rt, fut, &SET_RESULT, &[Value::TRUE])?;
                }
            }
        }
        Ok(())
    }

    #[native(doc = "Reset the internal flag to false. Subsequently, tasks calling\nwait() will block until set() is called to set the internal flag\nto true again.")]
    fn clear(this: This, rt: &mut Rt) -> PyResult<()> {
        set(rt, this.value(), &VALUE, Value::FALSE)
    }

    #[native(attr)]
    fn wait(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Event", "wait")
    }
}

// ── Condition ────────────────────────────────────────────────────────────────────────────

/// `asyncio.locks.Condition`.
pub(crate) struct Condition;

#[native(py, open, module = "asyncio.locks", firstlineno = 219,
         bases = ["asyncio.locks._ContextManagerMixin", "asyncio.mixins._LoopBoundMixin"],
         fields = ["_lock", "_waiters", "acquire", "locked", "release"],
         doc = "Asynchronous equivalent to threading.Condition.\n\nThis class implements condition variable objects. A condition variable\nallows one or more tasks to wait until they are notified by another\ntask.\n\nA new Lock object is created and used as the underlying lock.\n")]
impl Condition {
    #[native(signature = "(self, lock=None)")]
    fn __init__(this: This, rt: &mut Rt, lock: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let lock = match lock {
            Some(lock) if !lock.is_none() => lock,
            _ => {
                let class = LOCK_CLASS.get_for(rt, this)?;
                call(rt, class, &[])?
            }
        };
        set(rt, this, &LOCK, lock)?;
        // Export the lock's locked(), acquire() and release() methods.
        for name in [&LOCKED, &ACQUIRE, &RELEASE] {
            let method = get(rt, lock, name)?;
            set(rt, this, name, method)?;
        }
        let waiters = new_deque(rt, this)?;
        set(rt, this, &WAITERS, waiters)
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let locked = call_method(rt, this, &LOCKED, &[])?;
        let extra = if truthy(rt, locked)? { "locked" } else { "unlocked" };
        repr_with(rt, Self::PY, Self::PY___REPR__, this, extra)
    }

    #[native(attr)]
    fn wait(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Condition", "wait")
    }

    #[native(attr)]
    fn wait_for(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Condition", "wait_for")
    }

    #[native(signature = "(self, n=1)", doc = "By default, wake up one task waiting on this condition, if any.\nIf the calling task has not acquired the lock when this method\nis called, a RuntimeError is raised.\n\nThis method wakes up n of the tasks waiting for the condition\n variable; if fewer than n are waiting, they are all awoken.\n\nNote: an awakened task does not actually return from its\nwait() call until it can reacquire the lock. Since notify() does\nnot release the lock, its caller should.\n")]
    fn notify(this: This, rt: &mut Rt, n: Option<Value>) -> PyResult<()> {
        Self::notify_n(rt, this.value(), n.unwrap_or_else(|| small(1)))
    }

    fn _notify(this: This, rt: &mut Rt, n: Value) -> PyResult<()> {
        Self::wake(rt, this.value(), n)
    }

    #[native(doc = "Wake up all tasks waiting on this condition. This method acts\nlike notify(), but wakes up all waiting tasks instead of one. If the\ncalling task has not acquired the lock when this method is called,\na RuntimeError is raised.\n")]
    fn notify_all(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let waiters = get(rt, this, &WAITERS)?;
        let count = objects::container::len(rt, waiters)?;
        let count = objects::int::from_i64(rt, i64::try_from(count).unwrap_or(i64::MAX))?;
        let found = protocol::method(rt, this, &NOTIFY)?;
        if found.is(Self::PY_NOTIFY) {
            return Self::notify_n(rt, this, count);
        }
        found.call(rt, &[count], Value::NONE).map(drop)
    }
}

impl Condition {
    /// `Condition.notify(n)`.
    fn notify_n(rt: &mut Rt, this: Value, n: Value) -> PyResult<()> {
        let locked = call_method(rt, this, &LOCKED, &[])?;
        if !truthy(rt, locked)? {
            return Err(rt.raise(Exc::RuntimeError, "cannot notify on un-acquired lock"));
        }
        let found = protocol::method(rt, this, &NOTIFY_INNER)?;
        if found.is(Self::PY__NOTIFY) {
            return Self::wake(rt, this, n);
        }
        found.call(rt, &[n], Value::NONE).map(drop)
    }

    /// `Condition._notify(n)`.
    fn wake(rt: &mut Rt, this: Value, n: Value) -> PyResult<()> {
        let mut idx = small(0);
        let waiters = get(rt, this, &WAITERS)?;
        let iterator = objects::container::iter(rt, waiters)?;
        while let Some(fut) = objects::container::next(rt, iterator)? {
            if compare::compare_bool(rt, idx, n, RichOp::Ge)? {
                break;
            }
            if !done(rt, fut)? {
                idx = number::inplace_op(rt, BinOp::Add, idx, small(1))?;
                call_method(rt, fut, &SET_RESULT, &[Value::FALSE])?;
            }
        }
        Ok(())
    }
}

// ── Semaphore ────────────────────────────────────────────────────────────────────────────

/// `asyncio.locks.Semaphore`.
pub(crate) struct Semaphore;

#[native(py, open, module = "asyncio.locks", firstlineno = 352,
         bases = ["asyncio.locks._ContextManagerMixin", "asyncio.mixins._LoopBoundMixin"], fields = ["_value", "_waiters"],
         doc = "A Semaphore implementation.\n\nA semaphore manages an internal counter which is decremented by each\nacquire() call and incremented by each release() call.  The counter\ncan never go below zero; when acquire() finds that it is zero, it\nblocks, waiting until some other thread calls release().\n\nSemaphores also support the context management protocol.\n\nThe optional argument gives the initial value for the internal\ncounter; it defaults to 1. If the value given is less than 0,\nValueError is raised.\n")]
impl Semaphore {
    #[native(signature = "(self, value=1)")]
    fn __init__(this: This, rt: &mut Rt, value: Option<Value>) -> PyResult<()> {
        Self::init(rt, this.value(), value.unwrap_or_else(|| small(1)))
    }

    fn __repr__(this: This, rt: &mut Rt) -> PyResult<Value> {
        let this = this.value();
        let locked = call_method(rt, this, &LOCKED, &[])?;
        let extra = if truthy(rt, locked)? {
            "locked".to_owned()
        } else {
            let value = get(rt, this, &VALUE)?;
            format!("unlocked, value:{}", to_text(rt, value)?)
        };
        repr_with(rt, Self::PY, Self::PY___REPR__, this, &extra)
    }

    #[native(doc = "Returns True if semaphore cannot be acquired immediately.")]
    fn locked(this: This, rt: &mut Rt) -> PyResult<Value> {
        // Due to state, or FIFO rules (must allow others to run first).
        let this = this.value();
        let value = get(rt, this, &VALUE)?;
        let zero = compare::rich_compare(rt, value, small(0), RichOp::Eq)?;
        if truthy(rt, zero)? {
            return Ok(zero);
        }
        let waiters = get(rt, this, &WAITERS)?;
        if !truthy(rt, waiters)? {
            return Ok(Value::FALSE);
        }
        let iterator = objects::container::iter(rt, waiters)?;
        while let Some(waiter) = objects::container::next(rt, iterator)? {
            let cancelled = call_method(rt, waiter, &CANCELLED, &[])?;
            if !truthy(rt, cancelled)? {
                return Ok(Value::TRUE);
            }
        }
        Ok(Value::FALSE)
    }

    #[native(attr)]
    fn acquire(rt: &mut Rt) -> PyResult<Value> {
        held(rt, "Semaphore", "acquire")
    }

    #[native(doc = "Release a semaphore, incrementing the internal counter by one.\n\nWhen it was zero on entry and another task is waiting for it to\nbecome larger than zero again, wake up that task.\n")]
    fn release(this: This, rt: &mut Rt) -> PyResult<()> {
        Self::release_one(rt, this.value())
    }

    #[native(doc = "Wake up the first waiter that isn't done.")]
    fn _wake_up_next(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::wake_up_next(rt, this.value()).map(Value::from_bool)
    }
}

impl Semaphore {
    /// `Semaphore.__init__(value)`.
    fn init(rt: &mut Rt, this: Value, value: Value) -> PyResult<()> {
        if compare::compare_bool(rt, value, small(0), RichOp::Lt)? {
            return Err(rt.raise(Exc::ValueError, "Semaphore initial value must be >= 0"));
        }
        set(rt, this, &WAITERS, Value::NONE)?;
        set(rt, this, &VALUE, value)
    }

    /// `Semaphore.release`.
    fn release_one(rt: &mut Rt, this: Value) -> PyResult<()> {
        let value = get(rt, this, &VALUE)?;
        let value = number::inplace_op(rt, BinOp::Add, value, small(1))?;
        set(rt, this, &VALUE, value)?;
        let found = protocol::method(rt, this, &WAKE_UP_NEXT)?;
        if found.is(Self::PY__WAKE_UP_NEXT) {
            return Self::wake_up_next(rt, this).map(drop);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }

    /// `Semaphore._wake_up_next`.
    fn wake_up_next(rt: &mut Rt, this: Value) -> PyResult<bool> {
        let waiters = get(rt, this, &WAITERS)?;
        if !truthy(rt, waiters)? {
            return Ok(false);
        }
        let iterator = objects::container::iter(rt, waiters)?;
        while let Some(fut) = objects::container::next(rt, iterator)? {
            if !done(rt, fut)? {
                let value = get(rt, this, &VALUE)?;
                let value = number::inplace_op(rt, BinOp::Sub, value, small(1))?;
                set(rt, this, &VALUE, value)?;
                call_method(rt, fut, &SET_RESULT, &[Value::TRUE])?;
                // `fut` is now `done()` and not `cancelled()`.
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// `asyncio.locks.BoundedSemaphore`.
pub(crate) struct BoundedSemaphore;

#[native(py, open, module = "asyncio.locks", firstlineno = 451, bases = [Semaphore], fields = ["_bound_value"],
         doc = "A bounded semaphore implementation.\n\nThis raises ValueError in release() if it would increase the value\nabove the initial value.\n")]
impl BoundedSemaphore {
    #[native(signature = "(self, value=1)")]
    fn __init__(this: This, rt: &mut Rt, value: Option<Value>) -> PyResult<()> {
        let this = this.value();
        let value = value.unwrap_or_else(|| small(1));
        set(rt, this, &BOUND_VALUE, value)?;
        let found = protocol::super_method(rt, Self::PY, Self::PY___INIT__, this, &INIT)?;
        if found.is(Semaphore::PY___INIT__) {
            return Semaphore::init(rt, this, value);
        }
        found.call(rt, &[value], Value::NONE).map(drop)
    }

    #[native(doc = "Release a semaphore, incrementing the internal counter by one.\n\nWhen it was zero on entry and another task is waiting for it to\nbecome larger than zero again, wake up that task.\n")]
    fn release(this: This, rt: &mut Rt) -> PyResult<()> {
        let this = this.value();
        let value = get(rt, this, &VALUE)?;
        let bound = get(rt, this, &BOUND_VALUE)?;
        if compare::compare_bool(rt, value, bound, RichOp::Ge)? {
            return Err(rt.raise(Exc::ValueError, "BoundedSemaphore released too many times"));
        }
        let found = protocol::super_method(rt, Self::PY, Self::PY_RELEASE, this, &RELEASE)?;
        if found.is(Semaphore::PY_RELEASE) {
            return Semaphore::release_one(rt, this);
        }
        found.call(rt, &[], Value::NONE).map(drop)
    }
}

// ── the module body ──────────────────────────────────────────────────────────────────────

/// Builds `asyncio.locks` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(&mut vm.rt, &["Lock", "Event", "Condition", "Semaphore", "BoundedSemaphore", "Barrier"])?;
    bind_name(vm, target, "__all__", all)?;
    for name in ["collections", "enum"] {
        let imported = import(vm, name)?;
        bind_name(vm, target, name, imported)?;
    }
    import_sibling(vm, target, "exceptions", "asyncio.exceptions")?;
    import_sibling(vm, target, "mixins", "asyncio.mixins")?;
    members::instantiate(vm, target, &members::ASYNCIO__LOCKS)?;
    take_holders(vm, target, &HOLDERS, &["Lock", "Event", "Condition", "Semaphore"])?;
    for (name, class) in [
        ("Lock", Lock::PY),
        ("Event", Event::PY),
        ("Condition", Condition::PY),
        ("Semaphore", Semaphore::PY),
        ("BoundedSemaphore", BoundedSemaphore::PY),
    ] {
        let made = class.create(vm, target)?;
        bind_name(vm, target, name, made)?;
    }
    vm.set_state(&HOLDERS, Value::UNBOUND);
    Ok(())
}
