//! `object.h` and `cpython/object.h`: attribute access, rich comparison, hashing, the text and
//! bytes conversions, truth, `dir`, `PyObject_Print`, file descriptors, the repr recursion guard
//! and type-data pointers.
//!
//! Every function works on the x2 value of its arguments through the `objects` protocols
//! (`attribute`, `compare`, `hashing`, `repr`, …), which reach C slots through the forward
//! wrappers of extension types, so a C type behaves here exactly as its slots define it.
//! Arguments are borrowed; object results are new references (`docs/contracts/capi.md` §5–§7).

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::null_mut;
use std::io::Write;

use abi::Value;
use objects::dict::Dict;
use objects::string::Str;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, Name, PyResult, Raised, RichOp, Rt, TypeFlags, attribute, attrs,
    bytes, call, compare, container, dict, exceptions, hashing, int, intern, list, mro, number,
    repr, slots, string, tuple,
};

use crate::ffi::{Py_PRINT_RAW, Py_TPFLAGS_ITEMS_AT_END, Py_hash_t, PyObject, PyTypeObject};
use crate::{mirror, refcnt};

/// CPython's `null_error()`: `SystemError("null argument to internal routine")`, unless an
/// exception is already pending (then that one stands).
pub fn null_error(rt: &mut Rt) -> Raised {
    if rt.is_pending() {
        return rt.raised();
    }
    rt.raise(Exc::SystemError, "null argument to internal routine")
}

/// `_Py_SwappedOp`: each rich comparison operator's reflected operator (`Py_LT` <-> `Py_GT`,
/// `Py_LE` <-> `Py_GE`; `Py_EQ` and `Py_NE` map to themselves).
#[unsafe(no_mangle)]
pub static _Py_SwappedOp: [c_int; 6] = [4, 5, 2, 3, 0, 1];

/// CPython's `PyErr_BadInternalCall()` without a source location.
pub fn bad_internal_call(rt: &mut Rt) -> Raised {
    rt.raise(Exc::SystemError, "bad argument to internal function")
}

/// The `tp_name` of `Py_TYPE(op)`, cut to `limit` bytes as `%.<limit>s` does.
///
/// # Safety
/// `op` is a valid object.
pub unsafe fn type_name(op: *mut PyObject, limit: usize) -> String {
    // SAFETY: a valid object has a readable type pointer.
    let tp = unsafe { (*op).ob_type };
    // SAFETY: a non-null type is a valid type object whose `tp_name` is null or a C string.
    let name = unsafe {
        if tp.is_null() || (*tp).tp_name.is_null() {
            return String::from("?");
        }
        CStr::from_ptr((*tp).tp_name).to_bytes()
    };
    String::from_utf8_lossy(&name[..name.len().min(limit)]).into_owned()
}

/// The `str` of a NUL-terminated UTF-8 C string (`PyUnicode_FromString`): invalid UTF-8
/// raises CPython's `UnicodeDecodeError`.
///
/// # Safety
/// `text` is a valid C string.
pub unsafe fn str_from_c(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    // SAFETY: caller contract.
    let data = unsafe { CStr::from_ptr(text) }.to_bytes();
    if let Ok(text) = core::str::from_utf8(data) {
        return string::from_str(rt, text);
    }
    let encoding = intern::intern_static(rt, "utf-8")?;
    let errors = intern::intern_static(rt, "strict")?;
    bytes::decode_builtin(rt, data, encoding, errors)
}

/// An interned attribute name from a C string (`PyUnicode_InternFromString`).
///
/// # Safety
/// `text` is a valid C string.
unsafe fn name_from_c(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    let name = unsafe { str_from_c(rt, text) }?;
    match Gc::<Str>::downcast(name) {
        Some(text) => intern::intern(rt, text),
        None => Ok(name),
    }
}

/// The x2 values of two non-null objects.
///
/// # Safety
/// Both are null or valid objects.
unsafe fn values2(rt: &mut Rt, a: *mut PyObject, b: *mut PyObject) -> PyResult<(Value, Value)> {
    // SAFETY: forwarded caller contract.
    unsafe { Ok((mirror::value(rt, a)?, mirror::value(rt, b)?)) }
}

/// A new reference to the `str` `text`, or null with an exception.
///
/// # Safety
/// After [`crate::init`].
unsafe fn ret_text(rt: &mut Rt, text: &str) -> *mut PyObject {
    let result = string::from_str(rt, text);
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret(rt, result) }
}

/// Stores `value` (or null) through `out`, a new reference.
///
/// # Safety
/// `out` is a valid pointer; after [`crate::init`].
unsafe fn store_out(rt: &mut Rt, out: *mut *mut PyObject, value: Option<Value>) -> c_int {
    let object = match value {
        // SAFETY: forwarded caller contract.
        Some(value) => unsafe { mirror::new_ref(rt, value) },
        None => null_mut(),
    };
    // SAFETY: caller contract.
    unsafe { *out = object };
    match value {
        Some(_) if object.is_null() => -1,
        Some(_) => 1,
        None => 0,
    }
}

// ---------------------------------------------------------------------------------------------
// Attributes
// ---------------------------------------------------------------------------------------------

