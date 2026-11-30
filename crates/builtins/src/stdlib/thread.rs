//! `_thread`: OS threads, locks, thread handles and thread-local data (ADR 0088,
//! docs/design/threads.md §10).
//!
//! Threads run under the interpreter's GIL ([`vm::gil`]). Lock and handle state lives in the
//! objects' fields and changes only under the GIL; a thread that has to wait parks on the
//! object's address ([`VmThread::park`]) with the GIL released, and the thread that releases the
//! lock, puts the item or ends wakes it. Waits of the main thread return when a signal arrives,
//! run the Python handlers and continue, as CPython's.

#[cfg(not(target_os = "emscripten"))]
use std::ffi::{CStr, CString, c_char, c_int};
use std::time::{Duration, Instant};

use abi::Value;
use objects::structseq::StructSeqField;
use objects::typeops::StaticTypeSpec;
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute,
    attrs, call, dict, instance, int, intern, list, mro, number, repr, string, structseq, tuple,
    typeops,
};
use vm::gil::Wait;
use vm::{StateKey, TypeKey, VmThread};

/// Registry identity of the primitive mutex type.
pub static LOCK_TYPE: TypeKey = TypeKey::new("_thread.lock");
/// Registry identity of the reentrant mutex type.
pub static RLOCK_TYPE: TypeKey = TypeKey::new("_thread.RLock");
/// Registry identity of the thread-local storage type.
pub static LOCAL_TYPE: TypeKey = TypeKey::new("_thread._local");
/// Registry identity of joinable thread handles.
pub static HANDLE_TYPE: TypeKey = TypeKey::new("_thread._ThreadHandle");
/// Registry identity of the exception-hook argument record.
pub static EXCEPT_ARGS_TYPE: TypeKey = TypeKey::new("_thread._ExceptHookArgs");

/// The default stack size of new threads (`stack_size()`; 0 = the platform default).
pub static THREAD_STATE: StateKey = StateKey::new("_thread.state");
/// Threads started by `_thread` that are still running (`_count()`).
static RUNNING: StateKey = StateKey::new("_thread.running");
/// Handles of the non-daemon threads still running, which `_shutdown()` joins.
static SHUTDOWN_HANDLES: StateKey = StateKey::new("_thread.shutdown_handles");
/// Handles of every thread still running, which the child of a fork marks done.
static ALL_HANDLES: StateKey = StateKey::new("_thread.handles");

const TIMEOUT_MAX: f64 = 9_223_372_036.0;
/// Lock field: the acquisition count (0 when free).
const COUNT: usize = 0;
/// Lock field: the owner's ident while held.
const OWNER: usize = 1;
/// Bound exit retained by an exact lock for the internal `WITH_EXIT` register.
const CONTEXT_EXIT: usize = 2;
/// Handle field: the thread's ident, `None` before it starts.
const IDENT: usize = 0;
/// Handle field: whether the thread finished.
const DONE: usize = 1;
/// `_local` field: the `__dict__` slot, holding the running thread's dict while an attribute
/// is accessed.
const LOCAL_DICT: usize = 0;
/// `_local` field: the dicts of every thread that touched it, by thread serial.
const LOCAL_DICTS: usize = 1;
/// `_local` field: the positional and keyword arguments of the construction, for `__init__`.
const LOCAL_ARGS: usize = 2;
/// `_local` field: the keyword names of [`LOCAL_ARGS`] (a tuple, or `None`).
const LOCAL_KWNAMES: usize = 3;
/// Key of the thread dict entry listing weak references to the `_local`s with a dict for the
/// thread.
const LOCALS_KEY: &str = "_thread._locals";
/// The native stack of a thread started without `stack_size()`: CPython's macOS default.
const DEFAULT_THREAD_STACK: usize = 16 << 20;

unsafe extern "C" {
    fn pthread_self() -> usize;
    #[cfg(target_os = "macos")]
    fn pthread_threadid_np(thread: *mut std::ffi::c_void, id: *mut u64) -> c_int;
    #[cfg(target_os = "macos")]
    fn pthread_setname_np(name: *const c_char) -> c_int;
    #[cfg(not(target_os = "emscripten"))]
    fn pthread_getname_np(thread: usize, name: *mut c_char, len: usize) -> c_int;
    #[cfg(not(any(target_os = "macos", target_os = "emscripten")))]
    fn gettid() -> c_int;
    #[cfg(not(any(target_os = "macos", target_os = "emscripten")))]
    fn pthread_setname_np(thread: usize, name: *const c_char) -> c_int;
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_thread initialized")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("_thread native instance").get(index)
}

fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("_thread native instance")
        .set(rt, index, value);
}

fn integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

fn count(rt: &Rt, this: Value) -> i64 {
    int::to_i64(field(rt, this, COUNT)).expect("native lock count")
}

/// `PyThread_get_thread_ident`: the calling thread's `threading.get_ident()`.
pub(crate) fn ident() -> i64 {
    // SAFETY: pthread_self is valid on every host thread.
    unsafe { pthread_self() as i64 }
}

fn owned(rt: &Rt, this: Value) -> bool {
    count(rt, this) > 0 && int::to_i64(field(rt, this, OWNER)) == Some(ident())
}

fn reentrant(rt: &mut Rt, this: Value) -> bool {
    let ty = registered(rt, &RLOCK_TYPE);
    mro::is_subtype(rt.type_of(this), ty)
}

/// The parking key of an object: its address (objects never move, and a waiter keeps the
/// object alive).
const fn key(this: Value) -> usize {
    this.addr()
}

fn lock_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    // Clinic rejects arguments unless a subclass overrides __init__ to accept them.
    let object_init = rt.ty(BuiltinType::Object).slot(Slot::Init);
    if class.slot(Slot::Init) == object_init {
        let name = if class == registered(rt, &LOCK_TYPE) {
            "lock"
        } else {
            "RLock"
        };
        let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
        if args.len() > keywords {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() takes no positional arguments"),
            ));
        }
        if keywords != 0 {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() takes no keyword arguments"),
            ));
        }
    }
    let result = instance::new(rt, class)?;
    set(rt, result, COUNT, Value::int(0).expect("zero"));
    set(rt, result, OWNER, Value::int(0).expect("zero"));
    Ok(result)
}

fn allocate_lock(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let class = registered(rt, &LOCK_TYPE).value(rt);
    lock_new(rt, class, &[], Value::NONE)
}

fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let keyword_count = keywords.map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut result = Value::padded::<N>(&args[..positional]);
    if let Some(keywords) = keywords {
        for index in 0..keyword_count {
            let key = tuple::item(keywords, index);
            let text = Gc::<string::Str>::downcast(key)
                .expect("keyword name")
                .to_string();
            let Some(parameter) = parameters.iter().position(|name| *name == text) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{text}'"),
                ));
            };
            if !result[parameter].is_missing() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for {name}() given by name ('{text}') and position ({})",
                        parameter + 1
                    ),
                ));
            }
            result[parameter] = args[positional + index];
        }
    }
    for index in 0..required {
        if result[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(result)
}

/// A lock timeout in seconds, converted like `_PyTime_FromSecondsObject` with
/// `_PyTime_ROUND_TIMEOUT`.
fn timeout(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let nanoseconds =
        super::time::object_to_ns(rt, value, 1_000_000_000, super::time::Round::Timeout)?;
    Ok(nanoseconds as f64 / 1e9)
}

/// Takes the lock for the calling thread if it is free (or, for an `RLock`, owned by it).
fn try_take(rt: &mut Rt, this: Value, recursive: bool) -> PyResult<bool> {
    let current = count(rt, this);
    if current != 0 && !(recursive && owned(rt, this)) {
        return Ok(false);
    }
    let next = current
        .checked_add(1)
        .ok_or_else(|| rt.raise(Exc::OverflowError, "Internal lock count overflowed"))?;
    let next = int::from_i64(rt, next)?;
    // Primitive locks may be released by any thread and never inspect their owner.
    if recursive {
        let owner = int::from_i64(rt, ident())?;
        set(rt, this, OWNER, owner);
    }
    set(rt, this, COUNT, next);
    Ok(true)
}

/// A waiter gives up (deadline, exception) while the lock is free: the wake-up it may have
/// consumed goes to the next waiter.
fn pass_on(rt: &mut Rt, this: Value) {
    if count(rt, this) == 0 {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.unpark_one(key(this));
    }
}

/// After a wait that ended with its condition met (or a call that tripped a signal), on the
/// main thread: signal handlers that became due meanwhile run now, as CPython runs them right after the call returns (its
/// eval-breaker check after C calls), so their exception leaves the call that waited.
pub(crate) fn after_wait(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if (vm.is_main_thread() && vm.rt.thread().pending_poll() & abi::Thread::POLL_SIGNAL != 0)
        || vm.has_pending_stop()
    {
        vm.service_poll()?;
    }
    Ok(())
}

/// Waits for `this` to become free until `deadline`, with the GIL released; on the main
/// thread a signal runs the Python handlers (their exception propagates).
fn wait_free(rt: &mut Rt, this: Value, deadline: Option<Instant>) -> PyResult<()> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.gil().finalizing() {
        // Only the finalizing thread runs Python now, so nobody can release the lock.
        return Err(rt.raise(
            Exc::PythonFinalizationError,
            "cannot acquire lock at interpreter finalization",
        ));
    }
    let outcome = vm.park(Some(key(this)), deadline);
    #[cfg(target_os = "emscripten")]
    if outcome == Wait::Unavailable {
        return Err(vm.rt.raise(Exc::RuntimeError, "cannot block waiting for a lock"));
    }
    if outcome == Wait::Interrupted
        && let Err(raised) = vm.service_poll()
    {
        pass_on(rt, this);
        return Err(raised);
    }
    Ok(())
}

fn acquire(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [blocking, duration] = bind(rt, "acquire", args, names, ["blocking", "timeout"], 0)?;
    let blocking = blocking.is_missing() || number::truthy(rt, blocking)?;
    let duration = if duration.is_missing() {
        -1.0
    } else {
        timeout(rt, duration)?
    };
    if !blocking && duration != -1.0 {
        return Err(rt.raise(
            Exc::ValueError,
            "can't specify a timeout for a non-blocking call",
        ));
    }
    if duration < 0.0 && duration != -1.0 {
        return Err(rt.raise(
            Exc::ValueError,
            "timeout value must be a non-negative number",
        ));
    }
    Ok(Value::from_bool(take(rt, this, blocking, duration)?))
}

/// The lock half of `acquire` once its arguments are checked: takes `this` (waiting while
/// `blocking`, for `duration` seconds unless it is `-1.0`) and reports whether it did.
fn take(rt: &mut Rt, this: Value, blocking: bool, duration: f64) -> PyResult<bool> {
    let recursive = reentrant(rt, this);
    let deadline = if duration >= 0.0 {
        Some(Instant::now() + Duration::from_secs_f64(duration))
    } else {
        None
    };
    let mut waited = false;
    loop {
        if try_take(rt, this, recursive)? {
            if waited {
                after_wait(rt)?;
            }
            return Ok(true);
        }
        if !blocking || deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            pass_on(rt, this);
            return Ok(false);
        }
        wait_free(rt, this, deadline)?;
        waited = true;
    }
}

/// Whether `value` is a `_thread.lock` (the type has no subclasses, and its methods cannot be
/// replaced): the `threading` and `queue` ports then run its operations directly.
pub(crate) fn is_lock(rt: &mut Rt, value: Value) -> bool {
    let lock = registered(rt, &LOCK_TYPE);
    rt.type_of(value) == lock
}

/// Whether a [`is_lock`] lock is held: what `lock.acquire(False)` failing reports, without
/// taking and releasing it.
pub(crate) fn lock_held(rt: &Rt, lock: Value) -> bool {
    count(rt, lock) != 0
}

/// Whether `value` is exactly a `_thread.RLock` (not a subclass, which may override methods).
pub(crate) fn is_exact_rlock(rt: &mut Rt, value: Value) -> bool {
    let rlock = registered(rt, &RLOCK_TYPE);
    rt.type_of(value) == rlock
}

/// `lock.acquire(blocking, timeout)` of a [`is_lock`] or [`is_exact_rlock`] lock, the
/// arguments already valid: `duration` is `-1.0` (no timeout) or a non-negative number of
/// seconds, and only with `blocking`.
pub(crate) fn acquire_lock(rt: &mut Rt, this: Value, blocking: bool, duration: f64) -> PyResult<bool> {
    take(rt, this, blocking, duration)
}

/// `lock.release()` of a [`is_lock`] or [`is_exact_rlock`] lock.
pub(crate) fn release_lock(rt: &mut Rt, this: Value) -> PyResult<()> {
    release(rt, this).map(drop)
}

/// `lock.acquire(True, timeout)`'s conversion of `timeout` (a real number of seconds; `-1`
/// for no timeout) to the `duration` [`acquire_lock`] takes, with its errors (`NaN`, negative,
/// out of range, not a number).
pub(crate) fn lock_timeout(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let duration = timeout(rt, value)?;
    if duration < 0.0 && duration != -1.0 {
        return Err(rt.raise(
            Exc::ValueError,
            "timeout value must be a non-negative number",
        ));
    }
    Ok(duration)
}

fn release(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let recursive = reentrant(rt, this);
    let current = count(rt, this);
    if current == 0 || (recursive && !owned(rt, this)) {
        let message = if recursive {
            "cannot release un-acquired lock"
        } else {
            "release unlocked lock"
        };
        return Err(rt.raise(Exc::RuntimeError, message));
    }
    let next = if recursive { current - 1 } else { 0 };
    let next_value = int::from_i64(rt, next)?;
    set(rt, this, COUNT, next_value);
    if next == 0 {
        set(rt, this, OWNER, Value::int(0).expect("zero"));
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.unpark_one(key(this));
    }
    Ok(Value::NONE)
}

fn locked(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(count(rt, this) != 0))
}

fn lock_exit(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    release(rt, this)
}

