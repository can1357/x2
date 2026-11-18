//! Native `faulthandler`: Python tracebacks on fatal signals, on user signals and after a
//! timeout, written without allocating (ADR 0024 lists what differs from CPython).
//!
//! **The dump.** [`dump_traceback`] walks the frame chain of the interpreter thread from its
//! published `th.base`/`th.pc` through the frame headers (`vm::frame::caller_of`), exactly as
//! `python_frames()` does, and writes `  File "…", line N in name` lines with `write(2)` from
//! fixed stack buffers: no heap allocation, no lock, no Python, so it may run in a signal
//! handler and in the watchdog thread. Strings are written as CPython's `_Py_DumpASCII` does
//! (printable ASCII as is, other code points as `\xNN`, `\uNNNN`, `\UNNNNNNNN`, cut at 500
//! characters with `...`); at most 100 frames are written. x2 runs one mutator per
//! interpreter, so "all threads" is the current thread; its header names the OS thread
//! (`pthread_getname_np`) as CPython 3.15 does, and a `max_threads` below 1 (0 means 100)
//! writes only `...`.
//!
//! **Fatal signals** (`enable`): `SIGSEGV`, `SIGFPE`, `SIGABRT`, `SIGBUS`, `SIGILL` get a
//! handler (on an alternate stack, so a stack overflow can be reported) that writes `Fatal
//! Python error: <name>`, the traceback and, with `c_stack`, the C stack (`backtrace` +
//! `dladdr`), then restores the default disposition and raises the signal again.
//!
//! **User signals** (`register`) dump the traceback and optionally chain to the previous
//! handler. **`dump_traceback_later`** runs a watchdog thread that sleeps on a condition
//! variable; on timeout it writes the header and the traceback (reading the interpreter's
//! frames while it runs, as CPython's watchdog does), then `_exit(1)` if asked.
//!
//! The process-wide handler state lives in atomics read by the handlers; the file objects the
//! descriptors belong to are kept alive in the interpreter's rooted state.

use core::cell::UnsafeCell;
use core::ffi::{CStr, c_char, c_int, c_void};
use core::{mem, ptr};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use abi::{FUNC_SLOT, Thread, Value};
use objects::set::{self, FrozenSet};
use objects::string::{self, Str};
use objects::{
    Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call, dict,
    instance, int, intern, number, typeops,
};
use vm::function::Function;
use vm::module as pymodule;
use vm::threads::Threads;
use vm::{StateKey, TypeKey, VmThread, frame};

use super::clinic::{self, Signature};

/// Registry identity of the private, rooted state type.
pub static FAULTHANDLER_STATE_TYPE: TypeKey = TypeKey::new("faulthandler._State");
/// The file objects whose descriptors the handlers write to, kept alive while in use.
pub static FAULTHANDLER_STATE: StateKey = StateKey::new("faulthandler");

/// State fields: the fatal-error file, the watchdog file, and `{signum: file}` for `register`.
const FATAL_FILE: usize = 0;
const LATER_FILE: usize = 1;
const USER_FILES: usize = 2;
const STATE_FIELDS: u16 = 3;

/// CPython's `MAX_STRING_LENGTH`, `MAX_FRAME_DEPTH` and `BACKTRACE_SIZE`.
const MAX_STRING_LENGTH: usize = 500;
const MAX_FRAME_DEPTH: usize = 100;
const BACKTRACE_SIZE: usize = 32;
/// CPython's `DEFAULT_MAX_NTHREADS`, also what a `max_threads` of 0 means.
const DEFAULT_MAX_THREADS: i64 = 100;

#[cfg(target_os = "macos")]
const NSIG: usize = 32;
#[cfg(target_os = "linux")]
const NSIG: usize = 65;

/// The fatal signals and the names CPython prints for them.
const FATAL_SIGNALS: [(c_int, &str); 5] = [
    (libc::SIGBUS, "Bus error"),
    (libc::SIGILL, "Illegal instruction"),
    (libc::SIGFPE, "Floating-point exception"),
    (libc::SIGABRT, "Aborted"),
    (libc::SIGSEGV, "Segmentation fault"),
];

/// The interpreter thread whose frames the handlers walk (null: none).
static OWNER: AtomicPtr<Thread> = AtomicPtr::new(ptr::null_mut());
/// That thread's `pthread_self()`, printed as its identifier.
static OWNER_ID: AtomicU64 = AtomicU64::new(0);
/// The owner interpreter's thread registry, walked for `all_threads` dumps (null: none).
static OWNER_THREADS: AtomicPtr<Threads> = AtomicPtr::new(ptr::null_mut());
/// The owner interpreter, whose `sys.modules` the fatal handler lists (null: none).
static OWNER_VM: AtomicPtr<VmThread> = AtomicPtr::new(ptr::null_mut());

static FATAL_ENABLED: AtomicBool = AtomicBool::new(false);
static FATAL_FD: AtomicI32 = AtomicI32::new(2);
static FATAL_ALL_THREADS: AtomicBool = AtomicBool::new(true);
static FATAL_C_STACK: AtomicBool = AtomicBool::new(true);
static FATAL_MAX_THREADS: AtomicI64 = AtomicI64::new(DEFAULT_MAX_THREADS);
/// The dispositions the fatal handler replaced, restored by `disable()`.
static FATAL_PREVIOUS: Mutex<Option<[libc::sigaction; FATAL_SIGNALS.len()]>> = Mutex::new(None);

/// One `register()`ed signal: written only while its handler is not installed (`enabled`
/// false) or by the handler itself; read by the handler.
struct UserSignal {
    enabled: AtomicBool,
    fd: AtomicI32,
    all_threads: AtomicBool,
    max_threads: AtomicI64,
    chain: AtomicBool,
    previous: UnsafeCell<mem::MaybeUninit<libc::sigaction>>,
    ours: UnsafeCell<mem::MaybeUninit<libc::sigaction>>,
}

// SAFETY: the cells are written by `register` before `enabled` is published (release) and
// read by the handler after observing it (acquire); `unregister` clears `enabled` before the
// cells can be written again.
unsafe impl Sync for UserSignal {}

