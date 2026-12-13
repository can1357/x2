//! Thread and interpreter state, the GIL functions, locks, thread-specific storage, critical
//! sections, pending calls, recursion checks and the interpreter lifecycle (`pystate.h`,
//! `ceval.h`, `pythread.h`, `lock.h`, `critical_section.h`, `pylifecycle.h`).
//!
//! Threads (`docs/design/threads.md` §12, `docs/contracts/capi.md` §14): every OS thread that
//! uses the C API has a thread state record (CPython's `PyThreadState` plus its binding to a vm
//! thread state). "Holding the GIL" means the thread has an attached record; `PyEval_SaveThread`
//! really releases the GIL (other threads run Python and collect meanwhile) and
//! `PyEval_RestoreThread` takes it back; `PyGILState_Ensure` adopts a thread C code started.
//! `PyMutex` and `PyThread_type_lock` are one-byte locks usable from every thread (they spin,
//! then sleep with back-off; a contended `PyMutex` releases the GIL while it waits), and
//! thread-specific storage is the platform's `pthread_key_t`.
//!
//! The `PyThreadState` struct is public in the headers (`struct _ts`): it keeps CPython's
//! layout (888 bytes on 64-bit hosts) with the fields x2 can keep true filled in (`interp`,
//! `thread_id`, `native_thread_id`, `id`, `dict`, `gilstate_counter`, `exc_info`, the recursion
//! limit); the fields that mirror CPython's evaluation loop stay zero.

use core::cell::RefCell;
use core::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use core::hint::spin_loop;
use core::mem::{MaybeUninit, offset_of, size_of};
use core::ptr::{self, NonNull, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicUsize, Ordering};
use std::collections::VecDeque;
use std::ffi::CString;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use abi::{Thread, Value};
use objects::{Exc, Gc, PyResult, Rt, dict, repr, string::Str};
use vm::gil::{self, Gil};
use vm::state::Detached;
use vm::threads::{ThreadReaders, ThreadState};
use vm::{Interpreter, VmThread};

use crate::CallScope;
use crate::ffi::{Py_ssize_t, PyGILState_LOCKED, PyGILState_STATE, PyGILState_UNLOCKED, PyObject};
use crate::mirror::{self, MirrorKind};
use crate::refcnt;

// ---------------------------------------------------------------------------------------
// C structures
// ---------------------------------------------------------------------------------------

/// `_PyErr_StackItem`: one entry of a thread's handled-exception stack.
#[repr(C)]
pub struct PyErrStackItem {
    /// The exception being handled in this context (left null: x2 keeps it in the VM).
    pub exc_value: *mut PyObject,
    /// The enclosing entry.
    pub previous_item: *mut Self,
}

/// `PyThreadState` (`struct _ts`), CPython 3.15.2's layout on 64-bit hosts.
#[repr(C)]
pub struct PyThreadState {
    /// Previous thread state of the interpreter.
    pub prev: *mut Self,
    /// Next thread state of the interpreter.
    pub next: *mut Self,
    /// The interpreter.
    pub interp: *mut PyInterpreterState,
    /// CPython's evaluation-breaker word (zero).
    pub eval_breaker: usize,
    /// CPython's status bit field.
    pub status: u32,
    /// Whether the thread holds the GIL.
    pub holds_gil: c_int,
    /// Whether the thread requests the GIL (zero).
    pub gil_requested: c_int,
    /// How the thread state was created.
    pub whence: c_int,
    /// CPython's attachment state.
    pub state: c_int,
    /// CPython's remaining Python recursion depth.
    pub py_recursion_remaining: c_int,
    /// The recursion limit when the thread state was made.
    pub py_recursion_limit: c_int,
    /// CPython's recursion headroom.
    pub recursion_headroom: c_int,
    /// Tracing depth (`PyThreadState_EnterTracing`).
    pub tracing: c_int,
    /// CPython's monitoring event (zero).
    pub what_event: c_int,
    /// CPython's current interpreter frame (null: x2 frames are not CPython frames).
    pub current_frame: *mut c_void,
    /// CPython's base frame (null).
    pub base_frame: *mut c_void,
    /// CPython's profiler bookkeeping (null).
    pub last_profiled_frame: *mut c_void,
    /// CPython's profiler bookkeeping (zero).
    pub last_profiled_frame_seq: usize,
    /// CPython's C profile function (null).
    pub c_profilefunc: *mut c_void,
    /// CPython's C trace function (null).
    pub c_tracefunc: *mut c_void,
    /// CPython's profile object (null).
    pub c_profileobj: *mut PyObject,
    /// CPython's trace object (null).
    pub c_traceobj: *mut PyObject,
    /// CPython's raised exception (null: the error indicator is the runtime's).
    pub current_exception: *mut PyObject,
    /// Top of the handled-exception stack (never null: points at `exc_state`).
    pub exc_info: *mut PyErrStackItem,
    /// The per-thread dict (`PyThreadState_GetDict`), an owned reference or null.
    pub dict: *mut PyObject,
    /// `PyGILState_Ensure` nesting.
    pub gilstate_counter: c_int,
    /// CPython's asynchronous exception (null: x2 keeps it in the VM).
    pub async_exc: *mut PyObject,
    /// `PyThread_get_thread_ident()` of the thread the state belongs to.
    pub thread_id: c_ulong,
    /// The OS thread id of that thread.
    pub native_thread_id: c_ulong,
    /// CPython's trashcan list (null).
    pub delete_later: *mut PyObject,
    /// CPython's critical-section pointer (zero in GIL builds).
    pub critical_section: usize,
    /// CPython's coroutine origin tracking depth (zero).
    pub coroutine_origin_tracking_depth: c_int,
    /// CPython's async generator hooks (null: x2 keeps them in the VM).
    pub async_gen_firstiter: *mut PyObject,
    /// CPython's async generator hooks (null).
    pub async_gen_finalizer: *mut PyObject,
    /// CPython's current context (null: x2 keeps it in `_contextvars`).
    pub context: *mut PyObject,
    /// CPython's context version (zero).
    pub context_ver: u64,
    /// The unique thread state id (`PyThreadState_GetID`).
    pub id: u64,
    /// CPython's data stack (null).
    pub datastack_chunk: *mut c_void,
    /// CPython's data stack (null).
    pub datastack_top: *mut c_void,
    /// CPython's data stack (null).
    pub datastack_limit: *mut c_void,
    /// CPython's data stack (null).
    pub datastack_cached_chunk: *mut c_void,
    /// The bottom entry of the handled-exception stack.
    pub exc_state: PyErrStackItem,
    /// The remaining CPython fields (`current_executor` …
    /// `remote_debugger_support`), zero.
    pub tail: [u8; 584],
}

const _: () = {
    assert!(size_of::<PyThreadState>() == 888);
    assert!(offset_of!(PyThreadState, interp) == 16);
    assert!(offset_of!(PyThreadState, holds_gil) == 36);
    assert!(offset_of!(PyThreadState, current_frame) == 72);
    assert!(offset_of!(PyThreadState, current_exception) == 136);
    assert!(offset_of!(PyThreadState, dict) == 152);
    assert!(offset_of!(PyThreadState, gilstate_counter) == 160);
    assert!(offset_of!(PyThreadState, thread_id) == 176);
    assert!(offset_of!(PyThreadState, coroutine_origin_tracking_depth) == 208);
    assert!(offset_of!(PyThreadState, id) == 248);
    assert!(offset_of!(PyThreadState, exc_state) == 288);
};

/// `PyInterpreterState` (opaque in the headers): one per interpreter bound to the C API
/// (ADR 0113).
#[repr(C)]
pub struct PyInterpreterState {
    /// `PyInterpreterState_GetDict`'s dict, an owned reference or null.
    dict: *mut PyObject,
    /// The first thread state.
    threads_head: *mut PyThreadState,
    /// The interpreter id (`_interpreters.get_current()[0]`; 0 for the main interpreter).
    id: i64,
    /// The runtime area's state of its binding.
    runtime: *mut RuntimeState,
}

/// `PyStatus`: the result of the initialization functions.
#[repr(C)]
pub struct PyStatus {
    /// `_PyStatus_TYPE_OK` (0), `_ERROR` (1) or `_EXIT` (2).
    pub kind: c_int,
    /// The function that failed, or null.
    pub func: *const c_char,
    /// The error message, or null.
    pub err_msg: *const c_char,
    /// The exit code of an `_EXIT` status.
    pub exitcode: c_int,
}

/// `Py_tss_t`: a thread-specific storage key.
#[repr(C)]
pub struct Py_tss_t {
    is_initialized: c_int,
    key: libc::pthread_key_t,
}

/// `PyLockStatus`: the lock could not be acquired.
pub const PY_LOCK_FAILURE: c_int = 0;
/// `PyLockStatus`: the lock was acquired.
pub const PY_LOCK_ACQUIRED: c_int = 1;
/// `PyLockStatus`: the wait was interrupted by a signal.
pub const PY_LOCK_INTR: c_int = 2;

/// `PY_TIMEOUT_MAX`: the largest timeout of `PyThread_acquire_lock_timed`, in microseconds.
#[unsafe(no_mangle)]
pub static PY_TIMEOUT_MAX: i64 = i64::MAX / 1000;

/// `Py_Version`: the runtime version as `PY_VERSION_HEX`.
#[unsafe(no_mangle)]
pub static Py_Version: c_ulong = 0x030F_02F0;

/// `Py_PACK_FULL_VERSION`: a version packed as `PY_VERSION_HEX`.
#[unsafe(no_mangle)]
pub const extern "C" fn Py_PACK_FULL_VERSION(
    x: c_int,
    y: c_int,
    z: c_int,
    level: c_int,
    serial: c_int,
) -> u32 {
    ((x & 0xff).cast_unsigned() << 24)
        | ((y & 0xff).cast_unsigned() << 16)
        | ((z & 0xff).cast_unsigned() << 8)
        | ((level & 0xf).cast_unsigned() << 4)
        | (serial & 0xf).cast_unsigned()
}

/// `Py_PACK_VERSION`: `Py_PACK_FULL_VERSION(x, y, 0, 0, 0)`.
#[unsafe(no_mangle)]
pub const extern "C" fn Py_PACK_VERSION(x: c_int, y: c_int) -> u32 {
    Py_PACK_FULL_VERSION(x, y, 0, 0, 0)
}

/// `PYTHREAD_INVALID_THREAD_ID`.
const INVALID_THREAD_ID: c_ulong = c_ulong::MAX;

const NO_TSTATE: &str = "the function must be called with the GIL held, after Python \
initialization and before Python finalization, but the GIL is released (the current Python \
thread state is NULL)";

// ---------------------------------------------------------------------------------------
// The runtime area's state
// ---------------------------------------------------------------------------------------

/// A `PyUnstable_AtExit` callback.
type AtExitData = unsafe extern "C" fn(*mut c_void);

/// The W13 state of one bound interpreter (created by [`init`], freed at teardown).
pub struct RuntimeState {
    /// The interpreter state.
    interp: *mut PyInterpreterState,
    /// The interpreter.
    interpreter: *mut Interpreter,
    /// The main thread state (never freed before teardown).
    main: *mut Record,
    /// The interpreter's GIL (kept here so threads without it can take it).
    gil: Arc<Gil>,
    /// Owner of the pins behind borrowed frame results (`PyEval_GetGlobals`, …).
    pub holder: *mut PyObject,
    /// The next `PyThreadState.id`.
    next_id: u64,
    /// `PyThread_set_stacksize`'s value (0: the platform default).
    stacksize: usize,
    /// `PyUnstable_AtExit` callbacks, in registration order.
    ll_callbacks: Vec<(AtExitData, usize)>,
}

/// The state of the active binding (`binding::publish`).
static RUNTIME: AtomicPtr<RuntimeState> = AtomicPtr::new(null_mut());

/// The main interpreter's state, while it is bound: pending calls and signals are its.
static MAIN: AtomicPtr<RuntimeState> = AtomicPtr::new(null_mut());

/// The main interpreter's main attachment, for no-GIL notifications.
static MAIN_THREAD: AtomicPtr<ThreadState> = AtomicPtr::new(null_mut());

/// Record lookup for this pthread while its x2 attachment is parked. The common case has
/// one attachment; nested entries into other interpreters keep their own records.
struct RecordCache {
    first: (u64, *mut Record),
    other: Vec<(u64, *mut Record)>,
}

thread_local! {
    static RECORDS: RefCell<RecordCache> = const { RefCell::new(RecordCache {
        first: (0, null_mut()),
        other: Vec::new(),
    }) };
}

/// Records are cached by a never-reused block serial rather than by a recycled address.
fn cached_record(thread: *const ThreadState) -> *mut Record {
    if thread.is_null() {
        return null_mut();
    }
    // SAFETY: the calling pthread's state (running or parked) stays registered.
    let serial = unsafe { (*thread).serial() };
    RECORDS.with_borrow(|cache| {
        if cache.first.0 == serial {
            cache.first.1
        } else {
            cache
                .other
                .iter()
                .find(|&&(id, _)| id == serial)
                .map_or(null_mut(), |&(_, record)| record)
        }
    })
}

fn remember_record(serial: u64, record: *mut Record) {
    RECORDS.with_borrow_mut(|cache| {
        if cache.first.1.is_null() || cache.first.0 == serial {
            cache.first = (serial, record);
        } else if let Some(entry) = cache.other.iter_mut().find(|(id, _)| *id == serial) {
            entry.1 = record;
        } else {
            cache.other.push((serial, record));
        }
    });
}

