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
//!   kept valid by the cell's pin and the traced owner;
//! - a [`SharedStore`] (`SharedArrayBuffer`, ADR 0194): bytes owned by an `Arc` that cells
//!   in several interpreters hold at once, so workers share them.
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
mod atomics;
mod codecs;
mod data_view;
mod element;
mod node_buffer;
mod node_pool;
mod shared;
#[cfg(test)]
mod tests;
mod typed_array;

pub(super) use codecs::{base64_text, forgiving_base64_text};
pub(super) use codecs::utf8_of;
pub(super) use codecs::snapshot_bytes;


use core::alloc::Layout;
use core::cell::{Cell, UnsafeCell};
use core::mem::offset_of;
use core::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::Arc;

pub use codecs::{
    NodeEncoding, node_buffer_from_vec, owned_byte_source, uint8_from_vec, with_byte_sources,
    with_stable_byte_source, with_target,
};
pub(crate) use codecs::with_source;

use abi::Value;
use gc::Tracer;
use objects::buffer::{BufferLease, ExportCounter};
use objects::dict::Dict;
use objects::native::{self, NativeObject};
use objects::typeobj::Type;
use objects::{Gc, PyResult, Rt, object_of};

pub use atomics::{AtomicOp, atomic_bigint, atomic_bigint_store};
pub use data_view::method_plan as data_view_method;
pub use element::{ElemKind, decode as decode_element, float16_bits};
pub(crate) use shared::SharedStore;

use super::{registered, type_rt};
pub(crate) use typed_array::builtin_prototype;
pub use codecs::line_index;
pub use codecs::{
    ByteDecode, ByteEncode, compare_bytes, complete_span, copy_span, decode_bytes, encode_buffer,
    encode_bytes, encode_into, fill_bytes, is_buffer_encoder_class, search_bytes, search_text,
};
pub use typed_array::{Search, fill_int_range, search_elements, trace_constructor_kind, trace_length_input, trace_new_length};
pub use typed_array::{copy_within_elements, default_copy_species, dense_set_source, set_array_elements, set_elements, slice_elements, subarray_view};
pub(crate) use typed_array::install_symbols as install_typed_array_symbols;
pub(in crate::js_runtime) use typed_array::{METHODS as TYPED_ARRAY_METHODS, pure_typed, pure_typed_accepts};
use crate::registry::TypeKey;

/// The embedded `node:buffer`'s `FastBuffer`: the forwarding `Uint8Array` subclass whose
/// prototype is `Buffer.prototype`, which the VM constructs natively (not its subclasses).
pub(super) static NODE_BUFFER: TypeKey = TypeKey::new("node:buffer.FastBuffer");

/// The embedded `node:buffer`'s `FastBuffer` class, once `node:buffer` is loaded.
pub fn fast_buffer_class(rt: &Rt) -> Option<Gc<Type>> {
    type_rt(rt, &NODE_BUFFER)
}

/// `ArrayBuffer`.
pub static JS_ARRAY_BUFFER_TYPE: TypeKey = TypeKey::new("ArrayBuffer");

/// Nonzero once any backing cell's visible bytes shrank in this process (a detach, a
/// transfer, a shrinking resize): until then every initialized fixed-length view lies inside
/// its buffer, which compiled code may rely on instead of checking each view ([`bounds_shrunk`]).
static BOUNDS_SHRUNK: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Whether a backing cell's visible bytes ever shrank in this process.
pub fn bounds_shrunk() -> bool {
    BOUNDS_SHRUNK.load(core::sync::atomic::Ordering::Relaxed) != 0
}

/// The address of the byte [`bounds_shrunk`] reads, for compiled code (0 until a shrink).
pub fn bounds_shrunk_flag() -> *const u8 {
    BOUNDS_SHRUNK.as_ptr()
}

/// Records that a backing cell's visible bytes shrank.
fn note_shrink() {
    BOUNDS_SHRUNK.store(1, core::sync::atomic::Ordering::Relaxed);
}
/// `SharedArrayBuffer`: the same payload as `ArrayBuffer`, flagged [`BUFFER_SHARED`].
pub static JS_SHARED_ARRAY_BUFFER_TYPE: TypeKey = TypeKey::new("SharedArrayBuffer");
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

/// Creates the buffer types and adds `ArrayBuffer`, `SharedArrayBuffer`, the typed array
/// constructors, `DataView` and `Atomics` to the JS globals.
///
/// # Errors
/// Propagates type-creation and allocation failures.
pub(crate) fn install(rt: &mut Rt, globals: Gc<Dict>) -> PyResult<()> {
    array_buffer::install(rt, globals)?;
    typed_array::install(rt, globals)?;
    data_view::install(rt, globals)?;
    atomics::install(rt, globals)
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

/// Only live VM-owned storage can be borrowed for a synchronous bulk read. Shared,
/// external, and not-yet-initialized cells have no such guarantee.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum BackingState {
    Private,
    NonPrivate,
    Detached,
}

const INLINE_BYTES: usize = size_of::<[u64; 4]>();
/// `Storage::Inline` tag; the next byte is the capacity for compiled initialization.
pub const INLINE_TYPED_STORAGE_TAG: u8 = 1;

/// Mutually exclusive owners. Small fixed buffers fit their aligned bytes in
/// the space otherwise used for storage pointers.
#[repr(u8)]
enum Storage {
    Allocation(Cell<*mut [u8]>),
    Inline { length: u8, words: UnsafeCell<[u64; 4]> } = INLINE_TYPED_STORAGE_TAG,
    External { _pin: Option<Rc<dyn BufferLease>> },
    Shared(Arc<SharedStore>),
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Storage>()
    <= size_of::<*mut [u8]>() + size_of::<Option<Rc<dyn BufferLease>>>() + size_of::<Option<Arc<SharedStore>>>());