static USER_SIGNALS: [UserSignal; NSIG] = [const {
    UserSignal {
        enabled: AtomicBool::new(false),
        fd: AtomicI32::new(2),
        all_threads: AtomicBool::new(true),
        max_threads: AtomicI64::new(DEFAULT_MAX_THREADS),
        chain: AtomicBool::new(false),
        previous: UnsafeCell::new(mem::MaybeUninit::uninit()),
        ours: UnsafeCell::new(mem::MaybeUninit::uninit()),
    }
}; NSIG];

/// The running `dump_traceback_later` watchdog.
static WATCHDOG: Mutex<Option<(Arc<Cancel>, JoinHandle<()>)>> = Mutex::new(None);

/// The watchdog's cancellation flag and wake-up.
struct Cancel {
    cancelled: Mutex<bool>,
    wake: Condvar,
}

/// The interpreter thread a watchdog walks, and its `pthread_self()`.
struct OwnerThread(*const Thread, u64);

// SAFETY: the pointer is only read (racily, as CPython's watchdog reads the frames of the
// thread it watches); teardown cancels and joins the watchdog before the thread is freed.
unsafe impl Send for OwnerThread {}

// ---------------------------------------------------------------------------------------
// Writing without allocation.

/// The calling thread's `errno` slot.
#[cfg(target_os = "macos")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__error` has no preconditions.
    unsafe { libc::__error() }
}

/// The calling thread's `errno` slot.
#[cfg(target_os = "linux")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__errno_location` has no preconditions.
    unsafe { libc::__errno_location() }
}

/// Writes all of `bytes` to `fd`, retrying interrupted writes; other errors drop the rest.
fn put(fd: c_int, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: the span is readable; `write` is async-signal-safe.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else if written == 0
            // SAFETY: errno of this thread.
            || unsafe { *errno_location() } != libc::EINTR
        {
            return;
        }
    }
}

fn put_decimal(fd: c_int, mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut start = buffer.len();
    loop {
        start -= 1;
        buffer[start] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    put(fd, &buffer[start..]);
}

/// Lowercase hexadecimal, zero-padded to `width` digits (0: as few as needed).
fn put_hex(fd: c_int, mut value: u64, width: usize) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buffer = [0u8; 16];
    let mut start = buffer.len();
    loop {
        start -= 1;
        buffer[start] = DIGITS[(value & 15) as usize];
        value >>= 4;
        if value == 0 && buffer.len() - start >= width {
            break;
        }
    }
    put(fd, &buffer[start..]);
}

fn put_c_string(fd: c_int, text: *const c_char) {
    if text.is_null() {
        put(fd, b"<unknown>");
        return;
    }
    // SAFETY: `dladdr` returns NUL-terminated names or null.
    put(fd, unsafe { CStr::from_ptr(text) }.to_bytes());
}

/// CPython's `_Py_DumpASCII`: a `str` with non-printable and non-ASCII code points escaped,
/// cut at [`MAX_STRING_LENGTH`] characters; `???` for anything else.
fn put_text(fd: c_int, value: Value) {
    let Some(text) = Gc::<Str>::downcast(value) else {
        put(fd, b"???");
        return;
    };
    let mut buffer = [0u8; 64];
    let mut used = 0;
    for code in string::code_points(text).take(MAX_STRING_LENGTH) {
        if used + 10 > buffer.len() {
            put(fd, &buffer[..used]);
            used = 0;
        }
        if (0x20..0x7f).contains(&code) {
            buffer[used] = code as u8;
            used += 1;
            continue;
        }
        let (prefix, digits): (&[u8], u32) = match code {
            0..=0xff => (b"\\x", 2),
            0x100..=0xffff => (b"\\u", 4),
            _ => (b"\\U", 8),
        };
        buffer[used..used + 2].copy_from_slice(prefix);
        used += 2;
        for shift in (0..digits).rev() {
            buffer[used] = b"0123456789abcdef"[((code >> (shift * 4)) & 15) as usize];
            used += 1;
        }
    }
    put(fd, &buffer[..used]);
    if string::len(text) > MAX_STRING_LENGTH {
        put(fd, b"...");
    }
}

// ---------------------------------------------------------------------------------------
// The dump.

/// Writes the frames of the interpreter thread `th`, innermost first.
///
/// # Safety
/// `th` is a live interpreter thread whose published `base` heads a chain of complete frame
/// headers (it may be running concurrently: then the walk is a racy snapshot, as CPython's).
unsafe fn dump_frames(fd: c_int, th: *const Thread) {
    // SAFETY: caller contract; volatile reads of the two published words.
    let (mut base, mut pc) = unsafe {
        (
            ptr::read_volatile(&raw const (*th).base),
            ptr::read_volatile(&raw const (*th).pc),
        )
    };
    if pc.is_null() {
        put(fd, b"  <no Python frame>\n");
        return;
    }
    for _ in 0..MAX_FRAME_DEPTH {
        // SAFETY: `base` is the published frame or a caller reached through its header.
        let function = unsafe { frame::header(base, FUNC_SLOT) };
        let Some(function) = Gc::<Function>::exact(function) else {
            return;
        };
        let code = function.code();
        put(fd, b"  File \"");
        put_text(fd, code.filename());
        put(fd, b"\", line ");
        // SAFETY: a frame's executing PC points into its function's code.
        let line = code.location(unsafe { code.pc_of(pc) }).line;
        if line == 0 {
            put(fd, b"???");
        } else {
            put_decimal(fd, u64::from(line));
        }
        put(fd, b" in ");
        put_text(fd, code.name());
        put(fd, b"\n");
        // SAFETY: as above.
        match unsafe { frame::caller_of(base) } {
            Some((caller, caller_pc)) => (base, pc) = (caller, caller_pc),
            None => return,
        }
    }
}