fn lock_enter(rt: &mut Rt, this: Value) -> Option<PyResult<Value>> {
    if count(rt, this) != 0 {
        return None;
    }
    let mut exit = field(rt, this, CONTEXT_EXIT);
    if exit.is_unbound() {
        exit = match objects::slots::lookup_special(rt, this, Slot::Exit.name()) {
            Ok(Some(exit)) => exit,
            Ok(None) => return None,
            Err(raised) => return Some(Err(raised)),
        };
        set(rt, this, CONTEXT_EXIT, exit);
    }
    let recursive = reentrant(rt, this);
    match try_take(rt, this, recursive) {
        Ok(true) => Some(Ok(exit)),
        Ok(false) => None,
        Err(raised) => Some(Err(raised)),
    }
}

fn trace_lock_exit(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    (args.len() == 3 && names.is_none()).then(|| release(rt, this))
}

/// The trace body of `acquire` and `__enter__` (no arguments, or a `bool` `blocking`): takes
/// a free lock (an `RLock` its thread owns, too) or, without blocking, reports that it could
/// not; a blocking call on a held lock, which waits, declines before any effect.
fn trace_acquire(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let blocking = match *args {
        [] => true,
        [flag] if flag == Value::TRUE || flag == Value::FALSE => flag == Value::TRUE,
        _ => return None,
    };
    if !names.is_none() {
        return None;
    }
    let recursive = reentrant(rt, this);
    match try_take(rt, this, recursive) {
        Ok(true) => Some(Ok(Value::TRUE)),
        // A failed non-blocking take leaves the lock held: `take`'s hand-over of a wake-up
        // (`pass_on`) does nothing then.
        Ok(false) if !blocking => Some(Ok(Value::FALSE)),
        Ok(false) => None,
        Err(raised) => Some(Err(raised)),
    }
}

/// The trace body of a lock method without arguments that never waits (`release`, `locked`,
/// `_is_owned`, `_recursion_count`, `_release_save`): the method itself.
macro_rules! trace_no_args {
    ($name:ident, $method:ident) => {
        #[doc = concat!("The trace body of [`", stringify!($method), "`].")]
        fn $name(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
            (args.is_empty() && names.is_none()).then(|| $method(rt, this))
        }
    };
}

trace_no_args!(trace_release, release);
trace_no_args!(trace_locked, locked);
trace_no_args!(trace_is_owned, is_owned);
trace_no_args!(trace_recursion_count, recursion_count);
trace_no_args!(trace_release_save, release_save);

/// The trace body of `_acquire_restore` on a free lock with an exact `(count, owner)` tuple
/// of non-negative small ints (what `_release_save` made); anything else declines (a held
/// lock waits, another state converts through `tuple()`).
fn trace_acquire_restore(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let [state] = *args else { return None };
    let state = Gc::<tuple::Tuple>::exact(state).filter(|_| names.is_none())?;
    let [saved_count, saved_owner] = *tuple::as_slice(&state) else { return None };
    let small = |value: Value| value.is_int() && value.as_int() >= 0;
    if count(rt, this) != 0 || !small(saved_count) || !small(saved_owner) {
        return None;
    }
    set(rt, this, COUNT, saved_count);
    set(rt, this, OWNER, saved_owner);
    Some(Ok(Value::NONE))
}

fn lock_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let status = if count(rt, this) == 0 {
        "unlocked"
    } else {
        "locked"
    };
    let address = objects::object_of(this).expect("lock object").as_ptr() as usize;
    let text = if reentrant(rt, this) {
        format!(
            "<{status} _thread.RLock object owner={} count={} at 0x{address:x}>",
            int::to_i64(field(rt, this, OWNER)).expect("owner"),
            count(rt, this)
        )
    } else {
        format!("<{status} _thread.lock object at 0x{address:x}>")
    };
    string::from_str(rt, &text)
}

fn at_fork_reinit(rt: &mut Rt, this: Value) -> PyResult<Value> {
    set(rt, this, COUNT, Value::int(0).expect("zero"));
    set(rt, this, OWNER, Value::int(0).expect("zero"));
    Ok(Value::NONE)
}

fn is_owned(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(owned(rt, this)))
}

fn recursion_count(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if owned(rt, this) {
        Ok(field(rt, this, COUNT))
    } else {
        Ok(Value::int(0).expect("zero"))
    }
}

fn release_save(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if count(rt, this) == 0 {
        return Err(rt.raise(Exc::RuntimeError, "cannot release un-acquired lock"));
    }
    let state = tuple::from_slice(rt, &[field(rt, this, COUNT), field(rt, this, OWNER)])?;
    at_fork_reinit(rt, this)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.unpark_one(key(this));
    Ok(state)
}

fn acquire_restore(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let value = call::call(rt, tuple_type, &[value], Value::NONE)?;
    let state = Gc::<tuple::Tuple>::downcast(value).expect("tuple conversion");
    if tuple::len(state) != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "_acquire_restore() argument 1 must be tuple of length 2, not {}",
                tuple::len(state)
            ),
        ));
    }
    let saved_count = integer(rt, tuple::item(state, 0))?;
    let saved_owner = integer(rt, tuple::item(state, 1))?;
    if saved_count < 0 || saved_owner < 0 {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    let mut waited = false;
    while count(rt, this) > 0 {
        wait_free(rt, this, None)?;
        waited = true;
    }
    let saved_count = int::from_i64(rt, saved_count)?;
    let saved_owner = int::from_i64(rt, saved_owner)?;
    set(rt, this, COUNT, saved_count);
    set(rt, this, OWNER, saved_owner);
    if waited {
        after_wait(rt)?;
    }
    Ok(Value::NONE)
}

/// The weak-reference class `_local`s are tracked with (importing `_weakref` the first time).
fn reference_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if let Some(ty) = vm.registered_type(&super::weakref::REFERENCE_TYPE) {
        return Ok(ty);
    }
    rt.import_module("_weakref")?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(&super::weakref::REFERENCE_TYPE)
        .ok_or_else(|| rt.raise(Exc::SystemError, "_weakref did not register its types"))
}

/// The running thread's serial as an int: the key of its dicts in `_local`s.
fn serial(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let serial = unsafe { VmThread::from_rt(rt) }.thread_serial();
    int::from_i64(rt, i64::try_from(serial).unwrap_or(i64::MAX))
}

/// Creates the running thread's dict of `this` and lists `this` in the thread's dict, so the
/// thread's end removes it (CPython's `_local_create_dummy`).
fn create_local_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let local_dict = dict::new(rt)?;
    let dicts = Gc::<dict::Dict>::downcast(field(rt, this, LOCAL_DICTS)).expect("local dicts");
    let owner = serial(rt)?;
    dict::setitem(rt, dicts, owner, local_dict)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let thread_dict = unsafe { VmThread::from_rt(rt) }.thread_dict()?;
    let name = intern::intern_static(rt, LOCALS_KEY)?;
    let locals = if let Some(found) = dict::lookup(rt, thread_dict, name)? {
        found
    } else {
        let fresh = list::from_slice(rt, &[])?;
        dict::setitem(rt, thread_dict, name, fresh)?;
        fresh
    };
    let class = reference_type(rt)?;
    let reference = weakref::allocate(rt, class, this, Value::NONE, WeakKind::Other)?;
    let reference = reference.value(rt);
    let locals = Gc::<list::List>::downcast(locals).expect("locals list");
    let length = list::len(locals);
    if length >= 32 && length.is_power_of_two() {
        prune_dead_locals(rt, locals)?;
    }
    list::append(rt, locals, reference)?;
    Ok(local_dict)
}

