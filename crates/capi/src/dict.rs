//! Dictionaries: the `dictobject.h` family (frozendict included), dict watchers and the
//! `Dict` mirror kind (`docs/contracts/capi.md` §4.3, area W11).
//!
//! The table lives in the x2 dict; the mirror is header-sized storage with CPython's
//! `sizeof(PyDictObject)` and no live fields. Borrowed results (`PyDict_GetItem*`,
//! `PyDict_SetDefault`, `PyDict_Next`) are pinned on the dict mirror (§5.1): values under a
//! key derived from the value itself (a repeated lookup of the same value reuses its pin),
//! `PyDict_Next`'s key and value under their entry position.
//!
//! Watchers: `PyDict_AddWatcher` records callbacks in `CapiState::dict_watchers` (ids 0 and
//! 2 are CPython-internal and occupied, user ids start at 3); `PyDict_Watch` sets the dict's
//! watcher bits, and the runtime calls [`watch_hook`] before every change of a watched dict.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::null_mut;

use abi::Value;
use objects::dict::{self, Dict, DictEvent};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Raised, Rt, Slot, call, container, hashing, intern, tuple,
};

use crate::CallScope;
use crate::ffi::{Py_hash_t, Py_ssize_t, PyObject};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::pins::PinKey;
use crate::refcnt;

/// `PyDictObject` (`capi/include/cpython/dictobject.h`): CPython's size, private fields.
#[repr(C)]
struct PyDictObject {
    ob_base: PyObject,
    _x2_used: Py_ssize_t,
    _x2_watcher_tag: u64,
    _x2_keys: *mut c_void,
    _x2_values: *mut c_void,
}

/// CPython's `PyDict_WatchCallback`: `(event, dict, key, new_value) -> 0 or -1`.
type WatchCallback =
    unsafe extern "C" fn(c_int, *mut PyObject, *mut PyObject, *mut PyObject) -> c_int;

/// The source file CPython names in its `bad argument to internal function` errors.
const FILE: &str = "Objects/dictobject.c";

/// CPython's `PyErr_BadInternalCall()` at `line` of `dictobject.c`.
fn bad_call(rt: &mut Rt, line: u32) -> Raised {
    rt.raise(
        Exc::SystemError,
        format!("{FILE}:{line}: bad argument to internal function"),
    )
}

/// `TypeError` for a mutation of a frozendict.
fn frozen_error(rt: &mut Rt, deletion: bool) -> Raised {
    rt.raise(
        Exc::TypeError,
        if deletion {
            "frozendict object does not support item deletion"
        } else {
            "frozendict object does not support item assignment"
        },
    )
}

/// The table behind `op` and whether it is a frozendict's (`PyAnyDict_Check`); `None` for
/// anything else.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn any_dict(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<(Gc<Dict>, bool)>> {
    if op.is_null() {
        return Ok(None);
    }
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    if let Some(dict) = Gc::<Dict>::downcast(value) {
        return Ok(Some((dict, false)));
    }
    Ok(dict::frozen_storage(value).map(|table| (table, true)))
}

