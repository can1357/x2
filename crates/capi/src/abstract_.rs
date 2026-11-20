//! `abstract.h` (non-number part), `iterobject.h` and `Py_GenericAlias`: lengths, items, the
//! iterator protocol, the sequence and mapping protocols, `isinstance`/`issubclass`.
//!
//! The decisions CPython takes on the slot suites of `Py_TYPE(o)` (`sq_item` or only
//! `mp_subscript`, `tp_iternext`, …) are taken on the same `PyTypeObject` fields, which the type
//! bridge keeps exact for every type (`docs/contracts/capi.md` §8). The operations themselves
//! call the C slot directly for types defined by an extension (as CPython's `abstract.c`
//! does), and the `objects` protocols for every other value, which give the same results for
//! x2's builtins and classes without a round trip through C.

use core::ffi::{c_char, c_int};
use core::ptr::null_mut;

use abi::Value;
use objects::descr::NativeFunction;
use objects::dict::Dict;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, Slot, TypeFlags, attribute, call, compare,
    container, dict, intern, list, number, repr, seqiter, typeops,
};

use crate::ffi::{
    PYGEN_ERROR, PYGEN_NEXT, PYGEN_RETURN, Py_TPFLAGS_DICT_SUBCLASS, Py_ssize_t, PyAsyncMethods,
    PyMappingMethods, PyObject, PySendResult, PySequenceMethods, PyTypeObject,
};
use crate::object::{bad_internal_call, null_error, str_from_c, type_name};
use crate::{CallScope, mirror, refcnt, statics};

/// `Py_TYPE(op)`.
///
/// # Safety
/// `op` is a valid object.
const unsafe fn tp(op: *mut PyObject) -> *mut PyTypeObject {
    // SAFETY: caller contract.
    unsafe { (*op).ob_type }
}

/// `Py_TYPE(op)->tp_as_sequence`.
///
/// # Safety
/// `op` is a valid object whose type outlives the returned reference.
unsafe fn sq<'a>(op: *mut PyObject) -> Option<&'a PySequenceMethods> {
    // SAFETY: a type's suite pointer is null or valid while the type lives.
    unsafe { (*tp(op)).tp_as_sequence.as_ref() }
}

/// `Py_TYPE(op)->tp_as_mapping`.
///
/// # Safety
/// As for [`sq`].
unsafe fn mp<'a>(op: *mut PyObject) -> Option<&'a PyMappingMethods> {
    // SAFETY: as for `sq`.
    unsafe { (*tp(op)).tp_as_mapping.as_ref() }
}

/// `Py_TYPE(op)->tp_as_async`.
///
/// # Safety
/// As for [`sq`].
unsafe fn am<'a>(op: *mut PyObject) -> Option<&'a PyAsyncMethods> {
    // SAFETY: as for `sq`.
    unsafe { (*tp(op)).tp_as_async.as_ref() }
}

/// True when `Py_TYPE(op)` is defined by an extension: its slots are the implementation and
/// are called directly.
///
/// # Safety
/// `op` is a valid object.
unsafe fn native(op: *mut PyObject) -> bool {
    // SAFETY: valid object, so a valid type.
    unsafe { crate::types::is_c_defined(tp(op)) }
}

/// Runs a call into C code while `rt` is lent to it (`docs/contracts/capi.md` §3.3).
fn in_scope<R>(rt: &mut Rt, f: impl FnOnce() -> R) -> R {
    let _scope = CallScope::enter(rt);
    f()
}

/// `TypeError` with `format` applied to `Py_TYPE(op)->tp_name` cut to 200 bytes; returns
/// the token for `Err`.
///
/// # Safety
/// `op` is a valid object.
unsafe fn type_error(rt: &mut Rt, op: *mut PyObject, before: &str, after: &str) -> objects::Raised {
    // SAFETY: caller contract.
    let name = unsafe { type_name(op, 200) };
    rt.raise(Exc::TypeError, format!("{before}{name}{after}"))
}

/// The `int` of a machine index.
fn index_value(rt: &mut Rt, index: isize) -> PyResult<Value> {
    objects::int::from_i64(rt, index as i64)
}

/// The x2 length of a value (`len(v)`), as `Py_ssize_t`.
fn length(rt: &mut Rt, value: Value) -> PyResult<isize> {
    container::len(rt, value).map(|n| n as isize)
}

// ---------------------------------------------------------------------------------------------
// Any object
// ---------------------------------------------------------------------------------------------

/// `PyObject_Type`: a new reference to `type(o)`.
///
/// # Safety
/// Exported-function contract; `o` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Type(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, o) }.map(|value| rt.type_of(value).value(rt));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_Size`: `len(o)`; -1 on error.
///
/// # Safety
/// Exported-function contract; `o` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Size(o: *mut PyObject) -> Py_ssize_t {
    if o.is_null() {
        // SAFETY: exported-function contract.
        let _raised = null_error(unsafe { crate::rt() });
        return -1;
    }
    // SAFETY: valid object (caller contract).
    unsafe {
        if native(o) {
            if let Some(len) = sq(o).and_then(|m| m.sq_length) {
                return len(o);
            }
            return PyMapping_Size(o);
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, o) }.and_then(|value| length(rt, value));
    mirror::ret_ssize(result)
}

/// `PyObject_Length`: [`PyObject_Size`].
///
/// # Safety
/// As for [`PyObject_Size`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Length(o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { PyObject_Size(o) }
}

/// `PyObject_LengthHint`: `operator.length_hint(o, default)`; -1 on error.
///
/// # Safety
/// Exported-function contract; `o` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_LengthHint(o: *mut PyObject, default: Py_ssize_t) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, o) }
        .and_then(|value| container::length_hint(rt, value, default));
    mirror::ret_ssize(result)
}

/// An item key as `PyObject_GetItem` sees it for a type with sequence slots only.
enum SeqKey {
    /// An index-like key, converted (`IndexError` when it does not fit).
    Index(Py_ssize_t),
    /// A key without `__index__`.
    NotIndex,
    /// The conversion raised.
    Failed,
}

/// Classifies and converts `key` (`_PyIndex_Check`, `PyNumber_AsSsize_t(key, IndexError)`).
///
/// # Safety
/// Exported-function contract; `key` is a valid object.
unsafe fn sequence_key(key: *mut PyObject) -> SeqKey {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (caller contract).
    let Ok(value) = (unsafe { mirror::value(rt, key) }) else {
        return SeqKey::Failed;
    };
    if !(value.is_int_or_bool()
        || value.is_bigint()
        || rt.type_of(value).slot(Slot::Index).is_some())
    {
        return SeqKey::NotIndex;
    }
    match number::index_isize(rt, value, Some(Exc::IndexError)) {
        Ok(index) => SeqKey::Index(index),
        Err(_) => SeqKey::Failed,
    }
}

