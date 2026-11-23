//! `ArrayBuffer`, the typed arrays and `DataView`, over storage shared with Python's buffer
//! protocol, plus the native byte codecs behind the self-hosted `Buffer`,
//! `TextEncoder` and `TextDecoder`.
//!
//! # Storage
//! Every `ArrayBuffer` holds one [`BackingCell`] (`Rc`), shared by all its views and by the
//! leases of its Python exports. The cell is the single source of the live span: views keep
//! no cached pointer and re-read `data`/`byte_len` from it on every access, so detaching
//! (`transfer`, `wasm.Memory` growth) sets the length to 0 once and every view sees it at
//! once. Three storages exist:
//! - *owned* bytes (`new ArrayBuffer(n)`), allocated zeroed at their full capacity
//!   (`maxByteLength` for a resizable buffer), so `resize` never moves them;
//! - a Python exporter's bytes (`ArrayBuffer.fromBuffer(bytearray)`), pinned by a private
//!   `memoryview` the buffer traces: no copy, writes are visible on both sides;
//! - a cell supplied by another owner ([`array_buffer_from_cell`], e.g. a `wasm.Memory`),
//!   kept valid by the cell's pin and the traced owner.
//!
//! Python sees all three types as PEP 3118 exporters (`memoryview(u8)`, `bytes(ab)`,
//! `struct.unpack_from`, `file.write(view)`): the export lends the cell's bytes with no
//! copy, typed arrays with their element format. While an export lives the buffer refuses
//! to detach (`BufferError`), as `bytearray` refuses to resize.
//!
//! # Safety rules
//! 1. No Rust reference or slice into backing bytes lives across a call that can run guest
//!    code (JS or Python, including `valueOf` coercions): arguments are coerced first, the
//!    span is looked up afterwards, and memory is touched with no guest call in between.
//! 2. Memory is accessed through unaligned raw reads/writes; copies that may overlap use
//!    `ptr::copy`, and conversions between overlapping views go through a temporary copy.
//! 3. Floats read from memory are boxed through `Value::from_f64`, which canonicalises NaN.
//! 4. GC values live only in traced payload fields, rooted locals, or GC lists across guest
//!    calls; never in Rust containers. No `BufferView` guard is kept beyond its call.
//!
//! Python's own `bytes`, `bytearray` and `memoryview` gain nothing: these types live in the
//! JS globals only.

mod array_buffer;
mod codecs;
mod data_view;
mod element;
#[cfg(test)]
mod tests;
mod typed_array;

pub(super) use codecs::{base64_encode, forgiving_base64_decode};


use core::alloc::Layout;
use core::cell::Cell;
use core::mem::offset_of;
use core::ptr::{self, NonNull};
use std::rc::Rc;

use abi::Value;
use gc::Tracer;
use objects::buffer::{BufferLease, ExportCounter};
use objects::dict::Dict;
use objects::native::{self, NativeObject};
use objects::typeobj::Type;
use objects::{Gc, PyResult, Rt, object_of};

pub use element::ElemKind;

use super::{registered, type_rt};
pub(crate) use typed_array::builtin_prototype;
use crate::registry::TypeKey;

/// `ArrayBuffer`.
pub static JS_ARRAY_BUFFER_TYPE: TypeKey = TypeKey::new("ArrayBuffer");
/// `%TypedArray%`, the abstract base of the typed array constructors.
pub static JS_TYPED_ARRAY_TYPE: TypeKey = TypeKey::new("TypedArray");
/// `DataView`.
pub static JS_DATA_VIEW_TYPE: TypeKey = TypeKey::new("DataView");
/// The iterator of typed array `keys`/`values`/`entries`.
pub static JS_TYPED_ARRAY_ITERATOR_TYPE: TypeKey = TypeKey::new("Array Iterator");
/// The concrete typed array constructors, indexed by [`ElemKind`] discriminant.
pub static JS_TYPED_ARRAY_KINDS: [TypeKey; 12] = [
    TypeKey::new("Int8Array"),
    TypeKey::new("Uint8Array"),
    TypeKey::new("Uint8ClampedArray"),
    TypeKey::new("Int16Array"),
    TypeKey::new("Uint16Array"),
    TypeKey::new("Int32Array"),
    TypeKey::new("Uint32Array"),
    TypeKey::new("Float32Array"),
    TypeKey::new("Float64Array"),
    TypeKey::new("BigInt64Array"),
    TypeKey::new("BigUint64Array"),
    TypeKey::new("Float16Array"),
];

