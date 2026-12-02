//! `ArrayBuffer`s, `SharedArrayBuffer`s, typed arrays, `DataView`s and Node `Buffer`s.
//!
//! External storage (`napi_create_external_arraybuffer`, `napi_create_external_buffer`) is
//! an `ArrayBuffer` over the addon's memory, with the finalizer attached to the
//! `ArrayBuffer` (not to a `Buffer` view of it), as Node ties it to the backing store.

use core::ffi::c_void;
use core::ptr::null_mut;
use std::rc::Rc;

use abi::Value;
use objects::PyResult;
use vm::js_runtime::buffers::{self, BackingCell};
use vm::js_runtime::napi_api;

use crate::env::{Env, check_arg, env_not_in_gc, js, napi_env, napi_finalize, napi_status, napi_value, preamble, value};
use crate::error::{Kind, make_error};
use crate::lifetime::{Finalizer, attach_finalizer};
use crate::object::helper_call;
use crate::status;

/// The first byte and length of a buffer's storage (null when empty or detached).
fn buffer_span(buffer: Value) -> (*mut u8, usize) {
    match buffers::array_buffer(&buffer) {
        Some(payload) => {
            let cell = payload.cell();
            let length = cell.byte_len();
            (if length == 0 || cell.is_detached() { null_mut() } else { cell.data() }, length)
        }
        None => (null_mut(), 0),
    }
}

/// The address `offset` bytes into `buffer` (null when the buffer has no storage).
fn view_data(buffer: Value, offset: usize) -> *mut c_void {
    let (data, _) = buffer_span(buffer);
    if data.is_null() { null_mut() } else { data.wrapping_add(offset).cast() }
}

/// Throws a `RangeError` with `code` and makes it pending; the status to return.
fn range_error(env: &mut Env, code: &str, message: &str, returned: napi_status) -> napi_status {
    let error = js!(env, make_error(env, Kind::Range, message, Some(code)));
    env.set_pending(error);
    env.set(returned)
}

/// An `ArrayBuffer` (`shared`: a `SharedArrayBuffer`) over external storage, finalized with
/// `finalizer` once collected.
fn external_buffer(env: &mut Env, data: *mut c_void, length: usize, finalizer: Option<Finalizer>, shared: bool) -> PyResult<Value> {
    // SAFETY: the addon keeps `data` valid until its finalizer runs, which happens only after
    // the buffer (and every view of it) is gone.
    let cell = Rc::new(unsafe { BackingCell::external(data.cast(), length, None) });
    let buffer = if shared {
        buffers::shared_array_buffer_from_cell(env.rt(), cell, Value::UNDEFINED)?
    } else {
        buffers::array_buffer_from_cell(env.rt(), cell, Value::UNDEFINED)?
    };
    env.push(buffer);
    if finalizer.is_some() {
        attach_finalizer(env, buffer, finalizer, true)?;
    }
    Ok(buffer)
}

/// `napi_create_arraybuffer`: zeroed storage of `byte_length` bytes.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_arraybuffer(env: napi_env, byte_length: usize, data: *mut *mut c_void, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let buffer = js!(env, helper_call(env, "arrayBuffer", &[napi_api::number(byte_length as f64)]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, buffer) };
    if !data.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *data = buffer_span(buffer).0.cast() };
    }
    env.ok()
}

/// `napi_create_external_arraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_arraybuffer(
    env: napi_env,
    external_data: *mut c_void,
    byte_length: usize,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let finalizer = Finalizer::new(env, finalize_cb, external_data, finalize_hint);
    let buffer = js!(env, external_buffer(env, external_data, byte_length, finalizer, false));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, buffer) };
    env.ok()
}

/// `napi_get_arraybuffer_info` (a `SharedArrayBuffer` too).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_arraybuffer_info(
    env: napi_env,
    arraybuffer: napi_value,
    data: *mut *mut c_void,
    byte_length: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let buffer = value!(env, arraybuffer);
    if buffers::array_buffer(&buffer).is_none() {
        return env.set(status::INVALID_ARG);
    }
    let (start, length) = buffer_span(buffer);
    // SAFETY: valid out-pointers when non-null.
    unsafe {
        if !data.is_null() {
            *data = start.cast();
        }
        if !byte_length.is_null() {
            *byte_length = length;
        }
    }
    env.ok()
}