fn forget_record(record: *mut Record) {
    RECORDS.with_borrow_mut(|cache| {
        if cache.first.1 == record {
            cache.first = cache.other.pop().unwrap_or((0, null_mut()));
        } else if let Some(index) = cache.other.iter().position(|&(_, each)| each == record) {
            cache.other.swap_remove(index);
        }
    });
}

/// Publishes the runtime area's state of the binding made active (null: none).
pub fn publish(state: *mut RuntimeState) {
    RUNTIME.store(state, Ordering::SeqCst);
}

/// The runtime area's state, or `None` before [`init`] and after teardown.
fn state_ptr() -> Option<*mut RuntimeState> {
    let state = RUNTIME.load(Ordering::SeqCst);
    (!state.is_null()).then_some(state)
}

/// The runtime area's state.
///
/// # Safety
/// By the GIL holder after [`init`]; the reference is not kept across calls into C or Python.
pub unsafe fn state<'a>() -> &'a mut RuntimeState {
    match state_ptr() {
        // SAFETY: created in `init`, freed only at teardown (caller contract).
        Some(state) => unsafe { &mut *state },
        None => crate::fatal("the C API is not initialized"),
    }
}

/// True on the main interpreter's main attachment, or before it is bound.
pub fn on_interpreter_thread() -> bool {
    let main = MAIN_THREAD.load(Ordering::Acquire);
    main.is_null() || gil::current_thread_state() == main
}

/// Reads the immutable interpreter link of a running or parked attachment of this pthread.
const fn thread_interpreter(thread: *const ThreadState) -> *mut Interpreter {
    if thread.is_null() {
        return null_mut();
    }
    // SAFETY: this pthread's state stays registered while it is running or parked.
    unsafe { (*(*thread).thread()).interpreter().cast() }
}

/// The binding for this pthread's own attachment, or the main binding for foreign callers.
fn thread_runtime() -> Option<*mut RuntimeState> {
    if gil::holds_gil() {
        return if crate::attached_thread().is_null() {
            None
        } else {
            state_ptr()
        };
    }
    let interp = thread_interpreter(gil::current_thread_state());
    let own = if interp.is_null() {
        None
    } else {
        crate::binding::runtime_of(interp)
    };
    own.or_else(|| {
        let main = MAIN.load(Ordering::Acquire);
        (!main.is_null()).then_some(main)
    })
    .or_else(state_ptr)
}

/// The child of `fork()`: the interpreter of `state` replaced its GIL with `gil`. The old one
/// is leaked, as the interpreter leaks it (a vanished thread may hold its mutex).
///
/// # Safety
/// `state` is a live runtime state; the child has one thread.
pub unsafe fn after_fork_gil(state: *mut RuntimeState, gil: &Arc<Gil>) {
    // SAFETY: caller contract.
    let old = unsafe { core::mem::replace(&mut (*state).gil, Arc::clone(gil)) };
    core::mem::forget(old);
}

/// True when this pthread holds the binding's GIL, or before the C API is bound.
pub fn holds_gil_here() -> bool {
    !crate::is_initialized() || !crate::attached_thread().is_null()
}

/// The C record on the running block, creating it on its first C use.
fn current_record() -> *mut Record {
    let thread = crate::attached_thread();
    if thread.is_null() || state_ptr().is_none() {
        return null_mut();
    }
    // SAFETY: this block is running and holds its interpreter's GIL.
    unsafe {
        let record = crate::thread_data_for(thread).record;
        if !record.is_null() {
            if (*record).ts.holds_gil == 0 {
                attach_record(record);
            }
            return record;
        }
        let record = fresh_record();
        bind_record(record, thread);
        attach_record(record);
        record
    }
}

/// The current thread state, or null.
fn current() -> *mut PyThreadState {
    current_record().cast()
}

/// The main thread state, or null before init.
fn main_tstate() -> *mut PyThreadState {
    // SAFETY: `main` is written once in `init`.
    state_ptr().map_or(null_mut(), |state| unsafe { (*state).main }.cast())
}

/// The interpreter state, or null before init.
fn interpreter() -> *mut PyInterpreterState {
    // SAFETY: `interp` is written once in `init`.
    state_ptr().map_or(null_mut(), |state| unsafe { (*state).interp })
}

/// `PyThread_get_thread_ident`'s value for the calling thread.
fn ident() -> c_ulong {
    // SAFETY: pthread_self is valid on every thread.
    unsafe { libc::pthread_self() as c_ulong }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn pthread_threadid_np(thread: *mut c_void, id: *mut u64) -> c_int;
}

/// The OS id of the calling thread.
fn native_id() -> c_ulong {
    #[cfg(target_os = "macos")]
    {
        let mut id = 0_u64;
        // SAFETY: null selects the calling thread; `id` is writable.
        unsafe { pthread_threadid_np(null_mut(), &raw mut id) };
        id as c_ulong
    }
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: gettid has no preconditions.
        unsafe { libc::gettid() as c_ulong }
    }
}

// ---------------------------------------------------------------------------------------
// Thread state records
// ---------------------------------------------------------------------------------------

/// A thread state: CPython's `PyThreadState` (first, so a record pointer is a `PyThreadState*`)
/// and x2's binding of it to a vm thread state (`docs/design/threads.md` §12.1).
#[repr(C)]
pub struct Record {
    /// The C struct the headers see.
    ts: PyThreadState,
    /// The vm thread state it runs (null until it is first attached on an OS thread).
    vm_state: *mut ThreadState,
    /// The GIL `PyEval_SaveThread` released, taken back by `PyEval_RestoreThread`.
    detached: Option<(*mut VmThread, Detached)>,
    /// An attachment already parked on this pthread before this foreign adoption.
    previous: *mut ThreadState,
    /// The C API adopted the OS thread for this state: ending the state ends the thread's
    /// Python (`PyGILState_Release` at counter 0, `PyThreadState_DeleteCurrent`).
    adopted: bool,
    /// `PyGILState_Ensure` took the GIL while x2 itself had released it on this thread (a
    /// callback from C code that a native function runs without the GIL): the matching
    /// release leaves the GIL to x2's own re-acquisition.
    borrowed: bool,
    /// This detached thread pinned the C API lock to its binding (ADR 0205) because it
    /// released the GIL from per-binding image code; undone on the matching restore.
    pinned: bool,
    /// Non-null when this detached thread incremented a binding's `candidate_detached` count
    /// (ADR 0205); undone by `binding::leave_candidate_detach` on the matching restore.
    candidate_binding: *mut crate::binding::Binding,
    /// Non-zero caller PC (or sentinel on fallback targets) that initiated the current
    /// candidate/promoted detach, preserved across `PyGILState_Ensure`/`PyGILState_Release`.
    detached_caller: usize,
    /// Saved `detached_caller` across a `PyGILState_Ensure`/`PyGILState_Release` pair.
    ensure_caller: usize,
}

/// A thread state of `interp` with the given id, bound to nothing, linked at the head of its
/// list.
fn new_record(interp: *mut PyInterpreterState, id: u64, limit: u32) -> *mut Record {
    let record = Box::into_raw(Box::new(Record {
        // SAFETY: every field of `PyThreadState` is valid when zero (null pointers, zero ints).
        ts: unsafe { MaybeUninit::<PyThreadState>::zeroed().assume_init() },
        vm_state: null_mut(),
        detached: None,
        previous: null_mut(),
        adopted: false,
        borrowed: false,
        pinned: false,
        candidate_binding: null_mut(),
        detached_caller: 0,
        ensure_caller: 0,
    }));
    // SAFETY: fresh allocation; `interp` is the live interpreter state, changed only by the
    // GIL holder.
    unsafe {
        let tstate = &raw mut (*record).ts;
        (*tstate).interp = interp;
        (*tstate).id = id;
        (*tstate).py_recursion_limit = c_int::try_from(limit).unwrap_or(c_int::MAX);
        (*tstate).py_recursion_remaining = (*tstate).py_recursion_limit;
        (*tstate).exc_info = &raw mut (*tstate).exc_state;
        // initialized
        (*tstate).status = 1;
        let head = (*interp).threads_head;
        (*tstate).next = head;
        if !head.is_null() {
            (*head).prev = tstate;
        }
        (*interp).threads_head = tstate;
    }
    record
}

/// A new record with the next id (by the GIL holder, after init).
fn fresh_record() -> *mut Record {
    // SAFETY: after init, by the GIL holder (caller contract).
    let state = unsafe { state() };
    let id = state.next_id;
    state.next_id += 1;
    // SAFETY: records are created with the GIL held by the active attachment.
    let limit = unsafe { (*(*crate::running_thread()).thread()).recursion_limit() };
    new_record(state.interp, id, limit)
}

/// Links a C record to its stable VM attachment.
///
/// # Safety
/// The record is unbound, `vm_state` is live under its interpreter's GIL and has no record.
unsafe fn bind_record(record: *mut Record, vm_state: *mut ThreadState) {
    // SAFETY: caller contract.
    unsafe {
        crate::thread_data_for(vm_state).record = record;
        (*record).vm_state = vm_state;
        (*record).ts.thread_id = (*vm_state).ident() as c_ulong;
        (*record).ts.native_thread_id = (*vm_state).native_id() as c_ulong;
        // bound, bound_gilstate
        (*record).ts.status |= 2 | 8;
    }
}

/// Marks a record attached to the pthread now running its block.
///
/// # Safety
/// `record` is a live record the calling thread holds the GIL with.
unsafe fn attach_record(record: *mut Record) {
    // SAFETY: caller contract.
    unsafe {
        (*record).ts.holds_gil = 1;
        // active
        (*record).ts.status |= 16;
        remember_record((*(*record).vm_state).serial(), record);
    }
}

/// Marks the calling pthread's record detached, without forgetting its identity.
///
/// # Safety
/// `record` is this pthread's attached record.
unsafe fn detach_record(record: *mut Record) {
    // SAFETY: caller contract.
    unsafe {
        (*record).ts.holds_gil = 0;
        (*record).ts.status &= !16;
    }
}

/// Unlinks and frees a thread state other than the main one, releasing its dict.
///
/// # Safety
/// `tstate` is a live record, by the GIL holder; nothing uses it afterwards.
unsafe fn free_thread_state(tstate: *mut PyThreadState) {
    // SAFETY: a live record (caller contract).
    unsafe {
        clear_thread_state(tstate);
        let interp = (*tstate).interp;
        let (prev, next) = ((*tstate).prev, (*tstate).next);
        if prev.is_null() {
            (*interp).threads_head = next;
        } else {
            (*prev).next = next;
        }
        if !next.is_null() {
            (*next).prev = prev;
        }
        let record = tstate.cast::<Record>();
        if let Some(thread) = NonNull::new((*record).vm_state) {
            let data = crate::thread_data_for(thread.as_ptr());
            data.record = null_mut();
        }
        forget_record(record);
        drop(Box::from_raw(record));
    }
}

/// Releases the references a thread state owns.
unsafe fn clear_thread_state(tstate: *mut PyThreadState) {
    // SAFETY: a live thread state (caller contract); the dict is an owned reference.
    unsafe {
        let dict = ptr::replace(&raw mut (*tstate).dict, null_mut());
        refcnt::xdecref(dict);
        // cleared
        (*tstate).status |= 1 << 6;
    }
}

/// Releases and unlinks the record before its VM thread leaves the registry.
pub fn thread_exit(vm: &mut VmThread) {
    let thread = vm.threads().active();
    // SAFETY: the block is live under its interpreter's GIL.
    let Some(data) = (unsafe { crate::existing_thread_data(thread) }) else {
        return;
    };
    let record = data.record.cast::<PyThreadState>();
    if !record.is_null() && record != main_tstate() {
        {
            let _scope = CallScope::enter(&mut vm.rt);
            // SAFETY: the record remains current during callbacks draining this scope.
            unsafe { clear_thread_state(record) };
        }
        // SAFETY: the record belongs to the exiting attachment and cannot outlive it.
        unsafe { free_thread_state(record) };
    }
}

/// Creates the interpreter and main thread states (`docs/contracts/capi.md` §3.2).
pub fn init(rt: &mut Rt) -> PyResult<()> {
    if state_ptr().is_some() {
        return Ok(());
    }
    crate::eval::init();
    // SAFETY: the C API runtime is a VmThread's.
    let vm = unsafe { VmThread::from_rt(rt) };
    // SAFETY: after Core's init; the holder is a private object that never crosses.
    let holder = unsafe {
        mirror::alloc_object(
            &mut vm.rt,
            size_of::<PyObject>(),
            MirrorKind::Object,
            mirror::placeholder_type(),
        )
    }?;
    let interp = Box::into_raw(Box::new(PyInterpreterState {
        dict: null_mut(),
        threads_head: null_mut(),
        id: vm::interpreters::id_of(vm),
        runtime: null_mut(),
    }));
    let main = new_record(interp, 1, vm.rt.thread().recursion_limit());
    let main_vm = vm.threads().main();
    // SAFETY: the main block is live and unbound to a C record; this thread holds its GIL.
    unsafe {
        bind_record(main, main_vm);
        (*main).ts.gilstate_counter = 1;
    }
    let state = Box::into_raw(Box::new(RuntimeState {
        interp,
        interpreter: vm.interpreter_ptr(),
        main,
        gil: Arc::clone(vm.gil()),
        holder,
        next_id: 2,
        stacksize: 0,
        ll_callbacks: Vec::new(),
    }));
    // SAFETY: the interpreter state was made above and is not shared yet.
    unsafe { (*interp).runtime = state };
    if vm::interpreters::is_main(vm) {
        MAIN_THREAD.store(main_vm, Ordering::SeqCst);
        notify_waiting_pending_calls();
        MAIN.store(state, Ordering::SeqCst);
    }
    publish(state);
    crate::binding::set_runtime(state);
    if vm.threads().active() == main_vm {
        // SAFETY: the calling thread runs the main thread state under the GIL.
        unsafe { attach_record(main) };
    }
    vm.at_teardown(teardown);
    Ok(())
}

