//! Operating-system helpers of the C API: `pystrcmp.h`, `intrcheck.h`, `osmodule.h`, the signal
//! functions of `pylifecycle.h`/`pyerrors.h`, `PyOS_Readline`, the `pytime.h` clocks and the
//! `pyhash.h` functions.
//!
//! The signal state (the tripped SIGINT flag, the wakeup descriptor) and the `os.fork`
//! callbacks belong to the builtins crate's `_signal` and `posix` modules, which this crate
//! cannot depend on: builtins registers an [`OsHooks`] table at start-up ([`set_os_hooks`]),
//! and the exported functions forward to it.

#![expect(non_camel_case_types, reason = "CPython C API names")]

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};

use abi::Value;
use objects::{Exc, Gc, Name, PyResult, Rt, TypeFlags, bytes, call, hashing, slots};
use vm::VmThread;

use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject};
use crate::mirror;

// ---------------------------------------------------------------------------------------
// Hooks from the builtins crate
// ---------------------------------------------------------------------------------------

/// Process services of the builtins crate's `_signal` and `posix` modules that the C API
/// forwards to.
pub struct OsHooks {
    /// `PyOS_InterruptOccurred`: true, and the SIGINT flag cleared, when SIGINT arrived since
    /// the last check.
    pub interrupt_occurred: fn(&VmThread) -> bool,
    /// `PySignal_SetWakeupFd`: replaces the signal wakeup descriptor (-1 disables it) and
    /// returns the previous one.
    pub set_wakeup_fd: fn(c_int) -> c_int,
    /// `PyOS_BeforeFork`: the `os.register_at_fork(before=...)` callbacks.
    pub before_fork: ForkHook,
    /// `PyOS_AfterFork_Parent`: the `after_in_parent` callbacks.
    pub after_fork_parent: ForkHook,
    /// `PyOS_AfterFork_Child`: the child's signal reset and `after_in_child` callbacks.
    pub after_fork_child: ForkHook,
}

/// A fork service: runs the registered callbacks (each failure reported as unraisable).
pub type ForkHook = fn(&mut VmThread) -> PyResult<()>;

static OS_HOOKS: AtomicPtr<OsHooks> = AtomicPtr::new(null_mut());

/// Registers the builtins crate's process services (idempotent; the last table wins).
pub fn set_os_hooks(hooks: &'static OsHooks) {
    OS_HOOKS.store(ptr::from_ref(hooks).cast_mut(), Ordering::Release);
}

/// The registered process services.
fn os_hooks() -> Option<&'static OsHooks> {
    let hooks = OS_HOOKS.load(Ordering::Acquire);
    // SAFETY: only `&'static OsHooks` references are stored.
    (!hooks.is_null()).then(|| unsafe { &*hooks })
}

/// Runs a fork callback hook; an exception it leaves is reported as unraisable (CPython's
/// `run_at_forkers`).
fn run_fork_hook(select: fn(&OsHooks) -> ForkHook) {
    if !crate::is_initialized() {
        return;
    }
    let Some(hooks) = os_hooks() else {
        return;
    };
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if select(hooks)(vm).is_err() {
        vm.rt
            .report_pending_unraisable(Value::NONE, "Exception ignored in fork callback");
    }
}

// ---------------------------------------------------------------------------------------
// pystrcmp.h
// ---------------------------------------------------------------------------------------

/// The byte at `p`, lower-cased in ASCII (`Py_TOLOWER`).
///
/// # Safety
/// `p` points at a readable byte.
const unsafe fn lower(p: *const u8) -> u8 {
    // SAFETY: caller contract.
    unsafe { *p }.to_ascii_lowercase()
}

/// `PyOS_mystricmp`: ASCII case-insensitive comparison; the difference of the first
/// differing lower-cased bytes.
///
/// # Safety
/// `s1` and `s2` are NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_mystricmp(s1: *const c_char, s2: *const c_char) -> c_int {
    let (mut p1, mut p2) = (s1.cast::<u8>(), s2.cast::<u8>());
    // SAFETY: the loop stops at either terminator (caller contract).
    unsafe {
        while *p1 != 0 && *p2 != 0 && lower(p1) == lower(p2) {
            p1 = p1.add(1);
            p2 = p2.add(1);
        }
        c_int::from(lower(p1)) - c_int::from(lower(p2))
    }
}

