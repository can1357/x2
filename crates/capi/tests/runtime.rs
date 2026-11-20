//! The runtime area (W13): thread and interpreter state, the single-thread GIL functions,
//! `PyMutex` and `PyThread_type_lock`, thread-specific storage, pending calls, recursion
//! limits, version strings and the `PyOS_*`/`PyTime_*`/`Py_Hash*` helpers. Expected values
//! come from CPython 3.15.2 (`capi/tests/w13_runtime.c` checks the Python-facing parts through
//! the harness).

use core::ffi::{CStr, c_char, c_int, c_ulong, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use vm::{Interpreter, VmConfig};

unsafe extern "C" {
    fn PyThreadState_Get() -> *mut c_void;
    fn PyThreadState_GetUnchecked() -> *mut c_void;
    fn PyThreadState_GetID(tstate: *mut c_void) -> u64;
    fn PyThreadState_GetInterpreter(tstate: *mut c_void) -> *mut c_void;
    fn PyThreadState_GetDict() -> *mut c_void;
    fn PyInterpreterState_Main() -> *mut c_void;
    fn PyInterpreterState_Get() -> *mut c_void;
    fn PyInterpreterState_GetID(interp: *mut c_void) -> i64;
    fn PyEval_SaveThread() -> *mut c_void;
    fn PyEval_RestoreThread(tstate: *mut c_void);
    fn PyGILState_Ensure() -> c_int;
    fn PyGILState_Release(state: c_int);
    fn PyGILState_Check() -> c_int;
    fn PyGILState_GetThisThreadState() -> *mut c_void;
    fn PyMutex_Lock(m: *mut c_void);
    fn PyMutex_Unlock(m: *mut c_void);
    fn PyMutex_IsLocked(m: *mut c_void) -> c_int;
    fn PyThread_allocate_lock() -> *mut c_void;
    fn PyThread_free_lock(lock: *mut c_void);
    fn PyThread_acquire_lock(lock: *mut c_void, waitflag: c_int) -> c_int;
    fn PyThread_acquire_lock_timed(lock: *mut c_void, microseconds: i64, intr: c_int) -> c_int;
    fn PyThread_release_lock(lock: *mut c_void);
    fn PyThread_get_thread_ident() -> c_ulong;
    fn PyThread_start_new_thread(
        func: Option<unsafe extern "C" fn(*mut c_void)>,
        arg: *mut c_void,
    ) -> c_ulong;
    fn PyThread_tss_alloc() -> *mut c_void;
    fn PyThread_tss_create(key: *mut c_void) -> c_int;
    fn PyThread_tss_is_created(key: *mut c_void) -> c_int;
    fn PyThread_tss_set(key: *mut c_void, value: *mut c_void) -> c_int;
    fn PyThread_tss_get(key: *mut c_void) -> *mut c_void;
    fn PyThread_tss_free(key: *mut c_void);
    fn Py_AddPendingCall(
        func: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
        arg: *mut c_void,
    ) -> c_int;
    fn Py_MakePendingCalls() -> c_int;
    fn Py_GetRecursionLimit() -> c_int;
    fn Py_SetRecursionLimit(limit: c_int);
    fn Py_GetVersion() -> *const c_char;
    fn Py_GetPlatform() -> *const c_char;
    fn Py_IsInitialized() -> c_int;
    fn Py_IsFinalizing() -> c_int;
    fn PyOS_mystricmp(a: *const c_char, b: *const c_char) -> c_int;
    fn PyOS_mystrnicmp(a: *const c_char, b: *const c_char, size: isize) -> c_int;
    fn Py_HashPointer(ptr: *const c_void) -> isize;
    fn Py_HashBuffer(ptr: *const c_void, len: isize) -> isize;
    fn PyTime_AsSecondsDouble(t: i64) -> f64;
    fn PyTime_Monotonic(result: *mut i64) -> c_int;
    fn PyTime_TimeRaw(result: *mut i64) -> c_int;
    static Py_Version: c_ulong;
}

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

/// A deterministic interpreter bound to the C API.
fn interpreter() -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

#[test]
fn thread_and_interpreter_state() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let interp = interpreter();
    // SAFETY: the C API is bound to `interp` on this thread.
    unsafe {
        assert_eq!(Py_IsInitialized(), 1);
        assert_eq!(Py_IsFinalizing(), 0);
        let tstate = PyThreadState_Get();
        assert!(!tstate.is_null());
        assert_eq!(PyThreadState_GetUnchecked(), tstate);
        assert_eq!(PyThreadState_GetID(tstate), 1);
        let interp = PyThreadState_GetInterpreter(tstate);
        assert_eq!(interp, PyInterpreterState_Main());
        assert_eq!(interp, PyInterpreterState_Get());
        assert_eq!(PyInterpreterState_GetID(interp), 0);
        let dict = PyThreadState_GetDict();
        assert!(!dict.is_null());
        assert_eq!(PyThreadState_GetDict(), dict);
        // The public `PyThreadState.thread_id` (offset 176) is the thread's ident.
        let thread_id = tstate.cast::<u8>().add(176).cast::<c_ulong>().read();
        assert_eq!(thread_id, PyThread_get_thread_ident());
    }
    drop(interp);
}

