//! The error indicator of the C API (`pyerrors.h`, `pythonrun.h`'s printing functions).
//!
//! The indicator *is* the runtime's pending exception (`docs/contracts/capi.md` §7): a lazily
//! raised builtin class with its argument, or an instance. Functions that make a fresh
//! exception pending use `raise_value`/`raise_class`, so the unwinder chains `__context__` and
//! records traceback entries as for any exception raised by native code; functions that put
//! back an exception C fetched (`PyErr_Restore`, `PyErr_SetRaisedException`) use
//! `raise_propagating`, which records entries but leaves `__context__` alone, as CPython's
//! `_PyErr_Restore` does. Messages and argument handling follow CPython 3.15.2's
//! `Python/errors.c` and `Python/pythonrun.c`, checked with the C test extensions
//! `capi/tests/errors_*.c`.

use core::ffi::{CStr, VaList, c_char, c_int};
use core::ptr::null_mut;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, Name, PyResult, Rt, Type, attribute, bytes, call, exceptions,
    intern, mro, repr,
};
use vm::VmThread;

use crate::ffi::{Py_ssize_t, PyObject};
use crate::{mirror, refcnt};

/// Number of signals plus one (`Py_NSIG`): valid signal numbers are `1..NSIG`.
#[cfg(target_os = "macos")]
const NSIG: c_int = 32;
/// Number of signals plus one (`Py_NSIG`): valid signal numbers are `1..NSIG`.
#[cfg(not(target_os = "macos"))]
const NSIG: c_int = 65;

/// `SIGINT`, the signal `PyErr_SetInterrupt` simulates.
const SIGINT: c_int = 2;

// ---------------------------------------------------------------------------------------------
// Helpers shared by the error, exception, warning and traceback files.

/// The class `value` when it is an exception class (`PyExceptionClass_Check`).
pub(crate) fn exception_class(rt: &Rt, value: Value) -> Option<Gc<Type>> {
    let class = Gc::<Type>::downcast(value)?;
    mro::is_subtype(class, rt.ty(BuiltinType::BaseException)).then_some(class)
}

/// True when `value` is an exception instance (`PyExceptionInstance_Check`).
pub(crate) fn is_exception_instance(rt: &Rt, value: Value) -> bool {
    mro::is_subtype(rt.type_of(value), rt.ty(BuiltinType::BaseException))
}

/// The text of a `str` value (lossy for lone surrogates); empty for anything else.
pub(crate) fn text_of(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// `repr(value)` as Rust text.
pub(crate) fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::repr(rt, value)?;
    Ok(text_of(text))
}

/// Decodes `data` as UTF-8 with the error handler `errors` (`strict`, `replace`,
/// `surrogateescape`), with CPython's `UnicodeDecodeError` for invalid input under `strict`.
pub(crate) fn decode_utf8(rt: &mut Rt, data: &[u8], errors: &'static str) -> PyResult<Value> {
    if let Ok(text) = core::str::from_utf8(data) {
        return string::from_str(rt, text);
    }
    let encoding = intern::intern_static(rt, "utf-8")?;
    let errors = intern::intern_static(rt, errors)?;
    bytes::decode_builtin(rt, data, encoding, errors)
}

/// `PyUnicode_FromString(text)`: strict UTF-8; `None` for a null pointer.
///
/// # Safety
/// `text` is null or a NUL-terminated string.
pub(crate) unsafe fn utf8_str(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: a NUL-terminated string (caller contract).
    let data = unsafe { CStr::from_ptr(text) }.to_bytes();
    decode_utf8(rt, data, "strict")
}

/// `PyUnicode_DecodeFSDefault(text)`: UTF-8 with `surrogateescape` (x2's filesystem
/// encoding); `None` for a null pointer.
///
/// # Safety
/// `text` is null or a NUL-terminated string.
pub(crate) unsafe fn fs_str(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: a NUL-terminated string (caller contract).
    let data = unsafe { CStr::from_ptr(text) }.to_bytes();
    decode_utf8(rt, data, "surrogateescape")
}

/// The value of a C argument that may be null: `None` for null.
///
/// # Safety
/// After init; `op` is null or a valid object.
pub(crate) unsafe fn value_or_none(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::value(rt, op) }
}

/// A new reference to `value`, or null for `None` (CPython's NULL-for-absent results).
///
/// # Safety
/// After init.
pub(crate) unsafe fn new_ref_or_null(rt: &mut Rt, value: Value) -> *mut PyObject {
    if value.is_none() {
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::new_ref(rt, value) }
}

/// A borrowed reference to `value`, which the caller knows stays alive (an exception class
/// while its exception is pending): the existing C object, or a fresh one whose count drops
/// back to zero at once (bound objects persist while their x2 object lives).
///
/// # Safety
/// After init.
pub(crate) unsafe fn borrowed(rt: &mut Rt, value: Value) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    if let Some(op) = unsafe { mirror::lookup(value) } {
        return op;
    }
    // SAFETY: forwarded caller contract.
    let op = unsafe { mirror::new_ref(rt, value) };
    if !op.is_null() {
        // SAFETY: the reference we just took; the object stays bound to its live x2 value.
        unsafe { refcnt::decref(op) };
    }
    op
}

/// `exception.__traceback__` read from the struct (`None` when unset or not an exception).
pub(crate) fn traceback_of(exception: Value) -> Value {
    exceptions::chain_field(exception, Name::Traceback).unwrap_or(Value::NONE)
}

/// Writes a chaining field (`__traceback__`, `__cause__`, `__context__`) with
/// `BaseException`'s validation.
pub(crate) fn set_field(rt: &mut Rt, exception: Value, name: Name, value: Value) -> PyResult<()> {
    match exceptions::set_chain_field(rt, exception, name, value) {
        Some(result) => result,
        None => Err(rt.raise(Exc::SystemError, "bad argument to internal function")),
    }
}

/// `getattr(obj, name)` with a static name.
pub(crate) fn get_attr(rt: &mut Rt, obj: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, obj, key)
}

/// `getattr(obj, name, <missing>)` with a static name.
pub(crate) fn get_attr_opt(rt: &mut Rt, obj: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, obj, key)
}

/// `setattr(obj, name, value)` with a static name.
pub(crate) fn set_attr(rt: &mut Rt, obj: Value, name: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, name)?;
    attribute::setattr(rt, obj, key, value)
}

/// `obj.name(*args)` with a static method name.
pub(crate) fn call_method(
    rt: &mut Rt,
    obj: Value,
    name: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let method = get_attr(rt, obj, name)?;
    call::call(rt, method, args, Value::NONE)
}