/// Runs the `PyUnstable_AtExit` callbacks (last registered first) and frees the state.
fn teardown(vm: &mut VmThread) {
    let Some(state) = state_ptr() else {
        return;
    };
    if crate::is_initialized() {
        // SAFETY: the state lives until it is freed below.
        while let Some((func, data)) = unsafe { (*state).ll_callbacks.pop() } {
            let _scope = CallScope::enter(&mut vm.rt);
            // SAFETY: a callback registered with its data pointer.
            unsafe { func(data as *mut c_void) };
        }
        if vm.rt.is_pending() {
            vm.rt.clear_exception();
        }
    }
    if MAIN.load(Ordering::Acquire) == state {
        MAIN_THREAD.store(null_mut(), Ordering::SeqCst);
        MAIN.store(null_mut(), Ordering::SeqCst);
    }
    publish(null_mut());
    crate::binding::set_runtime(null_mut());
    ThreadReaders::synchronize();
    let closing = vm.threads().active();
    // SAFETY: nothing refers to the state any more; the records and interpreter were
    // allocated by this module and are freed once. C references the dicts hold are leaked with
    // the interpreter, as at CPython's finalization; records of threads still running (daemon
    // threads hang in the GIL) are leaked with their threads.
    unsafe {
        let state = Box::from_raw(state);
        let mut record = (*state.interp).threads_head.cast::<Record>();
        while !record.is_null() {
            let next = (*record).ts.next.cast();
            let vm_state = (*record).vm_state;
            if record == state.main || vm_state == closing || vm_state.is_null() {
                if !vm_state.is_null() {
                    crate::thread_data_for(vm_state).record = null_mut();
                }
                forget_record(record);
                drop(Box::from_raw(record));
            }
            record = next;
        }
        drop(Box::from_raw(state.interp));
    }
}

/// Unpublishes the old main poll target before the VM can discard its block in the child.
pub fn before_fork_threads_reset() {
    if state_ptr().is_some_and(|state| MAIN.load(Ordering::Acquire) == state) {
        MAIN_THREAD.store(null_mut(), Ordering::SeqCst);
    }
}

/// Promotes the forking pthread's C record and removes the vanished and unbound records.
pub fn after_fork_child(vm: &VmThread) {
    let Some(state) = state_ptr() else {
        return;
    };
    let survivor = current_record();
    // SAFETY: the survivor runs the only pthread left under the new GIL. Vanished records'
    // VM blocks are already gone; clearing their links lets the record cleanup skip them.
    unsafe {
        (*state).main = survivor;
        (*survivor).ts.thread_id = ident();
        (*survivor).ts.native_thread_id = native_id();
        (*survivor).adopted = false;
        (*survivor).borrowed = false;
        (*survivor).previous = null_mut();
        let mut record = (*(*state).interp).threads_head.cast::<Record>();
        while !record.is_null() {
            let next = (*record).ts.next.cast();
            if record != survivor {
                (*record).vm_state = null_mut();
                free_thread_state(record.cast());
            }
            record = next;
        }
    }
    if MAIN.load(Ordering::Acquire) == state {
        MAIN_THREAD.store(vm.threads().main(), Ordering::SeqCst);
        notify_waiting_pending_calls();
    }
}

// ---------------------------------------------------------------------------------------
// Thread states
// ---------------------------------------------------------------------------------------

/// `PyThreadState_GetUnchecked`: the current thread state, or null.
#[unsafe(no_mangle)]
pub extern "C" fn PyThreadState_GetUnchecked() -> *mut PyThreadState {
    current()
}

/// `PyThreadState_Get`: the current thread state; fatal when there is none.
#[unsafe(no_mangle)]
pub extern "C" fn PyThreadState_Get() -> *mut PyThreadState {
    let tstate = current();
    if tstate.is_null() {
        crate::fatal(&format!("PyThreadState_Get: {NO_TSTATE}"));
    }
    tstate
}

/// `PyThreadState_Swap` helper taking the caller's return address for pin scoping (ADR 0205).
#[cfg(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
))]
unsafe extern "C" fn swap_thread_from_caller(
    tstate: *mut PyThreadState,
    caller_pc: usize,
) -> *mut PyThreadState {
    let old = current();
    if old == tstate {
        return old;
    }
    if !old.is_null() {
        save_thread_from_caller(caller_pc);
    }
    if !tstate.is_null() {
        // SAFETY: caller contract.
        unsafe { PyEval_RestoreThread(tstate) };
    }
    old
}

/// `PyThreadState_Swap`: detaches the current thread state (releasing the GIL) and attaches
/// `tstate` (taking it); returns the previous one.
///
/// # Safety
/// `tstate` is null or a live thread state.
#[cfg_attr(
    any(all(target_arch = "aarch64", unix), all(target_arch = "x86_64", unix)),
    unsafe(naked)
)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Swap(tstate: *mut PyThreadState) -> *mut PyThreadState {
    #[cfg(all(target_arch = "aarch64", unix))]
    core::arch::naked_asm!(
        "mov x1, x30",
        "b {inner}",
        inner = sym swap_thread_from_caller,
    );
    #[cfg(all(target_arch = "x86_64", unix))]
    core::arch::naked_asm!(
        "mov rsi, [rsp]",
        "jmp {inner}",
        inner = sym swap_thread_from_caller,
    );
    #[cfg(not(any(
        all(target_arch = "aarch64", unix),
        all(target_arch = "x86_64", unix)
    )))]
    {
        let old = current();
        if old == tstate {
            return old;
        }
        if !old.is_null() {
            save_thread_fallback();
        }
        if !tstate.is_null() {
            // SAFETY: caller contract.
            unsafe { PyEval_RestoreThread(tstate) };
        }
        old
    }
}

/// `PyThreadState_New`: a new thread state of `interp`, bound to an OS thread by its first
/// `PyEval_RestoreThread` (or `PyThreadState_Swap`).
///
/// # Safety
/// `interp` is null or the interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_New(_interp: *mut PyInterpreterState) -> *mut PyThreadState {
    if state_ptr().is_none() {
        return null_mut();
    }
    fresh_record().cast()
}

/// `PyThreadState_Clear`: releases the references the thread state owns.
///
/// # Safety
/// `tstate` is null or a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Clear(tstate: *mut PyThreadState) {
    if !tstate.is_null() {
        // SAFETY: caller contract.
        unsafe { clear_thread_state(tstate) };
    }
}

/// `PyThreadState_Delete`: frees a thread state that is not current (never the main one); a
/// state the C API adopted an OS thread for leaves the interpreter's threads.
///
/// # Safety
/// `tstate` is a thread state from `PyThreadState_New`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Delete(tstate: *mut PyThreadState) {
    if tstate.is_null() {
        crate::fatal("PyThreadState_Delete: NULL tstate");
    }
    if tstate == current() {
        crate::fatal(&format!(
            "PyThreadState_Delete: tstate {tstate:p} is still current"
        ));
    }
    if tstate == main_tstate() {
        crate::fatal("PyThreadState_Delete: cannot delete the main thread state");
    }
    let record = tstate.cast::<Record>();
    // SAFETY: caller contract; the GIL holder unregisters a vm state that is not running.
    unsafe {
        let vm_state = if (*record).adopted {
            NonNull::new((*record).vm_state)
        } else {
            None
        };
        free_thread_state(tstate);
        if let Some(vm_state) = vm_state {
            let vm = crate::vm();
            if crate::transfer_thread_work(vm.threads().active(), vm_state.as_ptr()) {
                vm.rt.thread().request_poll(Thread::POLL_WEAKREF);
            }
            crate::forget_cached_thread(vm_state.as_ptr());
            drop(vm.unregister_thread(vm_state));
        }
    }
}

/// `PyThreadState_DeleteCurrent`: deletes the current thread state and releases the GIL for
/// good (the state's OS thread runs no more Python).
#[unsafe(no_mangle)]
pub extern "C" fn PyThreadState_DeleteCurrent() {
    let record = current_record();
    if record.is_null() {
        crate::fatal(&format!("_PyThreadState_DeleteCurrent: {NO_TSTATE}"));
    }
    if record.cast::<PyThreadState>() == main_tstate() {
        crate::fatal("_PyThreadState_DeleteCurrent: cannot delete the main thread state");
    }
    // SAFETY: the calling thread's attached record.
    if !unsafe { (*record).adopted } {
        crate::fatal(
            "_PyThreadState_DeleteCurrent: the thread state belongs to a thread x2 started",
        );
    }
    // SAFETY: as above.
    unsafe { end_adopted(record) };
}

/// Ends the Python of the OS thread the C API adopted for `record` (attached on the calling
/// thread): its exit hooks run (freeing the record when it is the thread's own), the record is
/// freed, and the GIL is released for good.
///
/// # Safety
/// `record` is the calling thread's attached, adopted record.
unsafe fn end_adopted(record: *mut Record) {
    // SAFETY: the current record and VM are live until `finish` runs the exit hooks.
    unsafe {
        let vm_state = NonNull::new((*record).vm_state).expect("an adopted record is bound");
        let previous = (*record).previous;
        let gil = Arc::clone(&state().gil);
        vm::threads::finish(crate::vm(), vm_state, &gil);
        gil::set_current_thread_state(previous);
    }
}

/// `PyThreadState_GetDict`: the current thread state's dict (borrowed; made on first use), or
/// null without an exception when there is no current thread state or it cannot be made.
#[unsafe(no_mangle)]
pub extern "C" fn PyThreadState_GetDict() -> *mut PyObject {
    let tstate = current();
    if tstate.is_null() {
        return null_mut();
    }
    // SAFETY: a live thread state; exported-function contract for `rt`.
    unsafe {
        if (*tstate).dict.is_null() {
            let rt = crate::rt();
            if let Ok(value) = dict::new(rt) {
                (*tstate).dict = mirror::new_ref(rt, value);
            }
            if (*tstate).dict.is_null() {
                rt.clear_exception();
            }
        }
        (*tstate).dict
    }
}

/// `PyThreadState_GetInterpreter`: the thread state's interpreter.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_GetInterpreter(
    tstate: *mut PyThreadState,
) -> *mut PyInterpreterState {
    // SAFETY: caller contract.
    unsafe { (*tstate).interp }
}

/// `PyThreadState_GetFrame`: the innermost Python frame of the current thread state (new
/// reference), or null without an exception (also for any other thread state).
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_GetFrame(tstate: *mut PyThreadState) -> *mut PyObject {
    if tstate.is_null() || tstate != current() {
        return null_mut();
    }
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    match crate::eval::current_frame(vm) {
        // SAFETY: exported-function contract.
        Ok(Some(frame)) => unsafe { mirror::new_ref(&mut vm.rt, frame) },
        Ok(None) => null_mut(),
        Err(_) => {
            vm.rt.clear_exception();
            null_mut()
        }
    }
}

/// `PyThreadState_GetID`: the thread state's unique id.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_GetID(tstate: *mut PyThreadState) -> u64 {
    // SAFETY: caller contract.
    unsafe { (*tstate).id }
}

/// `PyThreadState_Next`: the next thread state of the interpreter, or null.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Next(tstate: *mut PyThreadState) -> *mut PyThreadState {
    // SAFETY: caller contract.
    unsafe { (*tstate).next }
}

/// `PyThreadState_EnterTracing`: increments the tracing depth.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_EnterTracing(tstate: *mut PyThreadState) {
    // SAFETY: caller contract.
    unsafe { (*tstate).tracing += 1 };
}

/// `PyThreadState_LeaveTracing`: decrements the tracing depth.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_LeaveTracing(tstate: *mut PyThreadState) {
    // SAFETY: caller contract.
    unsafe { (*tstate).tracing -= 1 };
}

/// `PyThreadState_SetAsyncExc`: schedules `exc` (an exception class; null withdraws a pending
/// one) to be raised at the next safe point of the thread `id`, parked or running; returns the
/// number of thread states modified (0 or 1). As in CPython, a class is instantiated without
/// arguments by the target, and anything else makes the target raise `SystemError`.
///
/// # Safety
/// `exc` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_SetAsyncExc(id: c_ulong, exc: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let exception = if exc.is_null() {
        None
    } else {
        // SAFETY: valid object (caller contract).
        match unsafe { mirror::value(&mut vm.rt, exc) } {
            Ok(value) => Some(value),
            Err(_) => return -1,
        }
    };
    c_int::from(vm.post_async_exception(id, exception))
}

// ---------------------------------------------------------------------------------------
// Interpreter state
// ---------------------------------------------------------------------------------------

/// `PyInterpreterState_Get`: the current interpreter; fatal without a current thread state.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Get() -> *mut PyInterpreterState {
    let tstate = current();
    if tstate.is_null() {
        crate::fatal(&format!("PyInterpreterState_Get: {NO_TSTATE}"));
    }
    // SAFETY: a live thread state.
    unsafe { (*tstate).interp }
}