#[test]
fn gil_functions_are_single_thread() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let interp = interpreter();
    // SAFETY: the C API is bound to `interp` on this thread.
    unsafe {
        assert_eq!(PyGILState_Check(), 1);
        let main = PyThreadState_Get();
        assert_eq!(PyGILState_GetThisThreadState(), main);
        // Held: Ensure is LOCKED and Release leaves the state current.
        let state = PyGILState_Ensure();
        assert_eq!(state, 0);
        PyGILState_Release(state);
        assert_eq!(PyThreadState_GetUnchecked(), main);
        // Released: Ensure is UNLOCKED and Release releases again.
        let saved = PyEval_SaveThread();
        assert_eq!(saved, main);
        assert!(PyThreadState_GetUnchecked().is_null());
        assert_eq!(PyGILState_Check(), 0);
        let state = PyGILState_Ensure();
        assert_eq!(state, 1);
        assert_eq!(PyThreadState_GetUnchecked(), main);
        PyGILState_Release(state);
        assert!(PyThreadState_GetUnchecked().is_null());
        PyEval_RestoreThread(saved);
        assert_eq!(PyThreadState_GetUnchecked(), main);
        // Other threads see no thread state and cannot start Python threads.
        let other = std::thread::spawn(|| {
            (
                PyGILState_GetThisThreadState().is_null(),
                PyGILState_Check(),
                PyThread_start_new_thread(None, null_mut()),
            )
        })
        .join()
        .expect("thread joins");
        assert_eq!(other, (true, 0, c_ulong::MAX));
    }
    drop(interp);
}

#[test]
fn locks_and_thread_specific_storage() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let interp = interpreter();
    // SAFETY: the C API is bound; the lock and mutex outlive the threads using them.
    unsafe {
        let mut mutex = 0_u8;
        let m = (&raw mut mutex).cast::<c_void>();
        assert_eq!(PyMutex_IsLocked(m), 0);
        PyMutex_Lock(m);
        assert_eq!(PyMutex_IsLocked(m), 1);
        PyMutex_Unlock(m);
        assert_eq!(PyMutex_IsLocked(m), 0);

        let lock = PyThread_allocate_lock();
        assert_eq!(PyThread_acquire_lock(lock, 1), 1);
        assert_eq!(PyThread_acquire_lock(lock, 0), 0);
        assert_eq!(PyThread_acquire_lock_timed(lock, 1000, 0), 0);
        let address = lock as usize;
        let waiter = std::thread::spawn(move || {
            PyThread_acquire_lock_timed(address as *mut c_void, 5_000_000, 0)
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        PyThread_release_lock(lock);
        assert_eq!(waiter.join().expect("thread joins"), 1);
        PyThread_release_lock(lock);
        PyThread_free_lock(lock);

        let key = PyThread_tss_alloc();
        assert_eq!(PyThread_tss_is_created(key), 0);
        assert_eq!(PyThread_tss_create(key), 0);
        assert_eq!(PyThread_tss_is_created(key), 1);
        let mut value = 7_i32;
        assert_eq!(PyThread_tss_set(key, (&raw mut value).cast()), 0);
        assert_eq!(PyThread_tss_get(key), (&raw mut value).cast());
        let address = key as usize;
        let other = std::thread::spawn(move || PyThread_tss_get(address as *mut c_void).is_null())
            .join()
            .expect("thread joins");
        assert!(other);
        PyThread_tss_free(key);
    }
    drop(interp);
}

/// Calls of [`pending`].
static PENDING_RUNS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn pending(arg: *mut c_void) -> c_int {
    PENDING_RUNS.fetch_add(arg.addr(), Ordering::SeqCst);
    0
}

#[test]
fn pending_calls_and_recursion_limit() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let interp = interpreter();
    // SAFETY: the C API is bound to `interp` on this thread.
    unsafe {
        PENDING_RUNS.store(0, Ordering::SeqCst);
        let added = std::thread::spawn(|| {
            Py_AddPendingCall(Some(pending), core::ptr::without_provenance_mut(3))
        })
        .join()
        .expect("thread joins");
        assert_eq!(added, 0);
        assert_eq!(
            Py_AddPendingCall(Some(pending), core::ptr::without_provenance_mut(4)),
            0
        );
        assert_eq!(Py_MakePendingCalls(), 0);
        assert_eq!(PENDING_RUNS.load(Ordering::SeqCst), 7);
        assert_eq!(Py_MakePendingCalls(), 0);
        assert_eq!(PENDING_RUNS.load(Ordering::SeqCst), 7);

        let limit = Py_GetRecursionLimit();
        assert_eq!(limit, 1000);
        Py_SetRecursionLimit(50);
        assert_eq!(Py_GetRecursionLimit(), 50);
        Py_SetRecursionLimit(0);
        assert_eq!(Py_GetRecursionLimit(), 1);
        Py_SetRecursionLimit(limit);
    }
    drop(interp);
}