/// [`any_dict`] or CPython's `PyErr_BadInternalCall` at `line`.
///
/// # Safety
/// As for [`any_dict`].
unsafe fn checked_any(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<(Gc<Dict>, bool)> {
    // SAFETY: forwarded caller contract.
    match unsafe { any_dict(rt, op) }? {
        Some(found) => Ok(found),
        None => Err(bad_call(rt, line)),
    }
}

/// A mutable dict behind `op`: `SystemError` for a non-dict, `TypeError` for a frozendict.
///
/// # Safety
/// As for [`any_dict`].
unsafe fn checked_mutable(
    rt: &mut Rt,
    op: *mut PyObject,
    line: u32,
    deletion: bool,
) -> PyResult<Gc<Dict>> {
    // SAFETY: forwarded caller contract.
    match unsafe { checked_any(rt, op, line) }? {
        (_, true) => Err(frozen_error(rt, deletion)),
        (dict, false) => Ok(dict),
    }
}

/// The dict behind `op` when it passes `PyDict_Check` (frozendicts do not).
///
/// # Safety
/// As for [`any_dict`].
unsafe fn checked_dict(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Gc<Dict>> {
    // SAFETY: forwarded caller contract.
    match unsafe { any_dict(rt, op) }? {
        Some((dict, false)) => Ok(dict),
        _ => Err(bad_call(rt, line)),
    }
}

/// The value of a non-null argument; `SystemError` (at `line`) for NULL.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn argument(rt: &mut Rt, op: *mut PyObject, line: u32) -> PyResult<Value> {
    if op.is_null() {
        return Err(bad_call(rt, line));
    }
    // SAFETY: forwarded caller contract.
    unsafe { mirror::value(rt, op) }
}

/// A `str` from a NUL-terminated UTF-8 C string (CPython's `PyUnicode_FromString`:
/// `UnicodeDecodeError` for invalid UTF-8).
///
/// # Safety
/// `text` is a valid C string.
pub(crate) unsafe fn text_from_c(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    // SAFETY: caller contract.
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    match core::str::from_utf8(bytes) {
        Ok(text) => string::from_str(rt, text),
        Err(_) => objects::bytes::decode_builtin(rt, bytes, Value::MISSING, Value::MISSING),
    }
}

/// A borrowed reference to `value`, pinned on the dict mirror `op`.
unsafe fn borrow_value(rt: &mut Rt, op: *mut PyObject, value: Value) -> *mut PyObject {
    // SAFETY: after init; `op` is the dict's mirror.
    unsafe { mirror::borrow_in(rt, op, PinKey::Hash(value.to_bits() as i64), value) }
}

/// Stores a new reference (or NULL) through an optional result pointer.
unsafe fn put_result(result: *mut *mut PyObject, value: *mut PyObject) {
    if result.is_null() {
        // SAFETY: the reference is not wanted.
        unsafe { refcnt::xdecref(value) };
    } else {
        // SAFETY: a valid output pointer (caller contract).
        unsafe { result.write(value) };
    }
}

// ---- the Dict kind ------------------------------------------------------------------------

const fn kind_size(_rt: &Rt, _value: Value) -> usize {
    size_of::<PyDictObject>()
}

#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
const unsafe fn kind_init(_rt: &mut Rt, _op: *mut PyObject, _value: Value) -> PyResult<()> {
    Ok(())
}

static DICT_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: None,
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// The callback CPython keeps in its internally reserved watcher ids (never called here).
const unsafe extern "C" fn internal_watcher(
    _event: c_int,
    _dict: *mut PyObject,
    _key: *mut PyObject,
    _value: *mut PyObject,
) -> c_int {
    0
}

/// The address `CapiState::dict_watchers` stores for `callback`.
fn address_of(callback: WatchCallback) -> usize {
    callback as usize
}

/// Registers the `Dict` kind, CPython's reserved watcher ids and the watcher dispatcher.
pub(crate) fn init(rt: &mut Rt) {
    // SAFETY: called by `crate::init` on the interpreter thread.
    unsafe {
        mirror::register_kind(MirrorKind::Dict, &DICT_OPS);
        let watchers = &mut crate::state().dict_watchers;
        watchers[0] = address_of(internal_watcher);
        watchers[2] = address_of(internal_watcher);
    }
    rt.set_dict_watch_hook(watch_hook);
}

// ---- lookups ----------------------------------------------------------------------------

/// The `PyDict_GetItem` family's lookup: errors are reported as unraisable with `message`,
/// a pending exception is preserved, a non-dict gives NULL. `key` produces the key value.
unsafe fn get_item_quietly(
    rt: &mut Rt,
    op: *mut PyObject,
    key: impl FnOnce(&mut Rt) -> PyResult<Value>,
    message: &str,
) -> *mut PyObject {
    let saved = rt.is_pending().then(|| rt.take_exception());
    let found = (|| {
        // SAFETY: forwarded caller contract.
        let dict = match unsafe { any_dict(rt, op) } {
            Ok(Some((dict, _))) => dict,
            Ok(None) => return null_mut(),
            Err(_) => {
                rt.clear_exception();
                return null_mut();
            }
        };
        let Ok(key) = key(rt) else {
            rt.report_pending_unraisable(Value::NONE, message);
            return null_mut();
        };
        let value =
            hashing::hash(rt, key).and_then(|hash| dict::lookup_known_hash(rt, dict, key, hash));
        match value {
            Ok(Some(value)) => {
                // SAFETY: `op` is the dict's mirror.
                let borrowed = unsafe { borrow_value(rt, op, value) };
                if borrowed.is_null() {
                    rt.report_pending_unraisable(Value::NONE, message);
                }
                borrowed
            }
            Ok(None) => null_mut(),
            Err(_) => {
                rt.report_pending_unraisable(Value::NONE, message);
                null_mut()
            }
        }
    })();
    if let Some(saved) = saved {
        let _ = rt.raise_value(saved);
    }
    found
}

/// `PyDict_GetItem`: the value for `key` (borrowed), NULL when missing; errors are reported as
/// unraisable.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItem(op: *mut PyObject, key: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `key` is null or a valid object (caller contract).
    let key_value = |rt: &mut Rt| unsafe { argument(rt, key, 0) };
    let message = "Exception ignored in PyDict_GetItem(); consider using PyDict_GetItemRef() \
                   or PyDict_GetItemWithError()";
    // SAFETY: forwarded caller contract.
    unsafe { get_item_quietly(rt, op, key_value, message) }
}