/// Drops the references to `_local`s that died from a thread's list, so a long-lived thread
/// that keeps creating `_local`s does not keep their references forever.
fn prune_dead_locals(rt: &mut Rt, locals: Gc<list::List>) -> PyResult<()> {
    let mut index = list::len(locals);
    while index > 0 {
        index -= 1;
        let dead = list::item_at(locals, index)
            .and_then(Gc::<WeakRef>::downcast)
            .is_some_and(|weak| weak.target().is_none());
        if dead {
            let position = Value::int(index as i64).expect("list index");
            list::delitem(rt, locals, position)?;
        }
    }
    Ok(())
}

/// The running thread's dict of `this`, created on first access, when a type that overrides
/// `__init__` also runs it with the construction's arguments (CPython's `_ldict`).
fn local_dict_of(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let dicts = Gc::<dict::Dict>::downcast(field(rt, this, LOCAL_DICTS)).expect("local dicts");
    let owner = serial(rt)?;
    if let Some(found) = dict::lookup(rt, dicts, owner)? {
        return Ok(found);
    }
    let local_dict = create_local_dict(rt, this)?;
    set(rt, this, LOCAL_DICT, local_dict);
    let base_init = registered(rt, &LOCAL_TYPE).slot(Slot::Init);
    if rt.type_of(this).slot(Slot::Init) != base_init {
        let name = intern::intern_static(rt, "__init__")?;
        let initialized = attrs::generic_getattr(rt, this, name).and_then(|init| {
            let init = init.expect("__init__ on every type");
            let arguments =
                Gc::<tuple::Tuple>::downcast(field(rt, this, LOCAL_ARGS)).expect("arguments");
            let kwnames = field(rt, this, LOCAL_KWNAMES);
            call::call(rt, init, tuple::as_slice(&arguments), kwnames)
        });
        if let Err(raised) = initialized {
            // The next access creates a fresh dict and runs __init__ again.
            let exception = rt.take_exception();
            let _ = dict::delitem(rt, dicts, owner);
            rt.clear_exception();
            let _ = raised;
            return Err(rt.raise_value(exception));
        }
    }
    Ok(local_dict)
}

fn local_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    let local = registered(rt, &LOCAL_TYPE);
    if class.slot(Slot::Init) == local.slot(Slot::Init) && !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "Initialization arguments are not supported"));
    }
    let result = instance::new(rt, class)?;
    let dicts = dict::new(rt)?;
    set(rt, result, LOCAL_DICTS, dicts);
    let arguments = tuple::from_slice(rt, args)?;
    set(rt, result, LOCAL_ARGS, arguments);
    set(rt, result, LOCAL_KWNAMES, names);
    // The creating thread's dict; the type call runs __init__ for this thread.
    let local_dict = create_local_dict(rt, result)?;
    set(rt, result, LOCAL_DICT, local_dict);
    Ok(result)
}

fn local_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let local_dict = local_dict_of(rt, this)?;
    set(rt, this, LOCAL_DICT, local_dict);
    Ok(local_dict)
}

fn name_text(name: Value) -> String {
    Gc::<string::Str>::downcast(name).map_or_else(String::new, |name| name.to_string())
}

fn local_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    local_dict(rt, this)?;
    if let Some(value) = attrs::generic_getattr(rt, this, name)? {
        return Ok(value);
    }
    let message = format!(
        "'{}' object has no attribute '{}'",
        rt.type_name(this),
        name_text(name)
    );
    Err(attrs::attribute_error(rt, this, name, message))
}

/// `__setattr__`/`__delattr__` on the running thread's dict; `__dict__` itself is read-only.
fn local_store(rt: &mut Rt, this: Value, name: Value, value: Option<Value>) -> PyResult<Value> {
    if name_text(name) == "__dict__" {
        return Err(rt.raise(
            Exc::AttributeError,
            format!(
                "'{}' object attribute '__dict__' is read-only",
                rt.type_name(this)
            ),
        ));
    }
    local_dict(rt, this)?;
    attrs::generic_setattr(rt, this, name, value)?;
    Ok(Value::NONE)
}

fn local_setattr(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    local_store(rt, this, args[0], Some(args[1]))
}

fn local_delattr(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    local_store(rt, this, name, None)
}

/// A thread ends: every `_local` it touched forgets the thread's dict (CPython's
/// `clear_locals`), so the values in it can die now.
fn clear_thread_locals(vm: &mut VmThread) {
    let cleared: PyResult<()> = (|| {
        let Some(thread_dict) = vm.existing_thread_dict() else {
            return Ok(());
        };
        let name = intern::intern_static(&mut vm.rt, LOCALS_KEY)?;
        let Some(locals) = dict::lookup(&mut vm.rt, thread_dict, name)? else {
            return Ok(());
        };
        let locals = Gc::<list::List>::downcast(locals).expect("locals list");
        let owner = serial(&mut vm.rt)?;
        let mut index = 0;
        while let Some(reference) = list::item_at(locals, index) {
            index += 1;
            let Some(local) = Gc::<WeakRef>::downcast(reference).and_then(|weak| weak.target())
            else {
                continue;
            };
            let dicts =
                Gc::<dict::Dict>::downcast(field(&vm.rt, local, LOCAL_DICTS)).expect("local dicts");
            if let Some(found) = dict::lookup(&mut vm.rt, dicts, owner)? {
                if field(&vm.rt, local, LOCAL_DICT) == found {
                    set(&vm.rt, local, LOCAL_DICT, Value::NONE);
                }
                dict::delitem(&mut vm.rt, dicts, owner)?;
            }
        }
        dict::delitem(&mut vm.rt, thread_dict, name)
    })();
    if cleared.is_err() {
        vm.rt.clear_exception();
    }
}

fn get_ident(rt: &mut Rt, _: Value) -> PyResult<Value> {
    int::from_i64(rt, ident())
}

fn get_main_thread_ident(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let main = unsafe { VmThread::from_rt(rt) }.main_thread_ident();
    int::from_i64(rt, main as i64)
}

#[cfg(not(target_os = "emscripten"))]
fn get_native_id(rt: &mut Rt, _: Value) -> PyResult<Value> {
    #[cfg(target_os = "macos")]
    let id = {
        let mut id = 0_u64;
        // SAFETY: null means the current pthread; id points to writable storage.
        unsafe { pthread_threadid_np(std::ptr::null_mut(), &raw mut id) };
        id as i64
    };
    #[cfg(not(any(target_os = "macos", target_os = "emscripten")))]
    // SAFETY: gettid has no arguments and reports the current kernel thread id.
    let id = unsafe { gettid() as i64 };
    int::from_i64(rt, id)
}

fn thread_count(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    Ok(unsafe { VmThread::from_rt(rt) }.state(&RUNNING))
}

/// Adds `delta` to the count of running `_thread` threads.
fn add_running(vm: &mut VmThread, delta: i64) {
    let current = vm.state(&RUNNING);
    let current = if current.is_int() {
        current.as_int()
    } else {
        0
    };
    let next = Value::int(current + delta).unwrap_or(Value::int(0).expect("zero"));
    vm.set_state(&RUNNING, next);
}