#[test]
fn versions_strings_hashes_and_clocks() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let interp = interpreter();
    // SAFETY: the C API is bound to `vm` on this thread; the strings are NUL-terminated.
    unsafe {
        assert_eq!(Py_Version, 0x030F_02F0);
        let version = CStr::from_ptr(Py_GetVersion()).to_str().expect("utf-8");
        assert_eq!(version, vm::program::VERSION);
        let platform = CStr::from_ptr(Py_GetPlatform()).to_str().expect("utf-8");
        assert_eq!(
            platform,
            if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            }
        );

        assert_eq!(PyOS_mystricmp(c"abc".as_ptr(), c"ABC".as_ptr()), 0);
        assert_eq!(PyOS_mystricmp(c"abc".as_ptr(), c"abd".as_ptr()), -1);
        assert_eq!(PyOS_mystricmp(c"b".as_ptr(), c"A".as_ptr()), 1);
        assert_eq!(PyOS_mystricmp(c"".as_ptr(), c"a".as_ptr()), -97);
        assert_eq!(PyOS_mystricmp(c"ab".as_ptr(), c"a".as_ptr()), 98);
        assert_eq!(PyOS_mystrnicmp(c"abcX".as_ptr(), c"ABCy".as_ptr(), 3), 0);
        assert_eq!(PyOS_mystrnicmp(c"abc".as_ptr(), c"abd".as_ptr(), 3), -1);
        assert_eq!(PyOS_mystrnicmp(c"abc".as_ptr(), c"abd".as_ptr(), 0), 0);
        assert_eq!(PyOS_mystrnicmp(c"ab".as_ptr(), c"abc".as_ptr(), 5), -99);
        assert_eq!(PyOS_mystrnicmp(c"ab".as_ptr(), c"abc".as_ptr(), -1), 0);

        assert_eq!(Py_HashPointer(core::ptr::without_provenance(0)), 0);
        assert_eq!(Py_HashPointer(core::ptr::without_provenance(0x10)), 1);
        assert_eq!(
            Py_HashPointer(core::ptr::without_provenance(0x1234_5670)),
            19_088_743
        );
        assert_eq!(
            Py_HashPointer(core::ptr::without_provenance(1)),
            1_152_921_504_606_846_976
        );
        assert_eq!(Py_HashBuffer(c"".as_ptr().cast(), 0), 0);
        assert_ne!(Py_HashBuffer(c"abc".as_ptr().cast(), 3), 0);

        assert_eq!(
            PyTime_AsSecondsDouble(3_000_000_000).to_bits(),
            3.0_f64.to_bits()
        );
        assert_eq!(
            PyTime_AsSecondsDouble(1_500_000_000).to_bits(),
            1.5_f64.to_bits()
        );
        let (mut first, mut second, mut now) = (0_i64, 0_i64, 0_i64);
        assert_eq!(PyTime_Monotonic(&raw mut first), 0);
        assert_eq!(PyTime_Monotonic(&raw mut second), 0);
        assert!(second >= first);
        assert_eq!(PyTime_TimeRaw(&raw mut now), 0);
        assert!(now > 1_600_000_000_000_000_000);
    }
    drop(interp);
}