/// `PyDict_GetItemString`: [`PyDict_GetItem`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItemString(
    op: *mut PyObject,
    key: *const c_char,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let message =
        "Exception ignored in PyDict_GetItemString(); consider using PyDict_GetItemRefString()";
    // SAFETY: `key` is a valid C string (caller contract).
    let key_value = |rt: &mut Rt| unsafe { text_from_c(rt, key) };
    // SAFETY: forwarded caller contract.
    unsafe { get_item_quietly(rt, op, key_value, message) }
}

/// The value for `key` in the dict or frozendict `op`, with CPython's errors (`line`).
unsafe fn lookup(
    rt: &mut Rt,
    op: *mut PyObject,
    key: *mut PyObject,
    line: u32,
) -> PyResult<Option<Value>> {
    // SAFETY: forwarded caller contract.
    let (dict, _) = unsafe { checked_any(rt, op, line) }?;
    // SAFETY: null or a valid object.
    let key = unsafe { argument(rt, key, line) }?;
    dict::lookup(rt, dict, key)
}

/// `PyDict_GetItemWithError`: the value for `key` (borrowed); NULL without an exception when
/// missing.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItemWithError(
    op: *mut PyObject,
    key: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    match unsafe { lookup(rt, op, key, 2624) } {
        // SAFETY: `op` is the dict's mirror.
        Ok(Some(value)) => unsafe { borrow_value(rt, op, value) },
        Ok(None) | Err(_) => null_mut(),
    }
}

/// `_PyDict_GetItemStringWithError`: [`PyDict_GetItemWithError`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyDict_GetItemStringWithError(
    op: *mut PyObject,
    key: *const c_char,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid C string.
    let Ok(key) = (unsafe { text_from_c(rt, key) }) else {
        return null_mut();
    };
    // SAFETY: after init.
    let key = unsafe { mirror::new_ref(rt, key) };
    if key.is_null() {
        return null_mut();
    }
    // SAFETY: forwarded caller contract; the temporary key reference is released.
    unsafe {
        let result = PyDict_GetItemWithError(op, key);
        refcnt::decref(key);
        result
    }
}

/// `_PyDict_GetItem_KnownHash`: the value for `key` whose hash is `hash` (borrowed); NULL
/// without an exception when missing.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyDict_GetItem_KnownHash(
    op: *mut PyObject,
    key: *mut PyObject,
    hash: Py_hash_t,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let found = (|| {
        // SAFETY: forwarded caller contract.
        let (dict, _) = unsafe { checked_any(rt, op, 2497) }?;
        // SAFETY: null or a valid object.
        let key = unsafe { argument(rt, key, 2497) }?;
        dict::lookup_known_hash(rt, dict, key, hash as i64)
    })();
    match found {
        // SAFETY: `op` is the dict's mirror.
        Ok(Some(value)) => unsafe { borrow_value(rt, op, value) },
        Ok(None) | Err(_) => null_mut(),
    }
}

/// The `PyDict_GetItemRef` body: 1 with a new reference, 0 with NULL, -1 with NULL.
unsafe fn get_item_ref(
    rt: &mut Rt,
    op: *mut PyObject,
    key: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { put_result(result, null_mut()) };
    // SAFETY: forwarded caller contract.
    match unsafe { lookup(rt, op, key, 2568) } {
        Ok(Some(value)) => {
            // SAFETY: after init.
            let found = unsafe { mirror::new_ref(rt, value) };
            if found.is_null() {
                return -1;
            }
            // SAFETY: valid output pointer.
            unsafe { put_result(result, found) };
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

/// `PyDict_GetItemRef`: 1 and a new reference in `*result`, 0 and NULL when missing, -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItemRef(
    op: *mut PyObject,
    key: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { get_item_ref(rt, op, key, result) }
}

/// `PyDict_GetItemStringRef`: [`PyDict_GetItemRef`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItemStringRef(
    op: *mut PyObject,
    key: *const c_char,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { put_result(result, null_mut()) };
    // SAFETY: a valid C string.
    let Ok(key) = (unsafe { text_from_c(rt, key) }) else {
        return -1;
    };
    // SAFETY: after init.
    let key = unsafe { mirror::new_ref(rt, key) };
    if key.is_null() {
        return -1;
    }
    // SAFETY: forwarded caller contract; the temporary key reference is released.
    unsafe {
        let rc = get_item_ref(rt, op, key, result);
        refcnt::decref(key);
        rc
    }
}

// ---- stores and deletions -------------------------------------------------------------------

/// `PyDict_SetItem`: `op[key] = item` (both borrowed).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_SetItem(
    op: *mut PyObject,
    key: *mut PyObject,
    item: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let dict = unsafe { checked_mutable(rt, op, 2799, false) }?;
        // SAFETY: null or valid objects.
        let key = unsafe { argument(rt, key, 2799) }?;
        // SAFETY: as above.
        let item = unsafe { argument(rt, item, 2799) }?;
        dict::setitem(rt, dict, key, item)
    })();
    mirror::ret_int(result)
}

