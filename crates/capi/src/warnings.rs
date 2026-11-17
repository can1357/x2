//! Warnings from C (`warnings.h`): `PyErr_WarnEx` and its formatting, explicit-location and
//! resource-warning variants.
//!
//! Stack-level warnings go through the interpreter's warnings machinery (`VmThread::warn`,
//! `warn_with_source`), where stack level 1 is the innermost Python frame, i.e. the code that
//! called the C function, as in CPython; explicit-location warnings call
//! `warnings.warn_explicit`. Each function returns 0, or -1 when a filter turned the warning
//! into an exception (which is then pending).

use core::ffi::{VaList, c_char, c_int};

use abi::Value;
use objects::{BuiltinType, PyResult, call, intern, tuple};
use vm::VmThread;

use crate::errors::{format_string, fs_str, get_attr, text_of, utf8_str, value_or_none};
use crate::ffi::{Py_ssize_t, PyObject};
use crate::mirror;

/// The category to use: `RuntimeWarning` for null, as in CPython.
///
/// # Safety
/// After init; `category` is null or a valid object.
unsafe fn category_of(vm: &mut VmThread, category: *mut PyObject) -> PyResult<Value> {
    if category.is_null() {
        return Ok(vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt));
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::value(&mut vm.rt, category) }
}

/// CPython's `warn_unicode`: issues `message` (a str) of `category` at `stack_level` (levels
/// below 1 count as 1), with `source` (or `None`).
fn warn_value(
    vm: &mut VmThread,
    category: Value,
    message: Value,
    stack_level: Py_ssize_t,
    source: Value,
) -> PyResult<()> {
    let text = text_of(message);
    let level = usize::try_from(stack_level.max(1)).unwrap_or(1);
    if source.is_none() {
        vm.warn(category, &text, level)
    } else {
        vm.warn_with_source(category, &text, level, source)
    }
}

/// CPython's `PyErr_WarnExplicitObject`: `warnings.warn_explicit(message, category, filename,
/// lineno, module, registry)`.
fn warn_explicit(
    vm: &mut VmThread,
    category: Value,
    message: Value,
    filename: Value,
    lineno: c_int,
    module: Value,
    registry: Value,
) -> PyResult<()> {
    let rt = &mut vm.rt;
    let warnings = rt.import_module("warnings")?;
    let function = get_attr(rt, warnings, "warn_explicit")?;
    let lineno = Value::int(i64::from(lineno)).unwrap_or(Value::NONE);
    // An explicit `module=None` silences the warning in `warnings.warn_explicit`; a null C
    // module means "derive it from the filename", which is the omitted argument.
    let keyword = intern::intern_static(rt, "registry")?;
    let kwnames = if registry.is_none() {
        Value::NONE
    } else {
        tuple::from_slice(rt, &[keyword])?
    };
    let mut args = [
        message,
        category,
        filename,
        lineno,
        Value::NONE,
        Value::NONE,
    ];
    let mut count = 4;
    for extra in [module, registry] {
        if !extra.is_none() {
            args[count] = extra;
            count += 1;
        }
    }
    call::call(rt, function, &args[..count], kwnames).map(drop)
}

/// `PyErr_WarnEx`: issues the UTF-8 `message` of `category` (null → `RuntimeWarning`) at
/// `stack_level`; 0, or -1 when the warning became an exception.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `category` is null or a valid
/// object, `message` a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WarnEx(
    category: *mut PyObject,
    message: *const c_char,
    stack_level: Py_ssize_t,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let converted = unsafe { (category_of(vm, category), utf8_str(&mut vm.rt, message)) };
    let (Ok(category), Ok(message)) = converted else {
        return -1;
    };
    mirror::ret_int(warn_value(vm, category, message, stack_level, Value::NONE))
}

/// `PyErr_WarnFormat`: [`PyErr_WarnEx`] with a `PyUnicode_FromFormat` message.
///
/// # Safety
/// Exported-function contract; `category` is null or a valid object, `format` a NUL-terminated
/// format string whose conversions match the variadic arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WarnFormat(
    category: *mut PyObject,
    stack_level: Py_ssize_t,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let Ok(category) = (unsafe { category_of(vm, category) }) else {
        return -1;
    };
    // SAFETY: forwarded caller contract.
    unsafe { warn_formatted(vm, category, stack_level, format, args, Value::NONE) }
}