/// `sys.<name>`, `None` when `sys` or the attribute is missing (lookup errors cleared).
pub(crate) fn sys_attr(vm: &mut VmThread, name: &'static str) -> Option<Value> {
    let sys = vm.sys_module();
    if sys.is_none() {
        return None;
    }
    get_attr_opt(&mut vm.rt, sys, name).unwrap_or_else(|_| {
        vm.rt.clear_exception();
        None
    })
}

/// `setattr(sys, name, value)`, errors cleared.
fn set_sys_attr(vm: &mut VmThread, name: &'static str, value: Value) {
    let sys = vm.sys_module();
    if sys.is_none() {
        return;
    }
    if set_attr(&mut vm.rt, sys, name, value).is_err() {
        vm.rt.clear_exception();
    }
}

/// CPython's `_PyErr_CreateException(type, value)`: `type()` for `None`, `type(*value)` for a
/// tuple, `type(value)` otherwise; the result must be an exception instance.
pub(crate) fn create_exception(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let exception = if value.is_none() {
        call::call(rt, class, &[], Value::NONE)?
    } else if let Some(args) = Gc::<Tuple>::downcast(value) {
        call::call(rt, class, tuple::as_slice(&args), Value::NONE)?
    } else {
        call::call(rt, class, &[value], Value::NONE)?
    };
    if !is_exception_instance(rt, exception) {
        let shown = repr_text(rt, class)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "calling {shown} should have returned an instance of BaseException, not {}",
                rt.type_name(exception)
            ),
        ));
    }
    Ok(exception)
}

/// The exception being handled (`sys.exception()`), or `None`.
const fn handled_exception(rt: &mut Rt) -> Value {
    // SAFETY: the C API's runtime is the first field of its VmThread; the reference is only
    // used for this read.
    unsafe { VmThread::from_rt(rt) }.handled_exception()
}

/// CPython's implicit chaining in `_PyErr_SetObject`: `exception.__context__ = handled`
/// unless they are the same object, first cutting `exception` out of `handled`'s context
/// chain (Floyd's cycle detection stops at pre-existing cycles). Errors are cleared.
fn chain_handled(rt: &mut Rt, handled: Value, exception: Value) {
    if handled.is_none() || handled == exception {
        return;
    }
    let context_of =
        |value: Value| exceptions::chain_field(value, Name::Context).unwrap_or(Value::NONE);
    let mut current = handled;
    let mut slow = current;
    let mut advance_slow = false;
    loop {
        let context = context_of(current);
        if context.is_none() {
            break;
        }
        if context == exception {
            if set_field(rt, current, Name::Context, Value::NONE).is_err() {
                rt.clear_exception();
            }
            break;
        }
        current = context;
        if current == slow {
            break;
        }
        if advance_slow {
            slow = context_of(slow);
        }
        advance_slow = !advance_slow;
    }
    if set_field(rt, exception, Name::Context, handled).is_err() {
        rt.clear_exception();
    }
}

/// Makes the fresh exception instance `exception` pending, chained to the handled exception.
fn raise_fresh(rt: &mut Rt, exception: Value) {
    let handled = handled_exception(rt);
    chain_handled(rt, handled, exception);
    let _ = rt.raise_value(exception);
}

/// CPython's `_PyErr_SetObject(exception, value)`: makes an instance of the exception class
/// `class` pending, built from `value` (`None` for none) unless `value` already is an
/// instance of it, with `__context__` set to the exception being handled. When nothing is
/// handled, builtin classes whose instances are always of the class itself are raised lazily;
/// otherwise the instance is built now, so `PyErr_Occurred` reports the real class, and a
/// constructor failure gets CPython's `Normalization failed` note.
pub(crate) fn set_object(rt: &mut Rt, class_value: Value, value: Value, value_is_null: bool) {
    let Some(class) = exception_class(rt, class_value) else {
        if let Ok(shown) = repr_text(rt, class_value) {
            let _ = rt.raise(
                Exc::SystemError,
                format!("_PyErr_SetObject: exception {shown} is not a BaseException subclass"),
            );
        }
        return;
    };
    if !value.is_none()
        && is_exception_instance(rt, value)
        && mro::is_subtype(rt.type_of(value), class)
    {
        raise_fresh(rt, value);
        return;
    }
    rt.clear_exception();
    let os_error = rt.ty(BuiltinType::OSError);
    if class.builtin.get().is_some()
        && !mro::is_subtype(class, os_error)
        && handled_exception(rt).is_none()
    {
        let arg = if value.is_none() {
            ErrArg::Empty
        } else if Gc::<Tuple>::downcast(value).is_some() {
            ErrArg::Args(value)
        } else {
            ErrArg::Value(value)
        };
        let _ = rt.raise_class(class, arg);
        return;
    }
    if let Ok(instance) = create_exception(rt, class_value, value) {
        raise_fresh(rt, instance);
    } else {
        let failure = rt.take_exception();
        let shown = if value.is_none() && value_is_null {
            String::from("<NULL>")
        } else {
            repr_text(rt, value).unwrap_or_else(|_| {
                rt.clear_exception();
                String::from("<unknown>")
            })
        };
        let note = format!(
            "Normalization failed: type={} args={shown}",
            class.display_name()
        );
        if let Ok(note) = string::from_str(rt, &note)
            && call_method(rt, failure, "add_note", &[note]).is_err()
        {
            rt.clear_exception();
        }
        rt.clear_exception();
        let _ = rt.raise_value(failure);
    }
}

/// Puts back an exception instance C fetched: pending again, `__context__` untouched.
pub(crate) fn restore_instance(vm: &mut VmThread, exception: Value) {
    let _ = vm.raise_propagating(exception);
}

/// Adds a traceback entry for the innermost Python frame to `exception` when it has none
/// (what `PyErr_WriteUnraisable` does before reporting); errors are cleared.
pub(crate) fn add_current_frame(vm: &mut VmThread, exception: Value) {
    if !traceback_of(exception).is_none() {
        return;
    }
    let Some(getframe) = sys_attr(vm, "_getframe") else {
        return;
    };
    let result = call::call(&mut vm.rt, getframe, &[], Value::NONE)
        .and_then(|frame| vm::traceback::new_entry_for_frame(vm, Value::NONE, frame))
        .and_then(|entry| set_field(&mut vm.rt, exception, Name::Traceback, entry));
    if result.is_err() {
        vm.rt.clear_exception();
    }
}

/// Reports the pending exception as unraisable with `message` and `object` (CPython's
/// `format_unraisable_v`); nothing happens when no exception is pending.
fn write_unraisable(vm: &mut VmThread, object: Value, message: &str) {
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    add_current_frame(vm, exception);
    vm::traceback::report_unraisable_exception(vm, exception, object, message);
}