/// `PyOS_mystrnicmp`: as `PyOS_mystricmp` on at most `size` bytes (0 for `size` 0).
///
/// # Safety
/// `s1` and `s2` are NUL-terminated or at least `size` bytes long.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_mystrnicmp(
    s1: *const c_char,
    s2: *const c_char,
    mut size: Py_ssize_t,
) -> c_int {
    if size == 0 {
        return 0;
    }
    let (mut p1, mut p2) = (s1.cast::<u8>(), s2.cast::<u8>());
    // SAFETY: the loop stops at either terminator or after `size - 1` bytes (caller
    // contract).
    unsafe {
        loop {
            size -= 1;
            if size <= 0 || *p1 == 0 || *p2 == 0 || lower(p1) != lower(p2) {
                break;
            }
            p1 = p1.add(1);
            p2 = p2.add(1);
        }
        c_int::from(lower(p1)) - c_int::from(lower(p2))
    }
}

// ---------------------------------------------------------------------------------------
// Signals and fork
// ---------------------------------------------------------------------------------------

/// `PyOS_InterruptOccurred`: 1 when an interrupt arrived since the last check; 0 otherwise.
///
/// The interrupt is SIGINT on the interpreter thread (its flag cleared), or a pending
/// `_x2.interrupt` of the calling thread (the request consumed, ADR 0209).
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_InterruptOccurred() -> c_int {
    if crate::attached_thread().is_null() {
        return 0;
    }
    // SAFETY: the calling thread is attached.
    if unsafe { crate::vm() }.take_pending_interrupt() {
        return 1;
    }
    if !crate::runtime::on_interpreter_thread() {
        return 0;
    }
    let Some(hooks) = os_hooks() else {
        return 0;
    };
    // SAFETY: exported-function contract.
    c_int::from((hooks.interrupt_occurred)(unsafe { crate::vm() }))
}

/// `PySignal_SetWakeupFd`: sets the descriptor written on every signal (negative: none) and
/// returns the previous one; -1 when the signal module is not available (any thread may call
/// it).
#[unsafe(no_mangle)]
pub extern "C" fn PySignal_SetWakeupFd(fd: c_int) -> c_int {
    os_hooks().map_or(-1, |hooks| (hooks.set_wakeup_fd)(fd.max(-1)))
}

/// `PyOS_BeforeFork`: runs the `os.register_at_fork(before=...)` callbacks.
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_BeforeFork() {
    run_fork_hook(|hooks| hooks.before_fork);
}

/// `PyOS_AfterFork_Parent`: runs the `after_in_parent` callbacks.
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_AfterFork_Parent() {
    run_fork_hook(|hooks| hooks.after_fork_parent);
}

/// `PyOS_AfterFork_Child`: updates the main thread state's ids, resets the signal state and
/// runs the `after_in_child` callbacks.
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_AfterFork_Child() {
    run_fork_hook(|hooks| hooks.after_fork_child);
}

/// `PyOS_AfterFork`: `PyOS_AfterFork_Child` (deprecated alias).
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_AfterFork() {
    PyOS_AfterFork_Child();
}

/// `PyOS_getsig`: the current handler of `sig`, or `SIG_ERR`.
///
/// Both this and `PyOS_setsig` see `SIGURG`'s disposition through
/// `pal::signal::kick::sigaction` (ADR 0209).
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_getsig(sig: c_int) -> libc::sighandler_t {
    // SAFETY: a zeroed sigaction is a valid output buffer.
    let mut context: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: a null new action only reads the disposition.
    if unsafe { pal::signal::kick::sigaction(sig, ptr::null(), &raw mut context) } == -1 {
        return libc::SIG_ERR;
    }
    context.sa_sigaction
}

/// `PyOS_setsig`: installs `handler` for `sig` (`SA_ONSTACK`, empty mask) and returns the
/// previous handler, or `SIG_ERR`.
#[unsafe(no_mangle)]
pub extern "C" fn PyOS_setsig(sig: c_int, handler: libc::sighandler_t) -> libc::sighandler_t {
    // SAFETY: zeroed sigactions are valid; the mask is initialised below.
    let mut context: libc::sigaction = unsafe { core::mem::zeroed() };
    // SAFETY: as above.
    let mut old: libc::sigaction = unsafe { core::mem::zeroed() };
    context.sa_sigaction = handler;
    context.sa_flags = libc::SA_ONSTACK;
    // SAFETY: valid sigaction structures; an invalid signal number reports -1.
    unsafe {
        libc::sigemptyset(&raw mut context.sa_mask);
        if pal::signal::kick::sigaction(sig, &raw const context, &raw mut old) == -1 {
            return libc::SIG_ERR;
        }
    }
    old.sa_sigaction
}