/// The live bytes of an `ArrayBuffer`, shared (`Rc`) by the buffer, all its views and the
/// leases of its Python exports, and by the owner of external storage (a `wasm.Memory`'s
/// current buffer).
///
/// On 64-bit hosts `data` and `byte_len` sit at offsets 0 and 8, where compiled traces
/// reload them after every call. Detaching sets `byte_len` to 0 (and `data` dangling), so
/// every view reads as out of bounds from then on.
#[repr(C)]
pub struct BackingCell {
    data: Cell<*mut u8>,
    byte_len: Cell<usize>,
    state: Cell<BackingState>,
    transfer_pinned: Cell<bool>,
    /// Python acquisitions of these bytes (memoryviews, C `Py_buffer`s); detaching or moving
    /// the storage is refused while any is held.
    exports: ExportCounter,
    storage: Storage,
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

/// A private copy of `length` initialized bytes. No zeroing is needed for a separate allocation.
#[inline]
unsafe fn copy_cell(source: *const u8, length: usize) -> Option<Rc<BackingCell>> {
    if length <= INLINE_BYTES {
        let cell = BackingCell::inline(length as u8);
        // SAFETY: the caller keeps the source live for `length` bytes; the destination is fresh.
        unsafe { ptr::copy_nonoverlapping(source, cell.data(), length) };
        return Some(cell);
    }
    let layout = Layout::array::<u8>(length).ok()?;
    // SAFETY: the layout has a nonzero size.
    let bytes = unsafe { std::alloc::alloc(layout) };
    if bytes.is_null() {
        return None;
    }
    // SAFETY: the new allocation and the caller's source have `length` bytes and do not overlap.
    unsafe { ptr::copy_nonoverlapping(source, bytes, length) };
    Some(BackingCell::owning(ptr::slice_from_raw_parts_mut(bytes, length), length))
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
    /// Byte offset tested against [`Self::PRIVATE_STATE`] before a compiled private access.
    pub const STATE_OFFSET: usize = offset_of!(Self, state);
    /// State byte for a live VM-owned backing allocation.
    pub const PRIVATE_STATE: u8 = BackingState::Private as u8;
    /// Offset of the live export count; a slice is exclusive to the VM only at zero.
    pub const EXPORT_COUNT_OFFSET: usize = offset_of!(Self, exports) + ExportCounter::ACTIVE_OFFSET;

    /// State byte for a detached cell, including detached empty views.
    pub const DETACHED_STATE: u8 = BackingState::Detached as u8;

    /// A cell owning `storage`, of which `byte_len` bytes are visible.
    fn owning(storage: *mut [u8], byte_len: usize) -> Rc<Self> {
        debug_assert!(byte_len <= storage.len());
        Rc::new(Self {
            data: Cell::new(storage.cast::<u8>()),
            byte_len: Cell::new(byte_len),
            state: Cell::new(BackingState::Private),
            transfer_pinned: Cell::new(false),
            exports: ExportCounter::new(),
            storage: Storage::Allocation(Cell::new(storage)),
        })
    }

    #[inline]
    fn inline(length: u8) -> Rc<Self> {
        Rc::new(Self::inline_bytes(length, [0; 4]))
    }

    #[inline]
    fn inline_bytes(length: u8, words: [u64; 4]) -> Self {
        debug_assert!(usize::from(length) <= INLINE_BYTES);
        Self {
            data: Cell::new(NonNull::dangling().as_ptr()),
            byte_len: Cell::new(usize::from(length)),
            state: Cell::new(BackingState::Private),
            transfer_pinned: Cell::new(false),
            exports: ExportCounter::new(),
            storage: Storage::Inline { words: UnsafeCell::new(words), length },
        }
    }

    /// A cell over the bytes of `store`, with its current length.
    fn shared(store: Arc<SharedStore>) -> Rc<Self> {
        Rc::new(Self {
            data: Cell::new(store.data()),
            byte_len: Cell::new(store.len()),
            state: Cell::new(BackingState::NonPrivate),
            transfer_pinned: Cell::new(false),
            exports: ExportCounter::new(),
            storage: Storage::Shared(store),
        })
    }

    /// The shared store of a `SharedArrayBuffer`'s cell.
    pub(crate) fn shared_store(&self) -> Option<&Arc<SharedStore>> {
        if let Storage::Shared(store) = &self.storage { Some(store) } else { None }
    }

    /// Takes on growth of a shared store made through another cell (another agent's
    /// `grow`); lengths only grow.
    #[inline]
    fn sync_shared(&self) {
        if let Storage::Shared(store) = &self.storage {
            let len = store.len();
            if len > self.byte_len.get() {
                self.byte_len.set(len);
            }
        }
    }

    /// An empty cell: the storage of a view or buffer whose base constructor has not run.
    fn empty() -> Rc<Self> {
        Rc::new(Self {
            data: Cell::new(NonNull::dangling().as_ptr()),
            byte_len: Cell::new(0),
            state: Cell::new(BackingState::NonPrivate),
            transfer_pinned: Cell::new(false),
            exports: ExportCounter::new(),
            storage: Storage::External { _pin: None },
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
            state: Cell::new(BackingState::NonPrivate),
            transfer_pinned: Cell::new(false),
            exports: ExportCounter::new(),
            storage: Storage::External { _pin: pin },
        }
    }

    /// The first visible byte (dangling once detached).
    pub fn data(&self) -> *mut u8 {
        // A host can move a uniquely owned BackingCell before passing it to
        // another buffer. Keep the Rust API independent of its old Rc address.
        if let Storage::Inline { words, .. } = &self.storage && !self.is_detached() {
            return words.get().cast();
        }
        self.data.get()
    }

    /// The visible byte length (0 once detached).
    pub fn byte_len(&self) -> usize {
        self.byte_len.get()
    }

    /// Whether the cell was detached.
    pub fn is_detached(&self) -> bool {
        self.state.get() == BackingState::Detached
    }

    /// Can this interpreter borrow the live bytes until the next guest call?
    #[inline]
    pub(super) fn can_compare(&self) -> bool {
        self.state.get() == BackingState::Private && self.exports.active() == 0
    }

    /// Changes the visible length of a live cell (growth of external storage).
    ///
    /// # Safety
    /// For an external cell, [`Self::external`]'s contract holds for the new length; for an
    /// owned one, `byte_len` does not exceed the owned capacity. The cell is not detached.
    pub unsafe fn set_byte_len(&self, byte_len: usize) {
        debug_assert!(!self.is_detached());
        debug_assert!(matches!(&self.storage, Storage::External { .. } | Storage::Shared(_))
            || byte_len <= self.capacity());
        if byte_len < self.byte_len.get() {
            note_shrink();
        }
        self.byte_len.set(byte_len);
    }

    /// Detaches: every view reads length 0 at once. Owned storage is freed now when nothing
    /// exports it, otherwise when the last export lets go of the cell.
    pub fn detach(&self) {
        note_shrink();
        self.byte_len.set(0);
        self.data.set(NonNull::dangling().as_ptr());
        self.state.set(BackingState::Detached);
        if self.exports.active() == 0 && let Storage::Allocation(owned) = &self.storage {
            free(owned.replace(no_allocation()));
        }
    }

    /// The owned or shared capacity (0 for external storage).
    fn capacity(&self) -> usize {
        match &self.storage {
            Storage::Shared(store) => store.capacity(),
            Storage::Allocation(owned) => owned.get().len(),
            Storage::Inline { length, .. } if !self.is_detached() || self.exports.active() != 0 => usize::from(*length),
            _ => 0,
        }
    }

    /// Whether this cell has a separate allocation that transfer can take
    /// without copying (an inline buffer uses the ordinary copy-out path).
    fn is_owned(&self) -> bool {
        matches!(&self.storage, Storage::Allocation(owned) if !owned.get().is_null())
    }

    /// Moves the owned allocation out (the caller detaches the cell right after).
    fn take_owned(&self) -> *mut [u8] {
        let Storage::Allocation(owned) = &self.storage else { unreachable!("separate owned storage") };
        owned.replace(no_allocation())
    }

    /// Puts back an allocation [`Self::take_owned`] removed, after a failed move.
    fn restore_owned(&self, storage: *mut [u8]) {
        let Storage::Allocation(owned) = &self.storage else { unreachable!("separate owned storage") };
        owned.set(storage);
    }

    /// The visible span when live.
    fn live_span(&self) -> Option<(*mut u8, usize)> {
        (!self.is_detached()).then(|| (self.data(), self.byte_len.get()))
    }
}

impl Drop for BackingCell {
    fn drop(&mut self) {
        if let Storage::Allocation(owned) = &self.storage { free(owned.get()); }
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
    #[inline]
    fn new(cell: Rc<BackingCell>) -> Self {
        Self(Cell::new(Self::pinned_raw(cell)))
    }

    #[inline]
    fn pinned_raw(cell: Rc<BackingCell>) -> *const BackingCell {
        // Publish the compiled-code data word only under this strong Rc.
        // While a VM buffer or view exists, the allocation cannot move.
        if let Storage::Inline { .. } = &cell.storage { cell.data.set(cell.data()); }
        Rc::into_raw(cell)
    }

    /// The cell. Callers do not keep this borrow across guest code (rule 1): a pending
    /// object's constructor may replace the cell.
    #[inline]
    const fn get(&self) -> &BackingCell {
        // SAFETY: the pointer came from `Rc::into_raw`; this value owns the reference,
        // or the immutable backing of its traced buffer owns it.
        unsafe { &*self.0.get() }
    }

    /// A new strong reference to the cell.
    #[inline]
    fn rc(&self) -> Rc<BackingCell> {
        let raw = self.0.get();
        // SAFETY: as in `get`; the count is raised before the new owner is made.
        unsafe {
            Rc::increment_strong_count(raw);
            Rc::from_raw(raw)
        }
    }

    fn replace(&self, cell: Rc<BackingCell>) {
        let old = self.0.replace(Self::pinned_raw(cell));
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

/// `JsArrayBuffer` flag: the cell reserves exactly `maxByteLength` bytes for resize/grow.
const BUFFER_RESIZABLE: u8 = 1;
/// `JsArrayBuffer` flag: immutable to JS (`transferToImmutable`, `sliceToImmutable`, or a
/// readonly Python export): views refuse writes, and the buffer cannot detach or resize.
const BUFFER_READONLY: u8 = 2;
/// `JsArrayBuffer` flag: the cell belongs to another owner (a `wasm.Memory`); JS cannot
/// detach or transfer it.
const BUFFER_FOREIGN: u8 = 4;
/// `JsArrayBuffer` flag: a subclass instance whose base constructor has not run yet.
const BUFFER_PENDING: u8 = 8;
/// `JsArrayBuffer` flag: a `SharedArrayBuffer` (never detached; `grow` instead of `resize`).
const BUFFER_SHARED: u8 = 16;
/// The buffer was created pending, so a reentrant initializer may still replace its cell.
const BUFFER_REBINDABLE: u8 = 32;
/// `JsArrayBuffer` flag: marked untransferable (node's `markAsUntransferable`, as the
/// `Buffer` pool is): `transfer` and structured-clone transfer lists refuse it.
const BUFFER_UNTRANSFERABLE: u8 = 64;

/// The payload of a JS `ArrayBuffer`.
#[repr(C)]
pub struct JsArrayBuffer {
    cell: CellRc,
    flags: Cell<u8>,
    /// What keeps external storage alive: the private `memoryview` of a Python exporter, or
    /// the owner given to [`array_buffer_from_cell`]; `undefined` for owned storage.
    owner: Cell<Value>,
    /// The ordinary own properties of an exact builtin buffer (a JS dict, or `undefined`
    /// until the first one is stored): those instances have no `__dict__`.
    expandos: Cell<Value>,
}

// SAFETY: both GC edges (`owner`, `expandos`) are traced; they are replaced only by the
// immediate `undefined` or under a write barrier. Dropping releases only the Rust cell
// reference.
unsafe impl NativeObject for JsArrayBuffer {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner.get());
        tracer.value(self.expandos.get());
    }

    fn external_bytes(&self) -> usize {
        self.cell.get().capacity()
    }
}

impl JsArrayBuffer {
    /// Offset of the backing-cell pointer from the native payload start, for compiled code.
    pub const CELL_OFFSET: usize = offset_of!(Self, cell);

    /// The shared storage cell.
    pub fn cell(&self) -> Rc<BackingCell> {
        self.cell.rc()
    }

    /// `byteLength` (0 once detached; a `SharedArrayBuffer`'s length grown anywhere).
    pub fn byte_len(&self) -> usize {
        let cell = self.cell.get();
        cell.sync_shared();
        cell.byte_len()
    }

    /// Whether the buffer is immutable to JS: views refuse writes.
    pub fn is_readonly(&self) -> bool {
        self.flags.get() & BUFFER_READONLY != 0
    }

    /// Whether this is a `SharedArrayBuffer`.
    pub fn is_shared(&self) -> bool {
        self.flags.get() & BUFFER_SHARED != 0
    }

    /// Backing safe for a synchronous native comparison (including an already detached
    /// buffer). Shared, externally owned and currently exported bytes may change without
    /// this interpreter running any guest code; do not borrow those for a bulk read.
    pub(super) fn private_comparison_cell(&self) -> Option<&BackingCell> {
        let cell = self.cell.get();
        (!self.has(BUFFER_SHARED | BUFFER_FOREIGN) && (cell.is_detached() || cell.can_compare())).then_some(cell)
    }

    /// The expando dict of an exact builtin buffer, if any property was stored.
    pub(crate) fn expandos(&self) -> Option<Gc<Dict>> {
        Gc::<Dict>::exact(self.expandos.get())
    }

    /// Publishes the expando dict of the published buffer `owner` (this payload).
    pub(crate) fn set_expandos(&self, rt: &Rt, owner: Value, storage: Gc<Dict>) {
        if let Some(object) = object_of(owner) {
            rt.barrier_object(object);
        }
        self.expandos.set(storage.value(rt));
    }

    fn has(&self, flag: u8) -> bool {
        self.flags.get() & flag != 0
    }

    /// Marks the buffer untransferable ([`BUFFER_UNTRANSFERABLE`]).
    fn mark_untransferable(&self) {
        self.flags.set(self.flags.get() | BUFFER_UNTRANSFERABLE);
    }
}

/// The `ArrayBuffer` payload of `value`, if it is one (a `SharedArrayBuffer` included).
pub fn array_buffer(value: &Value) -> Option<&JsArrayBuffer> {
    native::get::<JsArrayBuffer>(value)
}

/// The payload of `value` when it is an instance of exactly `ArrayBuffer` or
/// `SharedArrayBuffer` (no subclass, so no `__dict__`: its own properties are expandos).
pub fn builtin_array_buffer<'a>(rt: &Rt, value: &'a Value) -> Option<&'a JsArrayBuffer> {
    let buffer = array_buffer(value)?;
    let key = if buffer.is_shared() { &JS_SHARED_ARRAY_BUFFER_TYPE } else { &JS_ARRAY_BUFFER_TYPE };
    (type_rt(rt, key) == Some(rt.type_of(*value))).then_some(buffer)
}

/// Allocates an `ArrayBuffer` of class `class` over `cell`.
#[inline]
fn new_array_buffer(rt: &mut Rt, class: Gc<Type>, cell: Rc<BackingCell>, flags: u8, owner: Value) -> PyResult<Value> {
    // A host may wrap even an originally VM-owned cell. All its aliases (including
    // previously constructed views) must agree that its bytes are no longer private.
    if flags & BUFFER_FOREIGN != 0 && !cell.is_detached() {
        cell.state.set(BackingState::NonPrivate);
    }
    let buffer = JsArrayBuffer {
        cell: CellRc::new(cell),
        flags: Cell::new(flags),
        owner: Cell::new(owner),
        expandos: Cell::new(Value::UNDEFINED),
    };
    // SAFETY: the only traced edges are `owner` and `expandos`, both inline Values.
    unsafe { native::alloc_direct(rt, class, buffer) }
}

/// A fresh zeroed owned `ArrayBuffer` of `len` bytes (resizable up to `max` when given).
fn owned_array_buffer(rt: &mut Rt, len: usize, max: Option<usize>) -> PyResult<(Value, Rc<BackingCell>)> {
    owned_buffer(rt, false, len, max)
}

/// A fresh zeroed owned `ArrayBuffer`, or `SharedArrayBuffer` when `shared`, of `len` bytes
/// (resizable or growable up to `max` when given).
fn owned_buffer(rt: &mut Rt, shared: bool, len: usize, max: Option<usize>) -> PyResult<(Value, Rc<BackingCell>)> {
    try_owned_buffer(rt, shared, len, max)?
        .ok_or_else(|| super::range_error(rt, "Array buffer allocation failed"))
}

/// [`owned_buffer`], returning `Ok(None)` when the allocator refuses the bytes.
fn try_owned_buffer(
    rt: &mut Rt,
    shared: bool,
    len: usize,
    max: Option<usize>,
) -> PyResult<Option<(Value, Rc<BackingCell>)>> {
    let Some(cell) = new_cell(shared, len, max) else { return Ok(None) };
    publish_owned_buffer(rt, cell, shared, max.is_some()).map(Some)
}

/// Publishes a JS buffer over initialized, owned storage.
#[inline]
fn publish_owned_buffer(rt: &mut Rt, cell: Rc<BackingCell>, shared: bool, resizable: bool) -> PyResult<(Value, Rc<BackingCell>)> {
    let class = registered(rt, if shared { &JS_SHARED_ARRAY_BUFFER_TYPE } else { &JS_ARRAY_BUFFER_TYPE })?;
    let flags = (if resizable { BUFFER_RESIZABLE } else { 0 }) | if shared { BUFFER_SHARED } else { 0 };
    let value = new_array_buffer(rt, class, Rc::clone(&cell), flags, Value::UNDEFINED)?;
    Ok((value, cell))
}

/// The zeroed storage of a fresh buffer of `len` bytes (resizable or growable up to `max`):
/// owned, or a new [`SharedStore`] when `shared`.
#[inline]
fn new_cell(shared: bool, len: usize, max: Option<usize>) -> Option<Rc<BackingCell>> {
    if shared {
        return Some(BackingCell::shared(Arc::new(SharedStore::new(len, max)?)));
    }
    if max.is_none() && (1..=INLINE_BYTES).contains(&len) {
        return Some(BackingCell::inline(len as u8));
    }
    Some(BackingCell::owning(alloc_zeroed(max.unwrap_or(len))?, len))
}

/// The store of the `SharedArrayBuffer` `value`.
pub(crate) fn shared_store(value: &Value) -> Option<Arc<SharedStore>> {
    let buffer = array_buffer(value).filter(|buffer| buffer.is_shared())?;
    buffer.cell.get().shared_store().cloned()
}

/// A new builtin `SharedArrayBuffer` over `store` (another interpreter's, or the store of a
/// buffer `structuredClone` copies): the same bytes, growable as the store is.
///
/// # Errors
/// Raises when the JS runtime is not installed; propagates allocation failures.
pub(crate) fn shared_buffer_from_store(rt: &mut Rt, store: Arc<SharedStore>) -> PyResult<Value> {
    let class = registered(rt, &JS_SHARED_ARRAY_BUFFER_TYPE)?;
    let max = store.max();
    let flags = BUFFER_SHARED | if max.is_some() { BUFFER_RESIZABLE } else { 0 };
    new_array_buffer(rt, class, BackingCell::shared(store), flags, Value::UNDEFINED)
}

/// The storage of a transferred `ArrayBuffer`, detached from its interpreter: what crosses
/// to another one, where [`array_buffer_from_moved`] adopts it without a copy.
pub(crate) struct MovedBuffer {
    /// The allocation; its length is the capacity.
    storage: Box<[u8]>,
    /// The visible bytes.
    len: usize,
    resizable: bool,
}

/// Transfers the `ArrayBuffer` `value` out of this interpreter (`value.transfer()`'s checks
/// and detach), keeping its storage as plain Rust memory.
///
/// # Errors
/// As `ArrayBuffer.prototype.transfer`.
pub(crate) fn move_array_buffer(rt: &mut Rt, value: Value) -> PyResult<MovedBuffer> {
    let moved = transfer_array_buffer(rt, value)?;
    let buffer = array_buffer(&moved).expect("transfer makes an ArrayBuffer");
    let cell = buffer.cell.get();
    let len = cell.byte_len();
    let resizable = buffer.has(BUFFER_RESIZABLE);
    let raw = cell.take_owned();
    cell.detach();
    native::sync_external::<JsArrayBuffer>(rt, &moved);
    // SAFETY: a transferred buffer always owns its storage, a raw `Box<[u8]>` (or a global
    // allocation of the same layout) that `take_owned` handed over exactly once.
    let storage = unsafe { Box::from_raw(raw) };
    Ok(MovedBuffer { storage, len, resizable })
}

/// A new owned `ArrayBuffer` adopting a [`MovedBuffer`]'s storage.
///
/// # Errors
/// Raises when the JS runtime is not installed; propagates allocation failures.
pub(crate) fn array_buffer_from_moved(rt: &mut Rt, moved: MovedBuffer) -> PyResult<Value> {
    let cell = BackingCell::owning(Box::into_raw(moved.storage), moved.len);
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let flags = if moved.resizable { BUFFER_RESIZABLE } else { 0 };
    new_array_buffer(rt, class, cell, flags, Value::UNDEFINED)
}

/// An owned `ArrayBuffer` taking `bytes`' allocation (no copy beyond a possible shrink).
fn array_buffer_from_vec(rt: &mut Rt, bytes: Vec<u8>) -> PyResult<(Value, Rc<BackingCell>)> {
    let len = bytes.len();
    let cell = BackingCell::owning(Box::into_raw(bytes.into_boxed_slice()), len);
    let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
    let value = new_array_buffer(rt, class, Rc::clone(&cell), 0, Value::UNDEFINED)?;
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
    new_array_buffer(rt, class, cell, BUFFER_FOREIGN, owner)
}

/// A `SharedArrayBuffer` over a cell another owner manages (Node-API's
/// `node_api_create_external_sharedarraybuffer`), as [`array_buffer_from_cell`].
///
/// # Errors
/// Raises when the JS runtime is not installed; propagates allocation failures.
pub fn shared_array_buffer_from_cell(rt: &mut Rt, cell: Rc<BackingCell>, owner: Value) -> PyResult<Value> {
    let class = registered(rt, &JS_SHARED_ARRAY_BUFFER_TYPE)?;
    new_array_buffer(rt, class, cell, BUFFER_FOREIGN | BUFFER_SHARED, owner)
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
    new_array_buffer(rt, class, cell, flags, view)
}

// ---------------------------------------------------------------------------------------
// Views (typed arrays and DataView).
// ---------------------------------------------------------------------------------------

/// View flag: the view tracks the length of a resizable buffer.
pub const VIEW_LENGTH_TRACKING: u8 = 1;
/// View flag: the buffer is readonly; JS writes raise (compiled traces bail).
pub const VIEW_READONLY: u8 = 2;
/// View flag: a subclass instance whose base constructor has not run yet.
pub const VIEW_PENDING: u8 = 4;
/// View flag: `Object.setPrototypeOf` replaced the view's `[[Prototype]]`, so even
/// `length`, `byteLength` and `byteOffset` resolve through it (compiled traces bail).
pub const VIEW_PROTOTYPE: u8 = 8;

/// The fields shared by typed arrays and `DataView`, at the offsets compiled traces use:
/// `cell` 0, `byte_offset` 8, `length` 16, `byte_end` 24, `kind` 32, `flags` 33,
/// `buffer` 40. The base constructor sets geometry; promotion only changes the
/// backing pointer and the traced `buffer` edge.
#[repr(C)]
struct ViewCore {
    /// `Drop` releases this handle only for a view holding a strong Rust reference.
    cell: core::mem::ManuallyDrop<CellRc>,
    byte_offset: Cell<usize>,
    /// Element count (bytes for a `DataView`) of a fixed-length view; 0 when tracking.
    length: Cell<usize>,
    /// `byte_offset + length * width`; `byte_offset` when tracking.
    byte_end: Cell<usize>,
    kind: u8,
    flags: Cell<u8>,
    /// Other views use either their own inline bytes or the cell of their traced buffer.
    owns_cell: bool,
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
    #[inline]
    fn new(kind: u8, shift: u32, plan: ViewPlan) -> Self {
        let (length, byte_end, flags) = Self::geometry(shift, &plan);
        Self {
            cell: core::mem::ManuallyDrop::new(CellRc::new(plan.cell)),
            byte_offset: Cell::new(plan.byte_offset),
            length: Cell::new(length),
            byte_end: Cell::new(byte_end),
            kind,
            flags: Cell::new(flags),
            owns_cell: true,
            buffer: Cell::new(plan.buffer),
        }
    }

