//! `ArrayBuffer`: construction (fixed and resizable), `resize`, `slice` (through the species
//! constructor), `transfer`, the immutable buffers of `transferToImmutable` and
//! `sliceToImmutable`, `ArrayBuffer.isView`, the zero-copy `ArrayBuffer.fromBuffer` over a
//! Python exporter, and the buffer's own Python buffer export; and `SharedArrayBuffer`
//! (`grow`, `slice`), the same payload under another class, never detached.

use core::fmt::Write as _;
use core::ptr;

use abi::Value;
use objects::buffer::{self, BufferAccess, BufferExport, BufferFlags, BufferProcs};
use objects::dict::Dict;
use objects::typeobj::Type;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, call, native, typeops};

use super::element::{relative_index, to_index};
use super::{
    BUFFER_FOREIGN, BUFFER_PENDING, BUFFER_READONLY, BUFFER_REBINDABLE, BUFFER_RESIZABLE, BUFFER_SHARED,
    BUFFER_UNTRANSFERABLE, BackingCell,
    CellLease, JS_ARRAY_BUFFER_TYPE, JS_SHARED_ARRAY_BUFFER_TYPE, JsArrayBuffer, alloc_zeroed,
    array_buffer, array_buffer_from_python, data_view, new_array_buffer, new_cell, owned_buffer,
    realloc_storage, typed_array,
};
use crate::js_runtime::ops_helpers::{get_prop, is_primitive};
use crate::js_runtime::{
    arg, int_value, is_callable, name, new_str, put, range_error, registered, type_error, vm_of,
};

/// Creates `ArrayBuffer` and adds it to the globals.
pub(super) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    for (key, name, doc, methods) in [
        (&JS_ARRAY_BUFFER_TYPE, "ArrayBuffer", "A fixed-length or resizable raw binary data buffer.", METHODS),
        (&JS_SHARED_ARRAY_BUFFER_TYPE, "SharedArrayBuffer", "A fixed-length or growable raw binary data buffer that is never detached.", SHARED_METHODS),
    ] {
        let ty = typeops::new_static_type(
            rt,
            &typeops::StaticTypeSpec { name, module: "js", doc: Some(doc), layout: native::layout(0), flags: TypeFlags::BASE_TYPE, methods },
            &[],
        )?;
        ty.buffer.set(Some(&PROCS));
        vm_of(rt).register_type(key, ty);
        let class = ty.value(rt);
        put(rt, globals, name, class)?;
    }
    Ok(())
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
    MethodDef::getter("immutable", immutable),
    method("resize", resize),
    method("slice", slice),
    method("sliceToImmutable", slice_to_immutable),
    method("transfer", transfer),
    method("transferToFixedLength", transfer_to_fixed_length),
    method("transferToImmutable", transfer_to_immutable),
    static_fn("isView", is_view).as_intrinsic(objects::Intrinsic::ByteIsView).with_js_length(1),
    static_fn("fromBuffer", from_buffer),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer)),
];

static SHARED_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: shared_new }),
    method("__init__", shared_init),
    MethodDef::getter("byteLength", shared_byte_length),
    MethodDef::getter("maxByteLength", shared_max_byte_length),
    MethodDef::getter("growable", growable),
    method("grow", grow),
    method("slice", shared_slice),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr)),
    MethodDef::method("__buffer__", NativeFn::OneArg(buffer::dunder_buffer)),
    MethodDef::method("__release_buffer__", NativeFn::OneArg(buffer::dunder_release_buffer)),
];

/// The `ArrayBuffer` (not shared) receiver of `method`.
fn receiver<'a>(rt: &mut Rt, this: &'a Value, method: &str) -> PyResult<&'a JsArrayBuffer> {
    match array_buffer(this) {
        Some(buffer) if !buffer.is_shared() => Ok(buffer),
        _ => Err(type_error(rt, format_args!("Method ArrayBuffer.prototype.{method} called on incompatible receiver"))),
    }
}

/// The `SharedArrayBuffer` receiver of `method`.
fn shared_receiver<'a>(rt: &mut Rt, this: &'a Value, method: &str) -> PyResult<&'a JsArrayBuffer> {
    match array_buffer(this) {
        Some(buffer) if buffer.is_shared() => Ok(buffer),
        _ => Err(type_error(rt, format_args!("Method SharedArrayBuffer.prototype.{method} called on incompatible receiver"))),
    }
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
    construct_new(rt, class, args, false)
}

