//! Immutable byte strings and mutable, externally buffered byte arrays.

use core::cell::Cell;
use core::hint::black_box;
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};
use core::slice;
use std::rc::Rc;

use abi::{GcHeader, ObjKind, Value};

use crate::buffer::{BufferAccess, BufferExport, BufferFlags, ExportCounter};
use crate::string::Str;
use crate::{
    BuiltinType, Exc, Gc, HeapObject, InstanceLayout, LeafArg, MethodDef, NativeFn, PyResult, RichOp, Rt, SigEffects,
    Slot, Type, TypeFlags, call, container, format, hashing, instance, int, number, release_buffer,
    seqiter, string, tuple, typeops, warnings,
};

mod codecs;
mod methods;
mod mutate;
mod slicing;

pub use slicing::{get_slice, slice_add_exact};

/// Immutable bytes, followed immediately by `len` payload bytes.
#[repr(C)]
pub struct Bytes {
    header: GcHeader,
    hash: Cell<i64>,
    len: Cell<usize>,
}

// SAFETY: header-first C layout, zero-valid cells, no outgoing references; size includes payload.
unsafe impl HeapObject for Bytes {
    const KIND: ObjKind = ObjKind::Bytes;
    /// The payload is followed by a NUL byte, as CPython's `ob_sval`.
    fn size(&self) -> usize {
        size_of::<Self>() + self.len.get() + 1
    }
}

/// Mutable bytes whose backing allocation is accounted for by the runtime.
#[repr(C)]
pub struct ByteArray {
    header: GcHeader,
    len: Cell<usize>,
    cap: Cell<usize>,
    base: Cell<*mut u8>,
    // data..data+len is the live window in base..base+cap, followed by a NUL.
    data: Cell<*mut u8>,
    exports: Cell<*const ExportCounter>,
}

// SAFETY: header-first C layout, zero-valid cells, external storage contains no references.
unsafe impl HeapObject for ByteArray {
    const KIND: ObjKind = ObjKind::ByteArray;
    const OWNS_EXTERNAL: bool = true;
    unsafe fn release(&self) -> usize {
        let exports = self.exports.get();
        if !exports.is_null() {
            // SAFETY: this field owns exactly one strong reference installed by buffer_export.
            drop(unsafe { Rc::from_raw(exports) });
        }
        match NonNull::new(self.base.get()) {
            // SAFETY: buffer is owned exclusively and was allocated with this capacity.
            Some(data) => unsafe { release_buffer(data, self.cap.get()) },
            None => 0,
        }
    }
}

#[derive(Clone, Copy)]
enum View {
    Bytes(Gc<Bytes>),
    Array(Gc<ByteArray>),
}
impl Bytes {
    /// Offset of the byte count for guarded native loads.
    pub const LEN_OFFSET: usize = core::mem::offset_of!(Self, len);
    /// Offset of the first inline byte for guarded native loads.
    pub const DATA_OFFSET: usize = size_of::<Self>();
}

impl ByteArray {
    /// Offset of the byte count for guarded native loads.
    pub const LEN_OFFSET: usize = core::mem::offset_of!(Self, len);
    /// Offset of the live window pointer for guarded native loads.
    pub const DATA_OFFSET: usize = core::mem::offset_of!(Self, data);
}

impl View {
    fn of(value: Value) -> Option<Self> {
        Gc::<Bytes>::downcast(value)
            .map(Self::Bytes)
            .or_else(|| Gc::<ByteArray>::downcast(value).map(Self::Array))
    }
    const fn builtin(self) -> BuiltinType {
        match self {
            Self::Bytes(_) => BuiltinType::Bytes,
            Self::Array(_) => BuiltinType::ByteArray,
        }
    }

    #[inline]
    fn exact(rt: &Rt, value: Value) -> Option<Self> {
        let view = Self::of(value)?;
        rt.is_exact(value, view.builtin()).then_some(view)
    }

    fn len(self) -> usize {
        match self {
            Self::Bytes(v) => v.len.get(),
            Self::Array(v) => v.len.get(),
        }
    }
    fn data(&self) -> &[u8] {
        match self {
            Self::Bytes(v) => as_bytes(v),
            Self::Array(v) if v.len.get() == 0 => &[],
            // SAFETY: the owner keeps its initialized buffer live; callers never retain this
            // borrow across Python callbacks or mutations of the owner.
            Self::Array(v) => unsafe { slice::from_raw_parts(v.data.get(), v.len.get()) },
        }
    }
}

fn receiver(value: Value) -> View {
    View::of(value).expect("descriptor checked bytes receiver")
}
enum ArgumentBuffer {
    Native(View),
    Copy(Vec<u8>),
}
impl ArgumentBuffer {
    fn data(&self) -> &[u8] {
        match self {
            Self::Native(view) => view.data(),
            Self::Copy(data) => data,
        }
    }
    fn len(&self) -> usize {
        self.data().len()
    }
}
/// Whether `value` exports a buffer: native exporters and classes with `__buffer__`
/// (PEP 688) alike, as CPython's `PyObject_CheckBuffer`.
fn has_buffer(rt: &mut Rt, value: Value) -> PyResult<bool> {
    crate::buffer::supports(rt, value)
}
fn buffer(rt: &mut Rt, value: Value) -> PyResult<ArgumentBuffer> {
    if let Some(view) = View::of(value) {
        return Ok(ArgumentBuffer::Native(view));
    }
    let mut export = crate::buffer::get(rt, value, BufferFlags::SIMPLE)?;
    Ok(ArgumentBuffer::Copy(export.to_vec()?))
}

/// Returns the native bytes length, ignoring Python overrides on subclasses.
pub fn len(seq: Value) -> Option<usize> {
    View::of(seq).map(View::len)
}

/// Identifies the two byte types whose sequence slots can be called directly.
#[inline]
pub fn exact_type(rt: &Rt, seq: Value) -> Option<BuiltinType> {
    View::exact(rt, seq).map(View::builtin)
}

/// Leaf subscript for the VM. A failed probe leaves index conversion, exceptions and
/// subclass slot dispatch to the ordinary protocol.
#[inline(always)]
pub fn get_smallint(rt: &Rt, seq: Value, key: Value) -> Option<Value> {
    if !key.is_int() || !seq.is_obj() {
        return None;
    }
    let view = View::exact(rt, seq)?;
    let index = crate::list::small_index(key, view.len())?;
    let data = match view {
        View::Bytes(b) => data_ptr(b),
        View::Array(b) => b.data.get(),
    };
    // SAFETY: seq roots the live window and no mutation ran after the bounds check.
    Value::int(i64::from(unsafe { data.add(index).read() }))
}

/// Overwrite one initialized byte without resizing, including while a buffer is exported.
#[inline(always)]
pub fn set_smallint(rt: &Rt, seq: Value, key: Value, value: Value) -> bool {
    if !key.is_int() || !value.is_int() || !seq.is_obj() {
        return false;
    }
    let Some(array) = Gc::<ByteArray>::downcast(seq) else {
        return false;
    };
    if !rt.is_exact(seq, BuiltinType::ByteArray) {
        return false;
    }
    let Ok(byte) = u8::try_from(value.as_int()) else {
        return false;
    };
    let Some(index) = crate::list::small_index(key, array.len.get()) else {
        return false;
    };
    // SAFETY: in the current live window; neither conversion nor store can run Python.
    unsafe { array.data.get().add(index).write(byte) };
    true
}

/// Indexes or slices a native byte sequence; the caller has selected its builtin slot.
pub fn getitem(rt: &mut Rt, seq: Value, key: Value) -> PyResult<Value> {
    mutate::getitem(rt, seq, key)
}

/// Compares exact byte sequences without slot dispatch, declining all other operands.
pub fn compare_exact(rt: &Rt, a: Value, b: Value, op: RichOp) -> Option<bool> {
    let a = View::exact(rt, a)?;
    let b = View::exact(rt, b)?;
    Some(match op {
        RichOp::Eq => a.data() == b.data(),
        RichOp::Ne => a.data() != b.data(),
        _ => op.holds(a.data().cmp(b.data())),
    })
}

/// Address of the first payload byte of `value` (followed by a NUL byte).
pub const fn data_ptr(value: Gc<Bytes>) -> *mut u8 {
    // SAFETY: every `Bytes` allocation holds its payload right after the fixed prefix.
    unsafe { value.as_ptr().add(1).cast() }
}

/// A fresh exact `bytes` of `len` zero bytes plus the NUL, unhashed and never a cached
/// singleton, for C code that fills it before publishing it
/// (`PyBytes_FromStringAndSize(NULL, n)`).
pub fn new_zeroed(rt: &mut Rt, len: usize) -> PyResult<Gc<Bytes>> {
    let ty = rt.ty(BuiltinType::Bytes);
    alloc_bytes_raw(rt, ty, len)
}