/// Creates the buffer types and adds `ArrayBuffer`, the typed array constructors and
/// `DataView` to the JS globals.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(crate) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    array_buffer::install(rt, globals)?;
    typed_array::install(rt, globals)?;
    data_view::install(rt, globals)
}

/// A dict of the native byte codecs (`encodeUtf8`, `decodeBase64`, `compare`, …) for the
/// self-hosted `Buffer`/`TextEncoder`/`TextDecoder`; see `codecs.rs` for the list.
///
/// # Errors
/// Propagates allocation failures.
pub(crate) fn codec_natives(rt: &mut Rt) -> PyResult<Value> {
    codecs::natives(rt)
}

// ---------------------------------------------------------------------------------------
// Backing storage.
// ---------------------------------------------------------------------------------------

/// The live bytes of an `ArrayBuffer`, shared (`Rc`) by the buffer, all its views and the
/// leases of its Python exports, and by the owner of external storage (a `wasm.Memory`'s
/// current buffer).
///
/// `data` and `byte_len` sit at offsets 0 and 8: compiled traces load them directly and
/// reload them after every call. Detaching sets `byte_len` to 0 (and `data` dangling) once,
/// and every view reads as out of bounds from then on.
#[repr(C)]
pub struct BackingCell {
    data: Cell<*mut u8>,
    byte_len: Cell<usize>,
    detached: Cell<bool>,
    /// Python acquisitions of these bytes (memoryviews, C `Py_buffer`s); detaching or moving
    /// the storage is refused while any is held.
    exports: ExportCounter,
    /// The owned allocation (a raw `Box<[u8]>`, null when none): its length is the
    /// capacity, of which the first `byte_len` bytes are visible.
    owned: Cell<*mut [u8]>,
    /// Keeps external storage valid for as long as anything holds the cell.
    pin: Option<Rc<dyn BufferLease>>,
}

const _: () = assert!(offset_of!(BackingCell, data) == 0);
const _: () = assert!(offset_of!(BackingCell, byte_len) == size_of::<*mut u8>());

/// A null owned allocation.
const fn no_allocation() -> *mut [u8] {
    ptr::slice_from_raw_parts_mut(ptr::null_mut(), 0)
}

/// A zeroed owned allocation of `len` bytes, `None` when the allocator refuses.
fn alloc_zeroed(len: usize) -> Option<*mut [u8]> {
    if len == 0 {
        return Some(Box::into_raw(Box::<[u8]>::default()));
    }
    let layout = Layout::array::<u8>(len).ok()?;
    // SAFETY: the layout has a nonzero size.
    let data = unsafe { std::alloc::alloc_zeroed(layout) };
    (!data.is_null()).then(|| ptr::slice_from_raw_parts_mut(data, len))
}

/// Resizes an owned allocation to `capacity`, zeroing new bytes; `None` (with `storage`
/// still valid and unchanged) when the allocator refuses.
fn realloc_storage(storage: *mut [u8], capacity: usize) -> Option<*mut [u8]> {
    let old = storage.len();
    if old == capacity {
        return Some(storage);
    }
    if old == 0 || capacity == 0 {
        let fresh = alloc_zeroed(capacity)?;
        free(storage);
        return Some(fresh);
    }
    let layout = Layout::array::<u8>(old).ok()?;
    Layout::array::<u8>(capacity).ok()?;
    // SAFETY: `storage` is a live global allocation of `layout`; the new size is nonzero
    // and a valid layout size.
    let data = unsafe { std::alloc::realloc(storage.cast::<u8>(), layout, capacity) };
    if data.is_null() {
        return None;
    }
    if capacity > old {
        // SAFETY: the reallocation holds `capacity` bytes.
        unsafe { data.add(old).write_bytes(0, capacity - old) };
    }
    Some(ptr::slice_from_raw_parts_mut(data, capacity))
}

/// Frees an owned allocation (null is ignored).
fn free(storage: *mut [u8]) {
    if !storage.is_null() {
        // SAFETY: owned allocations are raw `Box<[u8]>`s (or global allocations of the same
        // layout), released exactly once by the cell that holds them.
        drop(unsafe { Box::from_raw(storage) });
    }
}

impl BackingCell {
    /// A cell owning `storage`, of which `byte_len` bytes are visible.
    fn owning(storage: *mut [u8], byte_len: usize) -> Rc<Self> {
        debug_assert!(byte_len <= storage.len());
        Rc::new(Self {
            data: Cell::new(storage.cast::<u8>()),
            byte_len: Cell::new(byte_len),
            detached: Cell::new(false),
            exports: ExportCounter::new(),
            owned: Cell::new(storage),
            pin: None,
        })
    }