    /// A view over a published buffer that owns this cell.
    ///
    /// # Safety
    /// `plan.buffer` permanently holds a strong reference to `plan.cell`.
    #[inline]
    unsafe fn borrowed(kind: u8, shift: u32, plan: &ViewPlan) -> Self {
        let (length, byte_end, flags) = Self::geometry(shift, plan);
        Self {
            cell: core::mem::ManuallyDrop::new(CellRc(Cell::new(Rc::as_ptr(&plan.cell)))),
            byte_offset: Cell::new(plan.byte_offset),
            length: Cell::new(length),
            byte_end: Cell::new(byte_end),
            kind,
            flags: Cell::new(flags),
            owns_cell: false,
            buffer: Cell::new(plan.buffer),
        }
    }

    /// A fixed view whose bytes live in the enclosing GC allocation until promotion.
    #[inline]
    const fn inline(kind: u8, count: usize, bytes: usize) -> Self {
        Self {
            cell: core::mem::ManuallyDrop::new(CellRc(Cell::new(ptr::null()))),
            byte_offset: Cell::new(0),
            length: Cell::new(count),
            byte_end: Cell::new(bytes),
            kind,
            flags: Cell::new(0),
            owns_cell: false,
            buffer: Cell::new(Value::UNDEFINED),
        }
    }