/// Formats a C format string with the `PyUnicode_FromFormatV` engine of `format.rs`.
///
/// # Safety
/// `format` is a NUL-terminated format string whose conversions match `args`.
pub(crate) unsafe fn format_string(
    rt: &mut Rt,
    format: *const c_char,
    args: VaList<'_>,
) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    unsafe { crate::format::format_v(rt, format, args) }
}

// ---------------------------------------------------------------------------------------------
// Setting and reading the indicator.

/// `PyErr_SetNone`: makes `exception()` pending.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid
/// object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetNone(exception: *mut PyObject) {
    // SAFETY: exported-function contract.
    unsafe { PyErr_SetObject(exception, null_mut()) };
}

/// `PyErr_SetObject`: makes an instance of the exception class built from `value` (borrowed;
/// null for none) pending, or `value` itself when it is an instance of the class.
///
/// # Safety
/// Exported-function contract; both arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetObject(exception: *mut PyObject, value: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects or null (caller contract).
    let converted = unsafe { (value_or_none(rt, exception), value_or_none(rt, value)) };
    let (Ok(class), Ok(arg)) = converted else {
        return;
    };
    set_object(rt, class, arg, value.is_null());
}

/// `PyErr_SetString`: makes `exception(message)` pending; `message` is UTF-8.
///
/// # Safety
/// Exported-function contract; `exception` is null or a valid object, `message` null or a
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetString(exception: *mut PyObject, message: *const c_char) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid arguments (caller contract).
    let Ok(class) = (unsafe { value_or_none(rt, exception) }) else {
        return;
    };
    // SAFETY: as above.
    let Ok(text) = (unsafe { utf8_str(rt, message) }) else {
        return;
    };
    set_object(rt, class, text, message.is_null());
}

/// `PyErr_Occurred`: borrowed class of the pending exception, or null.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Occurred() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(class) = rt.exception_class() else {
        return null_mut();
    };
    let class = class.value(rt);
    // SAFETY: after init; the class lives while its exception is pending.
    unsafe { borrowed(rt, class) }
}

/// `PyErr_Clear`: drops the pending exception.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Clear() {
    // SAFETY: exported-function contract.
    unsafe { crate::rt() }.clear_exception();
}

/// `PyErr_Fetch`: takes the pending exception as new references to its class, instance and
/// traceback (null when absent), leaving nothing pending.
///
/// # Safety
/// Exported-function contract; the three pointers are valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Fetch(
    p_type: *mut *mut PyObject,
    p_value: *mut *mut PyObject,
    p_traceback: *mut *mut PyObject,
) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let out = if rt.is_pending() {
        let exception = rt.take_exception();
        let class = rt.type_of(exception).value(rt);
        let traceback = traceback_of(exception);
        // SAFETY: after init.
        unsafe {
            [
                mirror::new_ref(rt, class),
                mirror::new_ref(rt, exception),
                new_ref_or_null(rt, traceback),
            ]
        }
    } else {
        [null_mut(); 3]
    };
    // SAFETY: valid output pointers (caller contract).
    unsafe {
        *p_type = out[0];
        *p_value = out[1];
        *p_traceback = out[2];
    }
}

/// `PyErr_Restore`: makes the exception given by class, value and traceback pending (all
/// three stolen); a null class clears the indicator.
///
/// # Safety
/// Exported-function contract; each argument is null or a valid object the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Restore(
    exception: *mut PyObject,
    value: *mut PyObject,
    traceback: *mut PyObject,
) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if exception.is_null() {
        vm.rt.clear_exception();
    } else {
        // SAFETY: valid objects or null (caller contract).
        let converted = unsafe {
            (
                mirror::value(&mut vm.rt, exception),
                value_or_none(&mut vm.rt, value),
                value_or_none(&mut vm.rt, traceback),
            )
        };
        if let (Ok(class), Ok(arg), Ok(tb)) = converted {
            restore(vm, class, arg, tb);
        }
    }
    // SAFETY: the stolen references.
    unsafe {
        refcnt::xdecref(exception);
        refcnt::xdecref(value);
        refcnt::xdecref(traceback);
    }
}

/// `_PyErr_Restore`: normalizes `arg` unless it is an instance of exactly `class`, attaches a
/// traceback, and makes the instance pending.
fn restore(vm: &mut VmThread, class: Value, arg: Value, traceback: Value) {
    let rt = &mut vm.rt;
    let instance = if !arg.is_none() && rt.type_of(arg).value(rt) == class {
        arg
    } else {
        rt.clear_exception();
        match create_exception(rt, class, arg) {
            Ok(instance) => instance,
            Err(_) => return,
        }
    };
    if !traceback.is_none() && set_field(rt, instance, Name::Traceback, traceback).is_err() {
        return;
    }
    restore_instance(vm, instance);
}

/// `PyErr_GetRaisedException`: takes the pending exception instance (new reference), or null.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_GetRaisedException() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !rt.is_pending() {
        return null_mut();
    }
    let exception = rt.take_exception();
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, exception) }
}

/// `PyErr_SetRaisedException`: makes the exception instance pending (stolen); null clears.
///
/// # Safety
/// Exported-function contract; `exception` is null or an exception instance the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetRaisedException(exception: *mut PyObject) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if exception.is_null() {
        vm.rt.clear_exception();
        return;
    }
    // SAFETY: a valid object the caller owns.
    match unsafe { mirror::steal(&mut vm.rt, exception) } {
        Ok(value) if is_exception_instance(&vm.rt, value) => restore_instance(vm, value),
        Ok(_) => {
            let _ = vm
                .rt
                .raise(Exc::SystemError, "bad argument to internal function");
        }
        Err(_) => {}
    }
}

/// `PyErr_GetHandledException`: the exception being handled (`sys.exception()`, new
/// reference), or null.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_GetHandledException() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let handled = vm.handled_exception();
    // SAFETY: after init.
    unsafe { new_ref_or_null(&mut vm.rt, handled) }
}

/// `PyErr_SetHandledException`: replaces the exception being handled (borrowed; null or `None`
/// clears it).
///
/// # Safety
/// Exported-function contract; `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetHandledException(exception: *mut PyObject) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: null or a valid object (caller contract).
    if let Ok(value) = unsafe { value_or_none(&mut vm.rt, exception) } {
        vm.set_top_handled(value);
    }
}