/// `napi_is_arraybuffer` (not a `SharedArrayBuffer`).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_arraybuffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = buffers::array_buffer(&value).is_some_and(|buffer| !buffer.is_shared()) };
    env.ok()
}

/// `node_api_is_sharedarraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_is_sharedarraybuffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = buffers::array_buffer(&value).is_some_and(|buffer| buffer.is_shared()) };
    env.ok()
}

/// `node_api_create_sharedarraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_sharedarraybuffer(
    env: napi_env,
    byte_length: usize,
    data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let buffer = js!(env, helper_call(env, "sharedArrayBuffer", &[napi_api::number(byte_length as f64)]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, buffer) };
    if !data.is_null() {
        // SAFETY: valid out-pointer.
        unsafe { *data = buffer_span(buffer).0.cast() };
    }
    env.ok()
}

/// A no-environment finalizer (`node_api_noenv_finalize`) run as an env finalizer.
struct NoEnvFinalizer {
    cb: unsafe extern "C" fn(*mut c_void, *mut c_void),
    data: *mut c_void,
    hint: *mut c_void,
}

unsafe extern "C" fn run_noenv(_: napi_env, data: *mut c_void, _: *mut c_void) {
    // SAFETY: boxed by `node_api_create_external_sharedarraybuffer`, run once.
    let finalizer = unsafe { Box::from_raw(data.cast::<NoEnvFinalizer>()) };
    // SAFETY: the addon's finalizer.
    unsafe { (finalizer.cb)(finalizer.data, finalizer.hint) };
}

/// `node_api_create_external_sharedarraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_external_sharedarraybuffer(
    env: napi_env,
    external_data: *mut c_void,
    byte_length: usize,
    finalize_cb: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let env_ptr: napi_env = core::ptr::from_mut(env);
    let finalizer = finalize_cb.map(|cb| {
        let boxed = Box::into_raw(Box::new(NoEnvFinalizer { cb, data: external_data, hint: finalize_hint }));
        Finalizer { env: env_ptr, cb: run_noenv, data: boxed.cast(), hint: null_mut() }
    });
    let buffer = js!(env, external_buffer(env, external_data, byte_length, finalizer, true));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, buffer) };
    env.ok()
}

/// `napi_detach_arraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_detach_arraybuffer(env: napi_env, arraybuffer: napi_value) -> napi_status {
    let env = env_not_in_gc!(env);
    let buffer = value!(env, arraybuffer);
    let Some(payload) = buffers::array_buffer(&buffer) else { return env.set(status::ARRAYBUFFER_EXPECTED) };
    if payload.is_shared() {
        return env.set(status::ARRAYBUFFER_EXPECTED);
    }
    if payload.is_readonly() {
        return env.set(status::DETACHABLE_ARRAYBUFFER_EXPECTED);
    }
    payload.cell().detach();
    env.ok()
}

/// `napi_is_detached_arraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_detached_arraybuffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe {
        *result = buffers::array_buffer(&value).is_some_and(|buffer| !buffer.is_shared() && buffer.cell().is_detached());
    }
    env.ok()
}

/// `napi_is_typedarray`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_typedarray(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = buffers::typed_array(&value).is_some() };
    env.ok()
}

/// The element size of a `napi_typedarray_type`, `None` for an unknown type.
fn element_size(kind: i32) -> Option<(usize, &'static str)> {
    Some(match kind {
        0 => (1, "Int8Array"),
        1 => (1, "Uint8Array"),
        2 => (1, "Uint8ClampedArray"),
        3 => (2, "Int16Array"),
        4 => (2, "Uint16Array"),
        5 => (4, "Int32Array"),
        6 => (4, "Uint32Array"),
        7 => (4, "Float32Array"),
        8 => (8, "Float64Array"),
        9 => (8, "BigInt64Array"),
        10 => (8, "BigUint64Array"),
        11 => (2, "Float16Array"),
        _ => return None,
    })
}