    /// An empty cell: the storage of a view or buffer whose base constructor has not run.
    fn empty() -> Rc<Self> {
        Rc::new(Self {
            data: Cell::new(NonNull::dangling().as_ptr()),
            byte_len: Cell::new(0),
            detached: Cell::new(false),
            exports: ExportCounter::new(),
            owned: Cell::new(no_allocation()),
            pin: None,
        })
    }

    /// A cell over storage another owner manages (a `wasm.Memory`'s pages).
    ///
    /// # Safety
    /// The `byte_len` bytes at `data` (and any longer span later set by
    /// [`Self::set_byte_len`]) stay readable and writable at that address for the whole life
    /// of the cell: Python exports keep their span after a detach. `pin` provides this when
    /// given; with `None`, the owner passed to [`array_buffer_from_cell`] for every buffer
    /// over the cell must, and Python exports then rely on that owner being traced.
    pub unsafe fn external(data: *mut u8, byte_len: usize, pin: Option<Rc<dyn BufferLease>>) -> Self {
        Self {
            data: Cell::new(if data.is_null() { NonNull::dangling().as_ptr() } else { data }),
            byte_len: Cell::new(byte_len),
            detached: Cell::new(false),
            exports: ExportCounter::new(),
            owned: Cell::new(no_allocation()),
            pin,
        }
    }

    /// The first visible byte (dangling once detached).
    pub fn data(&self) -> *mut u8 {
        self.data.get()
    }

    /// The visible byte length (0 once detached).
    pub fn byte_len(&self) -> usize {
        self.byte_len.get()
    }

    /// Whether the cell was detached.
    pub fn is_detached(&self) -> bool {
        self.detached.get()
    }

    /// Changes the visible length of a live cell (growth of external storage).
    ///
    /// # Safety
    /// For an external cell, [`Self::external`]'s contract holds for the new length; for an
    /// owned one, `byte_len` does not exceed the owned capacity. The cell is not detached.
    pub unsafe fn set_byte_len(&self, byte_len: usize) {
        debug_assert!(!self.detached.get());
        debug_assert!(self.owned.get().is_null() || byte_len <= self.owned.get().len());
        self.byte_len.set(byte_len);
    }

    /// Detaches: every view reads length 0 at once. Owned storage is freed now when nothing
    /// exports it, otherwise when the last export lets go of the cell.
    pub fn detach(&self) {
        self.byte_len.set(0);
        self.data.set(NonNull::dangling().as_ptr());
        self.detached.set(true);
        if self.exports.active() == 0 {
            free(self.owned.replace(no_allocation()));
        }
    }

    /// The owned capacity (0 for external storage).
    fn capacity(&self) -> usize {
        let owned = self.owned.get();
        if owned.is_null() { 0 } else { owned.len() }
    }

    /// Whether the storage is owned by this cell.
    fn is_owned(&self) -> bool {
        !self.owned.get().is_null()
    }

    /// Moves the owned allocation out (the caller detaches the cell right after).
    fn take_owned(&self) -> *mut [u8] {
        self.owned.replace(no_allocation())
    }

    /// Puts back an allocation [`Self::take_owned`] removed, after a failed move.
    fn restore_owned(&self, storage: *mut [u8]) {
        self.owned.set(storage);
    }

    /// The visible span when live.
    fn live_span(&self) -> Option<(*mut u8, usize)> {
        (!self.detached.get()).then(|| (self.data.get(), self.byte_len.get()))
    }
}

impl Drop for BackingCell {
    fn drop(&mut self) {
        free(self.owned.get());
    }
}

/// A Python export's pin of a cell: it counts the acquisition and keeps the cell (owned
/// bytes or external pin) alive.
struct CellLease(Rc<BackingCell>);

impl CellLease {
    fn acquire(cell: Rc<BackingCell>) -> Rc<dyn BufferLease> {
        cell.exports.enter();
        Rc::new(Self(cell))
    }
}

// SAFETY: the cell holds no GC values; dropping touches only its counter and Rust storage.
unsafe impl BufferLease for CellLease {}

impl Drop for CellLease {
    fn drop(&mut self) {
        self.0.exports.leave();
    }
}

/// An owning `Rc<BackingCell>` stored as its raw pointer, so the pointer sits at a fixed
/// payload offset for compiled traces. Replaced only while a pending (subclass) object runs
/// its base constructor.
#[repr(transparent)]
struct CellRc(Cell<*const BackingCell>);