    fn pending(kind: u8) -> Self {
        Self {
            cell: core::mem::ManuallyDrop::new(CellRc::new(BackingCell::empty())),
            byte_offset: Cell::new(0),
            length: Cell::new(0),
            byte_end: Cell::new(0),
            kind,
            flags: Cell::new(VIEW_PENDING),
            owns_cell: true,
            buffer: Cell::new(Value::UNDEFINED),
        }
    }

    /// `(length, byte_end, flags)` of a plan.
    #[inline]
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
        debug_assert!(self.owns_cell);
        self.cell.replace(plan.cell);
        self.flags.set(flags);
    }

    fn is_pending(&self) -> bool {
        self.flags.get() & VIEW_PENDING != 0
    }

    /// A private backing residing in the view's own non-moving allocation.
    #[inline]
    const fn is_inline(&self) -> bool {
        !self.owns_cell && self.buffer.get().is_undefined()
    }

    #[inline]
    const fn is_readonly(&self) -> bool {
        self.flags.get() & VIEW_READONLY != 0
    }

    #[inline]
    const fn is_tracking(&self) -> bool {
        self.flags.get() & VIEW_LENGTH_TRACKING != 0
    }

    /// The first byte and the element count (bytes for `shift` 0) while the view is in
    /// bounds; `None` when its buffer is detached or shrank below it. Read afresh after any
    /// guest call; the pointer is valid for `count << shift` bytes until then.
    #[inline(always)]
    fn bounds(&self, shift: u32) -> Option<(*mut u8, usize)> {
        let cell = self.cell.get();
        if cell.is_detached() {
            return None;
        }
        let tracking = self.is_tracking();
        if tracking {
            cell.sync_shared();
        }
        self.live_bounds(cell, shift, tracking)
    }

    /// Bounds from the view's bound cell, already known live and up to date.
    #[inline(always)]
    fn live_bounds(&self, cell: &BackingCell, shift: u32, tracking: bool) -> Option<(*mut u8, usize)> {
        let offset = self.byte_offset.get();
        let count = if tracking {
            cell.byte_len.get().checked_sub(offset)? >> shift
        } else {
            if self.byte_end.get() > cell.byte_len.get() {
                return None;
            }
            self.length.get()
        };
        Some((cell.data.get().wrapping_add(offset), count))
    }
}