/// `PyErr_GetExcInfo`: the handled exception as `sys.exc_info()` (new references); with
/// nothing handled, `None`, null and `None` as CPython 3.15 returns them.
///
/// # Safety
/// Exported-function contract; the three pointers are valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_GetExcInfo(
    p_type: *mut *mut PyObject,
    p_value: *mut *mut PyObject,
    p_traceback: *mut *mut PyObject,
) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let handled = vm.handled_exception();
    let rt = &mut vm.rt;
    // SAFETY: after init; valid output pointers (caller contract).
    unsafe {
        if handled.is_none() {
            *p_type = mirror::new_ref(rt, Value::NONE);
            *p_value = null_mut();
            *p_traceback = mirror::new_ref(rt, Value::NONE);
        } else {
            let class = rt.type_of(handled).value(rt);
            *p_type = mirror::new_ref(rt, class);
            *p_value = mirror::new_ref(rt, handled);
            *p_traceback = mirror::new_ref(rt, traceback_of(handled));
        }
    }
}

/// `PyErr_SetExcInfo`: replaces the handled exception with `value` (all three stolen; the
/// class and traceback are ignored, as in CPython).
///
/// # Safety
/// Exported-function contract; each argument is null or a valid object the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetExcInfo(
    exception: *mut PyObject,
    value: *mut PyObject,
    traceback: *mut PyObject,
) {
    // SAFETY: exported-function contract.
    unsafe {
        PyErr_SetHandledException(value);
        refcnt::xdecref(exception);
        refcnt::xdecref(value);
        refcnt::xdecref(traceback);
    }
}

/// CPython's `PyErr_GivenExceptionMatches` on x2 values: tuples match any member, an instance
/// matches through its class, classes by subclassing, anything else by identity.
pub(crate) fn given_matches(rt: &Rt, given: Value, exception: Value) -> bool {
    if let Some(members) = Gc::<Tuple>::downcast(exception) {
        return tuple::as_slice(&members)
            .iter()
            .any(|&member| given_matches(rt, given, member));
    }
    let given = if is_exception_instance(rt, given) {
        rt.type_of(given).value(rt)
    } else {
        given
    };
    if let (Some(sub), Some(sup)) = (exception_class(rt, given), exception_class(rt, exception)) {
        return mro::is_subtype(sub, sup);
    }
    given == exception
}

/// `PyErr_GivenExceptionMatches`: 1 when `given` (class or instance) matches `exception` (a
/// class or a tuple of them, nested); 0 otherwise or for null.
///
/// # Safety
/// Exported-function contract; both are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_GivenExceptionMatches(
    given: *mut PyObject,
    exception: *mut PyObject,
) -> c_int {
    if given.is_null() || exception.is_null() {
        return 0;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let converted = unsafe { (mirror::value(rt, given), mirror::value(rt, exception)) };
    match converted {
        (Ok(given), Ok(exception)) => c_int::from(given_matches(rt, given, exception)),
        _ => 0,
    }
}

/// `PyErr_ExceptionMatches`: whether the pending exception matches `exception`.
///
/// # Safety
/// Exported-function contract; `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_ExceptionMatches(exception: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(class) = rt.exception_class() else {
        return 0;
    };
    if exception.is_null() {
        return 0;
    }
    let class = class.value(rt);
    // SAFETY: a valid object (caller contract).
    match unsafe { mirror::value(rt, exception) } {
        Ok(exception) => c_int::from(given_matches(rt, class, exception)),
        Err(_) => 0,
    }
}

/// `PyErr_NormalizeException`: turns a (class, value) pair into (class of the instance, instance).
///
/// The slots are updated in place; on failure they receive the exception raised while
/// normalizing, keeping the old traceback when the new one has none.
///
/// # Safety
/// Exported-function contract; the three pointers are valid and hold null or owned references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_NormalizeException(
    p_type: *mut *mut PyObject,
    p_value: *mut *mut PyObject,
    p_traceback: *mut *mut PyObject,
) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid slots (caller contract).
    let (type_op, value_op) = unsafe { (*p_type, *p_value) };
    if type_op.is_null() {
        return;
    }
    // SAFETY: owned references or null (caller contract).
    let converted = unsafe { (mirror::value(rt, type_op), value_or_none(rt, value_op)) };
    let (Ok(class), Ok(arg)) = converted else {
        // SAFETY: valid slots.
        unsafe { normalize_failed(p_type, p_value, p_traceback) };
        return;
    };
    if exception_class(rt, class).is_none() {
        if value_op.is_null() {
            // SAFETY: valid slot; `None` is static.
            unsafe { *p_value = mirror::new_ref(rt, Value::NONE) };
        }
        return;
    }
    let (new_class, instance) = if !arg.is_none()
        && is_exception_instance(rt, arg)
        && let Some(class_type) = exception_class(rt, class)
        && mro::is_subtype(rt.type_of(arg), class_type)
    {
        (rt.type_of(arg).value(rt), arg)
    } else {
        let Ok(instance) = create_exception(rt, class, arg) else {
            // SAFETY: owned references in valid slots.
            unsafe {
                refcnt::decref(type_op);
                refcnt::xdecref(value_op);
                normalize_failed(p_type, p_value, p_traceback);
            }
            return;
        };
        (class, instance)
    };
    // SAFETY: after init; owned references in valid slots.
    unsafe {
        if new_class != class {
            *p_type = mirror::new_ref(rt, new_class);
            refcnt::decref(type_op);
        }
        if instance != arg || value_op.is_null() {
            *p_value = mirror::new_ref(rt, instance);
            refcnt::xdecref(value_op);
        }
    }
}

/// The failure path of [`PyErr_NormalizeException`]: fetches the new exception into the
/// slots, keeping the old traceback when the new exception has none.
///
/// # Safety
/// Valid slots; the type and value slots' old references are already released or not owned.
unsafe fn normalize_failed(
    p_type: *mut *mut PyObject,
    p_value: *mut *mut PyObject,
    p_traceback: *mut *mut PyObject,
) {
    // SAFETY: valid slots (caller contract).
    unsafe {
        let initial_tb = *p_traceback;
        PyErr_Fetch(p_type, p_value, p_traceback);
        if !initial_tb.is_null() {
            if (*p_traceback).is_null() {
                *p_traceback = initial_tb;
            } else {
                refcnt::decref(initial_tb);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Canned errors.

/// `PyErr_BadArgument`: `TypeError("bad argument type for built-in operation")`; returns 0.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_BadArgument() -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let _ = rt.raise(Exc::TypeError, "bad argument type for built-in operation");
    0
}

/// `PyErr_NoMemory`: `MemoryError()` replaces the indicator; returns null.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_NoMemory() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let _ = rt.raise(Exc::MemoryError, ErrArg::Empty);
    null_mut()
}

/// `PyErr_BadInternalCall`: `SystemError("bad argument to internal function")`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_BadInternalCall() {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
}

/// `_PyErr_BadInternalCall`: `SystemError("<filename>:<lineno>: bad argument to internal
/// function")` (what the `PyErr_BadInternalCall()` macro calls).
///
/// # Safety
/// Exported-function contract; `filename` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyErr_BadInternalCall(filename: *const c_char, lineno: c_int) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let name = if filename.is_null() {
        String::from("(null)")
    } else {
        // SAFETY: a NUL-terminated string (caller contract).
        unsafe { CStr::from_ptr(filename) }
            .to_string_lossy()
            .into_owned()
    };
    let _ = rt.raise(
        Exc::SystemError,
        format!("{name}:{lineno}: bad argument to internal function"),
    );
}