/// The interpreter state of the main interpreter, or of the current one before the main
/// interpreter is bound.
fn main_interpreter() -> *mut PyInterpreterState {
    let _reader = ThreadReaders::enter();
    let main = MAIN.load(Ordering::SeqCst);
    if main.is_null() {
        return interpreter();
    }
    // SAFETY: the main interpreter's state lives until its teardown; `interp` is written once.
    unsafe { (*main).interp }
}

/// `PyInterpreterState_Main`: the main interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Main() -> *mut PyInterpreterState {
    main_interpreter()
}

/// `PyInterpreterState_Head`: the newest interpreter bound to the C API (the main one when it
/// is the only one), as CPython's list starts with the newest interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Head() -> *mut PyInterpreterState {
    crate::binding::runtimes()
        .first()
        // SAFETY: live runtime states; `interp` is written once in `init`.
        .map_or_else(interpreter, |&state| unsafe { (*state).interp })
}

/// `PyInterpreterState_Next`: the interpreter bound after `interp`, or null.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Next(
    interp: *mut PyInterpreterState,
) -> *mut PyInterpreterState {
    let interps: Vec<*mut PyInterpreterState> = crate::binding::runtimes()
        .into_iter()
        // SAFETY: live runtime states; `interp` is written once in `init`.
        .map(|state| unsafe { (*state).interp })
        .collect();
    interps
        .iter()
        .position(|&each| each == interp)
        .and_then(|index| interps.get(index + 1).copied())
        .unwrap_or_else(null_mut)
}

/// `PyInterpreterState_ThreadHead`: the interpreter's first thread state.
///
/// # Safety
/// `interp` is the interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterState_ThreadHead(
    interp: *mut PyInterpreterState,
) -> *mut PyThreadState {
    // SAFETY: caller contract.
    unsafe { (*interp).threads_head }
}

/// `PyInterpreterState_GetID`: the interpreter's id (0 for the main interpreter);
/// `RuntimeError` and -1 for null.
///
/// # Safety
/// `interp` is null or a live interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterState_GetID(interp: *mut PyInterpreterState) -> i64 {
    if interp.is_null() {
        // The C caller reads the pending exception from the error indicator.
        // SAFETY: exported-function contract.
        let _raised = unsafe { crate::rt() }.raise(Exc::RuntimeError, "no interpreter provided");
        return -1;
    }
    // SAFETY: caller contract.
    unsafe { (*interp).id }
}

/// `PyInterpreterState_GetDict`: the per-interpreter dict (borrowed; made on first use), or
/// null without an exception when it cannot be made.
///
/// # Safety
/// `interp` is the interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterState_GetDict(
    interp: *mut PyInterpreterState,
) -> *mut PyObject {
    // SAFETY: caller contract; exported-function contract for `rt`.
    unsafe {
        if (*interp).dict.is_null() {
            let rt = crate::rt();
            if let Ok(value) = dict::new(rt) {
                (*interp).dict = mirror::new_ref(rt, value);
            }
            if (*interp).dict.is_null() {
                rt.clear_exception();
            }
        }
        (*interp).dict
    }
}

/// `PyInterpreterState_New`: `RuntimeError`; x2's C API has one interpreter per process.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_New() -> *mut PyInterpreterState {
    // The C caller reads the pending exception from the error indicator.
    // SAFETY: exported-function contract.
    let _raised = unsafe { crate::rt() }.raise(
        Exc::RuntimeError,
        "subinterpreters are not supported: the C API has one interpreter per process",
    );
    null_mut()
}

/// `PyInterpreterState_Clear`: releases the per-interpreter dict.
///
/// # Safety
/// `interp` is null or the interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterState_Clear(interp: *mut PyInterpreterState) {
    if interp.is_null() || interp != interpreter() {
        return;
    }
    // SAFETY: the interpreter state; the dict is an owned reference.
    unsafe { refcnt::xdecref(ptr::replace(&raw mut (*interp).dict, null_mut())) };
}

/// `PyInterpreterState_Delete`: fatal for the main interpreter (the only one).
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Delete(_interp: *mut PyInterpreterState) {
    crate::fatal("PyInterpreterState_Delete: cannot delete the main interpreter");
}

/// `Py_NewInterpreter`: null (subinterpreters are not supported).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_NewInterpreter() -> *mut PyThreadState {
    null_mut()
}

/// `Py_NewInterpreterFromConfig`: an error status (subinterpreters are not supported).
///
/// # Safety
/// `tstate_p` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_NewInterpreterFromConfig(
    tstate_p: *mut *mut PyThreadState,
    _config: *const c_void,
) -> PyStatus {
    if !tstate_p.is_null() {
        // SAFETY: caller contract.
        unsafe { *tstate_p = null_mut() };
    }
    PyStatus {
        kind: 1,
        func: c"Py_NewInterpreterFromConfig".as_ptr(),
        err_msg: c"subinterpreters are not supported".as_ptr(),
        exitcode: 0,
    }
}

/// `Py_EndInterpreter`: fatal (there is no subinterpreter to end).
#[unsafe(no_mangle)]
pub extern "C" fn Py_EndInterpreter(_tstate: *mut PyThreadState) {
    crate::fatal("Py_EndInterpreter: not a subinterpreter thread state");
}

// ---------------------------------------------------------------------------------------
// The GIL (`docs/design/threads.md` §12.2)
// ---------------------------------------------------------------------------------------

/// Sentinel `detached_caller` value on targets without return-address capture.
#[cfg(not(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
)))]
const FALLBACK_CALLER: usize = usize::MAX;

/// Releases the GIL and detaches the current thread state, tracking candidate detaches and
/// pinning the C API lock for promoted per-binding images (ADR 0205).
fn save_thread(caller_tag: usize, classify: impl Fn() -> crate::binding::CodeKind) -> *mut PyThreadState {
    use crate::binding::CodeKind;

    let record = current_record();
    if record.is_null() {
        crate::fatal(&format!("PyEval_SaveThread: {NO_TSTATE}"));
    }
    // SAFETY: the calling thread's attached record; it holds the GIL until `detach` returns,
    // and the record is touched afterwards only by this thread.
    unsafe {
        let mut kind = classify();
        if kind == CodeKind::Candidate && crate::binding::is_promoting() {
            // Another binding is waiting for candidate detaches to drain before promoting an
            // image; yield the GIL until promotion completes so tight GIL-released loops
            // cannot starve promotion, then re-classify (promoted images then pin normally).
            let vm = crate::vm();
            let floor = vm.driver_native_sp().addr();
            let vm = ptr::from_mut(vm);
            detach_record(record);
            let detached = VmThread::detach(vm, floor);
            crate::binding::wait_for_promotion();
            VmThread::attach(vm, detached);
            attach_record(record);
            kind = classify();
        }
        if kind == CodeKind::Promoted && crate::vm().gil().joined_handover_requested() {
            // Another binding waited past a switch interval while this binding was pinned:
            // hand over the C API lock unpinned before starting the next pinned detach
            // (ADR 0205 §3).
            let vm = crate::vm();
            let floor = vm.driver_native_sp().addr();
            let vm = ptr::from_mut(vm);
            detach_record(record);
            let detached = VmThread::detach_forced(vm, floor);
            VmThread::attach(vm, detached);
            attach_record(record);
        }
        detach_record(record);
        let vm = crate::vm();
        // C code may block in a system call: `_x2.interrupt` ends it with `EINTR`, and the
        // extension's retry loop raises `KeyboardInterrupt` from `PyErr_CheckSignals`
        // (ADR 0209).
        vm.arm_interrupt_kick();
        let floor = vm.driver_native_sp().addr();
        let (pinned, candidate_binding) = match kind {
            CodeKind::Promoted => (vm.gil().pin_joined(), null_mut()),
            CodeKind::Candidate => (false, crate::binding::enter_candidate_detach()),
            CodeKind::None => (false, null_mut()),
        };
        let vm = ptr::from_mut(vm);
        let detached = VmThread::detach(vm, floor);
        (*record).detached = Some((vm, detached));
        (*record).pinned = pinned;
        (*record).candidate_binding = candidate_binding;
        (*record).detached_caller = if kind == CodeKind::None { 0 } else { caller_tag };
    }
    record.cast()
}

/// `PyEval_SaveThread` helper taking the caller's return address for candidate/pin scoping
/// (ADR 0205).
#[cfg(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
))]
extern "C" fn save_thread_from_caller(caller_pc: usize) -> *mut PyThreadState {
    save_thread(caller_pc, || crate::binding::classify_code(caller_pc))
}

/// Fallback `save_thread` for architectures without return-address capture.
#[cfg(not(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
)))]
fn save_thread_fallback() -> *mut PyThreadState {
    save_thread(FALLBACK_CALLER, crate::binding::fallback_code_kind)
}

/// `PyEval_SaveThread`: releases the GIL; returns the thread state to restore. Other threads
/// run Python (and collect) until `PyEval_RestoreThread`; the calling thread's suspended x2
/// frames stay roots.
#[cfg_attr(
    any(all(target_arch = "aarch64", unix), all(target_arch = "x86_64", unix)),
    unsafe(naked)
)]
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_SaveThread() -> *mut PyThreadState {
    #[cfg(all(target_arch = "aarch64", unix))]
    core::arch::naked_asm!(
        "mov x0, x30",
        "b {inner}",
        inner = sym save_thread_from_caller,
    );
    #[cfg(all(target_arch = "x86_64", unix))]
    core::arch::naked_asm!(
        "mov rdi, [rsp]",
        "jmp {inner}",
        inner = sym save_thread_from_caller,
    );
    #[cfg(not(any(
        all(target_arch = "aarch64", unix),
        all(target_arch = "x86_64", unix)
    )))]
    save_thread_fallback()
}

/// `PyEval_RestoreThread`: takes the GIL and attaches `tstate`. A state from
/// `PyThreadState_New` attached for the first time adopts the calling OS thread.
///
/// # Safety
/// `tstate` is a live thread state that is not attached on another thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_RestoreThread(tstate: *mut PyThreadState) {
    if tstate.is_null() {
        crate::fatal("PyEval_RestoreThread: NULL tstate");
    }
    let record = tstate.cast::<Record>();
    // SAFETY: caller contract; the record is this thread's to use until it is attached.
    unsafe {
        let state = (*(*record).ts.interp).runtime;
        if state.is_null() {
            crate::fatal("PyEval_RestoreThread: the C API is not initialized");
        }
        if let Some((vm, detached)) = (*record).detached.take() {
            VmThread::attach(vm, detached);
            (*vm).disarm_interrupt_kick();
            if (*record).pinned {
                (*record).pinned = false;
                (*vm).gil().unpin_joined();
            }
            let candidate = core::mem::replace(&mut (*record).candidate_binding, null_mut());
            if !candidate.is_null() {
                crate::binding::leave_candidate_detach(candidate);
            }
            (*record).detached_caller = 0;
        } else if (*record).vm_state.is_null() {
            let previous = gil::current_thread_state();
            let adopted = adopt_foreign(state, "PyEval_RestoreThread");
            bind_record(record, adopted.as_ptr());
            (*record).adopted = true;
            (*record).previous = previous;
        } else if crate::attached_thread() != (*record).vm_state {
            crate::fatal("PyEval_RestoreThread: the thread state is not detached");
        }
        attach_record(record);
    }
}

/// `PyEval_AcquireThread`: `PyEval_RestoreThread`.
///
/// # Safety
/// `tstate` is a live thread state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_AcquireThread(tstate: *mut PyThreadState) {
    if tstate.is_null() {
        crate::fatal("PyEval_AcquireThread: NULL new thread state");
    }
    // SAFETY: caller contract.
    unsafe { PyEval_RestoreThread(tstate) };
}

/// `PyEval_ReleaseThread` helper taking the caller's return address for pin scoping (ADR 0205).
#[cfg(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
))]
extern "C" fn release_thread_from_caller(tstate: *mut PyThreadState, caller_pc: usize) {
    if tstate.is_null() {
        crate::fatal("PyEval_ReleaseThread: NULL thread state");
    }
    if current() != tstate {
        crate::fatal("PyEval_ReleaseThread: wrong thread state");
    }
    save_thread_from_caller(caller_pc);
}

/// `PyEval_ReleaseThread`: releases the GIL held by `tstate`.
///
/// # Safety
/// `tstate` is a live thread state.
#[cfg_attr(
    any(all(target_arch = "aarch64", unix), all(target_arch = "x86_64", unix)),
    unsafe(naked)
)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_ReleaseThread(tstate: *mut PyThreadState) {
    #[cfg(all(target_arch = "aarch64", unix))]
    core::arch::naked_asm!(
        "mov x1, x30",
        "b {inner}",
        inner = sym release_thread_from_caller,
    );
    #[cfg(all(target_arch = "x86_64", unix))]
    core::arch::naked_asm!(
        "mov rsi, [rsp]",
        "jmp {inner}",
        inner = sym release_thread_from_caller,
    );
    #[cfg(not(any(
        all(target_arch = "aarch64", unix),
        all(target_arch = "x86_64", unix)
    )))]
    {
        if tstate.is_null() {
            crate::fatal("PyEval_ReleaseThread: NULL thread state");
        }
        if current() != tstate {
            crate::fatal("PyEval_ReleaseThread: wrong thread state");
        }
        save_thread_fallback();
    }
}

/// `PyEval_InitThreads`: nothing (the GIL exists from initialization on).
#[unsafe(no_mangle)]
pub const extern "C" fn PyEval_InitThreads() {}

/// `PyEval_ThreadsInitialized` (removed from the 3.13 API, kept in the stable ABI): 1, the GIL
/// exists from initialization on.
#[unsafe(no_mangle)]
pub const extern "C" fn PyEval_ThreadsInitialized() -> c_int {
    1
}