/// A fresh `bytes` instance of `ty` (`bytes` or a subtype) of `len` zero bytes plus the NUL,
/// unhashed, for C code that fills it before publishing it (`tp_alloc` of a C subtype).
pub fn new_zeroed_with_type(rt: &mut Rt, ty: Gc<Type>, len: usize) -> PyResult<Gc<Bytes>> {
    alloc_bytes_raw(rt, ty, len)
}

/// Address of the NUL-terminated logical window, or null when the array has no storage.
pub fn array_data_ptr(value: Gc<ByteArray>) -> *mut u8 {
    value.data.get()
}

/// Borrows immutable inline bytes for the lifetime of the rooted owner handle.
pub fn as_bytes(value: &Gc<Bytes>) -> &[u8] {
    // SAFETY: the rooted, nonmoving owner contains exactly len initialized inline bytes.
    unsafe { slice::from_raw_parts(value.as_ptr().add(1).cast(), value.len.get()) }
}

/// Exports native byte storage, leasing mutable arrays against resizing.
///
/// # Safety
/// The buffer consumer must keep `value` rooted until the returned export is released.
pub unsafe fn buffer_export(
    _rt: &mut Rt,
    value: Value,
    _flags: BufferFlags,
) -> PyResult<BufferExport> {
    match receiver(value) {
        View::Bytes(owner) => {
            let data = owner.as_ptr().wrapping_add(1).cast::<u8>();
            // SAFETY: immutable inline storage remains valid while the consumer roots value.
            Ok(
                unsafe {
                    BufferExport::bytes(data, owner.len.get(), BufferAccess::Immutable, None)
                },
            )
        }
        View::Array(owner) => {
            let raw = owner.exports.get();
            let counter = if raw.is_null() {
                let counter = Rc::new(ExportCounter::new());
                owner.exports.set(Rc::into_raw(Rc::clone(&counter)));
                counter
            } else {
                // SAFETY: the live owner holds a strong reference to this counter.
                unsafe { Rc::increment_strong_count(raw) };
                // SAFETY: the increment above supplies the strong reference consumed here.
                unsafe { Rc::from_raw(raw) }
            };
            let lease = ExportCounter::acquire(&counter);
            let data = NonNull::new(owner.data.get()).unwrap_or_else(NonNull::dangling);
            // SAFETY: the root retains the owner and lease prevents any backing-buffer resize.
            let export = unsafe {
                BufferExport::bytes(
                    data.as_ptr(),
                    owner.len.get(),
                    BufferAccess::Writable,
                    Some(lease),
                )
            };
            Ok(export)
        }
    }
}

/// Whether `value` is a `bytearray` (or subclass) some buffer export holds now: what JIT
/// trace leaves check to decline a resize, so the interpreter's certified path runs it
/// ([`ExportCounter::held_from_frame`]). Never allocates or collects.
#[inline]
pub fn has_exports(value: Value) -> bool {
    Gc::<ByteArray>::downcast(value).is_some_and(|array| {
        let counter = array.exports.get();
        // SAFETY: a nonnull counter is owned by the live array.
        !counter.is_null() && unsafe { &*counter }.active() != 0
    })
}

/// The export counter of `array`, made on its first use: what every resize of the array
/// checks. The array owns it; it is valid while the array lives.
pub fn bytearray_exports(array: Gc<ByteArray>) -> *const ExportCounter {
    let raw = array.exports.get();
    if !raw.is_null() {
        return raw;
    }
    let raw = Rc::into_raw(Rc::new(ExportCounter::new()));
    array.exports.set(raw);
    raw
}

fn check_exports(rt: &mut Rt, array: Gc<ByteArray>) -> PyResult<()> {
    // SAFETY: no certificate is claimed.
    unsafe { check_exports_from_frame(rt, array, false) }
}

/// [`check_exports`] in a resizing method that its dispatch certified as called directly
/// from a bytecode call window (`from_frame`): views only obsolete native stack words
/// refer to are released first ([`ExportCounter::held_from_frame`]).
///
/// # Safety
/// As for [`ExportCounter::held_from_frame`]: when `from_frame` is true, the calling body
/// holds no heap value but its rooted receiver and arguments.
#[inline]
unsafe fn check_exports_from_frame(
    rt: &mut Rt,
    array: Gc<ByteArray>,
    from_frame: bool,
) -> PyResult<()> {
    let counter = array.exports.get();
    // SAFETY: a nonnull counter is owned by a strong reference in the live array, which
    // stays rooted across the collections `held` may run (kept in this frame below); the
    // certificate is the caller's.
    let held = !counter.is_null() && unsafe { (*counter).held_from_frame(rt, from_frame) } != 0;
    core::hint::black_box(array);
    if held {
        return Err(rt.raise(
            Exc::BufferError,
            "Existing exports of data: object cannot be re-sized",
        ));
    }
    Ok(())
}

fn check_resize(rt: &mut Rt, array: Gc<ByteArray>, len: usize) -> PyResult<()> {
    if len != array.len.get() {
        check_exports(rt, array)?;
    }
    Ok(())
}

/// Copies the contents of a bytes or bytearray instance, including subclasses.
pub fn as_vec(seq: Value) -> Option<Vec<u8>> {
    View::of(seq).map(|v| v.data().to_vec())
}

/// Whether a builtin decoder must reject an unfinished final code unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DecodeMode {
    /// Decode the entire input, handling incomplete sequences as errors.
    Final,
    /// Leave unfinished trailing code units for a later call.
    Incremental,
}

/// Decodes with fixed codecs only, while honoring registered error handlers.
pub fn decode_builtin(rt: &mut Rt, data: &[u8], encoding: Value, errors: Value) -> PyResult<Value> {
    decode_builtin_stateful(rt, data, encoding, errors, DecodeMode::Final).map(|(value, _)| value)
}

/// Decodes fixed codecs and reports bytes consumed without truncating exception inputs.
pub fn decode_builtin_stateful(
    rt: &mut Rt,
    data: &[u8],
    encoding: Value,
    errors: Value,
    mode: DecodeMode,
) -> PyResult<(Value, usize)> {
    codecs::decode_impl(rt, data, encoding, errors, mode, codecs::Registry::Disabled)
}

/// Decodes a byte slice using a phase-two text codec and standard error policy.
pub fn decode(rt: &mut Rt, data: &[u8], encoding: Value, errors: Value) -> PyResult<Value> {
    codecs::decode_data(rt, data, encoding, errors)
}

fn bytes_size(rt: &mut Rt, len: usize) -> PyResult<usize> {
    size_of::<Bytes>()
        .checked_add(len)
        .and_then(|size| size.checked_add(1))
        .ok_or_else(|| rt.raise(Exc::OverflowError, "byte string is too large"))
}

fn alloc_bytes_raw(rt: &mut Rt, ty: Gc<Type>, len: usize) -> PyResult<Gc<Bytes>> {
    let size = bytes_size(rt, len)?;
    // The zeroed allocation ends with the NUL byte after the payload.
    let obj = rt.alloc::<Bytes>(ty, size)?;
    obj.len.set(len);
    obj.hash.set(-1);
    Ok(obj)
}

fn alloc_bytes(rt: &mut Rt, ty: Gc<Type>, data: &[u8]) -> PyResult<Value> {
    let len = data.len();
    let size = bytes_size(rt, len)?;
    // SAFETY: len and hash, the payload and its NUL are initialized before publication
    // or any further allocation. Exact builtin `bytes` has no fields or release callback.
    let obj = if ty == rt.ty(BuiltinType::Bytes) {
        unsafe { rt.alloc_uninit_noscan::<Bytes>(ty, size)? }
    } else {
        unsafe { rt.alloc_uninit::<Bytes>(ty, size)? }
    };
    obj.len.set(len);
    obj.hash.set(-1);
    let dest = data_ptr(obj);
    // SAFETY: dest is unpublished and has len + 1 bytes of space.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), dest, len);
        dest.add(len).write(0);
    }
    Ok(obj.value(rt))
}

/// Creates an exact bytes object, reusing the empty and single-byte caches.
pub fn from_bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    match data {
        [] if !rt.shared().consts.empty_bytes.is_unbound() => Ok(rt.shared().consts.empty_bytes),
        &[byte] => {
            let index = usize::from(byte);
            let existing = rt.shared().consts.single_bytes[index];
            if !existing.is_unbound() {
                return Ok(existing);
            }
            let value = alloc_bytes(rt, rt.ty(BuiltinType::Bytes), data)?;
            // The allocation can have run an observer that requested the same singleton.
            let slot = &mut rt.shared_mut().consts.single_bytes[index];
            if slot.is_unbound() { *slot = value; }
            Ok(*slot)
        }
        _ => alloc_bytes(rt, rt.ty(BuiltinType::Bytes), data),
    }
}