/// `SharedArrayBuffer.__new__`, as [`buffer_new`].
fn shared_new(rt: &mut Rt, class: Value, args: &[Value]) -> PyResult<Value> {
    construct_new(rt, class, args, true)
}

/// The base flags of a fresh owned buffer.
fn family_flags(shared: bool, resizable: bool) -> u8 {
    (if shared { BUFFER_SHARED } else { 0 }) | if resizable { BUFFER_RESIZABLE } else { 0 }
}

fn construct_new(rt: &mut Rt, class: Value, args: &[Value], shared: bool) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).ok_or_else(|| type_error(rt, "ArrayBuffer.__new__ expects a class"))?;
    let key = if shared { &JS_SHARED_ARRAY_BUFFER_TYPE } else { &JS_ARRAY_BUFFER_TYPE };
    if registered(rt, key)? != class {
        return new_array_buffer(
            rt, class, BackingCell::empty(), BUFFER_PENDING | BUFFER_REBINDABLE | family_flags(shared, false), Value::UNDEFINED,
        );
    }
    let (length, max) = constructor_args(rt, args)?;
    owned_buffer(rt, shared, length, max).map(|(value, _)| value)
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
    let cell = new_cell(buffer.is_shared(), length, max)
        .ok_or_else(|| range_error(rt, "Array buffer allocation failed"))?;
    buffer.cell.replace(cell);
    buffer.flags.set(BUFFER_REBINDABLE | family_flags(buffer.is_shared(), max.is_some()));
    native::sync_external::<JsArrayBuffer>(rt, &this);
    Ok(Value::NONE)
}

/// `SharedArrayBuffer.__init__`, as [`buffer_init`].
fn shared_init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    buffer_init(rt, this, args)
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
        cell.capacity()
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

fn immutable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "immutable")?;
    Ok(Value::from_bool(buffer.is_readonly()))
}

fn shared_byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = shared_receiver(rt, &this, "byteLength")?;
    Ok(int_value(buffer.byte_len() as i64))
}

fn shared_max_byte_length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = shared_receiver(rt, &this, "maxByteLength")?;
    let max = if buffer.has(BUFFER_RESIZABLE) { buffer.cell.get().capacity() } else { buffer.byte_len() };
    Ok(int_value(max as i64))
}

fn growable(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let buffer = shared_receiver(rt, &this, "growable")?;
    Ok(Value::from_bool(buffer.has(BUFFER_RESIZABLE)))
}