/// `PyDict_SetItemString`: [`PyDict_SetItem`] with an interned UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_SetItemString(
    op: *mut PyObject,
    key: *const c_char,
    item: *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: a valid C string.
        let key = unsafe { text_from_c(rt, key) }?;
        let key = match Gc::<Str>::exact(key) {
            Some(text) => intern::intern(rt, text)?,
            None => key,
        };
        // SAFETY: forwarded caller contract.
        let dict = unsafe { checked_mutable(rt, op, 2799, false) }?;
        // SAFETY: null or a valid object.
        let item = unsafe { argument(rt, item, 2799) }?;
        dict::setitem(rt, dict, key, item)
    })();
    mirror::ret_int(result)
}

/// The `PyDict_DelItem` body for a key value.
unsafe fn delete(rt: &mut Rt, op: *mut PyObject, key: PyResult<Value>) -> c_int {
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let dict = unsafe { checked_mutable(rt, op, 2946, true) }?;
        dict::delitem(rt, dict, key?)
    })();
    mirror::ret_int(result)
}

/// `PyDict_DelItem`: `del op[key]`; `KeyError` when missing.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_DelItem(op: *mut PyObject, key: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or a valid object.
    let key = unsafe { argument(rt, key, 2946) };
    // SAFETY: forwarded caller contract.
    unsafe { delete(rt, op, key) }
}

/// `PyDict_DelItemString`: [`PyDict_DelItem`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_DelItemString(op: *mut PyObject, key: *const c_char) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid C string.
    let key = unsafe { text_from_c(rt, key) };
    if key.is_err() {
        return -1;
    }
    // SAFETY: forwarded caller contract.
    unsafe { delete(rt, op, key) }
}

/// `PyDict_Clear`: removes every item (nothing for a non-dict or a frozendict).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Clear(op: *mut PyObject) {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    match unsafe { any_dict(rt, op) } {
        Ok(Some((dict, false))) => dict::clear(rt, dict),
        Ok(_) => {}
        Err(_) => rt.clear_exception(),
    }
}

/// The `PyDict_Pop` body: 1 and the removed value, 0 when missing, -1.
unsafe fn pop(
    rt: &mut Rt,
    op: *mut PyObject,
    key: PyResult<Value>,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { put_result(result, null_mut()) };
    let removed: PyResult<Option<Value>> = (|| {
        // SAFETY: forwarded caller contract.
        let dict = unsafe { checked_mutable(rt, op, 3288, true) }?;
        let key = key?;
        let Some(value) = dict::lookup(rt, dict, key)? else {
            return Ok(None);
        };
        dict::delitem(rt, dict, key)?;
        Ok(Some(value))
    })();
    match removed {
        Ok(Some(value)) => {
            // SAFETY: after init.
            let value = unsafe { mirror::new_ref(rt, value) };
            if value.is_null() {
                return -1;
            }
            // SAFETY: valid output pointer or none.
            unsafe { put_result(result, value) };
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

/// `PyDict_Pop`: removes `key`: 1 and its value in `*result` (new reference, optional), 0 and
/// NULL when missing, -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Pop(
    op: *mut PyObject,
    key: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    if key.is_null() {
        // SAFETY: valid output pointer or none.
        unsafe { put_result(result, null_mut()) };
        return 0;
    }
    // SAFETY: a valid object.
    let key = unsafe { mirror::value(rt, key) };
    // SAFETY: forwarded caller contract.
    unsafe { pop(rt, op, key, result) }
}

/// `PyDict_PopString`: [`PyDict_Pop`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_PopString(
    op: *mut PyObject,
    key: *const c_char,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid C string.
    let key = unsafe { text_from_c(rt, key) };
    if key.is_err() {
        // SAFETY: valid output pointer or none.
        unsafe { put_result(result, null_mut()) };
        return -1;
    }
    // SAFETY: forwarded caller contract.
    unsafe { pop(rt, op, key, result) }
}

/// `_PyDict_Pop`: removes `key` and returns its value (new reference), else `default_value`
/// (new reference) or `KeyError`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyDict_Pop(
    op: *mut PyObject,
    key: *mut PyObject,
    default_value: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let mut value = null_mut();
    // SAFETY: forwarded caller contract.
    match unsafe { PyDict_Pop(op, key, &raw mut value) } {
        1 => value,
        0 if !default_value.is_null() => {
            // SAFETY: a valid object.
            unsafe { refcnt::incref(default_value) };
            default_value
        }
        0 => {
            // SAFETY: null (SystemError) or a valid object.
            if let Ok(key) = unsafe { argument(rt, key, 3288) } {
                let _ = rt.raise(Exc::KeyError, key);
            }
            null_mut()
        }
        _ => null_mut(),
    }
}