/// Concatenates independent, rooted byte spans directly into one exact `bytes`.
pub fn from_parts(rt: &mut Rt, parts: &[&[u8]]) -> PyResult<Value> {
    let len = parts.iter().try_fold(0usize, |n, part| n.checked_add(part.len()))
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    // SAFETY: the slices have exactly `len` bytes in total and the new object
    // is disjoint from every source. No Python runs during the copies.
    unsafe {
        from_fn_uninit(rt, len, |out| {
            let mut offset = 0;
            for &part in parts {
                out[offset..offset + part.len()].write_copy_of_slice(part);
                offset += part.len();
            }
        })
    }
}

/// Builds exact bytes of at most `capacity` bytes read straight into their payload.
///
/// `fill` writes a prefix of the unpublished, uninitialised payload and returns its length (as
/// `Ok(Ok(n))`); `Ok(Err(e))` and `Err` pass through with nothing published.
///
/// The fresh object stays rooted while `fill` runs, which may release the GIL or run Python
/// (a signal handler). A result that uses less than half the payload, or at most one byte,
/// is copied into exact-size or cached bytes; the unused allocation is reclaimed immediately
/// if it fits the nursery. Other results finish in place without copying.
pub fn from_filled<E>(
    rt: &mut Rt,
    capacity: usize,
    fill: impl FnOnce(&mut Rt, &mut [MaybeUninit<u8>]) -> PyResult<Result<usize, E>>,
) -> PyResult<Result<Value, E>> {
    let size = bytes_size(rt, capacity)?;
    // SAFETY: exact builtin `bytes` with inline payload, zero fields, no release callback;
    // `len` and `hash` are written below before anything can allocate.
    let obj = unsafe { rt.alloc_uninit_noscan::<Bytes>(rt.ty(BuiltinType::Bytes), size)? };
    obj.len.set(capacity);
    obj.hash.set(-1);
    let data = data_ptr(obj);
    // SAFETY: the allocation holds `capacity` payload bytes and the terminator.
    unsafe { data.add(capacity).write(0) };
    let allocation = rt.heap().unpublished_allocation(size);
    let roots = [obj.value(rt)];
    let mut range = abi::RootRange::new(roots.as_ptr(), roots.len());
    // SAFETY: `roots` and `range` stay at fixed addresses in this frame until unlinked below.
    unsafe { rt.th.link_roots(&raw mut range) };
    // SAFETY: the unpublished payload is `capacity` bytes that nothing else refers to.
    let payload = unsafe { slice::from_raw_parts_mut(data.cast::<MaybeUninit<u8>>(), capacity) };
    let filled = fill(rt, payload);
    // `obj` stays rooted until its payload is no longer read: copying a short result
    // allocates, and a collection there must not free the source.
    let mut in_place = false;
    let result = match filled {
        Ok(Ok(count)) => {
            let count = count.min(capacity);
            if count > 1 && count >= capacity / 2 {
                obj.len.set(count);
                // SAFETY: `count` is within the allocation, including the terminator.
                unsafe { data.add(count).write(0) };
                in_place = true;
                Ok(Ok(obj.value(rt)))
            } else {
                // SAFETY: `fill` initialised this prefix of the rooted object's payload.
                let written = unsafe { slice::from_raw_parts(data, count) };
                from_bytes(rt, written).map(Ok)
            }
        }
        Ok(Err(error)) => Ok(Err(error)),
        Err(raised) => Err(raised),
    };
    // SAFETY: linked above in this frame.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    if in_place {
        return result;
    }
    if let Some(allocation) = allocation {
        // SAFETY: the root is gone, and the result cannot refer to the unpublished object.
        unsafe {
            rt.heap_mut()
                .discard_unpublished_bytes(obj.header_ptr(), allocation);
        }
    }
    result
}