// ---------------------------------------------------------------------------------------
// osmodule.h
// ---------------------------------------------------------------------------------------

/// `os.fspath(path)`: `str` and `bytes` unchanged, else the result of `__fspath__`.
fn fspath(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let is_path = |rt: &Rt, value: Value| {
        rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
            || Gc::<bytes::Bytes>::downcast(value).is_some()
    };
    if is_path(rt, value) {
        return Ok(value);
    }
    let Some(method) =
        slots::lookup_special(rt, value, Name::Fspath)?.filter(|method| !method.is_none())
    else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let result = call::call(rt, method, &[], Value::NONE)?;
    if is_path(rt, result) {
        return Ok(result);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "expected {}.__fspath__() to return str or bytes, not {}",
            rt.type_name(value),
            rt.type_name(result)
        ),
    ))
}

/// `PyOS_FSPath`: `os.fspath(path)` (new reference).
///
/// # Safety
/// `path` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_FSPath(path: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, path) }.and_then(|value| fspath(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

// ---------------------------------------------------------------------------------------
// PyOS_Readline
// ---------------------------------------------------------------------------------------

/// `PyOS_InputHook`: called while waiting for input (the `readline` module calls it).
#[unsafe(no_mangle)]
pub static mut PyOS_InputHook: Option<unsafe extern "C" fn() -> c_int> = None;

/// A `PyOS_ReadlineFunctionPointer` function.
type ReadlineFn =
    unsafe extern "C" fn(*mut libc::FILE, *mut libc::FILE, *const c_char) -> *mut c_char;

/// `PyOS_ReadlineFunctionPointer`: the line reader `PyOS_Readline` calls.
#[unsafe(no_mangle)]
pub static mut PyOS_ReadlineFunctionPointer: Option<ReadlineFn> = Some(PyOS_StdioReadline);

/// `_PyOS_ReadlineTState`: the thread state `PyOS_Readline` released while reading, null
/// otherwise (the `readline` module restores it to run signal handlers while it waits).
#[unsafe(no_mangle)]
pub static mut _PyOS_ReadlineTState: *mut crate::runtime::PyThreadState = null_mut();

/// `PyOS_StdioReadline`: writes `prompt` to stderr, reads one line from `sys_stdin`; returns a
/// `PyMem_RawMalloc` buffer with the line (empty at end of input), or null on memory errors.
///
/// # Safety
/// `sys_stdin` is a readable `FILE`; `prompt` is null or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_StdioReadline(
    sys_stdin: *mut libc::FILE,
    _sys_stdout: *mut libc::FILE,
    prompt: *const c_char,
) -> *mut c_char {
    let mut line: *mut c_char = null_mut();
    let mut capacity: usize = 0;
    // SAFETY: valid streams and strings (caller contract); getline allocates with malloc,
    // which `PyMem_RawFree` releases.
    unsafe {
        if !prompt.is_null() {
            let stderr = stderr_file();
            libc::fputs(prompt, stderr);
            libc::fflush(stderr);
        }
        if libc::getline(&raw mut line, &raw mut capacity, sys_stdin) < 0 {
            libc::free(line.cast());
            return libc::calloc(1, 1).cast::<c_char>();
        }
    }
    line
}

/// The C library's `stdin` stream.
fn stdin_file() -> *mut libc::FILE {
    unsafe extern "C" {
        #[cfg_attr(target_os = "macos", link_name = "__stdinp")]
        static mut stdin: *mut libc::FILE;
    }
    // SAFETY: the C library initialises `stdin` before `main`.
    unsafe { stdin }
}

/// The C library's `stdout` stream.
fn stdout_file() -> *mut libc::FILE {
    unsafe extern "C" {
        #[cfg_attr(target_os = "macos", link_name = "__stdoutp")]
        static mut stdout: *mut libc::FILE;
    }
    // SAFETY: the C library initialises `stdout` before `main`.
    unsafe { stdout }
}

/// The C library's `stderr` stream.
fn stderr_file() -> *mut libc::FILE {
    unsafe extern "C" {
        #[cfg_attr(target_os = "macos", link_name = "__stderrp")]
        static mut stderr: *mut libc::FILE;
    }
    // SAFETY: the C library initialises `stderr` before `main`.
    unsafe { stderr }
}

