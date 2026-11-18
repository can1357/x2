//! `Py_BuildValue` and the calls that take a build format or `NULL`-terminated arguments.
//!
//! A port of CPython 3.15.2's `modsupport.c` (`do_mkvalue` and friends) and the variadic half
//! of `call.c`: every unit returns a new C reference, containers are built from the x2
//! values of their items while the item references are still held (so the items stay alive
//! through the container's allocation, G1), and a failure part-way through still consumes
//! the remaining variadic arguments so `N` references are released (`do_ignore`).

use core::ffi::{VaList, c_char, c_int, c_long, c_longlong, c_uint, c_ulong, c_ulonglong, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, attribute, bytes, complex, dict, int, intern, list, string};

use crate::ffi::{Py_TPFLAGS_TUPLE_SUBCLASS, Py_complex, Py_ssize_t, PyObject};
use crate::format::c_bytes;
use crate::{CallScope, mirror, refcnt, statics};

/// An `O&` converter of `Py_BuildValue`: `PyObject *f(void *)`.
type BuildConverter = unsafe extern "C" fn(*mut c_void) -> *mut PyObject;

/// A cursor over a NUL-terminated build format.
struct Format<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Format<'_> {
    /// The byte at the cursor plus `ahead` (0 past the end, like the C terminator).
    fn peek(&self, ahead: usize) -> u8 {
        self.bytes.get(self.at + ahead).copied().unwrap_or(0)
    }
}

/// `countformat`: the number of top-level items before `end` (`SystemError` when a paren
/// is not closed).
fn count_format(rt: &mut Rt, format: &Format<'_>, end: u8) -> PyResult<usize> {
    let mut count = 0;
    let mut level = 0isize;
    let mut at = format.at;
    loop {
        let byte = format.bytes.get(at).copied().unwrap_or(0);
        if level <= 0 && byte == end {
            return Ok(count);
        }
        match byte {
            0 => return Err(rt.raise(Exc::SystemError, "unmatched paren in format")),
            b'(' | b'[' | b'{' => {
                if level == 0 {
                    count += 1;
                }
                level += 1;
            }
            b')' | b']' | b'}' => level -= 1,
            b'#' | b'&' | b',' | b':' | b' ' | b'\t' => {}
            _ => {
                if level == 0 {
                    count += 1;
                }
            }
        }
        at += 1;
    }
}

/// `check_end`: skips separators up to `end` (and past it unless it is the terminator).
fn check_end(rt: &mut Rt, format: &mut Format<'_>, end: u8) -> bool {
    while format.peek(0) != end {
        if !matches!(format.peek(0), b' ' | b'\t' | b',' | b':') {
            let _ = rt.raise(Exc::SystemError, "Unmatched paren in format");
            return false;
        }
        format.at += 1;
    }
    if end != 0 {
        format.at += 1;
    }
    true
}

/// Releases the new references in `items`.
///
/// # Safety
/// Every pointer is a new reference owned by the caller.
unsafe fn release_all(items: &[*mut PyObject]) {
    for &item in items {
        // SAFETY: owned reference (caller contract).
        unsafe { refcnt::decref(item) };
    }
}

/// `do_ignore`: consumes `n` more items (releasing what they build) with the current
/// exception preserved, then skips to `end`.
///
/// # Safety
/// As for [`make_value`].
unsafe fn ignore(rt: &mut Rt, format: &mut Format<'_>, args: &mut VaList<'_>, end: u8, n: usize) {
    for _ in 0..n {
        let saved = rt.take_exception();
        // SAFETY: forwarded caller contract.
        let item = unsafe { make_value(rt, format, args) };
        rt.clear_exception();
        if !saved.is_none() {
            let _ = rt.raise_value(saved);
        }
        if !item.is_null() {
            // SAFETY: a new reference built above.
            unsafe { refcnt::decref(item) };
        }
    }
    check_end(rt, format, end);
}

/// `do_mkstack`: `n` new references, or `None` after releasing what was built.
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_stack(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
) -> Option<Vec<*mut PyObject>> {
    let mut items = Vec::with_capacity(n);
    for index in 0..n {
        // SAFETY: forwarded caller contract.
        let item = unsafe { make_value(rt, format, args) };
        if item.is_null() {
            // SAFETY: forwarded caller contract; `items` holds owned references.
            unsafe {
                ignore(rt, format, args, end, n - index - 1);
                release_all(&items);
            }
            return None;
        }
        items.push(item);
    }
    if !check_end(rt, format, end) {
        // SAFETY: owned references.
        unsafe { release_all(&items) };
        return None;
    }
    Some(items)
}

/// The x2 values of the held references in `items` (borrowed: the references keep them
/// alive while the caller builds a container from them).
///
/// # Safety
/// After [`crate::init`]; every pointer is a valid object.
unsafe fn values_of(rt: &mut Rt, items: &[*mut PyObject]) -> PyResult<Vec<Value>> {
    let mut values = Vec::with_capacity(items.len());
    for &item in items {
        // SAFETY: valid object (caller contract).
        values.push(unsafe { mirror::value(rt, item) }?);
    }
    Ok(values)
}

/// `do_mktuple` / `do_mklist`: a tuple or list of `n` items.
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_sequence(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
    is_list: bool,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let Some(items) = (unsafe { make_stack(rt, format, args, end, n) }) else {
        return null_mut();
    };
    let built = if is_list {
        // SAFETY: the items are valid objects we hold.
        let result =
            unsafe { values_of(rt, &items) }.and_then(|values| list::from_slice(rt, &values));
        // SAFETY: after init; the list (if built) holds the items now.
        unsafe { mirror::ret(rt, result) }
    } else {
        // A C-primary tuple, as CPython's `PyTuple_New`: one dropped in C frees its items at
        // once (a bound x2 tuple kept them counted, so rooted, until a collection swept it).
        // SAFETY: after init; the items are valid objects we hold.
        unsafe { crate::tuple::from_borrowed(rt, &items) }
    };
    // SAFETY: owned references.
    unsafe { release_all(&items) };
    built
}