impl CellRc {
    fn new(cell: Rc<BackingCell>) -> Self {
        Self(Cell::new(Rc::into_raw(cell)))
    }

    /// The cell. Callers do not keep this borrow across guest code (rule 1): a pending
    /// object's constructor may replace the cell.
    fn get(&self) -> &BackingCell {
        // SAFETY: the pointer came from `Rc::into_raw` and this value owns that reference.
        unsafe { &*self.0.get() }
    }

    /// A new strong reference to the cell.
    fn rc(&self) -> Rc<BackingCell> {
        let raw = self.0.get();
        // SAFETY: as in `get`; the count is raised before the new owner is made.
        unsafe {
            Rc::increment_strong_count(raw);
            Rc::from_raw(raw)
        }
    }

    fn replace(&self, cell: Rc<BackingCell>) {
        let old = self.0.replace(Rc::into_raw(cell));
        // SAFETY: the old pointer was owned by this value and is released exactly once.
        drop(unsafe { Rc::from_raw(old) });
    }
}

impl Drop for CellRc {
    fn drop(&mut self) {
        // SAFETY: the pointer is owned by this value and released exactly once.
        drop(unsafe { Rc::from_raw(self.0.get()) });
    }
}

// ---------------------------------------------------------------------------------------
// ArrayBuffer payload.
// ---------------------------------------------------------------------------------------

/// `JsArrayBuffer` flag: `resize` is allowed up to `max_byte_length`.
const BUFFER_RESIZABLE: u8 = 1;
/// `JsArrayBuffer` flag: the storage is a readonly Python export; JS writes raise.
const BUFFER_READONLY: u8 = 2;
/// `JsArrayBuffer` flag: the cell belongs to another owner (a `wasm.Memory`); JS cannot
/// detach or transfer it.
const BUFFER_FOREIGN: u8 = 4;
/// `JsArrayBuffer` flag: a subclass instance whose base constructor has not run yet.
const BUFFER_PENDING: u8 = 8;

/// The payload of a JS `ArrayBuffer`.
pub struct JsArrayBuffer {
    cell: CellRc,
    /// `maxByteLength`: the owned capacity of a resizable buffer, else the byte length.
    max_byte_length: Cell<usize>,
    flags: Cell<u8>,
    /// What keeps external storage alive: the private `memoryview` of a Python exporter, or
    /// the owner given to [`array_buffer_from_cell`]; `undefined` for owned storage.
    owner: Cell<Value>,
}

// SAFETY: the one GC edge (`owner`) is traced; it is replaced only by the immediate
// `undefined` or under a write barrier. Dropping releases only the Rust cell reference.
unsafe impl NativeObject for JsArrayBuffer {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner.get());
    }

    fn external_bytes(&self) -> usize {
        self.cell.get().capacity()
    }
}

impl JsArrayBuffer {
    /// The shared storage cell.
    pub fn cell(&self) -> Rc<BackingCell> {
        self.cell.rc()
    }

    /// `byteLength` (0 once detached).
    pub fn byte_len(&self) -> usize {
        self.cell.get().byte_len()
    }

    /// Whether JS writes through views are refused.
    pub fn is_readonly(&self) -> bool {
        self.flags.get() & BUFFER_READONLY != 0
    }

    fn has(&self, flag: u8) -> bool {
        self.flags.get() & flag != 0
    }
}

/// The `ArrayBuffer` payload of `value`, if it is one.
pub fn array_buffer(value: &Value) -> Option<&JsArrayBuffer> {
    native::get::<JsArrayBuffer>(value)
}

/// Allocates an `ArrayBuffer` of class `class` over `cell`.
fn new_array_buffer(rt: &mut Rt, class: Gc<Type>, cell: Rc<BackingCell>, max: usize, flags: u8, owner: Value) -> PyResult<Value> {
    native::alloc(
        rt,
        class,
        JsArrayBuffer { cell: CellRc::new(cell), max_byte_length: Cell::new(max), flags: Cell::new(flags), owner: Cell::new(owner) },
    )
}

/// A fresh zeroed owned `ArrayBuffer` of `len` bytes (resizable up to `max` when given).
fn owned_array_buffer(rt: &mut Rt, len: usize, max: Option<usize>) -> PyResult<(Value, Rc<BackingCell>)> {
    let capacity = max.unwrap_or(len);
    let Some(storage) = alloc_zeroed(capacity) else {
        return Err(super::range_error(rt, "Array buffer allocation failed"));
    };
    let cell = BackingCell::owning(storage, len);
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let flags = if max.is_some() { BUFFER_RESIZABLE } else { 0 };
    let value = new_array_buffer(rt, class, Rc::clone(&cell), capacity, flags, Value::UNDEFINED)?;
    Ok((value, cell))
}