/// Whether `file`'s descriptor is a terminal.
///
/// # Safety
/// `file` is a valid `FILE`.
unsafe fn file_is_terminal(file: *mut libc::FILE) -> bool {
    // SAFETY: caller contract.
    unsafe { libc::isatty(libc::fileno(file)) != 0 }
}

/// `PyOS_Readline`: reads a line without the thread state.
///
/// It reads with `PyOS_ReadlineFunctionPointer` when both streams are terminals and with
/// `PyOS_StdioReadline` otherwise, and returns a
/// `PyMem_Malloc` buffer (empty at end of input), or NULL with an exception (re-entry, a
/// signal handler's exception) or with none (the reader was interrupted).
///
/// # Safety
/// As for `PyOS_StdioReadline`; on the interpreter thread with a current thread state.
#[unsafe(no_mangle)]
#[expect(
    clippy::used_underscore_items,
    reason = "`_PyOS_ReadlineTState` is CPython's exported name"
)]
pub unsafe extern "C" fn PyOS_Readline(
    sys_stdin: *mut libc::FILE,
    sys_stdout: *mut libc::FILE,
    prompt: *const c_char,
) -> *mut c_char {
    let tstate = crate::runtime::PyThreadState_GetUnchecked();
    // SAFETY: the reader state is used only on the interpreter thread.
    if unsafe { _PyOS_ReadlineTState } == tstate {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(Exc::RuntimeError, "can't re-enter readline");
        return null_mut();
    }
    let saved = crate::runtime::PyEval_SaveThread();
    // SAFETY: C writes these statics only on the interpreter thread; streams and prompt are
    // valid (caller contract).
    let line = unsafe {
        _PyOS_ReadlineTState = tstate;
        let reader = if let Some(reader) = PyOS_ReadlineFunctionPointer {
            reader
        } else {
            PyOS_ReadlineFunctionPointer = Some(PyOS_StdioReadline);
            PyOS_StdioReadline
        };
        if file_is_terminal(sys_stdin) && file_is_terminal(sys_stdout) {
            reader(sys_stdin, sys_stdout, prompt)
        } else {
            PyOS_StdioReadline(sys_stdin, sys_stdout, prompt)
        }
    };
    // SAFETY: the thread state released above; the reader state is the interpreter thread's.
    unsafe {
        crate::runtime::PyEval_RestoreThread(saved);
        _PyOS_ReadlineTState = null_mut();
    }
    if line.is_null() {
        return null_mut();
    }
    // SAFETY: the reader returned a NUL-terminated `PyMem_RawMalloc` buffer.
    let length = unsafe { CStr::from_ptr(line) }.to_bytes_with_nul().len();
    // SAFETY: on the interpreter thread.
    let copy = unsafe { crate::mem::PyMem_Malloc(length) }.cast::<c_char>();
    if copy.is_null() {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
    } else {
        // SAFETY: both buffers hold `length` bytes.
        unsafe { ptr::copy_nonoverlapping(line, copy, length) };
    }
    // SAFETY: the reader's buffer, no longer used.
    unsafe { crate::mem::PyMem_RawFree(line.cast()) };
    copy
}

/// Whether a line editor (the `readline` module's) replaced `PyOS_StdioReadline` as
/// `PyOS_ReadlineFunctionPointer`, so terminal input goes through [`read_terminal_line`].
pub fn line_editor_installed() -> bool {
    if !crate::is_initialized() {
        return false;
    }
    // SAFETY: C writes the pointer only on the interpreter thread; read by value.
    let reader = unsafe { PyOS_ReadlineFunctionPointer };
    reader.is_some_and(|reader| !ptr::fn_addr_eq(reader, PyOS_StdioReadline as ReadlineFn))
}