/// `PyObject_GetAttr`: `v.name` (new reference); `TypeError` for a non-str name.
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetAttr(v: *mut PyObject, name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values2(rt, v, name) }
        .and_then(|(object, name)| attribute::getattr(rt, object, name));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_GetAttrString`: `v.name` for a UTF-8 C string name (new reference).
///
/// # Safety
/// Exported-function contract; `v` is a valid object, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetAttrString(
    v: *mut PyObject,
    name: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if name.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object and C string (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|object| {
        // SAFETY: as above.
        let name = unsafe { name_from_c(rt, name) }?;
        attribute::getattr(rt, object, name)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// The attribute or `None` for an `AttributeError`; other exceptions propagate.
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
unsafe fn optional_attr(rt: &mut Rt, v: *mut PyObject, name: Value) -> PyResult<Option<Value>> {
    // SAFETY: caller contract.
    let object = unsafe { mirror::value(rt, v) }?;
    attribute::getattr_opt(rt, object, name)
}

/// `PyObject_GetOptionalAttr`: 1 and `*result` = the attribute, 0 and null when it is missing
/// (an `AttributeError`, cleared), -1 and null on another error.
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects, `result` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetOptionalAttr(
    v: *mut PyObject,
    name: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let found = unsafe { mirror::value(rt, name) }
        // SAFETY: as above.
        .and_then(|name| unsafe { optional_attr(rt, v, name) });
    if let Ok(value) = found {
        // SAFETY: `result` is valid (caller contract).
        unsafe { store_out(rt, result, value) }
    } else {
        // SAFETY: as above.
        unsafe { *result = null_mut() };
        -1
    }
}

/// `PyObject_GetOptionalAttrString`: [`PyObject_GetOptionalAttr`] with a C string name.
///
/// # Safety
/// Exported-function contract; `v` is a valid object, `name` a C string, `result` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetOptionalAttrString(
    v: *mut PyObject,
    name: *const c_char,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let found = if name.is_null() {
        Err(null_error(rt))
    } else {
        // SAFETY: valid C string and object (caller contract).
        unsafe { name_from_c(rt, name) }.and_then(|name| unsafe { optional_attr(rt, v, name) })
    };
    if let Ok(value) = found {
        // SAFETY: `result` is valid (caller contract).
        unsafe { store_out(rt, result, value) }
    } else {
        // SAFETY: as above.
        unsafe { *result = null_mut() };
        -1
    }
}

/// `v.name = value`, or `del v.name` when `value` is null.
///
/// # Safety
/// After [`crate::init`]; `v` is a valid object, `value` null or valid.
unsafe fn set_attr(
    rt: &mut Rt,
    v: *mut PyObject,
    name: Value,
    value: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: caller contract.
    let object = unsafe { mirror::value(rt, v) }?;
    if value.is_null() {
        return attribute::delattr(rt, object, name);
    }
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, value) }?;
    attribute::setattr(rt, object, name, value)
}

/// `PyObject_SetAttr`: `v.name = value`; a null `value` deletes. 0 or -1.
///
/// # Safety
/// Exported-function contract; `v`, `name` valid objects, `value` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetAttr(
    v: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { mirror::value(rt, name) }
        // SAFETY: as above.
        .and_then(|name| unsafe { set_attr(rt, v, name, value) });
    mirror::ret_int(result)
}

/// `PyObject_SetAttrString`: [`PyObject_SetAttr`] with a C string name.
///
/// # Safety
/// Exported-function contract; `v` valid, `name` a C string, `value` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetAttrString(
    v: *mut PyObject,
    name: *const c_char,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if name.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid C string and objects (caller contract).
    let result =
        unsafe { name_from_c(rt, name) }.and_then(|name| unsafe { set_attr(rt, v, name, value) });
    mirror::ret_int(result)
}

/// `PyObject_DelAttr`: `del v.name`. 0 or -1.
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelAttr(v: *mut PyObject, name: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyObject_SetAttr(v, name, null_mut()) }
}

/// `PyObject_DelAttrString`: `del v.name` with a C string name. 0 or -1.
///
/// # Safety
/// Exported-function contract; `v` is a valid object, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelAttrString(v: *mut PyObject, name: *const c_char) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyObject_SetAttrString(v, name, null_mut()) }
}

/// `PyObject_HasAttrWithError`: 1, 0, or -1 with the exception of the lookup.
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrWithError(v: *mut PyObject, name: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let found = unsafe { mirror::value(rt, name) }
        // SAFETY: as above.
        .and_then(|name| unsafe { optional_attr(rt, v, name) });
    mirror::ret_bool(found.map(|value| value.is_some()))
}

/// `PyObject_HasAttrStringWithError`: [`PyObject_HasAttrWithError`] with a C string name.
///
/// # Safety
/// Exported-function contract; `v` is a valid object, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrStringWithError(
    v: *mut PyObject,
    name: *const c_char,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let found = if name.is_null() {
        Err(null_error(rt))
    } else {
        // SAFETY: valid C string and object (caller contract).
        unsafe { name_from_c(rt, name) }.and_then(|name| unsafe { optional_attr(rt, v, name) })
    };
    mirror::ret_bool(found.map(|value| value.is_some()))
}

/// Turns a -1 of a `*WithError` probe into 0, reporting the exception as unraisable with
/// CPython's message.
///
/// # Safety
/// Exported-function contract.
unsafe fn unraisable_zero(rc: c_int, message: &str) -> c_int {
    if rc >= 0 {
        return rc;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    rt.report_pending_unraisable(Value::NONE, message);
    0
}

/// `PyObject_HasAttr`: 1 or 0; a lookup error is reported as unraisable (CPython 3.13+).
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttr(v: *mut PyObject, name: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        unraisable_zero(
            PyObject_HasAttrWithError(v, name),
            "Exception ignored in PyObject_HasAttr(); consider using \
             PyObject_HasAttrWithError(), PyObject_GetOptionalAttr() or PyObject_GetAttr()",
        )
    }
}

/// `PyObject_HasAttrString`: 1 or 0; a lookup error is reported as unraisable.
///
/// # Safety
/// Exported-function contract; `v` is a valid object, `name` a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HasAttrString(v: *mut PyObject, name: *const c_char) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        unraisable_zero(
            PyObject_HasAttrStringWithError(v, name),
            "Exception ignored in PyObject_HasAttrString(); consider using \
             PyObject_HasAttrStringWithError(), PyObject_GetOptionalAttrString() or \
             PyObject_GetAttrString()",
        )
    }
}

/// `'T' object has no attribute 'name'` with the attribute-error context set.
fn generic_missing(rt: &mut Rt, object: Value, name: Value) -> Raised {
    let text = Gc::<Str>::downcast(name).map_or_else(String::new, |text| text.to_string());
    let raised = rt.raise(
        Exc::AttributeError,
        format_args!(
            "'{}' object has no attribute '{text}'",
            rt.type_name(object)
        ),
    );
    let exception = rt.exception_value();
    exceptions::set_attribute_error_context(rt, exception, name, object);
    raised
}

/// `object.__getattribute__` with an optional explicit instance dict (`dict` replaces the
/// object's own), CPython's `_PyObject_GenericGetAttrWithDict`; `Ok(None)` is a miss.
fn generic_get(
    rt: &mut Rt,
    object: Value,
    name: Value,
    dict: Option<Gc<Dict>>,
) -> PyResult<Option<Value>> {
    let Some(dict) = dict else {
        return attrs::generic_getattr(rt, object, name);
    };
    let Some(key) = Gc::<Str>::downcast(name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "attribute name must be string, not '{}'",
                rt.type_name(name)
            ),
        ));
    };
    let _ = string::hash(rt, key);
    let ty = rt.type_of(object);
    let found = mro::lookup_cached(rt, ty, key);
    let has_get = found.is_some_and(|descriptor| slots::is_descriptor(rt, descriptor));
    if let Some(descriptor) = found
        && has_get
        && slots::is_data_descriptor(rt, descriptor)
    {
        let owner = ty.value(rt);
        return slots::descr_get(rt, descriptor, Some(object), owner).map(Some);
    }
    if let Some(value) = dict::lookup(rt, dict, name)? {
        return Ok(Some(value));
    }
    match found {
        Some(descriptor) if has_get => {
            let owner = ty.value(rt);
            slots::descr_get(rt, descriptor, Some(object), owner).map(Some)
        }
        found => Ok(found),
    }
}

/// `PyObject_GenericGetAttr`: `object.__getattribute__(v, name)` (no `__getattr__`).
///
/// # Safety
/// Exported-function contract; `v` and `name` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericGetAttr(
    v: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { generic_getattr_with_dict(v, name, null_mut(), 0) }
}

/// `_PyObject_GenericGetAttrWithDict`: the generic lookup with `dict` (when non-null) as the
/// instance dict; with `suppress`, a missing attribute returns null without an exception.
///
/// # Safety
/// Exported-function contract; `v` and `name` valid, `dict` null or a dict.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GenericGetAttrWithDict(
    v: *mut PyObject,
    name: *mut PyObject,
    dict: *mut PyObject,
    suppress: c_int,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { generic_getattr_with_dict(v, name, dict, suppress) }
}

/// The body of [`PyObject_GenericGetAttr`] and `_PyObject_GenericGetAttrWithDict`.
///
/// # Safety
/// Exported-function contract; `v` and `name` valid, `dict` null or a dict.
unsafe fn generic_getattr_with_dict(
    v: *mut PyObject,
    name: *mut PyObject,
    dict: *mut PyObject,
    suppress: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let mut made = null_mut();
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values2(rt, v, name) }.and_then(|(object, name)| {
        if dict.is_null() {
            // SAFETY: `v` is the C object of `object` (caller contract).
            if let Some(op) = unsafe { c_method_attr(rt, v, object, name) }? {
                made = op;
                return Ok(None);
            }
        }
        let dict = if dict.is_null() {
            None
        } else {
            // SAFETY: a valid dict object (caller contract).
            let value = unsafe { mirror::value(rt, dict) }?;
            match Gc::<Dict>::downcast(value) {
                Some(dict) => Some(dict),
                None => return Err(bad_internal_call(rt)),
            }
        };
        match generic_get(rt, object, name, dict) {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) if suppress != 0 => Ok(None),
            Ok(None) => Err(generic_missing(rt, object, name)),
            Err(_) if suppress != 0 && rt.catch(Exc::AttributeError) => Ok(None),
            Err(raised) => Err(raised),
        }
    });
    match result {
        // SAFETY: exported-function contract.
        Ok(Some(value)) => unsafe { mirror::new_ref(rt, value) },
        Ok(None) | Err(_) => made,
    }
}

/// The generic lookup's result when it is a C method found on the type of an extension
/// instance without an instance dict: CPython's `method_get` result, a bound method object
/// made in C (`cfunction::bound_method`); `None` takes the generic path.
///
/// # Safety
/// After init; `v` is the valid C object of `object`.
unsafe fn c_method_attr(
    rt: &mut Rt,
    v: *mut PyObject,
    object: Value,
    name: Value,
) -> PyResult<Option<*mut PyObject>> {
    if objects::family_of(object) != Some(abi::ObjKind::CObject) {
        return Ok(None);
    }
    let Some(key) = Gc::<Str>::downcast(name) else {
        return Ok(None);
    };
    let _ = string::hash(rt, key);
    let ty = rt.type_of(object);
    let Some(descriptor) = mro::lookup_cached(rt, ty, key) else {
        return Ok(None);
    };
    // SAFETY: a valid object's type (caller contract).
    let dict_offset = unsafe { (*(*v).ob_type).tp_dictoffset };
    let may_have_dict = dict_offset != 0 || ty.layout().has_dict();
    if may_have_dict && attrs::existing_dict(rt, object).is_some() {
        return Ok(None);
    }
    // SAFETY: forwarded caller contract.
    unsafe { crate::cfunction::bound_method(rt, v, ty, descriptor) }
}

/// `PyObject_GenericSetAttr`: `object.__setattr__(v, name, value)`; null deletes. 0 or -1.
///
/// # Safety
/// Exported-function contract; `v` and `name` valid, `value` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GenericSetAttr(
    v: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { generic_setattr_with_dict(v, name, value, null_mut()) }
}

/// `_PyObject_GenericSetAttrWithDict`: the generic store with `dict` (when non-null) as the
/// instance dict. 0 or -1.
///
/// # Safety
/// Exported-function contract; `v` and `name` valid, `value` null or valid, `dict` null or a
/// dict.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GenericSetAttrWithDict(
    v: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
    dict: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { generic_setattr_with_dict(v, name, value, dict) }
}

/// The body of [`PyObject_GenericSetAttr`] and `_PyObject_GenericSetAttrWithDict`.
///
/// # Safety
/// Exported-function contract; `v` and `name` valid, `value` null or valid, `dict` null or a
/// dict.
unsafe fn generic_setattr_with_dict(
    v: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
    dict: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values2(rt, v, name) }.and_then(|(object, name)| {
        let value = if value.is_null() {
            None
        } else {
            // SAFETY: valid object (caller contract).
            Some(unsafe { mirror::value(rt, value) }?)
        };
        if dict.is_null() {
            return attrs::generic_setattr(rt, object, name, value);
        }
        // SAFETY: a valid dict object (caller contract).
        let target = unsafe { mirror::value(rt, dict) }?;
        let Some(target) = Gc::<Dict>::downcast(target) else {
            return Err(bad_internal_call(rt));
        };
        generic_set_in(rt, object, name, value, target)
    });
    mirror::ret_int(result)
}

/// The generic store into an explicit instance dict: a data descriptor on the type wins.
fn generic_set_in(
    rt: &mut Rt,
    object: Value,
    name: Value,
    value: Option<Value>,
    target: Gc<Dict>,
) -> PyResult<()> {
    let Some(key) = Gc::<Str>::downcast(name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "attribute name must be string, not '{}'",
                rt.type_name(name)
            ),
        ));
    };
    let _ = string::hash(rt, key);
    let ty = rt.type_of(object);
    if let Some(descriptor) = mro::lookup_cached(rt, ty, key)
        && slots::is_data_descriptor(rt, descriptor)
    {
        return slots::descr_set(rt, descriptor, object, value);
    }
    match value {
        Some(value) => dict::setitem(rt, target, name, value),
        None => match dict::delitem(rt, target, name) {
            Err(_) if rt.catch(Exc::KeyError) => Err(generic_missing(rt, object, name)),
            other => other,
        },
    }
}

/// `_PyObject_GetAttrId`: `v.<identifier>` for a legacy `_Py_Identifier` (its first field is
/// the C string).
///
/// # Safety
/// Exported-function contract; `v` is valid, `name` a valid `_Py_Identifier`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GetAttrId(v: *mut PyObject, name: *mut c_void) -> *mut PyObject {
    if name.is_null() {
        // SAFETY: forwarded caller contract.
        return unsafe { PyObject_GetAttrString(v, core::ptr::null()) };
    }
    // SAFETY: `_Py_Identifier` starts with `const char *string`.
    let text = unsafe { *name.cast::<*const c_char>() };
    // SAFETY: forwarded caller contract.
    unsafe { PyObject_GetAttrString(v, text) }
}

// ---------------------------------------------------------------------------------------------
// Comparison and hashing
// ---------------------------------------------------------------------------------------------

/// The comparison of a `Py_LT`…`Py_GE` code.
const fn rich_op(op: c_int) -> Option<RichOp> {
    match op {
        0 => Some(RichOp::Lt),
        1 => Some(RichOp::Le),
        2 => Some(RichOp::Eq),
        3 => Some(RichOp::Ne),
        4 => Some(RichOp::Gt),
        5 => Some(RichOp::Ge),
        _ => None,
    }
}

/// `PyObject_RichCompare`: `v op w` (any result object, new reference).
///
/// # Safety
/// Exported-function contract; `v` and `w` are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_RichCompare(
    v: *mut PyObject,
    w: *mut PyObject,
    op: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() || w.is_null() {
        if !rt.is_pending() {
            // CPython 3.15.2's `PyErr_BadInternalCall()` in `PyObject_RichCompare`.
            let _raised = rt.raise(
                Exc::SystemError,
                "Objects/object.c:1107: bad argument to internal function",
            );
        }
        return null_mut();
    }
    let Some(op) = rich_op(op) else {
        let _raised = bad_internal_call(rt);
        return null_mut();
    };
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { values2(rt, v, w) }.and_then(|(a, b)| compare::rich_compare(rt, a, b, op));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_RichCompareBool`: `v op w` as 1/0, -1 on error; identical objects are equal for
/// `Py_EQ` and unequal for `Py_NE`.
///
/// # Safety
/// Exported-function contract; `v` and `w` are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_RichCompareBool(
    v: *mut PyObject,
    w: *mut PyObject,
    op: c_int,
) -> c_int {
    if v == w && !v.is_null() {
        match op {
            2 => return 1,
            3 => return 0,
            _ => {}
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() || w.is_null() {
        if !rt.is_pending() {
            let _raised = rt.raise(
                Exc::SystemError,
                "Objects/object.c:1107: bad argument to internal function",
            );
        }
        return -1;
    }
    let Some(op) = rich_op(op) else {
        let _raised = bad_internal_call(rt);
        return -1;
    };
    // Identity is the C pointer's (checked above): two immediates that crossed separately are
    // distinct objects, so `nan == nan` is false as for two CPython float objects.
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values2(rt, v, w) }.and_then(|(a, b)| {
        let result = compare::rich_compare(rt, a, b, op)?;
        if result.is_bool() {
            return Ok(result.as_bool());
        }
        number::truthy(rt, result)
    });
    mirror::ret_bool(result)
}

/// `PyObject_Hash`: `hash(v)`, -1 on error (a hash of -1 is reported as -2).
///
/// # Safety
/// Exported-function contract; `v` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Hash(v: *mut PyObject) -> Py_hash_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| hashing::hash(rt, value));
    result.map_or(-1, |hash| hash as Py_hash_t)
}