// ---------------------------------------------------------------------------------------------
// Formatting.

/// `PyErr_Format`: clears the indicator, then makes `exception(PyUnicode_FromFormat(format,
/// ...))` pending; returns null.
///
/// # Safety
/// Exported-function contract; `format` is a NUL-terminated format string whose conversions
/// match the variadic arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Format(
    exception: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_FormatV(exception, format, args) }
}

/// `PyErr_FormatV`: [`PyErr_Format`] with a `va_list`.
///
/// # Safety
/// As for [`PyErr_Format`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_FormatV(
    exception: *mut PyObject,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    rt.clear_exception();
    // SAFETY: forwarded caller contract.
    let Ok(message) = (unsafe { format_string(rt, format, args) }) else {
        return null_mut();
    };
    // SAFETY: null or a valid object (caller contract).
    if let Ok(class) = unsafe { value_or_none(rt, exception) } {
        set_object(rt, class, message, false);
    }
    null_mut()
}

// ---------------------------------------------------------------------------------------------
// OSError from errno.

/// The current thread's `errno`.
fn last_errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// CPython's `PyErr_SetFromErrnoWithFilenameObjects`: `exception(errno, strerror(errno)[,
/// filename[, 0, filename2]])` pending, with signal handlers run first for `EINTR`.
///
/// # Safety
/// After init.
unsafe fn set_from_errno(
    vm: &mut VmThread,
    exception: Value,
    filename: Value,
    filename2: Value,
    code: c_int,
) {
    if code == libc::EINTR && vm.service_poll().is_err() {
        return;
    }
    let rt = &mut vm.rt;
    let message = if code == 0 {
        string::from_str(rt, "Error")
    } else {
        // SAFETY: strerror returns a NUL-terminated string for any code.
        let text = unsafe { CStr::from_ptr(libc::strerror(code)) }.to_bytes();
        decode_utf8(rt, text, "surrogateescape")
    };
    let Ok(message) = message else {
        return;
    };
    let Some(errno) = Value::int(i64::from(code)) else {
        return;
    };
    let all = [
        errno,
        message,
        filename,
        Value::int(0).unwrap_or(Value::NONE),
        filename2,
    ];
    let count = if filename.is_none() {
        2
    } else if filename2.is_none() {
        3
    } else {
        5
    };
    if let Ok(instance) = call::call(rt, exception, &all[..count], Value::NONE) {
        let class = rt.type_of(instance).value(rt);
        set_object(rt, class, instance, false);
    }
}

/// `PyErr_SetFromErrno`: `exception(errno, strerror(errno))` pending; returns null.
///
/// # Safety
/// Exported-function contract; `exception` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetFromErrno(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_SetFromErrnoWithFilenameObjects(exception, null_mut(), null_mut()) }
}

/// `PyErr_SetFromErrnoWithFilename`: with a filename decoded from the filesystem encoding
/// (null for none); returns null.
///
/// # Safety
/// Exported-function contract; `filename` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetFromErrnoWithFilename(
    exception: *mut PyObject,
    filename: *const c_char,
) -> *mut PyObject {
    let code = last_errno();
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid arguments (caller contract).
    let converted = unsafe {
        (
            value_or_none(&mut vm.rt, exception),
            fs_str(&mut vm.rt, filename),
        )
    };
    if let (Ok(class), Ok(name)) = converted {
        // SAFETY: after init.
        unsafe { set_from_errno(vm, class, name, Value::NONE, code) };
    }
    null_mut()
}

/// `PyErr_SetFromErrnoWithFilenameObject`: with a filename object (borrowed; null for none);
/// returns null.
///
/// # Safety
/// Exported-function contract; both are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetFromErrnoWithFilenameObject(
    exception: *mut PyObject,
    filename: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_SetFromErrnoWithFilenameObjects(exception, filename, null_mut()) }
}

/// `PyErr_SetFromErrnoWithFilenameObjects`: with two filename objects (borrowed; null for
/// none; the second is ignored without the first); returns null.
///
/// # Safety
/// Exported-function contract; the arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetFromErrnoWithFilenameObjects(
    exception: *mut PyObject,
    filename: *mut PyObject,
    filename2: *mut PyObject,
) -> *mut PyObject {
    let code = last_errno();
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid arguments (caller contract).
    let converted = unsafe {
        (
            value_or_none(&mut vm.rt, exception),
            value_or_none(&mut vm.rt, filename),
            value_or_none(&mut vm.rt, filename2),
        )
    };
    if let (Ok(class), Ok(name), Ok(name2)) = converted {
        // SAFETY: after init.
        unsafe { set_from_errno(vm, class, name, name2, code) };
    }
    null_mut()
}

// ---------------------------------------------------------------------------------------------
// ImportError.

/// CPython's `new_importerror` + `_PyErr_SetObject`: `exception(msg, name=, path=,
/// name_from=None)` pending.
fn set_import_error(
    rt: &mut Rt,
    exception: Value,
    msg: Option<Value>,
    name: Value,
    path: Value,
) -> PyResult<()> {
    let Some(class) = Gc::<Type>::downcast(exception) else {
        return Err(rt.raise(Exc::TypeError, "issubclass() arg 1 must be a class"));
    };
    if !mro::is_subtype(class, rt.ty(BuiltinType::ImportError)) {
        return Err(rt.raise(Exc::TypeError, "expected a subclass of ImportError"));
    }
    let Some(msg) = msg else {
        return Err(rt.raise(Exc::TypeError, "expected a message argument"));
    };
    let names = [
        intern::intern_static(rt, "name")?,
        intern::intern_static(rt, "path")?,
        intern::intern_static(rt, "name_from")?,
    ];
    let kwnames = tuple::from_slice(rt, &names)?;
    let instance = call::call(rt, exception, &[msg, name, path, Value::NONE], kwnames)?;
    let instance_class = rt.type_of(instance).value(rt);
    set_object(rt, instance_class, instance, false);
    Ok(())
}