/// `_thread.daemon_threads_allowed()`: the running interpreter's `allow_daemon_threads`.
fn daemon_threads_allowed(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let allowed = cfg!(not(target_os = "emscripten"))
        && vm::interpreters::config_of(unsafe { VmThread::from_rt(rt) }).allow_daemon_threads;
    Ok(if allowed { Value::TRUE } else { Value::FALSE })
}

/// `_thread._is_main_interpreter()`.
fn is_main_interpreter(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    Ok(
        if vm::interpreters::is_main(unsafe { VmThread::from_rt(rt) }) {
            Value::TRUE
        } else {
            Value::FALSE
        },
    )
}

fn state(rt: &mut Rt) -> Value {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let state = unsafe { VmThread::from_rt(rt) }.state(&THREAD_STATE);
    assert!(!state.is_unbound(), "_thread initialized");
    state
}

fn stack_size(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let old = state(rt);
    let value = args
        .first()
        .copied()
        .unwrap_or(Value::int(0).expect("default size"));
    let value = number::index(rt, value)?;
    let size = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })?;
    // CPython 3.14's minimum includes its own reserved interpreter stack space.
    let minimum = if cfg!(target_os = "macos") {
        53_248
    } else {
        32_768
    };
    if size != 0 && size < minimum {
        return Err(rt.raise(
            Exc::ValueError,
            format!("size must be at least {minimum} bytes"),
        ));
    }
    if cfg!(target_os = "macos") && size % 4096 != 0 {
        return Err(rt.raise(Exc::ValueError, format!("size not valid: {size} bytes")));
    }
    #[cfg(target_os = "emscripten")]
    if size != 0 {
        return Err(rt.raise(Exc::RuntimeError, "can't set a thread stack size on this platform"));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&THREAD_STATE, value);
    Ok(old)
}

#[cfg(not(target_os = "emscripten"))]
fn set_name(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let Some(name) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "set_name() argument 1 must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    // CPython encodes to the filesystem encoding (UTF-8 here) with "replace", cuts the bytes
    // at the platform limit even inside a character, and hands them to pthread as a C string,
    // which ends at the first NUL.
    let errors = intern::intern_static(rt, "replace")?;
    let mut encoded = string::encode(rt, name, Value::MISSING, errors)?;
    let limit = if cfg!(target_os = "macos") { 63 } else { 15 };
    encoded.truncate(limit);
    if let Some(nul) = encoded.iter().position(|&byte| byte == 0) {
        encoded.truncate(nul);
    }
    let c_name = CString::new(encoded).expect("the name ends before its first NUL");
    // SAFETY: the CString is valid throughout the pthread name update.
    #[cfg(target_os = "macos")]
    let result = unsafe { pthread_setname_np(c_name.as_ptr()) };
    // SAFETY: pthread_self returns a live thread, and c_name is null-terminated.
    #[cfg(not(any(target_os = "macos", target_os = "emscripten")))]
    let result = unsafe { pthread_setname_np(pthread_self(), c_name.as_ptr()) };
    if result != 0 {
        return Err(rt.raise(
            Exc::OSError,
            std::io::Error::from_raw_os_error(result).to_string(),
        ));
    }
    Ok(Value::NONE)
}

#[cfg(not(target_os = "emscripten"))]
fn get_name(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut name = [0_u8; 64];
    // SAFETY: pthread_self returns a live thread; name is writable for its full length.
    let result =
        unsafe { pthread_getname_np(pthread_self(), name.as_mut_ptr().cast(), name.len()) };
    if result != 0 {
        return Err(rt.raise(
            Exc::OSError,
            std::io::Error::from_raw_os_error(result).to_string(),
        ));
    }
    // SAFETY: pthread_getname_np writes a terminated string on success.
    let raw = unsafe { CStr::from_ptr(name.as_ptr().cast()) }.to_bytes();
    // `PyUnicode_DecodeFSDefault`: UTF-8 with "surrogateescape".
    let errors = intern::intern_static(rt, "surrogateescape")?;
    objects::bytes::decode(rt, raw, Value::MISSING, errors)
}

fn interrupt_main(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let signal = if let Some(&value) = args.first() {
        integer(rt, value)?
    } else {
        2
    };
    let signal = i32::try_from(signal).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        )
    })?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    super::signal::interrupt_main(unsafe { VmThread::from_rt(rt) }, signal)?;
    // CPython checks its eval breaker right after the call: on the main thread the handler's
    // exception (KeyboardInterrupt) leaves this call.
    after_wait(rt)?;
    Ok(Value::NONE)
}

fn exit_thread(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::SystemExit, objects::ErrArg::Empty))
}

fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

/// Starts an OS thread that calls `function(*args, **kwargs)` (`kwargs` a dict or `None`)
/// and, at its end, completes `handle` (a `_ThreadHandle` or `None`); returns its ident.
fn spawn(rt: &mut Rt, function: Value, args: Value, kwargs: Value, handle: Value) -> PyResult<i64> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.gil().finalizing() {
        return Err(vm.rt.raise(
            Exc::PythonFinalizationError,
            "can't create new thread at interpreter shutdown",
        ));
    }
    let size = vm.state(&THREAD_STATE);
    let size = if size.is_int() && size.as_int() > 0 {
        size.as_int() as usize
    } else {
        DEFAULT_THREAD_STACK
    };
    match vm::threads::spawn(vm, thread_main, [function, args, kwargs, handle], size) {
        Ok(ident) => {
            add_running(vm, 1);
            Ok(ident as i64)
        }
        Err(_) => Err(vm.rt.raise(Exc::RuntimeError, "can't start new thread")),
    }
}

/// Calls `function(*args, **kwargs)` with `args` a tuple and `kwargs` a dict or `None`.
fn call_with(rt: &mut Rt, function: Value, args: Value, kwargs: Value) -> PyResult<Value> {
    let arguments = Gc::<tuple::Tuple>::downcast(args).expect("validated argument tuple");
    let Some(kwargs) = Gc::<dict::Dict>::downcast(kwargs).filter(|kwargs| dict::len(*kwargs) > 0)
    else {
        return call::call(rt, function, tuple::as_slice(&arguments), Value::NONE);
    };
    let mut names = Vec::with_capacity(dict::len(kwargs));
    let mut values = tuple::as_slice(&arguments).to_vec();
    let mut cursor = 0;
    while let Some((name, value)) = dict::next_item(kwargs, &mut cursor) {
        if Gc::<string::Str>::downcast(name).is_none() {
            return Err(rt.raise(Exc::TypeError, "keywords must be strings"));
        }
        names.push(name);
        values.push(value);
    }
    // The dict keeps the names and values alive while the tuples are built and the call runs.
    let kwnames = tuple::from_slice(rt, &names)?;
    let flat = tuple::from_slice(rt, &values)?;
    let flat = Gc::<tuple::Tuple>::downcast(flat).expect("argument tuple");
    call::call(rt, function, tuple::as_slice(&flat), kwnames)
}