/// `PyObject_HashNotImplemented`: `TypeError: unhashable type: 'T'`; -1.
///
/// # Safety
/// Exported-function contract; `v` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_HashNotImplemented(v: *mut PyObject) -> Py_hash_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let name = unsafe { type_name(v, 200) };
    let _raised = rt.raise(Exc::TypeError, format_args!("unhashable type: '{name}'"));
    -1
}

// ---------------------------------------------------------------------------------------------
// Conversions and truth
// ---------------------------------------------------------------------------------------------

/// `PyObject_Repr`: `repr(v)`; `'<NULL>'` for a null `v`.
///
/// # Safety
/// Exported-function contract; `v` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Repr(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        // SAFETY: exported-function contract.
        return unsafe { ret_text(rt, "<NULL>") };
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| repr::repr(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_Str`: `str(v)`; `'<NULL>'` for a null `v`.
///
/// # Safety
/// Exported-function contract; `v` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Str(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        // SAFETY: exported-function contract.
        return unsafe { ret_text(rt, "<NULL>") };
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| repr::to_str(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_ASCII`: `ascii(v)`; `'<NULL>'` for a null `v`.
///
/// # Safety
/// Exported-function contract; `v` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_ASCII(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        // SAFETY: exported-function contract.
        return unsafe { ret_text(rt, "<NULL>") };
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| repr::ascii(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `bytes(v)` as `PyObject_Bytes` computes it: exact bytes as is, `__bytes__`, then
/// `PyBytes_FromObject` (buffers, lists, tuples, iterables of ints; never `str` or an int).
fn to_bytes(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if rt.is_exact(value, BuiltinType::Bytes) {
        return Ok(value);
    }
    if let Some(method) = slots::lookup_special(rt, value, Name::Bytes)? {
        let result = call::call(rt, method, &[], Value::NONE)?;
        if rt.has_type_flags(result, TypeFlags::BYTES_SUBCLASS) {
            return Ok(result);
        }
        let ty = rt.type_of(value);
        let owner = objects::typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{owner}.__bytes__() must return a bytes, not {}",
                rt.type_name(result)
            ),
        ));
    }
    let bytes_type = rt.ty(BuiltinType::Bytes).value(rt);
    if rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS)
        || rt.has_type_flags(value, TypeFlags::BYTEARRAY_SUBCLASS)
        || rt.is_exact(value, BuiltinType::MemoryView)
        || rt.is_exact(value, BuiltinType::List)
        || rt.is_exact(value, BuiltinType::Tuple)
    {
        return call::call(rt, bytes_type, &[value], Value::NONE);
    }
    if !rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        match container::iter(rt, value) {
            Ok(iterator) => return call::call(rt, bytes_type, &[iterator], Value::NONE),
            Err(_) if rt.catch(Exc::TypeError) => {}
            Err(raised) => return Err(raised),
        }
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("cannot convert '{}' object to bytes", rt.type_name(value)),
    ))
}