/// CPython's `faulthandler_dump_traceback`: with `all_threads`, every thread of the owner
/// interpreter (newest first), each under a header naming it `Current thread` when its
/// `pthread_self()` is `current`; otherwise `Stack` and the frames of the `current` thread
/// (the owner's running thread when `current` runs no Python). `owner` holds the frames of
/// the thread running Python, `owner_id` its `pthread_self()`.
///
/// # Safety
/// As [`dump_frames`] for `owner`; the registry published in `OWNER_THREADS`, if any, belongs
/// to the same interpreter (read racily, as CPython reads its thread list).
unsafe fn dump_traceback(
    fd: c_int,
    owner: *const Thread,
    owner_id: u64,
    all_threads: bool,
    current: Option<u64>,
    max_threads: i64,
) {
    let threads = OWNER_THREADS.load(Ordering::Acquire);
    if !all_threads {
        put(fd, b"Stack (most recent call first):\n");
        // SAFETY: caller contract.
        let th = current.map_or(owner, |id| unsafe { thread_of(threads, owner, id) });
        // SAFETY: caller contract.
        unsafe { dump_frames(fd, th) };
        return;
    }
    // `PyUnstable_DumpTracebackThreads`: the cap applies before the first thread.
    let max_threads = if max_threads == 0 {
        DEFAULT_MAX_THREADS
    } else {
        max_threads
    };
    let mut dumped = 0;
    let mut dump_one = |th: *const Thread, id: u64| {
        if dumped != 0 {
            put(fd, b"\n");
        }
        if dumped >= max_threads {
            put(fd, b"...\n");
            return false;
        }
        put(
            fd,
            if current == Some(id) {
                b"Current thread 0x"
            } else {
                b"Thread 0x"
            },
        );
        put_hex(fd, id, 16);
        put_thread_name(fd, id);
        put(fd, b" (most recent call first):\n");
        // SAFETY: caller contract.
        unsafe { dump_frames(fd, th) };
        dumped += 1;
        true
    };
    if threads.is_null() {
        dump_one(owner, owner_id);
        return;
    }
    // SAFETY: caller contract: the registry and its states are live (racy snapshot).
    unsafe {
        let active = (*threads).active();
        let mut state = (*threads).head();
        while !state.is_null() {
            let id = (*state).ident();
            if id != 0 {
                let th = if state == active {
                    owner
                } else {
                    (*state).parked_thread()
                };
                if !dump_one(th, id) {
                    return;
                }
            }
            state = (*state).next();
        }
    }
}

/// The frames of the thread whose `pthread_self()` is `id`: `owner` for the thread running
/// Python, a parked thread's saved fields, `owner` when `id` runs no Python.
///
/// # Safety
/// `threads` is null or the owner interpreter's live registry.
unsafe fn thread_of(threads: *const Threads, owner: *const Thread, id: u64) -> *const Thread {
    if threads.is_null() {
        return owner;
    }
    // SAFETY: caller contract.
    unsafe {
        let active = (*threads).active();
        let mut state = (*threads).head();
        while !state.is_null() {
            if (*state).ident() == id {
                return if state == active {
                    owner
                } else {
                    (*state).parked_thread()
                };
            }
            state = (*state).next();
        }
    }
    owner
}

/// CPython's `write_thread_name`: ` [name]` when the OS thread has a name.
fn put_thread_name(fd: c_int, thread_id: u64) {
    let mut name = [0 as c_char; 100];
    // SAFETY: `thread_id` is a `pthread_t` of a live thread (the caller's or the watched
    // interpreter thread) and the buffer holds `name.len()` bytes.
    let status = unsafe {
        libc::pthread_getname_np(thread_id as libc::pthread_t, name.as_mut_ptr(), name.len())
    };
    if status != 0 {
        return;
    }
    // SAFETY: on success the buffer holds a NUL-terminated name.
    let text = unsafe { CStr::from_ptr(name.as_ptr()) }.to_bytes();
    if !text.is_empty() {
        put(fd, b" [");
        put(fd, text);
        put(fd, b"]");
    }
}

unsafe extern "C" {
    fn backtrace(buffer: *mut *mut c_void, size: c_int) -> c_int;
}

/// CPython's `_Py_DumpStack`: the calling thread's C frames, from `backtrace` and `dladdr`.
fn dump_c_stack(fd: c_int) {
    put(
        fd,
        b"Current thread's C stack trace (most recent call first):\n",
    );
    let mut frames = [ptr::null_mut::<c_void>(); BACKTRACE_SIZE];
    // SAFETY: the buffer holds `BACKTRACE_SIZE` entries.
    let count = unsafe { backtrace(frames.as_mut_ptr(), BACKTRACE_SIZE as c_int) };
    let Ok(count) = usize::try_from(count) else {
        return;
    };
    if count == 0 {
        put(fd, b"  <system returned no stack trace>\n");
        return;
    }
    for &address in &frames[..count] {
        // SAFETY: plain C storage, filled by `dladdr`.
        let mut info: libc::Dl_info = unsafe { mem::zeroed() };
        // SAFETY: `info` is writable; any address may be asked about.
        let found = unsafe { libc::dladdr(address, &raw mut info) } != 0;
        put(fd, b"  Binary file \"");
        put_c_string(fd, if found { info.dli_fname } else { ptr::null() });
        put(fd, b"\"");
        if found && !info.dli_sname.is_null() {
            put(fd, b", at ");
            put_c_string(fd, info.dli_sname);
            put(fd, b"+0x");
            put_hex(fd, (address.addr() - info.dli_saddr.addr()) as u64, 0);
        }
        put(fd, b" [0x");
        put_hex(fd, address.addr() as u64, 0);
        put(fd, b"]\n");
    }
    if count == BACKTRACE_SIZE {
        put(fd, b"  <truncated rest of calls>\n");
    }
}

/// Whether `value` is a `str` equal to `expected`.
fn text_is(value: Value, expected: &str) -> bool {
    Gc::<Str>::downcast(value)
        .is_some_and(|text| string::code_points(text).eq(expected.chars().map(u32::from)))
}