/// `TypeError: sequence index must be integer, not 'T'` for `key`.
///
/// # Safety
/// Exported-function contract; `key` is a valid object.
unsafe fn key_type_error(key: *mut PyObject) -> objects::Raised {
    // SAFETY: exported-function contract and valid object.
    unsafe {
        type_error(
            crate::rt(),
            key,
            "sequence index must be integer, not '",
            "'",
        )
    }
}

/// `PyObject_SetItem`/`PyObject_DelItem` (`v` null) on an extension type through its own
/// slots; `None` when the type has neither assignment path (the generic error follows).
///
/// # Safety
/// Exported-function contract; `o`, `key` valid, `v` null or valid.
unsafe fn native_assign(o: *mut PyObject, key: *mut PyObject, v: *mut PyObject) -> Option<c_int> {
    // SAFETY: valid objects; the slots are the type's own.
    unsafe {
        if let Some(assign) = mp(o).and_then(|m| m.mp_ass_subscript) {
            return Some(assign(o, key, v));
        }
        let m = sq(o)?;
        Some(match sequence_key(key) {
            SeqKey::Index(index) => PySequence_SetItem(o, index, v),
            SeqKey::Failed => -1,
            SeqKey::NotIndex if m.sq_ass_item.is_some() => {
                let _raised = key_type_error(key);
                -1
            }
            SeqKey::NotIndex => return None,
        })
    }
}

/// `PyObject_GetItem`: `o[key]` (new reference).
///
/// # Safety
/// Exported-function contract; `o` and `key` are null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetItem(o: *mut PyObject, key: *mut PyObject) -> *mut PyObject {
    if !o.is_null() && !key.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(o) } {
            // SAFETY: valid objects; the slots are the type's own.
            unsafe {
                if let Some(subscript) = mp(o).and_then(|m| m.mp_subscript) {
                    return subscript(o, key);
                }
                if sq(o).is_some_and(|m| m.sq_item.is_some()) {
                    return match sequence_key(key) {
                        SeqKey::Index(index) => PySequence_GetItem(o, index),
                        SeqKey::Failed => null_mut(),
                        SeqKey::NotIndex => {
                            let _raised = key_type_error(key);
                            null_mut()
                        }
                    };
                }
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() || key.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { values(rt, o, key) }.and_then(|(object, key)| container::getitem(rt, object, key));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// The x2 values of two valid objects.
///
/// # Safety
/// Both are valid objects; after [`crate::init`].
unsafe fn values(rt: &mut Rt, a: *mut PyObject, b: *mut PyObject) -> PyResult<(Value, Value)> {
    // SAFETY: caller contract.
    unsafe { Ok((mirror::value(rt, a)?, mirror::value(rt, b)?)) }
}

/// `o[key] = value` (`Some`) or `del o[key]` (`None`) on x2 values.
///
/// # Safety
/// Valid objects; after [`crate::init`].
unsafe fn store_item(
    rt: &mut Rt,
    o: *mut PyObject,
    key: Value,
    value: *mut PyObject,
) -> PyResult<()> {
    // SAFETY: caller contract.
    let object = unsafe { mirror::value(rt, o) }?;
    if value.is_null() {
        return container::delitem(rt, object, key);
    }
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, value) }?;
    container::setitem(rt, object, key, value)
}

/// `PyObject_SetItem`: `o[key] = v`; 0 or -1.
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_SetItem(
    o: *mut PyObject,
    key: *mut PyObject,
    v: *mut PyObject,
) -> c_int {
    if !o.is_null() && !key.is_null() && !v.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(o) } {
            // SAFETY: valid objects (caller contract).
            if let Some(rc) = unsafe { native_assign(o, key, v) } {
                return rc;
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() || key.is_null() || v.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { mirror::value(rt, key) }.and_then(|key| unsafe { store_item(rt, o, key, v) });
    mirror::ret_int(result)
}

/// `PyObject_DelItem`: `del o[key]`; 0 or -1.
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelItem(o: *mut PyObject, key: *mut PyObject) -> c_int {
    if !o.is_null() && !key.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(o) } {
            // SAFETY: valid objects (caller contract).
            if let Some(rc) = unsafe { native_assign(o, key, null_mut()) } {
                return rc;
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() || key.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid objects (caller contract).
    let result = unsafe { mirror::value(rt, key) }
        .and_then(|key| unsafe { store_item(rt, o, key, null_mut()) });
    mirror::ret_int(result)
}

/// `PyObject_DelItemString`: `del o[key]` with a C string key; 0 or -1.
///
/// # Safety
/// Exported-function contract; `o` null or valid, `key` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_DelItemString(o: *mut PyObject, key: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() || key.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid C string and object (caller contract).
    let result = unsafe { str_from_c(rt, key) }
        .and_then(|key| unsafe { store_item(rt, o, key, null_mut()) });
    mirror::ret_int(result)
}

/// `PyObject_Format`: `format(obj, format_spec)`; a null spec is `''`.
///
/// # Safety
/// Exported-function contract; `obj` valid, `format_spec` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Format(
    obj: *mut PyObject,
    format_spec: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { format_object(rt, obj, format_spec) };
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `format(obj, format_spec)` with CPython's `SystemError` for a non-str spec.
///
/// # Safety
/// After [`crate::init`]; `obj` valid, `format_spec` null or valid.
unsafe fn format_object(
    rt: &mut Rt,
    obj: *mut PyObject,
    format_spec: *mut PyObject,
) -> PyResult<Value> {
    let spec = if format_spec.is_null() {
        rt.shared().consts.empty_str
    } else {
        // SAFETY: valid object (caller contract).
        let spec = unsafe { mirror::value(rt, format_spec) }?;
        if !rt.has_type_flags(spec, TypeFlags::STR_SUBCLASS) {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!(
                    "Format specifier must be a string, not {}",
                    rt.type_name(spec)
                ),
            ));
        }
        spec
    };
    // SAFETY: valid object (caller contract).
    let value = unsafe { mirror::value(rt, obj) }?;
    repr::format(rt, value, spec)
}

/// `PyObject_IsInstance`: `isinstance(inst, cls)`; 1, 0 or -1.
///
/// # Safety
/// Exported-function contract; both are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_IsInstance(inst: *mut PyObject, cls: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { values(rt, inst, cls) }.and_then(|(inst, cls)| typeops::isinstance(rt, inst, cls));
    mirror::ret_bool(result)
}

/// `PyObject_IsSubclass`: `issubclass(derived, cls)`; 1, 0 or -1.
///
/// # Safety
/// Exported-function contract; both are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_IsSubclass(derived: *mut PyObject, cls: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values(rt, derived, cls) }
        .and_then(|(derived, cls)| typeops::issubclass(rt, derived, cls));
    mirror::ret_bool(result)
}

// ---------------------------------------------------------------------------------------------
// Iterators
// ---------------------------------------------------------------------------------------------

/// True when the x2 value is an iterator (its type has `__next__` or a native next body).
fn x2_is_iterator(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    ty.slot(Slot::Next).is_some() || ty.iternext.get().is_some()
}