/// The `PyDict_SetDefault` body: whether `key` was present, and its (possibly new) value.
unsafe fn set_default(
    rt: &mut Rt,
    op: *mut PyObject,
    key: *mut PyObject,
    default_value: *mut PyObject,
) -> PyResult<(bool, Value)> {
    // SAFETY: forwarded caller contract.
    let dict = unsafe { checked_mutable(rt, op, 4780, false) }?;
    // SAFETY: null or valid objects.
    let key = unsafe { argument(rt, key, 4780) }?;
    if let Some(value) = dict::lookup(rt, dict, key)? {
        return Ok((true, value));
    }
    // SAFETY: as above.
    let value = unsafe { argument(rt, default_value, 4780) }?;
    dict::setitem(rt, dict, key, value)?;
    Ok((false, value))
}

/// `PyDict_SetDefault`: the value for `key`, inserting `default_value` when missing (borrowed).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_SetDefault(
    op: *mut PyObject,
    key: *mut PyObject,
    default_value: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    match unsafe { set_default(rt, op, key, default_value) } {
        // SAFETY: `op` is the dict's mirror.
        Ok((_, value)) => unsafe { borrow_value(rt, op, value) },
        Err(_) => null_mut(),
    }
}

/// `PyDict_SetDefaultRef`: 1 when `key` was present, 0 when `default_value` was inserted, -1;
/// the value in `*result` (new reference) when `result` is not NULL.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_SetDefaultRef(
    op: *mut PyObject,
    key: *mut PyObject,
    default_value: *mut PyObject,
    result: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid output pointer or none.
    unsafe { put_result(result, null_mut()) };
    // SAFETY: forwarded caller contract.
    let Ok((present, value)) = (unsafe { set_default(rt, op, key, default_value) }) else {
        return -1;
    };
    if !result.is_null() {
        // SAFETY: after init.
        let value = unsafe { mirror::new_ref(rt, value) };
        if value.is_null() {
            return -1;
        }
        // SAFETY: valid output pointer.
        unsafe { result.write(value) };
    }
    c_int::from(present)
}

// ---- whole-dict operations --------------------------------------------------------------

/// `PyDict_New`: a new empty dict.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_New() -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = dict::new(rt);
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `_PyDict_NewPresized`: a new empty dict (the size hint is not needed).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyDict_NewPresized(_minused: Py_ssize_t) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyDict_New() }
}

/// `PyDict_Size`: the number of items, or -1 with `SystemError` for a non-dict.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Size(op: *mut PyObject) -> Py_ssize_t {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { checked_any(rt, op, 4611) }.map(|(dict, _)| dict::len(dict) as isize);
    mirror::ret_ssize(result)
}

/// `PyDict_Contains`: 1 when `key` is present, 0 when not, -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Contains(op: *mut PyObject, key: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    mirror::ret_bool(unsafe { lookup(rt, op, key, 5251) }.map(|found| found.is_some()))
}

/// `PyDict_ContainsString`: [`PyDict_Contains`] with a UTF-8 key.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_ContainsString(op: *mut PyObject, key: *const c_char) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: a valid C string.
        let key = unsafe { text_from_c(rt, key) }?;
        // SAFETY: forwarded caller contract.
        let (dict, _) = unsafe { checked_any(rt, op, 5251) }?;
        dict::lookup(rt, dict, key).map(|found| found.is_some())
    })();
    mirror::ret_bool(result)
}