/// Reads a line of terminal input as CPython's `input()` and interactive loop do.
///
/// It makes one [`PyOS_Readline`] call over the C library's `stdin` and `stdout` showing `prompt`. The
/// bytes keep their line terminator and are empty at end of input; an interrupted read raises
/// the pending signal handler's exception, or `KeyboardInterrupt`.
///
/// The C API must be initialized ([`line_editor_installed`] implies it).
pub fn read_terminal_line(rt: &mut Rt, prompt: &CStr) -> PyResult<Vec<u8>> {
    let scope = crate::CallScope::enter(rt);
    // SAFETY: the C library's standard streams and a NUL-terminated prompt, on the
    // interpreter thread inside a C call scope.
    let line = unsafe { PyOS_Readline(stdin_file(), stdout_file(), prompt.as_ptr()) };
    drop(scope);
    if line.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        // SAFETY: called with the interpreter thread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
        return Err(rt.raise(Exc::KeyboardInterrupt, objects::ErrArg::Empty));
    }
    // SAFETY: `PyOS_Readline` returned a NUL-terminated `PyMem_Malloc` buffer, freed after
    // the copy.
    let bytes = unsafe {
        let bytes = CStr::from_ptr(line).to_bytes().to_vec();
        crate::mem::PyMem_Free(line.cast());
        bytes
    };
    Ok(bytes)
}

// ---------------------------------------------------------------------------------------
// pytime.h
// ---------------------------------------------------------------------------------------

/// `PyTime_t`: nanoseconds.
pub type PyTime_t = i64;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

/// The system clock in nanoseconds, or the OS error.
fn realtime() -> Result<PyTime_t, std::io::Error> {
    // SAFETY: a zeroed timespec is a valid output buffer.
    let mut now: libc::timespec = unsafe { core::mem::zeroed() };
    // SAFETY: valid clock id and output buffer.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &raw mut now) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(now.tv_sec * 1_000_000_000 + now.tv_nsec)
}

/// The monotonic clock in nanoseconds (`time.monotonic_ns()`), or the OS error.
#[cfg_attr(
    target_os = "macos",
    expect(
        clippy::unnecessary_wraps,
        reason = "the mach clock cannot fail; `clock_gettime` on other hosts can"
    )
)]
fn monotonic() -> Result<PyTime_t, std::io::Error> {
    #[cfg(target_os = "macos")]
    {
        let mut base = Timebase::default();
        // SAFETY: the kernel fills the timebase; the tick counter has no preconditions.
        let ticks = unsafe {
            mach_timebase_info(&raw mut base);
            mach_absolute_time()
        };
        let nanos = u128::from(ticks) * u128::from(base.numer) / u128::from(base.denom.max(1));
        Ok(i64::try_from(nanos).unwrap_or(i64::MAX))
    }
    #[cfg(not(target_os = "macos"))]
    {
        // SAFETY: a zeroed timespec is a valid output buffer.
        let mut now: libc::timespec = unsafe { core::mem::zeroed() };
        // SAFETY: valid clock id and output buffer.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(now.tv_sec * 1_000_000_000 + now.tv_nsec)
    }
}

/// Stores a clock reading; on error raises `OSError` (unless `raw`) and stores 0.
///
/// # Safety
/// `result` is writable.
unsafe fn store_time(
    result: *mut PyTime_t,
    reading: Result<PyTime_t, std::io::Error>,
    raw: bool,
) -> c_int {
    match reading {
        Ok(nanos) => {
            // SAFETY: caller contract.
            unsafe { *result = nanos };
            0
        }
        Err(error) => {
            // SAFETY: caller contract.
            unsafe { *result = 0 };
            if !raw && crate::is_initialized() {
                // The C caller reads the pending exception from the error indicator.
                // SAFETY: exported-function contract.
                let _raised = unsafe { crate::rt() }.raise(Exc::OSError, error.to_string());
            }
            -1
        }
    }
}

/// `PyTime_Time`: the system clock; 0, or -1 with `OSError`.
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_Time(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, realtime(), false) }
}

/// `PyTime_TimeRaw`: as `PyTime_Time` without raising (no thread state needed).
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_TimeRaw(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, realtime(), true) }
}

/// `PyTime_Monotonic`: the monotonic clock; 0, or -1 with `OSError`.
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_Monotonic(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, monotonic(), false) }
}

/// `PyTime_MonotonicRaw`: as `PyTime_Monotonic` without raising.
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_MonotonicRaw(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, monotonic(), true) }
}

/// `PyTime_PerfCounter`: the performance counter (the monotonic clock, as in CPython).
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_PerfCounter(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, monotonic(), false) }
}

/// `PyTime_PerfCounterRaw`: as `PyTime_PerfCounter` without raising.
///
/// # Safety
/// `result` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTime_PerfCounterRaw(result: *mut PyTime_t) -> c_int {
    // SAFETY: caller contract.
    unsafe { store_time(result, monotonic(), true) }
}