/// `PyEval_AcquireLock` (removed from the 3.13 API, kept in the stable ABI): takes the GIL for
/// the calling thread's state (`PyEval_RestoreThread` of the state it released).
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_AcquireLock() {
    if !current_record().is_null() {
        return;
    }
    let record = cached_record(gil::current_thread_state());
    if record.is_null() {
        crate::fatal(&format!("PyEval_AcquireLock: {NO_TSTATE}"));
    }
    // SAFETY: the calling thread's own detached record.
    unsafe { PyEval_RestoreThread(record.cast()) };
}

/// `PyEval_ReleaseLock` helper taking the caller's return address for pin scoping (ADR 0205).
#[cfg(any(
    all(target_arch = "aarch64", unix),
    all(target_arch = "x86_64", unix)
))]
extern "C" fn release_lock_from_caller(caller_pc: usize) {
    if !current_record().is_null() {
        save_thread_from_caller(caller_pc);
    }
}

/// `PyEval_ReleaseLock` (removed from the 3.13 API, kept in the stable ABI): releases the GIL
/// held by the calling thread.
#[cfg_attr(
    any(all(target_arch = "aarch64", unix), all(target_arch = "x86_64", unix)),
    unsafe(naked)
)]
#[unsafe(no_mangle)]
pub extern "C" fn PyEval_ReleaseLock() {
    #[cfg(all(target_arch = "aarch64", unix))]
    core::arch::naked_asm!(
        "mov x0, x30",
        "b {inner}",
        inner = sym release_lock_from_caller,
    );
    #[cfg(all(target_arch = "x86_64", unix))]
    core::arch::naked_asm!(
        "mov rdi, [rsp]",
        "jmp {inner}",
        inner = sym release_lock_from_caller,
    );
    #[cfg(not(any(
        all(target_arch = "aarch64", unix),
        all(target_arch = "x86_64", unix)
    )))]
    if !current_record().is_null() {
        save_thread_fallback();
    }
}

/// `_PyThreadState_Prealloc` (kept for the stable ABI): `PyThreadState_New(interp)`.
///
/// # Safety
/// `interp` is the interpreter state.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyThreadState_Prealloc(
    interp: *mut PyInterpreterState,
) -> *mut PyThreadState {
    // SAFETY: forwarded contract.
    unsafe { PyThreadState_New(interp) }
}

/// `_PyThreadState_Init` (kept for the stable ABI): a fatal error, as in CPython.
#[unsafe(no_mangle)]
pub extern "C" fn _PyThreadState_Init(_tstate: *mut PyThreadState) {
    crate::fatal("_PyThreadState_Init() is for internal use only");
}

/// Takes the GIL for a thread x2 runs whose GIL x2 released itself (a native function
/// running C code without the GIL, which calls back): the thread's own vm state becomes active
/// again until the matching release.
///
/// # Safety
/// `state` is a live runtime state; `vm_state` is the vm state the calling thread runs in its
/// interpreter; it does not hold the GIL.
unsafe fn borrow_gil(state: *mut RuntimeState, vm_state: NonNull<ThreadState>) -> *mut Record {
    // SAFETY: caller contract; after the take this thread owns the stable attachment again.
    unsafe {
        let gil = Arc::clone(&(*state).gil);
        gil.take(vm_state.as_ptr());
        VmThread::activate_thread(vm_state);
        let record = current_record();
        (*record).borrowed = true;
        record
    }
}

/// Takes the GIL and registers a new attachment for this pthread in `state`'s interpreter.
///
/// # Safety
/// `state` and its interpreter are live; any prior attachment on this pthread is parked.
unsafe fn adopt_foreign(state: *mut RuntimeState, api: &str) -> NonNull<ThreadState> {
    if gil::holds_gil() {
        crate::fatal(&format!(
            "{api}: a different thread state already holds the GIL"
        ));
    }
    // SAFETY: caller contract; the interpreter and its GIL remain live through adoption.
    unsafe {
        let gil = Arc::clone(&(*state).gil);
        vm::threads::adopt_foreign((*state).interpreter, &gil).unwrap_or_else(|error| {
            crate::fatal(&format!("{api}: cannot adopt the thread: {error}"))
        })
    }
}

/// `PyGILState_Ensure`: makes sure the calling thread holds the GIL with its own thread state
/// (`docs/design/threads.md` §12.2): a thread with none (a thread C code started) is adopted
/// with a new one; `PyGILState_LOCKED` when it already held the GIL.
#[unsafe(no_mangle)]
pub extern "C" fn PyGILState_Ensure() -> PyGILState_STATE {
    let Some(state) = thread_runtime() else {
        crate::fatal("PyGILState_Ensure: the C API is not initialized");
    };
    // SAFETY: a live runtime state.
    unsafe { ensure_in(state) }
}

/// Ensures the GIL of `state`'s interpreter for this pthread.
///
/// # Safety
/// `state` is a live runtime state.
unsafe fn ensure_in(state: *mut RuntimeState) -> PyGILState_STATE {
    let vm_state = gil::current_thread_state();
    // SAFETY: the runtime state and this pthread's running or parked VM block are live.
    unsafe {
        let own = thread_interpreter(vm_state) == (*state).interpreter;
        if gil::holds_gil() {
            if !own || crate::attached_thread() != vm_state {
                crate::fatal("PyGILState_Ensure: a different thread state already holds the GIL");
            }
            (*current_record()).ts.gilstate_counter += 1;
            return PyGILState_LOCKED;
        }
        let record = if own {
            let this = cached_record(vm_state);
            if !this.is_null() && (*this).detached.is_some() {
                let caller = (*this).detached_caller;
                PyEval_RestoreThread(this.cast());
                (*this).ensure_caller = caller;
                this
            } else {
                borrow_gil(state, NonNull::new_unchecked(vm_state))
            }
        } else {
            let adopted = adopt_foreign(state, "PyGILState_Ensure");
            let record = fresh_record();
            bind_record(record, adopted.as_ptr());
            (*record).adopted = true;
            (*record).previous = vm_state;
            attach_record(record);
            record
        };
        (*record).ts.gilstate_counter += 1;
    }
    crate::enter_thread_scope();
    PyGILState_UNLOCKED
}

/// `PyGILState_Release`: undoes the matching `PyGILState_Ensure`: releases the GIL it took,
/// and ends an adopted thread's Python when its counter returns to zero.
#[unsafe(no_mangle)]
pub extern "C" fn PyGILState_Release(oldstate: PyGILState_STATE) {
    let vm_state = crate::attached_thread();
    let this = cached_record(vm_state);
    if this.is_null() || current_record() != this {
        crate::fatal(
            "PyGILState_Release: auto-releasing thread-state, but no current state for this thread",
        );
    }
    // SAFETY: the calling thread holds the GIL with its own record and VM block.
    unsafe {
        (*this).ts.gilstate_counter -= 1;
        if (*this).ts.gilstate_counter < 0 {
            crate::fatal(
                "PyGILState_Release: auto-releasing thread-state, but no thread-state for this thread",
            );
        }
        if oldstate != PyGILState_UNLOCKED {
            return;
        }
        crate::leave_thread_scope();
        if (*this).adopted && (*this).ts.gilstate_counter == 0 {
            end_adopted(this);
        } else if (*this).borrowed {
            (*this).borrowed = false;
            detach_record(this);
            // The surrounding x2 release still owns its token and original native floor.
            let floor = (*vm_state).parked_native_floor();
            let _x2_takes_it_back = VmThread::detach(ptr::from_mut(crate::vm()), floor);
        } else {
            let caller = core::mem::replace(&mut (*this).ensure_caller, 0);
            #[cfg(any(
                all(target_arch = "aarch64", unix),
                all(target_arch = "x86_64", unix)
            ))]
            save_thread_from_caller(caller);
            #[cfg(not(any(
                all(target_arch = "aarch64", unix),
                all(target_arch = "x86_64", unix)
            )))]
            if caller != 0 {
                save_thread_fallback();
            } else {
                save_thread(0, || crate::binding::CodeKind::None);
            }
        }
    }
}

/// `PyGILState_GetThisThreadState`: the calling thread's own record, even if parked.
#[unsafe(no_mangle)]
pub extern "C" fn PyGILState_GetThisThreadState() -> *mut PyThreadState {
    if gil::holds_gil() {
        current()
    } else {
        cached_record(gil::current_thread_state()).cast()
    }
}

/// `PyGILState_Check`: 1 when the calling thread holds its GIL (also before binding).
#[unsafe(no_mangle)]
pub extern "C" fn PyGILState_Check() -> c_int {
    c_int::from(state_ptr().is_none() || !crate::attached_thread().is_null())
}

// ---------------------------------------------------------------------------------------
// PEP 788: interpreter guards and views
// ---------------------------------------------------------------------------------------

/// `PyInterpreterGuard`: protects the interpreter against finalization while held.
pub struct PyInterpreterGuard {
    interp: *mut PyInterpreterState,
}

/// `PyInterpreterView`: a weak reference to the interpreter.
pub struct PyInterpreterView {
    interp: *mut PyInterpreterState,
}

/// What a `PyThreadState_Ensure` token restores.
struct EnsureToken {
    was_current: bool,
}

/// Whether the active binding is finalizing, or `None` when it has no runtime state.
fn current_finalizing() -> Option<bool> {
    if !crate::attached_thread().is_null() {
        // SAFETY: this is the running interpreter's GIL holder.
        return Some(unsafe { crate::vm() }.is_finalizing());
    }
    let _reader = ThreadReaders::enter();
    // SAFETY: teardown unpublishes runtime states and waits for readers before freeing them.
    state_ptr().map(|state| unsafe { (*state).gil.finalizing() })
}

fn finalizing() -> bool {
    current_finalizing().unwrap_or(true)
}

/// `PyInterpreterGuard_FromCurrent`: a guard for the current interpreter;
/// `PythonFinalizationError` once it is finalizing.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterGuard_FromCurrent() -> *mut PyInterpreterGuard {
    if finalizing() {
        if crate::is_initialized() {
            // The C caller reads the pending exception from the error indicator.
            // SAFETY: exported-function contract.
            let _raised = unsafe { crate::rt() }.raise(
                Exc::PythonFinalizationError,
                "cannot acquire finalization guard anymore",
            );
        }
        return null_mut();
    }
    Box::into_raw(Box::new(PyInterpreterGuard {
        interp: interpreter(),
    }))
}

/// `PyInterpreterGuard_FromView`: a guard for the viewed interpreter, or null (no exception)
/// once it is finalizing.
///
/// # Safety
/// `view` is a live view.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterGuard_FromView(
    view: *mut PyInterpreterView,
) -> *mut PyInterpreterGuard {
    if view.is_null() || finalizing() {
        return null_mut();
    }
    // SAFETY: caller contract.
    let interp = unsafe { (*view).interp };
    Box::into_raw(Box::new(PyInterpreterGuard { interp }))
}

/// `PyInterpreterGuard_Close`: releases a guard.
///
/// # Safety
/// `guard` is null or a guard from this module, closed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterGuard_Close(guard: *mut PyInterpreterGuard) {
    if !guard.is_null() {
        // SAFETY: caller contract.
        drop(unsafe { Box::from_raw(guard) });
    }
}

/// `PyInterpreterView_FromCurrent`: a view of the current interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterView_FromCurrent() -> *mut PyInterpreterView {
    Box::into_raw(Box::new(PyInterpreterView {
        interp: interpreter(),
    }))
}

/// `PyInterpreterView_FromMain`: a view of the main interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterView_FromMain() -> *mut PyInterpreterView {
    Box::into_raw(Box::new(PyInterpreterView {
        interp: main_interpreter(),
    }))
}

/// `PyInterpreterView_Close`: releases a view.
///
/// # Safety
/// `view` is null or a view from this module, closed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyInterpreterView_Close(view: *mut PyInterpreterView) {
    if !view.is_null() {
        // SAFETY: caller contract.
        drop(unsafe { Box::from_raw(view) });
    }
}

/// Attaches the interpreter thread's state for a `PyThreadState_Ensure*` call.
fn ensure_token(interp: *mut PyInterpreterState) -> *mut c_void {
    if interp.is_null() {
        return null_mut();
    }
    // SAFETY: a live interpreter state (the caller's guard or view keeps it).
    let state = unsafe { (*interp).runtime };
    // SAFETY: a non-null state is live under the same guard or view.
    if state.is_null() || unsafe { (*state).gil.finalizing() } {
        return null_mut();
    }
    // SAFETY: a live runtime state (the caller's guard or view keeps it).
    let was_current = unsafe { ensure_in(state) } == PyGILState_LOCKED;
    Box::into_raw(Box::new(EnsureToken { was_current })).cast()
}

/// `PyThreadState_Ensure`: attaches a thread state for the guarded interpreter; a token for
/// `PyThreadState_Release`, or null.
///
/// # Safety
/// `guard` is a live guard.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Ensure(guard: *mut PyInterpreterGuard) -> *mut c_void {
    if guard.is_null() {
        return null_mut();
    }
    // SAFETY: caller contract.
    ensure_token(unsafe { (*guard).interp })
}

/// `PyThreadState_EnsureFromView`: as `PyThreadState_Ensure` for a viewed interpreter.
///
/// # Safety
/// `view` is a live view.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_EnsureFromView(view: *mut PyInterpreterView) -> *mut c_void {
    if view.is_null() {
        return null_mut();
    }
    // SAFETY: caller contract.
    ensure_token(unsafe { (*view).interp })
}