/// What a thread started by `_thread` runs once it holds the GIL: the call, CPython's handling
/// of what it raised (`SystemExit` silently, anything else through `sys.unraisablehook`), then
/// the end of its handle.
fn thread_main(vm: &mut VmThread, boot: [Value; 4]) {
    let [function, args, kwargs, handle] = boot;
    if call_with(&mut vm.rt, function, args, kwargs).is_err() {
        if vm.rt.pending_matches(Exc::SystemExit) {
            vm.rt.clear_exception();
        } else {
            let exception = vm.rt.take_exception();
            let description = if let Ok(text) = repr::repr(&mut vm.rt, function) {
                Gc::<string::Str>::downcast(text).map(|text| text.to_string())
            } else {
                vm.rt.clear_exception();
                None
            };
            let _raised = vm.rt.raise_value(exception);
            match description {
                Some(description) => vm::traceback::write_unraisable_message(
                    vm,
                    Value::NONE,
                    &format!("Exception ignored in thread started by {description}"),
                ),
                None => vm::traceback::write_unraisable(vm, Value::NONE),
            }
        }
    }
    // CPython's `PyThreadState_Clear` drops the thread's context before the handle is done,
    // finalizing at once what only that context held (gh-159041); a young collection finds
    // what the thread made. The handle stays rooted by the handle lists until below; the
    // finished call's native frames, below this one, are not scanned.
    if crate::stdlib::contextvars::clear_thread_context(vm) {
        let floor = gc::NativeFloor::capture();
        if vm.finalize_dropped_young(floor.address()).is_err() {
            vm.rt.clear_exception();
        }
    }
    add_running(vm, -1);
    if !handle.is_none() {
        forget_handle(vm, &SHUTDOWN_HANDLES, handle);
        forget_handle(vm, &ALL_HANDLES, handle);
        set(&vm.rt, handle, DONE, Value::TRUE);
        vm.unpark_all(key(handle));
    }
}

/// The handle list under `key` ([`SHUTDOWN_HANDLES`] or [`ALL_HANDLES`]), created on first use.
fn handle_list(vm: &mut VmThread, key: &'static StateKey) -> PyResult<Gc<list::List>> {
    let found = vm.state(key);
    if let Some(handles) = Gc::<list::List>::downcast(found) {
        return Ok(handles);
    }
    let fresh = list::from_slice(&mut vm.rt, &[])?;
    vm.set_state(key, fresh);
    Ok(Gc::<list::List>::downcast(fresh).expect("fresh list"))
}

/// The child side of `fork()` for threads (CPython's `PyOS_AfterFork_Child` with
/// `_PyThread_AfterFork`).
///
/// The forking thread becomes the main thread
/// ([`VmThread::after_fork_child`]) and every other thread's handle is done, so joining a
/// thread that does not exist in the child returns at once. Runs first in the child.
pub fn after_fork_child(vm: &mut VmThread) {
    let was_main = vm.is_main_thread();
    vm.after_fork_child();
    let me = ident();
    let mut survivor = Value::NONE;
    if let Some(handles) = Gc::<list::List>::downcast(vm.state(&ALL_HANDLES)) {
        let mut index = 0;
        while let Some(handle) = list::item_at(handles, index) {
            index += 1;
            if int::to_i64(field(&vm.rt, handle, IDENT)) == Some(me) {
                survivor = handle;
            } else {
                set(&vm.rt, handle, DONE, Value::TRUE);
            }
        }
    }
    retain_only(vm, &ALL_HANDLES, survivor);
    retain_only(vm, &SHUTDOWN_HANDLES, survivor);
    if !vm.state(&RUNNING).is_unbound() {
        let running = Value::int(i64::from(!was_main)).expect("small count");
        vm.set_state(&RUNNING, running);
    }
}

/// Keeps only `survivor` (nothing when it is `None`) in the handle list under `key`.
fn retain_only(vm: &mut VmThread, key: &'static StateKey, survivor: Value) {
    let Some(handles) = Gc::<list::List>::downcast(vm.state(key)) else {
        return;
    };
    let mut index = list::len(handles);
    while index > 0 {
        index -= 1;
        if list::item_at(handles, index) != Some(survivor) {
            let position = Value::int(index as i64).expect("list index");
            if list::delitem(&mut vm.rt, handles, position).is_err() {
                vm.rt.clear_exception();
            }
        }
    }
}

/// Removes `handle` from the handle list under `key`, if listed.
fn forget_handle(vm: &mut VmThread, key: &'static StateKey, handle: Value) {
    let Some(handles) = Gc::<list::List>::downcast(vm.state(key)) else {
        return;
    };
    let mut index = 0;
    while let Some(item) = list::item_at(handles, index) {
        if item == handle {
            let position = Value::int(index as i64).expect("list index");
            if list::delitem(&mut vm.rt, handles, position).is_err() {
                vm.rt.clear_exception();
            }
            return;
        }
        index += 1;
    }
}

fn start_new_thread(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if !callable(rt, args[0]) {
        return Err(rt.raise(Exc::TypeError, "first arg must be callable"));
    }
    if Gc::<tuple::Tuple>::downcast(args[1]).is_none() {
        return Err(rt.raise(Exc::TypeError, "2nd arg must be a tuple"));
    }
    if args.len() == 3 && Gc::<dict::Dict>::downcast(args[2]).is_none() {
        return Err(rt.raise(Exc::TypeError, "optional 3rd arg must be a dictionary"));
    }
    let kwargs = args.get(2).copied().unwrap_or(Value::NONE);
    let ident = spawn(rt, args[0], args[1], kwargs, Value::NONE)?;
    int::from_i64(rt, ident)
}

fn start_joinable_thread(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function, handle, daemon] = bind(
        rt,
        "start_joinable_thread",
        args,
        names,
        ["function", "handle", "daemon"],
        1,
    )?;
    if !callable(rt, function) {
        return Err(rt.raise(Exc::TypeError, "thread function must be callable"));
    }
    let handle = if handle.is_missing() || handle.is_none() {
        let class = registered(rt, &HANDLE_TYPE).value(rt);
        handle_new(rt, class, &[], Value::NONE)?
    } else {
        let ty = registered(rt, &HANDLE_TYPE);
        if rt.type_of(handle) != ty {
            return Err(rt.raise(Exc::TypeError, "'handle' must be a _ThreadHandle"));
        }
        if !field(rt, handle, IDENT).is_none() {
            return Err(rt.raise(Exc::RuntimeError, "thread already started"));
        }
        handle
    };
    let daemon = daemon.is_missing() || number::truthy(rt, daemon)?;
    let empty = tuple::from_slice(rt, &[])?;
    let ident = spawn(rt, function, empty, Value::NONE, handle)?;
    let ident = int::from_i64(rt, ident)?;
    set(rt, handle, IDENT, ident);
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let handles = handle_list(vm, &ALL_HANDLES)?;
    list::append(&mut vm.rt, handles, handle)?;
    if !daemon {
        let handles = handle_list(vm, &SHUTDOWN_HANDLES)?;
        list::append(&mut vm.rt, handles, handle)?;
    }
    Ok(handle)
}

fn handle_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    let result = instance::new(rt, class)?;
    set(rt, result, IDENT, Value::NONE);
    set(rt, result, DONE, Value::FALSE);
    Ok(result)
}