/// `PyObject_Bytes`: `bytes(v)` (CPython's rules); `b'<NULL>'` for a null `v`.
///
/// # Safety
/// Exported-function contract; `v` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Bytes(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = if v.is_null() {
        bytes::from_bytes(rt, b"<NULL>")
    } else {
        // SAFETY: valid object (caller contract).
        unsafe { mirror::value(rt, v) }.and_then(|value| to_bytes(rt, value))
    };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_IsTrue`: `bool(v)` as 1/0, -1 on error.
///
/// # Safety
/// Exported-function contract; `v` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_IsTrue(v: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| number::truthy(rt, value));
    mirror::ret_bool(result)
}

/// `PyObject_Not`: `not v` as 1/0, -1 on error.
///
/// # Safety
/// Exported-function contract; `v` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Not(v: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    match unsafe { PyObject_IsTrue(v) } {
        -1 => -1,
        truth => c_int::from(truth == 0),
    }
}

// ---------------------------------------------------------------------------------------------
// dir, print, file descriptors, iteration helpers
// ---------------------------------------------------------------------------------------------

/// `dir(value)`: the sorted list of `type(value).__dir__(value)`.
fn dir_object(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let Some(method) = slots::lookup_special(rt, value, Name::Dir)? else {
        return Err(rt.raise(Exc::TypeError, "object does not provide __dir__"));
    };
    let names = call::call(rt, method, &[], Value::NONE)?;
    let result = list::from_slice(rt, &[])?;
    let Some(items) = Gc::<list::List>::downcast(result) else {
        return Err(bad_internal_call(rt));
    };
    list::extend(rt, items, names)?;
    list::sort(rt, items, Value::NONE, false)?;
    Ok(result)
}

/// `PyObject_Dir`: `dir(obj)`, or `dir()` of the calling Python frame when `obj` is null.
///
/// # Safety
/// Exported-function contract; `obj` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Dir(obj: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = if obj.is_null() {
        rt.import_module("builtins").and_then(|builtins| {
            let name = intern::intern_static(rt, "dir")?;
            let dir = attribute::getattr(rt, builtins, name)?;
            call::call(rt, dir, &[], Value::NONE)
        })
    } else {
        // SAFETY: valid object (caller contract).
        unsafe { mirror::value(rt, obj) }.and_then(|value| dir_object(rt, value))
    };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// Writes `data` to `fp`; false on a short write.
///
/// # Safety
/// `fp` is a valid `FILE*`.
unsafe fn write_file(fp: *mut libc::FILE, data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    // SAFETY: `fp` is a valid stream and `data` a readable buffer of that length.
    unsafe { libc::fwrite(data.as_ptr().cast(), 1, data.len(), fp) == data.len() }
}

/// `OSError(errno, strerror(errno))` for the current `errno` (`PyErr_SetFromErrno`).
fn raise_errno(rt: &mut Rt) -> Raised {
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    // SAFETY: `strerror` returns a valid C string for any value.
    let text = unsafe { CStr::from_ptr(libc::strerror(errno)) }
        .to_string_lossy()
        .into_owned();
    let args = string::from_str(rt, &text).and_then(|text| {
        let code = Value::int(i64::from(errno)).unwrap_or(Value::NONE);
        tuple::from_slice(rt, &[code, text])
    });
    match args {
        Ok(args) => rt.raise(Exc::OSError, ErrArg::Args(args)),
        Err(raised) => raised,
    }
}

/// The text `PyObject_Print` writes for `op` (repr, or str with `Py_PRINT_RAW`), as UTF-8.
///
/// # Safety
/// After [`crate::init`]; `op` is a valid object.
unsafe fn print_text(rt: &mut Rt, op: *mut PyObject, flags: c_int) -> PyResult<Vec<u8>> {
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    let text = if flags & Py_PRINT_RAW != 0 {
        repr::to_str(rt, value)?
    } else {
        repr::repr(rt, value)?
    };
    let Some(text) = Gc::<Str>::downcast(text) else {
        return Err(bad_internal_call(rt));
    };
    let encoding = intern::intern_static(rt, "utf-8")?;
    let errors = intern::intern_static(rt, "strict")?;
    string::encode(rt, text, encoding, errors)
}

/// `PyObject_Print`: writes `repr(op)` (or `str(op)` with `Py_PRINT_RAW`) to `fp`; `<nil>` for
/// a null `op`. 0, or -1 with `OSError` when the stream reports an error.
///
/// # Safety
/// Exported-function contract; `op` null or valid, `fp` a valid `FILE*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Print(
    op: *mut PyObject,
    fp: *mut libc::FILE,
    flags: c_int,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if rt.check_native_stack(" printing an object").is_err() {
        return -1;
    }
    // SAFETY: valid stream (caller contract).
    unsafe { libc::clearerr(fp) };
    let written = if op.is_null() {
        // SAFETY: valid stream.
        unsafe { write_file(fp, b"<nil>") }
    } else {
        // `Py_REFCNT` is the unsigned 32-bit count, so only 0 is `<= 0` (immortal objects print
        // normally).
        // SAFETY: valid object.
        let count = unsafe { refcnt::count(op) };
        if count == 0 {
            let text = format!("<refcnt 0 at {op:p}>");
            // SAFETY: valid stream.
            unsafe { write_file(fp, text.as_bytes()) }
        } else {
            // SAFETY: valid object.
            match unsafe { print_text(rt, op, flags) } {
                // SAFETY: valid stream.
                Ok(text) => unsafe { write_file(fp, &text) },
                Err(_) => return -1,
            }
        }
    };
    // SAFETY: valid stream.
    if !written || unsafe { libc::ferror(fp) } != 0 {
        let _raised = raise_errno(rt);
        // SAFETY: valid stream.
        unsafe { libc::clearerr(fp) };
        return -1;
    }
    0
}