/// `grow(newLength)`: within the reserved capacity, never shrinking, for every agent sharing
/// the store; grown bytes read as zero (nothing writes past the length) and the storage
/// never moves.
fn grow(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = shared_receiver(rt, &this, "grow")?;
    if !buffer.has(BUFFER_RESIZABLE) {
        return Err(type_error(rt, "Method SharedArrayBuffer.prototype.grow called on incompatible receiver #<SharedArrayBuffer>"));
    }
    let length = to_index(rt, arg(args, 0), "length")?;
    let cell = buffer.cell.get();
    let grown = cell.shared_store().is_some_and(|store| store.grow(length));
    if !grown {
        return Err(range_error(rt, "SharedArrayBuffer.prototype.grow: Invalid length parameter"));
    }
    cell.sync_shared();
    Ok(Value::UNDEFINED)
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
    if length > cell.capacity() {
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
    slice_impl(rt, this, buffer, args, "ArrayBuffer")
}

/// `SharedArrayBuffer.prototype.slice(start, end)`.
fn shared_slice(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = shared_receiver(rt, &this, "slice")?;
    slice_impl(rt, this, buffer, args, "SharedArrayBuffer")
}

/// `slice(start, end)`: a copy into a buffer made by the species constructor (a fresh
/// fixed-length buffer of the receiver's family by default).
fn slice_impl(rt: &mut Rt, this: Value, buffer: &JsArrayBuffer, args: &[Value], family: &str) -> PyResult<Value> {
    let shared = buffer.is_shared();
    if buffer.cell.get().is_detached() {
        return Err(type_error(rt, format_args!("Cannot perform {family}.prototype.slice on a detached ArrayBuffer")));
    }
    let length = buffer.byte_len();
    let first = relative_index(rt, arg(args, 0), length, 0)?;
    let end = relative_index(rt, arg(args, 1), length, length)?;
    let count = end.saturating_sub(first);
    let result = match species_constructor(rt, this, shared)? {
        None => owned_buffer(rt, shared, count, None)?.0,
        Some(constructor) => {
            let created = call::call(rt, constructor, &[int_value(count as i64)], Value::NONE)?;
            let Some(target) = array_buffer(&created).filter(|target| target.is_shared() == shared) else {
                return Err(type_error(rt, format_args!("{family} subclass returned this from species constructor")));
            };
            if target.cell.get().is_detached() {
                return Err(type_error(rt, format_args!("Cannot perform {family}.prototype.slice on a detached ArrayBuffer")));
            }
            if target.is_readonly() {
                return Err(type_error(rt, format_args!("{family}.prototype.slice: the species constructor returned an immutable ArrayBuffer")));
            }
            if created == this {
                return Err(type_error(rt, format_args!("{family} subclass returned this from species constructor")));
            }
            if target.byte_len() < count {
                return Err(type_error(rt, format_args!("{family}.prototype.slice: the species constructor returned a buffer too small")));
            }
            created
        }
    };
    let Some((data, available)) = buffer.cell.get().live_span() else {
        return Err(type_error(rt, format_args!("Cannot perform {family}.prototype.slice on a detached ArrayBuffer")));
    };
    let target = array_buffer(&result).expect("validated buffer");
    if first < available
        && let Some((fresh, _)) = target.cell.get().live_span()
    {
        let copied = count.min(available - first);
        // SAFETY: the source range is inside the live span and the target holds at least
        // `count` bytes; `copy` allows a target aliasing the source's storage.
        unsafe { ptr::copy(data.add(first), fresh, copied) };
    }
    Ok(result)
}

/// `SpeciesConstructor(this, %ArrayBuffer%)` (or `%SharedArrayBuffer%`): `None` for the
/// default constructor. A builtin buffer class (or subclass) whose `Symbol.species` is not
/// overridden answers itself, as the inherited `get [Symbol.species]() { return this; }`.
fn species_constructor(rt: &mut Rt, this: Value, shared: bool) -> PyResult<Option<Value>> {
    let key = name(rt, "constructor")?;
    let constructor = get_prop(rt, this, key)?;
    if constructor.is_undefined() {
        return Ok(None);
    }
    if is_primitive(constructor) {
        return Err(type_error(rt, "object.constructor is not an object"));
    }
    let species = crate::js_runtime::symbols::species(rt);
    let found = get_prop(rt, constructor, species)?;
    let family = registered(rt, if shared { &JS_SHARED_ARRAY_BUFFER_TYPE } else { &JS_ARRAY_BUFFER_TYPE })?;
    let chosen = if found.is_undefined() || found.is_none() {
        match Gc::<Type>::downcast(constructor) {
            Some(class) if objects::mro::is_subtype(class, family) => constructor,
            _ => return Ok(None),
        }
    } else {
        found
    };
    if chosen == family.value(rt) {
        return Ok(None);
    }
    if !is_callable(rt, chosen) {
        return Err(type_error(rt, "object.constructor[Symbol.species] is not a constructor"));
    }
    Ok(Some(chosen))
}

/// `sliceToImmutable(start, end)`: a copy into a fresh immutable buffer; the species
/// constructor is not consulted.
fn slice_to_immutable(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let buffer = receiver(rt, &this, "sliceToImmutable")?;
    if buffer.cell.get().is_detached() {
        return Err(type_error(rt, "Cannot perform ArrayBuffer.prototype.sliceToImmutable on a detached ArrayBuffer"));
    }
    let length = buffer.byte_len();
    let first = relative_index(rt, arg(args, 0), length, 0)?;
    let end = relative_index(rt, arg(args, 1), length, length)?;
    let count = end.saturating_sub(first);
    let Some((data, available)) = buffer.cell.get().live_span() else {
        return Err(type_error(rt, "Cannot perform ArrayBuffer.prototype.sliceToImmutable on a detached ArrayBuffer"));
    };
    if first + count > available {
        return Err(range_error(rt, "ArrayBuffer.prototype.sliceToImmutable: the buffer shrank below the end of the slice"));
    }
    let Some(storage) = alloc_zeroed(count) else {
        return Err(range_error(rt, "Array buffer allocation failed"));
    };
    // SAFETY: the source range is inside the live span; the fresh allocation holds `count`
    // bytes and is distinct from it.
    unsafe { ptr::copy_nonoverlapping(data.add(first), storage.cast::<u8>(), count) };
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    new_array_buffer(rt, class, BackingCell::owning(storage, count), BUFFER_READONLY, Value::UNDEFINED)
}

/// What a transfer makes of the new buffer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transfer {
    /// `transfer`: keeps resizability.
    Preserve,
    /// `transferToFixedLength`.
    Fixed,
    /// `transferToImmutable`: fixed length and immutable.
    Immutable,
}