/// `PyThreadState_Release`: restores the thread state the matching ensure call found.
///
/// # Safety
/// `token` is a token from `PyThreadState_Ensure*`, released once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThreadState_Release(token: *mut c_void) {
    if token.is_null() {
        crate::fatal(
            "PyThreadState_Release: PyThreadState_Release() called more times than \
             PyThreadState_Ensure()",
        );
    }
    // SAFETY: caller contract.
    let token = unsafe { Box::from_raw(token.cast::<EnsureToken>()) };
    PyGILState_Release(if token.was_current {
        PyGILState_LOCKED
    } else {
        PyGILState_UNLOCKED
    });
}

// ---------------------------------------------------------------------------------------
// Locks
// ---------------------------------------------------------------------------------------

/// `_Py_LOCKED`.
const LOCKED: u8 = 1;
/// `_Py_HAS_PARKED`: a waiter sleeps (the inline unlock then calls `PyMutex_Unlock`).
const HAS_PARKED: u8 = 2;

/// True when a signal is waiting for the main interpreter's main attachment (the caller).
fn signal_pending() -> bool {
    let _reader = ThreadReaders::enter();
    let main = MAIN_THREAD.load(Ordering::SeqCst);
    if main.is_null() || main != gil::current_thread_state() {
        return false;
    }
    // SAFETY: the reader keeps the published block alive across the load.
    unsafe { (*(*main).thread()).pending_poll() & Thread::POLL_SIGNAL != 0 }
}

/// Acquires the one-byte lock `bits`: waits forever when `timeout` is `None`; with
/// `interruptible`, gives up when a signal arrives for the interpreter thread.
fn lock_timed(bits: &AtomicU8, timeout: Option<Duration>, interruptible: bool) -> c_int {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let mut spins = 0_u32;
    let mut pause = Duration::from_micros(20);
    loop {
        let value = bits.load(Ordering::Relaxed);
        if value & LOCKED == 0 {
            if bits
                .compare_exchange_weak(value, value | LOCKED, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return PY_LOCK_ACQUIRED;
            }
            continue;
        }
        if timeout == Some(Duration::ZERO) {
            return PY_LOCK_FAILURE;
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return PY_LOCK_FAILURE;
        }
        if interruptible && signal_pending() {
            return PY_LOCK_INTR;
        }
        if spins < 100 {
            spins += 1;
            spin_loop();
            continue;
        }
        bits.fetch_or(HAS_PARKED, Ordering::Relaxed);
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(1));
    }
}

/// Releases the one-byte lock `bits`; fatal when it is not locked.
fn unlock(bits: &AtomicU8) {
    if bits.swap(0, Ordering::Release) & LOCKED == 0 {
        crate::fatal("PyMutex_Unlock: unlocking mutex that is not locked");
    }
}

/// The lock byte of a `PyMutex`/`PyThread_type_lock`.
///
/// # Safety
/// `m` points at a lock byte that lives as long as the returned reference.
const unsafe fn lock_bits<'a>(m: *mut c_void) -> &'a AtomicU8 {
    // SAFETY: caller contract; `AtomicU8` has the layout of `u8`.
    unsafe { AtomicU8::from_ptr(m.cast::<u8>()) }
}

/// `PyMutex_Lock`: acquires the mutex, waiting as long as needed.
///
/// # Safety
/// `m` points at a `PyMutex`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMutex_Lock(m: *mut c_void) {
    // SAFETY: caller contract.
    let bits = unsafe { lock_bits(m) };
    if lock_timed(bits, Some(Duration::ZERO), false) == PY_LOCK_ACQUIRED {
        return;
    }
    if current_record().is_null() {
        lock_timed(bits, None, false);
        return;
    }
    // Contended while holding the GIL: wait without it, as CPython detaches (the holder of
    // the mutex may need the GIL to get to its unlock).
    let saved = PyEval_SaveThread();
    lock_timed(bits, None, false);
    // SAFETY: the state saved above, on this thread.
    unsafe { PyEval_RestoreThread(saved) };
}

/// `PyMutex_Unlock`: releases the mutex; fatal when it is not locked.
///
/// # Safety
/// `m` points at a `PyMutex`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMutex_Unlock(m: *mut c_void) {
    // SAFETY: caller contract.
    unlock(unsafe { lock_bits(m) });
}

/// `PyMutex_IsLocked`: 1 while the mutex is held.
///
/// # Safety
/// `m` points at a `PyMutex`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMutex_IsLocked(m: *mut c_void) -> c_int {
    // SAFETY: caller contract.
    c_int::from(unsafe { lock_bits(m) }.load(Ordering::Relaxed) & LOCKED != 0)
}

/// `PyThread_allocate_lock`: a new unlocked lock.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_allocate_lock() -> *mut c_void {
    Box::into_raw(Box::new(AtomicU8::new(0))).cast()
}

/// `PyThread_free_lock`: frees a lock.
///
/// # Safety
/// `lock` is null or a lock from `PyThread_allocate_lock`, freed once and not held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_free_lock(lock: *mut c_void) {
    if !lock.is_null() {
        // SAFETY: caller contract.
        drop(unsafe { Box::from_raw(lock.cast::<AtomicU8>()) });
    }
}

/// `PyThread_acquire_lock`: 1 when acquired (waiting when `waitflag` is non-zero), else 0.
///
/// # Safety
/// `lock` is a lock from `PyThread_allocate_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_acquire_lock(lock: *mut c_void, waitflag: c_int) -> c_int {
    let timeout = if waitflag == 0 {
        Some(Duration::ZERO)
    } else {
        None
    };
    // SAFETY: caller contract.
    c_int::from(lock_timed(unsafe { lock_bits(lock) }, timeout, false) == PY_LOCK_ACQUIRED)
}

/// `PyThread_acquire_lock_timed`: waits up to `microseconds` (forever when negative); with
/// `intr_flag`, `PY_LOCK_INTR` when a signal arrives for the interpreter thread.
///
/// # Safety
/// `lock` is a lock from `PyThread_allocate_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_acquire_lock_timed(
    lock: *mut c_void,
    microseconds: i64,
    intr_flag: c_int,
) -> c_int {
    let timeout = u64::try_from(microseconds).ok().map(Duration::from_micros);
    // SAFETY: caller contract.
    lock_timed(unsafe { lock_bits(lock) }, timeout, intr_flag != 0)
}

/// `PyThread_release_lock`: releases a held lock; fatal when it is not held.
///
/// # Safety
/// `lock` is a lock from `PyThread_allocate_lock`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_release_lock(lock: *mut c_void) {
    // SAFETY: caller contract.
    unlock(unsafe { lock_bits(lock) });
}

// ---------------------------------------------------------------------------------------
// Thread-specific storage
// ---------------------------------------------------------------------------------------

/// `PyThread_tss_alloc`: a new, not yet created key, or null.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_tss_alloc() -> *mut Py_tss_t {
    // SAFETY: calloc has no preconditions; zero is `Py_tss_NEEDS_INIT`.
    unsafe { libc::calloc(1, size_of::<Py_tss_t>()) }.cast()
}

/// `PyThread_tss_free`: deletes and frees a key from `PyThread_tss_alloc`.
///
/// # Safety
/// `key` is null or a key from `PyThread_tss_alloc`, freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_free(key: *mut Py_tss_t) {
    if !key.is_null() {
        // SAFETY: caller contract.
        unsafe {
            PyThread_tss_delete(key);
            libc::free(key.cast());
        }
    }
}

/// `PyThread_tss_is_created`: 1 once the key was created.
///
/// # Safety
/// `key` points at a `Py_tss_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_is_created(key: *mut Py_tss_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { (*key).is_initialized }
}

/// `PyThread_tss_create`: creates the key (0; also when it exists), -1 on failure.
///
/// # Safety
/// `key` points at a `Py_tss_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_create(key: *mut Py_tss_t) -> c_int {
    // SAFETY: caller contract.
    unsafe {
        if (*key).is_initialized != 0 {
            return 0;
        }
        if libc::pthread_key_create(&raw mut (*key).key, None) != 0 {
            return -1;
        }
        (*key).is_initialized = 1;
    }
    0
}

/// `PyThread_tss_delete`: deletes a created key.
///
/// # Safety
/// `key` points at a `Py_tss_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_delete(key: *mut Py_tss_t) {
    // SAFETY: caller contract.
    unsafe {
        if (*key).is_initialized == 0 {
            return;
        }
        libc::pthread_key_delete((*key).key);
        (*key).is_initialized = 0;
    }
}

/// `PyThread_tss_set`: stores the calling thread's value; 0 or -1.
///
/// # Safety
/// `key` points at a created `Py_tss_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_set(key: *mut Py_tss_t, value: *mut c_void) -> c_int {
    // SAFETY: caller contract.
    if unsafe { libc::pthread_setspecific((*key).key, value) } == 0 {
        0
    } else {
        -1
    }
}

/// `PyThread_tss_get`: the calling thread's value, or null.
///
/// # Safety
/// `key` points at a created `Py_tss_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyThread_tss_get(key: *mut Py_tss_t) -> *mut c_void {
    // SAFETY: caller contract.
    unsafe { libc::pthread_getspecific((*key).key) }
}

/// `PyThread_create_key`: a new legacy TLS key, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_create_key() -> c_int {
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: `key` is writable.
    if unsafe { libc::pthread_key_create(&raw mut key, None) } != 0 {
        return -1;
    }
    if let Ok(key) = c_int::try_from(key) {
        key
    } else {
        // SAFETY: the key was just created.
        unsafe { libc::pthread_key_delete(key) };
        -1
    }
}

/// `PyThread_delete_key`: deletes a legacy TLS key.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_delete_key(key: c_int) {
    // SAFETY: deleting an invalid key only reports an error.
    unsafe { libc::pthread_key_delete(key as libc::pthread_key_t) };
}

/// `PyThread_delete_key_value`: clears the calling thread's value of a legacy key.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_delete_key_value(key: c_int) {
    // SAFETY: setting an invalid key only reports an error.
    unsafe { libc::pthread_setspecific(key as libc::pthread_key_t, ptr::null()) };
}

/// `PyThread_set_key_value`: stores the calling thread's value of a legacy key; 0 or -1.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_set_key_value(key: c_int, value: *mut c_void) -> c_int {
    // SAFETY: setting an invalid key only reports an error.
    if unsafe { libc::pthread_setspecific(key as libc::pthread_key_t, value) } == 0 {
        0
    } else {
        -1
    }
}

/// `PyThread_get_key_value`: the calling thread's value of a legacy key, or null.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_get_key_value(key: c_int) -> *mut c_void {
    // SAFETY: reading an invalid key returns null.
    unsafe { libc::pthread_getspecific(key as libc::pthread_key_t) }
}

/// `PyThread_ReInitTLS`: nothing (keys survive `fork`).
#[unsafe(no_mangle)]
pub const extern "C" fn PyThread_ReInitTLS() {}

// ---------------------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------------------

/// `PyThread_init_thread`: nothing.
#[unsafe(no_mangle)]
pub const extern "C" fn PyThread_init_thread() {}

/// `PyThread_get_thread_ident`: the calling thread's ident (`_thread.get_ident()`).
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_get_thread_ident() -> c_ulong {
    ident()
}

/// `PyThread_get_thread_native_id`: the calling thread's OS id (`threading.get_native_id()`).
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_get_thread_native_id() -> c_ulong {
    native_id()
}

/// CPython's default native stack of a new thread on 64-bit macOS and Linux (16 MiB).
const THREAD_STACK_DEFAULT: usize = 16 << 20;

/// `PyThread_start_new_thread`: starts an OS thread running `func(arg)` with no Python state
/// (it calls `PyGILState_Ensure` to run Python); its ident (`PyThread_get_thread_ident` on that
/// thread), or `PYTHREAD_INVALID_THREAD_ID`.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_start_new_thread(
    func: Option<unsafe extern "C" fn(*mut c_void)>,
    arg: *mut c_void,
) -> c_ulong {
    use std::os::unix::thread::JoinHandleExt;
    let Some(func) = func else {
        return INVALID_THREAD_ID;
    };
    let stack = match PyThread_get_stacksize() {
        0 => THREAD_STACK_DEFAULT,
        size => size,
    };
    // The argument crosses threads as an address: the C caller owns what it points at.
    let arg = arg.expose_provenance();
    match thread::Builder::new().stack_size(stack).spawn(move || {
        // SAFETY: the C function and argument its caller passed for the new thread.
        unsafe { func(ptr::with_exposed_provenance_mut(arg)) };
    }) {
        Ok(handle) => handle.as_pthread_t() as c_ulong,
        Err(_) => INVALID_THREAD_ID,
    }
}

/// `PyThread_exit_thread`: ends the calling OS thread.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_exit_thread() -> ! {
    // SAFETY: ending the calling thread; C code calls this only on threads it started.
    unsafe { libc::pthread_exit(null_mut()) }
}

/// `PyThread_get_stacksize`: the stack size new threads would get (0: the default).
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_get_stacksize() -> usize {
    // SAFETY: the state lives until teardown.
    state_ptr().map_or(0, |state| unsafe { (*state).stacksize })
}

/// CPython's `THREAD_STACK_MIN` (32 KiB).
const THREAD_STACK_MIN: usize = 0x8000;

