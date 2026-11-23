//! The `sys.monitoring` C API (`cpython/monitoring.h`, CPython 3.15.2 `instrumentation.c`).
//!
//! `PyMonitoring_EnterScope`/`ExitScope` and the `_PyMonitoring_Fire*Event` functions behind
//! the header's inline `PyMonitoring_Fire*Event`, with which C code that runs Python-like
//! functions (numba's dispatcher, Cython) reports their events to the tools of
//! [`vm::monitoring`].
//!
//! A `PyMonitoringState` caches, per event, the tools (bit per tool) whose global event set
//! has it (`active`); `PyMonitoring_EnterScope` refreshes an array of them when the
//! interpreter's monitoring version moved. A `Fire` function calls the callback of each tool
//! still in `active` with the code-like object (any object), the offset and the event's
//! argument; `DISABLE` drops the tool from that state (instrumented events) or unregisters the
//! callback with `ValueError`. The `sys.setprofile`/`sys.settrace` adapters take no events
//! from C (ADR 0180).

use core::ffi::c_int;

use abi::Value;
use objects::{BuiltinType, Exc, PyResult};
use vm::VmThread;
use vm::monitoring::{self, Event};

use crate::errors::{restore_instance, set_object};
use crate::ffi::{Py_ssize_t, PyObject};
use crate::mirror;

/// CPython's `PyMonitoringState`: the tools still listening for one event, as C code keeps it.
#[repr(C)]
pub struct PyMonitoringState {
    /// The tools (bit per tool) whose callbacks a `Fire` call runs.
    pub active: u8,
    /// Unused (CPython reserves it).
    pub opaque: u8,
}

/// `PyMonitoring_EnterScope`: refreshes `state_array` when the monitoring version moved.
///
/// When the version differs from `*version`, sets `state_array[i].active` to the tools
/// listening for `event_types[i]` and stores the new version; 0, or -1 with `ValueError` for
/// an event number past `BRANCH`.
///
/// # Safety
/// Exported-function contract; `state_array` and `event_types` hold `length` entries and
/// `version` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMonitoring_EnterScope(
    state_array: *mut PyMonitoringState,
    version: *mut u64,
    event_types: *const u8,
    length: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let current = monitoring::scope_version(vm);
    // SAFETY: a valid pointer (caller contract).
    if unsafe { *version } == current {
        return 0;
    }
    for index in 0..usize::try_from(length).unwrap_or(0) {
        // SAFETY: `index < length` entries (caller contract).
        let event = unsafe { *event_types.add(index) };
        let Some(tools) = monitoring::scope_tools(vm, event) else {
            let _ = vm
                .rt
                .raise(Exc::ValueError, format!("invalid event {event}"));
            return -1;
        };
        // SAFETY: as above.
        unsafe { (*state_array.add(index)).active = tools };
    }
    // SAFETY: a valid pointer (caller contract).
    unsafe { *version = current };
    0
}

/// `PyMonitoring_ExitScope`: nothing to undo; 0.
#[unsafe(no_mangle)]
pub const extern "C" fn PyMonitoring_ExitScope() -> c_int {
    0
}

/// The integer argument of a callback (offsets and lines are C `int`s).
fn small_int(number: i32) -> Value {
    Value::int(i64::from(number)).unwrap_or_else(|| crate::fatal("a C int is a small int"))
}

/// CPython's `capi_call_instrumentation`: delivers `event` to the tools of `*state` with the
/// code-like object, the offset (the line instead for `LINE`) and `extra`.
///
/// # Safety
/// Exported-function contract; `state` and `codelike` are valid.
unsafe fn deliver(
    vm: &mut VmThread,
    state: *mut PyMonitoringState,
    event: Event,
    codelike: *mut PyObject,
    offset: i32,
    extra: &[Value],
) -> PyResult<()> {
    // SAFETY: a valid object (caller contract).
    let codelike = unsafe { mirror::value(&mut vm.rt, codelike) }?;
    if offset < 0 {
        return Err(vm
            .rt
            .raise(Exc::ValueError, "offset must be non-negative"));
    }
    let mut args = [codelike, small_int(offset), Value::NONE, Value::NONE];
    // `LINE` callbacks get the line instead of the offset.
    let mut len = if event == Event::Line { 1 } else { 2 };
    for &value in extra {
        args[len] = value;
        len += 1;
    }
    // SAFETY: a valid state (caller contract), not otherwise borrowed during the call.
    let active = unsafe { &mut (*state).active };
    monitoring::fire_from_c(vm, active, event, &args[..len])
}

/// [`deliver`] as a C status: 0, or -1 with the error.
///
/// # Safety
/// As for [`deliver`].
unsafe fn fire(
    vm: &mut VmThread,
    state: *mut PyMonitoringState,
    event: Event,
    codelike: *mut PyObject,
    offset: i32,
    extra: &[Value],
) -> c_int {
    // SAFETY: forwarded caller contract.
    match unsafe { deliver(vm, state, event, codelike, offset, extra) } {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// A `Fire` function whose event takes `argument` after the offset.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `argument`.
unsafe fn fire_with(
    state: *mut PyMonitoringState,
    event: Event,
    codelike: *mut PyObject,
    offset: i32,
    argument: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: a valid object (caller contract).
    let Ok(argument) = (unsafe { mirror::value(&mut vm.rt, argument) }) else {
        return -1;
    };
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, event, codelike, offset, &[argument]) }
}