fn make_thread_handle(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "ident must be an integer"));
    }
    let id = integer(rt, value)?;
    if id < 0 {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    let class = registered(rt, &HANDLE_TYPE).value(rt);
    let handle = handle_new(rt, class, &[], Value::NONE)?;
    let id = int::from_i64(rt, id)?;
    set(rt, handle, IDENT, id);
    Ok(handle)
}

fn handle_ident(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let id = field(rt, this, IDENT);
    Ok(if id.is_none() {
        Value::int(0).expect("zero")
    } else {
        id
    })
}

fn handle_is_done(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, DONE))
}

fn handle_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let id = handle_ident(rt, this)?;
    let id = int::to_i64(id).expect("handle identifier");
    string::from_str(rt, &format!("<_thread._ThreadHandle object: ident={id}>"))
}

fn handle_set_done(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if field(rt, this, IDENT).is_none() {
        return Err(rt.raise(Exc::RuntimeError, "thread not started"));
    }
    set(rt, this, DONE, Value::TRUE);
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.unpark_all(key(this));
    Ok(Value::NONE)
}

/// Waits until the thread of `this` ends or `deadline` passes, with the GIL released.
fn join_until(rt: &mut Rt, this: Value, deadline: Option<Instant>) -> PyResult<()> {
    let mut waited = false;
    while field(rt, this, DONE) != Value::TRUE {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(());
        }
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        match vm.park(Some(key(this)), deadline) {
            Wait::Interrupted => vm.service_poll()?,
            #[cfg(target_os = "emscripten")]
            Wait::Unavailable => {
                return Err(vm.rt.raise(Exc::RuntimeError, "cannot block joining a thread"));
            }
            _ => {}
        }
        waited = true;
    }
    if waited {
        after_wait(rt)?;
    }
    Ok(())
}

fn handle_join(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [duration] = bind(rt, "join", args, names, ["timeout"], 0)?;
    let duration = if duration.is_missing() || duration.is_none() {
        -1.0
    } else {
        timeout(rt, duration)?
    };
    if field(rt, this, IDENT).is_none() {
        return Err(rt.raise(Exc::RuntimeError, "thread not started"));
    }
    if field(rt, this, DONE) == Value::TRUE {
        return Ok(Value::NONE);
    }
    if int::to_i64(field(rt, this, IDENT)) == Some(ident()) {
        return Err(rt.raise(Exc::RuntimeError, "Cannot join current thread"));
    }
    // SAFETY: native entry points receive the executing thread's linked runtime.
    if unsafe { VmThread::from_rt(rt) }.gil().finalizing() {
        return Err(rt.raise(
            Exc::PythonFinalizationError,
            "cannot join thread at interpreter shutdown",
        ));
    }
    let deadline = (duration >= 0.0).then(|| Instant::now() + Duration::from_secs_f64(duration));
    join_until(rt, this, deadline)?;
    Ok(Value::NONE)
}

/// `_shutdown()`: joins every non-daemon thread except the caller's, in start order.
fn shutdown(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let me = ident();
    loop {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let Some(handles) = Gc::<list::List>::downcast(vm.state(&SHUTDOWN_HANDLES)) else {
            return Ok(Value::NONE);
        };
        let mut next = None;
        let mut index = 0;
        while let Some(handle) = list::item_at(handles, index) {
            index += 1;
            if field(&vm.rt, handle, DONE) != Value::TRUE
                && int::to_i64(field(&vm.rt, handle, IDENT)) != Some(me)
            {
                next = Some(handle);
                break;
            }
        }
        let Some(handle) = next else {
            return Ok(Value::NONE);
        };
        join_until(rt, handle, None)?;
        // SAFETY: native entry points receive the executing thread's linked runtime.
        forget_handle(unsafe { VmThread::from_rt(rt) }, &SHUTDOWN_HANDLES, handle);
    }
}

fn excepthook(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let ty = registered(rt, &EXCEPT_ARGS_TYPE);
    if rt.type_of(value) != ty {
        return Err(rt.raise(
            Exc::TypeError,
            "_thread.excepthook argument type must be ExceptHookArgs",
        ));
    }
    let args = Gc::<tuple::Tuple>::downcast(value).expect("exception hook tuple");
    if tuple::item(args, 0) == rt.ty(BuiltinType::SystemExit).value(rt) {
        return Ok(Value::NONE);
    }
    let thread = tuple::item(args, 3);
    let mut file = crate::sys::get(rt, "stderr")?.unwrap_or(Value::NONE);
    if file.is_none() {
        if thread.is_none() {
            return Ok(Value::NONE);
        }
        let key = intern::intern_static(rt, "_stderr")?;
        file = attribute::getattr(rt, thread, key)?;
        if file.is_none() {
            return Ok(Value::NONE);
        }
    }
    let label = if thread.is_none() {
        int::from_i64(rt, ident())?
    } else {
        let key = intern::intern_static(rt, "name")?;
        match attribute::getattr_opt(rt, thread, key)? {
            Some(name) => name,
            None => int::from_i64(rt, ident())?,
        }
    };
    let text = objects::repr::to_str(rt, label)?;
    let text = Gc::<string::Str>::downcast(text).expect("thread label");
    let text = string::from_str(rt, &format!("Exception in thread {}:\n", *text))?;
    let key = intern::intern_static(rt, "write")?;
    let write = attribute::getattr(rt, file, key)?;
    call::call(rt, write, &[text], Value::NONE)?;
    let name = intern::intern_static(rt, "traceback")?;
    let module = vm::import::import_name(
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) },
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let key = intern::intern_static(rt, "print_exception")?;
    let print = attribute::getattr(rt, module, key)?;
    let key = intern::intern_static(rt, "file")?;
    let names = tuple::from_slice(rt, &[key])?;
    call::call(
        rt,
        print,
        &[
            tuple::item(args, 0),
            tuple::item(args, 1),
            tuple::item(args, 2),
            file,
        ],
        names,
    )?;
    let key = intern::intern_static(rt, "flush")?;
    let flush = attribute::getattr(rt, file, key)?;
    call::call(rt, flush, &[], Value::NONE)?;
    Ok(Value::NONE)
}

static LOCK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(lock_new)),
    MethodDef::method("acquire", NativeFn::Keywords(acquire))
        .with_doc(
            "Lock the lock. Without argument, this blocks if the lock is already locked (even by the same thread), waiting for another thread to release the lock, and return True once the lock is acquired. With an argument, this will only block if the argument is true, and the return value reflects whether the lock is acquired. The blocking operation is interruptible.",
        )
        .with_trace(trace_acquire),
    MethodDef::method("acquire_lock", NativeFn::Keywords(acquire)).with_trace(trace_acquire),
    MethodDef::method("release", NativeFn::NoArgs(release)).with_trace(trace_release),
    MethodDef::method("release_lock", NativeFn::NoArgs(release)).with_trace(trace_release),
    MethodDef::method("locked", NativeFn::NoArgs(locked)).with_trace(trace_locked),
    MethodDef::method("locked_lock", NativeFn::NoArgs(locked)).with_trace(trace_locked),
    MethodDef::method("__enter__", NativeFn::Keywords(acquire)).with_trace(trace_acquire),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: lock_exit,
        },
    )
    .with_trace(trace_lock_exit),
    MethodDef::method("__repr__", NativeFn::NoArgs(lock_repr)),
    MethodDef::method("_at_fork_reinit", NativeFn::NoArgs(at_fork_reinit)),
];