/// `do_mkdict`: a dict of `n / 2` pairs (`SystemError` for an odd count).
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_dict(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
) -> *mut PyObject {
    if n % 2 != 0 {
        let _ = rt.raise(Exc::SystemError, "Bad dict format");
        // SAFETY: forwarded caller contract.
        unsafe { ignore(rt, format, args, end, n) };
        return null_mut();
    }
    let Ok(mapping) = dict::new(rt) else {
        // SAFETY: forwarded caller contract.
        unsafe { ignore(rt, format, args, end, n) };
        return null_mut();
    };
    let entries = Gc::<dict::Dict>::downcast(mapping)
        .unwrap_or_else(|| crate::fatal("dict::new made a non-dict"));
    let mut index = 0;
    while index < n {
        // SAFETY: forwarded caller contract.
        let key = unsafe { make_value(rt, format, args) };
        if key.is_null() {
            // SAFETY: forwarded caller contract.
            unsafe { ignore(rt, format, args, end, n - index - 1) };
            return null_mut();
        }
        // SAFETY: forwarded caller contract.
        let value = unsafe { make_value(rt, format, args) };
        let stored = !value.is_null()
            // SAFETY: both are valid objects we hold.
            && unsafe { store_pair(rt, entries, key, value) }.is_ok();
        // SAFETY: owned references (the dict holds the x2 values now).
        unsafe {
            refcnt::decref(key);
            refcnt::xdecref(value);
        }
        if !stored {
            // SAFETY: forwarded caller contract.
            unsafe { ignore(rt, format, args, end, n - index - 2) };
            return null_mut();
        }
        index += 2;
    }
    if !check_end(rt, format, end) {
        return null_mut();
    }
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, mapping) }
}

/// `PyDict_SetItem(d, key, value)` on the x2 dict being built.
///
/// # Safety
/// After [`crate::init`]; `key` and `value` are valid objects.
unsafe fn store_pair(
    rt: &mut Rt,
    entries: Gc<dict::Dict>,
    key: *mut PyObject,
    value: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: valid objects (caller contract).
    let key = unsafe { mirror::value(rt, key) }?;
    // SAFETY: as above.
    let value = unsafe { mirror::value(rt, value) }?;
    dict::setitem(rt, entries, key, value)
}

/// A new reference to an x2 result (null with the exception on `Err`).
///
/// # Safety
/// After [`crate::init`].
unsafe fn object(rt: &mut Rt, result: PyResult<Value>) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyUnicode_FromStringAndSize` (strict UTF-8) of `data`.
fn text_object(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    if let Ok(text) = core::str::from_utf8(data) {
        string::from_str(rt, text)
    } else {
        let encoding = intern::intern_static(rt, "utf-8")?;
        bytes::decode_builtin(rt, data, encoding, Value::MISSING)
    }
}

/// Reads the optional `#` length of `s`, `z`, `y` and `u` units.
///
/// # Safety
/// The variadic arguments match the format.
unsafe fn hash_length(format: &mut Format<'_>, args: &mut VaList<'_>) -> isize {
    if format.peek(0) == b'#' {
        format.at += 1;
        // SAFETY: a `#` unit is followed by a `Py_ssize_t` (caller contract; LP64 long).
        unsafe { args.next_arg::<c_long>() as isize }
    } else {
        -1
    }
}

/// `do_mkvalue`: a new reference built from the next unit, or null with an exception.
///
/// # Safety
/// After [`crate::init`]; the variadic arguments match the format's units with the C types
/// CPython documents.
unsafe fn make_value(rt: &mut Rt, format: &mut Format<'_>, args: &mut VaList<'_>) -> *mut PyObject {
    loop {
        let unit = format.peek(0);
        format.at += 1;
        // SAFETY: in every arm, the unit reads the argument type CPython reads for it and
        // dereferences only the pointers the caller passed for it (caller contract).
        unsafe {
            match unit {
                b'(' => {
                    let Ok(n) = count_format(rt, format, b')') else {
                        return null_mut();
                    };
                    return make_sequence(rt, format, args, b')', n, false);
                }
                b'[' => {
                    let Ok(n) = count_format(rt, format, b']') else {
                        return null_mut();
                    };
                    return make_sequence(rt, format, args, b']', n, true);
                }
                b'{' => {
                    let Ok(n) = count_format(rt, format, b'}') else {
                        return null_mut();
                    };
                    return make_dict(rt, format, args, b'}', n);
                }
                b'b' | b'B' | b'h' | b'i' => {
                    let value = args.next_arg::<c_int>();
                    let built = int::from_i64(rt, i64::from(value));
                    return object(rt, built);
                }
                b'H' | b'I' => {
                    let value = args.next_arg::<c_uint>();
                    let built = int::from_i64(rt, i64::from(value));
                    return object(rt, built);
                }
                b'n' | b'l' => {
                    let value = args.next_arg::<c_long>();
                    let built = int::from_i64(rt, value);
                    return object(rt, built);
                }
                b'k' => {
                    let value = args.next_arg::<c_ulong>();
                    let built = int::from_i128(rt, i128::from(value));
                    return object(rt, built);
                }
                b'L' => {
                    let value = args.next_arg::<c_longlong>();
                    let built = int::from_i64(rt, value);
                    return object(rt, built);
                }
                b'K' => {
                    let value = args.next_arg::<c_ulonglong>();
                    let built = int::from_i128(rt, i128::from(value));
                    return object(rt, built);
                }
                b'u' => {
                    let units = args.next_arg::<*const i32>();
                    let length = hash_length(format, args);
                    if units.is_null() {
                        return statics::none();
                    }
                    let mut count = usize::try_from(length).unwrap_or(0);
                    if length < 0 {
                        while *units.add(count) != 0 {
                            count += 1;
                        }
                    }
                    let units = core::slice::from_raw_parts(units, count);
                    let mut points = Vec::with_capacity(units.len());
                    for &unit in units {
                        let point = unit as u32;
                        if point > 0x10_FFFF {
                            let _ = rt.raise(
                                Exc::ValueError,
                                format_args!(
                                    "character U+{point:x} is not in range [U+0000; U+10ffff]"
                                ),
                            );
                            return null_mut();
                        }
                        points.push(point);
                    }
                    let built = string::from_code_points(rt, &points);
                    return object(rt, built);
                }
                b'f' | b'd' => {
                    let value = args.next_arg::<f64>();
                    return object(rt, Ok(Value::from_f64(value)));
                }
                b'D' => {
                    let pointer = args.next_arg::<*const Py_complex>();
                    let (real, imag) = ((*pointer).real, (*pointer).imag);
                    let built = complex::new(rt, real, imag);
                    return object(rt, built);
                }
                b'c' => {
                    let value = args.next_arg::<c_int>();
                    let built = bytes::from_bytes(rt, &[value as u8]);
                    return object(rt, built);
                }
                b'C' => {
                    let value = args.next_arg::<c_int>();
                    let Some(point) = u32::try_from(value)
                        .ok()
                        .filter(|&point| point <= 0x10_FFFF)
                    else {
                        let _ = rt.raise(Exc::ValueError, "chr() arg not in range(0x110000)");
                        return null_mut();
                    };
                    let built = string::from_code_points(rt, &[point]);
                    return object(rt, built);
                }
                b'p' => {
                    let value = args.next_arg::<c_int>();
                    return object(rt, Ok(Value::from_bool(value != 0)));
                }
                b's' | b'z' | b'U' | b'y' => {
                    let text = args.next_arg::<*const c_char>();
                    let length = hash_length(format, args);
                    if text.is_null() {
                        return statics::none();
                    }
                    let data: &[u8] = if length < 0 {
                        c_bytes(text)
                    } else {
                        core::slice::from_raw_parts(text.cast(), length as usize)
                    };
                    let result = if unit == b'y' {
                        bytes::from_bytes(rt, data)
                    } else {
                        text_object(rt, data)
                    };
                    return object(rt, result);
                }
                b'N' | b'S' | b'O' => {
                    if format.peek(0) == b'&' {
                        let converter = args.next_arg::<*const c_void>();
                        let argument = args.next_arg::<*mut c_void>();
                        format.at += 1;
                        let converter: Option<BuildConverter> = core::mem::transmute(converter);
                        let Some(converter) = converter else {
                            let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
                            return null_mut();
                        };
                        let scope = CallScope::enter(rt);
                        let result = converter(argument);
                        drop(scope);
                        return result;
                    }
                    let value = args.next_arg::<*mut PyObject>();
                    if !value.is_null() {
                        if unit != b'N' {
                            refcnt::incref(value);
                        }
                    } else if !rt.is_pending() {
                        let _ = rt.raise(Exc::SystemError, "NULL object passed to Py_BuildValue");
                    }
                    return value;
                }
                b':' | b',' | b' ' | b'\t' => {}
                _ => {
                    let _ = rt.raise(Exc::SystemError, "bad format char passed to Py_BuildValue");
                    return null_mut();
                }
            }
        }
    }
}

