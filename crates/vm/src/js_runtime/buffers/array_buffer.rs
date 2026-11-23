//! `ArrayBuffer`: construction (fixed and resizable), `resize`, `slice`, `transfer`,
//! `ArrayBuffer.isView`, the zero-copy `ArrayBuffer.fromBuffer` over a Python exporter, and
//! the buffer's own Python buffer export.

use core::fmt::Write as _;
use core::ptr;

use abi::Value;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::dict::Dict;
use objects::typeobj::Type;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, native, typeops};

use super::element::{relative_index, to_index};
use super::{
    BUFFER_FOREIGN, BUFFER_PENDING, BUFFER_READONLY, BUFFER_RESIZABLE, BackingCell, CellLease,
    JS_ARRAY_BUFFER_TYPE, JsArrayBuffer, alloc_zeroed, array_buffer, array_buffer_from_python,
    data_view, new_array_buffer, owned_array_buffer, realloc_storage, typed_array,
};
use crate::js_runtime::ops_helpers::{get_prop, is_primitive};
use crate::js_runtime::{arg, int_value, name, new_str, put, range_error, registered, type_error, vm_of};

/// Creates `ArrayBuffer` and adds it to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "ArrayBuffer",
            module: "js",
            doc: Some("A fixed-length or resizable raw binary data buffer."),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    ty.buffer.set(Some(&PROCS));
    vm_of(rt).register_type(&JS_ARRAY_BUFFER_TYPE, ty);
    let class = ty.value(rt);
    put(rt, globals, "ArrayBuffer", class)
}

/// A method taking `this` and any arguments.
const fn method(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

/// A static method taking any arguments.
const fn static_fn(name: &'static str, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::static_method(name, NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f })
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: buffer_new }),
    method("__init__", buffer_init),
    MethodDef::getter("byteLength", byte_length),
    MethodDef::getter("maxByteLength", max_byte_length),
    MethodDef::getter("resizable", resizable),
    MethodDef::getter("detached", detached),
    method("resize", resize),
    method("slice", slice),
    method("transfer", transfer),
    method("transferToFixedLength", transfer_to_fixed_length),
    static_fn("isView", is_view),
    static_fn("fromBuffer", from_buffer),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer)),
];

/// The `ArrayBuffer` receiver of `method`.
fn receiver<'a>(rt: &mut Rt, this: &'a Value, method: &str) -> PyResult<&'a JsArrayBuffer> {
    array_buffer(this).ok_or_else(|| {
        type_error(rt, format_args!("Method ArrayBuffer.prototype.{method} called on incompatible receiver"))
    })
}

/// `(byteLength, maxByteLength)` of `new ArrayBuffer(length, options)`.
fn constructor_args(rt: &mut Rt, args: &[Value]) -> PyResult<(usize, Option<usize>)> {
    let length = to_index(rt, arg(args, 0), "array buffer length")?;
    let options = arg(args, 1);
    let mut max = None;
    if !is_primitive(options) {
        let key = name(rt, "maxByteLength")?;
        let raw = get_prop(rt, options, key)?;
        if !raw.is_undefined() {
            max = Some(to_index(rt, raw, "array buffer max length")?);
        }
    }
    if max.is_some_and(|max| length > max) {
        return Err(range_error(rt, "Invalid array buffer length"));
    }
    Ok((length, max))
}

/// `ArrayBuffer.__new__`: the whole construction for the builtin class; a pending payload
/// for a subclass, whose constructor's `super(…)` call reaches [`buffer_init`].
fn buffer_new(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).ok_or_else(|| type_error(rt, "ArrayBuffer.__new__ expects a class"))?;
    if registered(rt, &JS_ARRAY_BUFFER_TYPE)? != class {
        return new_array_buffer(rt, class, BackingCell::empty(), 0, BUFFER_PENDING, Value::UNDEFINED);
    }
    let (length, max) = constructor_args(rt, args)?;
    owned_array_buffer(rt, length, max).map(|(value, _)| value)
}

/// `ArrayBuffer.__init__`: allocates the storage of a pending subclass instance once;
/// otherwise does nothing.
fn buffer_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let Some(buffer) = array_buffer(&this) else {
        return Ok(Value::NONE);
    };
    if !buffer.has(BUFFER_PENDING) {
        return Ok(Value::NONE);
    }
    let (length, max) = constructor_args(rt, args)?;
    let capacity = max.unwrap_or(length);
    let storage = alloc_zeroed(capacity).ok_or_else(|| range_error(rt, "Array buffer allocation failed"))?;
    buffer.cell.replace(BackingCell::owning(storage, length));
    buffer.max_byte_length.set(capacity);
    buffer.flags.set(if max.is_some() { BUFFER_RESIZABLE } else { 0 });
    native::sync_external::<JsArrayBuffer>(rt, &this);
    Ok(Value::NONE)
}