/// `PyObject_Dump` (`_PyObject_Dump`): address, count, type and repr of `op` on stderr, for
/// debugging; a pending exception is preserved.
///
/// # Safety
/// Exported-function contract; `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Dump(op: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let (count, tp) = unsafe { (refcnt::count(op), (*op).ob_type) };
    let name = if tp.is_null() {
        String::from("NULL")
    } else {
        // SAFETY: valid object with a type.
        unsafe { type_name(op, usize::MAX) }
    };
    let mut stderr = std::io::stderr().lock();
    let _ = write!(
        stderr,
        "object address  : {op:p}\nobject refcount : {count}\nobject type     : {tp:p}\n\
         object type name: {name}\nobject repr     : "
    );
    let _ = stderr.flush();
    let pending = rt.is_pending().then(|| rt.take_exception());
    // SAFETY: valid object.
    let text = unsafe { print_text(rt, op, 0) };
    rt.clear_exception();
    if let Some(exception) = pending {
        let _raised = rt.raise_value(exception);
    }
    if let Ok(text) = text {
        let _ = stderr.write_all(&text);
    }
    let _ = stderr.write_all(b"\n");
    let _ = stderr.flush();
}

/// The C `int` of an int instance (`PyLong_AsInt`): `OverflowError` out of range.
fn as_c_int(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let exact = int::to_exact(rt, value)?;
    int::to_i64(exact)
        .and_then(|n| c_int::try_from(n).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// True for instances of `int` (subclasses and `bool` included).
fn is_int(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool() || value.is_bigint() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
}

/// The file descriptor of an int or of an object with `fileno()`.
fn file_descriptor(rt: &mut Rt, value: Value) -> PyResult<c_int> {
    let fd = if is_int(rt, value) {
        if value.is_bool() {
            rt.warn(Exc::RuntimeWarning, "bool is used as a file descriptor", 1)?;
        }
        as_c_int(rt, value)?
    } else {
        let name = intern::intern_static(rt, "fileno")?;
        let Some(method) = attribute::getattr_opt(rt, value, name)? else {
            return Err(rt.raise(
                Exc::TypeError,
                "argument must be an int, or have a fileno() method.",
            ));
        };
        let fd = call::call(rt, method, &[], Value::NONE)?;
        if !is_int(rt, fd) {
            let ty = rt.type_of(value);
            let owner = objects::typeops::fully_qualified_name(rt, ty)?;
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{owner}.fileno() must return an int, not {}",
                    rt.type_name(fd)
                ),
            ));
        }
        as_c_int(rt, fd)?
    };
    if fd < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format_args!("file descriptor cannot be a negative integer ({fd})"),
        ));
    }
    Ok(fd)
}