/// `va_build_value`: None, the single value, or a tuple of the top-level units.
///
/// # Safety
/// After [`crate::init`]; `format` is valid and `args` matches it.
unsafe fn build_value(rt: &mut Rt, format: *const c_char, mut args: VaList<'_>) -> *mut PyObject {
    // SAFETY: valid NUL-terminated format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    let mut cursor = Format { bytes, at: 0 };
    let Ok(n) = count_format(rt, &cursor, 0) else {
        return null_mut();
    };
    match n {
        0 => statics::none(),
        // SAFETY: forwarded caller contract.
        1 => unsafe { make_value(rt, &mut cursor, &mut args) },
        // SAFETY: forwarded caller contract.
        _ => unsafe { make_sequence(rt, &mut cursor, &mut args, 0, n, false) },
    }
}

/// `_Py_VaBuildStack`: the new references a call format builds (`None` on error).
///
/// # Safety
/// As for [`build_value`].
unsafe fn build_stack(
    rt: &mut Rt,
    format: *const c_char,
    mut args: VaList<'_>,
) -> Option<Vec<*mut PyObject>> {
    // SAFETY: valid NUL-terminated format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    let mut cursor = Format { bytes, at: 0 };
    let n = count_format(rt, &cursor, 0).ok()?;
    // SAFETY: forwarded caller contract.
    unsafe { make_stack(rt, &mut cursor, &mut args, 0, n) }
}

/// `Py_BuildValue`: a new object built from `format` and the variadic arguments; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_BuildValue(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract).
    unsafe { build_value(rt, format, args) }
}

/// `_Py_BuildValue_SizeT`: `Py_BuildValue` (the stable-ABI alias; `#` lengths are `Py_ssize_t`).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_BuildValue_SizeT(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract).
    unsafe { build_value(rt, format, args) }
}

/// `Py_VaBuildValue`: `Py_BuildValue` over a copy of `va` (the caller's list is not advanced).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_VaBuildValue(format: *const c_char, va: VaList<'_>) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract); `clone` is `va_copy`.
    unsafe { build_value(rt, format, va.clone()) }
}

/// `_Py_VaBuildValue_SizeT`: `Py_VaBuildValue` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_VaBuildValue_SizeT(
    format: *const c_char,
    va: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: forwarded C caller contract.
    unsafe { Py_VaBuildValue(format, va) }
}

/// `PyTuple_Pack`: a new tuple of the `n` borrowed objects that follow; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_Pack(n: Py_ssize_t, mut args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let count = usize::try_from(n).unwrap_or(0);
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        // SAFETY: `n` object pointers follow (C caller contract).
        items.push(unsafe { args.next_arg::<*mut PyObject>() });
    }
    // SAFETY: after init; the items are borrowed from the caller.
    unsafe { crate::tuple::from_borrowed(rt, &items) }
}

/// `null_error`: NULL with `SystemError("null argument to internal routine")` unless an
/// exception is already pending.
fn null_error(rt: &mut Rt) -> *mut PyObject {
    if !rt.is_pending() {
        let _ = rt.raise(Exc::SystemError, "null argument to internal routine");
    }
    null_mut()
}

/// Calls `callable` with the borrowed `items` through the C API call core (C types called
/// from C run `tp_new`/`tp_init` C-side); a new reference to the result, or NULL.
///
/// # Safety
/// After [`crate::init`]; `callable` and `items` are valid objects the caller holds.
unsafe fn call_with(
    rt: &mut Rt,
    callable: *mut PyObject,
    items: &[*mut PyObject],
) -> *mut PyObject {
    // SAFETY: valid objects (caller contract).
    unsafe { crate::call::call_ops(rt, callable, items, null_mut()) }
}

/// `_PyObject_CallFunctionVa`: calls `callable` with the arguments `format` builds; a single
/// tuple argument is unpacked (`"O"` with a tuple, `"(OOO)"`).
///
/// # Safety
/// After [`crate::init`]; `callable` is null or valid, `format` null or valid and `args`
/// matches it.
unsafe fn call_function_va(
    rt: &mut Rt,
    callable: *mut PyObject,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    if callable.is_null() {
        return null_error(rt);
    }
    // SAFETY: null or a valid NUL-terminated format (caller contract).
    if format.is_null() || unsafe { *format } == 0 {
        // SAFETY: valid callable (caller contract).
        return unsafe { call_with(rt, callable, &[]) };
    }
    // SAFETY: forwarded caller contract.
    let Some(stack) = (unsafe { build_stack(rt, format, args) }) else {
        return null_mut();
    };
    // SAFETY: `stack` holds valid objects.
    let single_tuple = stack.len() == 1
        && unsafe { (*(*stack[0]).ob_type).tp_flags } & Py_TPFLAGS_TUPLE_SUBCLASS != 0;
    let result = if single_tuple {
        let scope = CallScope::enter(rt);
        // SAFETY: valid callable and the tuple we hold (`PyObject_Call(callable, tuple, NULL)`).
        let result = unsafe { crate::call::PyObject_Call(callable, stack[0], null_mut()) };
        drop(scope);
        result
    } else {
        // SAFETY: valid objects we hold.
        unsafe { call_with(rt, callable, &stack) }
    };
    // SAFETY: owned references.
    unsafe { release_all(&stack) };
    result
}