/// Builds exact bytes in place from a zeroed slice without an intermediate buffer.
///
/// The callback must not run Python or allocate through this runtime.
pub fn from_fn(rt: &mut Rt, len: usize, fill: impl FnOnce(&mut [u8])) -> PyResult<Value> {
    if len <= 1 {
        let mut one = [0_u8; 1];
        fill(&mut one[..len]);
        return from_bytes(rt, &one[..len]);
    }
    let size = size_of::<Bytes>()
        .checked_add(len)
        .and_then(|size| size.checked_add(1))
        .filter(|size| isize::try_from(*size).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    let obj = rt.alloc::<Bytes>(rt.ty(BuiltinType::Bytes), size)?;
    obj.len.set(len);
    obj.hash.set(-1);
    // SAFETY: the allocation is zeroed and remains unpublished until filling finishes.
    fill(unsafe { slice::from_raw_parts_mut(obj.as_ptr().add(1).cast(), len) });
    Ok(obj.value(rt))
}

/// [`from_fn`] for a `fill` that writes every byte, so the payload is not cleared first.
///
/// # Safety
/// `fill` initialises all `len` bytes of the slice it is given, without running Python or
/// allocating through this runtime.
unsafe fn from_fn_uninit(
    rt: &mut Rt,
    len: usize,
    fill: impl FnOnce(&mut [MaybeUninit<u8>]),
) -> PyResult<Value> {
    if len <= 1 {
        let mut one = [MaybeUninit::new(0_u8); 1];
        fill(&mut one[..len]);
        // SAFETY: `one` started initialised and `fill` only writes initialised bytes.
        let one = unsafe { one[0].assume_init() };
        return from_bytes(rt, &[one][..len]);
    }
    let size = size_of::<Bytes>()
        .checked_add(len)
        .and_then(|size| size.checked_add(1))
        .filter(|size| isize::try_from(*size).is_ok())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    // SAFETY: exact builtin `bytes` with inline payload, zero fields, no release callback.
    let obj = unsafe { rt.alloc_uninit_noscan::<Bytes>(rt.ty(BuiltinType::Bytes), size)? };
    obj.len.set(len);
    obj.hash.set(-1);
    let data = data_ptr(obj);
    // SAFETY: the allocation holds `len` payload bytes and the terminator, unpublished.
    unsafe {
        data.add(len).write(0);
        fill(slice::from_raw_parts_mut(
            data.cast::<MaybeUninit<u8>>(),
            len,
        ));
    }
    Ok(obj.value(rt))
}

thread_local! {
    /// The storage [`take_read`] took back from the last native `readinto` request, all zero
    /// again, for the next request of the same size ([`read_buffer`]).
    static READ_SPARE: Cell<Option<Box<[u8]>>> = const { Cell::new(None) };
}

/// Allocates an exact zero-filled bytearray of `len` bytes for a native `readinto` request
/// (`RawIOBase.read`); [`take_read`] then takes the bytes read out of it.
///
/// The storage is the one the previous request of the same size gave back when there is one:
/// `RawIOBase.readall` reads 128 KiB at a time, which a fresh zeroed allocation per call
/// costs page-cache work in the allocator for every call.
pub fn read_buffer(rt: &mut Rt, len: usize) -> PyResult<Value> {
    use std::alloc::{Layout, alloc_zeroed};

    let array = rt.alloc::<ByteArray>(rt.ty(BuiltinType::ByteArray), size_of::<ByteArray>())?;
    if len != 0 {
        let layout = len
            .checked_add(1)
            .and_then(|count| Layout::array::<u8>(count).ok())
            .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
        let spare = READ_SPARE.take();
        let data = match spare {
            Some(spare) if spare.len() == layout.size() => Box::into_raw(spare).cast::<u8>(),
            spare => {
                READ_SPARE.set(spare);
                // SAFETY: the layout includes a terminator and has nonzero size.
                let data = unsafe { alloc_zeroed(layout) };
                if data.is_null() {
                    return Err(rt.raise(Exc::MemoryError, ""));
                }
                data
            }
        };
        array.replace_storage(rt, data, layout.size());
        array.len.set(len);
        rt.heap_mut().note_external_alloc(layout.size());
    }
    Ok(array.value(rt))
}

/// Ends a native `readinto` request into `buffer` (from [`read_buffer`]) that read `read` bytes.
///
/// `read` is at most the buffer's size. This is CPython's `buffer.resize(read)` then
/// `buffer.take_bytes()`, which raise `BufferError` while the reader keeps an export of the
/// buffer (gh-60107), return its first `read` bytes and leave it empty.
///
/// When the reader left the buffer as it was given (same storage, window and size), its
/// storage, with the `read` bytes it reported cleared, goes back for the next request instead
/// of being freed. A reader that writes past what it reports leaves those bytes in a later
/// request's buffer, as CPython's uninitialised `readinto` buffers show whatever their memory
/// held.
///
/// `from_frame` certifies a native `read` called directly from a bytecode call window
/// ([`crate::typeobj::NativeFn::PositionalWithFrameOrigin`]): the export check then collects
/// obsolete views from the driver floor up ([`ExportCounter::held_from_frame`]).
///
/// # Safety
/// When `from_frame` is true, `buffer` is a registered root and the caller holds no other
/// heap value but its rooted receiver and arguments.
pub unsafe fn take_read(
    rt: &mut Rt,
    buffer: Value,
    read: usize,
    from_frame: bool,
) -> PyResult<Value> {
    let array = Gc::<ByteArray>::downcast(buffer).expect("a read buffer is a bytearray");
    let (base, len, cap) = (array.base.get(), array.len.get(), array.cap.get());
    if base.is_null() || array.data.get() != base || cap != len + 1 || read > len {
        let filled = Value::int(read as i64).expect("read size within the buffer size");
        mutate::resize(rt, buffer, filled, from_frame)?;
        return mutate::take_bytes(rt, buffer, &[]);
    }
    // SAFETY: caller contract.
    unsafe { check_exports_from_frame(rt, array, from_frame) }?;
    // SAFETY: the window holds `len >= read` initialised bytes; `from_bytes` copies them
    // before anything can change the rooted buffer.
    let result = from_bytes(rt, unsafe { slice::from_raw_parts(base, read) })?;
    array.base.set(ptr::null_mut());
    array.data.set(ptr::null_mut());
    array.cap.set(0);
    array.len.set(0);
    rt.heap_mut().note_external_free(cap);
    // SAFETY: the storage, `cap` bytes from the global allocator with alignment 1, is no
    // longer the buffer's; its first `read` bytes are inside it.
    let spare = unsafe {
        base.write_bytes(0, read);
        Box::from_raw(ptr::slice_from_raw_parts_mut(base, cap))
    };
    READ_SPARE.set(Some(spare));
    black_box(array);
    Ok(result)
}

fn array_new(rt: &mut Rt, ty: Gc<Type>, data: &[u8]) -> PyResult<Value> {
    let array = rt.alloc::<ByteArray>(ty, size_of::<ByteArray>())?;
    if !data.is_empty() {
        // The bytes and the terminator, as `PyByteArray_FromStringAndSize` allocates.
        let base = rt.buffer_alloc::<u8>(data.len() + 1)?;
        // SAFETY: the fresh buffer holds `data.len() + 1` bytes and cannot overlap `data`.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), base.as_ptr(), data.len()) };
        array.replace_storage(rt, base.as_ptr(), data.len() + 1);
        array.set_len(data.len());
    }
    Ok(array.value(rt))
}

impl ByteArray {
    /// Publishes a nonempty initialized window, including its C string terminator.
    fn set_len(&self, len: usize) {
        debug_assert!(len != 0);
        // SAFETY: callers have reserved len payload bytes and one trailing byte.
        unsafe { self.data.get().add(len).write(0) };
        self.len.set(len);
    }

    fn replace_storage(&self, rt: &mut Rt, base: *mut u8, cap: usize) {
        if let Some(old) = NonNull::new(self.base.replace(base)) {
            // SAFETY: this is the allocation base (not necessarily the logical start).
            unsafe { rt.buffer_free(old, self.cap.get()) };
        }
        self.cap.set(cap);
        self.data.set(base);
    }

    fn discard(&self, rt: &mut Rt) {
        if !self.base.get().is_null() {
            self.replace_storage(rt, ptr::null_mut(), 0);
            self.len.set(0);
        }
    }
}

/// Reserves space for growth. Compact only when it buys a proportional amount of
/// tail room: consuming one byte then appending one must not move the window each time.
fn reserve(rt: &mut Rt, array: Gc<ByteArray>, needed: usize) -> PyResult<()> {
    check_resize(rt, array, needed)?;
    let old_cap = array.cap.get();
    let head = array.data.get().addr() - array.base.get().addr();
    if needed < old_cap - head || needed == 0 {
        return Ok(());
    }
    if needed < old_cap && old_cap - needed > needed / 8 {
        // SAFETY: both ranges belong to this allocation; copy allows overlap.
        unsafe { ptr::copy(array.data.get(), array.base.get(), array.len.get()) };
        array.data.set(array.base.get());
        return Ok(());
    }
    let cap = if needed <= old_cap.saturating_add(old_cap / 8) {
        needed
            .checked_add(needed / 8)
            .and_then(|n| n.checked_add(if needed < 9 { 3 } else { 6 }))
    } else {
        needed.checked_add(1)
    }
    .filter(|n| isize::try_from(*n).is_ok())
    .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    let base = match NonNull::new(array.base.get()) {
        // SAFETY: exclusively owned allocation; failure leaves the old window intact.
        Some(base) => unsafe { rt.buffer_resize(base, old_cap, cap)? },
        None => rt.buffer_alloc::<u8>(cap)?,
    };
    if head != 0 {
        // SAFETY: growth retained the old window at offset head. Overlap is possible.
        unsafe { ptr::copy(base.as_ptr().add(head), base.as_ptr(), array.len.get()) };
    }
    array.base.set(base.as_ptr());
    array.data.set(base.as_ptr());
    array.cap.set(cap);
    Ok(())
}

fn replace_array(rt: &mut Rt, array: Gc<ByteArray>, data: &[u8]) -> PyResult<()> {
    reserve(rt, array, data.len())?;
    if data.is_empty() {
        array.discard(rt);
    } else {
        // SAFETY: capacity covers data and caller provides a nonaliasing snapshot.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), array.data.get(), data.len()) };
        array.set_len(data.len());
    }
    Ok(())
}

fn build(rt: &mut Rt, this: Value, len: usize, fill: impl FnOnce(&mut [u8])) -> PyResult<Value> {
    let result = if Gc::<ByteArray>::downcast(this).is_some() {
        let obj = rt.alloc::<ByteArray>(rt.ty(BuiltinType::ByteArray), size_of::<ByteArray>())?;
        reserve(rt, obj, len)?;
        if len == 0 {
            fill(&mut []);
        } else {
            // SAFETY: initialize the fresh allocation before making a typed byte slice.
            unsafe { ptr::write_bytes(obj.data.get(), 0, len) };
            // SAFETY: uniquely borrowed buffer with len initialized bytes.
            fill(unsafe { slice::from_raw_parts_mut(obj.data.get(), len) });
            obj.set_len(len);
        }
        obj.value(rt)
    } else {
        from_fn(rt, len, fill)?
    };
    black_box(this);
    Ok(result)
}

/// [`build`] for a `fill` that writes every byte, so the result is not cleared first.
///
/// # Safety
/// `fill` initialises all `len` bytes of the slice it is given, without running Python or
/// allocating through this runtime.
unsafe fn build_uninit(
    rt: &mut Rt,
    this: Value,
    len: usize,
    fill: impl FnOnce(&mut [MaybeUninit<u8>]),
) -> PyResult<Value> {
    let result = if Gc::<ByteArray>::downcast(this).is_some() {
        let obj = rt.alloc::<ByteArray>(rt.ty(BuiltinType::ByteArray), size_of::<ByteArray>())?;
        reserve(rt, obj, len)?;
        if len != 0 {
            // SAFETY: the fresh storage holds `len` bytes and a terminator nothing refers to;
            // the caller's `fill` initialises the bytes before `set_len` publishes them.
            fill(unsafe { slice::from_raw_parts_mut(obj.data.get().cast(), len) });
            obj.set_len(len);
        }
        obj.value(rt)
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { from_fn_uninit(rt, len, fill)? }
    };
    black_box(this);
    Ok(result)
}

/// `data` as an object of the receiver's family: a fresh `bytearray` for a bytearray, else
/// exact `bytes`. When `data` is the whole payload of an exact `bytes` receiver, that is the
/// receiver itself (CPython's `return_self`), so no-op transformations allocate nothing.
fn result_like(rt: &mut Rt, this: Value, data: &[u8]) -> PyResult<Value> {
    let result = if Gc::<ByteArray>::downcast(this).is_some() {
        array_new(rt, rt.ty(BuiltinType::ByteArray), data)
    } else if ptr::eq(data, receiver(this).data()) && rt.is_exact(this, BuiltinType::Bytes) {
        Ok(this)
    } else {
        from_bytes(rt, data)
    };
    // A borrowed external byte buffer is not itself a conservative root.
    black_box(this);
    result
}

/// Returns an integer byte, or `None` when an iterator has reached the current end.
#[inline]
pub fn item_at(seq: Value, index: usize) -> Option<Value> {
    receiver(seq)
        .data()
        .get(index)
        .map(|&b| Value::int(i64::from(b)).expect("byte fits"))
}

/// Registers both byte families, methods, and canonical immutable objects.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Bytes>();
    rt.register_kind::<ByteArray>();
    rt.set_builtin_layout(
        BuiltinType::Bytes,
        InstanceLayout {
            basic_size: size_of::<Bytes>() as u32,
            ..InstanceLayout::family(ObjKind::Bytes)
        },
    );
    rt.set_builtin_layout(
        BuiltinType::ByteArray,
        InstanceLayout {
            basic_size: size_of::<ByteArray>() as u32,
            ..InstanceLayout::family(ObjKind::ByteArray)
        },
    );
    rt.set_builtin_methods(BuiltinType::Bytes, BYTES_METHODS);
    rt.set_builtin_methods(BuiltinType::ByteArray, ARRAY_METHODS);
    rt.shared.get_mut().consts.empty_bytes = alloc_bytes(rt, rt.ty(BuiltinType::Bytes), &[])?;
    Ok(())
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, receiver(this).len() as i64)
}
/// Creates the builtin iterator for the receiver's byte storage.
pub(crate) fn iter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let ty = if Gc::<ByteArray>::downcast(this).is_some() {
        BuiltinType::ByteArrayIterator
    } else {
        BuiltinType::BytesIterator
    };
    seqiter::new(rt, rt.ty(ty), this)
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(this);
    let data = view.data();
    let quote = if data.contains(&b'\'') && !data.contains(&b'"') {
        b'"'
    } else {
        b'\''
    };
    let mut text = String::new();
    if matches!(view, View::Array(_)) {
        text.push_str(&rt.type_name(this).to_string());
        text.push('(');
    }
    text.push('b');
    text.push(char::from(quote));
    for &b in data {
        match b {
            b'\\' => text.push_str("\\\\"),
            b'\n' => text.push_str("\\n"),
            b'\r' => text.push_str("\\r"),
            b'\t' => text.push_str("\\t"),
            b if b == quote => {
                text.push('\\');
                text.push(char::from(b));
            }
            32..=126 => text.push(char::from(b)),
            _ => {
                text.push_str("\\x");
                push_hex(&mut text, b);
            }
        }
    }
    text.push(char::from(quote));
    if matches!(view, View::Array(_)) {
        text.push(')');
    }
    string::from_str(rt, &text)
}
/// `bytes.__str__` / `bytearray.__str__`: the repr, with a `BytesWarning` under `-b`.
fn str_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    warnings::bytes_str(rt, this)?;
    repr_method(rt, this)
}
fn push_hex(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(char::from(HEX[usize::from(byte >> 4)]));
    out.push(char::from(HEX[usize::from(byte & 15)]));
}
fn cmp(rt: &mut Rt, this: Value, other: Value, op: RichOp) -> PyResult<Value> {
    warnings::bytes_comparison(rt, this, other, op)?;
    if let Some(rhs) = View::of(other) {
        return Ok(Value::from_bool(
            op.holds(receiver(this).data().cmp(rhs.data())),
        ));
    }
    if Gc::<Bytes>::downcast(this).is_some() || !has_buffer(rt, other)? {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    if let Ok(rhs) = buffer(rt, other) {
        Ok(Value::from_bool(
            op.holds(receiver(this).data().cmp(rhs.data())),
        ))
    } else {
        rt.clear_exception();
        Ok(Value::NOT_IMPLEMENTED)
    }
}
macro_rules! comparisons {
    ($($f:ident => $op:ident),*) => { $(
                fn $f(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> { cmp(rt, a, b, RichOp::$op) }
    )* };
}
comparisons!(eq => Eq, ne => Ne, lt => Lt, le => Le, gt => Gt, ge => Ge);
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let bytes = Gc::<Bytes>::downcast(this).expect("bytes receiver");
    let mut hash = bytes.hash.get();
    if hash == -1 {
        hash = hashing::hash_bytes(rt, as_bytes(&bytes));
        bytes.hash.set(hash);
    }
    int::from_i64(rt, hash)
}

fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_isize(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn byte(rt: &mut Rt, value: Value) -> PyResult<u8> {
    byte_range(rt, value, "byte must be in range(0, 256)")
}
fn byte_range(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<u8> {
    let index = number::index(rt, value)?;
    int::to_i64(index)
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| rt.raise(Exc::ValueError, message))
}
fn byte_vec(rt: &mut Rt, capacity: usize) -> PyResult<Vec<u8>> {
    let mut out = Vec::new();
    out.try_reserve_exact(capacity)
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    Ok(out)
}

#[derive(Clone, Copy)]
enum Collect {
    Bytes,
    Array,
    Extend,
}

fn length_hint(rt: &mut Rt, source: Value) -> PyResult<usize> {
    if rt.type_of(source).slot(Slot::Len).is_some() {
        match container::len(rt, source) {
            Ok(len) => return Ok(len),
            Err(_) if rt.catch(Exc::TypeError) => {}
            Err(raised) => return Err(raised),
        }
    }
    if let Some(hint) = call::call_special(rt, crate::Name::LengthHint, source, &[])? {
        if hint.is_not_implemented() {
            return Ok(32);
        }
        if !rt.has_type_flags(hint, TypeFlags::INT_SUBCLASS) {
            return Err(typeops::bad_result(
                rt,
                source,
                "__length_hint__",
                "an int",
                hint,
            ));
        }
        let count = number::index_isize(rt, hint, Some(Exc::OverflowError))?;
        return usize::try_from(count).map_err(|_| container::negative_length_hint(rt, source));
    }
    Ok(32)
}

fn constructor_iterator(rt: &mut Rt, value: Value, family: &'static str) -> PyResult<Value> {
    match container::iter(rt, value) {
        Err(_) if rt.catch(Exc::TypeError) => Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot convert '{}' object to {family}",
                rt.type_name(value)
            ),
        )),
        result => result,
    }
}