impl Drop for ViewCore {
    fn drop(&mut self) {
        if self.owns_cell {
            // SAFETY: only the owning representation holds a strong reference.
            unsafe { core::mem::ManuallyDrop::drop(&mut self.cell) };
        }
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
// Compiled traces on 64-bit targets use these offsets directly.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(offset_of!(ViewCore, byte_offset) == 8);
    assert!(offset_of!(ViewCore, length) == 16);
    assert!(offset_of!(ViewCore, byte_end) == 24);
    assert!(offset_of!(ViewCore, kind) == 32);
    assert!(offset_of!(ViewCore, flags) == 33);
    assert!(offset_of!(ViewCore, buffer) == 40);
};

/// The same view prefix, with a fixed backing in its immovable GC allocation.
// Keep the prefix first: code addressing either payload uses the same offsets.
#[repr(C)]
struct JsInlineTypedArray {
    view: JsTypedArray,
    backing: BackingCell,
}

// SAFETY: `view` traces the two inline Values. Inline storage owns no Rust allocation;
// after promotion the view only borrows a cell through its traced buffer.
unsafe impl NativeObject for JsInlineTypedArray {
    fn trace(&self, tracer: &mut Tracer) {
        self.view.trace(tracer);
    }
}

/// The fixed-width recipe of a small typed array after its `GcHeader`.
pub struct InlineTypedArrayLayout {
    /// Each initialized payload word, including the two self-relative pointer offsets.
    pub words: [u64; INLINE_TYPED_ARRAY_WORDS],
    /// The word index of the pointer to the in-object backing cell.
    pub cell: usize,
    /// The word index of the backing cell's pointer to its in-object bytes.
    pub data: usize,
}

const INLINE_TYPED_ARRAY_SIZE: usize = size_of::<native::Native>() + size_of::<JsInlineTypedArray>();
const INLINE_TYPED_BACKING_OFFSET: usize = size_of::<native::Native>() + offset_of!(JsInlineTypedArray, backing);

/// Object-relative length word in the backing cell of an inline typed array.
pub const INLINE_TYPED_BYTE_LENGTH: usize = INLINE_TYPED_BACKING_OFFSET + offset_of!(BackingCell, byte_len);

/// Object-relative storage tag and capacity word of an inline typed array.
pub const INLINE_TYPED_STORAGE: usize = INLINE_TYPED_BACKING_OFFSET + offset_of!(BackingCell, storage);

/// Number of payload words in a GC-inline typed array, including its native operations.
pub const INLINE_TYPED_ARRAY_WORDS: usize = (INLINE_TYPED_ARRAY_SIZE - abi::GcHeader::SIZE) / 8;

const _: () = {
    assert!(align_of::<JsInlineTypedArray>() <= align_of::<native::Native>());
    assert!(INLINE_TYPED_ARRAY_SIZE.is_multiple_of(8));
    // With repr(u8), the inline variant is a C-layout struct of (tag, length, words).
    assert!(size_of::<Storage>() == 8 + INLINE_BYTES);
};

/// The largest element count that fits in a GC-inline view of `kind`.
pub const fn inline_typed_array_max(kind: ElemKind) -> usize {
    INLINE_BYTES >> kind.shift()
}

/// Encodes a kind and a constant element count for a small zeroed view.
pub const fn inline_typed_array_spec(kind: ElemKind, count: usize) -> Option<u16> {
    if count <= inline_typed_array_max(kind) {
        Some(((kind as u16) << 8) | count as u16)
    } else {
        None
    }
}

fn inline_typed_array_parts(spec: u16) -> Option<(ElemKind, usize)> {
    let kind = ElemKind::from_tag((spec >> 8) as u8)?;
    let count = usize::from(spec as u8);
    inline_typed_array_spec(kind, count).map(|_| (kind, count))
}

/// The payload of a zero-filled GC-inline view, ready for generated code to initialize.
pub fn inline_typed_array_layout(spec: u16) -> Option<InlineTypedArrayLayout> {
    let (kind, count) = inline_typed_array_parts(spec)?;
    let bytes = count << kind.shift();
    const NATIVE: usize = size_of::<native::Native>();
    const VIEW: usize = NATIVE + offset_of!(JsInlineTypedArray, view) + offset_of!(JsTypedArray, core);
    const BACKING: usize = INLINE_TYPED_BACKING_OFFSET;
    const STORAGE: usize = INLINE_TYPED_STORAGE;
    const fn word(offset: usize) -> usize {
        assert!(offset >= abi::GcHeader::SIZE && offset.is_multiple_of(8));
        (offset - abi::GcHeader::SIZE) / 8
    }
    let mut words = [0; INLINE_TYPED_ARRAY_WORDS];
    let cell = word(VIEW + offset_of!(ViewCore, cell));
    let data = word(BACKING + offset_of!(BackingCell, data));
    words[word(native::Native::OPERATIONS_OFFSET)] = native::operations_word::<JsInlineTypedArray>() as u64;
    words[cell] = BACKING as u64;
    words[word(VIEW + offset_of!(ViewCore, length))] = count as u64;
    words[word(VIEW + offset_of!(ViewCore, byte_end))] = bytes as u64;
    words[word(VIEW + offset_of!(ViewCore, kind))] = kind as u64;
    words[word(VIEW + offset_of!(ViewCore, buffer))] = Value::UNDEFINED.to_bits();
    words[word(NATIVE + offset_of!(JsTypedArray, expandos))] = Value::UNDEFINED.to_bits();
    words[data] = (STORAGE + 8) as u64;
    words[word(INLINE_TYPED_BYTE_LENGTH)] = bytes as u64;
    debug_assert_eq!(BackingCell::PRIVATE_STATE, 0);
    words[word(STORAGE)] = u64::from_ne_bytes([INLINE_TYPED_STORAGE_TAG, bytes as u8, 0, 0, 0, 0, 0, 0]);
    Some(InlineTypedArrayLayout { words, cell, data })
}

/// Allocates a typed array of `class` for a resolved plan.
#[inline]
fn alloc_typed_array(rt: &mut Rt, class: Gc<Type>, kind: ElemKind, plan: ViewPlan) -> PyResult<Value> {
    if array_buffer(&plan.buffer).is_some_and(|buffer| !buffer.has(BUFFER_REBINDABLE)) {
        // SAFETY: this initialized buffer permanently owns the backing cell.
        let core = unsafe { ViewCore::borrowed(kind as u8, kind.shift(), &plan) };
        // SAFETY: the view traces its buffer and never acquires any Rust resource.
        return unsafe { native::alloc_unreleased_direct(rt, class, JsTypedArray::with_core(core)) };
    }
    let array = JsTypedArray::with_core(ViewCore::new(kind as u8, kind.shift(), plan));
    // SAFETY: `core.buffer` and `expandos` are inline Values.
    unsafe { native::alloc_direct(rt, class, array) }
}

/// Allocates a `Uint8Array` (or `FastBuffer`) of `length` bytes, which `fill` writes:
/// inline in the GC object when `length <= INLINE_BYTES`, else in its own unzeroed heap
/// allocation with a lazily published `.buffer`. `None` when the allocator refuses.
#[inline]
pub(super) fn alloc_u8_filled(
    rt: &mut Rt,
    class: Gc<Type>,
    length: usize,
    fill: impl FnOnce(&mut [u8]),
) -> PyResult<Option<Value>> {
    if length <= INLINE_BYTES {
        let mut words = [0u64; 4];
        // SAFETY: `words` is `INLINE_BYTES` initialized bytes and `length <= INLINE_BYTES`.
        fill(unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), length) });
        return JsInlineTypedArray::alloc(rt, class, ElemKind::U8, length, words).map(Some);
    }
    let Ok(layout) = Layout::array::<u8>(length) else { return Ok(None) };
    // SAFETY: `length > INLINE_BYTES > 0`.
    let bytes = unsafe { std::alloc::alloc(layout) };
    if bytes.is_null() {
        return Ok(None);
    }
    let cell = BackingCell::owning(ptr::slice_from_raw_parts_mut(bytes, length), length);
    // SAFETY: `cell` owns the `length`-byte allocation and frees it if anything unwinds.
    fill(unsafe { core::slice::from_raw_parts_mut(bytes, length) });
    let plan = ViewPlan { buffer: Value::UNDEFINED, cell, byte_offset: 0, length: Some(length), readonly: false };
    alloc_typed_array(rt, class, ElemKind::U8, plan).map(Some)
}

/// Allocates a `Uint8Array` (or `FastBuffer`) holding `bytes`: inline when at most
/// `INLINE_BYTES`, else taking over the `Vec`'s allocation with a lazily published `.buffer`.
#[inline]
pub(super) fn alloc_u8_vec(rt: &mut Rt, class: Gc<Type>, bytes: Vec<u8>) -> PyResult<Value> {
    let length = bytes.len();
    if length <= INLINE_BYTES {
        let mut words = [0u64; 4];
        // SAFETY: `length <= INLINE_BYTES == size_of::<[u64; 4]>()`.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr().cast::<u8>(), length) };
        return JsInlineTypedArray::alloc(rt, class, ElemKind::U8, length, words);
    }
    let cell = BackingCell::owning(Box::into_raw(bytes.into_boxed_slice()), length);
    let plan = ViewPlan { buffer: Value::UNDEFINED, cell, byte_offset: 0, length: Some(length), readonly: false };
    alloc_typed_array(rt, class, ElemKind::U8, plan)
}

/// Allocates a zeroed GC-inline view for a refill or exit.
///
/// # Safety
/// `class` is the recorded native typed-array class for the encoded kind in `spec`.
///
/// # Errors
/// A malformed recipe or allocation failure.
#[inline]
pub unsafe fn alloc_inline_typed_array(rt: &mut Rt, class: Gc<Type>, spec: u16) -> PyResult<Value> {
    let Some((kind, count)) = inline_typed_array_parts(spec) else {
        return Err(rt.raise(objects::Exc::SystemError, "invalid inline typed-array allocation"));
    };
    JsInlineTypedArray::alloc(rt, class, kind, count, [0; 4])
}