/// `PyObject_CallFunction`: calls `callable` with the arguments built from `format`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFunction(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `PyEval_CallFunction`: `PyObject_CallFunction` (kept for the stable ABI).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_CallFunction(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `_PyObject_CallFunction_SizeT`: `PyObject_CallFunction` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallFunction_SizeT(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `callmethod`: `TypeError` unless the attribute is callable, then the format call.
///
/// # Safety
/// As for [`call_function_va`]; `callable` is a valid object the caller holds.
unsafe fn call_method_va(
    rt: &mut Rt,
    callable: *mut PyObject,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    let callable_ok = match unsafe { mirror::value(rt, callable) } {
        Ok(value) => is_callable(rt, value),
        Err(_) => return null_mut(),
    };
    if !callable_ok {
        // SAFETY: a valid object has a valid type with a NUL-terminated name.
        let name = unsafe { crate::format::c_text((*(*callable).ob_type).tp_name, Some(200)) };
        let _ = rt.raise(
            Exc::TypeError,
            format!("attribute of type '{name}' is not callable"),
        );
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `PyCallable_Check` on an x2 value.
fn is_callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(objects::Slot::Call).is_some()
}

/// A new reference to `getattr(obj, name)`, `name` being a UTF-8 C string.
///
/// # Safety
/// After [`crate::init`]; `obj` is valid and `name` a valid NUL-terminated string.
unsafe fn get_attr_string(rt: &mut Rt, obj: *mut PyObject, name: *const c_char) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, obj) }.and_then(|target| {
        // SAFETY: valid NUL-terminated string (caller contract).
        let key = text_object(rt, unsafe { c_bytes(name) })?;
        attribute::getattr(rt, target, key)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The shared body of `PyObject_CallMethod` and its aliases.
///
/// # Safety
/// As for [`call_function_va`]; `obj` and `name` are null or valid.
unsafe fn call_method_named(
    rt: &mut Rt,
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid arguments (caller contract).
    let callable = unsafe { get_attr_string(rt, obj, name) };
    if callable.is_null() {
        return null_mut();
    }
    // SAFETY: forwarded caller contract; `callable` is our new reference.
    let result = unsafe { call_method_va(rt, callable, format, args) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(callable) };
    result
}

/// `PyObject_CallMethod`: calls `obj.name` with the arguments built from `format`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallMethod(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// `PyEval_CallMethod`: `PyObject_CallMethod` (kept for the stable ABI).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_CallMethod(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// `_PyObject_CallMethod_SizeT`: `PyObject_CallMethod` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethod_SizeT(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// The name of a `_Py_Identifier` (its first field, a UTF-8 C string).
#[repr(C)]
pub struct _Py_Identifier {
    /// The identifier text.
    pub string: *const c_char,
    /// Interpreter-private index.
    pub index: Py_ssize_t,
    /// Interpreter-private one-byte lock.
    pub mutex: u8,
}

/// `_PyObject_CallMethod`: calls `getattr(obj, name)` (`name` a str object) with the format's arguments.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethod(
    obj: *mut PyObject,
    name: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects (C caller contract).
    let result = unsafe { mirror::value(rt, obj) }.and_then(|target| {
        // SAFETY: as above.
        let key = unsafe { mirror::value(rt, name) }?;
        attribute::getattr(rt, target, key)
    });
    // SAFETY: after init.
    let callable = unsafe { mirror::ret(rt, result) };
    if callable.is_null() {
        return null_mut();
    }
    // SAFETY: forwarded C caller contract; `callable` is our new reference.
    let result = unsafe { call_method_va(rt, callable, format, args) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(callable) };
    result
}

/// `_PyObject_CallMethodId`: `PyObject_CallMethod` with the name of a `_Py_Identifier`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethodId(
    obj: *mut PyObject,
    name: *mut _Py_Identifier,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if name.is_null() {
        return null_error(rt);
    }
    // SAFETY: a valid identifier (C caller contract).
    let text = unsafe { (*name).string };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, text, format, args) }
}

/// Collects the `NULL`-terminated object arguments of `args`.
///
/// # Safety
/// `args` holds object pointers ending with a null pointer.
unsafe fn collect_objects(args: &mut VaList<'_>) -> Vec<*mut PyObject> {
    let mut items = Vec::new();
    loop {
        // SAFETY: object pointers until NULL (caller contract).
        let item = unsafe { args.next_arg::<*mut PyObject>() };
        if item.is_null() {
            return items;
        }
        items.push(item);
    }
}

/// `PyObject_CallFunctionObjArgs`: calls `callable` with the borrowed objects up to NULL.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFunctionObjArgs(
    callable: *mut PyObject,
    mut args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        return null_error(rt);
    }
    // SAFETY: NULL-terminated object arguments (C caller contract).
    let items = unsafe { collect_objects(&mut args) };
    // SAFETY: valid borrowed objects.
    unsafe { call_with(rt, callable, &items) }
}

/// `PyObject_CallMethodObjArgs`: calls `obj.name` (`name` a str object) with the borrowed objects up to NULL.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallMethodObjArgs(
    obj: *mut PyObject,
    name: *mut PyObject,
    mut args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: NULL-terminated object arguments (C caller contract).
    let items = unsafe { collect_objects(&mut args) };
    // SAFETY: valid objects (C caller contract).
    unsafe { crate::call::call_method_ops(rt, obj, name, &items) }
}

//! `Py_BuildValue` and the calls that take a build format or `NULL`-terminated arguments.
//!
//! A port of CPython 3.15.2's `modsupport.c` (`do_mkvalue` and friends) and the variadic half
//! of `call.c`: every unit returns a new C reference, containers are built from the x2
//! values of their items while the item references are still held (so the items stay alive
//! through the container's allocation, G1), and a failure part-way through still consumes
//! the remaining variadic arguments so `N` references are released (`do_ignore`).

use core::ffi::{VaList, c_char, c_int, c_long, c_longlong, c_uint, c_ulong, c_ulonglong, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, attribute, bytes, complex, dict, int, intern, list, string};