fn iterable_bytes(rt: &mut Rt, value: Value, collect: Collect) -> PyResult<Vec<u8>> {
    if has_buffer(rt, value)? {
        return crate::buffer::to_vec(rt, value);
    }
    let iterator = match collect {
        Collect::Bytes => constructor_iterator(rt, value, "bytes")?,
        Collect::Array => constructor_iterator(rt, value, "bytearray")?,
        Collect::Extend => container::iter(rt, value)?,
    };
    let hint = if matches!(collect, Collect::Array) {
        0
    } else {
        length_hint(rt, value)?
    };
    let mut data = byte_vec(rt, hint)?;
    while let Some(item) = container::next(rt, iterator)? {
        let message = if matches!(collect, Collect::Bytes) {
            "bytes must be in range(0, 256)"
        } else {
            "byte must be in range(0, 256)"
        };
        let b = byte_range(rt, item, message)?;
        data.try_reserve(1)
            .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
        data.push(b);
    }
    Ok(data)
}

fn contains(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    if let Ok(index) = number::index(rt, item) {
        let b = int::to_i64(index)
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| rt.raise(Exc::ValueError, "byte must be in range(0, 256)"))?;
        Ok(Value::from_bool(receiver(this).data().contains(&b)))
    } else {
        // CPython deliberately falls back to the buffer protocol even when a custom
        // __index__ raised; this exception suppression is specific to bytes containment.
        rt.clear_exception();
        let needle = buffer(rt, item)?;
        Ok(Value::from_bool(
            methods::find_bytes(
                receiver(this).data(),
                needle.data(),
                methods::Direction::Forward,
            )
            .is_some(),
        ))
    }
}
fn concat(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Ok(rhs) = buffer(rt, other) else {
        rt.clear_exception();
        let family = if Gc::<ByteArray>::downcast(this).is_some() {
            "bytearray"
        } else {
            "bytes"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("can't concat {} to {family}", rt.type_name(other)),
        ));
    };
    let result = concat_data(rt, this, receiver(this), other, rhs.data());
    black_box(other);
    result
}

/// `this + other` (`lhs` and `rhs` their payloads) as the left operand's family. As in
/// CPython's `bytes_concat`, a `bytes` sum with an empty side is the other operand itself
/// when that one is an exact `bytes`; otherwise a fresh copy.
fn concat_data(rt: &mut Rt, this: Value, lhs: View, other: Value, rhs: &[u8]) -> PyResult<Value> {
    if let View::Bytes(_) = lhs {
        if rhs.is_empty() && rt.is_exact(this, BuiltinType::Bytes) {
            return Ok(this);
        }
        if lhs.len() == 0 && rt.is_exact(other, BuiltinType::Bytes) {
            return Ok(other);
        }
    }
    let n = lhs
        .len()
        .checked_add(rhs.len())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    // SAFETY: the two copies write all `n` bytes.
    let result = unsafe {
        build_uninit(rt, this, n, |out| {
            let (head, tail) = out.split_at_mut(lhs.len());
            head.write_copy_of_slice(lhs.data());
            tail.write_copy_of_slice(rhs);
        })
    };
    black_box(this);
    result
}

/// Concatenates exact byte sequences without dispatch, or returns `None` for other operands.
pub fn concat_exact(rt: &mut Rt, a: Value, b: Value) -> Option<PyResult<Value>> {
    let lhs = View::exact(rt, a)?;
    let rhs = View::exact(rt, b)?;
    let result = concat_data(rt, a, lhs, b, rhs.data());
    black_box(b);
    Some(result)
}