/// `PyDict_Next`: the next entry from position `*pos` (key and value borrowed, either output
/// optional); 0 at the end or for a non-dict.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Next(
    op: *mut PyObject,
    pos: *mut Py_ssize_t,
    key: *mut *mut PyObject,
    value: *mut *mut PyObject,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let dict = match unsafe { any_dict(rt, op) } {
        Ok(Some((dict, _))) => dict,
        Ok(None) => return 0,
        Err(_) => {
            rt.clear_exception();
            return 0;
        }
    };
    // SAFETY: a valid position pointer.
    let start = unsafe { *pos };
    if start < 0 {
        return 0;
    }
    let mut cursor = start as usize;
    let Some((entry_key, entry_value)) = dict::next_item(dict, &mut cursor) else {
        return 0;
    };
    let index = cursor - 1;
    // SAFETY: valid output pointers or none; `op` is the dict's mirror.
    unsafe {
        *pos = cursor as Py_ssize_t;
        if !key.is_null() {
            let borrowed = mirror::borrow_in(rt, op, PinKey::Index(2 * index), entry_key);
            if borrowed.is_null() {
                return 0;
            }
            key.write(borrowed);
        }
        if !value.is_null() {
            let borrowed = mirror::borrow_in(rt, op, PinKey::Index(2 * index + 1), entry_value);
            if borrowed.is_null() {
                return 0;
            }
            value.write(borrowed);
        }
    }
    1
}

/// Which part of each entry [`entries_list`] collects.
#[derive(Clone, Copy)]
enum Part {
    Keys,
    Values,
    Items,
}

/// A new list of the dict's keys, values or `(key, value)` tuples.
unsafe fn entries_list(rt: &mut Rt, op: *mut PyObject, part: Part, line: u32) -> *mut PyObject {
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let (dict, _) = unsafe { checked_any(rt, op, line) }?;
        let output = list::from_slice(rt, &[])?;
        let list = Gc::<List>::downcast(output).expect("a new list");
        let mut cursor = 0;
        // Nothing below runs Python code, so the dict cannot change while it is walked.
        while let Some((key, value)) = dict::next_item(dict, &mut cursor) {
            let item = match part {
                Part::Keys => key,
                Part::Values => value,
                Part::Items => tuple::from_slice(rt, &[key, value])?,
            };
            list::append(rt, list, item)?;
        }
        Ok(output)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// `PyDict_Keys`: a new list of the keys.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Keys(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { entries_list(rt, op, Part::Keys, 3817) }
}

/// `PyDict_Values`: a new list of the values.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Values(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { entries_list(rt, op, Part::Values, 3866) }
}

/// `PyDict_Items`: a new list of `(key, value)` tuples.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Items(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { entries_list(rt, op, Part::Items, 3914) }
}

/// `PyDict_Copy`: a new exact dict with the same items (dicts and dict subclasses only).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Copy(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { checked_dict(rt, op, 4552) }.and_then(|dict| dict::copy(rt, dict));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// Stores `key: value` into `target` under CPython's merge `override` rule: 1 replaces, 0
/// keeps an existing key, 2 raises `KeyError` for one.
fn merge_one(
    rt: &mut Rt,
    target: Gc<Dict>,
    key: Value,
    value: Value,
    override_: c_int,
) -> PyResult<()> {
    if override_ != 1 && dict::lookup(rt, target, key)?.is_some() {
        if override_ == 2 {
            return Err(rt.raise(Exc::KeyError, key));
        }
        return Ok(());
    }
    dict::setitem(rt, target, key, value)
}

/// CPython's `dict_merge`: the entries of a dict that iterates as a dict, otherwise the keys
/// of `other.keys()` with `other[key]`.
fn merge(rt: &mut Rt, target: Gc<Dict>, other: Value, override_: c_int) -> PyResult<()> {
    if let Some(source) = Gc::<Dict>::downcast(other)
        && rt.type_of(other).slot(Slot::Iter) == rt.ty(BuiltinType::Dict).slot(Slot::Iter)
    {
        let size = dict::len(source);
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            merge_one(rt, target, key, value, override_)?;
            if dict::len(source) != size {
                return Err(rt.raise(Exc::RuntimeError, "dict mutated during update"));
            }
        }
        return Ok(());
    }
    let keys = call::call_method(rt, other, Name::Keys, &[])?;
    let iterator = container::iter(rt, keys)?;
    while let Some(key) = container::next(rt, iterator)? {
        if override_ != 1 && dict::lookup(rt, target, key)?.is_some() {
            if override_ == 2 {
                return Err(rt.raise(Exc::KeyError, key));
            }
            continue;
        }
        let value = container::getitem(rt, other, key)?;
        dict::setitem(rt, target, key, value)?;
    }
    Ok(())
}

/// `PyDict_Merge`: merges the mapping `other` into `op` (`override`: 1 replaces, 0 keeps, 2
/// raises `KeyError` for an existing key).
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Merge(
    op: *mut PyObject,
    other: *mut PyObject,
    override_: c_int,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let (target, frozen) = unsafe { checked_any(rt, op, 4369) }?;
        // SAFETY: null or a valid object.
        let other = unsafe { argument(rt, other, 4369) }?;
        if frozen {
            return Err(frozen_error(rt, false));
        }
        merge(rt, target, other, override_)
    })();
    mirror::ret_int(result)
}