/// An owned `ArrayBuffer` taking `bytes`' allocation (no copy beyond a possible shrink).
fn array_buffer_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<(Value, Rc<BackingCell>)> {
    let len = bytes.len();
    let cell = BackingCell::owning(Box::into_raw(bytes.into_boxed_slice()), len);
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let value = new_array_buffer(rt, class, Rc::clone(&cell), len, 0, Value::UNDEFINED)?;
    Ok((value, cell))
}

/// An `ArrayBuffer` over a cell another owner manages (a `wasm.Memory`'s current pages):
/// zero copy, writable, not detachable or transferable from JS. `owner` is traced by the
/// buffer; the owner detaches the cell itself ([`BackingCell::detach`]) when its storage
/// changes in a way JS must observe (memory growth), then makes a new buffer over a new cell.
///
/// # Errors
/// Raises when the JS runtime is not installed; propagates allocation failures.
pub fn array_buffer_from_cell(rt: &mut Rt, cell: Rc<BackingCell>, owner: Value) -> PyResult<Value> {
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let len = cell.byte_len();
    new_array_buffer(rt, class, cell, len, BUFFER_FOREIGN, owner)
}

/// `ArrayBuffer.fromBuffer(obj)`: an `ArrayBuffer` over any C-contiguous Python buffer
/// exporter (`bytearray`, `memoryview`, `mmap`, `array`, `bytes`), with no copy. The
/// exporter stays pinned (a `bytearray` cannot resize) until the buffer is detached or
/// collected; readonly exports give a buffer whose views refuse writes.
///
/// # Errors
/// `TypeError` for non-exporters, `BufferError` for non-contiguous exports.
pub fn array_buffer_from_python(rt: &mut Rt, exporter: Value) -> PyResult<Value> {
    if array_buffer(&exporter).is_some() {
        return Ok(exporter);
    }
    let view = objects::buffer::memoryview_with_flags(rt, exporter, objects::buffer::BufferFlags::C_CONTIGUOUS)?;
    let Some(parts) = objects::buffer::raw_parts(&view) else {
        return Err(rt.raise(objects::Exc::BufferError, "memoryview: underlying buffer was released"));
    };
    let (data, len, readonly) = (parts.buf, parts.len, parts.readonly);
    // SAFETY: the memoryview holds an export of exactly this span; the buffer traces the
    // view (its owner), so the exporter stays pinned for as long as the buffer, its views or
    // its own Python exports (which root it) live, and the reference is dropped only by a
    // detach, which is refused while the cell is exported.
    let cell = Rc::new(unsafe { BackingCell::external(data, len, None) });
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let flags = if readonly { BUFFER_READONLY } else { 0 };
    new_array_buffer(rt, class, cell, len, flags, view)
}

// ---------------------------------------------------------------------------------------
// Views (typed arrays and DataView).
// ---------------------------------------------------------------------------------------

/// View flag: the view tracks the length of a resizable buffer (compiled traces bail).
pub const VIEW_LENGTH_TRACKING: u8 = 1;
/// View flag: the buffer is readonly; JS writes raise (compiled traces bail).
pub const VIEW_READONLY: u8 = 2;
/// View flag: a subclass instance whose base constructor has not run yet.
pub const VIEW_PENDING: u8 = 4;

/// The fields shared by typed arrays and `DataView`, at the offsets compiled traces use:
/// `cell` 0, `byte_offset` 8, `length` 16, `byte_end` 24, `kind` 32, `flags` 33,
/// `buffer` 40. All but `buffer`'s barrier-guarded store are written once, when the
/// object's base constructor runs.
#[repr(C)]
struct ViewCore {
    cell: CellRc,
    byte_offset: Cell<usize>,
    /// Element count (bytes for a `DataView`) of a fixed-length view; 0 when tracking.
    length: Cell<usize>,
    /// `byte_offset + length * width`; `byte_offset` when tracking.
    byte_end: Cell<usize>,
    kind: u8,
    flags: Cell<u8>,
    buffer: Cell<Value>,
}