/// `PyTime_AsSecondsDouble`: nanoseconds as seconds (whole seconds converted exactly).
#[unsafe(no_mangle)]
pub extern "C" fn PyTime_AsSecondsDouble(t: PyTime_t) -> f64 {
    if t % 1_000_000_000 == 0 {
        (t / 1_000_000_000) as f64
    } else {
        t as f64 / 1e9
    }
}

// ---------------------------------------------------------------------------------------
// pyhash.h
// ---------------------------------------------------------------------------------------

/// `PyHash_FuncDef`: the string hash algorithm.
#[repr(C)]
pub struct PyHash_FuncDef {
    /// The hash function (`Py_HashBuffer`).
    pub hash: unsafe extern "C" fn(*const c_void, Py_ssize_t) -> Py_hash_t,
    /// The algorithm's name.
    pub name: *const c_char,
    /// Bits of the hash.
    pub hash_bits: c_int,
    /// Bits of the seed.
    pub seed_bits: c_int,
}

// SAFETY: the definition is immutable and its string is a static C literal.
unsafe impl Sync for PyHash_FuncDef {}

static HASH_FUNC_DEF: PyHash_FuncDef = PyHash_FuncDef {
    hash: Py_HashBuffer,
    name: c"siphash13".as_ptr(),
    hash_bits: 64,
    seed_bits: 128,
};

/// `PyHash_GetFuncDef`: SipHash-1-3, 64 hash bits, 128 seed bits (`sys.hash_info`).
#[unsafe(no_mangle)]
pub extern "C" fn PyHash_GetFuncDef() -> *const PyHash_FuncDef {
    &raw const HASH_FUNC_DEF
}

/// `_Py_HashSecret`: CPython's internal `_Py_HashSecret_t`, a 24-byte union.
///
/// The words are `siphash.k0` and `siphash.k1` (the main runtime's str/bytes hash key), then
/// the `djbx33a` suffix, which is also expat's `hashsalt`. Code that reimplements CPython's
/// hashes reads it (numba, through ctypes). The executable fills it at start-up
/// ([`publish_hash_secret`]), as CPython's `_Py_HashRandomization_Init`.
#[unsafe(no_mangle)]
pub static mut _Py_HashSecret: [u64; 3] = [0; 3];

/// Copies the main runtime's hash secret (`RtShared::hash_key`, `hash_salt`) into
/// `_Py_HashSecret`; the executable calls it once, before any Python code runs.
#[expect(clippy::used_underscore_items, reason = "CPython's exported name")]
pub fn publish_hash_secret(rt: &Rt) {
    let shared = rt.shared();
    let [k0, k1] = shared.hash_key;
    let secret = [k0, k1, shared.hash_salt];
    // SAFETY: written once at start-up, before any extension or ctypes code can read it.
    unsafe { (&raw mut _Py_HashSecret).write(secret) };
}

/// `Py_HashPointer`: the address rotated right by 4 bits (-1 becomes -2).
#[unsafe(no_mangle)]
pub extern "C" fn Py_HashPointer(ptr: *const c_void) -> Py_hash_t {
    let hash = (ptr as usize).rotate_right(4) as Py_hash_t;
    if hash == -1 { -2 } else { hash }
}

/// `PyObject_GenericHash`: `object.__hash__(obj)`, the identity hash of the object.
///
/// # Safety
/// Exported-function contract; `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericHash(obj: *mut PyObject) -> Py_hash_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    unsafe { mirror::value(rt, obj) }.map_or(-1, |value| {
        let rotated = (value.id() as u64).rotate_right(4) as Py_hash_t;
        if rotated == -1 { -2 } else { rotated }
    })
}

/// `Py_HashBuffer`: the hash of `bytes(ptr[:len])` (0 for an empty buffer).
///
/// # Safety
/// `ptr` points at `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_HashBuffer(ptr: *const c_void, len: Py_ssize_t) -> Py_hash_t {
    let Ok(len) = usize::try_from(len) else {
        return 0;
    };
    if len == 0 || ptr.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let data = unsafe { core::slice::from_raw_parts(ptr.cast::<u8>(), len) };
    // SAFETY: exported-function contract.
    hashing::hash_bytes(unsafe { crate::rt() }, data) as Py_hash_t
}