/// `PyObject_AsFileDescriptor`: the descriptor of an int or of `o.fileno()`; -1 on error.
///
/// # Safety
/// Exported-function contract; `o` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_AsFileDescriptor(o: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, o) }.and_then(|value| file_descriptor(rt, value));
    result.unwrap_or(-1)
}

/// `PyObject_SelfIter`: a new reference to `obj` (the `tp_iter` of iterators).
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn PyObject_SelfIter(obj: *mut PyObject) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    unsafe { refcnt::incref(obj) };
    obj
}

/// `_PyObject_NextNotImplemented`: the `tp_iternext` of types that are not iterators;
/// `TypeError: 'T' object is not iterable`, null. [`crate::abstract_::PyIter_Check`] treats it
/// as no `tp_iternext`.
///
/// # Safety
/// Exported-function contract; `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_NextNotImplemented(obj: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let name = unsafe { type_name(obj, 200) };
    let _raised = rt.raise(Exc::TypeError, format!("'{name}' object is not iterable"));
    null_mut()
}

/// `Py_ReprEnter`: 1 when a repr of `obj` is already in progress, else 0 (and `obj` is
/// recorded until [`Py_ReprLeave`]); -1 on error. Shares x2's in-progress repr list.
///
/// # Safety
/// Exported-function contract; `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_ReprEnter(obj: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    match unsafe { mirror::value(rt, obj) } {
        Ok(value) => c_int::from(rt.repr_enter(value)),
        Err(_) => -1,
    }
}