fn byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "byteLength")?;
    Ok(int_value(buffer.byte_len() as i64))
}

fn max_byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "maxByteLength")?;
    let cell = buffer.cell.get();
    let max = if cell.is_detached() {
        0
    } else if buffer.has(BUFFER_RESIZABLE) {
        buffer.max_byte_length.get()
    } else {
        cell.byte_len()
    };
    Ok(int_value(max as i64))
}

fn resizable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "resizable")?;
    Ok(Value::from_bool(buffer.has(BUFFER_RESIZABLE)))
}

fn detached(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "detached")?;
    Ok(Value::from_bool(buffer.cell.get().is_detached()))
}

/// `resize(newLength)`: within the capacity reserved at construction, so the storage never
/// moves and every export and view stays valid; grown bytes read as zero.
fn resize(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "resize")?;
    if !buffer.has(BUFFER_RESIZABLE) {
        return Err(type_error(rt, "Method ArrayBuffer.prototype.resize called on incompatible receiver #<ArrayBuffer>"));
    }
    let length = to_index(rt, arg(args, 0), "length")?;
    let cell = buffer.cell.get();
    if cell.is_detached() {
        return Err(type_error(rt, "Cannot perform ArrayBuffer.prototype.resize on a detached ArrayBuffer"));
    }
    if length > buffer.max_byte_length.get() || length > cell.capacity() {
        return Err(range_error(rt, "ArrayBuffer.prototype.resize: Invalid length parameter"));
    }
    let old = cell.byte_len();
    if length > old {
        // SAFETY: the owned capacity covers `length`; no Rust borrow of these bytes exists.
        unsafe { cell.data().add(old).write_bytes(0, length - old) };
    }
    // SAFETY: an owned cell within its capacity, checked live above.
    unsafe { cell.set_byte_len(length) };
    Ok(Value::UNDEFINED)
}

/// `slice(start, end)`: a copy into a fresh fixed-length buffer.
fn slice(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "slice")?;
    if buffer.cell.get().is_detached() {
        return Err(type_error(rt, "Cannot perform ArrayBuffer.prototype.slice on a detached ArrayBuffer"));
    }
    let length = buffer.byte_len();
    let first = relative_index(rt, arg(args, 0), length, 0)?;
    let end = relative_index(rt, arg(args, 1), length, length)?;
    let count = end.saturating_sub(first);
    let (result, fresh) = owned_array_buffer(rt, count, None)?;
    let Some((data, available)) = buffer.cell.get().live_span() else {
        return Err(type_error(rt, "Cannot perform ArrayBuffer.prototype.slice on a detached ArrayBuffer"));
    };
    if first < available {
        let copied = count.min(available - first);
        // SAFETY: the source range is inside the live span and the fresh allocation holds
        // `count` bytes; the two allocations are distinct.
        unsafe { ptr::copy_nonoverlapping(data.add(first), fresh.data(), copied) };
    }
    Ok(result)
}

fn transfer(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    transfer_buffer(rt, this, arg(args, 0), true, "transfer")
}

fn transfer_to_fixed_length(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    transfer_buffer(rt, this, arg(args, 0), false, "transferToFixedLength")
}