/// CPython's `_PyModule_IsExtension` for x2: a module with a spec whose loader is
/// `BuiltinImporter` (the native modules) or an `ExtensionFileLoader` (C API extensions).
/// `__main__` run from `-c` also has `BuiltinImporter` as its loader, but no spec.
fn is_extension(rt: &Rt, value: Value) -> bool {
    let Some(module) = Gc::<pymodule::Module>::downcast(value) else {
        return false;
    };
    let namespace = pymodule::namespace(module);
    let get =
        |name| Gc::<Str>::downcast(rt.name(name)).and_then(|key| dict::get_str(namespace, key));
    if get(Name::Spec).is_none_or(|spec| spec.is_none()) {
        return false;
    }
    let Some(loader) = get(Name::Loader) else {
        return false;
    };
    Gc::<Type>::downcast(loader).is_some_and(|class| type_name_is(class, "BuiltinImporter"))
        || type_name_is(rt.type_of(loader), "ExtensionFileLoader")
}

/// Whether the `__name__` of `class` is `expected`: native types keep their dotted
/// `module.name` in `Type::name`, so only the part after the last dot counts.
fn type_name_is(class: Gc<Type>, expected: &str) -> bool {
    let Some(text) = Gc::<Str>::downcast(class.name.get()) else {
        return false;
    };
    let mut points = string::code_points(text).rev();
    expected
        .chars()
        .rev()
        .all(|wanted| points.next() == Some(u32::from(wanted)))
        && matches!(points.next(), None | Some(0x2e))
}

/// `sys.stdlib_module_names` when it is a frozenset, found by walking the `sys` namespace
/// (nothing is allocated).
fn stdlib_module_names(sys: Value) -> Option<Value> {
    let namespace = pymodule::namespace(Gc::<pymodule::Module>::downcast(sys)?);
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
        if text_is(key, "stdlib_module_names") {
            return Gc::<FrozenSet>::downcast(value).map(|_| value);
        }
    }
    None
}

/// Whether the module name `key` is in the frozenset `names` or names a submodule of one of
/// its packages (`math.integer` for `math`).
fn is_stdlib_name(names: Value, key: Gc<Str>) -> bool {
    let mut cursor = 0;
    while let Some((item, _)) = set::next_entry(names, &mut cursor) {
        let Some(item) = Gc::<Str>::downcast(item) else {
            continue;
        };
        let mut rest = string::code_points(key);
        if string::code_points(item).all(|point| rest.next() == Some(point))
            && matches!(rest.next(), None | Some(0x2e))
        {
            return true;
        }
    }
    false
}

/// CPython's `_Py_DumpExtensionModules`: `Extension modules: a, b (total: 2)` for the
/// extension modules in `sys.modules` (in its order) that are not in
/// `sys.stdlib_module_names`; nothing when there are none.
///
/// # Safety
/// `vm` is the live owner interpreter (read racily, as CPython reads `sys.modules` from its
/// fatal handler).
unsafe fn dump_extension_modules(fd: c_int, vm: *const VmThread) {
    // SAFETY: caller contract.
    let vm = unsafe { &*vm };
    let Some(modules) = Gc::<dict::Dict>::downcast(vm.modules()) else {
        return;
    };
    let stdlib = stdlib_module_names(vm.sys_module());
    let mut count = 0;
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(modules, &mut cursor) {
        let Some(name) = Gc::<Str>::downcast(key) else {
            continue;
        };
        if !is_extension(&vm.rt, value) || stdlib.is_some_and(|names| is_stdlib_name(names, name)) {
            continue;
        }
        put(
            fd,
            if count == 0 {
                &b"\nExtension modules: "[..]
            } else {
                b", "
            },
        );
        put_text(fd, key);
        count += 1;
    }
    if count != 0 {
        put(fd, b" (total: ");
        put_decimal(fd, count);
        put(fd, b")\n");
    }
}

// ---------------------------------------------------------------------------------------
// Signal handlers.

/// The fatal-signal handler (async-signal-safe: atomics, `write`, `sigaction`, `raise`).
extern "C" fn fatal_handler(signum: c_int) {
    // SAFETY: errno of this thread.
    let saved_errno = unsafe { *errno_location() };
    let Some(&(_, name)) = FATAL_SIGNALS.iter().find(|&&(number, _)| number == signum) else {
        return;
    };
    // The default disposition first: the re-raise below, and a fault inside the dump, end
    // the process.
    // SAFETY: plain C storage; `sigaction` is async-signal-safe.
    unsafe {
        let mut default: libc::sigaction = mem::zeroed();
        default.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(signum, &raw const default, ptr::null_mut());
    }
    if FATAL_ENABLED.load(Ordering::Acquire) {
        let fd = FATAL_FD.load(Ordering::Relaxed);
        put(fd, b"Fatal Python error: ");
        put(fd, name.as_bytes());
        put(fd, b"\n\n");
        let owner = OWNER.load(Ordering::Acquire);
        if !owner.is_null() {
            // SAFETY: the owner is live while registered (teardown clears it first).
            unsafe {
                dump_traceback(
                    fd,
                    owner,
                    OWNER_ID.load(Ordering::Relaxed),
                    FATAL_ALL_THREADS.load(Ordering::Relaxed),
                    Some(libc::pthread_self() as u64),
                    FATAL_MAX_THREADS.load(Ordering::Relaxed),
                );
            }
        }
        if FATAL_C_STACK.load(Ordering::Relaxed) {
            put(fd, b"\n");
            dump_c_stack(fd);
        }
        let vm = OWNER_VM.load(Ordering::Acquire);
        if !vm.is_null() {
            // SAFETY: the owner is live while registered (teardown clears it first).
            unsafe { dump_extension_modules(fd, vm) };
        }
    }
    // SAFETY: restores this thread's errno; `raise` is async-signal-safe.
    unsafe {
        *errno_location() = saved_errno;
        libc::raise(signum);
    }
}