/// `Py_ReprLeave`: ends the repr of `obj` begun by [`Py_ReprEnter`]; keeps a pending exception.
///
/// # Safety
/// Exported-function contract; `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_ReprLeave(obj: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let pending = rt.is_pending().then(|| rt.take_exception());
    // SAFETY: valid object (caller contract).
    if let Ok(value) = unsafe { mirror::value(rt, obj) } {
        rt.repr_leave(value);
    }
    if let Some(exception) = pending {
        rt.clear_exception();
        let _raised = rt.raise_value(exception);
    }
}

// ---------------------------------------------------------------------------------------------
// Type data
// ---------------------------------------------------------------------------------------------

/// The start of the data `cls` adds to its base in `obj` (PEP 697).
///
/// # Safety
/// `obj` is an instance of `cls`, a valid type.
unsafe fn type_data(obj: *mut PyObject, cls: *mut PyTypeObject) -> *mut c_void {
    // SAFETY: valid type (caller contract); its base is null or a valid type.
    let base_size = unsafe {
        let base = (*cls).tp_base;
        if base.is_null() {
            0
        } else {
            (*base).tp_basicsize
        }
    };
    let offset =
        (base_size.max(0) as usize).next_multiple_of(crate::types::spec::MAX_ALIGN as usize);
    obj.cast::<u8>().wrapping_add(offset).cast()
}