/// Where a view's base constructor resolved to, before the payload exists.
struct ViewPlan {
    buffer: Value,
    cell: Rc<BackingCell>,
    byte_offset: usize,
    /// `None` for a length-tracking view.
    length: Option<usize>,
    readonly: bool,
}

impl ViewCore {
    fn new(kind: u8, shift: u32, plan: ViewPlan) -> Self {
        let (length, byte_end, flags) = Self::geometry(shift, &plan);
        Self {
            cell: CellRc::new(plan.cell),
            byte_offset: Cell::new(plan.byte_offset),
            length: Cell::new(length),
            byte_end: Cell::new(byte_end),
            kind,
            flags: Cell::new(flags),
            buffer: Cell::new(plan.buffer),
        }
    }

    fn pending(kind: u8) -> Self {
        Self {
            cell: CellRc::new(BackingCell::empty()),
            byte_offset: Cell::new(0),
            length: Cell::new(0),
            byte_end: Cell::new(0),
            kind,
            flags: Cell::new(VIEW_PENDING),
            buffer: Cell::new(Value::UNDEFINED),
        }
    }

    /// `(length, byte_end, flags)` of a plan.
    fn geometry(shift: u32, plan: &ViewPlan) -> (usize, usize, u8) {
        let (length, byte_end, mut flags) = match plan.length {
            Some(length) => (length, plan.byte_offset + (length << shift), 0),
            None => (0, plan.byte_offset, VIEW_LENGTH_TRACKING),
        };
        if plan.readonly {
            flags |= VIEW_READONLY;
        }
        (length, byte_end, flags)
    }

    /// Runs the base constructor of a pending, published object `owner`.
    fn init(&self, rt: &Rt, owner: Value, shift: u32, plan: ViewPlan) {
        let (length, byte_end, flags) = Self::geometry(shift, &plan);
        if let Some(object) = object_of(owner) {
            rt.barrier_object(object);
        }
        self.buffer.set(plan.buffer);
        self.byte_offset.set(plan.byte_offset);
        self.length.set(length);
        self.byte_end.set(byte_end);
        self.cell.replace(plan.cell);
        self.flags.set(flags);
    }

    fn is_pending(&self) -> bool {
        self.flags.get() & VIEW_PENDING != 0
    }

    fn is_readonly(&self) -> bool {
        self.flags.get() & VIEW_READONLY != 0
    }

    fn is_tracking(&self) -> bool {
        self.flags.get() & VIEW_LENGTH_TRACKING != 0
    }

    /// The first byte and the element count (bytes for `shift` 0) while the view is in
    /// bounds; `None` when its buffer is detached or shrank below it. Read afresh after any
    /// guest call; the pointer is valid for `count << shift` bytes until then.
    #[inline(always)]
    fn bounds(&self, shift: u32) -> Option<(*mut u8, usize)> {
        let cell = self.cell.get();
        if cell.detached.get() {
            return None;
        }
        let available = cell.byte_len.get();
        let offset = self.byte_offset.get();
        let count = if self.is_tracking() {
            available.checked_sub(offset)? >> shift
        } else {
            if self.byte_end.get() > available {
                return None;
            }
            self.length.get()
        };
        Some((cell.data.get().wrapping_add(offset), count))
    }
}

/// The payload of a typed array (every `ElemKind`; the class fixes the kind).
#[repr(C)]
pub struct JsTypedArray {
    core: ViewCore,
    /// The ordinary named own properties of an exact builtin typed array (a JS dict, or
    /// `undefined` until the first one is stored): those instances have no `__dict__`.
    expandos: Cell<Value>,
}

const _: () = assert!(align_of::<JsTypedArray>() <= 8);
const _: () = assert!(offset_of!(ViewCore, byte_offset) == 8);
const _: () = assert!(offset_of!(ViewCore, length) == 16);
const _: () = assert!(offset_of!(ViewCore, byte_end) == 24);
const _: () = assert!(offset_of!(ViewCore, kind) == 32);
const _: () = assert!(offset_of!(ViewCore, flags) == 33);
const _: () = assert!(offset_of!(ViewCore, buffer) == 40);

// SAFETY: both GC edges (`buffer`, `expandos`) are traced and stored under a barrier once
// published; dropping releases only the Rust cell reference.
unsafe impl NativeObject for JsTypedArray {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.core.buffer.get());
        tracer.value(self.expandos.get());
    }
}

impl JsTypedArray {
    fn with_core(core: ViewCore) -> Self {
        Self { core, expandos: Cell::new(Value::UNDEFINED) }
    }