fn transfer(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    transfer_buffer(rt, this, arg(args, 0), Transfer::Preserve, "transfer")
}

fn transfer_to_fixed_length(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    transfer_buffer(rt, this, arg(args, 0), Transfer::Fixed, "transferToFixedLength")
}

/// `buffer.transfer()` with no argument, for structured cloning.
pub(super) fn transfer_whole(rt: &mut Rt, buffer: Value) -> PyResult<Value> {
    transfer_buffer(rt, buffer, Value::UNDEFINED, Transfer::Preserve, "transfer")
}

fn transfer_to_immutable(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    transfer_buffer(rt, this, arg(args, 0), Transfer::Immutable, "transferToImmutable")
}

/// `transfer`/`transferToFixedLength`/`transferToImmutable`: moves owned storage into a new
/// buffer without a copy (reallocating only when the capacity changes) and detaches this
/// one; external storage is copied out and its Python exporter unpinned. Refused while
/// Python exports the bytes, and for immutable buffers before any argument is read.
/// A temporary JS-native pin makes the transfer copy without detaching its source.
fn transfer_buffer(rt: &mut Rt, this: Value, length: Value, mode: Transfer, method: &str) -> PyResult<Value> {
    let buffer = receiver(rt, &this, method)?;
    if buffer.has(BUFFER_READONLY) {
        return Err(type_error(rt, format_args!("Cannot perform ArrayBuffer.prototype.{method} on an immutable ArrayBuffer")));
    }
    let requested = if length.is_undefined() { None } else { Some(to_index(rt, length, "array buffer length")?) };
    let cell = buffer.cell.rc();
    if cell.is_detached() {
        return Err(type_error(rt, format_args!("Cannot perform ArrayBuffer.prototype.{method} on a detached ArrayBuffer")));
    }
    if buffer.has(BUFFER_FOREIGN) {
        return Err(type_error(rt, "Cannot transfer an ArrayBuffer whose memory is owned by its host"));
    }
    if buffer.has(BUFFER_UNTRANSFERABLE) {
        // V8's message for a buffer node marked untransferable.
        return Err(type_error(rt, "ArrayBuffer is not detachable and could not be cloned."));
    }
    let old_length = cell.byte_len();
    let new_length = requested.unwrap_or(old_length);
    let resizable = mode == Transfer::Preserve && buffer.has(BUFFER_RESIZABLE);
    let capacity = if resizable { cell.capacity() } else { new_length };
    if new_length > capacity {
        return Err(range_error(rt, "Invalid array buffer length"));
    }
    if cell.exports.held(rt) > 0 {
        return Err(rt.raise(Exc::BufferError, "Existing exports of data: ArrayBuffer cannot be detached"));
    }
    let detach = !cell.transfer_pinned.get();
    let storage = if detach && cell.is_owned() {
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
    if detach {
        cell.detach();
        buffer.owner.set(Value::UNDEFINED);
        native::sync_external::<JsArrayBuffer>(rt, &this);
    }
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let flags = match mode {
        Transfer::Immutable => BUFFER_READONLY,
        _ if resizable => BUFFER_RESIZABLE,
        _ => 0,
    };
    new_array_buffer(rt, class, BackingCell::owning(storage, new_length), flags, Value::UNDEFINED)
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
    let Some(buffer) = array_buffer(&this) else {
        return Err(type_error(rt, "Method ArrayBuffer.prototype.toString called on incompatible receiver"));
    };
    let cell = buffer.cell.get();
    let mut text = String::from(if buffer.is_shared() { "SharedArrayBuffer {" } else { "ArrayBuffer {" });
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