/// `PyObject_GetTypeData`: the instance data `cls` (created with a negative
/// `PyType_Spec.basicsize`) adds to its base.
///
/// # Safety
/// `obj` is an instance of `cls`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetTypeData(
    obj: *mut PyObject,
    cls: *mut PyTypeObject,
) -> *mut c_void {
    // SAFETY: forwarded caller contract.
    unsafe { type_data(obj, cls) }
}

/// `PyObject_GetTypeData_DuringGC`: [`PyObject_GetTypeData`], callable from `tp_traverse`.
///
/// # Safety
/// `obj` is an instance of `cls`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetTypeData_DuringGC(
    obj: *mut PyObject,
    cls: *mut PyTypeObject,
) -> *mut c_void {
    // SAFETY: forwarded caller contract.
    unsafe { type_data(obj, cls) }
}

/// The items after `tp_basicsize` of a `Py_TPFLAGS_ITEMS_AT_END` type, or null.
///
/// # Safety
/// `obj` is a valid object.
unsafe fn item_data(obj: *mut PyObject) -> Option<*mut c_void> {
    // SAFETY: valid object and type (caller contract).
    unsafe {
        let tp = (*obj).ob_type;
        if (*tp).tp_flags & Py_TPFLAGS_ITEMS_AT_END == 0 {
            return None;
        }
        Some(obj.cast::<u8>().wrapping_offset((*tp).tp_basicsize).cast())
    }
}

/// `PyObject_GetItemData`: the variable-size items of a `Py_TPFLAGS_ITEMS_AT_END` instance;
/// `TypeError` (null) for other types.
///
/// # Safety
/// Exported-function contract; `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetItemData(obj: *mut PyObject) -> *mut c_void {
    // SAFETY: valid object (caller contract).
    if let Some(data) = unsafe { item_data(obj) } {
        return data;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let name = unsafe { type_name(obj, usize::MAX) };
    let _raised = rt.raise(
        Exc::TypeError,
        format_args!("type '{name}' does not have Py_TPFLAGS_ITEMS_AT_END"),
    );
    null_mut()
}

/// `PyObject_GetItemData_DuringGC`: [`PyObject_GetItemData`] without raising (null for other
/// types), callable from `tp_traverse`.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetItemData_DuringGC(obj: *mut PyObject) -> *mut c_void {
    // SAFETY: valid object (caller contract).
    unsafe { item_data(obj) }.unwrap_or(null_mut())
}

// ---------------------------------------------------------------------------------------------
// `marshal.h`: the stable-ABI string forms, over the interpreter's `marshal` module (its
// `loads`/`dumps` are CPython's `PyMarshal_ReadObjectFromString` and
// `_PyMarshal_WriteObjectToString(x, version, 1)`, audit events included).

/// Calls `marshal.<name>(args...)`.
fn marshal_call(rt: &mut Rt, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let module = rt.import_module("marshal")?;
    let key = intern::intern_static(rt, name)?;
    let function = attribute::getattr(rt, module, key)?;
    call::call(rt, function, args, Value::NONE)
}

/// `PyMarshal_ReadObjectFromString`: the object marshalled in `s[:len]` (code objects
/// allowed; extra bytes ignored), or NULL with `EOFError`, `ValueError` or `TypeError`.
///
/// # Safety
/// `s` points at `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMarshal_ReadObjectFromString(
    s: *const c_char,
    len: crate::ffi::Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let len = usize::try_from(len).unwrap_or(0);
    let data: &[u8] = if len == 0 || s.is_null() {
        &[]
    } else {
        // SAFETY: `len` readable bytes (caller contract).
        unsafe { core::slice::from_raw_parts(s.cast::<u8>(), len) }
    };
    let result = bytes::from_bytes(rt, data).and_then(|data| marshal_call(rt, "loads", &[data]));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyMarshal_WriteObjectToString`: `marshal.dumps(x, version)` (new bytes reference).
///
/// # Safety
/// `x` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMarshal_WriteObjectToString(
    x: *mut PyObject,
    version: c_int,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid object (caller contract).
        let value = unsafe { mirror::value(rt, x) }?;
        let version = int::from_i64(rt, i64::from(version))?;
        marshal_call(rt, "dumps", &[value, version])
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}