    /// Whether JS writes raise (a readonly Python export backs the view).
    #[inline(always)]
    pub fn is_readonly(&self) -> bool {
        self.core.is_readonly()
    }

    /// `ta[index]` of a Number kind with no allocation and no guest code: the element, or
    /// `undefined` out of bounds (detached or shrunk included). BigInt kinds are a caller
    /// error; their element reads go through [`Self::get`].
    #[inline]
    pub fn number_at(&self, index: usize) -> Value {
        let kind = self.kind();
        debug_assert!(!kind.is_bigint());
        match self.span() {
            Some((data, count)) if index < count => {
                // SAFETY: `index < count` keeps the element inside the live span.
                let bits = unsafe { element::load(data.add(index << kind.shift()), kind.width()) };
                element::decode_number(kind, bits)
            }
            _ => Value::UNDEFINED,
        }
    }

    /// `ta[index] = number` of a Number kind for an already converted number, with no
    /// allocation and no guest code: stores when in bounds (out-of-bounds stores are no-ops).
    /// `false`, with nothing written, when the view is readonly: the caller must take the
    /// raising path ([`Self::set`]) instead. BigInt kinds are a caller error.
    #[inline]
    pub fn store_number(&self, index: usize, number: f64) -> bool {
        if self.core.is_readonly() {
            return false;
        }
        let kind = self.kind();
        debug_assert!(!kind.is_bigint());
        if let Some((data, count)) = self.span()
            && index < count
        {
            // SAFETY: `index < count` keeps the element inside the live, writable span.
            unsafe { element::store(data.add(index << kind.shift()), kind.width(), element::from_number(kind, number)) };
        }
        true
    }

    /// `ta[key] = value` for a numeric key: converts (guest code may run), then stores at a
    /// valid index (`None` for a canonical numeric key that is no valid index, which only
    /// converts).
    ///
    /// # Errors
    /// Conversion errors; `TypeError` for a readonly buffer and a valid index.
    pub fn set_key(&self, rt: &mut Rt, index: Option<usize>, value: Value) -> PyResult<()> {
        match index {
            Some(index) => self.set(rt, index, value),
            None => element::encode(rt, self.kind(), value).map(drop),
        }
    }

    /// The expando dict of an exact builtin typed array, if any property was stored.
    pub(crate) fn expandos(&self) -> Option<Gc<Dict>> {
        Gc::<Dict>::exact(self.expandos.get())
    }

    /// Publishes the expando dict of the published typed array `owner` (this payload).
    pub(crate) fn set_expandos(&self, rt: &Rt, owner: Value, storage: Gc<Dict>) {
        if let Some(object) = object_of(owner) {
            rt.barrier_object(object);
        }
        self.expandos.set(storage.value(rt));
    }

    /// The element kind.
    #[inline(always)]
    pub fn kind(&self) -> ElemKind {
        ElemKind::from_tag(self.core.kind).expect("valid typed array kind")
    }

    /// The view flags ([`VIEW_LENGTH_TRACKING`], [`VIEW_READONLY`], [`VIEW_PENDING`]).
    pub fn flags(&self) -> u8 {
        self.core.flags.get()
    }

    /// The `ArrayBuffer` (`undefined` while pending).
    pub fn buffer(&self) -> Value {
        self.core.buffer.get()
    }

    /// `byteOffset` (0 when out of bounds).
    pub fn byte_offset(&self) -> usize {
        if self.span().is_some() { self.core.byte_offset.get() } else { 0 }
    }

    /// `length`: the element count, 0 when out of bounds (detached or shrunk).
    #[inline]
    pub fn length(&self) -> usize {
        self.span().map_or(0, |(_, count)| count)
    }

    /// The first element's address and the element count while in bounds.
    #[inline(always)]
    fn span(&self) -> Option<(*mut u8, usize)> {
        self.core.bounds(self.kind().shift())
    }

    /// `ta[index]` for a canonical integer index: the element, or `undefined` out of bounds.
    ///
    /// # Errors
    /// Only allocation failures of wide BigInt elements.
    #[inline]
    pub fn get(&self, rt: &mut Rt, index: usize) -> PyResult<Value> {
        let kind = self.kind();
        match self.core.bounds(kind.shift()) {
            Some((data, count)) if index < count => {
                // SAFETY: `index < count` keeps the element inside the live span.
                let bits = unsafe { element::load(data.add(index << kind.shift()), kind.width()) };
                element::decode(rt, kind, bits)
            }
            _ => Ok(Value::UNDEFINED),
        }
    }