impl JsInlineTypedArray {
    #[inline]
    fn alloc(rt: &mut Rt, class: Gc<Type>, kind: ElemKind, count: usize, words: [u64; 4]) -> PyResult<Value> {
        let bytes = count << kind.shift();
        let payload = Self {
            view: JsTypedArray::with_core(ViewCore::inline(kind as u8, count, bytes)),
            backing: BackingCell::inline_bytes(bytes as u8, words),
        };
        // SAFETY: both GC edges are inline, and inline bytes need no release. Promotion
        // changes the borrowed pointer and its GC edge, but never adds a Rust resource.
        let value = unsafe { native::alloc_uninit_unreleased_direct(rt, class, payload) }?;
        // SAFETY: allocation succeeded, the payload is initialized and its address cannot
        // move. No safepoint separates publication from pinning the interior pointers.
        let array = unsafe { native::get_unchecked::<Self>(&value) };
        let backing = &array.backing;
        backing.data.set(backing.data());
        array.view.core.cell.0.set(ptr::from_ref(backing));
        Ok(value)
    }
}

// SAFETY: both GC edges (`buffer`, `expandos`) are traced and stored under a barrier once
// published; dropping releases only the Rust cell reference.
unsafe impl NativeObject for JsTypedArray {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.core.buffer.get());
        tracer.value(self.expandos.get());
    }

    fn external_bytes(&self) -> usize {
        if self.core.buffer.get().is_undefined() && !self.core.is_pending() {
            self.core.cell.get().capacity()
        } else {
            0
        }
    }
}

impl JsTypedArray {
    /// Object-relative kind discriminant, guarded after checking the native payload brand.
    pub const KIND_OFFSET: usize = size_of::<native::Native>() + offset_of!(ViewCore, kind);

    /// Object-relative offset of the canonical buffer (undefined before publication).
    pub const BUFFER_OFFSET: usize = size_of::<native::Native>() + offset_of!(ViewCore, buffer);

    /// Payload-relative offset of the expando `Value`, for a compiled method lookup.
    pub const EXPANDOS_OFFSET: usize = offset_of!(Self, expandos);