/// `PyDict_Update`: `PyDict_Merge(op, other, 1)`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Update(op: *mut PyObject, other: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { PyDict_Merge(op, other, 1) }
}

/// The two items of one `PyDict_MergeFromSeq2` element (CPython's `PySequence_Fast` and
/// length check).
fn pair_of(rt: &mut Rt, element: Value, index: usize) -> PyResult<(Value, Value)> {
    let sequence = crate::list::fast_sequence(rt, element, "object is not iterable")?;
    let items: Vec<Value> = if let Some(list) = Gc::<List>::downcast(sequence) {
        (0..list::len(list).min(3))
            .map_while(|index| list::item_at(list, index))
            .collect()
    } else {
        let tuple = Gc::<tuple::Tuple>::downcast(sequence).expect("a tuple");
        (0..tuple::len(tuple).min(3))
            .map(|index| tuple::item(tuple, index))
            .collect()
    };
    let length = Gc::<List>::downcast(sequence).map_or_else(
        || Gc::<tuple::Tuple>::downcast(sequence).map_or(0, tuple::len),
        list::len,
    );
    if length != 2 {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "dictionary update sequence element #{index} has length {length}; 2 is \
                 required"
            ),
        ));
    }
    Ok((items[0], items[1]))
}

/// `PyDict_MergeFromSeq2`: merges the `(key, value)` pairs of the iterable `seq2`.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_MergeFromSeq2(
    op: *mut PyObject,
    seq2: *mut PyObject,
    override_: c_int,
) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let (target, frozen) = unsafe { checked_any(rt, op, 4161) }?;
        // SAFETY: null or a valid object.
        let seq2 = unsafe { argument(rt, seq2, 4161) }?;
        if frozen {
            return Err(frozen_error(rt, false));
        }
        let iterator = container::iter(rt, seq2)?;
        let mut index = 0;
        while let Some(element) = container::next(rt, iterator)? {
            let (key, value) = pair_of(rt, element, index)?;
            if override_ != 0 || dict::lookup(rt, target, key)?.is_none() {
                dict::setitem(rt, target, key, value)?;
            }
            index += 1;
        }
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyFrozenDict_New`: a new frozendict of `iterable`'s items (a mapping or pairs; empty for
/// NULL); an exact frozendict is returned as is.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyFrozenDict_New(iterable: *mut PyObject) -> *mut PyObject {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        let class = rt.ty(BuiltinType::FrozenDict).value(rt);
        if iterable.is_null() {
            return call::call(rt, class, &[], Value::NONE);
        }
        // SAFETY: a valid object.
        let source = unsafe { mirror::value(rt, iterable) }?;
        if rt.is_exact(source, BuiltinType::FrozenDict) {
            return Ok(source);
        }
        call::call(rt, class, &[source], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

// ---- watchers -------------------------------------------------------------------------------

/// Number of watcher ids.
const WATCHERS: usize = 8;
/// The first id `PyDict_AddWatcher` hands out (0–2 are CPython's).
const FIRST_USER_WATCHER: usize = 3;

/// The watcher id `id` when it is in range and has a callback, else CPython's `ValueError`.
fn valid_watcher(rt: &mut Rt, id: c_int) -> PyResult<usize> {
    let Some(index) = usize::try_from(id).ok().filter(|&index| index < WATCHERS) else {
        return Err(rt.raise(Exc::ValueError, format!("Invalid dict watcher ID {id}")));
    };
    // SAFETY: after init, on the interpreter thread.
    if unsafe { crate::state() }.dict_watchers[index] == 0 {
        return Err(rt.raise(Exc::ValueError, format!("No dict watcher set for ID {id}")));
    }
    Ok(index)
}

/// `PyDict_AddWatcher`: registers `callback`; its id, or -1 with `RuntimeError` when all are
/// taken.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_AddWatcher(callback: Option<WatchCallback>) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: as above.
    let watchers = unsafe { &mut crate::state().dict_watchers };
    if let Some(index) = (FIRST_USER_WATCHER..WATCHERS).find(|&index| watchers[index] == 0) {
        watchers[index] = address_of(callback.unwrap_or(internal_watcher));
        return index as c_int;
    }
    let _ = rt.raise(Exc::RuntimeError, "no more dict watcher IDs available");
    -1
}

/// `PyDict_ClearWatcher`: unregisters the watcher `id`; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_ClearWatcher(id: c_int) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    match valid_watcher(rt, id) {
        Ok(index) => {
            // SAFETY: as above.
            unsafe { crate::state() }.dict_watchers[index] = 0;
            0
        }
        Err(_) => -1,
    }
}

/// Sets or clears the bit of watcher `id` on the dict `op`.
unsafe fn set_watch(rt: &mut Rt, id: c_int, op: *mut PyObject, watch: bool) -> c_int {
    let result = (|| {
        // SAFETY: forwarded caller contract.
        let Some((dict, false)) = (unsafe { any_dict(rt, op) })? else {
            return Err(rt.raise(Exc::ValueError, "Cannot watch non-dictionary"));
        };
        let index = valid_watcher(rt, id)?;
        let bits = dict::watchers(dict);
        let bit = 1u8 << index;
        dict::set_watchers(rt, dict, if watch { bits | bit } else { bits & !bit });
        Ok(())
    })();
    mirror::ret_int(result)
}

/// `PyDict_Watch`: watcher `id` is told about every change of the dict `op`; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Watch(id: c_int, op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { set_watch(rt, id, op, true) }
}

/// `PyDict_Unwatch`: stops watcher `id` watching the dict `op`; 0 or -1.
///
/// # Safety
/// Exported-function contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_Unwatch(id: c_int, op: *mut PyObject) -> c_int {
    // SAFETY: called by C on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { set_watch(rt, id, op, false) }
}

/// CPython's event name in the unraisable message of a failing callback.
const fn event_name(event: DictEvent) -> &'static str {
    match event {
        DictEvent::Added => "PyDict_EVENT_ADDED",
        DictEvent::Modified => "PyDict_EVENT_MODIFIED",
        DictEvent::Deleted => "PyDict_EVENT_DELETED",
        DictEvent::Cloned => "PyDict_EVENT_CLONED",
        DictEvent::Cleared => "PyDict_EVENT_CLEARED",
        DictEvent::Deallocated => "PyDict_EVENT_DEALLOCATED",
    }
}

/// New references to the C objects of a callback's dict, key and value; NULL for `UNBOUND`
/// (no key or value).
///
/// # Safety
/// After init.
unsafe fn event_arguments(rt: &mut Rt, values: [Value; 3]) -> PyResult<[*mut PyObject; 3]> {
    let mut made = [null_mut(); 3];
    let mut failure = None;
    for (slot, value) in made.iter_mut().zip(values) {
        if value.is_unbound() {
            continue;
        }
        // SAFETY: after init (caller contract).
        match unsafe { mirror::try_new_ref(rt, value) } {
            Ok(op) => *slot = op,
            Err(raised) => {
                failure = Some(raised);
                break;
            }
        }
    }
    if let Some(raised) = failure {
        for op in made {
            // SAFETY: references made above (or NULL).
            unsafe { refcnt::xdecref(op) };
        }
        return Err(raised);
    }
    Ok(made)
}

/// The runtime's dict-watcher dispatcher: calls every callback whose bit `dict` carries, in
/// id order, before the change; callback errors are reported as unraisable.
fn watch_hook(rt: &mut Rt, event: DictEvent, dict: Gc<Dict>, key: Value, value: Value) {
    let bits = dict::watchers(dict);
    let saved = rt.is_pending().then(|| rt.take_exception());
    for index in 0..WATCHERS {
        if bits & (1 << index) == 0 {
            continue;
        }
        // SAFETY: after init, on the interpreter thread.
        let address = unsafe { crate::state() }.dict_watchers[index];
        if address == 0 || address == address_of(internal_watcher) {
            continue;
        }
        // SAFETY: the address was stored from a `WatchCallback` by PyDict_AddWatcher.
        let callback = unsafe { core::mem::transmute::<usize, WatchCallback>(address) };
        let dict_value = dict.value(rt);
        // SAFETY: after init.
        let arguments = unsafe { event_arguments(rt, [dict_value, key, value]) };
        let Ok([dict_op, key_op, value_op]) = arguments else {
            rt.report_pending_unraisable(Value::NONE, "Exception ignored in a dict watcher");
            continue;
        };
        let scope = CallScope::enter(rt);
        // SAFETY: a registered callback with valid (or NULL) arguments; the scope publishes the
        // runtime for the exported functions it calls.
        let rc = unsafe { callback(event as c_int, dict_op, key_op, value_op) };
        drop(scope);
        if rc < 0 {
            let message = format!(
                "Exception ignored in {} watcher callback for <dict at {dict_op:p}>",
                event_name(event)
            );
            rt.report_pending_unraisable(Value::NONE, &message);
        }
        // SAFETY: the references made for the call.
        unsafe {
            refcnt::xdecref(dict_op);
            refcnt::xdecref(key_op);
            refcnt::xdecref(value_op);
        }
    }
    if let Some(saved) = saved {
        let _ = rt.raise_value(saved);
    }
}