    /// `ta[index] = value`: converts first (guest code may run), then stores if `index` is
    /// still in bounds; out-of-bounds stores are no-ops, as in `ECMAScript`.
    ///
    /// # Errors
    /// Conversion errors; `TypeError` for a readonly buffer.
    #[inline]
    pub fn set(&self, rt: &mut Rt, index: usize, value: Value) -> PyResult<()> {
        let kind = self.kind();
        let bits = element::encode(rt, kind, value)?;
        self.store(rt, index, bits)
    }

    /// Stores converted bits at `index` when in bounds.
    fn store(&self, rt: &mut Rt, index: usize, bits: u64) -> PyResult<()> {
        if self.core.is_readonly() {
            return Err(super::type_error(rt, "Cannot modify a read-only typed array"));
        }
        let kind = self.kind();
        if let Some((data, count)) = self.core.bounds(kind.shift())
            && index < count
        {
            // SAFETY: `index < count` keeps the element inside the live, writable span.
            unsafe { element::store(data.add(index << kind.shift()), kind.width(), bits) };
        }
        Ok(())
    }
}

/// The typed array payload of `value`, if it is one (any kind, any subclass). Element
/// access on such a value takes precedence over every property and prototype lookup.
#[inline(always)]
pub fn typed_array(value: &Value) -> Option<&JsTypedArray> {
    native::get::<JsTypedArray>(value)
}

/// The payload of a `DataView`.
#[repr(C)]
pub struct JsDataView {
    core: ViewCore,
}

// SAFETY: as for `JsTypedArray`.
unsafe impl NativeObject for JsDataView {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.core.buffer.get());
    }
}

/// The `DataView` payload of `value`, if it is one.
pub fn data_view(value: &Value) -> Option<&JsDataView> {
    native::get::<JsDataView>(value)
}

/// The live bytes of any JS buffer object (an `ArrayBuffer`, typed array or `DataView`):
/// the cell (keeping the storage alive), the first byte, the length and whether JS may
/// write. `None` for other values; `Some(None)` when the object is detached/out of bounds.
fn js_bytes(value: &Value) -> Option<Option<(Rc<BackingCell>, *mut u8, usize, bool)>> {
    if let Some(array) = typed_array(value) {
        let shift = array.kind().shift();
        return Some(array.span().map(|(data, count)| (array.core.cell.rc(), data, count << shift, !array.core.is_readonly())));
    }
    if let Some(view) = data_view(value) {
        return Some(view.core.bounds(0).map(|(data, len)| (view.core.cell.rc(), data, len, !view.core.is_readonly())));
    }
    if let Some(buffer) = array_buffer(value) {
        let cell = buffer.cell.rc();
        let writable = !buffer.is_readonly();
        return Some(cell.live_span().map(|(data, len)| (cell, data, len, writable)));
    }
    None
}

/// Whether `value`, whose payload is `array`, is an instance of exactly the builtin
/// constructor of its kind (not a subclass instance, never pending).
#[inline]
pub fn is_builtin_instance(rt: &Rt, value: Value, array: &JsTypedArray) -> bool {
    type_rt(rt, &JS_TYPED_ARRAY_KINDS[array.core.kind as usize]).is_some_and(|ty| rt.type_of(value) == ty)
}

/// `new C(...args)` when `C` is exactly a builtin typed array constructor; `None` for every
/// other class (subclasses construct through `__new__`/`__init__`). Calling a builtin
/// constructor without `new` raises instead.
///
/// # Errors
/// Errors of the base constructor (conversions, `RangeError`, allocation failures).
pub(crate) fn construct_builtin(rt: &mut Rt, class: Gc<Type>, args: &[Value]) -> PyResult<Option<Value>> {
    typed_array::construct_builtin(rt, class, args)
}

/// The registered typed array class of `kind`.
fn kind_class(rt: &mut Rt, kind: ElemKind) -> PyResult<Gc<Type>> {
    registered(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])
}

/// The kind a class constructs and whether it is exactly the builtin constructor; `None`
/// for `%TypedArray%` itself and unrelated classes.
fn kind_of_class(rt: &Rt, class: Gc<Type>) -> Option<(ElemKind, bool)> {
    for kind in ElemKind::ALL {
        if type_rt(rt, &JS_TYPED_ARRAY_KINDS[kind as usize]) == Some(class) {
            return Some((kind, true));
        }
    }
    ElemKind::ALL.into_iter().find_map(|kind| {
        let ty = type_rt(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])?;
        objects::mro::is_subtype(class, ty).then_some((kind, false))
    })
}