/// `PyObject_GetIter`: `iter(o)` (new reference).
///
/// # Safety
/// Exported-function contract; `o` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetIter(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    if unsafe { native(o) } {
        // SAFETY: valid object; the slot is the type's own.
        unsafe {
            let Some(iter) = (*tp(o)).tp_iter else {
                if PySequence_Check(o) != 0 {
                    return PySeqIter_New(o);
                }
                let _raised = type_error(crate::rt(), o, "'", "' object is not iterable");
                return null_mut();
            };
            let result = iter(o);
            if !result.is_null() && PyIter_Check(result) == 0 {
                let rt = crate::rt();
                let name = type_name(result, 100);
                let _raised = rt.raise(
                    Exc::TypeError,
                    format!("iter() returned non-iterator of type '{name}'"),
                );
                refcnt::decref(result);
                return null_mut();
            }
            return result;
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, o) }.and_then(|value| container::iter(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyObject_GetAIter`: `aiter(o)` (new reference).
///
/// # Safety
/// Exported-function contract; `o` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GetAIter(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: valid object (caller contract).
    if unsafe { native(o) } {
        // SAFETY: valid object; the slot is the type's own.
        unsafe {
            let Some(aiter) = am(o).and_then(|m| m.am_aiter) else {
                let _raised = type_error(crate::rt(), o, "'", "' object is not an async iterable");
                return null_mut();
            };
            let result = aiter(o);
            if !result.is_null() && PyAIter_Check(result) == 0 {
                let rt = crate::rt();
                let name = type_name(result, 100);
                let _raised = rt.raise(
                    Exc::TypeError,
                    format!("aiter() returned not an async iterator of type '{name}'"),
                );
                refcnt::decref(result);
                return null_mut();
            }
            return result;
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, o) }.and_then(|value| {
        let Some(iterator) = call::call_slot(rt, Slot::AIter, value, &[])? else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("'{}' object is not an async iterable", rt.type_name(value)),
            ));
        };
        if rt.type_of(iterator).slot(Slot::ANext).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "aiter() returned not an async iterator of type '{}'",
                    rt.type_name(iterator)
                ),
            ));
        }
        Ok(iterator)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// True for a set `tp_iternext`/`am_anext` other than `_PyObject_NextNotImplemented`.
#[expect(
    clippy::used_underscore_items,
    reason = "the address of CPython's exported `_PyObject_NextNotImplemented` is the marker"
)]
fn is_iternext(slot: Option<UnarySlot>) -> bool {
    let not_implemented: UnarySlot = crate::object::_PyObject_NextNotImplemented;
    slot.is_some_and(|f| !core::ptr::fn_addr_eq(f, not_implemented))
}

/// The function type of `tp_iternext` and `am_anext`.
type UnarySlot = unsafe extern "C" fn(*mut PyObject) -> *mut PyObject;

/// `PyIter_Check`: 1 when `Py_TYPE(obj)->tp_iternext` is set (and not
/// `_PyObject_NextNotImplemented`).
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyIter_Check(obj: *mut PyObject) -> c_int {
    // SAFETY: valid object (caller contract).
    c_int::from(is_iternext(unsafe { (*tp(obj)).tp_iternext }))
}

/// `PyAIter_Check`: 1 when `Py_TYPE(obj)->tp_as_async->am_anext` is set.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyAIter_Check(obj: *mut PyObject) -> c_int {
    // SAFETY: valid object (caller contract).
    c_int::from(unsafe { am(obj) }.is_some_and(|m| is_iternext(m.am_anext)))
}

/// CPython's `iternext()`: 1 with `*item`, 0 when exhausted (a `StopIteration` is cleared),
/// -1 with an exception.
///
/// # Safety
/// Exported-function contract; `iter` is a valid object, `item` a valid pointer.
unsafe fn iternext(iter: *mut PyObject, item: *mut *mut PyObject) -> c_int {
    // SAFETY: valid object (caller contract).
    if unsafe { native(iter) } {
        // SAFETY: valid object; the slot is the type's own.
        let next = unsafe { (*tp(iter)).tp_iternext };
        let Some(next) = next else {
            // SAFETY: valid pointer.
            unsafe { *item = null_mut() };
            // SAFETY: exported-function contract; valid object.
            let _raised =
                unsafe { type_error(crate::rt(), iter, "'", "' object is not an iterator") };
            return -1;
        };
        // SAFETY: the type's own slot.
        let result = unsafe { next(iter) };
        // SAFETY: valid pointer.
        unsafe { *item = result };
        if !result.is_null() {
            return 1;
        }
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        if !rt.is_pending() || rt.catch(Exc::StopIteration) {
            return 0;
        }
        return -1;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object.
    let step = unsafe { mirror::value(rt, iter) }.and_then(|value| container::next(rt, value));
    let (object, rc) = match step {
        // SAFETY: exported-function contract.
        Ok(Some(value)) => match unsafe { mirror::new_ref(rt, value) } {
            op if op.is_null() => (op, -1),
            op => (op, 1),
        },
        Ok(None) => (null_mut(), 0),
        Err(_) => (null_mut(), -1),
    };
    // SAFETY: valid pointer.
    unsafe { *item = object };
    rc
}

/// `PyIter_NextItem`: 1 and `*item` = the next item, 0 and null when exhausted, -1 and null
/// on error (`TypeError` when `iter` is not an iterator).
///
/// # Safety
/// Exported-function contract; `iter` valid, `item` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyIter_NextItem(iter: *mut PyObject, item: *mut *mut PyObject) -> c_int {
    // SAFETY: valid object (caller contract).
    if unsafe { (*tp(iter)).tp_iternext.is_none() } {
        // SAFETY: valid pointer.
        unsafe { *item = null_mut() };
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        // SAFETY: valid object.
        let name = unsafe { mirror::value(rt, iter) }.and_then(|value| {
            let ty = rt.type_of(value);
            typeops::fully_qualified_name(rt, ty)
        });
        if let Ok(name) = name {
            let _raised = rt.raise(
                Exc::TypeError,
                format!("expected an iterator, got '{name}'"),
            );
        }
        return -1;
    }
    // SAFETY: forwarded caller contract.
    unsafe { iternext(iter, item) }
}

/// `PyIter_Next`: the next item (new reference); null when exhausted (no exception) or on
/// error (exception set).
///
/// # Safety
/// Exported-function contract; `iter` is a valid iterator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyIter_Next(iter: *mut PyObject) -> *mut PyObject {
    let mut item = null_mut();
    // SAFETY: forwarded caller contract; `item` is a local.
    unsafe { iternext(iter, &raw mut item) };
    item
}

/// The value of a pending `StopIteration` (`None` when nothing is pending), CPython's
/// `_PyGen_FetchStopIterationValue`; `Err` for another exception.
fn stop_iteration_value(rt: &mut Rt) -> PyResult<Value> {
    if !rt.is_pending() {
        return Ok(Value::NONE);
    }
    if !rt.pending_matches(Exc::StopIteration) {
        return Err(rt.raised());
    }
    let exception = rt.take_exception();
    let name = intern::intern_static(rt, "value")?;
    attribute::getattr(rt, exception, name)
}

/// `PySendResult` and the object of a finished send step.
///
/// # Safety
/// After [`crate::init`]; `result` is a valid pointer.
unsafe fn send_finish(
    rt: &mut Rt,
    step: PyResult<Option<Value>>,
    result: *mut *mut PyObject,
) -> PySendResult {
    let (code, value) = match step {
        Ok(Some(value)) => (PYGEN_NEXT, Ok(value)),
        Ok(None) => (PYGEN_RETURN, Ok(Value::NONE)),
        Err(_) => (PYGEN_RETURN, stop_iteration_value(rt)),
    };
    let (code, object) = match value {
        // SAFETY: forwarded caller contract.
        Ok(value) => match unsafe { mirror::new_ref(rt, value) } {
            op if op.is_null() => (PYGEN_ERROR, op),
            op => (code, op),
        },
        Err(_) => (PYGEN_ERROR, null_mut()),
    };
    // SAFETY: caller contract.
    unsafe { *result = object };
    code
}

/// `iter.send(arg)` through attribute lookup.
fn call_send(rt: &mut Rt, iterator: Value, arg: Value) -> PyResult<Value> {
    let name = intern::intern_static(rt, "send")?;
    let method = attribute::getattr(rt, iterator, name)?;
    call::call(rt, method, &[arg], Value::NONE)
}

/// `PyIter_Send`: sends `arg` into `iter` (`am_send`, `__next__` for `None`, else `send`):
/// `PYGEN_NEXT` with the yielded value, `PYGEN_RETURN` with the return value, `PYGEN_ERROR`.
///
/// # Safety
/// Exported-function contract; `iter` and `arg` valid, `result` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyIter_Send(
    iter: *mut PyObject,
    arg: *mut PyObject,
    result: *mut *mut PyObject,
) -> PySendResult {
    // SAFETY: valid object (caller contract).
    if unsafe { native(iter) } {
        // SAFETY: the type's own slot.
        if let Some(send) = unsafe { am(iter) }.and_then(|m| m.am_send) {
            // SAFETY: valid arguments (caller contract).
            return unsafe { send(iter, arg, result) };
        }
        // SAFETY: valid objects; the slot is the type's own.
        let next = unsafe { (*tp(iter)).tp_iternext };
        if arg == statics::none()
            && let Some(next) = next
        {
            // SAFETY: the type's own slot.
            let item = unsafe { next(iter) };
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            if !item.is_null() {
                // SAFETY: valid pointer.
                unsafe { *result = item };
                return PYGEN_NEXT;
            }
            let raised = rt.raised();
            // SAFETY: valid pointer.
            return unsafe { send_finish(rt, Err(raised), result) };
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let step = unsafe { values(rt, iter, arg) }.and_then(|(iterator, arg)| {
        if arg.is_none() && x2_is_iterator(rt, iterator) {
            if let Some(step) = container::next_builtin(rt, iterator) {
                return step;
            }
            let Some(method) = rt.type_of(iterator).slot(Slot::Next) else {
                return call_send(rt, iterator, arg).map(Some);
            };
            return call::call_method_value(rt, method, iterator, &[], Value::NONE).map(Some);
        }
        call_send(rt, iterator, arg).map(Some)
    });
    // SAFETY: valid pointer (caller contract).
    unsafe { send_finish(rt, step, result) }
}

/// `PySeqIter_New`: an `iterator` over `seq.__getitem__(0, 1, …)`; `SystemError` when `seq` is
/// not a sequence.
///
/// # Safety
/// Exported-function contract; `seq` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySeqIter_New(seq: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (caller contract).
    if seq.is_null() || unsafe { PySequence_Check(seq) } == 0 {
        let _raised = bad_internal_call(rt);
        return null_mut();
    }
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, seq) }
        .and_then(|value| seqiter::new_sequence_iterator(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyCallIter_New`: `iter(callable, sentinel)`.
///
/// # Safety
/// Exported-function contract; both are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCallIter_New(
    callable: *mut PyObject,
    sentinel: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values(rt, callable, sentinel) }
        .and_then(|(callable, sentinel)| seqiter::new_callable_iterator(rt, callable, sentinel));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `Py_GenericAlias`: `types.GenericAlias(origin, args)`.
///
/// # Safety
/// Exported-function contract; both are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Py_GenericAlias(
    origin: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values(rt, origin, args) }.and_then(|(origin, args)| {
        let types = rt.import_module("types")?;
        let name = intern::intern_static(rt, "GenericAlias")?;
        let alias = attribute::getattr(rt, types, name)?;
        call::call(rt, alias, &[origin, args], Value::NONE)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

// ---------------------------------------------------------------------------------------------
// Sequences
// ---------------------------------------------------------------------------------------------

/// `PySequence_Check`: 1 when `Py_TYPE(s)` has `sq_item` and is not a dict type.
///
/// # Safety
/// `s` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Check(s: *mut PyObject) -> c_int {
    if s.is_null() {
        return 0;
    }
    // SAFETY: valid object (caller contract).
    unsafe {
        if (*tp(s)).tp_flags & Py_TPFLAGS_DICT_SUBCLASS != 0 {
            return 0;
        }
        c_int::from(sq(s).is_some_and(|m| m.sq_item.is_some()))
    }
}

/// `PySequence_Size`: `len(s)` through `sq_length`; -1 on error.
///
/// # Safety
/// Exported-function contract; `s` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Size(s: *mut PyObject) -> Py_ssize_t {
    // SAFETY: null or valid object (caller contract).
    unsafe {
        if s.is_null() {
            let _raised = null_error(crate::rt());
            return -1;
        }
        if let Some(len) = sq(s).and_then(|m| m.sq_length) {
            if native(s) {
                return len(s);
            }
            let rt = crate::rt();
            return mirror::ret_ssize(mirror::value(rt, s).and_then(|value| length(rt, value)));
        }
        let rt = crate::rt();
        if mp(s).is_some_and(|m| m.mp_length.is_some()) {
            let _raised = type_error(rt, s, "", " is not a sequence");
        } else {
            let _raised = type_error(rt, s, "object of type '", "' has no len()");
        }
        -1
    }
}