use crate::ffi::{Py_TPFLAGS_TUPLE_SUBCLASS, Py_complex, Py_ssize_t, PyObject};
use crate::format::c_bytes;
use crate::{CallScope, mirror, refcnt, statics};

/// An `O&` converter of `Py_BuildValue`: `PyObject *f(void *)`.
type BuildConverter = unsafe extern "C" fn(*mut c_void) -> *mut PyObject;

/// A cursor over a NUL-terminated build format.
struct Format<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Format<'_> {
    /// The byte at the cursor plus `ahead` (0 past the end, like the C terminator).
    fn peek(&self, ahead: usize) -> u8 {
        self.bytes.get(self.at + ahead).copied().unwrap_or(0)
    }
}

/// `countformat`: the number of top-level items before `end` (`SystemError` when a paren
/// is not closed).
fn count_format(rt: &mut Rt, format: &Format<'_>, end: u8) -> PyResult<usize> {
    let mut count = 0;
    let mut level = 0isize;
    let mut at = format.at;
    loop {
        let byte = format.bytes.get(at).copied().unwrap_or(0);
        if level <= 0 && byte == end {
            return Ok(count);
        }
        match byte {
            0 => return Err(rt.raise(Exc::SystemError, "unmatched paren in format")),
            b'(' | b'[' | b'{' => {
                if level == 0 {
                    count += 1;
                }
                level += 1;
            }
            b')' | b']' | b'}' => level -= 1,
            b'#' | b'&' | b',' | b':' | b' ' | b'\t' => {}
            _ => {
                if level == 0 {
                    count += 1;
                }
            }
        }
        at += 1;
    }
}

/// `check_end`: skips separators up to `end` (and past it unless it is the terminator).
fn check_end(rt: &mut Rt, format: &mut Format<'_>, end: u8) -> bool {
    while format.peek(0) != end {
        if !matches!(format.peek(0), b' ' | b'\t' | b',' | b':') {
            let _ = rt.raise(Exc::SystemError, "Unmatched paren in format");
            return false;
        }
        format.at += 1;
    }
    if end != 0 {
        format.at += 1;
    }
    true
}

/// Releases the new references in `items`.
///
/// # Safety
/// Every pointer is a new reference owned by the caller.
unsafe fn release_all(items: &[*mut PyObject]) {
    for &item in items {
        // SAFETY: owned reference (caller contract).
        unsafe { refcnt::decref(item) };
    }
}

/// `do_ignore`: consumes `n` more items (releasing what they build) with the current
/// exception preserved, then skips to `end`.
///
/// # Safety
/// As for [`make_value`].
unsafe fn ignore(rt: &mut Rt, format: &mut Format<'_>, args: &mut VaList<'_>, end: u8, n: usize) {
    for _ in 0..n {
        let saved = rt.take_exception();
        // SAFETY: forwarded caller contract.
        let item = unsafe { make_value(rt, format, args) };
        rt.clear_exception();
        if !saved.is_none() {
            let _ = rt.raise_value(saved);
        }
        if !item.is_null() {
            // SAFETY: a new reference built above.
            unsafe { refcnt::decref(item) };
        }
    }
    check_end(rt, format, end);
}

/// `do_mkstack`: `n` new references, or `None` after releasing what was built.
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_stack(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
) -> Option<Vec<*mut PyObject>> {
    let mut items = Vec::with_capacity(n);
    for index in 0..n {
        // SAFETY: forwarded caller contract.
        let item = unsafe { make_value(rt, format, args) };
        if item.is_null() {
            // SAFETY: forwarded caller contract; `items` holds owned references.
            unsafe {
                ignore(rt, format, args, end, n - index - 1);
                release_all(&items);
            }
            return None;
        }
        items.push(item);
    }
    if !check_end(rt, format, end) {
        // SAFETY: owned references.
        unsafe { release_all(&items) };
        return None;
    }
    Some(items)
}

/// The x2 values of the held references in `items` (borrowed: the references keep them
/// alive while the caller builds a container from them).
///
/// # Safety
/// After [`crate::init`]; every pointer is a valid object.
unsafe fn values_of(rt: &mut Rt, items: &[*mut PyObject]) -> PyResult<Vec<Value>> {
    let mut values = Vec::with_capacity(items.len());
    for &item in items {
        // SAFETY: valid object (caller contract).
        values.push(unsafe { mirror::value(rt, item) }?);
    }
    Ok(values)
}

/// `do_mktuple` / `do_mklist`: a tuple or list of `n` items.
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_sequence(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
    is_list: bool,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let Some(items) = (unsafe { make_stack(rt, format, args, end, n) }) else {
        return null_mut();
    };
    let built = if is_list {
        // SAFETY: the items are valid objects we hold.
        let result =
            unsafe { values_of(rt, &items) }.and_then(|values| list::from_slice(rt, &values));
        // SAFETY: after init; the list (if built) holds the items now.
        unsafe { mirror::ret(rt, result) }
    } else {
        // A C-primary tuple, as CPython's `PyTuple_New`: one dropped in C frees its items at
        // once (a bound x2 tuple kept them counted, so rooted, until a collection swept it).
        // SAFETY: after init; the items are valid objects we hold.
        unsafe { crate::tuple::from_borrowed(rt, &items) }
    };
    // SAFETY: owned references.
    unsafe { release_all(&items) };
    built
}

/// `do_mkdict`: a dict of `n / 2` pairs (`SystemError` for an odd count).
///
/// # Safety
/// As for [`make_value`].
unsafe fn make_dict(
    rt: &mut Rt,
    format: &mut Format<'_>,
    args: &mut VaList<'_>,
    end: u8,
    n: usize,
) -> *mut PyObject {
    if n % 2 != 0 {
        let _ = rt.raise(Exc::SystemError, "Bad dict format");
        // SAFETY: forwarded caller contract.
        unsafe { ignore(rt, format, args, end, n) };
        return null_mut();
    }
    let Ok(mapping) = dict::new(rt) else {
        // SAFETY: forwarded caller contract.
        unsafe { ignore(rt, format, args, end, n) };
        return null_mut();
    };
    let entries = Gc::<dict::Dict>::downcast(mapping)
        .unwrap_or_else(|| crate::fatal("dict::new made a non-dict"));
    let mut index = 0;
    while index < n {
        // SAFETY: forwarded caller contract.
        let key = unsafe { make_value(rt, format, args) };
        if key.is_null() {
            // SAFETY: forwarded caller contract.
            unsafe { ignore(rt, format, args, end, n - index - 1) };
            return null_mut();
        }
        // SAFETY: forwarded caller contract.
        let value = unsafe { make_value(rt, format, args) };
        let stored = !value.is_null()
            // SAFETY: both are valid objects we hold.
            && unsafe { store_pair(rt, entries, key, value) }.is_ok();
        // SAFETY: owned references (the dict holds the x2 values now).
        unsafe {
            refcnt::decref(key);
            refcnt::xdecref(value);
        }
        if !stored {
            // SAFETY: forwarded caller contract.
            unsafe { ignore(rt, format, args, end, n - index - 2) };
            return null_mut();
        }
        index += 2;
    }
    if !check_end(rt, format, end) {
        return null_mut();
    }
    // SAFETY: after init.
    unsafe { mirror::new_ref(rt, mapping) }
}