/// Handles `+=` of exact byte sequences that do not alias a mutable destination.
///
/// `from_frame` certifies a bytecode slow path whose frame roots both operands
/// ([`crate::number::inplace_op_from_frame`]): a growing `bytearray` with exports then
/// collects obsolete views from the driver floor up ([`ExportCounter::held_from_frame`]).
/// Without the certificate an exported `bytearray` is declined (`None`): the caller's generic
/// path checks its exports, and a JIT trace leaves to the interpreter's certified one.
///
/// # Safety
/// When `from_frame` is true, the published frame roots `a` and `b`, and the caller holds
/// nothing else.
pub unsafe fn inplace_concat_exact(
    rt: &mut Rt,
    a: Value,
    b: Value,
    from_frame: bool,
) -> Option<PyResult<Value>> {
    let lhs = View::exact(rt, a)?;
    let rhs = View::exact(rt, b)?;
    let result = match lhs {
        View::Bytes(_) => concat_data(rt, a, lhs, b, rhs.data()),
        View::Array(array) if a != b => {
            if has_exports(a) {
                if !from_frame {
                    return None;
                }
                if !rhs.data().is_empty() {
                    // SAFETY: caller contract; the appended bytes live in the rooted `b`.
                    if let Err(error) = unsafe { check_exports_from_frame(rt, array, true) } {
                        return Some(Err(error));
                    }
                }
            }
            mutate::append_data(rt, array, rhs.data()).map(|()| a)
        }
        View::Array(_) => return None,
    };
    black_box(b);
    Some(result)
}
/// Fills the `len` bytes at `out` with copies of their first `unit` bytes: one byte by
/// `memset`, longer units by doubling the filled prefix, so a large result costs a few
/// `memcpy` calls instead of one per copy.
///
/// # Safety
/// `out` is valid for writes of `len` bytes, its first `unit` (nonzero, at most `len`) are
/// initialised, and nothing else refers to the rest.
unsafe fn fill_repeated(out: *mut u8, len: usize, unit: usize) {
    // SAFETY: the caller guarantees the whole range is writable and its prefix initialised;
    // every copy reads only the filled prefix and writes the disjoint range after it.
    unsafe {
        if unit == 1 {
            ptr::write_bytes(out.add(1), out.read(), len - 1);
            return;
        }
        let mut filled = unit;
        while filled < len {
            let take = filled.min(len - filled);
            ptr::copy_nonoverlapping(out, out.add(filled), take);
            filled += take;
        }
    }
}
fn repeat(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?.max(0) as usize;
    let view = receiver(this);
    if count == 1 && matches!(view, View::Bytes(_)) && rt.is_exact(this, BuiltinType::Bytes) {
        return Ok(this);
    }
    let n = view
        .len()
        .checked_mul(count)
        .filter(|n| isize::try_from(*n).is_ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "repeated bytes are too long"))?;
    // SAFETY: the first copy and `fill_repeated` write all `n` bytes.
    unsafe {
        build_uninit(rt, this, n, |out| {
            if !out.is_empty() {
                out[..view.len()].write_copy_of_slice(view.data());
                // SAFETY: `out` is a whole writable slice whose first copy is in place.
                fill_repeated(out.as_mut_ptr().cast(), out.len(), view.len());
            }
        })
    }
}
fn modulo(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    crate::buffer::with_bytes_rt(rt, this, |rt, _| format::percent_bytes(rt, this, args))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
const fn rmod(_rt: &mut Rt, _this: Value, _args: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}
fn bytes_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if rt.is_exact(this, BuiltinType::Bytes) {
        Ok(this)
    } else {
        from_bytes(rt, receiver(this).data())
    }
}

/// `bytearray.__reduce__()`: CPython's `_common_reduce` with protocol 2.
fn array_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    common_reduce(rt, this, 2)
}

/// `bytearray.__reduce_ex__(proto=0)`.
fn array_reduce_ex(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let proto = match args.first() {
        Some(&proto) => c_int(rt, proto)?,
        None => 0,
    };
    common_reduce(rt, this, proto)
}

/// `(type(self), arguments, state)` with `state` the object's `__getstate__()`: no
/// arguments for an empty array, `(latin-1 text, 'latin-1')` below protocol 3 and
/// `(bytes,)` from protocol 3 on (CPython's `_common_reduce`).
fn common_reduce(rt: &mut Rt, this: Value, proto: i32) -> PyResult<Value> {
    let state = instance::getstate(rt, this)?;
    let class = rt.type_of(this).value(rt);
    let data = receiver(this).data().to_vec();
    let arguments = if data.is_empty() {
        rt.shared.get_mut().consts.empty_tuple
    } else if proto < 3 {
        let points: Vec<u32> = data.iter().map(|&byte| u32::from(byte)).collect();
        let text = string::from_code_points(rt, &points)?;
        let encoding = string::from_str(rt, "latin-1")?;
        tuple::from_slice(rt, &[text, encoding])?
    } else {
        let copy = from_bytes(rt, &data)?;
        tuple::from_slice(rt, &[copy])?
    };
    tuple::from_slice(rt, &[class, arguments, state])
}

/// `bytes.__getnewargs__()`: `(bytes(self),)`, an exact copy for a subclass.
fn getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let exact = bytes_method(rt, this)?;
    tuple::from_slice(rt, &[exact])
}

fn text_arg(rt: &mut Rt, value: Value, name: &str) -> PyResult<String> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{name} must be str, not {}", rt.type_name(value)),
        ));
    };
    if string::code_points(text).any(|cp| cp == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(text.to_string())
}

/// Binds the arguments of the bytes method or constructor `function` (Argument Clinic's
/// messages: `f() takes at most N arguments (M given)`, `f() got an unexpected keyword
/// argument 'k'`, `argument for f() given by name ('k') and position (i)`).
fn bind<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    kwnames: Value,
    names: [&str; N],
    positional: usize,
    defaults: [Value; N],
) -> PyResult<[Value; N]> {
    let mut out = defaults;
    let nkw = if kwnames.is_none() {
        0
    } else {
        container::len(rt, kwnames)?
    };
    let npos = args.len() - nkw;
    for (limit, given) in [(N, args.len()), (positional, npos)] {
        if given > limit {
            let plural = if limit == 1 { "" } else { "s" };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{function}() takes at most {limit} argument{plural} ({given} given)"),
            ));
        }
    }
    out[..npos].copy_from_slice(&args[..npos]);
    let mut present = [false; N];
    present[..npos].fill(true);
    for k in 0..nkw {
        let key = int::from_i64(rt, k as i64)?;
        let name = container::getitem(rt, kwnames, key)?;
        let name = text_arg(rt, name, "keyword")?;
        let Some(index) = names.iter().position(|n| *n == name) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{function}() got an unexpected keyword argument '{name}'"),
            ));
        };
        if present[index] {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "argument for {function}() given by name ('{name}') and position ({})",
                    index + 1
                ),
            ));
        }
        out[index] = args[npos + k];
        present[index] = true;
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum Construction {
    Bytes,
    Array,
}
fn indexable(rt: &Rt, source: Value) -> bool {
    source.is_int_or_bool() || source.is_bigint() || rt.type_of(source).slot(Slot::Index).is_some()
}
/// The size argument of `bytes(n)` / `bytearray(n)`: `None` when the conversion raised
/// `TypeError` (cleared), so the source is tried as a buffer or iterable instead, as
/// CPython does (numpy's float arrays define `__index__` and raise `TypeError` from it).
fn source_count(rt: &mut Rt, source: Value) -> PyResult<Option<usize>> {
    let count = match number::index_isize(rt, source, Some(Exc::OverflowError)) {
        Ok(count) => count,
        Err(_) if rt.catch(Exc::TypeError) => return Ok(None),
        Err(raised) => return Err(raised),
    };
    usize::try_from(count)
        .map(Some)
        .map_err(|_| rt.raise(Exc::ValueError, "negative count"))
}
fn constructor_options(rt: &mut Rt, bound: &[Value; 3], family: &str) -> PyResult<()> {
    for (i, name) in [(1, "encoding"), (2, "errors")] {
        if bound[i].is_missing() {
            continue;
        }
        let Some(text) = Gc::<Str>::downcast(bound[i]) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{family}() argument '{name}' must be str, not {}",
                    rt.arg_type_name(bound[i])
                ),
            ));
        };
        if string::code_points(text).any(|cp| cp == 0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
    }
    Ok(())
}