/// `PySequence_Length`: [`PySequence_Size`].
///
/// # Safety
/// As for [`PySequence_Size`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Length(s: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { PySequence_Size(s) }
}

/// Which `PySequence_*` arithmetic a helper performs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeqOp {
    Concat,
    InPlaceConcat,
}

/// `PySequence_Concat` / `PySequence_InPlaceConcat`.
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
unsafe fn concat(s: *mut PyObject, o: *mut PyObject, op: SeqOp) -> *mut PyObject {
    if !s.is_null() && !o.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(s) }
            // SAFETY: as above.
            && let Some(m) = unsafe { sq(s) }
        {
            let slot = match op {
                SeqOp::InPlaceConcat => m.sq_inplace_concat.or(m.sq_concat),
                SeqOp::Concat => m.sq_concat,
            };
            if let Some(slot) = slot {
                // SAFETY: the type's own slot with valid objects.
                return unsafe { slot(s, o) };
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if s.is_null() || o.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid objects (caller contract).
    let result = unsafe { values(rt, s, o) }.and_then(|(a, b)| match op {
        SeqOp::Concat => number::sequence_concat(rt, a, b),
        SeqOp::InPlaceConcat => number::sequence_inplace_concat(rt, a, b),
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PySequence_Repeat` / `PySequence_InPlaceRepeat`.
///
/// # Safety
/// Exported-function contract; `o` null or valid.
unsafe fn repeat(o: *mut PyObject, count: Py_ssize_t, inplace: bool) -> *mut PyObject {
    if !o.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(o) }
            // SAFETY: as above.
            && let Some(m) = unsafe { sq(o) }
        {
            let slot = if inplace {
                m.sq_inplace_repeat.or(m.sq_repeat)
            } else {
                m.sq_repeat
            };
            if let Some(slot) = slot {
                // SAFETY: the type's own slot with a valid object.
                return unsafe { slot(o, count) };
            }
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, o) }.and_then(|value| {
        if inplace {
            number::sequence_inplace_repeat(rt, value, count)
        } else {
            number::sequence_repeat(rt, value, count)
        }
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PySequence_Concat`: `s + o` for sequences (new reference).
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Concat(s: *mut PyObject, o: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { concat(s, o, SeqOp::Concat) }
}

/// `PySequence_InPlaceConcat`: `s += o` for sequences (new reference to the result).
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_InPlaceConcat(
    s: *mut PyObject,
    o: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { concat(s, o, SeqOp::InPlaceConcat) }
}

/// `PySequence_Repeat`: `o * count` for sequences (new reference).
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Repeat(o: *mut PyObject, count: Py_ssize_t) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { repeat(o, count, false) }
}

/// `PySequence_InPlaceRepeat`: `o *= count` for sequences (new reference to the result).
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_InPlaceRepeat(
    o: *mut PyObject,
    count: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { repeat(o, count, true) }
}

/// The key `PySequence_GetItem`/`SetItem`/`DelItem` pass for an index already adjusted by
/// the length once: CPython hands a still-negative index to `sq_item`/`sq_ass_item` unchanged.
/// A builtin's item slot rejects it like any out-of-range index (x2's dunders would wrap it a
/// second time, so an index past the end stands in for it); `memoryview`'s item slot and
/// Python-level `__getitem__` methods receive it as is.
fn sequence_index(rt: &mut Rt, value: Value, index: Py_ssize_t, slot: Slot) -> PyResult<Value> {
    if index >= 0 {
        return index_value(rt, index);
    }
    let ty = rt.type_of(value);
    let builtin_slot = ty
        .slot(slot)
        .and_then(Gc::<NativeFunction>::downcast)
        .and_then(|function| function.owner())
        .and_then(|owner| owner.builtin.get())
        .is_some_and(|builtin| builtin != BuiltinType::MemoryView);
    index_value(rt, if builtin_slot { Py_ssize_t::MAX } else { index })
}

/// A negative index made relative to `len(s)` when the type has `sq_length` (as
/// `PySequence_GetItem` and friends do before calling `sq_item`/`sq_ass_item`).
///
/// # Safety
/// Exported-function contract; `s` is a valid object.
unsafe fn adjust_index(s: *mut PyObject, index: Py_ssize_t) -> PyResult<Py_ssize_t> {
    if index >= 0 {
        return Ok(index);
    }
    // SAFETY: valid object (caller contract).
    let Some(len) = (unsafe { sq(s) }).and_then(|m| m.sq_length) else {
        return Ok(index);
    };
    // SAFETY: valid object.
    let length = if unsafe { native(s) } {
        // SAFETY: the type's own slot.
        let length = unsafe { len(s) };
        if length < 0 {
            // SAFETY: exported-function contract.
            return Err(unsafe { crate::rt() }.raised());
        }
        length
    } else {
        // SAFETY: exported-function contract.
        let rt = unsafe { crate::rt() };
        // SAFETY: valid object.
        let value = unsafe { mirror::value(rt, s) }?;
        length(rt, value)?
    };
    Ok(index.wrapping_add(length))
}

/// `PySequence_GetItem`: `s[i]` (new reference); a negative `i` counts from the end.
///
/// # Safety
/// Exported-function contract; `s` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_GetItem(s: *mut PyObject, i: Py_ssize_t) -> *mut PyObject {
    // SAFETY: exported-function contract; `s` null or valid.
    unsafe {
        if s.is_null() {
            let _raised = null_error(crate::rt());
            return null_mut();
        }
        if let Some(item) = sq(s).and_then(|m| m.sq_item) {
            let Ok(index) = adjust_index(s, i) else {
                return null_mut();
            };
            if native(s) {
                return item(s, index);
            }
            let rt = crate::rt();
            let result = mirror::value(rt, s).and_then(|value| {
                let key = sequence_index(rt, value, index, Slot::GetItem)?;
                container::getitem(rt, value, key)
            });
            return mirror::ret(rt, result);
        }
        let rt = crate::rt();
        if mp(s).is_some_and(|m| m.mp_subscript.is_some()) {
            let _raised = type_error(rt, s, "", " is not a sequence");
        } else {
            let _raised = type_error(rt, s, "'", "' object does not support indexing");
        }
        null_mut()
    }
}

/// `slice(start, stop)` (`_PySlice_FromIndices`) as a new reference.
///
/// # Safety
/// After [`crate::init`].
unsafe fn slice_object(rt: &mut Rt, start: Py_ssize_t, stop: Py_ssize_t) -> *mut PyObject {
    let slice = crate::slice::from_indices(rt, start, stop);
    // SAFETY: forwarded caller contract.
    unsafe { mirror::ret(rt, slice) }
}

/// `PySequence_GetSlice`: `s[i1:i2]` (new reference).
///
/// # Safety
/// Exported-function contract; `s` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_GetSlice(
    s: *mut PyObject,
    i1: Py_ssize_t,
    i2: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if s.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let Some(subscript) = (unsafe { mp(s) }).and_then(|m| m.mp_subscript) else {
        // SAFETY: valid object.
        let _raised = unsafe { type_error(rt, s, "'", "' object is unsliceable") };
        return null_mut();
    };
    // SAFETY: valid object.
    if unsafe { native(s) } {
        // SAFETY: exported-function contract.
        let slice = unsafe { slice_object(rt, i1, i2) };
        if slice.is_null() {
            return null_mut();
        }
        // SAFETY: the type's own slot with valid objects, `rt` lent for the call.
        let result = in_scope(rt, || unsafe { subscript(s, slice) });
        // SAFETY: our reference to the slice.
        unsafe { refcnt::decref(slice) };
        return result;
    }
    // SAFETY: valid object.
    let result = unsafe { mirror::value(rt, s) }.and_then(|value| {
        let slice = crate::slice::from_indices(rt, i1, i2)?;
        container::getitem(rt, value, slice)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `s[i] = o`, or `del s[i]` for a null `o`, through `sq_ass_item`.
///
/// # Safety
/// Exported-function contract; `s` null or valid, `o` null or valid.
unsafe fn assign_item(s: *mut PyObject, i: Py_ssize_t, o: *mut PyObject, failure: &str) -> c_int {
    // SAFETY: exported-function contract; valid objects.
    unsafe {
        if s.is_null() {
            let _raised = null_error(crate::rt());
            return -1;
        }
        if let Some(assign) = sq(s).and_then(|m| m.sq_ass_item) {
            let Ok(index) = adjust_index(s, i) else {
                return -1;
            };
            if native(s) {
                return assign(s, index, o);
            }
            let rt = crate::rt();
            let slot = if o.is_null() {
                Slot::DelItem
            } else {
                Slot::SetItem
            };
            let result = mirror::value(rt, s)
                .and_then(|value| sequence_index(rt, value, index, slot))
                .and_then(|key| store_item(rt, s, key, o));
            return mirror::ret_int(result);
        }
        let rt = crate::rt();
        if mp(s).is_some_and(|m| m.mp_ass_subscript.is_some()) {
            let _raised = type_error(rt, s, "", " is not a sequence");
        } else {
            let _raised = type_error(rt, s, "'", failure);
        }
        -1
    }
}

/// `PySequence_SetItem`: `s[i] = o`; 0 or -1. A null `o` deletes, as in CPython.
///
/// # Safety
/// Exported-function contract; `s` null or valid, `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_SetItem(
    s: *mut PyObject,
    i: Py_ssize_t,
    o: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { assign_item(s, i, o, "' object does not support item assignment") }
}

/// `PySequence_DelItem`: `del s[i]`; 0 or -1.
///
/// # Safety
/// Exported-function contract; `s` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_DelItem(s: *mut PyObject, i: Py_ssize_t) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { assign_item(s, i, null_mut(), "' object doesn't support item deletion") }
}

/// `s[i1:i2] = o`, or `del s[i1:i2]` for a null `o`, through `mp_ass_subscript`.
///
/// # Safety
/// Exported-function contract; `s` null or valid, `o` null or valid.
unsafe fn assign_slice(
    s: *mut PyObject,
    i1: Py_ssize_t,
    i2: Py_ssize_t,
    o: *mut PyObject,
    failure: &str,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if s.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid object (caller contract).
    let Some(assign) = (unsafe { mp(s) }).and_then(|m| m.mp_ass_subscript) else {
        // SAFETY: valid object.
        let _raised = unsafe { type_error(rt, s, "'", failure) };
        return -1;
    };
    // SAFETY: valid object.
    if unsafe { native(s) } {
        // SAFETY: exported-function contract.
        let slice = unsafe { slice_object(rt, i1, i2) };
        if slice.is_null() {
            return -1;
        }
        // SAFETY: the type's own slot with valid objects, `rt` lent for the call.
        let result = in_scope(rt, || unsafe { assign(s, slice, o) });
        // SAFETY: our reference to the slice.
        unsafe { refcnt::decref(slice) };
        return result;
    }
    let result = crate::slice::from_indices(rt, i1, i2)
        // SAFETY: valid objects (caller contract).
        .and_then(|slice| unsafe { store_item(rt, s, slice, o) });
    mirror::ret_int(result)
}

/// `PySequence_SetSlice`: `s[i1:i2] = o`; a null `o` deletes. 0 or -1.
///
/// # Safety
/// Exported-function contract; `s` null or valid, `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_SetSlice(
    s: *mut PyObject,
    i1: Py_ssize_t,
    i2: Py_ssize_t,
    o: *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { assign_slice(s, i1, i2, o, "' object doesn't support slice assignment") }
}

/// `PySequence_DelSlice`: `del s[i1:i2]`; 0 or -1.
///
/// # Safety
/// Exported-function contract; `s` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_DelSlice(
    s: *mut PyObject,
    i1: Py_ssize_t,
    i2: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        assign_slice(
            s,
            i1,
            i2,
            null_mut(),
            "' object doesn't support slice deletion",
        )
    }
}

