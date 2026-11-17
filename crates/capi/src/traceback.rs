//! Tracebacks from C (`traceback.h`): `PyTraceBack_Here`, `PyTraceBack_Print` and the
//! faulthandler-style `PyUnstable_DumpTraceback(Threads)` (CPython 3.15.2
//! `Python/traceback.c`).

use core::ffi::{c_char, c_int, c_void};
use core::ptr::null;

use abi::Value;
use objects::{Exc, PyResult, call};
use vm::VmThread;

use crate::errors::{
    call_method, get_attr, restore_instance, set_field, sys_attr, text_of, traceback_of,
};
use crate::ffi::{Py_ssize_t, PyObject};
use crate::mirror;

/// What CPython 3.15.2's `PyTraceBack_Print` raises for an argument that is not a traceback.
const NOT_A_TRACEBACK: &str = "Python/traceback.c:787: bad argument to internal function";

/// Frames `PyUnstable_DumpTraceback` writes at most (CPython's `MAX_FRAME_DEPTH`).
const MAX_FRAME_DEPTH: usize = 100;

/// `PyTraceBack_Here`: adds an entry for `frame` in front of the pending exception's
/// traceback; 0, or -1 with the error chained to the pending exception.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); an exception is pending;
/// `frame` is a valid frame object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTraceBack_Here(frame: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.is_pending() {
        let _ = vm.rt.raise(
            Exc::SystemError,
            "PyTraceBack_Here called without an exception",
        );
        return -1;
    }
    let exception = vm.rt.take_exception();
    // SAFETY: a valid object (caller contract).
    let result = unsafe { mirror::value(&mut vm.rt, frame) }
        .and_then(|frame| vm::traceback::new_entry_for_frame(vm, traceback_of(exception), frame))
        .and_then(|entry| set_field(&mut vm.rt, exception, objects::Name::Traceback, entry));
    if result.is_ok() {
        restore_instance(vm, exception);
        return 0;
    }
    let failure = vm.rt.take_exception();
    if set_field(&mut vm.rt, failure, objects::Name::Context, exception).is_err() {
        vm.rt.clear_exception();
    }
    restore_instance(vm, failure);
    -1
}

/// `PyTraceBack_Print`: writes `Traceback (most recent call last):` and the entries of
/// `traceback` (source lines, no carets) to the file object `file`; 0 for success or a null
/// traceback, -1 with the error.
///
/// # Safety
/// Exported-function contract; `traceback` and `file` are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTraceBack_Print(traceback: *mut PyObject, file: *mut PyObject) -> c_int {
    if traceback.is_null() {
        return 0;
    }
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid objects (caller contract).
    let converted = unsafe {
        (
            mirror::value(&mut vm.rt, traceback),
            crate::errors::value_or_none(&mut vm.rt, file),
        )
    };
    let (Ok(traceback), Ok(file)) = converted else {
        return -1;
    };
    mirror::ret_int(print_traceback(vm, traceback, file))
}

/// The body of [`PyTraceBack_Print`].
fn print_traceback(vm: &mut VmThread, traceback: Value, file: Value) -> PyResult<()> {
    if !vm.is_registered_exact(traceback, &vm::traceback::TRACEBACK_TYPE) {
        return Err(vm.rt.raise(Exc::SystemError, NOT_A_TRACEBACK));
    }
    let text = vm::traceback::format_traceback_plain(vm, traceback);
    let text = objects::string::from_str(&mut vm.rt, &text)?;
    call_method(&mut vm.rt, file, "write", &[text]).map(drop)
}

/// Writes `text` to the file descriptor `fd`, ignoring errors (a crash-time writer).
fn write_fd(fd: c_int, text: &str) {
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        // SAFETY: `rest` is a readable buffer of its length.
        let written = unsafe { libc::write(fd, rest.as_ptr().cast::<c_void>(), rest.len()) };
        let Ok(written) = usize::try_from(written) else {
            return;
        };
        if written == 0 {
            return;
        }
        rest = rest.get(written..).unwrap_or_default();
    }
}

/// The `File "…", line N in NAME` lines of the Python stack, innermost first, as
/// faulthandler writes them (`  <no Python frame>` when there is none, `  ...` after
/// [`MAX_FRAME_DEPTH`] frames).
fn stack_lines(vm: &mut VmThread) -> String {
    let pending = vm.rt.take_exception();
    let mut out = String::new();
    let mut frame = sys_attr(vm, "_getframe")
        .and_then(|getframe| call::call(&mut vm.rt, getframe, &[], Value::NONE).ok())
        .unwrap_or(Value::NONE);
    vm.rt.clear_exception();
    if frame.is_none() {
        out.push_str("  <no Python frame>\n");
    }
    let mut depth = 0;
    while !frame.is_none() {
        if depth == MAX_FRAME_DEPTH {
            out.push_str("  ...\n");
            break;
        }
        let rt = &mut vm.rt;
        let line = get_attr(rt, frame, "f_code").and_then(|code| {
            let filename = text_of(get_attr(rt, code, "co_filename")?);
            let name = text_of(get_attr(rt, code, "co_name")?);
            let lineno = get_attr(rt, frame, "f_lineno")?;
            let lineno = if lineno.is_int() {
                lineno.as_int().to_string()
            } else {
                String::from("???")
            };
            Ok(format!("  File \"{filename}\", line {lineno} in {name}\n"))
        });
        let Ok(line) = line else {
            rt.clear_exception();
            break;
        };
        out.push_str(&line);
        frame = get_attr(rt, frame, "f_back").unwrap_or_else(|_| {
            rt.clear_exception();
            Value::NONE
        });
        depth += 1;
    }
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    out
}

/// The current thread's `pthread_t` as a number (faulthandler's thread id).
#[cfg(target_os = "macos")]
fn thread_id() -> usize {
    // SAFETY: pthread_self has no preconditions.
    unsafe { libc::pthread_self() }
}

/// The current thread's `pthread_t` as a number (faulthandler's thread id).
#[cfg(not(target_os = "macos"))]
fn thread_id() -> usize {
    // SAFETY: pthread_self has no preconditions.
    usize::try_from(unsafe { libc::pthread_self() }).unwrap_or(0)
}

/// `PyUnstable_DumpTraceback`: writes `Stack (most recent call first):` and the current
/// thread's Python frames to `fd`; returns null (no error).
///
/// # Safety
/// Exported-function contract; `tstate` is the interpreter's thread state (ignored: one
/// interpreter thread).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_DumpTraceback(fd: c_int, tstate: *mut c_void) -> *const c_char {
    let _ = tstate;
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let lines = stack_lines(vm);
    write_fd(fd, &format!("Stack (most recent call first):\n{lines}"));
    null()
}

/// `PyUnstable_DumpTracebackThreads`: writes `Current thread 0x… (most recent call first):`
/// and the Python frames of the (only) interpreter thread to `fd`; returns null (no error).
///
/// # Safety
/// Exported-function contract; the state arguments are ignored (one interpreter thread).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_DumpTracebackThreads(
    fd: c_int,
    interp: *mut c_void,
    current_tstate: *mut c_void,
    max_threads: Py_ssize_t,
) -> *const c_char {
    let _ = (interp, current_tstate, max_threads);
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let lines = stack_lines(vm);
    let thread = thread_id();
    write_fd(
        fd,
        &format!("Current thread 0x{thread:016x} (most recent call first):\n{lines}"),
    );
    null()
}