/// `PyDict_SetItem(d, key, value)` on the x2 dict being built.
///
/// # Safety
/// After [`crate::init`]; `key` and `value` are valid objects.
unsafe fn store_pair(
    rt: &mut Rt,
    entries: Gc<dict::Dict>,
    key: *mut PyObject,
    value: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: valid objects (caller contract).
    let key = unsafe { mirror::value(rt, key) }?;
    // SAFETY: as above.
    let value = unsafe { mirror::value(rt, value) }?;
    dict::setitem(rt, entries, key, value)
}

/// A new reference to an x2 result (null with the exception on `Err`).
///
/// # Safety
/// After [`crate::init`].
unsafe fn object(rt: &mut Rt, result: PyResult<Value>) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyUnicode_FromStringAndSize` (strict UTF-8) of `data`.
fn text_object(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    if let Ok(text) = core::str::from_utf8(data) {
        string::from_str(rt, text)
    } else {
        let encoding = intern::intern_static(rt, "utf-8")?;
        bytes::decode_builtin(rt, data, encoding, Value::MISSING)
    }
}

/// Reads the optional `#` length of `s`, `z`, `y` and `u` units.
///
/// # Safety
/// The variadic arguments match the format.
unsafe fn hash_length(format: &mut Format<'_>, args: &mut VaList<'_>) -> isize {
    if format.peek(0) == b'#' {
        format.at += 1;
        // SAFETY: a `#` unit is followed by a `Py_ssize_t` (caller contract; LP64 long).
        unsafe { args.next_arg::<c_long>() as isize }
    } else {
        -1
    }
}

/// `do_mkvalue`: a new reference built from the next unit, or null with an exception.
///
/// # Safety
/// After [`crate::init`]; the variadic arguments match the format's units with the C types
/// CPython documents.
unsafe fn make_value(rt: &mut Rt, format: &mut Format<'_>, args: &mut VaList<'_>) -> *mut PyObject {
    loop {
        let unit = format.peek(0);
        format.at += 1;
        // SAFETY: in every arm, the unit reads the argument type CPython reads for it and
        // dereferences only the pointers the caller passed for it (caller contract).
        unsafe {
            match unit {
                b'(' => {
                    let Ok(n) = count_format(rt, format, b')') else {
                        return null_mut();
                    };
                    return make_sequence(rt, format, args, b')', n, false);
                }
                b'[' => {
                    let Ok(n) = count_format(rt, format, b']') else {
                        return null_mut();
                    };
                    return make_sequence(rt, format, args, b']', n, true);
                }
                b'{' => {
                    let Ok(n) = count_format(rt, format, b'}') else {
                        return null_mut();
                    };
                    return make_dict(rt, format, args, b'}', n);
                }
                b'b' | b'B' | b'h' | b'i' => {
                    let value = args.next_arg::<c_int>();
                    let built = int::from_i64(rt, i64::from(value));
                    return object(rt, built);
                }
                b'H' | b'I' => {
                    let value = args.next_arg::<c_uint>();
                    let built = int::from_i64(rt, i64::from(value));
                    return object(rt, built);
                }
                b'n' | b'l' => {
                    let value = args.next_arg::<c_long>();
                    let built = int::from_i64(rt, value);
                    return object(rt, built);
                }
                b'k' => {
                    let value = args.next_arg::<c_ulong>();
                    let built = int::from_i128(rt, i128::from(value));
                    return object(rt, built);
                }
                b'L' => {
                    let value = args.next_arg::<c_longlong>();
                    let built = int::from_i64(rt, value);
                    return object(rt, built);
                }
                b'K' => {
                    let value = args.next_arg::<c_ulonglong>();
                    let built = int::from_i128(rt, i128::from(value));
                    return object(rt, built);
                }
                b'u' => {
                    let units = args.next_arg::<*const i32>();
                    let length = hash_length(format, args);
                    if units.is_null() {
                        return statics::none();
                    }
                    let mut count = usize::try_from(length).unwrap_or(0);
                    if length < 0 {
                        while *units.add(count) != 0 {
                            count += 1;
                        }
                    }
                    let units = core::slice::from_raw_parts(units, count);
                    let mut points = Vec::with_capacity(units.len());
                    for &unit in units {
                        let point = unit as u32;
                        if point > 0x10_FFFF {
                            let _ = rt.raise(
                                Exc::ValueError,
                                format_args!(
                                    "character U+{point:x} is not in range [U+0000; U+10ffff]"
                                ),
                            );
                            return null_mut();
                        }
                        points.push(point);
                    }
                    let built = string::from_code_points(rt, &points);
                    return object(rt, built);
                }
                b'f' | b'd' => {
                    let value = args.next_arg::<f64>();
                    return object(rt, Ok(Value::from_f64(value)));
                }
                b'D' => {
                    let pointer = args.next_arg::<*const Py_complex>();
                    let (real, imag) = ((*pointer).real, (*pointer).imag);
                    let built = complex::new(rt, real, imag);
                    return object(rt, built);
                }
                b'c' => {
                    let value = args.next_arg::<c_int>();
                    let built = bytes::from_bytes(rt, &[value as u8]);
                    return object(rt, built);
                }
                b'C' => {
                    let value = args.next_arg::<c_int>();
                    let Some(point) = u32::try_from(value)
                        .ok()
                        .filter(|&point| point <= 0x10_FFFF)
                    else {
                        let _ = rt.raise(Exc::ValueError, "chr() arg not in range(0x110000)");
                        return null_mut();
                    };
                    let built = string::from_code_points(rt, &[point]);
                    return object(rt, built);
                }
                b'p' => {
                    let value = args.next_arg::<c_int>();
                    return object(rt, Ok(Value::from_bool(value != 0)));
                }
                b's' | b'z' | b'U' | b'y' => {
                    let text = args.next_arg::<*const c_char>();
                    let length = hash_length(format, args);
                    if text.is_null() {
                        return statics::none();
                    }
                    let data: &[u8] = if length < 0 {
                        c_bytes(text)
                    } else {
                        core::slice::from_raw_parts(text.cast(), length as usize)
                    };
                    let result = if unit == b'y' {
                        bytes::from_bytes(rt, data)
                    } else {
                        text_object(rt, data)
                    };
                    return object(rt, result);
                }
                b'N' | b'S' | b'O' => {
                    if format.peek(0) == b'&' {
                        let converter = args.next_arg::<*const c_void>();
                        let argument = args.next_arg::<*mut c_void>();
                        format.at += 1;
                        let converter: Option<BuildConverter> = core::mem::transmute(converter);
                        let Some(converter) = converter else {
                            let _ = rt.raise(Exc::SystemError, "bad argument to internal function");
                            return null_mut();
                        };
                        let scope = CallScope::enter(rt);
                        let result = converter(argument);
                        drop(scope);
                        return result;
                    }
                    let value = args.next_arg::<*mut PyObject>();
                    if !value.is_null() {
                        if unit != b'N' {
                            refcnt::incref(value);
                        }
                    } else if !rt.is_pending() {
                        let _ = rt.raise(Exc::SystemError, "NULL object passed to Py_BuildValue");
                    }
                    return value;
                }
                b':' | b',' | b' ' | b'\t' => {}
                _ => {
                    let _ = rt.raise(Exc::SystemError, "bad format char passed to Py_BuildValue");
                    return null_mut();
                }
            }
        }
    }
}