/// A new list of the items of `iterable` (`list(iterable)`).
fn list_of(rt: &mut Rt, iterable: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let Some(items) = Gc::<list::List>::downcast(result) else {
        return Err(bad_internal_call(rt));
    };
    list::extend(rt, items, iterable)?;
    Ok(result)
}

/// `PySequence_Tuple`: `tuple(v)`; an exact tuple is returned itself.
///
/// # Safety
/// Exported-function contract; `v` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Tuple(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| {
        if rt.is_exact(value, BuiltinType::Tuple) {
            return Ok(None);
        }
        let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
        call::call(rt, tuple_type, &[value], Value::NONE).map(Some)
    });
    match result {
        // SAFETY: exported-function contract.
        Ok(Some(tuple)) => unsafe { mirror::new_ref(rt, tuple) },
        Ok(None) => {
            // SAFETY: valid object.
            unsafe { refcnt::incref(v) };
            v
        }
        Err(_) => null_mut(),
    }
}

/// `PySequence_List`: `list(v)` (always a new list).
///
/// # Safety
/// Exported-function contract; `v` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_List(v: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| list_of(rt, value));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PySequence_Fast`: `v` itself when it is an exact list or tuple, else `list(v)`; a
/// `TypeError` from `iter(v)` is replaced by `TypeError(m)`.
///
/// # Safety
/// Exported-function contract; `v` null or valid, `m` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Fast(v: *mut PyObject, m: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if v.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result = unsafe { mirror::value(rt, v) }.and_then(|value| {
        if rt.is_exact(value, BuiltinType::List) || rt.is_exact(value, BuiltinType::Tuple) {
            return Ok(None);
        }
        let iterator = match container::iter(rt, value) {
            Ok(iterator) => iterator,
            Err(raised) => {
                if !rt.pending_matches(Exc::TypeError) {
                    return Err(raised);
                }
                rt.clear_exception();
                let message = if m.is_null() {
                    Ok(None)
                } else {
                    // SAFETY: a valid C string (caller contract).
                    unsafe { str_from_c(rt, m) }.map(Some)
                }?;
                return Err(match message {
                    Some(text) => rt.raise(Exc::TypeError, ErrArg::Value(text)),
                    None => rt.raise(Exc::TypeError, ErrArg::Empty),
                });
            }
        };
        list_of(rt, iterator).map(Some)
    });
    match result {
        // SAFETY: exported-function contract.
        Ok(Some(list)) => unsafe { mirror::new_ref(rt, list) },
        Ok(None) => {
            // SAFETY: valid object.
            unsafe { refcnt::incref(v) };
            v
        }
        Err(_) => null_mut(),
    }
}