static RLOCK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(lock_new)),
    MethodDef::method("acquire", NativeFn::Keywords(acquire)).with_trace(trace_acquire),
    MethodDef::method("release", NativeFn::NoArgs(release)).with_trace(trace_release),
    MethodDef::method("locked", NativeFn::NoArgs(locked)).with_trace(trace_locked),
    MethodDef::method("__enter__", NativeFn::Keywords(acquire)).with_trace(trace_acquire),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: lock_exit,
        },
    )
    .with_trace(trace_lock_exit),
    MethodDef::method("__repr__", NativeFn::NoArgs(lock_repr)),
    MethodDef::method("_is_owned", NativeFn::NoArgs(is_owned)).with_trace(trace_is_owned),
    MethodDef::method("_recursion_count", NativeFn::NoArgs(recursion_count))
        .with_trace(trace_recursion_count),
    MethodDef::method("_release_save", NativeFn::NoArgs(release_save))
        .with_trace(trace_release_save),
    MethodDef::method("_acquire_restore", NativeFn::OneArg(acquire_restore))
        .with_trace(trace_acquire_restore),
    MethodDef::method("_at_fork_reinit", NativeFn::NoArgs(at_fork_reinit)),
];

static LOCAL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(local_new)),
    MethodDef::getter("__dict__", local_dict),
    MethodDef::method("__getattribute__", NativeFn::OneArg(local_getattribute)),
    MethodDef::method(
        "__setattr__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: local_setattr,
        },
    ),
    MethodDef::method("__delattr__", NativeFn::OneArg(local_delattr)),
];

static HANDLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(handle_new)),
    MethodDef::getter("ident", handle_ident),
    MethodDef::method("is_done", NativeFn::NoArgs(handle_is_done)),
    MethodDef::method("_set_done", NativeFn::NoArgs(handle_set_done)),
    MethodDef::method("join", NativeFn::Keywords(handle_join)),
    MethodDef::method("__repr__", NativeFn::NoArgs(handle_repr)),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("allocate_lock", NativeFn::NoArgs(allocate_lock)),
    MethodDef::method("allocate", NativeFn::NoArgs(allocate_lock)),
    MethodDef::method("get_ident", NativeFn::NoArgs(get_ident)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("get_native_id", NativeFn::NoArgs(get_native_id)),
    MethodDef::method(
        "_get_main_thread_ident",
        NativeFn::NoArgs(get_main_thread_ident),
    ),
    MethodDef::method("_count", NativeFn::NoArgs(thread_count)),
    MethodDef::method(
        "daemon_threads_allowed",
        NativeFn::NoArgs(daemon_threads_allowed),
    ),
    MethodDef::method(
        "_is_main_interpreter",
        NativeFn::NoArgs(is_main_interpreter),
    ),
    MethodDef::method("_shutdown", NativeFn::NoArgs(shutdown)),
    MethodDef::method(
        "stack_size",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: stack_size,
        },
    ),
    MethodDef::method(
        "interrupt_main",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: interrupt_main,
        },
    ),
    MethodDef::method("exit", NativeFn::NoArgs(exit_thread)),
    MethodDef::method("exit_thread", NativeFn::NoArgs(exit_thread)),
    MethodDef::method(
        "start_new_thread",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: start_new_thread,
        },
    ),
    MethodDef::method(
        "start_new",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: start_new_thread,
        },
    ),
    MethodDef::method(
        "start_joinable_thread",
        NativeFn::Keywords(start_joinable_thread),
    ),
    MethodDef::method("_make_thread_handle", NativeFn::OneArg(make_thread_handle)),
    MethodDef::method("_excepthook", NativeFn::OneArg(excepthook)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("set_name", NativeFn::OneArg(set_name)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("_get_name", NativeFn::NoArgs(get_name)),
];

static EXCEPT_ARGS_FIELDS: [StructSeqField; 4] = [
    StructSeqField::named("exc_type", Some("Exception type")),
    StructSeqField::named("exc_value", Some("Exception value")),
    StructSeqField::named("exc_traceback", Some("Exception traceback")),
    StructSeqField::named("thread", Some("Thread")),
];

fn exception_args_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    structseq::new_type(
        rt,
        &structseq::StructSeqSpec {
            name: "_ExceptHookArgs",
            module: "_thread",
            doc: Some("Arguments passed to threading.excepthook."),
            fields: &EXCEPT_ARGS_FIELDS,
            n_in_sequence: 4,
            constructible: true,
        },
    )
}

/// Creates the native `_thread` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_thread")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides primitive operations to write multi-threaded programs.\nThe 'threading' module provides a more convenient interface.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (key, name, fields, methods, flags) in [
        (
            &LOCK_TYPE,
            "lock",
            3,
            LOCK_METHODS,
            TypeFlags::SUPPORTS_WEAKREF,
        ),
        (
            &RLOCK_TYPE,
            "RLock",
            3,
            RLOCK_METHODS,
            TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        ),
        (
            &LOCAL_TYPE,
            "_local",
            4,
            LOCAL_METHODS,
            TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        ),
        (
            &HANDLE_TYPE,
            "_ThreadHandle",
            2,
            HANDLE_METHODS,
            TypeFlags::NONE,
        ),
    ] {
        let mut layout = instance::layout(fields);
        if name == "_local" {
            layout.dict_field = LOCAL_DICT as u16;
        }
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "_thread",
                doc: None,
                layout,
                flags,
                methods,
            },
            &[],
        )?;
        if name == "lock" || name == "RLock" {
            ty.lock_enter.set(Some(lock_enter));
        }
        vm.register_type(key, ty);
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
        if name == "lock" {
            crate::module::add(vm, module, "LockType", value)?;
        }
    }
    let ty = exception_args_type(&mut vm.rt)?;
    vm.register_type(&EXCEPT_ARGS_TYPE, ty);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "_ExceptHookArgs", value)?;
    // `stack_size()` is the interpreter's setting (CPython's `interp->threads.stacksize`): a
    // re-import of `_thread` keeps it.
    if vm.state(&THREAD_STATE).is_unbound() {
        vm.set_state(&THREAD_STATE, Value::int(0).expect("default stack size"));
    }
    if vm.state(&RUNNING).is_unbound() {
        vm.set_state(&RUNNING, Value::int(0).expect("no thread yet"));
    }
    vm.add_thread_exit_hook(clear_thread_locals);
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    let error = vm.rt.ty(BuiltinType::RuntimeError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    crate::module::add(vm, module, "TIMEOUT_MAX", Value::from_f64(TIMEOUT_MAX))?;
    let name_max = if cfg!(target_os = "macos") { 63 } else { 15 };
    crate::module::add(
        vm,
        module,
        "_NAME_MAXLEN",
        Value::int(name_max).expect("thread name limit"),
    )?;
    Ok(module)
}