/// `napi_create_typedarray`: a misaligned offset or a range past the buffer throws a
/// `RangeError` (`napi_generic_failure`), as Node does.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_typedarray(
    env: napi_env,
    kind: i32,
    length: usize,
    arraybuffer: napi_value,
    byte_offset: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, arraybuffer, result);
    // SAFETY: a live handle.
    let buffer = unsafe { *arraybuffer };
    let Some(payload) = buffers::array_buffer(&buffer) else { return env.set(status::INVALID_ARG) };
    let Some((size, name)) = element_size(kind) else { return env.set(status::INVALID_ARG) };
    if size > 1 && byte_offset % size != 0 {
        let message = format!("start offset of {name} should be a multiple of {size}");
        return range_error(env, "ERR_NAPI_INVALID_TYPEDARRAY_ALIGNMENT", &message, status::GENERIC_FAILURE);
    }
    if length.checked_mul(size).and_then(|bytes| bytes.checked_add(byte_offset)).is_none_or(|end| end > payload.byte_len()) {
        return range_error(env, "ERR_NAPI_INVALID_TYPEDARRAY_LENGTH", "Invalid typed array length", status::GENERIC_FAILURE);
    }
    let array = js!(
        env,
        helper_call(env, "typedArray", &[
            napi_api::integer(i64::from(kind)),
            buffer,
            napi_api::number(byte_offset as f64),
            napi_api::number(length as f64),
        ])
    );
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, array) };
    env.ok()
}

/// `napi_get_typedarray_info`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_typedarray_info(
    env: napi_env,
    typedarray: napi_value,
    kind: *mut i32,
    length: *mut usize,
    data: *mut *mut c_void,
    arraybuffer: *mut napi_value,
    byte_offset: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let value = value!(env, typedarray);
    if buffers::typed_array(&value).is_none() {
        return env.set(status::INVALID_ARG);
    }
    let Some(view) = js!(env, napi_api::view(env.rt(), value)) else { return env.set(status::INVALID_ARG) };
    // SAFETY: valid out-pointers when non-null.
    unsafe {
        if !kind.is_null() {
            *kind = view.kind.map_or(0, |kind| i32::from(kind as u8));
        }
        if !length.is_null() {
            *length = view.length;
        }
        if !data.is_null() {
            *data = view_data(view.buffer, view.byte_offset);
        }
        if !arraybuffer.is_null() {
            *arraybuffer = env.push(view.buffer);
        }
        if !byte_offset.is_null() {
            *byte_offset = view.byte_offset;
        }
    }
    env.ok()
}

/// `napi_create_dataview`: a range past the buffer throws a `RangeError`
/// (`napi_pending_exception`).
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_dataview(
    env: napi_env,
    byte_length: usize,
    arraybuffer: napi_value,
    byte_offset: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, arraybuffer, result);
    // SAFETY: a live handle.
    let buffer = unsafe { *arraybuffer };
    let Some(payload) = buffers::array_buffer(&buffer) else { return env.set(status::INVALID_ARG) };
    if byte_length.checked_add(byte_offset).is_none_or(|end| end > payload.byte_len()) {
        return range_error(
            env,
            "ERR_NAPI_INVALID_DATAVIEW_ARGS",
            "byte_offset + byte_length should be less than or equal to the size in bytes of the array passed in",
            status::PENDING_EXCEPTION,
        );
    }
    let view = js!(
        env,
        helper_call(env, "dataView", &[buffer, napi_api::number(byte_offset as f64), napi_api::number(byte_length as f64)])
    );
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, view) };
    env.ok()
}

/// `napi_is_dataview`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_dataview(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = buffers::data_view(&value).is_some() };
    env.ok()
}

/// `napi_get_dataview_info`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_dataview_info(
    env: napi_env,
    dataview: napi_value,
    byte_length: *mut usize,
    data: *mut *mut c_void,
    arraybuffer: *mut napi_value,
    byte_offset: *mut usize,
) -> napi_status {
    let env = env_not_in_gc!(env);
    let value = value!(env, dataview);
    if buffers::data_view(&value).is_none() {
        return env.set(status::INVALID_ARG);
    }
    let Some(view) = js!(env, napi_api::view(env.rt(), value)) else { return env.set(status::INVALID_ARG) };
    // SAFETY: valid out-pointers when non-null.
    unsafe {
        if !byte_length.is_null() {
            *byte_length = view.length;
        }
        if !data.is_null() {
            *data = view_data(view.buffer, view.byte_offset);
        }
        if !arraybuffer.is_null() {
            *arraybuffer = env.push(view.buffer);
        }
        if !byte_offset.is_null() {
            *byte_offset = view.byte_offset;
        }
    }
    env.ok()
}

// ---------------------------------------------------------------------------------------
// Node Buffers.
// ---------------------------------------------------------------------------------------