/// `va_build_value`: None, the single value, or a tuple of the top-level units.
///
/// # Safety
/// After [`crate::init`]; `format` is valid and `args` matches it.
unsafe fn build_value(rt: &mut Rt, format: *const c_char, mut args: VaList<'_>) -> *mut PyObject {
    // SAFETY: valid NUL-terminated format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    let mut cursor = Format { bytes, at: 0 };
    let Ok(n) = count_format(rt, &cursor, 0) else {
        return null_mut();
    };
    match n {
        0 => statics::none(),
        // SAFETY: forwarded caller contract.
        1 => unsafe { make_value(rt, &mut cursor, &mut args) },
        // SAFETY: forwarded caller contract.
        _ => unsafe { make_sequence(rt, &mut cursor, &mut args, 0, n, false) },
    }
}

/// `_Py_VaBuildStack`: the new references a call format builds (`None` on error).
///
/// # Safety
/// As for [`build_value`].
unsafe fn build_stack(
    rt: &mut Rt,
    format: *const c_char,
    mut args: VaList<'_>,
) -> Option<Vec<*mut PyObject>> {
    // SAFETY: valid NUL-terminated format (caller contract).
    let bytes = unsafe { c_bytes(format) };
    let mut cursor = Format { bytes, at: 0 };
    let n = count_format(rt, &cursor, 0).ok()?;
    // SAFETY: forwarded caller contract.
    unsafe { make_stack(rt, &mut cursor, &mut args, 0, n) }
}

/// `Py_BuildValue`: a new object built from `format` and the variadic arguments; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_BuildValue(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract).
    unsafe { build_value(rt, format, args) }
}

/// `_Py_BuildValue_SizeT`: `Py_BuildValue` (the stable-ABI alias; `#` lengths are `Py_ssize_t`).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_BuildValue_SizeT(format: *const c_char, args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract).
    unsafe { build_value(rt, format, args) }
}

/// `Py_VaBuildValue`: `Py_BuildValue` over a copy of `va` (the caller's list is not advanced).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_VaBuildValue(format: *const c_char, va: VaList<'_>) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid format and matching arguments (C caller contract); `clone` is `va_copy`.
    unsafe { build_value(rt, format, va.clone()) }
}

/// `_Py_VaBuildValue_SizeT`: `Py_VaBuildValue` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_VaBuildValue_SizeT(
    format: *const c_char,
    va: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: forwarded C caller contract.
    unsafe { Py_VaBuildValue(format, va) }
}

/// `PyTuple_Pack`: a new tuple of the `n` borrowed objects that follow; NULL on error.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyTuple_Pack(n: Py_ssize_t, mut args: ...) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let count = usize::try_from(n).unwrap_or(0);
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        // SAFETY: `n` object pointers follow (C caller contract).
        items.push(unsafe { args.next_arg::<*mut PyObject>() });
    }
    // SAFETY: after init; the items are borrowed from the caller.
    unsafe { crate::tuple::from_borrowed(rt, &items) }
}

/// `null_error`: NULL with `SystemError("null argument to internal routine")` unless an
/// exception is already pending.
fn null_error(rt: &mut Rt) -> *mut PyObject {
    if !rt.is_pending() {
        let _ = rt.raise(Exc::SystemError, "null argument to internal routine");
    }
    null_mut()
}

/// Calls `callable` with the borrowed `items` through the C API call core (C types called
/// from C run `tp_new`/`tp_init` C-side); a new reference to the result, or NULL.
///
/// # Safety
/// After [`crate::init`]; `callable` and `items` are valid objects the caller holds.
unsafe fn call_with(
    rt: &mut Rt,
    callable: *mut PyObject,
    items: &[*mut PyObject],
) -> *mut PyObject {
    // SAFETY: valid objects (caller contract).
    unsafe { crate::call::call_ops(rt, callable, items, null_mut()) }
}

/// `_PyObject_CallFunctionVa`: calls `callable` with the arguments `format` builds; a single
/// tuple argument is unpacked (`"O"` with a tuple, `"(OOO)"`).
///
/// # Safety
/// After [`crate::init`]; `callable` is null or valid, `format` null or valid and `args`
/// matches it.
unsafe fn call_function_va(
    rt: &mut Rt,
    callable: *mut PyObject,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    if callable.is_null() {
        return null_error(rt);
    }
    // SAFETY: null or a valid NUL-terminated format (caller contract).
    if format.is_null() || unsafe { *format } == 0 {
        // SAFETY: valid callable (caller contract).
        return unsafe { call_with(rt, callable, &[]) };
    }
    // SAFETY: forwarded caller contract.
    let Some(stack) = (unsafe { build_stack(rt, format, args) }) else {
        return null_mut();
    };
    // SAFETY: `stack` holds valid objects.
    let single_tuple = stack.len() == 1
        && unsafe { (*(*stack[0]).ob_type).tp_flags } & Py_TPFLAGS_TUPLE_SUBCLASS != 0;
    let result = if single_tuple {
        let scope = CallScope::enter(rt);
        // SAFETY: valid callable and the tuple we hold (`PyObject_Call(callable, tuple, NULL)`).
        let result = unsafe { crate::call::PyObject_Call(callable, stack[0], null_mut()) };
        drop(scope);
        result
    } else {
        // SAFETY: valid objects we hold.
        unsafe { call_with(rt, callable, &stack) }
    };
    // SAFETY: owned references.
    unsafe { release_all(&stack) };
    result
}