/// `PyErr_SetImportError`: `ImportError(msg, name=name, path=path)` pending (all borrowed;
/// name and path may be null); returns null.
///
/// # Safety
/// Exported-function contract; the arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetImportError(
    msg: *mut PyObject,
    name: *mut PyObject,
    path: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let class = rt.ty(BuiltinType::ImportError).value(rt);
    // SAFETY: as above.
    unsafe { import_error(rt, class, msg, name, path) }
}

/// `PyErr_SetImportErrorSubclass`: as [`PyErr_SetImportError`] with an `ImportError` subclass.
///
/// # Safety
/// Exported-function contract; the arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetImportErrorSubclass(
    exception: *mut PyObject,
    msg: *mut PyObject,
    name: *mut PyObject,
    path: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or a valid object (caller contract).
    let Ok(class) = (unsafe { value_or_none(rt, exception) }) else {
        return null_mut();
    };
    // SAFETY: as above.
    unsafe { import_error(rt, class, msg, name, path) }
}

/// The shared body of the two `PyErr_SetImportError*` functions.
///
/// # Safety
/// After init; the arguments are null or valid objects.
unsafe fn import_error(
    rt: &mut Rt,
    class: Value,
    msg: *mut PyObject,
    name: *mut PyObject,
    path: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let converted = unsafe {
        (
            value_or_none(rt, msg),
            value_or_none(rt, name),
            value_or_none(rt, path),
        )
    };
    if let (Ok(msg_value), Ok(name), Ok(path)) = converted {
        let msg_value = (!msg.is_null()).then_some(msg_value);
        let _ = set_import_error(rt, class, msg_value, name, path);
    }
    null_mut()
}

// ---------------------------------------------------------------------------------------------
// SyntaxError locations and program text.

/// `setattr(exception, name, value)`, errors cleared.
fn set_quietly(rt: &mut Rt, exception: Value, name: &'static str, value: Value) {
    if set_attr(rt, exception, name, value).is_err() {
        rt.clear_exception();
    }
}

/// An int, or `None` for a negative value (CPython's "unknown" marker).
fn int_or_none(value: c_int) -> Value {
    if value < 0 {
        Value::NONE
    } else {
        Value::int(i64::from(value)).unwrap_or(Value::NONE)
    }
}

/// CPython's `PyErr_SyntaxLocationObjectEx`: sets the location attributes of the pending
/// exception (`lineno`, `offset`, `end_lineno`, `end_offset`, `filename`, `text` from the
/// file when it can be read) and, for anything but an exact `SyntaxError`, `msg` and
/// `print_file_and_line` when missing. Errors are cleared.
fn syntax_location(
    vm: &mut VmThread,
    filename: Value,
    lineno: c_int,
    col_offset: c_int,
    end_lineno: c_int,
    end_col_offset: c_int,
) {
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    let rt = &mut vm.rt;
    set_quietly(
        rt,
        exception,
        "lineno",
        Value::int(i64::from(lineno)).unwrap_or(Value::NONE),
    );
    set_quietly(rt, exception, "offset", int_or_none(col_offset));
    set_quietly(rt, exception, "end_lineno", int_or_none(end_lineno));
    set_quietly(rt, exception, "end_offset", int_or_none(end_col_offset));
    if !filename.is_none() {
        set_quietly(rt, exception, "filename", filename);
        match program_text(rt, filename, lineno) {
            Ok(Some(text)) => set_quietly(rt, exception, "text", text),
            Ok(None) => {}
            Err(_) => rt.clear_exception(),
        }
    }
    if !rt.is_exact(exception, BuiltinType::SyntaxError) {
        for (name, missing_value) in [("msg", true), ("print_file_and_line", false)] {
            match get_attr_opt(rt, exception, name) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    let value = if missing_value {
                        let Ok(text) = repr::to_str(rt, exception) else {
                            rt.clear_exception();
                            continue;
                        };
                        text
                    } else {
                        Value::NONE
                    };
                    set_quietly(rt, exception, name, value);
                }
                Err(_) => rt.clear_exception(),
            }
        }
    }
    restore_instance(vm, exception);
}

/// `PyErr_SyntaxLocation`: [`PyErr_SyntaxLocationEx`] without a column.
///
/// # Safety
/// Exported-function contract; an exception is pending; `filename` is null or a NUL-terminated
/// string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SyntaxLocation(filename: *const c_char, lineno: c_int) {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_SyntaxLocationEx(filename, lineno, -1) };
}

/// `PyErr_SyntaxLocationEx`: sets the location of the pending exception; the filename is
/// decoded from the filesystem encoding (null keeps the existing one), a negative column means
/// unknown.
///
/// # Safety
/// As for [`PyErr_SyntaxLocation`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SyntaxLocationEx(
    filename: *const c_char,
    lineno: c_int,
    col_offset: c_int,
) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: null or a NUL-terminated string (caller contract).
    let name = unsafe { fs_str(&mut vm.rt, filename) }.unwrap_or_else(|_| {
        vm.rt.clear_exception();
        Value::NONE
    });
    syntax_location(vm, name, lineno, col_offset, lineno, -1);
}

/// `PyErr_SyntaxLocationObject`: as [`PyErr_SyntaxLocationEx`] with a filename object
/// (borrowed; null keeps the existing one).
///
/// # Safety
/// Exported-function contract; an exception is pending; `filename` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SyntaxLocationObject(
    filename: *mut PyObject,
    lineno: c_int,
    col_offset: c_int,
) {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_RangedSyntaxLocationObject(filename, lineno, col_offset, lineno, -1) };
}

/// `PyErr_RangedSyntaxLocationObject`: sets the start and end of the pending exception's
/// location (negative end values mean unknown).
///
/// # Safety
/// As for [`PyErr_SyntaxLocationObject`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_RangedSyntaxLocationObject(
    filename: *mut PyObject,
    lineno: c_int,
    col_offset: c_int,
    end_lineno: c_int,
    end_col_offset: c_int,
) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: null or a valid object (caller contract).
    let Ok(name) = (unsafe { value_or_none(&mut vm.rt, filename) }) else {
        vm.rt.clear_exception();
        return;
    };
    syntax_location(vm, name, lineno, col_offset, end_lineno, end_col_offset);
}

