//! `bytearrayobject.h`: `bytearray` creation and access over x2's resizable byte arrays.
//!
//! A `bytearray` crosses as a mirror of kind `ByteArray` flagged `LIVE_SIZE`, so `Py_SIZE`
//! reads the current length; `PyByteArray_AS_STRING` returns the array's current storage
//! (valid until the array is resized).

use core::ffi::{c_char, c_int};
use core::ptr::null_mut;

use abi::Value;
use objects::bytes::{self as lbytes, ByteArray};
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, call};

use crate::ffi::{Py_ssize_t, PyObject, PyVarObject};
use crate::mirror::{self, KindOps, MirrorFlags, MirrorKind, ret, ret_int, ret_ssize};
use crate::unicode::{bad_argument, method, raw_bytes, size_value};

/// The private part of a `bytearray` mirror (`PyByteArrayObject` of the patched header).
#[repr(C)]
struct ByteArrayMirror {
    ob_base: PyVarObject,
    alloc: Py_ssize_t,
    bytes: *mut c_char,
    start: *mut c_char,
    exports: Py_ssize_t,
    bytes_object: *mut PyObject,
}

static BYTEARRAY_OPS: KindOps = KindOps {
    size: |_, _| size_of::<ByteArrayMirror>(),
    init: bytearray_init,
    bind: None,
    refresh: Some(bytearray_refresh),
    clear: None,
    live_size: Some(live_size),
    set_live_size: Some(set_live_size),
};

/// The empty C string `PyByteArray_AS_STRING` returns for an array without storage.
static EMPTY: [c_char; 1] = [0];

/// Registers the `bytearray` mirror kind.
pub(crate) fn init() {
    // SAFETY: called by `crate::init` after the state exists.
    unsafe { mirror::register_kind(MirrorKind::ByteArray, &BYTEARRAY_OPS) };
}

/// The array's storage address (the shared empty string when it has none).
fn data_of(array: Gc<ByteArray>) -> *mut c_char {
    let data = lbytes::array_data_ptr(array);
    if data.is_null() {
        EMPTY.as_ptr().cast_mut()
    } else {
        data.cast()
    }
}

/// Copies the current length and storage address into the mirror.
unsafe fn sync(op: *mut PyObject, value: Value) {
    let Some(array) = Gc::<ByteArray>::downcast(value) else {
        return;
    };
    let m = op.cast::<ByteArrayMirror>();
    let length = lbytes::len(value).unwrap_or(0) as Py_ssize_t;
    // SAFETY: a `bytearray` mirror (caller contract).
    unsafe {
        (*m).ob_base.ob_size = length;
        (*m).alloc = length;
        (*m).bytes = data_of(array);
        (*m).start = (*m).bytes;
    }
}

/// Fills a fresh `bytearray` mirror and marks its size live.
#[expect(clippy::unnecessary_wraps, reason = "the `KindOps::init` signature")]
unsafe fn bytearray_init(_rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    // SAFETY: a fresh mirror of this kind (KindOps contract).
    unsafe {
        (*mirror::head(op)).flags |= MirrorFlags::LIVE_SIZE;
        sync(op, value);
    }
    Ok(())
}

/// Re-reads the length and storage address before a hand-out.
unsafe fn bytearray_refresh(_rt: &mut Rt, op: *mut PyObject) {
    // SAFETY: a bound `bytearray` mirror (KindOps contract).
    unsafe { sync(op, (*mirror::head(op)).value) };
}

/// `Py_SIZE` of a `bytearray` mirror.
unsafe fn live_size(_rt: &mut Rt, op: *mut PyObject) -> isize {
    // SAFETY: a bound `bytearray` mirror (KindOps contract).
    let value = unsafe { (*mirror::head(op)).value };
    lbytes::len(value).map_or(0, |length| length as isize)
}

/// `Py_SET_SIZE` of a `bytearray` mirror: resizes the array (zero padding).
unsafe fn set_live_size(rt: &mut Rt, op: *mut PyObject, size: isize) {
    // SAFETY: a bound `bytearray` mirror (KindOps contract).
    let value = unsafe { (*mirror::head(op)).value };
    let _ = resize(rt, value, size);
    // SAFETY: as above.
    unsafe { sync(op, value) };
}