/// What [`iter_search`] computes (CPython's `PY_ITERSEARCH_*`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Search {
    Count,
    Index,
    Contains,
}

/// CPython's `_PySequence_IterSearch` on x2 values.
fn iter_search(rt: &mut Rt, seq: Value, obj: Value, operation: Search) -> PyResult<isize> {
    let iterator = match container::iter(rt, seq) {
        Ok(iterator) => iterator,
        Err(raised) => {
            if !rt.pending_matches(Exc::TypeError) {
                return Err(raised);
            }
            rt.clear_exception();
            let what = if operation == Search::Contains {
                "a container or iterable"
            } else {
                "iterable"
            };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("argument of type '{}' is not {what}", rt.type_name(seq)),
            ));
        }
    };
    let mut n: isize = 0;
    let mut wrapped = false;
    while let Some(item) = container::next(rt, iterator)? {
        if compare::eq(rt, item, obj)? {
            match operation {
                Search::Count => {
                    if n == isize::MAX {
                        return Err(rt.raise(Exc::OverflowError, "count exceeds C integer size"));
                    }
                    n += 1;
                }
                Search::Index => {
                    if wrapped {
                        return Err(rt.raise(Exc::OverflowError, "index exceeds C integer size"));
                    }
                    return Ok(n);
                }
                Search::Contains => return Ok(1),
            }
        }
        if operation == Search::Index {
            if n == isize::MAX {
                wrapped = true;
            }
            n = n.wrapping_add(1);
        }
    }
    if operation == Search::Index {
        return Err(rt.raise(Exc::ValueError, "sequence.index(x): x not in sequence"));
    }
    Ok(n)
}