/// `PyThread_set_stacksize`: 0 (`size` 0 restores the default) or -1 when `size` is below
/// 32 KiB.
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_set_stacksize(size: usize) -> c_int {
    if size != 0 && size < THREAD_STACK_MIN {
        return -1;
    }
    if let Some(state) = state_ptr() {
        // SAFETY: the state lives until teardown; only the interpreter thread writes it.
        unsafe { (*state).stacksize = size };
    }
    0
}

/// `PyThread_GetInfo`: `sys.thread_info` (new reference).
#[unsafe(no_mangle)]
pub extern "C" fn PyThread_GetInfo() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let sys = vm.sys_module();
        let key = objects::intern::intern_static(&mut vm.rt, "thread_info")?;
        objects::attribute::getattr(&mut vm.rt, sys, key)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

// ---------------------------------------------------------------------------------------
// Critical sections (no-ops in GIL builds, as in CPython)
// ---------------------------------------------------------------------------------------

/// `PyCriticalSection_Begin`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection_Begin(_c: *mut c_void, _op: *mut PyObject) {}

/// `PyCriticalSection_BeginMutex`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection_BeginMutex(_c: *mut c_void, _m: *mut c_void) {}

/// `PyCriticalSection_End`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection_End(_c: *mut c_void) {}

/// `PyCriticalSection2_Begin`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection2_Begin(
    _c: *mut c_void,
    _a: *mut PyObject,
    _b: *mut PyObject,
) {
}

/// `PyCriticalSection2_BeginMutex`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection2_BeginMutex(
    _c: *mut c_void,
    _m1: *mut c_void,
    _m2: *mut c_void,
) {
}

/// `PyCriticalSection2_End`: nothing in a GIL build.
#[unsafe(no_mangle)]
pub const extern "C" fn PyCriticalSection2_End(_c: *mut c_void) {}

// ---------------------------------------------------------------------------------------
// Pending calls
// ---------------------------------------------------------------------------------------

/// A function `Py_AddPendingCall` queued (the argument as an address: queues cross threads).
type PendingCall = (unsafe extern "C" fn(*mut c_void) -> c_int, usize);

/// CPython's `MAXPENDINGCALLS_MAIN`.
const MAX_PENDING_CALLS: usize = 32;

static PENDING: Mutex<VecDeque<PendingCall>> = Mutex::new(VecDeque::new());

/// The length of [`PENDING`], written under its mutex: the C API service checks it without
/// taking the mutex.
static PENDING_LEN: AtomicUsize = AtomicUsize::new(0);

/// Whether `Py_AddPendingCall` queued calls that have not run yet.
pub fn has_pending_calls() -> bool {
    PENDING_LEN.load(Ordering::Acquire) != 0
}

/// `Py_AddPendingCall`: queues `func(arg)` for the interpreter thread's next safe point
/// (any thread may call it); 0, or -1 when the queue is full.
#[unsafe(no_mangle)]
pub extern "C" fn Py_AddPendingCall(
    func: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    arg: *mut c_void,
) -> c_int {
    let Some(func) = func else {
        return -1;
    };
    {
        let mut queue = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.len() >= MAX_PENDING_CALLS {
            return -1;
        }
        queue.push_back((func, arg as usize));
        PENDING_LEN.store(queue.len(), Ordering::Release);
    }
    notify_main(Thread::POLL_PENDING_CALL);
    0
}

/// Re-arms pending work when the main attachment is first published or changes after fork.
pub fn notify_waiting_pending_calls() {
    if has_pending_calls() {
        notify_main(Thread::POLL_PENDING_CALL);
    }
}

fn notify_main(bits: u32) {
    let _reader = ThreadReaders::enter();
    let main = MAIN_THREAD.load(Ordering::SeqCst);
    if !main.is_null() {
        // SAFETY: the reader keeps the published block alive across the request.
        unsafe { (*(*main).thread()).request_poll(bits) };
    }
}

/// Runs the calls queued when it starts; stops at the first failure (-1, the exception left
/// pending).
fn make_pending_calls(rt: &mut Rt) -> c_int {
    let count = PENDING.lock().unwrap_or_else(PoisonError::into_inner).len();
    for _ in 0..count {
        let next = {
            let mut queue = PENDING.lock().unwrap_or_else(PoisonError::into_inner);
            let next = queue.pop_front();
            PENDING_LEN.store(queue.len(), Ordering::Release);
            next
        };
        let Some((func, arg)) = next else {
            break;
        };
        let failed = {
            let _scope = CallScope::enter(rt);
            // SAFETY: a function queued with its argument by C code.
            unsafe { func(arg as *mut c_void) != 0 }
        };
        if failed {
            if !rt.is_pending() {
                // The C caller reads the pending exception from the error indicator.
                let _raised = rt.raise(Exc::SystemError, "error return without exception set");
            }
            return -1;
        }
    }
    0
}

/// Runs the pending calls from the C API service (`gc_hooks::service`); a failure is
/// reported as unraisable.
pub fn run_pending_calls(rt: &mut Rt) {
    if !has_pending_calls() {
        return;
    }
    if !on_interpreter_thread() {
        // CPython runs pending calls on the main thread only.
        notify_main(Thread::POLL_PENDING_CALL);
        return;
    }
    while make_pending_calls(rt) < 0 {
        rt.report_pending_unraisable(Value::NONE, "Exception ignored in a pending call");
    }
}

/// `Py_MakePendingCalls`: runs the queued calls on the interpreter thread (0 elsewhere); -1
/// with the exception of the first call that failed.
#[unsafe(no_mangle)]
pub extern "C" fn Py_MakePendingCalls() -> c_int {
    if !on_interpreter_thread() || crate::attached_thread().is_null() {
        return 0;
    }
    // SAFETY: exported-function contract.
    make_pending_calls(unsafe { crate::rt() })
}

// ---------------------------------------------------------------------------------------
// Recursion
// ---------------------------------------------------------------------------------------

/// `Py_EnterRecursiveCall`: 0, or -1 with `RecursionError("Stack overflow (used N
/// kB)<where>")` when the native stack is nearly exhausted.
///
/// # Safety
/// `where_` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_EnterRecursiveCall(where_: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if rt.check_native_stack("").is_ok() {
        return 0;
    }
    let exception = rt.take_exception();
    let message = repr::to_str(rt, exception)
        .ok()
        .and_then(Gc::<Str>::downcast)
        .map_or_else(String::new, |text| text.to_string());
    let suffix = if where_.is_null() {
        String::new()
    } else {
        // SAFETY: caller contract.
        unsafe { CStr::from_ptr(where_) }
            .to_string_lossy()
            .into_owned()
    };
    rt.clear_exception();
    // The C caller reads the pending exception from the error indicator.
    let _raised = rt.raise(Exc::RecursionError, format!("{message}{suffix}"));
    -1
}

/// `_Py_CheckRecursiveCall` (kept for the stable ABI): `Py_EnterRecursiveCall(where)` for the
/// interpreter's only thread state.
///
/// # Safety
/// `where_` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_CheckRecursiveCall(
    _tstate: *mut PyThreadState,
    where_: *const c_char,
) -> c_int {
    // SAFETY: forwarded contract.
    unsafe { Py_EnterRecursiveCall(where_) }
}

/// `Py_LeaveRecursiveCall`: nothing (the check is on the native stack depth).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_LeaveRecursiveCall() {}

/// `Py_GetRecursionLimit`: `sys.getrecursionlimit()`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetRecursionLimit() -> c_int {
    // SAFETY: exported-function contract.
    c_int::try_from(unsafe { crate::rt() }.thread().recursion_limit()).unwrap_or(c_int::MAX)
}

/// `Py_SetRecursionLimit`: sets the recursion limit without `sys.setrecursionlimit`'s checks
/// (values below 1 become 1).
#[unsafe(no_mangle)]
pub extern "C" fn Py_SetRecursionLimit(limit: c_int) {
    // SAFETY: exported-function contract.
    unsafe { crate::vm() }.set_recursion_limit(u32::try_from(limit.max(1)).unwrap_or(1));
}

// ---------------------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------------------

/// `Py_Initialize`: nothing (the interpreter runs already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_Initialize() {}

/// `Py_InitializeEx`: nothing (the interpreter runs already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_InitializeEx(_install_sigs: c_int) {}

/// `Py_Main`: fatal (ADR 0071): an extension module cannot start a second main program
/// inside the running interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn Py_Main(_argc: c_int, _argv: *mut *mut libc::wchar_t) -> c_int {
    crate::fatal(
        "Py_Main: x2 cannot run a main program from an extension module (the interpreter is already running)",
    )
}

/// `Py_BytesMain`: fatal, as `Py_Main`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_BytesMain(_argc: c_int, _argv: *mut *mut c_char) -> c_int {
    crate::fatal(
        "Py_BytesMain: x2 cannot run a main program from an extension module (the interpreter is already running)",
    )
}

// ---------------------------------------------------------------------------------------
// Path configuration (`Python/pathconfig.c`'s `_Py_path_config`, removed from the 3.15 API
// and kept for the stable ABI)
// ---------------------------------------------------------------------------------------

/// A NUL-terminated wide string owned by the path configuration.
type WideString = Option<Box<[libc::wchar_t]>>;

/// `_PyPathConfig`: the global path configuration the getters return pointers into.
struct PathConfig {
    /// Whether the fields were filled from the running interpreter
    /// (`_PyPathConfig_UpdateGlobal`).
    computed: bool,
    /// `sys.executable`.
    program_full_path: WideString,
    /// `sys.prefix`.
    prefix: WideString,
    /// `sys.exec_prefix`.
    exec_prefix: WideString,
    /// The path set by `Py_SetPath`.
    module_search_path: WideString,
    /// `sys.path` joined with `:`.
    calculated_module_search_path: WideString,
    /// `PYTHONHOME`, or the value set by `Py_SetPythonHome`.
    home: WideString,
    /// The program name (`argv[0]`), or the value set by `Py_SetProgramName`.
    program_name: WideString,
}

/// `_Py_path_config`.
static PATH_CONFIG: Mutex<PathConfig> = Mutex::new(PathConfig {
    computed: false,
    program_full_path: None,
    prefix: None,
    exec_prefix: None,
    module_search_path: None,
    calculated_module_search_path: None,
    home: None,
    program_name: None,
});

/// `text` as a NUL-terminated wide string.
fn wide_string(text: &str) -> Box<[libc::wchar_t]> {
    text.chars()
        .filter_map(|ch| libc::wchar_t::try_from(u32::from(ch)).ok())
        .chain([0])
        .collect()
}

/// A copy of the NUL-terminated wide string `text`; `None` when null or empty.
unsafe fn wide_copy(text: *const libc::wchar_t) -> WideString {
    if text.is_null() {
        return None;
    }
    let mut length = 0;
    // SAFETY: NUL-terminated (caller contract).
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    if length == 0 {
        return None;
    }
    // SAFETY: `length + 1` readable units, the NUL included.
    Some(unsafe { core::slice::from_raw_parts(text, length + 1) }.into())
}

/// `sys.<name>` as text, when it is a str.
fn sys_text(vm: &mut VmThread, name: &str) -> Option<String> {
    let Ok(value) = crate::sys::get_required(vm, name) else {
        vm.rt.clear_exception();
        return None;
    };
    Gc::<Str>::downcast(value).map(|text| text.to_string())
}

/// `sys.path`'s str entries joined with `:` (`config->module_search_paths`).
fn sys_path_text(vm: &mut VmThread) -> Option<String> {
    let Ok(path) = crate::sys::get_required(vm, "path") else {
        vm.rt.clear_exception();
        return None;
    };
    let path = Gc::<objects::list::List>::downcast(path)?;
    let entries: Vec<String> = (0..objects::list::len(path))
        .filter_map(|index| objects::list::item_at(path, index))
        .filter_map(|entry| Gc::<Str>::downcast(entry).map(|text| text.to_string()))
        .collect();
    Some(entries.join(":"))
}

/// The path configuration, filled from the running interpreter on first use.
fn path_config() -> std::sync::MutexGuard<'static, PathConfig> {
    let mut config = PATH_CONFIG.lock().unwrap_or_else(PoisonError::into_inner);
    if !config.computed {
        config.computed = true;
        // SAFETY: exported-function contract (called on the interpreter thread after init).
        let vm = unsafe { crate::vm() };
        let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
        config.program_full_path = sys_text(vm, "executable").map(|text| wide_string(&text));
        config.prefix = sys_text(vm, "prefix").map(|text| wide_string(&text));
        config.exec_prefix = sys_text(vm, "exec_prefix").map(|text| wide_string(&text));
        config.calculated_module_search_path = sys_path_text(vm).map(|text| wide_string(&text));
        if !vm::program::flags(vm).ignore_environment {
            config.home = std::env::var_os("PYTHONHOME")
                .filter(|home| !home.is_empty())
                .map(|home| {
                    crate::pyos::decode_locale(home.as_encoded_bytes())
                        .into_iter()
                        .chain([0])
                        .collect()
                });
        }
        config.program_name = Some(
            std::env::args_os()
                .next()
                .filter(|name| !name.is_empty())
                .map_or_else(
                    || wide_string("python3"),
                    |name| {
                        crate::pyos::decode_locale(name.as_encoded_bytes())
                            .into_iter()
                            .chain([0])
                            .collect()
                    },
                ),
        );
        if let Some(exception) = saved {
            let _ = vm.rt.raise_value(exception);
        }
    }
    config
}

/// The address of a path configuration string (null when unset); it stays valid until the
/// field is next set.
fn wide_ptr(field: &WideString) -> *mut libc::wchar_t {
    field
        .as_ref()
        .map_or(null_mut(), |text| text.as_ptr().cast_mut())
}