/// CPython's `PyErr_ProgramTextObject`: line `lineno` (1-based) of the file `filename` (a str
/// or bytes path) with universal newlines, its newline kept, a leading BOM dropped on line 1,
/// at most 999 bytes, decoded as UTF-8 with `replace`; `None` when the file or the line does
/// not exist.
pub(crate) fn program_text(rt: &mut Rt, filename: Value, lineno: c_int) -> PyResult<Option<Value>> {
    if filename.is_none() || lineno <= 0 {
        return Ok(None);
    }
    let path: std::path::PathBuf = if let Some(text) = Gc::<Str>::downcast(filename) {
        text.to_string().into()
    } else if let Some(data) = Gc::<bytes::Bytes>::downcast(filename) {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(bytes::as_bytes(&data)).into()
    } else {
        return Ok(None);
    };
    let Ok(contents) = std::fs::read(&path) else {
        return Ok(None);
    };
    let Some(line) = nth_line(&contents, usize::try_from(lineno).unwrap_or(0)) else {
        return Ok(None);
    };
    let line = if lineno == 1 && line.starts_with(b"\xef\xbb\xbf") {
        &line[3..]
    } else {
        &line[..]
    };
    decode_utf8(rt, line, "replace").map(Some)
}

/// Line `number` (1-based) of `contents` with universal newlines (`\r\n` and `\r` read as
/// `\n`), including its newline, truncated to the 999 bytes CPython's line buffer holds.
fn nth_line(contents: &[u8], number: usize) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let mut current = 1;
    let mut index = 0;
    while index < contents.len() {
        let byte = contents[index];
        index += 1;
        let newline = match byte {
            b'\n' => true,
            b'\r' => {
                if contents.get(index) == Some(&b'\n') {
                    index += 1;
                }
                true
            }
            _ => false,
        };
        if current == number {
            line.push(if newline { b'\n' } else { byte });
        }
        if newline {
            if current == number {
                break;
            }
            current += 1;
        }
    }
    if current != number || line.is_empty() {
        return None;
    }
    line.truncate(999);
    Some(line)
}

/// `PyErr_ProgramText`: [`PyErr_ProgramTextObject`] with a filename decoded from the filesystem
/// encoding; null when unavailable (no exception).
///
/// # Safety
/// Exported-function contract; `filename` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_ProgramText(
    filename: *const c_char,
    lineno: c_int,
) -> *mut PyObject {
    if filename.is_null() {
        return null_mut();
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a NUL-terminated string (caller contract).
    let Ok(name) = (unsafe { fs_str(rt, filename) }) else {
        rt.clear_exception();
        return null_mut();
    };
    match program_text(rt, name, lineno) {
        // SAFETY: after init.
        Ok(Some(text)) => unsafe { mirror::new_ref(rt, text) },
        Ok(None) => null_mut(),
        Err(_) => {
            rt.clear_exception();
            null_mut()
        }
    }
}

/// `PyErr_ProgramTextObject`: the source line `lineno` of the file `filename` (str or bytes
/// path, borrowed) as a new str, or null when unavailable (no exception).
///
/// # Safety
/// Exported-function contract; `filename` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_ProgramTextObject(
    filename: *mut PyObject,
    lineno: c_int,
) -> *mut PyObject {
    if filename.is_null() {
        return null_mut();
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    let Ok(name) = (unsafe { mirror::value(rt, filename) }) else {
        rt.clear_exception();
        return null_mut();
    };
    match program_text(rt, name, lineno) {
        // SAFETY: after init.
        Ok(Some(text)) => unsafe { mirror::new_ref(rt, text) },
        Ok(None) => null_mut(),
        Err(_) => {
            rt.clear_exception();
            null_mut()
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Unraisable exceptions and printing.

/// `PyErr_WriteUnraisable`: reports the pending exception to `sys.unraisablehook`.
///
/// `object` (borrowed; null for none) is the hook's object. An exception without a traceback
/// first gets an entry for the current Python frame; nothing is pending afterwards.
///
/// # Safety
/// Exported-function contract; `object` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WriteUnraisable(object: *mut PyObject) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    // SAFETY: null or a valid object (caller contract).
    let object = unsafe { value_or_none(&mut vm.rt, object) }.unwrap_or_else(|_| {
        vm.rt.clear_exception();
        Value::NONE
    });
    let _ = vm.rt.raise_value(exception);
    write_unraisable(vm, object, "");
}

/// `PyErr_FormatUnraisable`: as [`PyErr_WriteUnraisable`] without an object and with the
/// hook's `err_msg` formatted from `format` (null for none).
///
/// # Safety
/// Exported-function contract; `format` is null or a NUL-terminated format string whose
/// conversions match the variadic arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_FormatUnraisable(format: *const c_char, args: ...) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    let message = if format.is_null() {
        String::new()
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { format_string(&mut vm.rt, format, args) }.map_or_else(
            |_| {
                vm.rt.clear_exception();
                String::new()
            },
            text_of,
        )
    };
    let _ = vm.rt.raise_value(exception);
    write_unraisable(vm, Value::NONE, &message);
}

/// CPython's `handle_system_exit`: when a `SystemExit` is pending, finalizes and exits the
/// process with its status (`None` → 0, an int → that int, anything else printed to
/// `sys.stderr` → 1).
fn handle_system_exit(vm: &mut VmThread) {
    if !vm.rt.pending_matches(Exc::SystemExit) {
        return;
    }
    let exception = vm.rt.take_exception();
    let code = get_attr_opt(&mut vm.rt, exception, "code").map_or_else(
        |_| {
            vm.rt.clear_exception();
            Value::NONE
        },
        |code| code.unwrap_or(Value::NONE),
    );
    let status = if code.is_none() {
        0
    } else if let Some(number) = objects::int::to_i64(code) {
        // Only the low byte reaches the parent process, as with CPython's `exit((int)code)`.
        i32::try_from(number & 0xFF).unwrap_or(0)
    } else {
        let text = repr::to_str(&mut vm.rt, code).map_or_else(
            |_| {
                vm.rt.clear_exception();
                String::new()
            },
            text_of,
        );
        vm::traceback::write_to_sys_stderr(vm, &format!("{text}\n"));
        1
    };
    vm.run_exit_hooks();
    std::process::exit(status);
}

/// Writes `exception` as the default `sys.excepthook` renders it to `sys.stderr`.
fn display(vm: &mut VmThread, exception: Value) {
    let text = vm::traceback::format_exception(vm, exception);
    vm::traceback::write_to_sys_stderr(vm, &text);
}

/// CPython's `_PyErr_PrintEx`: reports the pending exception through `sys.excepthook`
/// (setting `sys.last_exc`, `last_type`, `last_value`, `last_traceback` when asked); a pending
/// `SystemExit` exits the process.
fn print_ex(vm: &mut VmThread, set_sys_last_vars: bool) {
    handle_system_exit(vm);
    if !vm.rt.is_pending() {
        return;
    }
    let exception = vm.rt.take_exception();
    let class = vm.rt.type_of(exception).value(&vm.rt);
    let traceback = traceback_of(exception);
    if set_sys_last_vars {
        set_sys_attr(vm, "last_exc", exception);
        set_sys_attr(vm, "last_type", class);
        set_sys_attr(vm, "last_value", exception);
        set_sys_attr(vm, "last_traceback", traceback);
    }
    let hook = sys_attr(vm, "excepthook");
    if vm
        .audit(
            "sys.excepthook",
            &[hook.unwrap_or(Value::NONE), class, exception, traceback],
        )
        .is_err()
    {
        if vm.rt.catch(Exc::RuntimeError) {
            return;
        }
        write_unraisable(vm, Value::NONE, "Exception ignored in audit hook");
    }
    let Some(hook) = hook else {
        display(vm, exception);
        vm::traceback::write_to_sys_stderr(vm, "lost sys.excepthook\n");
        return;
    };
    if call::call(
        &mut vm.rt,
        hook,
        &[class, exception, traceback],
        Value::NONE,
    )
    .is_err()
    {
        handle_system_exit(vm);
        let failure = vm.rt.take_exception();
        vm::traceback::write_to_sys_stderr(vm, "Error in sys.excepthook:\n");
        display(vm, failure);
        vm::traceback::write_to_sys_stderr(vm, "\nOriginal exception was:\n");
        display(vm, exception);
    }
}

/// `PyErr_Print`: `PyErr_PrintEx(1)`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Print() {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_PrintEx(1) };
}