/// [`iter_search`] on C objects.
///
/// # Safety
/// Exported-function contract; arguments null or valid.
unsafe fn search(seq: *mut PyObject, obj: *mut PyObject, operation: Search) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if seq.is_null() || obj.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { values(rt, seq, obj) }.and_then(|(seq, obj)| iter_search(rt, seq, obj, operation));
    mirror::ret_ssize(result)
}

/// `PySequence_Count`: how many items of `s` equal `o`; -1 on error.
///
/// # Safety
/// Exported-function contract; arguments null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Count(s: *mut PyObject, o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { search(s, o, Search::Count) }
}

/// `PySequence_Index`: the index of the first item of `s` equal to `o`; `ValueError` when
/// none is, -1 on error.
///
/// # Safety
/// Exported-function contract; arguments null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Index(s: *mut PyObject, o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { search(s, o, Search::Index) }
}

/// `PySequence_Contains`: `ob in seq` as 1/0, -1 on error.
///
/// # Safety
/// Exported-function contract; arguments null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_Contains(seq: *mut PyObject, ob: *mut PyObject) -> c_int {
    if !seq.is_null() {
        // SAFETY: valid object (caller contract).
        if unsafe { native(seq) }
            // SAFETY: as above.
            && let Some(contains) = unsafe { sq(seq) }.and_then(|m| m.sq_contains)
        {
            // SAFETY: the type's own slot.
            return unsafe { contains(seq, ob) };
        }
        // SAFETY: as above.
        if unsafe { native(seq) } {
            // SAFETY: forwarded caller contract.
            return unsafe { search(seq, ob, Search::Contains) } as c_int;
        }
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if seq.is_null() || ob.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid objects (caller contract).
    let result =
        unsafe { values(rt, seq, ob) }.and_then(|(seq, ob)| container::contains(rt, seq, ob));
    mirror::ret_bool(result)
}

/// `PySequence_In`: [`PySequence_Contains`].
///
/// # Safety
/// As for [`PySequence_Contains`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySequence_In(o: *mut PyObject, value: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PySequence_Contains(o, value) }
}

// ---------------------------------------------------------------------------------------------
// Mappings
// ---------------------------------------------------------------------------------------------

/// `PyMapping_Check`: 1 when `Py_TYPE(o)` has `mp_subscript`.
///
/// # Safety
/// `o` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Check(o: *mut PyObject) -> c_int {
    // SAFETY: null or valid object (caller contract).
    c_int::from(!o.is_null() && unsafe { mp(o) }.is_some_and(|m| m.mp_subscript.is_some()))
}

/// `PyMapping_Size`: `len(o)` through `mp_length`; -1 on error.
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Size(o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: null or valid object (caller contract).
    unsafe {
        if o.is_null() {
            let _raised = null_error(crate::rt());
            return -1;
        }
        if let Some(len) = mp(o).and_then(|m| m.mp_length) {
            if native(o) {
                return len(o);
            }
            let rt = crate::rt();
            return mirror::ret_ssize(mirror::value(rt, o).and_then(|value| length(rt, value)));
        }
        let rt = crate::rt();
        if sq(o).is_some_and(|m| m.sq_length.is_some()) {
            let _raised = type_error(rt, o, "", " is not a mapping");
        } else {
            let _raised = type_error(rt, o, "object of type '", "' has no len()");
        }
        -1
    }
}

/// `PyMapping_Length`: [`PyMapping_Size`].
///
/// # Safety
/// As for [`PyMapping_Size`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Length(o: *mut PyObject) -> Py_ssize_t {
    // SAFETY: forwarded caller contract.
    unsafe { PyMapping_Size(o) }
}