/// `bytearray.resize(size)` with CPython's negative-size message.
fn resize(rt: &mut Rt, value: Value, size: isize) -> PyResult<()> {
    if size < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("Can only resize to positive sizes, got {size}"),
        ));
    }
    if lbytes::len(value) == Some(size as usize) {
        return Ok(());
    }
    let size = size_value(rt, size)?;
    method(rt, value, "resize", &[size]).map(|_| ())
}

/// The `bytearray` behind `op`, raising `PyErr_BadArgument` for anything else.
unsafe fn array_arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<(Value, Gc<ByteArray>)> {
    // SAFETY: null or valid object (caller contract).
    let value = unsafe { mirror::value(rt, op) }?;
    match Gc::<ByteArray>::downcast(value) {
        Some(array) => Ok((value, array)),
        None => Err(bad_argument(rt)),
    }
}

/// `_PyX2_ByteArrayData`: the current storage of a bytearray (`""` when empty).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyX2_ByteArrayData(op: *mut PyObject) -> *mut c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid object (C contract).
    if let Ok((_, array)) = unsafe { array_arg(rt, op) } {
        data_of(array)
    } else {
        rt.clear_exception();
        null_mut()
    }
}

/// `PyByteArray_FromObject`: `bytearray(o)` (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyByteArray_FromObject(o: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let value = unsafe { mirror::value(rt, o) }?;
        let ty = rt.ty(BuiltinType::ByteArray).value(rt);
        call::call(rt, ty, &[value], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyByteArray_FromStringAndSize`: a bytearray of `len` bytes copied from `string`, or zero
/// bytes when `string` is NULL (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyByteArray_FromStringAndSize(
    string: *const c_char,
    len: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if len < 0 {
            return Err(rt.raise(
                Exc::SystemError,
                "Negative size passed to PyByteArray_FromStringAndSize",
            ));
        }
        let ty = rt.ty(BuiltinType::ByteArray).value(rt);
        let argument = if string.is_null() {
            size_value(rt, len)?
        } else {
            // SAFETY: `string` holds `len` bytes (C contract).
            lbytes::from_bytes(rt, unsafe { raw_bytes(string, len as usize) })?
        };
        call::call(rt, ty, &[argument], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyByteArray_Size`: the current length; -1 with `TypeError` for a non-bytearray.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyByteArray_Size(bytearray: *mut PyObject) -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    ret_ssize(
        unsafe { array_arg(rt, bytearray) }
            .map(|(value, _)| lbytes::len(value).unwrap_or(0) as isize),
    )
}

/// `PyByteArray_AsString`: the current storage of a bytearray.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
#[expect(
    clippy::used_underscore_items,
    reason = "the header macro's entry point is the same"
)]
pub unsafe extern "C" fn PyByteArray_AsString(bytearray: *mut PyObject) -> *mut c_char {
    // SAFETY: forwards the C contract.
    unsafe { _PyX2_ByteArrayData(bytearray) }
}

/// `PyByteArray_Concat`: `bytearray(a) + b` for two bytes-like objects (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyByteArray_Concat(a: *mut PyObject, b: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid objects (C contract).
        let (first, second) = unsafe { (mirror::value(rt, a)?, mirror::value(rt, b)?) };
        let joined = (|| {
            let mut data = objects::buffer::to_vec(rt, first)?;
            data.extend(objects::buffer::to_vec(rt, second)?);
            Ok(data)
        })();
        let data = match joined {
            Ok(data) => data,
            Err(error) => {
                if rt.catch(Exc::TypeError) || rt.catch(Exc::BufferError) {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format!(
                            "can't concat {} to {}",
                            rt.type_name(second),
                            rt.type_name(first)
                        ),
                    ));
                }
                return Err(error);
            }
        };
        let content = lbytes::from_bytes(rt, &data)?;
        let ty = rt.ty(BuiltinType::ByteArray).value(rt);
        call::call(rt, ty, &[content], Value::NONE)
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyByteArray_Resize`: sets the length (zero padding); 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyByteArray_Resize(bytearray: *mut PyObject, len: Py_ssize_t) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: null or valid object (C contract).
        let (value, _) = unsafe { array_arg(rt, bytearray) }?;
        resize(rt, value, len)?;
        // SAFETY: refresh the mirror's view of the storage.
        if let Some(op) = unsafe { mirror::lookup(value) } {
            // SAFETY: a bound bytearray mirror.
            unsafe { sync(op, value) };
        }
        Ok(())
    })();
    ret_int(result)
}