/// `napi_create_buffer`: a fresh `Buffer` of `size` bytes.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer(env: napi_env, size: usize, data: *mut *mut c_void, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let buffer = js!(env, helper_call(env, "buffer", &[napi_api::number(size as f64)]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, buffer) };
    if !data.is_null() {
        let view = js!(env, napi_api::view(env.rt(), buffer)).expect("a Buffer is a view");
        // SAFETY: valid out-pointer.
        unsafe { *data = view_data(view.buffer, view.byte_offset) };
    }
    env.ok()
}

/// `napi_create_external_buffer`: a `Buffer` over the addon's `length` bytes at `data`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_external_buffer(
    env: napi_env,
    length: usize,
    data: *mut c_void,
    finalize_cb: napi_finalize,
    finalize_hint: *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let finalizer = Finalizer::new(env, finalize_cb, data, finalize_hint);
    let buffer = js!(env, external_buffer(env, data, length, finalizer, false));
    let view = js!(
        env,
        helper_call(env, "bufferView", &[buffer, napi_api::integer(0), napi_api::number(length as f64)])
    );
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, view) };
    env.ok()
}

/// `napi_create_buffer_copy`: a fresh `Buffer` holding a copy of `length` bytes at `data`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_create_buffer_copy(
    env: napi_env,
    length: usize,
    data: *const c_void,
    result_data: *mut *mut c_void,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    if length > 0 {
        check_arg!(env, data);
    }
    let buffer = js!(env, helper_call(env, "buffer", &[napi_api::number(length as f64)]));
    let view = js!(env, napi_api::view(env.rt(), buffer)).expect("a Buffer is a view");
    let target = view_data(view.buffer, view.byte_offset);
    if length > 0 {
        // SAFETY: the fresh buffer has `length` bytes at `target`; `data` is readable.
        unsafe { core::ptr::copy_nonoverlapping(data.cast::<u8>(), target.cast::<u8>(), length) };
    }
    // SAFETY: valid out-pointers.
    unsafe {
        env.put(result, buffer);
        if !result_data.is_null() {
            *result_data = target;
        }
    }
    env.ok()
}

/// `node_api_create_buffer_from_arraybuffer`: a `Buffer` viewing part of `arraybuffer`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_create_buffer_from_arraybuffer(
    env: napi_env,
    arraybuffer: napi_value,
    byte_offset: usize,
    byte_length: usize,
    result: *mut napi_value,
) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, arraybuffer, result);
    // SAFETY: a live handle.
    let buffer = unsafe { *arraybuffer };
    let Some(payload) = buffers::array_buffer(&buffer) else { return env.set(status::ARRAYBUFFER_EXPECTED) };
    if byte_offset.checked_add(byte_length).is_none_or(|end| end > payload.byte_len()) {
        return range_error(env, "ERR_OUT_OF_RANGE", "The byte offset + length is out of range", status::PENDING_EXCEPTION);
    }
    let view = js!(
        env,
        helper_call(env, "bufferView", &[buffer, napi_api::number(byte_offset as f64), napi_api::number(byte_length as f64)])
    );
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, view) };
    env.ok()
}

/// `napi_is_buffer`: any typed array or `DataView`, as Node answers.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_is_buffer(env: napi_env, value: napi_value, result: *mut bool) -> napi_status {
    let env = env_not_in_gc!(env);
    check_arg!(env, result);
    let value = value!(env, value);
    // SAFETY: valid out-pointer.
    unsafe { *result = buffers::typed_array(&value).is_some() || buffers::data_view(&value).is_some() };
    env.ok()
}

/// `napi_get_buffer_info`: the bytes of any typed array or `DataView`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_buffer_info(env: napi_env, value: napi_value, data: *mut *mut c_void, length: *mut usize) -> napi_status {
    let env = env_not_in_gc!(env);
    let value = value!(env, value);
    let Some(view) = js!(env, napi_api::view(env.rt(), value)) else { return env.set(status::INVALID_ARG) };
    let bytes = view.length * view.kind.map_or(1, buffers::ElemKind::width);
    // SAFETY: valid out-pointers when non-null.
    unsafe {
        if !data.is_null() {
            *data = view_data(view.buffer, view.byte_offset);
        }
        if !length.is_null() {
            *length = bytes;
        }
    }
    env.ok()
}
