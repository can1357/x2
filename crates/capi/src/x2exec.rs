//! x2's execution contexts for C code (ADR 0179, `capi/include/cpython/x2exec.h`).
//!
//! A `PyX2Exec` is a [`vm::exec::ExecContext`]: one Python execution that greenlet-style C
//! code suspends and resumes on the calling thread while it moves the native stack itself.
//! These functions are x2-specific (no CPython counterpart); every one but
//! [`PyX2Exec_New`] and [`PyX2Exec_SetStackCopy`] needs the GIL.

use core::ffi::{c_int, c_void};
use core::ptr::{NonNull, null_mut};

use abi::Value;
use objects::Exc;
use vm::exec::{self, ExecContext};

use crate::ffi::PyObject;
use crate::mirror;

/// `PyX2Exec`: the opaque execution-context handle C code holds.
pub type PyX2Exec = ExecContext;

/// `PyX2Exec_New`: a new idle context, which holds no execution yet and reserves no value
/// stack until it first starts one. Never NULL (an allocation failure aborts).
#[unsafe(no_mangle)]
pub extern "C" fn PyX2Exec_New() -> *mut PyX2Exec {
    Box::into_raw(ExecContext::new())
}

/// `PyX2Exec_Free`: frees `ctx` (NULL is ignored).
///
/// A suspended execution it holds is dropped without unwinding. Freeing the running context is a
/// fatal error. After the C API ended (interpreter teardown) the context is left allocated: its
/// block may be gone.
///
/// # Safety
/// `ctx` is NULL or a context from [`PyX2Exec_New`] not freed yet; the GIL is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_Free(ctx: *mut PyX2Exec) {
    let Some(ctx) = NonNull::new(ctx) else {
        return;
    };
    if !crate::is_initialized() {
        return;
    }
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: caller contract.
    if unsafe { exec::free(vm, ctx) }.is_err() {
        crate::fatal("PyX2Exec_Free: the context is running");
    }
}

/// `PyX2Exec_Switch`: suspends the running execution into `save_into`, resumes another.
///
/// It resumes the one `restore_from` holds, or starts a new one on it when it is idle
/// (`vm::exec::switch`). `save_into` is the running context, an idle context while the thread's own
/// execution runs, or NULL to end the running context's execution (its frames have all returned)
/// and free that context. 0 on success, -1 with an exception set (nothing changed).
///
/// The caller moves the native stack next (greenlet's `slp_switch`) and calls no Python API
/// in between.
///
/// # Safety
/// Both are NULL or live contexts; the GIL is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_Switch(
    save_into: *mut PyX2Exec,
    restore_from: *mut PyX2Exec,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(restore_from) = NonNull::new(restore_from) else {
        let _raised = vm
            .rt
            .raise(Exc::SystemError, "PyX2Exec_Switch: no context to resume");
        return -1;
    };
    // SAFETY: caller contract.
    match unsafe { exec::switch(vm, NonNull::new(save_into), restore_from) } {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// `PyX2Exec_SetStackCopy`: registers the heap copy of a spilled native-stack slice.
///
/// `copy` holds the `len` bytes (0: none) the caller spilled from the native stack at
/// `origin` for `ctx`'s suspended execution; it replaces the previous registration. While
/// `ctx` is suspended a collection scans the part spilled from at or above the execution's
/// innermost driver floor conservatively (`vm::exec`).
///
/// # Safety
/// `ctx` is NULL (ignored) or a live context; the copy stays allocated and readable until it
/// is replaced here or `ctx` is freed. Needs no GIL (called during a switch).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_SetStackCopy(
    ctx: *mut PyX2Exec,
    origin: *const c_void,
    copy: *const c_void,
    len: usize,
) {
    let Some(mut ctx) = NonNull::new(ctx) else {
        return;
    };
    let start = copy.addr();
    let range = if len == 0 { 0..0 } else { start..start + len };
    // SAFETY: caller contract.
    unsafe { ctx.as_mut().set_stack_copy(origin.addr(), range) };
}

/// `PyX2Exec_GetFrame`: the innermost frame object of a suspended execution.
///
/// A new reference to the frame object of the innermost Python frame of the execution `ctx`
/// holds suspended: `None` when it holds none or no frame runs in it;
/// NULL with an exception on failure.
///
/// # Safety
/// `ctx` is a live context; the GIL is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_GetFrame(ctx: *mut PyX2Exec) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(ctx) = NonNull::new(ctx) else {
        let _raised = vm
            .rt
            .raise(Exc::SystemError, "PyX2Exec_GetFrame: no context");
        return null_mut();
    };
    // SAFETY: caller contract.
    let result = unsafe { exec::frame(vm, ctx) };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyX2Exec_GetContext`: the `contextvars.Context` of an execution.
///
/// The execution is the one `ctx` holds suspended, or the running one when `ctx` is NULL. 1 with
/// `*context` a new reference, 0 with `*context` NULL when the execution has none yet, -1 with an
/// exception (`*context` NULL).
///
/// # Safety
/// `ctx` is NULL or a live context; `context` is writable; the GIL is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_GetContext(
    ctx: *mut PyX2Exec,
    context: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: caller contract.
    unsafe { context.write(null_mut()) };
    // SAFETY: caller contract.
    let Ok(value) = (unsafe { exec::context(vm, NonNull::new(ctx)) }) else {
        return -1;
    };
    if value.is_unbound() {
        return 0;
    }
    // SAFETY: exported-function contract.
    let object = unsafe { mirror::new_ref(&mut vm.rt, value) };
    if object.is_null() {
        return -1;
    }
    // SAFETY: caller contract.
    unsafe { context.write(object) };
    1
}

/// `PyX2Exec_SetContext`: sets the `contextvars.Context` of an execution.
///
/// Makes `context` (a `contextvars.Context`, or NULL for none) the context of the execution `ctx`
/// holds suspended, or of the running execution when `ctx` is NULL. 0 on success, -1 with an
/// exception (`TypeError` for another type).
///
/// # Safety
/// `ctx` is NULL or a live context; `context` is NULL or a valid object; the GIL is held.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyX2Exec_SetContext(
    ctx: *mut PyX2Exec,
    context: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let value = if context.is_null() {
        Value::UNBOUND
    } else {
        // SAFETY: caller contract.
        match unsafe { crate::context::context_value(&mut vm.rt, context) } {
            Ok(value) => value,
            Err(_) => return -1,
        }
    };
    // SAFETY: caller contract.
    match unsafe { exec::set_context(vm, NonNull::new(ctx), value) } {
        Ok(()) => 0,
        Err(_) => -1,
    }
}