/// The handler of `register()`ed signals.
extern "C" fn user_handler(signum: c_int) {
    let Some(user) = usize::try_from(signum)
        .ok()
        .and_then(|n| USER_SIGNALS.get(n))
    else {
        return;
    };
    if !user.enabled.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: errno of this thread.
    let saved_errno = unsafe { *errno_location() };
    let owner = OWNER.load(Ordering::Acquire);
    if !owner.is_null() {
        let fd = user.fd.load(Ordering::Relaxed);
        // SAFETY: the owner is live while registered (teardown clears it first).
        unsafe {
            dump_traceback(
                fd,
                owner,
                OWNER_ID.load(Ordering::Relaxed),
                user.all_threads.load(Ordering::Relaxed),
                Some(libc::pthread_self() as u64),
                user.max_threads.load(Ordering::Relaxed),
            );
        }
    }
    if user.chain.load(Ordering::Relaxed) {
        // SAFETY: both actions were written before `enabled` was published; `sigaction` and
        // `raise` are async-signal-safe. The previous handler runs now (`SA_NODEFER`).
        unsafe {
            libc::sigaction(signum, (*user.previous.get()).as_ptr(), ptr::null_mut());
            *errno_location() = saved_errno;
            libc::raise(signum);
            libc::sigaction(signum, (*user.ours.get()).as_ptr(), ptr::null_mut());
        }
    }
    // SAFETY: errno of this thread.
    unsafe { *errno_location() = saved_errno };
}