/// `transfer`/`transferToFixedLength`: moves owned storage into a new buffer without a copy
/// (reallocating only when the capacity changes) and detaches this one; external storage
/// is copied out and its Python exporter unpinned. Refused while Python exports the bytes.
fn transfer_buffer(rt: &mut Rt, this: Value, length: Value, preserve: bool, method: &str) -> PyResult<Value> {
    let buffer = receiver(rt, &this, method)?;
    let requested = if length.is_undefined() { None } else { Some(to_index(rt, length, "array buffer length")?) };
    let cell = buffer.cell.rc();
    if cell.is_detached() {
        return Err(type_error(rt, format_args!("Cannot perform ArrayBuffer.prototype.{method} on a detached ArrayBuffer")));
    }
    if buffer.has(BUFFER_FOREIGN) {
        return Err(type_error(rt, "Cannot transfer an ArrayBuffer whose memory is owned by its host"));
    }
    if buffer.has(BUFFER_READONLY) {
        return Err(type_error(rt, "Cannot transfer a read-only ArrayBuffer"));
    }
    let old_length = cell.byte_len();
    let new_length = requested.unwrap_or(old_length);
    let resizable = preserve && buffer.has(BUFFER_RESIZABLE);
    let capacity = if resizable { buffer.max_byte_length.get() } else { new_length };
    if new_length > capacity {
        return Err(range_error(rt, "Invalid array buffer length"));
    }
    if cell.exports.held(rt) > 0 {
        return Err(rt.raise(Exc::BufferError, "Existing exports of data: ArrayBuffer cannot be detached"));
    }
    let storage = if cell.is_owned() {
        let owned = cell.take_owned();
        match realloc_storage(owned, capacity) {
            Some(moved) => moved,
            None => {
                cell.restore_owned(owned);
                return Err(range_error(rt, "Array buffer allocation failed"));
            }
        }
    } else {
        let Some(fresh) = alloc_zeroed(capacity) else {
            return Err(range_error(rt, "Array buffer allocation failed"));
        };
        // SAFETY: the live external span holds `old_length` bytes and the fresh allocation
        // `capacity >= new_length`; they are distinct allocations.
        unsafe { ptr::copy_nonoverlapping(cell.data(), fresh.cast::<u8>(), old_length.min(new_length)) };
        fresh
    };
    if new_length > old_length {
        // SAFETY: `new_length <= capacity`, the size of `storage`.
        unsafe { storage.cast::<u8>().add(old_length).write_bytes(0, new_length - old_length) };
    }
    cell.detach();
    buffer.owner.set(Value::UNDEFINED);
    native::sync_external::<JsArrayBuffer>(rt, &this);
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let flags = if resizable { BUFFER_RESIZABLE } else { 0 };
    new_array_buffer(rt, class, BackingCell::owning(storage, new_length), capacity, flags, Value::UNDEFINED)
}

/// `ArrayBuffer.isView(arg)`.
fn is_view(_rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let value = arg(args, 0);
    Ok(Value::from_bool(typed_array(&value).is_some() || data_view(&value).is_some()))
}

/// `ArrayBuffer.fromBuffer(obj)`: a zero-copy buffer over a Python buffer exporter.
fn from_buffer(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    array_buffer_from_python(rt, arg(args, 0))
}

/// `ArrayBuffer { [Uint8Contents]: <00 01>, byteLength: 2 }`, as Node shows it.
fn repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "toString")?;
    let cell = buffer.cell.get();
    let mut text = String::from("ArrayBuffer {");
    match cell.live_span() {
        None => text.push_str(" (detached), byteLength: 0 }"),
        Some((data, length)) => {
            text.push_str(" [Uint8Contents]: <");
            let shown = length.min(50);
            for index in 0..shown {
                // SAFETY: `index < length` inside the live span; nothing runs meanwhile.
                let byte = unsafe { data.add(index).read() };
                let separator = if index == 0 { "" } else { " " };
                let _ = write!(text, "{separator}{byte:02x}");
            }
            if length > shown {
                let _ = write!(text, " ... {} more byte{}", length - shown, if length - shown == 1 { "" } else { "s" });
            }
            let _ = write!(text, ">, byteLength: {length} }}");
        }
    }
    new_str(rt, &text)
}

/// The Python export: the live bytes, pinned by a lease on the cell (detaching is refused
/// while it lives; resizing keeps the reserved storage in place).
///
/// # Safety
/// Called only by the buffer protocol, as [`BufferProcs::get`].
unsafe fn export(rt: &mut Rt, this: Value, _flags: BufferFlags) -> PyResult<BufferExport> {
    let Some(buffer) = array_buffer(&this) else {
        return Err(type_error(rt, "a bytes-like object is required"));
    };
    let cell = buffer.cell.rc();
    let Some((data, length)) = cell.live_span() else {
        return Err(type_error(rt, "Cannot export a detached ArrayBuffer"));
    };
    let access = if buffer.is_readonly() { BufferAccess::ReadOnly } else { BufferAccess::Writable };
    let lease = CellLease::acquire(cell);
    // SAFETY: the lease keeps the cell, and so its owned storage or external pin, alive;
    // owned storage is freed or moved only by a detach, refused while the lease counts an
    // export, and never moves on resize; a Python exporter's storage stays pinned by the
    // buffer's traced memoryview, which the consumer keeps reachable through this exporter.
    Ok(unsafe { BufferExport::bytes(data, length, access, Some(lease)) })
}

static PROCS: BufferProcs = BufferProcs::new(export);