// ---------------------------------------------------------------------------------------
// Locale encoding (`Python/fileutils.c`; the locale encoding is UTF-8, as on macOS and in
// CPython's UTF-8 Mode)
// ---------------------------------------------------------------------------------------

/// `_Py_DecodeUTF8Ex` with `surrogateescape`: the wide characters of `bytes`, each undecodable
/// byte becoming U+DC80..U+DCFF.
pub fn decode_locale(bytes: &[u8]) -> Vec<libc::wchar_t> {
    let mut wide = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        wide.extend(
            chunk
                .valid()
                .chars()
                .filter_map(|ch| libc::wchar_t::try_from(u32::from(ch)).ok()),
        );
        wide.extend(
            chunk
                .invalid()
                .iter()
                .filter_map(|&byte| libc::wchar_t::try_from(0xDC00 + u32::from(byte)).ok()),
        );
    }
    wide
}

/// `_Py_EncodeUTF8Ex` with `surrogateescape`: the bytes of `text`, or the index of the first
/// character that cannot be encoded (a surrogate outside U+DC80..U+DCFF, or no code point).
pub fn encode_locale(text: &[libc::wchar_t]) -> Result<Vec<u8>, usize> {
    let mut out = Vec::with_capacity(text.len());
    for (index, &unit) in text.iter().enumerate() {
        let code = u32::try_from(unit).map_err(|_| index)?;
        if (0xDC80..=0xDCFF).contains(&code) {
            out.push(u8::try_from(code - 0xDC00).map_err(|_| index)?);
            continue;
        }
        let ch = char::from_u32(code).ok_or(index)?;
        let mut buffer = [0; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }
    Ok(out)
}

/// `Py_DecodeLocale`: decodes `arg` (`surrogateescape`) into a wide string allocated with
/// `PyMem_RawMalloc`; stores its length in `*wlen`. NULL with `*wlen = (size_t)-1` when memory
/// runs out.
///
/// # Safety
/// `arg` is a NUL-terminated string; `wlen` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_DecodeLocale(
    arg: *const c_char,
    wlen: *mut usize,
) -> *mut libc::wchar_t {
    // SAFETY: NUL-terminated (caller contract).
    let wide = decode_locale(unsafe { core::ffi::CStr::from_ptr(arg) }.to_bytes());
    let size = (wide.len() + 1).saturating_mul(size_of::<libc::wchar_t>());
    // SAFETY: a raw allocation of `size` bytes.
    let out = unsafe { crate::mem::PyMem_RawMalloc(size) }.cast::<libc::wchar_t>();
    if out.is_null() {
        if !wlen.is_null() {
            // SAFETY: writable (caller contract).
            unsafe { *wlen = usize::MAX };
        }
        return null_mut();
    }
    // SAFETY: `out` holds `wide.len() + 1` units.
    unsafe {
        ptr::copy_nonoverlapping(wide.as_ptr(), out, wide.len());
        *out.add(wide.len()) = 0;
        if !wlen.is_null() {
            *wlen = wide.len();
        }
    }
    out
}

/// `Py_EncodeLocale`: encodes `text` (`surrogateescape`) into a byte string allocated with
/// `PyMem_Malloc`.
///
/// `*error_pos` is `(size_t)-1` on success and on memory errors, the index of the invalid
/// character on encoding errors (both return NULL).
///
/// # Safety
/// `text` is a NUL-terminated wide string; `error_pos` is null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_EncodeLocale(
    text: *const libc::wchar_t,
    error_pos: *mut usize,
) -> *mut c_char {
    let mut length = 0;
    // SAFETY: NUL-terminated (caller contract).
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: `length` units precede the NUL.
    let encoded = encode_locale(unsafe { core::slice::from_raw_parts(text, length) });
    let set_pos = |pos: usize| {
        if !error_pos.is_null() {
            // SAFETY: writable (caller contract).
            unsafe { *error_pos = pos };
        }
    };
    let bytes = match encoded {
        Ok(bytes) => bytes,
        Err(index) => {
            set_pos(index);
            return null_mut();
        }
    };
    set_pos(usize::MAX);
    // SAFETY: an allocation of `bytes.len() + 1` bytes.
    let out = unsafe { crate::mem::PyMem_Malloc(bytes.len() + 1) }.cast::<c_char>();
    if out.is_null() {
        return null_mut();
    }
    // SAFETY: `out` holds `bytes.len() + 1` bytes.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    out
}