/// `Py_SetPath`: sets the module search path `Py_GetPath` returns and empties the prefixes; a
/// NULL `path` clears the whole path configuration.
///
/// # Safety
/// `path` is null or a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_SetPath(path: *const libc::wchar_t) {
    let mut config = path_config();
    if path.is_null() {
        config.program_full_path = None;
        config.prefix = None;
        config.exec_prefix = None;
        config.module_search_path = None;
        config.calculated_module_search_path = None;
        config.home = None;
        config.program_name = None;
        return;
    }
    config.prefix = Some(wide_string(""));
    config.exec_prefix = Some(wide_string(""));
    // SAFETY: NUL-terminated (caller contract); an empty path is kept as such.
    config.module_search_path = Some(unsafe { wide_copy(path) }.unwrap_or_else(|| wide_string("")));
    config.calculated_module_search_path = None;
}

/// `Py_SetPythonHome`: sets the home `Py_GetPythonHome` returns (NULL or empty: unset).
///
/// # Safety
/// `home` is null or a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_SetPythonHome(home: *const libc::wchar_t) {
    // SAFETY: caller contract.
    path_config().home = unsafe { wide_copy(home) };
}

/// `Py_SetProgramName`: sets the name `Py_GetProgramName` returns (NULL or empty: unset).
///
/// # Safety
/// `program_name` is null or a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_SetProgramName(program_name: *const libc::wchar_t) {
    // SAFETY: caller contract.
    path_config().program_name = unsafe { wide_copy(program_name) };
}

/// `Py_GetPath`: the path set by `Py_SetPath`, else `sys.path` joined with `:`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetPath() -> *mut libc::wchar_t {
    let config = path_config();
    if config.module_search_path.is_some() {
        wide_ptr(&config.module_search_path)
    } else {
        wide_ptr(&config.calculated_module_search_path)
    }
}

/// `Py_GetPrefix`: `sys.prefix`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetPrefix() -> *mut libc::wchar_t {
    wide_ptr(&path_config().prefix)
}

/// `Py_GetExecPrefix`: `sys.exec_prefix`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetExecPrefix() -> *mut libc::wchar_t {
    wide_ptr(&path_config().exec_prefix)
}

/// `Py_GetProgramFullPath`: `sys.executable`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetProgramFullPath() -> *mut libc::wchar_t {
    wide_ptr(&path_config().program_full_path)
}

/// `Py_GetPythonHome`: `PYTHONHOME` (ignored with `-E`), or the value set by
/// `Py_SetPythonHome`; NULL when unset.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetPythonHome() -> *mut libc::wchar_t {
    wide_ptr(&path_config().home)
}

/// `Py_GetProgramName`: the program name (`argv[0]`, `python3` when empty), or the value set
/// by `Py_SetProgramName`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetProgramName() -> *mut libc::wchar_t {
    wide_ptr(&path_config().program_name)
}

/// `_PyRuntime.orig_argv`: the process's original arguments as wide strings.
struct OrigArgv {
    /// The argument count.
    argc: c_int,
    /// The NUL-terminated arguments `argv` points into.
    _strings: Vec<Box<[libc::wchar_t]>>,
    /// The argument vector (NULL-terminated).
    argv: Vec<*mut libc::wchar_t>,
}

// SAFETY: built once and never mutated; C callers only read through the pointers.
unsafe impl Send for OrigArgv {}
// SAFETY: as above.
unsafe impl Sync for OrigArgv {}

/// The process's original arguments, built on first use.
static ORIG_ARGV: LazyLock<OrigArgv> = LazyLock::new(|| {
    let mut strings: Vec<Box<[libc::wchar_t]>> = std::env::args_os()
        .map(|arg| {
            crate::pyos::decode_locale(arg.as_encoded_bytes())
                .into_iter()
                .chain([0])
                .collect()
        })
        .collect();
    let mut argv: Vec<*mut libc::wchar_t> =
        strings.iter_mut().map(|text| text.as_mut_ptr()).collect();
    argv.push(null_mut());
    OrigArgv {
        argc: c_int::try_from(strings.len()).unwrap_or(c_int::MAX),
        _strings: strings,
        argv,
    }
});

/// `Py_GetArgcArgv`: the process's original command-line arguments (decoded with
/// `surrogateescape`), valid until the process exits.
///
/// # Safety
/// `argc` and `argv` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_GetArgcArgv(argc: *mut c_int, argv: *mut *mut *mut libc::wchar_t) {
    let orig = &*ORIG_ARGV;
    // SAFETY: writable (caller contract); the vector lives in a static.
    unsafe {
        *argc = orig.argc;
        *argv = orig.argv.as_ptr().cast_mut();
    }
}

/// The success status.
const fn status_ok() -> PyStatus {
    PyStatus {
        kind: 0,
        func: ptr::null(),
        err_msg: ptr::null(),
        exitcode: 0,
    }
}

/// `Py_InitializeFromConfig`: success (the interpreter runs already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_InitializeFromConfig(_config: *const c_void) -> PyStatus {
    status_ok()
}

/// `Py_PreInitialize`: success (the runtime is pre-initialized already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_PreInitialize(_config: *const c_void) -> PyStatus {
    status_ok()
}

/// `Py_PreInitializeFromArgs`: success (the runtime is pre-initialized already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_PreInitializeFromArgs(
    _config: *const c_void,
    _argc: Py_ssize_t,
    _argv: *mut *mut c_void,
) -> PyStatus {
    status_ok()
}

/// `Py_PreInitializeFromBytesArgs`: success (the runtime is pre-initialized already).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_PreInitializeFromBytesArgs(
    _config: *const c_void,
    _argc: Py_ssize_t,
    _argv: *mut *mut c_char,
) -> PyStatus {
    status_ok()
}

/// `Py_ExitStatusException`: exits with an exit status's code; aborts with an error status's
/// message (`Fatal Python error: <func>: <message>`).
#[unsafe(no_mangle)]
pub extern "C" fn Py_ExitStatusException(status: PyStatus) -> ! {
    if status.kind == 2 {
        if crate::is_initialized() {
            // SAFETY: exported-function contract.
            vm::program::exit_process(unsafe { crate::vm() }, status.exitcode);
        }
        std::process::exit(status.exitcode);
    }
    match (status.func.is_null(), status.err_msg.is_null()) {
        (false, false) => crate::fatal(&format!(
            "{}: {}",
            c_text(status.func),
            c_text(status.err_msg)
        )),
        (true, false) => crate::fatal(&c_text(status.err_msg)),
        _ => crate::fatal("Py_ExitStatusException() must not be called on success"),
    }
}

/// `Py_IsInitialized`: 1 while the C API is bound to a running interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn Py_IsInitialized() -> c_int {
    c_int::from(crate::is_initialized())
}

/// `Py_IsFinalizing`: 1 once the interpreter's exit hooks have run.
#[unsafe(no_mangle)]
pub extern "C" fn Py_IsFinalizing() -> c_int {
    c_int::from(current_finalizing().unwrap_or(false))
}

/// `Py_FinalizeEx`: 0 without finalizing (the interpreter that runs the extension finalizes
/// itself at exit; ADR 0071).
#[unsafe(no_mangle)]
pub const extern "C" fn Py_FinalizeEx() -> c_int {
    0
}

/// `Py_Finalize`: `Py_FinalizeEx`.
#[unsafe(no_mangle)]
pub const extern "C" fn Py_Finalize() {
    Py_FinalizeEx();
}

/// `Py_Exit`: runs the interpreter's shutdown sequence and exits with `status`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_Exit(status: c_int) -> ! {
    if crate::is_initialized() {
        // SAFETY: exported-function contract.
        vm::program::exit_process(unsafe { crate::vm() }, status);
    }
    std::process::exit(status)
}

/// CPython's `NEXITFUNCS`.
const MAX_EXIT_FUNCS: usize = 32;

/// The `Py_AtExit` functions, in registration order, and whether the C `atexit` hook exists.
static EXIT_FUNCS: Mutex<(Vec<unsafe extern "C" fn()>, bool)> = Mutex::new((Vec::new(), false));

/// The C `atexit` hook: the `Py_AtExit` functions, last registered first.
extern "C" fn call_exit_funcs() {
    loop {
        let next = EXIT_FUNCS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .pop();
        let Some(func) = next else {
            break;
        };
        // SAFETY: a function registered by C code with Py_AtExit.
        unsafe { func() };
    }
}

/// `Py_AtExit`: registers `func` to run at process exit after the interpreter shut down; 0, or
/// -1 when 32 functions are registered already.
#[unsafe(no_mangle)]
pub extern "C" fn Py_AtExit(func: Option<unsafe extern "C" fn()>) -> c_int {
    let Some(func) = func else {
        return -1;
    };
    let mut funcs = EXIT_FUNCS.lock().unwrap_or_else(PoisonError::into_inner);
    if funcs.0.len() >= MAX_EXIT_FUNCS {
        return -1;
    }
    if !funcs.1 {
        // SAFETY: registering a plain C function with atexit.
        if unsafe { libc::atexit(call_exit_funcs) } != 0 {
            return -1;
        }
        funcs.1 = true;
    }
    funcs.0.push(func);
    0
}

/// `PyUnstable_AtExit`: registers `func(data)` to run when the interpreter is torn down (after
/// the Python `atexit` callbacks, last registered first); 0, or -1 with `SystemError` for
/// another interpreter.
#[unsafe(no_mangle)]
pub extern "C" fn PyUnstable_AtExit(
    interp: *mut PyInterpreterState,
    func: Option<AtExitData>,
    data: *mut c_void,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(func) = func else {
        // The C caller reads the pending exception from the error indicator.
        let _raised = rt.raise(Exc::SystemError, "PyUnstable_AtExit: NULL callback");
        return -1;
    };
    if interp != interpreter() {
        // The C caller reads the pending exception from the error indicator.
        let _raised = rt.raise(
            Exc::SystemError,
            "PyUnstable_AtExit: not the current interpreter",
        );
        return -1;
    }
    // SAFETY: on the interpreter thread after init.
    unsafe { state() }.ll_callbacks.push((func, data as usize));
    0
}

// ---------------------------------------------------------------------------------------
// Version and build information
// ---------------------------------------------------------------------------------------

/// `Py_GetVersion`'s text: `sys.version`.
static VERSION: LazyLock<CString> =
    LazyLock::new(|| CString::new(vm::program::VERSION).unwrap_or_default());

/// The parenthesized part of `sys.version` (`Py_GetBuildInfo`).
static BUILD_INFO: LazyLock<CString> = LazyLock::new(|| {
    let version = vm::program::VERSION;
    let info = version
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .map_or("", |(info, _)| info);
    CString::new(info).unwrap_or_default()
});

/// The compiler part of `sys.version` (`Py_GetCompiler`).
static COMPILER: LazyLock<CString> = LazyLock::new(|| {
    let version = vm::program::VERSION;
    let compiler = version
        .split_once(") ")
        .map_or("", |(_, compiler)| compiler);
    CString::new(compiler).unwrap_or_default()
});

/// `Py_GetVersion`: `sys.version` as a C string.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetVersion() -> *const c_char {
    VERSION.as_ptr()
}

/// `Py_GetBuildInfo`: the build description inside `sys.version`'s parentheses.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetBuildInfo() -> *const c_char {
    BUILD_INFO.as_ptr()
}

/// `Py_GetCompiler`: the compiler part of `sys.version`.
#[unsafe(no_mangle)]
pub extern "C" fn Py_GetCompiler() -> *const c_char {
    COMPILER.as_ptr()
}

/// `Py_GetPlatform`: `sys.platform`.
#[unsafe(no_mangle)]
pub const extern "C" fn Py_GetPlatform() -> *const c_char {
    if cfg!(target_os = "macos") {
        c"darwin".as_ptr()
    } else {
        c"linux".as_ptr()
    }
}

/// `Py_GetCopyright`: `sys.copyright`.
#[unsafe(no_mangle)]
pub const extern "C" fn Py_GetCopyright() -> *const c_char {
    c"Copyright (c) 2001 Python Software Foundation.\nAll Rights Reserved.\n\n\
      Copyright (c) 2000 BeOpen.com.\nAll Rights Reserved.\n\n\
      Copyright (c) 1995-2001 Corporation for National Research Initiatives.\n\
      All Rights Reserved.\n\n\
      Copyright (c) 1991-1995 Stichting Mathematisch Centrum, Amsterdam.\n\
      All Rights Reserved."
        .as_ptr()
}

// ---------------------------------------------------------------------------------------
// Fatal errors
// ---------------------------------------------------------------------------------------

/// The text of a C string argument of a fatal-error function.
fn c_text(text: *const c_char) -> String {
    if text.is_null() {
        return String::from("<message is NULL>");
    }
    // SAFETY: the fatal-error functions take NUL-terminated strings.
    unsafe { CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

/// `Py_FatalError`: prints `Fatal Python error: <message>` and aborts.
#[unsafe(no_mangle)]
pub extern "C" fn Py_FatalError(message: *const c_char) -> ! {
    crate::fatal(&c_text(message))
}

/// `_Py_FatalErrorFunc` (the `Py_FatalError` macro): prints `Fatal Python error: <func>:
/// <message>` and aborts.
#[unsafe(no_mangle)]
pub extern "C" fn _Py_FatalErrorFunc(func: *const c_char, message: *const c_char) -> ! {
    if func.is_null() {
        crate::fatal(&c_text(message));
    }
    crate::fatal(&format!("{}: {}", c_text(func), c_text(message)))
}