/// `PyErr_ResourceWarning`: a `ResourceWarning` formatted from `format`, with `source`
/// (borrowed) as the warning's source object.
///
/// # Safety
/// Exported-function contract; `source` is null or a valid object, `format` a NUL-terminated
/// format string whose conversions match the variadic arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_ResourceWarning(
    source: *mut PyObject,
    stack_level: Py_ssize_t,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: null or a valid object (caller contract).
    let Ok(source) = (unsafe { value_or_none(&mut vm.rt, source) }) else {
        return -1;
    };
    let category = vm.rt.ty(BuiltinType::ResourceWarning).value(&vm.rt);
    // SAFETY: forwarded caller contract.
    unsafe { warn_formatted(vm, category, stack_level, format, args, source) }
}

/// The shared body of the formatting stack-level warnings.
///
/// # Safety
/// After init; `format` is a NUL-terminated format string matching `args`.
unsafe fn warn_formatted(
    vm: &mut VmThread,
    category: Value,
    stack_level: Py_ssize_t,
    format: *const c_char,
    args: VaList<'_>,
    source: Value,
) -> c_int {
    // SAFETY: forwarded caller contract.
    let Ok(message) = (unsafe { format_string(&mut vm.rt, format, args) }) else {
        return -1;
    };
    mirror::ret_int(warn_value(vm, category, message, stack_level, source))
}

/// `PyErr_WarnExplicit`: a warning at an explicit location.
///
/// `message` and `module` are UTF-8 (module null → derived from the filename), `filename` is
/// decoded from the filesystem encoding, `registry` is the `__warningregistry__` dict to use
/// (null for none).
///
/// # Safety
/// Exported-function contract; the strings are null or NUL-terminated, `category` and
/// `registry` null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WarnExplicit(
    category: *mut PyObject,
    message: *const c_char,
    filename: *const c_char,
    lineno: c_int,
    module: *const c_char,
    registry: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let converted = unsafe {
        (
            category_of(vm, category),
            utf8_str(&mut vm.rt, message),
            fs_str(&mut vm.rt, filename),
            utf8_str(&mut vm.rt, module),
            value_or_none(&mut vm.rt, registry),
        )
    };
    let (Ok(category), Ok(message), Ok(filename), Ok(module), Ok(registry)) = converted else {
        return -1;
    };
    mirror::ret_int(warn_explicit(
        vm, category, message, filename, lineno, module, registry,
    ))
}

/// `PyErr_WarnExplicitObject`: [`PyErr_WarnExplicit`] with objects (all borrowed; `module`
/// and `registry` may be null).
///
/// # Safety
/// Exported-function contract; the arguments are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WarnExplicitObject(
    category: *mut PyObject,
    message: *mut PyObject,
    filename: *mut PyObject,
    lineno: c_int,
    module: *mut PyObject,
    registry: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let converted = unsafe {
        (
            category_of(vm, category),
            value_or_none(&mut vm.rt, message),
            value_or_none(&mut vm.rt, filename),
            value_or_none(&mut vm.rt, module),
            value_or_none(&mut vm.rt, registry),
        )
    };
    let (Ok(category), Ok(message), Ok(filename), Ok(module), Ok(registry)) = converted else {
        return -1;
    };
    mirror::ret_int(warn_explicit(
        vm, category, message, filename, lineno, module, registry,
    ))
}

/// `PyErr_WarnExplicitFormat`: [`PyErr_WarnExplicit`] with a `PyUnicode_FromFormat` message.
///
/// # Safety
/// Exported-function contract; as for [`PyErr_WarnExplicit`], and `format` is a NUL-terminated
/// format string whose conversions match the variadic arguments.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_WarnExplicitFormat(
    category: *mut PyObject,
    filename: *const c_char,
    lineno: c_int,
    module: *const c_char,
    registry: *mut PyObject,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: forwarded caller contract.
    let converted = unsafe {
        (
            category_of(vm, category),
            fs_str(&mut vm.rt, filename),
            utf8_str(&mut vm.rt, module),
            value_or_none(&mut vm.rt, registry),
        )
    };
    let (Ok(category), Ok(filename), Ok(module), Ok(registry)) = converted else {
        return -1;
    };
    // SAFETY: forwarded caller contract.
    let Ok(message) = (unsafe { format_string(&mut vm.rt, format, args) }) else {
        return -1;
    };
    mirror::ret_int(warn_explicit(
        vm, category, message, filename, lineno, module, registry,
    ))
}