/// An alternate signal stack for this thread, unless a large enough one is installed, so a
/// stack overflow can still be reported. Returns whether one is in place.
fn alternate_stack() -> bool {
    const SIZE: usize = 256 * 1024;
    // SAFETY: plain C storage, filled by the query.
    let mut current: libc::stack_t = unsafe { mem::zeroed() };
    // SAFETY: a null new stack queries the current one.
    if unsafe { libc::sigaltstack(ptr::null(), &raw mut current) } != 0 {
        return false;
    }
    if current.ss_flags & libc::SS_DISABLE == 0 && current.ss_size >= SIZE {
        return true;
    }
    // SAFETY: an anonymous private mapping; it is kept for the life of the thread.
    let memory = unsafe {
        libc::mmap(
            ptr::null_mut(),
            SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if memory == libc::MAP_FAILED {
        return current.ss_flags & libc::SS_DISABLE == 0;
    }
    let stack = libc::stack_t {
        ss_sp: memory,
        ss_flags: 0,
        ss_size: SIZE,
    };
    // SAFETY: `stack` describes the mapping above.
    unsafe { libc::sigaltstack(&raw const stack, ptr::null_mut()) == 0 }
}

/// A `sigaction` running `handler` with `flags` and an empty mask.
fn handler_action(handler: extern "C" fn(c_int), flags: c_int) -> libc::sigaction {
    // SAFETY: plain C storage; the mask is initialised below.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = handler as usize as libc::sighandler_t;
    action.sa_flags = flags;
    // SAFETY: the mask is writable.
    unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
    action
}

fn os_error(rt: &mut Rt) -> objects::Raised {
    // SAFETY: errno of this thread.
    let number = unsafe { *errno_location() };
    crate::stdlib::posix::fd::raise_errno(rt, number, Value::NONE)
}

// ---------------------------------------------------------------------------------------
// Interpreter state.

const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native module entry points receive their VmThread's runtime.
    unsafe { VmThread::from_rt(rt) }
}

fn state(rt: &mut Rt) -> Value {
    let state = vm(rt).state(&FAULTHANDLER_STATE);
    assert!(!state.is_unbound(), "faulthandler initialized");
    state
}

fn store(rt: &mut Rt, index: usize, value: Value) {
    let state = state(rt);
    rt.fields(state)
        .expect("faulthandler state")
        .set(rt, index, value);
}

fn field(rt: &mut Rt, index: usize) -> Value {
    let state = state(rt);
    rt.fields(state).expect("faulthandler state").get(index)
}

/// Makes the calling interpreter the one the handlers walk.
fn claim(rt: &mut Rt) {
    OWNER.store(&raw mut rt.th, Ordering::Release);
    // SAFETY: `pthread_self` has no preconditions.
    OWNER_ID.store(unsafe { libc::pthread_self() } as u64, Ordering::Relaxed);
    claim_threads(rt);
    OWNER_VM.store(ptr::from_mut(vm(rt)), Ordering::Release);
}

/// Publishes the calling interpreter's thread registry for `all_threads` dumps.
fn claim_threads(rt: &mut Rt) {
    let threads = ptr::from_ref(vm(rt).threads()).cast_mut();
    OWNER_THREADS.store(threads, Ordering::Release);
}

/// CPython's `faulthandler_get_fileno`: the descriptor of `file` (`sys.stderr` when absent or
/// `None`, an `int` used as is) and the object to keep alive (`None` for an `int`); a file
/// object is flushed first, ignoring errors.
fn file_descriptor(rt: &mut Rt, file: Value) -> PyResult<(c_int, Value)> {
    let file = if file.is_missing() || file.is_none() {
        let stderr = crate::sys::get(rt, "stderr")?.unwrap_or(Value::NONE);
        if stderr.is_none() {
            return Err(rt.raise(Exc::RuntimeError, "sys.stderr is None"));
        }
        stderr
    } else {
        file
    };
    if file.is_int_or_bool() || rt.has_type_flags(file, TypeFlags::INT_SUBCLASS) {
        if file.is_bool() {
            rt.warn(Exc::RuntimeWarning, "bool is used as a file descriptor", 1)?;
        }
        let fd = clinic::c_int(rt, file, -1)?;
        if fd < 0 {
            return Err(rt.raise(Exc::ValueError, "file is not a valid file descriptor"));
        }
        return Ok((fd, Value::NONE));
    }
    let name = intern::intern_static(rt, "fileno")?;
    let method = attribute::getattr(rt, file, name)?;
    let result = call::call(rt, method, &[], Value::NONE)?;
    let fd = if result.is_int_or_bool() || rt.has_type_flags(result, TypeFlags::INT_SUBCLASS) {
        number::index(rt, result)
            .ok()
            .and_then(int::to_i64)
            .and_then(|fd| c_int::try_from(fd).ok())
            .filter(|&fd| fd >= 0)
    } else {
        None
    };
    rt.clear_exception();
    let Some(fd) = fd else {
        return Err(rt.raise(
            Exc::RuntimeError,
            "file.fileno() is not a valid file descriptor",
        ));
    };
    let name = intern::intern_static(rt, "flush")?;
    let flushed = attribute::getattr(rt, file, name)
        .and_then(|method| call::call(rt, method, &[], Value::NONE));
    if flushed.is_err() {
        rt.clear_exception();
    }
    Ok((fd, file))
}

// ---------------------------------------------------------------------------------------
// Module functions.

static DUMP_TRACEBACK: Signature = Signature {
    name: "dump_traceback",
    qualified: "faulthandler.dump_traceback",
    params: &["file", "all_threads", "max_threads"],
    positional_only: 0,
    positional: 2,
    required: 0,
};

/// The keyword-only `max_threads` (`Py_ssize_t`, 100 by default).
fn max_threads(rt: &mut Rt, value: Value) -> PyResult<i64> {
    Ok(clinic::ssize(rt, value, DEFAULT_MAX_THREADS as isize)? as i64)
}

fn py_dump_traceback(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [file, all_threads, limit] = clinic::bind(rt, &DUMP_TRACEBACK, args, names)?;
    let all_threads = clinic::flag(rt, all_threads, true)?;
    let limit = max_threads(rt, limit)?;
    let (fd, _file) = file_descriptor(rt, file)?;
    // SAFETY: `pthread_self` has no preconditions.
    let id = unsafe { libc::pthread_self() } as u64;
    // SAFETY: the calling interpreter's own frames, published by the native call.
    claim_threads(rt);
    // SAFETY: the calling interpreter's own frames, published by the native call, and its
    // registry (the GIL is held, so no state changes meanwhile).
    unsafe { dump_traceback(fd, &raw const rt.th, id, all_threads, Some(id), limit) };
    Ok(Value::NONE)
}

static DUMP_C_STACK: Signature = Signature {
    name: "dump_c_stack",
    qualified: "faulthandler.dump_c_stack",
    params: &["file"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

fn py_dump_c_stack(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [file] = clinic::bind(rt, &DUMP_C_STACK, args, names)?;
    let (fd, _file) = file_descriptor(rt, file)?;
    dump_c_stack(fd);
    Ok(Value::NONE)
}

static ENABLE: Signature = Signature {
    name: "enable",
    qualified: "faulthandler.enable",
    params: &["file", "all_threads", "c_stack", "max_threads"],
    positional_only: 0,
    positional: 3,
    required: 0,
};

fn enable(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [file, all_threads, c_stack, limit] = clinic::bind(rt, &ENABLE, args, names)?;
    let all_threads = clinic::flag(rt, all_threads, true)?;
    let c_stack = clinic::flag(rt, c_stack, true)?;
    let limit = max_threads(rt, limit)?;
    let (fd, file) = file_descriptor(rt, file)?;
    store(rt, FATAL_FILE, file);
    claim(rt);
    FATAL_FD.store(fd, Ordering::Relaxed);
    FATAL_ALL_THREADS.store(all_threads, Ordering::Relaxed);
    FATAL_C_STACK.store(c_stack, Ordering::Relaxed);
    FATAL_MAX_THREADS.store(limit, Ordering::Relaxed);
    let mut previous = FATAL_PREVIOUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if previous.is_some() {
        return Ok(Value::NONE);
    }
    let on_stack = if alternate_stack() {
        libc::SA_ONSTACK
    } else {
        0
    };
    let action = handler_action(fatal_handler, libc::SA_NODEFER | on_stack);
    // SAFETY: plain C storage, filled by `sigaction`.
    let mut saved: [libc::sigaction; FATAL_SIGNALS.len()] = unsafe { mem::zeroed() };
    FATAL_ENABLED.store(true, Ordering::Release);
    for (index, &(signum, _)) in FATAL_SIGNALS.iter().enumerate() {
        // SAFETY: `action` is initialised; `saved[index]` is writable.
        if unsafe { libc::sigaction(signum, &raw const action, &raw mut saved[index]) } != 0 {
            let error = os_error(rt);
            for (restored, &(signum, _)) in FATAL_SIGNALS.iter().enumerate().take(index) {
                // SAFETY: restores what the loop replaced.
                unsafe { libc::sigaction(signum, &raw const saved[restored], ptr::null_mut()) };
            }
            FATAL_ENABLED.store(false, Ordering::Release);
            return Err(error);
        }
    }
    *previous = Some(saved);
    Ok(Value::NONE)
}

/// Restores the dispositions `enable()` replaced; whether it was enabled.
fn disable_fatal() -> bool {
    let mut previous = FATAL_PREVIOUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(saved) = previous.take() else {
        return false;
    };
    FATAL_ENABLED.store(false, Ordering::Release);
    for (index, &(signum, _)) in FATAL_SIGNALS.iter().enumerate() {
        // SAFETY: restores the disposition saved by `enable`.
        unsafe { libc::sigaction(signum, &raw const saved[index], ptr::null_mut()) };
    }
    true
}

fn disable(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let was = disable_fatal();
    store(rt, FATAL_FILE, Value::NONE);
    Ok(Value::from_bool(was))
}

fn is_enabled(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    Ok(Value::from_bool(FATAL_ENABLED.load(Ordering::Acquire)))
}

/// CPython's `_PyTime_FromSecondsObject` with `_PyTime_ROUND_TIMEOUT`, in nanoseconds
/// (3.15: an `__index__` value converts as an int, anything else through `float()`).
fn timeout_nanos(rt: &mut Rt, value: Value) -> PyResult<i64> {
    super::time::object_to_ns(rt, value, 1_000_000_000, super::time::Round::Timeout)
}

/// CPython's `format_timeout`: `Timeout (H:MM:SS[.ffffff])!\n`.
fn timeout_header(micros: u64) -> Vec<u8> {
    let (seconds, micros) = (micros / 1_000_000, micros % 1_000_000);
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let text = if micros == 0 {
        format!("Timeout ({hours}:{minutes:02}:{seconds:02})!\n")
    } else {
        format!("Timeout ({hours}:{minutes:02}:{seconds:02}.{micros:06})!\n")
    };
    text.into_bytes()
}

/// Stops the watchdog, if any, and waits for its thread.
fn cancel_watchdog() {
    let running = WATCHDOG
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some((cancel, handle)) = running {
        *cancel
            .cancelled
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        cancel.wake.notify_all();
        let _ = handle.join();
    }
}

/// What a `dump_traceback_later` watchdog does when its timeout expires.
struct Watch {
    timeout: Duration,
    repeat: bool,
    exit: bool,
    fd: c_int,
    header: Vec<u8>,
    owner: OwnerThread,
    max_threads: i64,
}

/// The watchdog thread: no allocation, no Python, no interpreter lock.
fn watchdog(cancel: &Cancel, watch: &Watch) {
    let mut cancelled = cancel
        .cancelled
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    loop {
        let (guard, _) = cancel
            .wake
            .wait_timeout_while(cancelled, watch.timeout, |cancelled| !*cancelled)
            .unwrap_or_else(PoisonError::into_inner);
        cancelled = guard;
        if *cancelled {
            return;
        }
        put(watch.fd, &watch.header);
        // SAFETY: the watched thread outlives the watchdog (teardown joins it first); the
        // walk is a racy snapshot of a running thread, as CPython's.
        unsafe {
            dump_traceback(
                watch.fd,
                watch.owner.0,
                watch.owner.1,
                true,
                None,
                watch.max_threads,
            );
        }
        if watch.exit {
            // SAFETY: `_exit` ends the process without running anything else.
            unsafe { libc::_exit(1) };
        }
        if !watch.repeat {
            return;
        }
    }
}

static DUMP_LATER: Signature = Signature {
    name: "dump_traceback_later",
    qualified: "faulthandler.dump_traceback_later",
    params: &["timeout", "repeat", "file", "exit", "max_threads"],
    positional_only: 0,
    positional: 4,
    required: 1,
};

fn dump_traceback_later(
    rt: &mut Rt,
    _module: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [timeout, repeat, file, exit, limit] = clinic::bind(rt, &DUMP_LATER, args, names)?;
    // Argument Clinic converts the flags and the cap before the body converts the timeout.
    let repeat = clinic::flag(rt, repeat, false)?;
    let exit = clinic::flag(rt, exit, false)?;
    let limit = max_threads(rt, limit)?;
    let nanos = timeout_nanos(rt, timeout)?;
    if nanos <= 0 {
        return Err(rt.raise(Exc::ValueError, "timeout must be greater than 0"));
    }
    // `_PyTime_AsMicroseconds` with `_PyTime_ROUND_TIMEOUT` (towards +infinity).
    let micros = nanos.saturating_add(1000 - 1).div_euclid(1000);
    if micros > i64::MAX / 1000 {
        return Err(rt.raise(Exc::OverflowError, "timeout value is too large"));
    }
    let (fd, file) = file_descriptor(rt, file)?;
    cancel_watchdog();
    store(rt, LATER_FILE, file);
    claim(rt);
    let header = timeout_header(micros as u64);
    let cancel = Arc::new(Cancel {
        cancelled: Mutex::new(false),
        wake: Condvar::new(),
    });
    // SAFETY: `pthread_self` has no preconditions.
    let owner = OwnerThread(&raw const rt.th, unsafe { libc::pthread_self() } as u64);
    let watch = Watch {
        timeout: Duration::from_micros(micros as u64),
        repeat,
        exit,
        fd,
        header,
        owner,
        max_threads: limit,
    };
    let shared = Arc::clone(&cancel);
    let spawned = thread::Builder::new()
        .name("faulthandler watchdog".to_owned())
        .spawn(move || watchdog(&shared, &watch));
    if let Ok(handle) = spawned {
        *WATCHDOG.lock().unwrap_or_else(PoisonError::into_inner) = Some((cancel, handle));
        Ok(Value::NONE)
    } else {
        store(rt, LATER_FILE, Value::NONE);
        Err(rt.raise(Exc::RuntimeError, "unable to start watchdog thread"))
    }
}

fn cancel_dump_traceback_later(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    cancel_watchdog();
    store(rt, LATER_FILE, Value::NONE);
    Ok(Value::NONE)
}

/// CPython's `check_signum` for `register`/`unregister`: a fatal signal is `RuntimeError`,
/// a number outside `1..NSIG` `ValueError`.
fn check_signum(rt: &mut Rt, signum: c_int) -> PyResult<usize> {
    if FATAL_SIGNALS.iter().any(|&(fatal, _)| fatal == signum) {
        return Err(rt.raise(
            Exc::RuntimeError,
            format!("signal {signum} cannot be registered, use enable() instead"),
        ));
    }
    match usize::try_from(signum) {
        Ok(number) if (1..NSIG).contains(&number) => Ok(number),
        _ => Err(rt.raise(Exc::ValueError, "signal number out of range")),
    }
}

fn user_files(rt: &mut Rt) -> PyResult<Gc<dict::Dict>> {
    let files = field(rt, USER_FILES);
    Ok(Gc::<dict::Dict>::exact(files).expect("faulthandler signal files"))
}

static REGISTER: Signature = Signature {
    name: "register",
    qualified: "faulthandler.register",
    params: &["signum", "file", "all_threads", "chain", "max_threads"],
    positional_only: 0,
    positional: 4,
    required: 1,
};

fn register(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [signum, file, all_threads, chain, limit] = clinic::bind(rt, &REGISTER, args, names)?;
    // Argument Clinic converts every argument before the body runs.
    let signum = clinic::c_int(rt, signum, 0)?;
    let all_threads = clinic::flag(rt, all_threads, true)?;
    let chain = clinic::flag(rt, chain, false)?;
    let limit = max_threads(rt, limit)?;
    let number = check_signum(rt, signum)?;
    let (fd, file) = file_descriptor(rt, file)?;
    let user = &USER_SIGNALS[number];
    if !user.enabled.load(Ordering::Acquire) {
        let on_stack = if alternate_stack() {
            libc::SA_ONSTACK
        } else {
            0
        };
        let nodefer = if chain { libc::SA_NODEFER } else { 0 };
        let action = handler_action(user_handler, libc::SA_RESTART | nodefer | on_stack);
        // SAFETY: plain C storage, filled by `sigaction`.
        let mut previous: libc::sigaction = unsafe { mem::zeroed() };
        // SAFETY: `action` is initialised; the handler for this signal is not installed, so
        // nothing reads the cells while they are written.
        unsafe {
            (*user.ours.get()).write(action);
            if libc::sigaction(signum, &raw const action, &raw mut previous) != 0 {
                return Err(os_error(rt));
            }
            (*user.previous.get()).write(previous);
        }
    }
    user.fd.store(fd, Ordering::Relaxed);
    user.all_threads.store(all_threads, Ordering::Relaxed);
    user.max_threads.store(limit, Ordering::Relaxed);
    user.chain.store(chain, Ordering::Relaxed);
    claim(rt);
    let files = user_files(rt)?;
    let key = Value::int(number as i64).expect("signal number");
    dict::setitem(rt, files, key, file)?;
    user.enabled.store(true, Ordering::Release);
    Ok(Value::NONE)
}

/// Restores the disposition `register` replaced for `number`; whether it was registered.
fn unregister_signal(number: usize) -> bool {
    let user = &USER_SIGNALS[number];
    if !user.enabled.swap(false, Ordering::AcqRel) {
        return false;
    }
    // SAFETY: `previous` was written when the signal was registered.
    unsafe {
        libc::sigaction(
            number as c_int,
            (*user.previous.get()).as_ptr(),
            ptr::null_mut(),
        )
    };
    true
}

fn unregister(rt: &mut Rt, _module: Value, signum: Value) -> PyResult<Value> {
    let signum = clinic::c_int(rt, signum, 0)?;
    let number = check_signum(rt, signum)?;
    let was = unregister_signal(number);
    if was {
        let files = user_files(rt)?;
        let key = Value::int(number as i64).expect("signal number");
        if dict::lookup(rt, files, key)?.is_some() {
            dict::delitem(rt, files, key)?;
        }
    }
    Ok(Value::from_bool(was))
}

/// CPython's `faulthandler_suppress_crash_report`: no core file for a deliberate crash.
fn suppress_crash_report() {
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain C storage; lowering the soft core limit to 0 needs no privilege, and a
    // failure only leaves the old limit.
    unsafe {
        let mut current: libc::rlimit = mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_CORE, &raw mut current) == 0 {
            let lowered = libc::rlimit {
                rlim_cur: limit.rlim_cur,
                rlim_max: current.rlim_max,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &raw const lowered);
        }
    }
}

fn sigsegv(_rt: &mut Rt, _module: Value, _args: &[Value]) -> PyResult<Value> {
    suppress_crash_report();
    // SAFETY: raising a signal has no memory-safety preconditions. Rust's runtime handles
    // SIGSEGV for its stack-overflow guard: for a fault outside a guard page it restores the
    // default disposition and returns, so a second raise ends the process as in CPython.
    unsafe {
        libc::raise(libc::SIGSEGV);
        libc::raise(libc::SIGSEGV);
    }
    Ok(Value::NONE)
}

fn sigabrt(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    suppress_crash_report();
    // SAFETY: `abort` ends the process through SIGABRT.
    unsafe { libc::abort() }
}

fn sigfpe(_rt: &mut Rt, _module: Value) -> PyResult<Value> {
    suppress_crash_report();
    // SAFETY: raising a signal has no memory-safety preconditions.
    unsafe { libc::raise(libc::SIGFPE) };
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("enable", NativeFn::Keywords(enable)),
    MethodDef::method("disable", NativeFn::NoArgs(disable)),
    MethodDef::method("is_enabled", NativeFn::NoArgs(is_enabled)),
    MethodDef::method("dump_traceback", NativeFn::Keywords(py_dump_traceback)),
    MethodDef::method("dump_c_stack", NativeFn::Keywords(py_dump_c_stack)),
    MethodDef::method(
        "dump_traceback_later",
        NativeFn::Keywords(dump_traceback_later),
    ),
    MethodDef::method(
        "cancel_dump_traceback_later",
        NativeFn::NoArgs(cancel_dump_traceback_later),
    ),
    MethodDef::method("register", NativeFn::Keywords(register)),
    MethodDef::method("unregister", NativeFn::OneArg(unregister)),
    MethodDef::method(
        "_sigsegv",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: sigsegv,
        },
    ),
    MethodDef::method("_sigabrt", NativeFn::NoArgs(sigabrt)),
    MethodDef::method("_sigfpe", NativeFn::NoArgs(sigfpe)),
];

/// Releases everything this interpreter holds: the handlers stop walking its frames.
fn teardown(vm: &mut VmThread) {
    if OWNER.load(Ordering::Acquire) != &raw mut vm.rt.th {
        return;
    }
    cancel_watchdog();
    disable_fatal();
    for number in 1..NSIG {
        unregister_signal(number);
    }
    OWNER.store(ptr::null_mut(), Ordering::Release);
    OWNER_THREADS.store(ptr::null_mut(), Ordering::Release);
    OWNER_VM.store(ptr::null_mut(), Ordering::Release);
}

fn install_state(vm: &mut VmThread) -> PyResult<()> {
    if !vm.state(&FAULTHANDLER_STATE).is_unbound() {
        return Ok(());
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "_State",
            module: "faulthandler",
            doc: None,
            layout: instance::layout(STATE_FIELDS),
            flags: TypeFlags::default(),
            methods: &[],
        },
        &[],
    )?;
    vm.register_type(&FAULTHANDLER_STATE_TYPE, ty);
    let state = instance::new(&mut vm.rt, ty)?;
    let files = dict::new(&mut vm.rt)?;
    let fields = vm.rt.fields(state).expect("faulthandler state");
    fields.set(&vm.rt, FATAL_FILE, Value::NONE);
    fields.set(&vm.rt, LATER_FILE, Value::NONE);
    fields.set(&vm.rt, USER_FILES, files);
    vm.set_state(&FAULTHANDLER_STATE, state);
    vm.at_teardown(teardown);
    Ok(())
}

/// Creates the native `faulthandler` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    install_state(vm)?;
    let module = crate::module::new(vm, "faulthandler")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let doc = objects::string::from_str(&mut vm.rt, "faulthandler module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}