/// `PyMapping_GetItemString`: `o[key]` with a C string key (new reference).
///
/// # Safety
/// Exported-function contract; `o` null or valid, `key` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_GetItemString(
    o: *mut PyObject,
    key: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if key.is_null() || o.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid C string and object (caller contract).
    let result = unsafe { str_from_c(rt, key) }.and_then(|key| {
        // SAFETY: as above.
        let object = unsafe { mirror::value(rt, o) }?;
        container::getitem(rt, object, key)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `obj[key]`, `None` for a `KeyError` (cleared) or a missing key of an exact dict.
fn optional_item(rt: &mut Rt, object: Value, key: Value) -> PyResult<Option<Value>> {
    if let Some(map) = Gc::<Dict>::exact(object) {
        return dict::lookup(rt, map, key);
    }
    match container::getitem(rt, object, key) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// Stores an optional item through `result`: 1, 0 or -1 (null on 0 and -1).
///
/// # Safety
/// After [`crate::init`]; `result` is a valid pointer.
unsafe fn store_optional(
    rt: &mut Rt,
    found: PyResult<Option<Value>>,
    result: *mut *mut PyObject,
) -> c_int {
    let (object, rc) = match found {
        // SAFETY: forwarded caller contract.
        Ok(Some(value)) => match unsafe { mirror::new_ref(rt, value) } {
            op if op.is_null() => (op, -1),
            op => (op, 1),
        },
        Ok(None) => (null_mut(), 0),
        Err(_) => (null_mut(), -1),
    };
    // SAFETY: caller contract.
    unsafe { *result = object };
    rc
}

/// `PyMapping_GetOptionalItem`: 1 and `*result` = `obj[key]`, 0 and null for a missing key
/// (`KeyError`, cleared), -1 and null on error.
///
/// # Safety
/// Exported-function contract; `obj` and `key` valid, `result` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_GetOptionalItem(
    obj: *mut PyObject,
    key: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let found =
        unsafe { values(rt, obj, key) }.and_then(|(object, key)| optional_item(rt, object, key));
    // SAFETY: valid pointer (caller contract).
    unsafe { store_optional(rt, found, result) }
}

/// `PyMapping_GetOptionalItemString`: [`PyMapping_GetOptionalItem`] with a C string key.
///
/// # Safety
/// Exported-function contract; `obj` valid, `key` null or a C string, `result` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_GetOptionalItemString(
    obj: *mut PyObject,
    key: *const c_char,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let found = if key.is_null() || obj.is_null() {
        Err(null_error(rt))
    } else {
        // SAFETY: valid C string and object (caller contract).
        unsafe { str_from_c(rt, key) }.and_then(|key| {
            // SAFETY: as above.
            let object = unsafe { mirror::value(rt, obj) }?;
            optional_item(rt, object, key)
        })
    };
    // SAFETY: valid pointer (caller contract).
    unsafe { store_optional(rt, found, result) }
}

/// `PyMapping_SetItemString`: `o[key] = value` with a C string key; 0 or -1.
///
/// # Safety
/// Exported-function contract; `o`, `value` null or valid, `key` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_SetItemString(
    o: *mut PyObject,
    key: *const c_char,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if key.is_null() || o.is_null() || value.is_null() {
        let _raised = null_error(rt);
        return -1;
    }
    // SAFETY: valid C string and objects (caller contract).
    let result =
        unsafe { str_from_c(rt, key) }.and_then(|key| unsafe { store_item(rt, o, key, value) });
    mirror::ret_int(result)
}

/// `PyMapping_HasKeyWithError`: 1, 0 or -1 (`obj[key]` raising other than `KeyError`).
///
/// # Safety
/// Exported-function contract; both are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_HasKeyWithError(
    obj: *mut PyObject,
    key: *mut PyObject,
) -> c_int {
    let mut value = null_mut();
    // SAFETY: forwarded caller contract; `value` is a local.
    let rc = unsafe { PyMapping_GetOptionalItem(obj, key, &raw mut value) };
    // SAFETY: null or our new reference.
    unsafe { refcnt::xdecref(value) };
    rc
}

/// `PyMapping_HasKeyStringWithError`: [`PyMapping_HasKeyWithError`] with a C string key.
///
/// # Safety
/// Exported-function contract; `obj` valid, `key` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_HasKeyStringWithError(
    obj: *mut PyObject,
    key: *const c_char,
) -> c_int {
    let mut value = null_mut();
    // SAFETY: forwarded caller contract; `value` is a local.
    let rc = unsafe { PyMapping_GetOptionalItemString(obj, key, &raw mut value) };
    // SAFETY: null or our new reference.
    unsafe { refcnt::xdecref(value) };
    rc
}

/// Turns -1 into 0, reporting the exception as unraisable with CPython's message.
///
/// # Safety
/// Exported-function contract.
unsafe fn has_key_result(rc: c_int, message: &str) -> c_int {
    if rc >= 0 {
        return rc;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    rt.report_pending_unraisable(Value::NONE, message);
    0
}

/// `PyMapping_HasKey`: 1 or 0; errors are reported as unraisable.
///
/// # Safety
/// Exported-function contract; arguments null or valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_HasKey(obj: *mut PyObject, key: *mut PyObject) -> c_int {
    let rc = if obj.is_null() || key.is_null() {
        // SAFETY: exported-function contract.
        let _raised = null_error(unsafe { crate::rt() });
        -1
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { PyMapping_HasKeyWithError(obj, key) }
    };
    // SAFETY: exported-function contract.
    unsafe {
        has_key_result(
            rc,
            "Exception ignored in PyMapping_HasKey(); consider using \
             PyMapping_HasKeyWithError(), PyMapping_GetOptionalItem() or PyObject_GetItem()",
        )
    }
}

/// `PyMapping_HasKeyString`: 1 or 0; errors are reported as unraisable.
///
/// # Safety
/// Exported-function contract; `obj` null or valid, `key` null or a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_HasKeyString(obj: *mut PyObject, key: *const c_char) -> c_int {
    let rc = if obj.is_null() {
        // SAFETY: exported-function contract.
        let _raised = null_error(unsafe { crate::rt() });
        -1
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { PyMapping_HasKeyStringWithError(obj, key) }
    };
    // SAFETY: exported-function contract.
    unsafe {
        has_key_result(
            rc,
            "Exception ignored in PyMapping_HasKeyString(); consider using \
             PyMapping_HasKeyStringWithError(), PyMapping_GetOptionalItemString() or \
             PyMapping_GetItemString()",
        )
    }
}

/// CPython's `method_output_as_list`: `list(o.<method>())`, the result itself when it is an
/// exact list; a non-iterable result raises `T.method() must return an iterable, not U`.
fn method_output_as_list(rt: &mut Rt, object: Value, method: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, method)?;
    let bound = attribute::getattr(rt, object, name)?;
    let output = call::call(rt, bound, &[], Value::NONE)?;
    if rt.is_exact(output, BuiltinType::List) {
        return Ok(output);
    }
    let iterator = match container::iter(rt, output) {
        Ok(iterator) => iterator,
        Err(raised) => {
            if !rt.pending_matches(Exc::TypeError) {
                return Err(raised);
            }
            rt.clear_exception();
            return Err(typeops::bad_result(
                rt,
                object,
                method,
                "an iterable",
                output,
            ));
        }
    };
    list_of(rt, iterator)
}

/// `PyMapping_Keys` / `Values` / `Items`.
///
/// # Safety
/// Exported-function contract; `o` null or valid.
unsafe fn mapping_list(o: *mut PyObject, method: &'static str) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if o.is_null() {
        let _raised = null_error(rt);
        return null_mut();
    }
    // SAFETY: valid object (caller contract).
    let result =
        unsafe { mirror::value(rt, o) }.and_then(|value| method_output_as_list(rt, value, method));
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyMapping_Keys`: `list(o.keys())` (new reference).
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Keys(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { mapping_list(o, "keys") }
}

/// `PyMapping_Values`: `list(o.values())` (new reference).
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Values(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { mapping_list(o, "values") }
}

/// `PyMapping_Items`: `list(o.items())` (new reference).
///
/// # Safety
/// Exported-function contract; `o` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMapping_Items(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { mapping_list(o, "items") }
}
