//! The chunks byte streams carry: `Buffer`s, strings and other `ArrayBufferView`s, and the
//! `Buffer` calls the state machines make on them.

use abi::Value;
use objects::string::{self, Str};
use objects::{Gc, PyResult, Rt};

use super::super::{Key, call_method, length, str_is};
use super::{prop, stream_error};
use crate::js_runtime::buffers::{data_view, typed_array, view_bytes};
use crate::js_runtime::ops_helpers::{instance_of, js_to_string};
use crate::js_runtime::{proxy, state_rt, vm_of};
use crate::registry::StateKey;

static BUFFER: StateKey = StateKey::new("js.node.stream.Buffer");
static BUFFER_PROTOTYPE: StateKey = StateKey::new("js.node.stream.Buffer.prototype");
static PROTOTYPE: Key = Key::name("prototype");
static FROM: Key = Key::name("from");
static ALLOC_UNSAFE: Key = Key::name("allocUnsafe");
static IS_ENCODING: Key = Key::name("isEncoding");
static SUBARRAY: Key = Key::name("subarray");
static SLICE: Key = Key::name("slice");

/// `Buffer`, loaded from `node:buffer` on first use.
///
/// # Errors
/// Loading `node:buffer`.
pub(super) fn buffer_class(rt: &mut Rt) -> PyResult<Value> {
    let class = state_rt(rt, &BUFFER);
    if !class.is_unbound() {
        return Ok(class);
    }
    let class = super::super::export_of(vm_of(rt), "node:buffer", "Buffer")?;
    vm_of(rt).set_state(&BUFFER, class);
    let prototype = prop(rt, class, &PROTOTYPE)?;
    vm_of(rt).set_state(&BUFFER_PROTOTYPE, prototype);
    Ok(class)
}

/// `chunk instanceof Buffer`.
///
/// # Errors
/// Loading `node:buffer`; what a `Symbol.hasInstance` override throws.
pub(super) fn is_buffer(rt: &mut Rt, chunk: Value) -> PyResult<bool> {
    if typed_array(&chunk).is_none() {
        return Ok(false);
    }
    let class = buffer_class(rt)?;
    let prototype = proxy::get_prototype_of(rt, chunk)?;
    if prototype == state_rt(rt, &BUFFER_PROTOTYPE) {
        return Ok(true);
    }
    instance_of(rt, chunk, class)
}

/// `ArrayBuffer.isView(chunk)`.
pub(super) fn is_view(chunk: Value) -> bool {
    typed_array(&chunk).is_some() || data_view(&chunk).is_some()
}

/// `chunk.length`: the elements of a typed array, the UTF-16 units of a string.
///
/// # Errors
/// What reading `length` of another value throws.
pub(super) fn chunk_length(rt: &mut Rt, chunk: Value) -> PyResult<f64> {
    if let Some(array) = typed_array(&chunk) {
        return Ok(array.length() as f64);
    }
    if let Some(text) = Gc::<Str>::exact(chunk) {
        return Ok(string::utf16_len(text) as f64);
    }
    length(rt, chunk)
}

/// `Buffer.from(text, encoding)`.
///
/// # Errors
/// What `Buffer.from` throws (an unknown encoding).
pub(super) fn from_string(rt: &mut Rt, text: Value, encoding: Value) -> PyResult<Value> {
    let class = buffer_class(rt)?;
    let from = FROM.get(rt)?;
    call_method(rt, class, from, &[text, encoding])
}

/// `Stream._uint8ArrayToBuffer(view)`: a `Buffer` over the bytes of an `ArrayBufferView`.
///
/// # Errors
/// What reading the view throws.
pub(super) fn view_to_buffer(rt: &mut Rt, view: Value) -> PyResult<Value> {
    stream_error(rt, "viewToBuffer", &[view])
}

/// `Buffer.allocUnsafe(size)`.
///
/// # Errors
/// Allocation failures.
pub(super) fn alloc_unsafe(rt: &mut Rt, size: f64) -> PyResult<Value> {
    let class = buffer_class(rt)?;
    let alloc = ALLOC_UNSAFE.get(rt)?;
    call_method(rt, class, alloc, &[super::super::number(size)])
}

/// `Buffer.isEncoding(encoding)`.
///
/// # Errors
/// What `Buffer.isEncoding` throws.
pub(super) fn is_encoding(rt: &mut Rt, encoding: Value) -> PyResult<bool> {
    if str_is(encoding, "utf8") || str_is(encoding, "utf-8") {
        return Ok(true);
    }
    let class = buffer_class(rt)?;
    let key = IS_ENCODING.get(rt)?;
    let answer = call_method(rt, class, key, &[encoding])?;
    Ok(crate::js_runtime::ops_helpers::js_truthy(answer))
}

/// Copies the bytes `source` views into `target` from byte `offset` on; how many it copied.
pub(super) fn copy_into(target: Value, offset: usize, source: Value) -> usize {
    let (Some((to, room)), Some((from, count))) = (view_bytes(&target), view_bytes(&source)) else {
        return 0;
    };
    let count = count.min(room.saturating_sub(offset));
    // SAFETY: both ranges lie inside live views, and nothing runs between reading their
    // addresses and the copy; `copy` allows the views to share a buffer.
    unsafe { core::ptr::copy(from, to.add(offset), count) };
    count
}

/// `chunk.slice(start, end)` as Node's `fromList` takes it: a view of a typed array, a
/// substring of a string.
///
/// # Errors
/// What the method throws.
pub(super) fn slice(rt: &mut Rt, chunk: Value, start: f64, end: Option<f64>) -> PyResult<Value> {
    let key = if typed_array(&chunk).is_some() { SUBARRAY.get(rt)? } else { SLICE.get(rt)? };
    let start = super::super::number(start);
    match end {
        Some(end) => {
            let end = super::super::number(end);
            call_method(rt, chunk, key, &[start, end])
        }
        None => call_method(rt, chunk, key, &[start]),
    }
}

/// `left + right` of two strings (other values are converted first).
///
/// # Errors
/// What converting a value throws; allocation failures.
pub(super) fn concat(rt: &mut Rt, left: Value, right: Value) -> PyResult<Value> {
    let left = js_to_string(rt, left)?;
    let right = js_to_string(rt, right)?;
    let (Some(left), Some(right)) = (Gc::<Str>::exact(left), Gc::<Str>::exact(right)) else {
        return Ok(left);
    };
    string::concat_utf16(rt, left, right)
}