/// A `Fire` function of an exception event: the pending exception (`ValueError` if none) is
/// the argument, and pending again afterwards unless a callback failed.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
unsafe fn fire_exception(
    state: *mut PyMonitoringState,
    event: Event,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.is_pending() {
        let _ = vm.rt.raise(
            Exc::ValueError,
            format!("Firing event {} with no exception set", event as u8),
        );
        return -1;
    }
    let exception = vm.rt.take_exception();
    // SAFETY: forwarded caller contract.
    let status = unsafe { fire(vm, state, event, codelike, offset, &[exception]) };
    if status == 0 {
        restore_instance(vm, exception);
    }
    status
}

/// `_PyMonitoring_FirePyStartEvent`: `PY_START` (callbacks get `codelike, offset`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyStartEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, Event::PyStart, codelike, offset, &[]) }
}

/// `_PyMonitoring_FirePyResumeEvent`: `PY_RESUME` (`codelike, offset`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyResumeEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, Event::PyResume, codelike, offset, &[]) }
}

/// `_PyMonitoring_FirePyReturnEvent`: `PY_RETURN` (`codelike, offset, retval`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `retval`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyReturnEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    retval: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::PyReturn, codelike, offset, retval) }
}

/// `_PyMonitoring_FirePyYieldEvent`: `PY_YIELD` (`codelike, offset, retval`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `retval`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyYieldEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    retval: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::PyYield, codelike, offset, retval) }
}

/// `_PyMonitoring_FireCallEvent`: `CALL` (`codelike, offset, callable, arg0`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike`, `callable` and `arg0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireCallEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    callable: *mut PyObject,
    arg0: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid objects (caller contract).
    let converted = unsafe {
        (
            mirror::value(&mut vm.rt, callable),
            mirror::value(&mut vm.rt, arg0),
        )
    };
    let (Ok(callable), Ok(arg0)) = converted else {
        return -1;
    };
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, Event::Call, codelike, offset, &[callable, arg0]) }
}

/// `_PyMonitoring_FireLineEvent`: `LINE` (`codelike, lineno`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireLineEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    lineno: c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, Event::Line, codelike, offset, &[small_int(lineno)]) }
}

/// `_PyMonitoring_FireJumpEvent`: `JUMP` (`codelike, offset, target_offset`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `target_offset`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireJumpEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    target_offset: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::Jump, codelike, offset, target_offset) }
}

/// `_PyMonitoring_FireBranchEvent` (deprecated in 3.14): `BRANCH_RIGHT`, as CPython's;
/// 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `target_offset`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireBranchEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    target_offset: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::BranchRight, codelike, offset, target_offset) }
}

/// `_PyMonitoring_FireBranchRightEvent`: `BRANCH_RIGHT` (`codelike, offset, target_offset`);
/// 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `target_offset`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireBranchRightEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    target_offset: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::BranchRight, codelike, offset, target_offset) }
}

/// `_PyMonitoring_FireBranchLeftEvent`: `BRANCH_LEFT` (`codelike, offset, target_offset`);
/// 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `target_offset`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireBranchLeftEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    target_offset: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::BranchLeft, codelike, offset, target_offset) }
}

/// `_PyMonitoring_FireCReturnEvent`: `C_RETURN` (`codelike, offset, retval`); 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `retval`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireCReturnEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    retval: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_with(state, Event::CReturn, codelike, offset, retval) }
}

/// `_PyMonitoring_FirePyThrowEvent`: `PY_THROW` with the pending exception; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyThrowEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::PyThrow, codelike, offset) }
}

/// `_PyMonitoring_FireRaiseEvent`: `RAISE` with the pending exception; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireRaiseEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::Raise, codelike, offset) }
}

/// `_PyMonitoring_FireReraiseEvent`: `RERAISE` with the pending exception; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireReraiseEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::Reraise, codelike, offset) }
}

/// `_PyMonitoring_FireExceptionHandledEvent`: `EXCEPTION_HANDLED` with the pending exception;
/// 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireExceptionHandledEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::ExceptionHandled, codelike, offset) }
}

/// `_PyMonitoring_FireCRaiseEvent`: `C_RAISE` with the pending exception; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireCRaiseEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::CRaise, codelike, offset) }
}

/// `_PyMonitoring_FirePyUnwindEvent`: `PY_UNWIND` with the pending exception; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state` and `codelike`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FirePyUnwindEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { fire_exception(state, Event::PyUnwind, codelike, offset) }
}

/// `_PyMonitoring_FireStopIterationEvent`: `STOP_ITERATION` with `StopIteration(value)` (made
/// as `PyErr_SetObject` makes it); no exception is pending afterwards unless a callback
/// failed; 0 or -1.
///
/// # Safety
/// Exported-function contract; valid `state`, `codelike` and `value`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyMonitoring_FireStopIterationEvent(
    state: *mut PyMonitoringState,
    codelike: *mut PyObject,
    offset: i32,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: a valid object or null (caller contract).
    let Ok(argument) = (unsafe { crate::errors::value_or_none(&mut vm.rt, value) }) else {
        return -1;
    };
    let class = vm.rt.ty(BuiltinType::StopIteration).value(&vm.rt);
    set_object(&mut vm.rt, class, argument, value.is_null());
    let exception = vm.rt.take_exception();
    // SAFETY: forwarded caller contract.
    unsafe { fire(vm, state, Event::StopIteration, codelike, offset, &[exception]) }
}