/// `PyErr_PrintEx`: prints the pending exception through `sys.excepthook` and clears it;
/// nonzero `set_sys_last_vars` also stores it in `sys.last_exc` and the legacy `sys.last_*`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_PrintEx(set_sys_last_vars: c_int) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    print_ex(vm, set_sys_last_vars != 0);
}

/// `PyErr_Display`: writes `value` (borrowed) with its chain to `sys.stderr`.
///
/// The output is the default excepthook's; a traceback given here is attached when the
/// exception has none. The class argument is unused, as in CPython.
///
/// # Safety
/// Exported-function contract; `value` is a valid object, `traceback` null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Display(
    exception: *mut PyObject,
    value: *mut PyObject,
    traceback: *mut PyObject,
) {
    let _ = exception;
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let pending = vm.rt.take_exception();
    // SAFETY: valid objects or null (caller contract).
    let converted = unsafe {
        (
            value_or_none(&mut vm.rt, value),
            value_or_none(&mut vm.rt, traceback),
        )
    };
    if let (Ok(value), Ok(traceback)) = converted
        && !value.is_none()
    {
        let rt = &mut vm.rt;
        if is_exception_instance(rt, value)
            && !traceback.is_none()
            && traceback_of(value).is_none()
            && set_field(rt, value, Name::Traceback, traceback).is_err()
        {
            rt.clear_exception();
        }
        match sys_attr(vm, "stderr") {
            Some(file) if file.is_none() => {}
            _ => display(vm, value),
        }
    }
    vm.rt.clear_exception();
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
}

/// `PyErr_DisplayException`: `PyErr_Display(NULL, exception, NULL)`.
///
/// # Safety
/// Exported-function contract; `exception` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_DisplayException(exception: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_Display(null_mut(), exception, null_mut()) };
}

// ---------------------------------------------------------------------------------------------
// Signals.

/// `PyErr_CheckSignals`: runs pending signal handlers (and the other safe-point work the
/// evaluation loop does); -1 with the exception a handler raised.
///
/// On a thread with a pending `_x2.interrupt` that is `KeyboardInterrupt`, the request
/// consumed (ADR 0209).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_CheckSignals() -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if vm.has_pending_interrupt() {
        vm.rt.thread().request_poll(abi::Thread::POLL_ASYNC_EXC);
    }
    mirror::ret_int(vm.service_poll())
}

/// `PyErr_SetInterrupt`: simulates `SIGINT` (`PyErr_SetInterruptEx(SIGINT)`).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetInterrupt() {
    // SAFETY: forwarded caller contract.
    let _ = unsafe { PyErr_SetInterruptEx(SIGINT) };
}

/// `PyErr_SetInterruptEx`: schedules the Python handler of `signum` for the next safe point.
///
/// Uses the `signal` module's scheduling ([`vm::VmThread::schedule_interrupt`]: the handler
/// runs at the next safe point or `PyErr_CheckSignals`); ignored or default dispositions do
/// nothing. Returns -1 for an invalid signal number (no exception), 0 otherwise.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_SetInterruptEx(signum: c_int) -> c_int {
    if !(1..NSIG).contains(&signum) {
        return -1;
    }
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let pending = vm.rt.take_exception();
    if vm.schedule_interrupt(signum).is_err() {
        vm.rt.clear_exception();
    }
    if !pending.is_none() {
        let _ = vm.rt.raise_value(pending);
    }
    0
}

// ---------------------------------------------------------------------------------------------
// Chaining.

/// `_PyErr_ChainExceptions1`: with an exception pending, sets `exception` (stolen) as its
/// `__context__`; otherwise makes `exception` pending. Null does nothing.
///
/// # Safety
/// Exported-function contract; `exception` is null or an exception instance the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyErr_ChainExceptions1(exception: *mut PyObject) {
    if exception.is_null() {
        return;
    }
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.is_pending() {
        // SAFETY: forwarded caller contract.
        unsafe { PyErr_SetRaisedException(exception) };
        return;
    }
    let current = vm.rt.take_exception();
    // SAFETY: a valid object the caller owns.
    let context = unsafe { mirror::steal(&mut vm.rt, exception) };
    let chained =
        context.and_then(|context| set_field(&mut vm.rt, current, Name::Context, context));
    if chained.is_err() {
        vm.rt.clear_exception();
    }
    restore_instance(vm, current);
}

/// The dict CPython's `PyErr_NewException` stores `__module__` into, checked as `PyDict_Check`.
pub(crate) fn as_dict(value: Value) -> Option<Gc<Dict>> {
    Gc::<Dict>::downcast(value)
}

/// `dict[key] = value` with a static key.
pub(crate) fn dict_set(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: &'static str,
    value: Value,
) -> PyResult<()> {
    let key = intern::intern_static(rt, key)?;
    dict::setitem(rt, target, key, value)
}

/// `key in dict` with a static key.
pub(crate) fn dict_has(rt: &mut Rt, target: Gc<Dict>, key: &'static str) -> PyResult<bool> {
    let key = intern::intern_static(rt, key)?;
    dict::contains(rt, target, key)
}

/// A `Py_ssize_t` from an int value (index semantics, `OverflowError` when out of range).
pub(crate) fn ssize_of(rt: &mut Rt, value: Value) -> PyResult<Py_ssize_t> {
    objects::number::index_isize(rt, value, Some(Exc::OverflowError))
}