/// `PyObject_CallFunction`: calls `callable` with the arguments built from `format`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFunction(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `PyEval_CallFunction`: `PyObject_CallFunction` (kept for the stable ABI).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_CallFunction(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `_PyObject_CallFunction_SizeT`: `PyObject_CallFunction` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallFunction_SizeT(
    callable: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `callmethod`: `TypeError` unless the attribute is callable, then the format call.
///
/// # Safety
/// As for [`call_function_va`]; `callable` is a valid object the caller holds.
unsafe fn call_method_va(
    rt: &mut Rt,
    callable: *mut PyObject,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    let callable_ok = match unsafe { mirror::value(rt, callable) } {
        Ok(value) => is_callable(rt, value),
        Err(_) => return null_mut(),
    };
    if !callable_ok {
        // SAFETY: a valid object has a valid type with a NUL-terminated name.
        let name = unsafe { crate::format::c_text((*(*callable).ob_type).tp_name, Some(200)) };
        let _ = rt.raise(
            Exc::TypeError,
            format!("attribute of type '{name}' is not callable"),
        );
        return null_mut();
    }
    // SAFETY: forwarded caller contract.
    unsafe { call_function_va(rt, callable, format, args) }
}

/// `PyCallable_Check` on an x2 value.
fn is_callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(objects::Slot::Call).is_some()
}

/// A new reference to `getattr(obj, name)`, `name` being a UTF-8 C string.
///
/// # Safety
/// After [`crate::init`]; `obj` is valid and `name` a valid NUL-terminated string.
unsafe fn get_attr_string(rt: &mut Rt, obj: *mut PyObject, name: *const c_char) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, obj) }.and_then(|target| {
        // SAFETY: valid NUL-terminated string (caller contract).
        let key = text_object(rt, unsafe { c_bytes(name) })?;
        // Interned as `PyObject_GetAttrString` does: a fresh name per call would be kept by
        // the attribute caches past the next collection.
        let key = match Gc::<string::Str>::downcast(key) {
            Some(text) => intern::intern(rt, text)?,
            None => key,
        };
        attribute::getattr(rt, target, key)
    });
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The shared body of `PyObject_CallMethod` and its aliases.
///
/// # Safety
/// As for [`call_function_va`]; `obj` and `name` are null or valid.
unsafe fn call_method_named(
    rt: &mut Rt,
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: VaList<'_>,
) -> *mut PyObject {
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid arguments (caller contract).
    let callable = unsafe { get_attr_string(rt, obj, name) };
    if callable.is_null() {
        return null_mut();
    }
    // SAFETY: forwarded caller contract; `callable` is our new reference.
    let result = unsafe { call_method_va(rt, callable, format, args) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(callable) };
    result
}

/// `PyObject_CallMethod`: calls `obj.name` with the arguments built from `format`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallMethod(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// `PyEval_CallMethod`: `PyObject_CallMethod` (kept for the stable ABI).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_CallMethod(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// `_PyObject_CallMethod_SizeT`: `PyObject_CallMethod` (stable-ABI alias).
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethod_SizeT(
    obj: *mut PyObject,
    name: *const c_char,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, name, format, args) }
}

/// The name of a `_Py_Identifier` (its first field, a UTF-8 C string).
#[repr(C)]
pub struct _Py_Identifier {
    /// The identifier text.
    pub string: *const c_char,
    /// Interpreter-private index.
    pub index: Py_ssize_t,
    /// Interpreter-private one-byte lock.
    pub mutex: u8,
}

/// `_PyObject_CallMethod`: calls `getattr(obj, name)` (`name` a str object) with the format's arguments.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethod(
    obj: *mut PyObject,
    name: *mut PyObject,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects (C caller contract).
    let result = unsafe { mirror::value(rt, obj) }.and_then(|target| {
        // SAFETY: as above.
        let key = unsafe { mirror::value(rt, name) }?;
        attribute::getattr(rt, target, key)
    });
    // SAFETY: after init.
    let callable = unsafe { mirror::ret(rt, result) };
    if callable.is_null() {
        return null_mut();
    }
    // SAFETY: forwarded C caller contract; `callable` is our new reference.
    let result = unsafe { call_method_va(rt, callable, format, args) };
    // SAFETY: our reference.
    unsafe { refcnt::decref(callable) };
    result
}

/// `_PyObject_CallMethodId`: `PyObject_CallMethod` with the name of a `_Py_Identifier`.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_CallMethodId(
    obj: *mut PyObject,
    name: *mut _Py_Identifier,
    format: *const c_char,
    args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if name.is_null() {
        return null_error(rt);
    }
    // SAFETY: a valid identifier (C caller contract).
    let text = unsafe { (*name).string };
    // SAFETY: forwarded C caller contract.
    unsafe { call_method_named(rt, obj, text, format, args) }
}

/// Collects the `NULL`-terminated object arguments of `args`.
///
/// # Safety
/// `args` holds object pointers ending with a null pointer.
unsafe fn collect_objects(args: &mut VaList<'_>) -> Vec<*mut PyObject> {
    let mut items = Vec::new();
    loop {
        // SAFETY: object pointers until NULL (caller contract).
        let item = unsafe { args.next_arg::<*mut PyObject>() };
        if item.is_null() {
            return items;
        }
        items.push(item);
    }
}

/// `PyObject_CallFunctionObjArgs`: calls `callable` with the borrowed objects up to NULL.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFunctionObjArgs(
    callable: *mut PyObject,
    mut args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        return null_error(rt);
    }
    // SAFETY: NULL-terminated object arguments (C caller contract).
    let items = unsafe { collect_objects(&mut args) };
    // SAFETY: valid borrowed objects.
    unsafe { call_with(rt, callable, &items) }
}

/// `PyObject_CallMethodObjArgs`: calls `obj.name` (`name` a str object) with the borrowed objects up to NULL.
///
/// # Safety
/// C API contract: call on the interpreter thread after initialization, with
/// arguments that are NULL or valid as CPython documents for this function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallMethodObjArgs(
    obj: *mut PyObject,
    name: *mut PyObject,
    mut args: ...
) -> *mut PyObject {
    // SAFETY: exported functions run on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    // SAFETY: NULL-terminated object arguments (C caller contract).
    let items = unsafe { collect_objects(&mut args) };
    // SAFETY: valid objects (C caller contract).
    unsafe { crate::call::call_method_ops(rt, obj, name, &items) }
}