    #[inline]
    const fn with_core(core: ViewCore) -> Self {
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

    /// [`Self::number_at`] when this is a view of `kind` (a Number kind), else `None`: a site
    /// that trained on `kind` decodes without dispatching on the view's own kind.
    #[inline(always)]
    pub(crate) fn number_of_kind(&self, kind: ElemKind, index: usize) -> Option<Value> {
        if self.core.kind != kind as u8 {
            return None;
        }
        let shift = kind.shift();
        Some(match self.core.bounds(shift) {
            Some((data, count)) if index < count => {
                // SAFETY: `index < count` keeps the element inside the live span.
                let bits = unsafe { element::load(data.add(index << shift), 1 << shift) };
                element::decode_number(kind, bits)
            }
            _ => Value::UNDEFINED,
        })
    }

    /// [`Self::store_primitive`] at a valid index when this is a writable view of `kind` (a
    /// Number kind) and `value` an int or a float; `false`, with nothing stored, otherwise.
    #[inline(always)]
    pub(crate) fn store_of_kind(&self, kind: ElemKind, index: usize, value: Value) -> bool {
        if self.core.kind != kind as u8 || self.core.is_readonly() {
            return false;
        }
        let bits = if value.is_int() {
            element::from_int(kind, value.as_int())
        } else if value.is_float() {
            element::from_number(kind, value.as_f64())
        } else {
            return false;
        };
        let shift = kind.shift();
        if let Some((data, count)) = self.core.bounds(shift)
            && index < count
        {
            // SAFETY: the view is writable and `index < count` keeps the element in its span.
            unsafe { element::store(data.add(index << shift), 1 << shift, bits) };
        }
        true
    }

    /// Callback-free store into a Number view. A refused value, even at an invalid index,
    /// must take the original coercing path. Readonly views decline before any conversion.
    #[inline]
    pub(super) fn store_primitive(&self, index: Option<usize>, value: Value) -> bool {
        if self.core.is_readonly() {
            return false;
        }
        let kind = self.kind();
        debug_assert!(!kind.is_bigint());
        let bits = if value.is_int() {
            element::from_int(kind, value.as_int())
        } else if let Some(number) = super::typed_array::number_no_callback(value) {
            element::from_number(kind, number)
        } else {
            return false;
        };
        if let Some(index) = index {
            self.write_bits(index, bits);
        }
        true
    }

    /// `ta[key] = value` for a numeric key: converts (guest code may run), then stores at a
    /// valid index (`None` for a canonical numeric key that is no valid index, which only
    /// converts).
    ///
    /// # Errors
    /// Conversion errors; `TypeError`, before any conversion, for an immutable buffer.
    pub fn set_key(&self, rt: &mut Rt, index: Option<usize>, value: Value) -> PyResult<()> {
        if self.core.is_readonly() {
            return Err(super::type_error(rt, "Cannot assign to an element of an immutable ArrayBuffer"));
        }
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

    /// `IsTypedArrayFixedLength`: neither length-tracking nor over a resizable (non-shared)
    /// buffer. Only such arrays (or immutable ones) can be made non-extensible.
    pub fn is_fixed_length(&self) -> bool {
        if self.core.is_tracking() {
            return false;
        }
        let buffer = self.core.buffer.get();
        array_buffer(&buffer).is_none_or(|buffer| buffer.is_shared() || !buffer.has(BUFFER_RESIZABLE))
    }

    /// The view flags ([`VIEW_LENGTH_TRACKING`], [`VIEW_READONLY`], [`VIEW_PENDING`],
    /// [`VIEW_PROTOTYPE`]).
    pub fn flags(&self) -> u8 {
        self.core.flags.get()
    }

    /// Records that the view's `[[Prototype]]` was replaced ([`VIEW_PROTOTYPE`]).
    pub(crate) fn mark_prototype_replaced(&self) {
        self.core.flags.set(self.core.flags.get() | VIEW_PROTOTYPE);
    }

    /// Whether both views currently name the same backing cell.
    pub fn shares_backing(&self, other: &Self) -> bool {
        self.core.cell.0.get() == other.core.cell.0.get()
    }

    /// The already published `ArrayBuffer` (`undefined` for pending or private storage).
    pub const fn published_buffer(&self) -> Value {
        self.core.buffer.get()
    }

    /// The canonical `ArrayBuffer`, published on first exposure.
    /// Pending subclass views still return `undefined`.
    ///
    /// # Errors
    /// Allocation failures.
    #[inline]
    pub fn buffer(&self, rt: &mut Rt, owner: Value) -> PyResult<Value> {
        let buffer = self.published_buffer();
        if !buffer.is_undefined() || self.core.is_pending() {
            return Ok(buffer);
        }
        let class = registered(rt, &JS_ARRAY_BUFFER_TYPE)?;
        let inline = self.core.is_inline();
        let cell = if inline {
            let backing = self.core.cell.get();
            // SAFETY: an unpublished inline view has live fixed bytes, with no aliases
            // outside this object. Copy before any allocating call can expose a pointer.
            unsafe { copy_cell(backing.data.get(), backing.byte_len()) }
                .ok_or_else(|| super::range_error(rt, "Array buffer allocation failed"))?
        } else {
            self.core.cell.rc()
        };
        let backing = Rc::as_ptr(&cell);
        let buffer = new_array_buffer(rt, class, cell, 0, Value::UNDEFINED)?;
        if let Some(object) = object_of(owner) {
            rt.barrier_object(object);
        }
        self.core.buffer.set(buffer);
        if inline {
            self.core.cell.0.set(backing);
        } else {
            // From publication on, the buffer accounts for the bytes (including detach).
            native::sync_external::<JsTypedArray>(rt, &owner);
        }
        Ok(buffer)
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
    pub(super) fn span(&self) -> Option<(*mut u8, usize)> {
        self.core.bounds(self.kind().shift())
    }

    /// The first byte's address and the byte length while in bounds. Borrow only until the
    /// next guest call; callers retaining the address must first promote with `pin_view`.
    pub fn byte_span(&self) -> Option<(*mut u8, usize)> {
        let shift = self.kind().shift();
        self.core.bounds(shift).map(|(data, count)| (data, count << shift))
    }

    /// Writable fixed Int32 elements private to this interpreter. The returned address
    /// is relative to this view and expires at the next guest call or safepoint.
    pub fn private_i32_span(&self) -> Option<(*mut u8, usize)> {
        if self.kind() != ElemKind::I32 || self.is_readonly() || !self.is_fixed_length() {
            return None;
        }
        self.private_comparison_span().map(|(data, bytes)| (data, bytes >> 2))
    }

    /// Private, unexported bytes of the current live view, valid only until guest code
    /// runs. Read the cell bound to this view, not its buffer object's (possibly rebound)
    /// cell. Pending views and pre-initialization buffer cells are never private.
    #[inline]
    pub fn private_comparison_span(&self) -> Option<(*mut u8, usize)> {
        let cell = self.core.cell.get();
        if !cell.can_compare() {
            return None;
        }
        let shift = self.kind().shift();
        self.core.live_bounds(cell, shift, self.core.is_tracking()).map(|(data, count)| (data, count << shift))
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
    /// Conversion errors; `TypeError`, before any conversion, for an immutable buffer.
    #[inline]
    pub fn set(&self, rt: &mut Rt, index: usize, value: Value) -> PyResult<()> {
        if self.core.is_readonly() {
            return Err(super::type_error(rt, "Cannot assign to an element of an immutable ArrayBuffer"));
        }
        let kind = self.kind();
        let bits = element::encode(rt, kind, value)?;
        self.store(rt, index, bits)
    }

    /// Stores converted bits at `index` when in bounds.
    fn store(&self, rt: &mut Rt, index: usize, bits: u64) -> PyResult<()> {
        if self.core.is_readonly() {
            return Err(super::type_error(rt, "Cannot modify a read-only typed array"));
        }
        self.write_bits(index, bits);
        Ok(())
    }

    #[inline]
    fn write_bits(&self, index: usize, bits: u64) {
        let kind = self.kind();
        if let Some((data, count)) = self.core.bounds(kind.shift())
            && index < count
        {
            // SAFETY: callers checked writability; no guest call separates span and store.
            unsafe { element::store(data.add(index << kind.shift()), kind.width(), bits) };
        }
    }
}

enum TypedArrayPayload {
    Ordinary,
    Inline,
}

impl TypedArrayPayload {
    #[inline]
    fn of(id: core::any::TypeId) -> Option<Self> {
        use core::any::TypeId;
        if id == TypeId::of::<JsTypedArray>() {
            Some(Self::Ordinary)
        } else if id == TypeId::of::<JsInlineTypedArray>() {
            Some(Self::Inline)
        } else {
            None
        }
    }
}

/// Whether a native payload has the JS typed-array brand, regardless of backing layout.
#[inline]
pub(super) fn is_typed_array_payload(id: core::any::TypeId) -> bool {
    TypedArrayPayload::of(id).is_some()
}

/// The typed array payload of `value`, if it is one (any kind, any subclass). Element
/// access on such a value takes precedence over every property and prototype lookup.
#[inline(always)]
pub fn typed_array(value: &Value) -> Option<&JsTypedArray> {
    let native = Gc::<native::Native>::downcast(*value)?;
    let layout = TypedArrayPayload::of(native.payload_type()?)?;
    // SAFETY: the published type id identifies the initialized payload of this live Native.
    Some(unsafe {
        match layout {
            TypedArrayPayload::Ordinary => native::get_unchecked::<JsTypedArray>(value),
            TypedArrayPayload::Inline => &native::get_unchecked::<JsInlineTypedArray>(value).view,
        }
    })
}

/// Promotes private inline bytes before a raw pointer can outlive a synchronous borrow.
///
/// # Errors
/// Allocation failures on first promotion.
pub(crate) fn pin_view(rt: &mut Rt, value: Value) -> PyResult<()> {
    if let Some(array) = typed_array(&value)
        && array.core.is_inline()
    {
        array.buffer(rt, value)?;
    }
    Ok(())
}

/// Keeps an input buffer attached across guest callbacks. Its bytes are not borrowed
/// across callbacks; a resizable input is snapshotted before they can shrink it.
pub(super) fn with_pinned_byte_source(
    rt: &mut Rt,
    source: Value,
    run: impl FnOnce(&mut Rt, Value) -> PyResult<Value>,
) -> PyResult<Value> {
    pin_view(rt, source)?;
    let (cell, resizable) = if let Some(view) = typed_array(&source) {
        let buffer = view.published_buffer();
        (view.core.cell.rc(), array_buffer(&buffer).is_some_and(|b| b.has(BUFFER_RESIZABLE)))
    } else {
        let owner = data_view(&source).map_or(source, |view| view.core.buffer.get());
        let Some(buffer) = array_buffer(&owner) else { return run(rt, source) };
        (buffer.cell(), buffer.has(BUFFER_RESIZABLE))
    };
    struct Pin {
        cell: Rc<BackingCell>,
        was_pinned: bool,
    }
    impl Drop for Pin {
        fn drop(&mut self) {
            self.cell.transfer_pinned.set(self.was_pinned);
        }
    }
    let was_pinned = cell.transfer_pinned.replace(true);
    let _pin = Pin { cell, was_pinned };
    if resizable {
        let bytes = owned_byte_source(rt, source)?;
        return abi::rooted(rt, 1, |rt, roots| {
            let snapshot = uint8_from_vec(rt, bytes)?;
            roots.set(0, snapshot);
            run(rt, snapshot)
        });
    }
    run(rt, source)
}

/// The payload of a `DataView`.
#[repr(C)]
pub struct JsDataView {
    core: ViewCore,
    /// The named and symbol-keyed own properties of an exact builtin instance (a dict,
    /// made on first store), as for typed arrays.
    expandos: Cell<Value>,
}

// SAFETY: as for `JsTypedArray`.
unsafe impl NativeObject for JsDataView {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.core.buffer.get());
        tracer.value(self.expandos.get());
    }
}

const _: () = assert!(align_of::<JsDataView>() <= 8 && offset_of!(JsDataView, core) == 0);

impl JsDataView {
    /// The offset of the expando slot from the payload start, used by compiled method loads.
    pub const EXPANDOS_OFFSET: usize = offset_of!(Self, expandos);

    /// The view's flags, including length tracking and read-only storage.
    pub const fn flags(&self) -> u8 {
        self.core.flags.get()
    }

    /// The current in-bounds byte length, or `None` when detached or out of bounds.
    pub fn byte_length(&self) -> Option<usize> {
        self.core.bounds(0).map(|(_, length)| length)
    }

    fn with_core(core: ViewCore) -> Self {
        Self { core, expandos: Cell::new(Value::UNDEFINED) }
    }

    /// The expando dict of an exact builtin `DataView`, if any property was stored.
    pub(crate) fn expandos(&self) -> Option<Gc<Dict>> {
        Gc::<Dict>::exact(self.expandos.get())
    }

    /// Publishes the expando dict of the published `DataView` `owner` (this payload).
    pub(crate) fn set_expandos(&self, rt: &Rt, owner: Value, storage: Gc<Dict>) {
        if let Some(object) = object_of(owner) {
            rt.barrier_object(object);
        }
        self.expandos.set(storage.value(rt));
    }
}

/// The `DataView` payload of `value`, if it is one.
pub fn data_view(value: &Value) -> Option<&JsDataView> {
    native::get::<JsDataView>(value)
}

/// The payload of `value` when it is an exact builtin `DataView` (not a subclass instance).
pub fn builtin_data_view<'a>(rt: &Rt, value: &'a Value) -> Option<&'a JsDataView> {
    let view = data_view(value)?;
    (type_rt(rt, &JS_DATA_VIEW_TYPE) == Some(rt.type_of(*value))).then_some(view)
}

/// The bytes a typed array or `DataView` views, for native code (`bun:ffi`): the first byte
/// and the byte length; length 0 (at the buffer's current data address) while the view is
/// detached or out of bounds. `None` for other values.
pub(crate) fn view_bytes(value: &Value) -> Option<(*mut u8, usize)> {
    let (core, shift) = if let Some(array) = typed_array(value) {
        (&array.core, array.kind().shift())
    } else {
        (&data_view(value)?.core, 0)
    };
    Some(core.bounds(shift).map_or_else(|| (core.cell.get().data(), 0), |(data, count)| (data, count << shift)))
}

/// The geometry of a typed array or `DataView`, for structured cloning.
pub(crate) struct ViewParts {
    /// The viewed `ArrayBuffer`.
    pub buffer: Value,
    /// The element kind; `None` for a `DataView`.
    pub kind: Option<ElemKind>,
    pub byte_offset: usize,
    /// Elements (bytes for a `DataView`); `None` for a length-tracking view.
    pub length: Option<usize>,
}

/// Whether `value` is a view over a `SharedArrayBuffer`.
pub(crate) fn is_shared_view(value: &Value) -> bool {
    let buffer = if let Some(array) = typed_array(value) {
        array.published_buffer()
    } else if let Some(view) = data_view(value) {
        view.core.buffer.get()
    } else {
        return false;
    };
    array_buffer(&buffer).is_some_and(JsArrayBuffer::is_shared)
}