fn construct_data(
    rt: &mut Rt,
    source: Value,
    encoding: Value,
    errors: Value,
    construction: Construction,
) -> PyResult<Vec<u8>> {
    if !encoding.is_missing() || !errors.is_missing() {
        let Some(text) = Gc::<Str>::downcast(source) else {
            let message = if encoding.is_missing() {
                "errors without a string argument"
            } else {
                "encoding without a string argument"
            };
            return Err(rt.raise(Exc::TypeError, message));
        };
        if encoding.is_missing() {
            return Err(rt.raise(Exc::TypeError, "string argument without an encoding"));
        }
        return string::encode(rt, text, encoding, errors);
    }
    if source.is_missing() {
        return Ok(Vec::new());
    }
    if Gc::<Str>::downcast(source).is_some() {
        return Err(rt.raise(Exc::TypeError, "string argument without an encoding"));
    }
    if rt.type_of(source).slot(Slot::Iter).is_none()
        && rt.type_of(source).slot(Slot::GetItem).is_none()
    {
        let family = match construction {
            Construction::Bytes => "bytes",
            Construction::Array => "bytearray",
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "cannot convert '{}' object to {family}",
                rt.type_name(source)
            ),
        ));
    }
    iterable_bytes(
        rt,
        source,
        match construction {
            Construction::Bytes => Collect::Bytes,
            Construction::Array => Collect::Array,
        },
    )
}
fn bytes_new(rt: &mut Rt, class: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let bound = bind(
        rt,
        "bytes",
        args,
        kw,
        ["source", "encoding", "errors"],
        3,
        [Value::MISSING; 3],
    )?;
    constructor_options(rt, &bound, "bytes")?;
    let ty = Gc::<Type>::downcast(class).expect("new receiver is a class");
    if !bound[0].is_missing()
        && bound[1].is_missing()
        && bound[2].is_missing()
        && rt.type_of(bound[0]).slot(Slot::Bytes).is_none()
        && indexable(rt, bound[0])
        && let Some(count) = source_count(rt, bound[0])?
    {
        if ty == rt.ty(BuiltinType::Bytes) && count <= 1 {
            return from_bytes(rt, &[0][..count]);
        }
        return alloc_bytes_raw(rt, ty, count).map(|obj| obj.value(rt));
    }
    if !bound[0].is_missing() && bound[1].is_missing() && bound[2].is_missing() {
        if ty == rt.ty(BuiltinType::Bytes)
            && let Some(source @ View::Array(_)) = View::exact(rt, bound[0])
        {
            // An exact bytearray has neither `__bytes__` nor a Python `__buffer__`: copy its
            // window straight into the result, read after the allocation.
            // SAFETY: the copy writes all `len` bytes; the rooted argument keeps the array,
            // and the allocation runs no Python that could resize it.
            return unsafe {
                from_fn_uninit(rt, source.len(), |out| {
                    out.write_copy_of_slice(source.data());
                })
            };
        }
        if let Some(value) = call::call_slot(rt, Slot::Bytes, bound[0], &[])? {
            let Some(bytes) = Gc::<Bytes>::downcast(value) else {
                return Err(typeops::bad_result(
                    rt,
                    bound[0],
                    "__bytes__",
                    "a bytes",
                    value,
                ));
            };
            if ty == rt.ty(BuiltinType::Bytes) {
                return Ok(value);
            }
            return alloc_bytes(rt, ty, View::Bytes(bytes).data());
        }
        // Any buffer exporter, a class with `__buffer__` included (`PyObject_CheckBuffer`).
        if crate::buffer::supports(rt, bound[0])? {
            let data = crate::buffer::to_vec(rt, bound[0])?;
            return alloc_bytes(rt, ty, &data);
        }
    }
    let data = construct_data(rt, bound[0], bound[1], bound[2], Construction::Bytes)?;
    if ty == rt.ty(BuiltinType::Bytes) {
        from_bytes(rt, &data)
    } else {
        alloc_bytes(rt, ty, &data)
    }
}
fn array_alloc(rt: &mut Rt, class: Value, _args: &[Value], _kw: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("new receiver is a class");
    rt.alloc::<ByteArray>(ty, size_of::<ByteArray>())
        .map(|obj| obj.value(rt))
}
fn exact_integer_sequence(rt: &mut Rt, source: Value) -> PyResult<bool> {
    if !rt.is_exact(source, BuiltinType::List) && !rt.is_exact(source, BuiltinType::Tuple) {
        return Ok(false);
    }
    let len = container::len(rt, source)?;
    for i in 0..len {
        let key = int::from_i64(rt, i as i64)?;
        let item = container::getitem(rt, source, key)?;
        if !rt.is_exact(item, BuiltinType::Int) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn array_init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let bound = bind(
        rt,
        "bytearray",
        args,
        kw,
        ["source", "encoding", "errors"],
        3,
        [Value::MISSING; 3],
    )?;
    constructor_options(rt, &bound, "bytearray")?;
    let array = Gc::<ByteArray>::downcast(this).expect("array receiver");
    check_exports(rt, array)?;
    array.discard(rt);
    if !bound[0].is_missing()
        && bound[1].is_missing()
        && bound[2].is_missing()
        && indexable(rt, bound[0])
        && let Some(count) = source_count(rt, bound[0])?
    {
        reserve(rt, array, count)?;
        if count != 0 {
            // SAFETY: reserved capacity covers every byte being initialized.
            unsafe { ptr::write_bytes(array.data.get(), 0, count) };
            array.set_len(count);
        } else {
            array.discard(rt);
        }
        return Ok(Value::NONE);
    }
    if bound[1].is_missing()
        && bound[2].is_missing()
        && let Some(source) = View::exact(rt, bound[0])
    {
        // Exact bytes or another exact bytearray (this one is empty by now): one copy
        // into the new storage, as `PyByteArray`'s buffer path makes, with no snapshot.
        let len = source.len();
        reserve(rt, array, len)?;
        if len != 0 {
            // SAFETY: the reservation holds `len` bytes; the source is a distinct object
            // (this array was emptied above), rooted by the argument, and reserving ran no
            // Python that could resize it.
            unsafe { ptr::copy_nonoverlapping(source.data().as_ptr(), array.data.get(), len) };
            array.set_len(len);
        }
        return Ok(Value::NONE);
    }
    if bound[1].is_missing()
        && bound[2].is_missing()
        && !bound[0].is_missing()
        && crate::buffer::supports(rt, bound[0])?
    {
        let data = crate::buffer::to_vec(rt, bound[0])?;
        let result = replace_array(rt, array, &data);
        result?;
        return Ok(Value::NONE);
    }
    let source = bound[0];
    if !source.is_missing()
        && bound[1].is_missing()
        && bound[2].is_missing()
        && exact_integer_sequence(rt, source)?
    {
        let count = container::len(rt, source)?;
        reserve(rt, array, count)?;
        if count != 0 {
            // SAFETY: initialize every exposed byte, including the suffix visible on error.
            unsafe { ptr::write_bytes(array.data.get(), 0, count) };
            array.set_len(count);
        } else {
            array.discard(rt);
        }
        for i in 0..count {
            let key = int::from_i64(rt, i as i64)?;
            let item = container::getitem(rt, source, key)?;
            let b = byte(rt, item)?;
            // SAFETY: only exact ints reach this path; conversion cannot run Python.
            unsafe { array.data.get().add(i).write(b) };
        }
        return Ok(Value::NONE);
    }
    if !source.is_missing()
        && bound[1].is_missing()
        && bound[2].is_missing()
        && View::of(source).is_none()
        && Gc::<Str>::downcast(source).is_none()
        && !source.is_int_or_bool()
        && !source.is_bigint()
        && rt.type_of(source).slot(Slot::Index).is_none()
    {
        let iterator = constructor_iterator(rt, source, "bytearray")?;
        while let Some(item) = container::next(rt, iterator)? {
            mutate::append(rt, this, item, false)?;
        }
        return Ok(Value::NONE);
    }
    let data = construct_data(rt, bound[0], bound[1], bound[2], Construction::Array)?;
    replace_array(rt, array, &data)?;
    Ok(Value::NONE)
}

// Leaf declarations of the methods `bytes` and `bytearray` share (`MethodDef::as_leaf_when`,
// ADR 0223). On a receiver of the owner's exact type, exact `bytes` operands (no buffer
// export runs Python) and immediate `int` positions, widths and counts, they run no Python
// and raise lazily. They read the receiver, which a `bytearray` trace may have stored to.

/// What the leaves may do: read the receiver, allocate a result, raise.
const LEAF_EFFECTS: SigEffects = SigEffects::READS.union(SigEffects::ALLOCATES).union(SigEffects::THROWS);
/// An exact `bytes` operand.
const BYTES: LeafArg = LeafArg::Bytes { max_len: u32::MAX };
/// A subsequence or separator, then a position or count.
const SEARCH: &[LeafArg] = &[BYTES, LeafArg::INT];
/// One `bytes` operand.
const DATA: &[LeafArg] = &[BYTES];

macro_rules! common_methods {
    ($($extra:expr),* $(,)?) => { &[
        MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
        MethodDef::method("__str__", NativeFn::NoArgs(str_method)),
        MethodDef::method("__len__", NativeFn::NoArgs(length)),
        MethodDef::method("__iter__", NativeFn::NoArgs(iter)),
        MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
        MethodDef::method("__contains__", NativeFn::OneArg(contains)),
        MethodDef::method("__add__", NativeFn::OneArg(concat)).as_sequence_slot(),
        MethodDef::method("__mul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
        MethodDef::method("__rmul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
        MethodDef::method("__mod__", NativeFn::OneArg(modulo)),
        MethodDef::method("__rmod__", NativeFn::OneArg(rmod)),
        MethodDef::method("__eq__", NativeFn::OneArg(eq)), MethodDef::method("__ne__", NativeFn::OneArg(ne)),
        MethodDef::method("__lt__", NativeFn::OneArg(lt)), MethodDef::method("__le__", NativeFn::OneArg(le)),
        MethodDef::method("__gt__", NativeFn::OneArg(gt)), MethodDef::method("__ge__", NativeFn::OneArg(ge)),
        MethodDef::method("upper", NativeFn::NoArgs(methods::upper)).as_leaf(LEAF_EFFECTS),
        MethodDef::method("lower", NativeFn::NoArgs(methods::lower)).as_leaf(LEAF_EFFECTS),
        MethodDef::method("capitalize", NativeFn::NoArgs(methods::capitalize)).as_leaf(LEAF_EFFECTS),
        MethodDef::method("title", NativeFn::NoArgs(methods::title)).as_leaf(LEAF_EFFECTS),
        MethodDef::method("swapcase", NativeFn::NoArgs(methods::swapcase)).as_leaf(LEAF_EFFECTS),
        MethodDef::method("isalpha", NativeFn::NoArgs(methods::isalpha)).as_leaf(SigEffects::READS),
        MethodDef::method("isdigit", NativeFn::NoArgs(methods::isdigit)).as_leaf(SigEffects::READS),
        MethodDef::method("isalnum", NativeFn::NoArgs(methods::isalnum)).as_leaf(SigEffects::READS),
        MethodDef::method("isspace", NativeFn::NoArgs(methods::isspace)).as_leaf(SigEffects::READS),
        MethodDef::method("islower", NativeFn::NoArgs(methods::islower)).as_leaf(SigEffects::READS),
        MethodDef::method("isupper", NativeFn::NoArgs(methods::isupper)).as_leaf(SigEffects::READS),
        MethodDef::method("istitle", NativeFn::NoArgs(methods::istitle)).as_leaf(SigEffects::READS),
        MethodDef::method("isascii", NativeFn::NoArgs(methods::isascii)).as_leaf(SigEffects::READS),
        MethodDef::method("strip", NativeFn::Positional { min: 0, max: 1, f: methods::strip }).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("lstrip", NativeFn::Positional { min: 0, max: 1, f: methods::lstrip }).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("rstrip", NativeFn::Positional { min: 0, max: 1, f: methods::rstrip }).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("find", NativeFn::Positional { min: 1, max: 3, f: methods::find }).with_trace(methods::trace_find),
        MethodDef::method("rfind", NativeFn::Positional { min: 1, max: 3, f: methods::rfind }).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("index", NativeFn::Positional { min: 1, max: 3, f: methods::index }).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("rindex", NativeFn::Positional { min: 1, max: 3, f: methods::rindex }).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("count", NativeFn::Positional { min: 1, max: 3, f: methods::count }).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("startswith", NativeFn::Positional { min: 1, max: 3, f: methods::startswith }).with_trace(methods::trace_startswith),
        MethodDef::method("endswith", NativeFn::Positional { min: 1, max: 3, f: methods::endswith }).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("removeprefix", NativeFn::OneArg(methods::removeprefix)).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("removesuffix", NativeFn::OneArg(methods::removesuffix)).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("replace", NativeFn::Keywords(methods::replace)).as_leaf_when(LEAF_EFFECTS, &[BYTES, BYTES]),
        MethodDef::method("split", NativeFn::Keywords(methods::split)).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("rsplit", NativeFn::Keywords(methods::rsplit)).as_leaf_when(LEAF_EFFECTS, SEARCH),
        MethodDef::method("splitlines", NativeFn::Keywords(methods::splitlines)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::Number]),
        MethodDef::method("partition", NativeFn::OneArg(methods::partition)).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("rpartition", NativeFn::OneArg(methods::rpartition)).as_leaf_when(LEAF_EFFECTS, DATA),
        MethodDef::method("join", NativeFn::OneArg(methods::join)).with_trace(methods::trace_join),
        MethodDef::method("center", NativeFn::Positional { min: 1, max: 2, f: methods::center }).as_leaf_when(LEAF_EFFECTS, &[LeafArg::INT, BYTES]),
        MethodDef::method("ljust", NativeFn::Positional { min: 1, max: 2, f: methods::ljust }).as_leaf_when(LEAF_EFFECTS, &[LeafArg::INT, BYTES]),
        MethodDef::method("rjust", NativeFn::Positional { min: 1, max: 2, f: methods::rjust }).as_leaf_when(LEAF_EFFECTS, &[LeafArg::INT, BYTES]),
        MethodDef::method("zfill", NativeFn::OneArg(methods::zfill)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::INT]),
        MethodDef::method("expandtabs", NativeFn::Keywords(methods::expandtabs)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::INT]),
        MethodDef::method("translate", NativeFn::Keywords(methods::translate)),
        MethodDef::static_method("maketrans", NativeFn::Positional { min: 2, max: 2, f: methods::maketrans }),
        MethodDef::class_method("fromhex", NativeFn::OneArg(methods::fromhex)),
        MethodDef::method("hex", NativeFn::Keywords(methods::hex)).as_leaf_when(LEAF_EFFECTS, &[LeafArg::StrOrBytes, LeafArg::INT]),
        MethodDef::method("decode", NativeFn::Keywords(codecs::decode)).with_trace(codecs::trace_decode),
        $($extra,)*
    ] };
}
static BYTES_METHODS: &[MethodDef] = common_methods![
    MethodDef::new(NativeFn::Keywords(bytes_new)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__bytes__", NativeFn::NoArgs(bytes_method)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs)),
    MethodDef::method("__buffer__", NativeFn::OneArg(crate::buffer::dunder_buffer)),
];
static ARRAY_METHODS: &[MethodDef] = common_methods![
    MethodDef::new(NativeFn::Keywords(array_alloc)),
    MethodDef::method("__buffer__", NativeFn::OneArg(crate::buffer::dunder_buffer)),
    MethodDef::method(
        "__release_buffer__",
        NativeFn::OneArg(crate::buffer::dunder_release_buffer)
    ),
    MethodDef::none("__hash__"),
    MethodDef::method("__init__", NativeFn::Keywords(array_init)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(array_reduce)),
    MethodDef::method(
        "__reduce_ex__",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: array_reduce_ex
        }
    ),
    MethodDef::method(
        "__setitem__",
        NativeFn::PositionalWithFrameOrigin {
            min: 2,
            max: 2,
            f: mutate::setitem
        }
    ),
    MethodDef::method("__delitem__", NativeFn::OneArgWithFrameOrigin(mutate::delitem)),
    MethodDef::method("__iadd__", NativeFn::OneArgWithFrameOrigin(mutate::iadd))
        .as_sequence_slot(),
    MethodDef::method("__imul__", NativeFn::OneArgWithFrameOrigin(mutate::imul))
        .as_sequence_slot(),
    MethodDef::method("__alloc__", NativeFn::NoArgs(mutate::alloc)),
    MethodDef::method("append", NativeFn::OneArgWithFrameOrigin(mutate::append))
        .with_trace(mutate::trace_append),
    MethodDef::method("extend", NativeFn::OneArgWithFrameOrigin(mutate::extend)),
    MethodDef::method(
        "insert",
        NativeFn::PositionalWithFrameOrigin {
            min: 2,
            max: 2,
            f: mutate::insert
        }
    ),
    MethodDef::method(
        "pop",
        NativeFn::PositionalWithFrameOrigin {
            min: 0,
            max: 1,
            f: mutate::pop
        }
    ),
    MethodDef::method("remove", NativeFn::OneArgWithFrameOrigin(mutate::remove)),
    MethodDef::method("reverse", NativeFn::NoArgs(mutate::reverse)),
    MethodDef::method("clear", NativeFn::NoArgsWithFrameOrigin(mutate::clear)),
    MethodDef::method("resize", NativeFn::OneArgWithFrameOrigin(mutate::resize)),
    MethodDef::method("copy", NativeFn::NoArgs(mutate::copy)),
    MethodDef::method(
        "take_bytes",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: mutate::take_bytes
        }
    )
    .with_doc(
        "take_bytes($self, n=None, /)\n--\n\nTake *n* bytes from the bytearray and return \
         them as a bytes object.\n\n  n\n    Bytes to take, negative indexes from end. None \
         indicates all bytes."
    ),
];