/// The parts of a view, with the canonical buffer published. `None` when `value` is no
/// typed array or `DataView`, `Some(None)` when out of bounds or not yet constructed.
#[expect(clippy::option_option, reason = "a non-view is distinct from an out-of-bounds view")]
pub(crate) fn view_parts(rt: &mut Rt, value: Value) -> PyResult<Option<Option<ViewParts>>> {
    let array = typed_array(&value);
    let (core, kind) = if let Some(array) = array {
        (&array.core, Some(array.kind()))
    } else if let Some(view) = data_view(&value) {
        (&view.core, None)
    } else {
        return Ok(None);
    };
    if core.is_pending() || core.bounds(kind.map_or(0, ElemKind::shift)).is_none() {
        return Ok(Some(None));
    }
    let buffer = match array {
        Some(array) => array.buffer(rt, value)?,
        None => core.buffer.get(),
    };
    Ok(Some(Some(ViewParts {
        buffer,
        kind,
        byte_offset: core.byte_offset.get(),
        length: (!core.is_tracking()).then(|| core.length.get()),
    })))
}

/// A fresh owned copy of the `ArrayBuffer` (or `SharedArrayBuffer`) `value` with the same
/// byte length, `maxByteLength`/resizability and immutability; `None` when it is detached.
///
/// # Errors
/// `TypeError` for other values; allocation failures.
pub(crate) fn clone_array_buffer(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    let Some(source) = array_buffer(&value) else {
        return Err(super::type_error(rt, "not an ArrayBuffer"));
    };
    let Some((_, length)) = source.cell.get().live_span() else {
        return Ok(None);
    };
    let max = source.has(BUFFER_RESIZABLE).then(|| source.cell.get().capacity());
    let readonly = source.is_readonly();
    let (copy, cell) = owned_buffer(rt, source.is_shared(), length, max)?;
    let source = array_buffer(&value).expect("checked ArrayBuffer");
    if let (Some((src, available)), Some((dst, _))) = (source.cell.get().live_span(), cell.live_span()) {
        // SAFETY: both spans are live; the fresh allocation holds `length` bytes and is
        // distinct from the source; nothing ran guest code since the lookup.
        unsafe { ptr::copy_nonoverlapping(src, dst, length.min(available)) };
    }
    if readonly {
        let buffer = array_buffer(&copy).expect("fresh buffer");
        buffer.flags.set(buffer.flags.get() | BUFFER_READONLY);
    }
    Ok(Some(copy))
}

/// Lends the visible bytes of the `ArrayBuffer` or `SharedArrayBuffer` `value` to `body`,
/// with its `maxByteLength` when it is resizable (growable); `None` when `value` is no buffer
/// or is detached. `internal:serialize` copies buffers and checks views through here.
pub(crate) fn with_buffer_bytes<R>(value: &Value, body: impl FnOnce(&[u8], Option<usize>) -> R) -> Option<R> {
    let buffer = array_buffer(value)?;
    let cell = buffer.cell.get();
    cell.sync_shared();
    let (data, length) = cell.live_span()?;
    let max = buffer.has(BUFFER_RESIZABLE).then(|| cell.capacity());
    // SAFETY: the span is live, and `body` gets no runtime to run guest code with, so nothing
    // detaches, shrinks or frees the storage meanwhile.
    Some(body(unsafe { core::slice::from_raw_parts(data, length) }, max))
}

/// A fresh owned `ArrayBuffer` holding a copy of `bytes`, resizable up to `max` (at least
/// `bytes.len()`) when given.
///
/// # Errors
/// `RangeError` when the storage cannot be allocated.
pub(crate) fn array_buffer_from_bytes(rt: &mut Rt, bytes: &[u8], max: Option<usize>) -> PyResult<Value> {
    let (value, cell) = owned_array_buffer(rt, bytes.len(), max)?;
    if let Some((data, _)) = cell.live_span() {
        // SAFETY: the fresh storage holds at least `bytes.len()` bytes and is not `bytes`.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    }
    Ok(value)
}

/// Why `value.transfer()` (no argument) would fail, without running guest code; `None` when
/// it succeeds.
pub(crate) fn transfer_refusal(_rt: &Rt, value: &Value) -> Option<&'static str> {
    let Some(buffer) = array_buffer(value) else {
        return Some("not an ArrayBuffer");
    };
    let cell = buffer.cell.get();
    if buffer.is_shared() {
        Some("a SharedArrayBuffer cannot be transferred")
    } else if buffer.has(BUFFER_PENDING) {
        Some("the ArrayBuffer is not constructed")
    } else if buffer.is_readonly() {
        Some("an immutable ArrayBuffer cannot be transferred")
    } else if cell.is_detached() {
        Some("the ArrayBuffer is detached")
    } else if buffer.has(BUFFER_FOREIGN) {
        Some("the ArrayBuffer's memory is owned by its host")
    } else if buffer.has(BUFFER_UNTRANSFERABLE) {
        Some("the ArrayBuffer is marked untransferable")
    } else if cell.exports.active() > 0 {
        Some("the ArrayBuffer is exported to Python")
    } else {
        None
    }
}

/// `value.transfer()`: a new buffer taking the storage (no copy for owned storage), and
/// `value` detached.
///
/// # Errors
/// As `ArrayBuffer.prototype.transfer`.
pub(crate) fn transfer_array_buffer(rt: &mut Rt, value: Value) -> PyResult<Value> {
    array_buffer::transfer_whole(rt, value)
}

/// Keeps a synchronous byte borrow alive without promoting inline bytes.
pub(super) struct BytePin(BytePinBacking);

enum BytePinBacking {
    Rust(Rc<BackingCell>),
    Inline { owner: Value, cell: *const BackingCell },
}

impl core::ops::Deref for BytePin {
    type Target = BackingCell;

    fn deref(&self) -> &BackingCell {
        match &self.0 {
            BytePinBacking::Rust(cell) => cell,
            BytePinBacking::Inline { cell, .. } => {
                // SAFETY: the cell lives inside the rooted, non-moving owner and is
                // only used while the borrow runs no guest code.
                unsafe { &**cell }
            }
        }
    }
}

impl Drop for BytePin {
    fn drop(&mut self) {
        if let BytePinBacking::Inline { owner, .. } = &self.0 {
            // Keep the owner visible to conservative native roots until the borrow ends.
            core::hint::black_box(*owner);
        }
    }
}

type JsByteSpan = (BytePin, *mut u8, usize, bool);

/// The live bytes of any JS buffer object (an `ArrayBuffer`, typed array or `DataView`):
/// the cell (keeping the storage alive), the first byte, the length and whether JS may
/// write. `None` for other values; `Some(None)` when the object is detached/out of bounds.
#[inline]
#[expect(clippy::option_option, reason = "a non-buffer is distinct from a detached or out-of-bounds buffer")]
pub(super) fn js_bytes(value: &Value) -> Option<Option<JsByteSpan>> {
    if let Some(array) = typed_array(value) {
        let shift = array.kind().shift();
        return Some(array.span().map(|(data, count)| {
            let pin = if array.core.is_inline() {
                BytePinBacking::Inline { owner: *value, cell: array.core.cell.0.get() }
            } else {
                BytePinBacking::Rust(array.core.cell.rc())
            };
            (BytePin(pin), data, count << shift, !array.core.is_readonly())
        }));
    }
    if let Some(view) = data_view(value) {
        return Some(view.core.bounds(0).map(|(data, len)| {
            (BytePin(BytePinBacking::Rust(view.core.cell.rc())), data, len, !view.core.is_readonly())
        }));
    }
    if let Some(buffer) = array_buffer(value) {
        let cell = buffer.cell.rc();
        let writable = !buffer.is_readonly();
        return Some(cell.live_span().map(|(data, len)| (BytePin(BytePinBacking::Rust(cell)), data, len, writable)));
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
    if let Some(kind) = exact_kind_of_class(rt, class) {
        return Some((kind, true));
    }
    ElemKind::ALL.into_iter().find_map(|kind| {
        let ty = type_rt(rt, &JS_TYPED_ARRAY_KINDS[kind as usize])?;
        objects::mro::is_subtype(class, ty).then_some((kind, false))
    })
}

/// The kind `class` constructs when it is exactly a builtin typed array constructor. Every
/// such constructor derives directly from `%TypedArray%`, so one base load rejects all other
/// classes (every `new C(…)` probes here first) before the per-kind compares.
pub fn exact_kind_of_class(rt: &Rt, class: Gc<Type>) -> Option<ElemKind> {
    if class.base.get() != type_rt(rt, &JS_TYPED_ARRAY_TYPE) {
        return None;
    }
    ElemKind::ALL
        .into_iter()
        .find(|&kind| type_rt(rt, &JS_TYPED_ARRAY_KINDS[kind as usize]) == Some(class))
}

/// Element kind for constructors implemented by the native typed-array allocation path.
/// Ordinary subclasses must run their own constructor body, even with a builtin parent.
pub fn native_constructor_kind(rt: &Rt, class: Gc<Type>) -> Option<ElemKind> {
    exact_kind_of_class(rt, class).or_else(|| {
        (type_rt(rt, &NODE_BUFFER) == Some(class)
            && class.base.get() == type_rt(rt, &JS_TYPED_ARRAY_KINDS[ElemKind::U8 as usize]))
            .then_some(ElemKind::U8)
    })
}
