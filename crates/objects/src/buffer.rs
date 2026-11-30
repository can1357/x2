//! Shared bytes-like exports and Python memoryview, with independently owned export leases.

use core::any::Any;
use core::cell::{Cell, OnceCell, RefCell};
use core::ffi::CStr;
use core::ops::{BitOr, BitOrAssign, Deref, DerefMut};
use core::ptr::{self, NonNull};
use core::slice;
use std::borrow::Cow;
use std::rc::Rc;

use abi::{RootRange, Value};
use gc::Tracer;

use crate::native::NativeObject;
use crate::{BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, ValueCell, bytes, native};

mod element;
mod indexing;
mod pep688;

pub use pep688::{dunder_buffer, dunder_release_buffer};
mod methods;
pub(crate) use methods::finalize as finalize_view;

/// CPython `PyBUF` request bits; combine requirements with `|`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BufferFlags(u32);

impl BufferFlags {
    /// A contiguous raw byte span, without format metadata.
    pub const SIMPLE: Self = Self(0);
    /// A writable contiguous raw byte span.
    pub const WRITABLE: Self = Self(1);
    /// Request the element format.
    pub const FORMAT: Self = Self(4);
    /// Request dimensional metadata.
    pub const ND: Self = Self(8);
    /// Request strides and dimensional metadata.
    pub const STRIDES: Self = Self(0x18);
    /// Require C-order contiguity.
    pub const C_CONTIGUOUS: Self = Self(0x38);
    /// Require Fortran-order contiguity.
    pub const F_CONTIGUOUS: Self = Self(0x58);
    /// Require either contiguous order.
    pub const ANY_CONTIGUOUS: Self = Self(0x98);
    /// Full readonly access, including format and strides.
    pub const FULL_RO: Self = Self(0x11c);
    /// Full writable access, including format and strides.
    pub const FULL: Self = Self(0x11d);
    /// Preserves request bits supplied by a native consumer or Python's __buffer__.
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }
    /// Raw `PyBUF` bits for a native exporter.
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// True if all bits of a requirement are present.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for BufferFlags {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}
impl BitOrAssign for BufferFlags {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// Storage permissions, distinguishing genuinely immutable bytes from a readonly view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferAccess {
    /// Storage cannot change, even through another view or Python callback.
    Immutable,
    /// This export is readonly; another owner may still mutate its storage.
    ReadOnly,
    /// Both reads and writes are permitted.
    Writable,
}

/// A native resource pin with no hidden GC references and a sweep-safe destructor.
///
/// # Safety
/// A lease contains no GC Values or object pointers requiring tracing. Its destructor may
/// release only independently owned Rust/native state, never run Python or dereference a
/// GC exporter: that exporter may already have been swept.
pub unsafe trait BufferLease {}

/// Independently owned export state, safe whichever object the collector frees first.
#[derive(Default)]
pub struct ExportCounter {
    active: Cell<usize>,
}

impl ExportCounter {
    /// Creates an idle counter, normally owned by an exporter's raw Rc field.
    pub const fn new() -> Self {
        Self {
            active: Cell::new(0),
        }
    }
    /// Number of outstanding acquisitions (derived views may share one acquisition).
    pub const fn active(&self) -> usize {
        self.active.get()
    }
    /// The outstanding acquisitions that something reachable still holds (ADR 0120).
    ///
    /// When any are active, collects the young generation and, if some remain, the whole
    /// heap, so that views no live object or frame references (expression temporaries,
    /// locals of returned frames: what CPython's reference counting frees at once) give
    /// their acquisitions back first. Resize checks call it before refusing. A collection
    /// happens here, so the exporter owning this counter must stay rooted (the receiver of
    /// the resizing call), and the caller must be at a point where it could allocate. The
    /// native stack is scanned conservatively, as by an allocation-triggered collection.
    #[inline]
    pub fn held(&self, rt: &mut Rt) -> usize {
        if self.active.get() == 0 {
            return 0;
        }
        self.collect_held(rt)
    }

    /// As [`Self::held`], for a check in a native method whose dispatch certified that it
    /// was called directly from a bytecode call window (`from_frame`, passed by
    /// [`crate::typeobj::NativeFn::OneArgWithFrameOrigin`] and its siblings).
    ///
    /// Then the collections scan the native stack only from the innermost untraced driver
    /// floor up ([`Rt::call_window_floor`]), as an explicit `gc.collect()` does: obsolete
    /// words the dispatch and the method's own frames left below it (the temporary views of
    /// `os.readinto(fd, memoryview(b)[n:])`, ADR 0120) do not keep views alive. Without
    /// the certificate, or while a JIT trace runs, it is [`Self::held`].
    ///
    /// # Safety
    /// When `from_frame` is true, no native frame below the driver floor holds the only
    /// reference to a heap object still needed: the calling body holds nothing but its
    /// receiver and arguments (rooted by the call window) and plain Rust data at this point.
    #[inline]
    pub unsafe fn held_from_frame(&self, rt: &mut Rt, from_frame: bool) -> usize {
        if self.active.get() == 0 {
            return 0;
        }
        self.collect_held_from_frame(rt, from_frame)
    }

    #[cold]
    fn collect_held_from_frame(&self, rt: &mut Rt, from_frame: bool) -> usize {
        let floor = if from_frame {
            rt.call_window_floor()
        } else {
            core::ptr::null()
        };
        if floor.is_null() {
            return self.collect_held(rt);
        }
        rt.heap_mut().collect_young_with_native_floor(floor);
        if self.active.get() == 0 {
            return 0;
        }
        // SAFETY: caller contract: everything below the floor is rooted elsewhere.
        unsafe { rt.heap_mut().collect_at_native_floor(floor) };
        self.active.get()
    }

    #[cold]
    fn collect_held(&self, rt: &mut Rt) -> usize {
        rt.heap_mut().collect_young();
        if self.active.get() == 0 {
            return 0;
        }
        rt.collect();
        self.active.get()
    }
    /// Counts one acquisition without a lease (a C consumer's `Py_buffer`, released by
    /// [`ExportCounter::leave`]).
    pub fn enter(&self) {
        self.active.update(|n| n + 1);
    }

    /// Ends an acquisition [`ExportCounter::enter`] counted.
    pub fn leave(&self) {
        self.active.update(|n| n - 1);
    }

    /// Pins an exporter until the last shared reference to this acquisition is dropped.
    pub fn acquire(counter: &Rc<Self>) -> Rc<dyn BufferLease> {
        Rc::new(Self::pin(counter))
    }

    fn pin(counter: &Rc<Self>) -> CounterLease {
        counter.active.update(|n| n + 1);
        CounterLease(Rc::clone(counter))
    }
}

struct CounterLease(Rc<ExportCounter>);
// SAFETY: only a Rust Rc/Cell counter is retained or touched on drop.
unsafe impl BufferLease for CounterLease {}
impl Drop for CounterLease {
    fn drop(&mut self) {
        self.0.active.update(|n| n - 1);
    }
}

struct CombinedLease {
    _first: Rc<dyn BufferLease>,
    _second: Rc<dyn BufferLease>,
}
// SAFETY: both members independently satisfy the lease contract.
unsafe impl BufferLease for CombinedLease {}

/// A dimension list (shape or strides), inline for the one-dimensional exports of the bytes
/// family, arrays and most views, so acquiring one allocates nothing.
#[derive(Clone)]
enum Dims<T> {
    One([T; 1]),
    Many(Vec<T>),
}

impl<T: Copy> Dims<T> {
    const fn one(value: T) -> Self {
        Self::One([value])
    }

    fn resize(&mut self, len: usize, value: T) {
        match self {
            Self::One(_) if len == 1 => {}
            Self::One([first]) => {
                let mut values = vec![*first];
                values.resize(len, value);
                *self = Self::Many(values);
            }
            Self::Many(values) => values.resize(len, value),
        }
    }

    const fn capacity(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Many(values) => values.capacity(),
        }
    }

    const fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Many(values) => values.len(),
        }
    }
}

impl<T: PartialEq> PartialEq for Dims<T> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T> Deref for Dims<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        match self {
            Self::One(values) => values,
            Self::Many(values) => values,
        }
    }
}

impl<T> DerefMut for Dims<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        match self {
            Self::One(values) => values,
            Self::Many(values) => values,
        }
    }
}

impl<T> From<Vec<T>> for Dims<T> {
    fn from(values: Vec<T>) -> Self {
        Self::Many(values)
    }
}

/// A direct, strided native export; its exporter is rooted separately by the guard/view.
pub struct BufferExport {
    data: NonNull<u8>,
    nbytes: usize,
    format: Cow<'static, str>,
    itemsize: usize,
    shape: Dims<usize>,
    strides: Dims<isize>,
    offset: isize,
    readonly: bool,
    immutable: bool,
    lease: RefCell<Option<Rc<dyn BufferLease>>>,
    object: Cell<Value>,
    python: Vec<pep688::PythonExport>,
}

impl Clone for BufferExport {
    fn clone(&self) -> Self {
        Self {
            data: self.data,
            nbytes: self.nbytes,
            format: self.format.clone(),
            itemsize: self.itemsize,
            shape: self.shape.clone(),
            strides: self.strides.clone(),
            offset: self.offset,
            readonly: self.readonly,
            immutable: self.immutable,
            lease: RefCell::new(self.lease.borrow().clone()),
            object: Cell::new(self.object.get()),
            // Native exports (nearly all) carry no Python records: skip the clone call.
            python: if self.python.is_empty() {
                Vec::new()
            } else {
                self.python.clone()
            },
        }
    }
}

impl BufferExport {
    /// Constructs a pinned one-dimensional unsigned-byte export.
    ///
    /// # Safety
    /// The span is readable (writable for Writable), stable while lease lives, and owned by
    /// the separately traced exporter. Null is permitted only for zero length.
    pub unsafe fn bytes(
        data: *mut u8,
        len: usize,
        access: BufferAccess,
        lease: Option<Rc<dyn BufferLease>>,
    ) -> Self {
        Self::with_layout(
            data,
            len,
            Cow::Borrowed("B"),
            1,
            Dims::one(len),
            Dims::one(1),
            access,
            lease,
        )
    }

    /// Constructs a pinned one-dimensional, contiguous export with a static format.
    ///
    /// # Safety
    /// The span follows [`Self::bytes`]'s storage contract. `itemsize` is nonzero and
    /// divides `len`, and `format` describes elements of `itemsize` bytes.
    pub unsafe fn contiguous_1d(
        data: *mut u8,
        len: usize,
        format: &'static str,
        itemsize: usize,
        access: BufferAccess,
        lease: Option<Rc<dyn BufferLease>>,
    ) -> Self {
        Self::with_layout(
            data,
            len,
            Cow::Borrowed(format),
            itemsize,
            Dims::one(len / itemsize),
            Dims::one(itemsize as isize),
            access,
            lease,
        )
    }

    /// Constructs a direct native export for array-like extension types.
    ///
    /// # Safety
    /// All shape/stride-addressed elements fit readable backing storage; Writable grants
    /// writable storage. shape/strides have equal length <=64, and nbytes is at least
    /// product(shape)*itemsize, with `nbytes` readable bytes at `data` (more only for a
    /// ctypes object grown by `ctypes.resize()`, whose export spans the whole block as
    /// CPython's `view->len` does); itemsize may be 0 (an empty ctypes `Structure`). The
    /// exporter and lease keep storage stable.
    pub unsafe fn new(
        data: *mut u8,
        nbytes: usize,
        format: &str,
        itemsize: usize,
        shape: Vec<usize>,
        strides: Vec<isize>,
        access: BufferAccess,
        lease: Option<Rc<dyn BufferLease>>,
    ) -> Self {
        Self::with_layout(
            data,
            nbytes,
            Cow::Owned(format.to_owned()),
            itemsize,
            shape.into(),
            strides.into(),
            access,
            lease,
        )
    }

    /// [`Self::new`] with the layout in its stored form (no copy of a static format).
    fn with_layout(
        data: *mut u8,
        nbytes: usize,
        format: Cow<'static, str>,
        itemsize: usize,
        shape: Dims<usize>,
        strides: Dims<isize>,
        access: BufferAccess,
        lease: Option<Rc<dyn BufferLease>>,
    ) -> Self {
        Self {
            data: NonNull::new(data).unwrap_or_else(NonNull::dangling),
            nbytes,
            format,
            itemsize,
            shape,
            strides,
            offset: 0,
            readonly: access != BufferAccess::Writable,
            immutable: access == BufferAccess::Immutable,
            lease: RefCell::new(lease),
            object: Cell::new(Value::MISSING),
            python: Vec::new(),
        }
    }

    fn add_lease(&self, lease: Rc<dyn BufferLease>) {
        let previous = self.lease.borrow_mut().take();
        *self.lease.borrow_mut() = Some(match previous {
            Some(first) => Rc::new(CombinedLease {
                _first: first,
                _second: lease,
            }),
            None => lease,
        });
    }

    /// The number of elements; 0 for a zero-sized item, whose elements hold no bytes.
    const fn elements(&self) -> usize {
        match self.nbytes.checked_div(self.itemsize) {
            Some(elements) => elements,
            None => 0,
        }
    }

    /// Whether the export is contiguous in `order`, by CPython's memoryview flags: one
    /// dimension needs a single element or the item stride even when empty (so
    /// `memoryview(b"")[::2]` is not contiguous); other shapes follow
    /// `PyBuffer_IsContiguous`, where an empty buffer always is.
    fn contiguous(&self, order: Order) -> bool {
        if let [size] = self.shape[..] {
            return size == 1 || self.strides[0] == self.itemsize as isize;
        }
        if self.nbytes == 0 {
            return true;
        }
        let mut stride = self.itemsize as isize;
        for dimension in 0..self.shape.len() {
            let dimension = if order == Order::C {
                self.shape.len() - 1 - dimension
            } else {
                dimension
            };
            let size = self.shape[dimension];
            if size > 1 && self.strides[dimension] != stride {
                return false;
            }
            stride = stride.saturating_mul(size as isize);
        }
        true
    }

    fn element_offset(&self, mut index: usize, order: Order) -> isize {
        let mut offset = self.offset;
        for dimension in 0..self.shape.len() {
            let dimension = if order == Order::C {
                self.shape.len() - 1 - dimension
            } else {
                dimension
            };
            let size = self.shape[dimension];
            if size != 0 {
                offset += (index % size) as isize * self.strides[dimension];
                index /= size;
            }
        }
        offset
    }

    /// A raw span for an export already checked for C contiguity.
    const fn span_ptr(&self) -> *const [u8] {
        ptr::slice_from_raw_parts(self.data.as_ptr().wrapping_offset(self.offset), self.nbytes)
    }

    fn span(&self) -> Option<&[u8]> {
        if !self.contiguous(Order::C) {
            return None;
        }
        // SAFETY: the exporter guarantees live readable storage; C contiguity covers nbytes.
        Some(unsafe { &*self.span_ptr() })
    }

    fn copy(&self, rt: &mut Rt, order: Order) -> PyResult<Vec<u8>> {
        let mut result = Vec::new();
        result
            .try_reserve_exact(self.nbytes)
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        if order == Order::C
            && let Some(span) = self.span()
        {
            result.extend_from_slice(span);
            return Ok(result);
        }
        for index in 0..self.elements() {
            // SAFETY: each strided element is in pinned backing storage by the export contract.
            let data = unsafe {
                slice::from_raw_parts(
                    self.data.as_ptr().offset(self.element_offset(index, order)),
                    self.itemsize,
                )
            };
            result.extend_from_slice(data);
        }
        Ok(result)
    }

    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.object.get());
        for record in &self.python {
            record.trace(tracer);
        }
    }

    const fn root_owner(&self, fallback: Value) -> Value {
        let owner = self.object.get();
        if owner.is_missing() { fallback } else { owner }
    }

    fn roots(&self, fallback: Value) -> Vec<Value> {
        let owner = self.root_owner(fallback);
        let mut roots = Vec::with_capacity(self.python.len() + 1);
        roots.push(owner);
        roots.extend(self.python.iter().map(pep688::PythonExport::root));
        roots
    }

    fn release(&self, rt: &mut Rt) {
        drop(self.lease.borrow_mut().take());
        pep688::release(rt, self);
        self.object.set(Value::MISSING);
    }

    const fn external_bytes(&self) -> usize {
        let format = match &self.format {
            Cow::Borrowed(_) => 0,
            Cow::Owned(text) => text.capacity(),
        };
        format
            + self.shape.capacity() * size_of::<usize>()
            + self.strides.capacity() * size_of::<isize>()
            + self.python.capacity() * size_of::<pep688::PythonExport>()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Order {
    C,
    F,
}

/// Layout of a writable one-dimensional export pinned by its owner's counter.
pub struct CountedContiguousParts {
    /// Address of the first byte; remains nonnull for an empty export.
    pub buf: *mut u8,
    /// Byte length of the span.
    pub len: usize,
    /// Bytes per element and the stride between elements.
    pub itemsize: usize,
    /// Static NUL-terminated element format, when requested.
    pub format: Option<&'static CStr>,
    /// Address of the element count, or null when dimensional metadata was not requested.
    pub shape: *mut isize,
    /// The owner's counter, whose address and contents outlive every pin.
    pub counter: *const ExportCounter,
}

/// A direct C buffer provider ([`BufferProcs::with_counted_contiguous`]).
pub type CountedContiguousFn = fn(Value, BufferFlags) -> Option<CountedContiguousParts>;

/// A native type's static buffer operations, installed in Type.buffer.
pub struct BufferProcs {
    /// Produces a pinned export. `BufferExport`'s safety contract must hold for this value.
    pub get: unsafe fn(&mut Rt, Value, BufferFlags) -> PyResult<BufferExport>,
    counted_contiguous: Option<CountedContiguousFn>,
}

impl BufferProcs {
    /// Installs a native pinned-export provider.
    pub const fn new(
        get: unsafe fn(&mut Rt, Value, BufferFlags) -> PyResult<BufferExport>,
    ) -> Self {
        Self {
            get,
            counted_contiguous: None,
        }
    }

    /// Adds a direct C buffer provider for exact instances of a static native type.
    ///
    /// # Safety
    /// `get` does not run Python or collect and, on success, describes the same writable,
    /// one-dimensional contiguous buffer as the pinned-export provider. While the owner
    /// stays alive and the owner-owned counter is raised, the backing span and its shape
    /// pointer stay valid and the shape value does not change. Element storage is separate
    /// from interpreter frames and object metadata. `get` itself does not pin, and returns
    /// `None` for a value without that type's payload.
    #[must_use]
    pub const unsafe fn with_counted_contiguous(mut self, get: CountedContiguousFn) -> Self {
        self.counted_contiguous = Some(get);
        self
    }
}

/// Gets a direct C buffer description only for an exact static native provider.
///
/// # Safety
/// Keep `value` rooted and raise the returned counter before any action that may invalidate
/// the buffer. A successful consumer must lower the counter exactly once before unrooting.
#[inline]
pub unsafe fn counted_contiguous(
    rt: &Rt,
    value: Value,
    flags: BufferFlags,
) -> Option<CountedContiguousParts> {
    // SAFETY: the caller's contract covers this call of the provider.
    unsafe { counted_contiguous_provider(&rt.type_of(value)) }?(value, flags)
}

/// The direct C buffer provider of exact instances of static native type `ty`. A provider
/// rejects values without its type's payload, so a caller may cache it for a guarded class.
///
/// # Safety
/// Every use of a description the provider returns follows [`counted_contiguous`]'s contract.
#[inline]
pub unsafe fn counted_contiguous_provider(
    ty: &crate::typeobj::Type,
) -> Option<CountedContiguousFn> {
    if ty.has_flags(crate::typeobj::TypeFlags::HEAP_TYPE) {
        return None;
    }
    (ty.buffer.get()? as &dyn Any)
        .downcast_ref::<BufferProcs>()?
        .counted_contiguous
}

/// The roots an export guard links into its thread: the exporter in place, or a boxed list
/// when a Python exporter adds its own. Boxed, so the linked range keeps its address while
/// the guard moves; one allocation per guard.
struct RootNode {
    range: RootRange,
    owner: Value,
    more: Box<[Value]>,
}

impl RootNode {
    /// Links the roots of `export` (acquired from `value`) into the running thread's list.
    #[expect(
        clippy::unnecessary_box_returns,
        reason = "the thread's root list points into the node: it must not move"
    )]
    fn link(rt: &mut Rt, export: &BufferExport, value: Value) -> Box<Self> {
        let mut node = Box::new(Self {
            range: RootRange::new(ptr::null(), 0),
            owner: export.root_owner(value),
            more: Box::default(),
        });
        if !export.python.is_empty() {
            node.more = export.roots(value).into_boxed_slice();
        }
        node.range = if node.more.is_empty() {
            RootRange::new(&raw const node.owner, 1)
        } else {
            RootRange::new(node.more.as_ptr(), node.more.len())
        };
        // SAFETY: the boxed node and the slots its range covers keep their addresses until
        // the guard unlinks it.
        unsafe { rt.th.link_roots(&raw mut node.range) };
        node
    }
}

/// A runtime-borrowing export guard; moving it never moves its linked root registration.
pub struct BufferView<'rt> {
    rt: &'rt mut Rt,
    export: Option<BufferExport>,
    node: Box<RootNode>,
}

impl BufferView<'_> {
    const fn export(&self) -> &BufferExport {
        self.export.as_ref().expect("live buffer guard")
    }
    /// A contiguous borrowed byte span, or None when strides require gathering.
    pub fn as_slice(&self) -> Option<&[u8]> {
        self.export().span()
    }
    /// Exclusive writable bytes, available only for writable C-contiguous exports.
    pub fn as_mut_slice(&mut self) -> Option<&mut [u8]> {
        let export = self.export();
        if export.readonly || !export.contiguous(Order::C) {
            return None;
        }
        // SAFETY: this guard exclusively borrows the runtime; its mutable borrow prevents
        // another Rust slice or Python callback from aliasing this writable span.
        Some(unsafe {
            slice::from_raw_parts_mut(export.data.as_ptr().offset(export.offset), export.nbytes)
        })
    }
    /// Native struct-format spelling.
    pub fn format(&self) -> &str {
        &self.export().format
    }
    /// Bytes per element.
    pub const fn itemsize(&self) -> usize {
        self.export().itemsize
    }
    /// Byte length of the logical view, excluding gaps between strided elements.
    pub const fn nbytes(&self) -> usize {
        self.export().nbytes
    }
    /// Readonly status of this export.
    pub const fn readonly(&self) -> bool {
        self.export().readonly
    }
    /// Number of dimensions; zero-dimensional exports contain one scalar element.
    pub const fn ndim(&self) -> usize {
        self.export().shape.len()
    }
    /// Extent of each dimension.
    pub fn shape(&self) -> &[usize] {
        &self.export().shape
    }
    /// Byte strides of each dimension.
    pub fn strides(&self) -> &[isize] {
        &self.export().strides
    }
    /// Direct exports have no pointer-indirection suboffsets.
    pub const fn suboffsets(&self) -> &[isize] {
        &[]
    }
    /// Whether logical element order is C-contiguous.
    pub fn c_contiguous(&self) -> bool {
        self.export().contiguous(Order::C)
    }
    /// Whether logical element order is Fortran-contiguous.
    pub fn f_contiguous(&self) -> bool {
        self.export().contiguous(Order::F)
    }
    /// Copies logical C-order bytes, gathering non-contiguous elements when needed.
    pub fn to_vec(&mut self) -> PyResult<Vec<u8>> {
        self.export
            .as_ref()
            .expect("live buffer guard")
            .copy(self.rt, Order::C)
    }
    /// Refreshes native owned-memory accounting without allocating, collecting, or Python.
    ///
    /// Call after changing the payload and before dropping this view: Drop may invoke a
    /// Python __`release_buffer`__ callback that allocates and must see the updated charge.
    pub fn sync_native<T: NativeObject>(&mut self, owner: &Value) -> bool {
        native::sync_external::<T>(self.rt, owner)
    }

    fn into_export(mut self) -> (Value, BufferExport) {
        let value = self.node.owner;
        let export = self.export.take().expect("live buffer guard");
        (value, export)
    }
}

impl Drop for BufferView<'_> {
    fn drop(&mut self) {
        if let Some(export) = self.export.take() {
            export.release(self.rt);
        }
        // SAFETY: boxed node and slots were linked by get and have never moved or resized.
        unsafe { self.rt.th.unlink_roots(&raw mut self.node.range) };
    }
}

impl BufferView<'_> {
    /// Keeps this export pinned past the runtime borrow, for a release point
    /// (docs/design/threads.md §5.3): the exporter stays rooted on this thread and its
    /// export count stays raised (a `bytearray`, `array` or `memoryview` cannot resize), so
    /// the bytes may be used while the GIL is released. Hand the closure only
    /// [`PinnedView::as_raw`] or [`PinnedView::as_raw_mut`], and call [`PinnedView::release`]
    /// on the same thread once the GIL is held again.
    pub fn detach(self) -> PinnedView {
        let mut this = core::mem::ManuallyDrop::new(self);
        let export = this.export.take().expect("live buffer guard");
        // SAFETY: `this` is never dropped, so the box is moved out exactly once; the root
        // range stays at its boxed address, still linked into this thread's list.
        let node = unsafe { core::ptr::read(&raw const this.node) };
        PinnedView {
            export: Some(export),
            node,
        }
    }
}

/// A buffer export pinned across a release point ([`BufferView::detach`]).
///
/// Its exporter is rooted on the thread that detached it and its export count is raised
/// until [`Self::release`]. Dropping it unreleased would leave a dangling root node: always
/// release it.
#[must_use = "a pinned view must be released with `PinnedView::release`"]
pub struct PinnedView {
    export: Option<BufferExport>,
    /// The linked roots.
    node: Box<RootNode>,
}

impl PinnedView {
    /// The export's bytes as an address and a length for code running without the GIL, or
    /// `None` when the export is not C-contiguous.
    pub fn as_raw(&self) -> Option<RawSlice> {
        let export = self.export.as_ref().expect("pinned export");
        export.span().map(|span| RawSlice {
            data: span.as_ptr(),
            len: span.len(),
        })
    }

    /// [`Self::as_raw`] for writing: `None` unless the export is writable and C-contiguous.
    pub fn as_raw_mut(&self) -> Option<RawSliceMut> {
        let export = self.export.as_ref().expect("pinned export");
        if export.readonly || !export.contiguous(Order::C) {
            return None;
        }
        Some(RawSliceMut {
            // SAFETY: a contiguous export's span starts `offset` bytes into its pinned storage.
            data: unsafe { export.data.as_ptr().offset(export.offset) },
            len: export.nbytes,
        })
    }

    /// Bytes of the logical view.
    pub const fn nbytes(&self) -> usize {
        self.export.as_ref().expect("pinned export").nbytes
    }

    /// Ends the pin on the thread that detached the view, with the GIL held: the export count
    /// drops (a Python `__release_buffer__` may run) and the exporter is no longer rooted.
    pub fn release(mut self, rt: &mut Rt) {
        if let Some(export) = self.export.take() {
            export.release(rt);
        }
        // SAFETY: the node was linked into this thread's list by `get` and has stayed at its
        // boxed address since; `rt.th` is that thread's state again (caller contract).
        unsafe { rt.th.unlink_roots(&raw mut self.node.range) };
    }
}

/// Read-only bytes of a [`PinnedView`], for code running without the GIL.
#[derive(Clone, Copy, Debug)]
pub struct RawSlice {
    data: *const u8,
    len: usize,
}

// SAFETY: this transports an address and byte count, not a borrow of the contents.
// Access without the GIL requires the caller to keep the underlying export pinned.
unsafe impl Send for RawSlice {}

impl RawSlice {
    /// Raw address for an OS operation while the export is held.
    pub const fn as_ptr(&self) -> *const u8 { self.data }

    /// Remaining range of the same pinned export.
    pub const fn suffix(self, offset: usize) -> Self {
        assert!(offset <= self.len);
        Self { data: self.data.wrapping_add(offset), len: self.len - offset }
    }

    /// Byte count of the pinned extent.
    pub const fn nbytes(&self) -> usize { self.len }

    /// The bytes.
    ///
    /// # Safety
    /// The originating export is held, and the backing storage is not mutated
    /// for the lifetime of the returned shared borrow.
    pub const unsafe fn as_slice(&self) -> &[u8] {
        // SAFETY: caller contract; the span is valid for `len` bytes while pinned.
        unsafe { slice::from_raw_parts(self.data, self.len) }
    }
}

/// Writable bytes of a [`PinnedView`], for code running without the GIL.
#[derive(Debug)]
pub struct RawSliceMut {
    data: *mut u8,
    len: usize,
}

// SAFETY: like `RawSlice`, this transports the raw address of a pinned extent.
// No exclusive Rust reference is created by sending the address to an OS call.
unsafe impl Send for RawSliceMut {}

impl RawSliceMut {
    /// Raw address for a writable OS operation while the export is held.
    pub const fn as_mut_ptr(&mut self) -> *mut u8 { self.data }

    /// Byte count of the pinned extent.
    pub const fn nbytes(&self) -> usize { self.len }

    /// The bytes.
    ///
    /// # Safety
    /// The originating export is held, and nothing else accesses the bytes
    /// for the lifetime of the returned exclusive borrow.
    pub const unsafe fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: caller contract.
        unsafe { slice::from_raw_parts_mut(self.data, self.len) }
    }
}

fn native_procs(rt: &Rt, value: Value) -> Option<&'static BufferProcs> {
    rt.type_of(value)
        .buffer_ops()
        .and_then(|ops| (ops as &dyn Any).downcast_ref::<BufferProcs>())
}

fn acquire_native(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<BufferExport> {
    let export = if bytes::len(value).is_some() {
        // SAFETY: the bytes family was checked; this direct dunder bypasses Python overrides.
        unsafe { bytes::buffer_export(rt, value, flags)? }
    } else {
        let Some(procs) = native_procs(rt, value) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "a bytes-like object is required, not '{}'",
                    rt.type_name(value)
                ),
            ));
        };
        // SAFETY: a registered provider guarantees its export's storage/lease contract.
        unsafe { (procs.get)(rt, value, flags)? }
    };
    validate(rt, value, export, flags)
}

fn acquire(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<BufferExport> {
    let native = native_procs(rt, value);
    if let Some(method) = pep688::python_method(rt, value, native)? {
        let export = pep688::export(rt, value, method, flags)?;
        return validate(rt, value, export, flags);
    }
    acquire_native(rt, value, flags)
}

fn validate(
    rt: &mut Rt,
    value: Value,
    export: BufferExport,
    flags: BufferFlags,
) -> PyResult<BufferExport> {
    if flags.contains(BufferFlags::WRITABLE) && export.readonly {
        let error = rt.raise(
            Exc::BufferError,
            if rt.is_exact(value, BuiltinType::MemoryView) {
                "memoryview: underlying buffer is not writable"
            } else {
                "Object is not writable."
            },
        );
        export.release(rt);
        return Err(error);
    }
    let c = export.contiguous(Order::C);
    let f = export.contiguous(Order::F);
    let message = if flags.contains(BufferFlags::C_CONTIGUOUS) && !c {
        Some("memoryview: underlying buffer is not C-contiguous")
    } else if flags.contains(BufferFlags::F_CONTIGUOUS) && !f {
        Some("memoryview: underlying buffer is not Fortran contiguous")
    } else if flags.contains(BufferFlags::ANY_CONTIGUOUS) && !(c || f) {
        Some("memoryview: underlying buffer is not contiguous")
    } else if !flags.contains(BufferFlags::STRIDES) && !c {
        Some("memoryview: underlying buffer is not C-contiguous")
    } else {
        None
    };
    if let Some(message) = message {
        let error = rt.raise(Exc::BufferError, message);
        export.release(rt);
        return Err(error);
    }
    Ok(export)
}

/// Runs an internal operation with rooted export metadata and synchronous Python release.
fn with_export<R>(
    rt: &mut Rt,
    value: Value,
    flags: BufferFlags,
    body: impl FnOnce(&mut Rt, &BufferExport) -> PyResult<R>,
) -> PyResult<R> {
    let export = acquire(rt, value, flags)?;
    with_acquired_export(rt, value, export, body)
}

fn with_acquired_export<R>(
    rt: &mut Rt,
    value: Value,
    export: BufferExport,
    body: impl FnOnce(&mut Rt, &BufferExport) -> PyResult<R>,
) -> PyResult<R> {
    let run = |rt: &mut Rt| {
        let result = body(rt, &export);
        export.release(rt);
        result
    };
    if export.python.is_empty() {
        with_export_roots(rt, &[export.root_owner(value)], run)
    } else {
        with_export_roots(rt, &export.roots(value), run)
    }
}

fn with_export_roots<R>(
    rt: &mut Rt,
    roots: &[Value],
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
) -> PyResult<R> {
    let mut range = RootRange::new(roots.as_ptr(), roots.len());
    // SAFETY: the node and the borrowed, immovable slots are live throughout body.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = body(rt);
    // SAFETY: linked above; no fallible return bypasses unlink.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

/// Acquires a rooted, pinned bytes-like export for the guard's exclusive runtime borrow.
pub fn get(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<BufferView<'_>> {
    let export = acquire(rt, value, flags)?;
    let node = RootNode::link(rt, &export, value);
    Ok(BufferView {
        rt,
        export: Some(export),
        node,
    })
}

/// Whether `value` exports a buffer (CPython's `PyObject_CheckBuffer`): a bytes family
/// object, a native buffer provider, or a class with `__buffer__`.
pub fn supports(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if bytes::len(value).is_some() {
        return Ok(true);
    }
    let native = native_procs(rt, value);
    if native.is_some() {
        return Ok(true);
    }
    Ok(pep688::python_method(rt, value, native)?.is_some())
}

/// Copies any supported bytes-like object's logical contents, including strided views.
pub fn to_vec(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    get(rt, value, BufferFlags::FULL_RO)?.to_vec()
}

/// Pins a C-contiguous exporter through a Python-capable callback (e.g. a ctypes audit hook).
///
/// The span is valid only inside `body`. Its address stays fixed but its contents need not:
/// never hold a Rust slice of mutable backing storage across a callback or GIL handoff.
pub fn with_contiguous_export<R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, *const [u8]) -> PyResult<R>,
) -> PyResult<R> {
    scoped_span::<false, _>(rt, value, body)
}

/// [`with_contiguous_export`] with an address that can enter a GIL-released syscall.
pub fn with_raw_export<R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, RawSlice) -> PyResult<R>,
) -> PyResult<R> {
    scoped_span::<false, _>(rt, value, |rt, span| body(rt, RawSlice { data: span.cast(), len: span.len() }))
}

/// Writable counterpart of [`with_raw_export`]. The address stays pinned
/// through the callback; do not retain a Rust `&mut` across GIL handoff.
pub fn with_writable_export<R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, RawSliceMut) -> PyResult<R>,
) -> PyResult<R> {
    scoped_span::<true, _>(rt, value, |rt, span| body(rt, RawSliceMut { data: span.cast::<u8>().cast_mut(), len: span.len() }))
}

fn scoped_span<const WRITABLE: bool, R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, *const [u8]) -> PyResult<R>,
) -> PyResult<R> {
    if !WRITABLE && rt.is_exact(value, BuiltinType::Bytes) {
        let owner = Gc::<bytes::Bytes>::downcast(value).expect("exact bytes");
        return with_export_roots(rt, slice::from_ref(&value), |rt| {
            body(rt, bytes::as_bytes(&owner))
        });
    }
    if rt.is_exact(value, BuiltinType::MemoryView) {
        let view = receiver(&value);
        view.live(rt)?;
        if WRITABLE && view.export.readonly {
            return Err(rt.raise(Exc::BufferError, "memoryview: underlying buffer is not writable"));
        }
        if !view.export.contiguous(Order::C) {
            return Err(rt.raise(
                Exc::BufferError,
                "memoryview: underlying buffer is not C-contiguous",
            ));
        }
        // Rooting and pinning the view retains its existing acquisition; its shape, strides
        // and lease chain need not be cloned for a scoped PyBUF_SIMPLE request.
        let _pin = ExportCounter::pin(view.exports());
        return with_export_roots(rt, slice::from_ref(&value), |rt| {
            body(rt, view.export.span_ptr())
        });
    }
    let flags = if WRITABLE { BufferFlags::WRITABLE } else { BufferFlags::SIMPLE };
    with_export(rt, value, flags, |rt, export| body(rt, export.span_ptr()))
}

/// Lends bytes for a native-only callback; strided inputs are gathered once.
pub fn with_bytes<R>(rt: &mut Rt, value: Value, body: impl FnOnce(&[u8]) -> R) -> PyResult<R> {
    if rt.is_exact(value, BuiltinType::Bytes) {
        let bytes = Gc::<bytes::Bytes>::downcast(value).expect("exact bytes");
        return Ok(body(bytes::as_bytes(&bytes)));
    }
    with_export(rt, value, BufferFlags::FULL_RO, |rt, export| {
        if let Some(data) = export.span() {
            Ok(body(data))
        } else {
            Ok(body(&export.copy(rt, Order::C)?))
        }
    })
}

/// Allows Python callbacks safely, snapshotting writable backing storage before lending it.
pub fn with_bytes_rt<R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<R>,
) -> PyResult<R> {
    let mut view = get(rt, value, BufferFlags::FULL_RO)?;
    if view.export().immutable && view.c_contiguous() {
        let export = view.export.as_ref().expect("live buffer guard");
        let data = export.span().expect("contiguous export");
        body(view.rt, data)
    } else {
        let data = view.to_vec()?;
        body(view.rt, &data)
    }
}

/// Decodes IEEE binary16, preserving infinity and the sign of zero/NaN.
pub fn half_to_f64(bits: u16) -> f64 {
    element::from_half(bits)
}

/// Encodes IEEE binary16 with round-half-even; finite overflow returns None.
pub fn f64_to_half(value: f64) -> Option<u16> {
    element::to_half(value)
}

/// First `needle` in native-endian signed words. Storage need not be aligned and the final
/// partial group never reads beyond the supplied window.
#[inline]
pub fn position_i32(words: &[[u8; 4]], needle: i32) -> Option<usize> {
    #[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little")))]
    let (words, offset) = {
        let (groups, tail) = words.as_chunks::<4>();
        for (i, group) in groups.iter().enumerate() {
            #[cfg(target_arch = "x86_64")]
            let (mask, bits) = {
                use core::arch::x86_64::{_mm_castsi128_ps, _mm_cmpeq_epi32, _mm_loadu_si128, _mm_movemask_ps, _mm_set1_epi32};
                // SAFETY: SSE2 is baseline and the group contains 16 readable bytes.
                let mask = unsafe {
                    let vec = _mm_loadu_si128(group.as_ptr().cast());
                    _mm_movemask_ps(_mm_castsi128_ps(_mm_cmpeq_epi32(vec, _mm_set1_epi32(needle))))
                };
                (mask as u64, 1)
            };
            #[cfg(target_arch = "aarch64")]
            let (mask, bits) = {
                use core::arch::aarch64::{vceqq_s32, vdupq_n_s32, vget_lane_u64, vld1q_u8, vreinterpret_u64_u16, vreinterpretq_s32_u8, vshrn_n_u32};
                // SAFETY: NEON is baseline and the byte load covers exactly this group.
                let mask = unsafe {
                    let vec = vreinterpretq_s32_u8(vld1q_u8(group.as_ptr().cast()));
                    let matches = vceqq_s32(vec, vdupq_n_s32(needle));
                    vget_lane_u64::<0>(vreinterpret_u64_u16(vshrn_n_u32::<16>(matches)))
                };
                (mask, 16)
            };
            if mask != 0 {
                return Some(i * 4 + (mask.trailing_zeros() / bits) as usize);
            }
        }
        (tail, groups.len() * 4)
    };
    #[cfg(not(any(target_arch = "x86_64", all(target_arch = "aarch64", target_endian = "little"))))]
    let offset = 0;
    words.iter().position(|word| i32::from_ne_bytes(*word) == needle).map(|i| offset + i)
}

/// Decodes one native memoryview-format element; invalid code/size is a host `SystemError`.
pub fn unpack_native_element(rt: &mut Rt, code: u8, data: &[u8]) -> PyResult<Value> {
    let Some(format) =
        element::Format::from_code(code).filter(|format| format.size() == data.len())
    else {
        return Err(rt.raise(
            Exc::SystemError,
            "invalid native buffer element format or size",
        ));
    };
    // SAFETY: the native format's exact element width was checked above.
    unsafe { element::unpack(rt, format, data.as_ptr()) }
}

/// Native payload of a Python memoryview; metadata stays valid even after release.
pub struct MemoryView {
    owner: ValueCell,
    visible: ValueCell,
    export: BufferExport,
    /// Acquisitions of this view, counted from the first one: a view nothing exports (a
    /// slice taken for its length or bytes) allocates no counter.
    exports: OnceCell<Rc<ExportCounter>>,
    released: Cell<bool>,
    hash: Cell<Option<i64>>,
}

// SAFETY: owner/visible and export's Python wrapper edges are traced. Destructors touch
// only independent Rust leases/metadata, never exporters or Python, even during GC sweep.
unsafe impl NativeObject for MemoryView {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.owner.get());
        tracer.value(self.visible.get());
        self.export.trace(tracer);
    }
    fn external_bytes(&self) -> usize {
        self.export.external_bytes()
    }
}

impl MemoryView {
    /// True only if the backing storage itself cannot change. A readonly alias
    /// of writable storage is not immutable. The caller still needs a live pin.
    pub const fn immutable(&self) -> bool {
        self.export.immutable
    }

    fn exports(&self) -> &Rc<ExportCounter> {
        self.exports.get_or_init(|| Rc::new(ExportCounter::new()))
    }

    /// Outstanding acquisitions of this view.
    fn active_exports(&self) -> usize {
        self.exports.get().map_or(0, |counter| counter.active())
    }

    fn live(&self, rt: &mut Rt) -> PyResult<()> {
        if self.released.get() {
            Err(rt.raise(
                Exc::ValueError,
                "operation forbidden on released memoryview object",
            ))
        } else {
            Ok(())
        }
    }
}

fn receiver(value: &Value) -> &MemoryView {
    native::get::<MemoryView>(value).expect("memoryview descriptor receiver")
}

fn from_export(rt: &mut Rt, owner: Value, export: BufferExport) -> PyResult<Value> {
    from_visible_export(rt, owner, owner, export)
}

fn from_visible_export(
    rt: &mut Rt,
    owner: Value,
    visible: Value,
    export: BufferExport,
) -> PyResult<Value> {
    let cleanup = pep688::construction(&export);
    let python = cleanup.is_some();
    let value = MemoryView {
        owner: ValueCell::new(owner),
        visible: ValueCell::new(visible),
        export,
        exports: OnceCell::new(),
        released: Cell::new(false),
        hash: Cell::new(None),
    };
    let ty = rt.ty(BuiltinType::MemoryView);
    let result = native::alloc(rt, ty, value);
    if result.is_err()
        && let Some(cleanup) = cleanup
    {
        cleanup.release(rt);
    }
    // A view over an exporter with a finalizer (an `io.BytesIO`) is finalized too: the
    // collector then releases the view's export before it closes the exporter, referrers
    // first, at exit as in a collection, as CPython's reference counting does.
    let finalizable = rt
        .type_of(owner)
        .has_flags(crate::typeobj::TypeFlags::HAS_FINALIZER);
    if (python || finalizable)
        && let Ok(view) = result
    {
        rt.register_finalizer(view);
    }
    result
}

/// Constructs memoryview(exporter), preserving the original owner when cloning a view.
pub fn memoryview(rt: &mut Rt, exporter: Value) -> PyResult<Value> {
    if let Some(view) = native::get::<MemoryView>(&exporter) {
        view.live(rt)?;
        let owner = view.owner.get();
        let export = view.export.clone();
        return from_visible_export(rt, owner, view.visible.get(), export);
    }
    if !pep688::supports(rt, exporter)? {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "memoryview: a bytes-like object is required, not '{}'",
                rt.type_name(exporter)
            ),
        ));
    }
    memoryview_with_flags(rt, exporter, BufferFlags::FULL_RO)
}

/// Constructs a view from exactly one acquisition with the consumer's precise flags.
pub fn memoryview_with_flags(rt: &mut Rt, exporter: Value, flags: BufferFlags) -> PyResult<Value> {
    let guard = get(rt, exporter, flags)?;
    let (owner, export) = guard.into_export();
    from_export(rt, owner, export)
}

/// Constructs a view whose storage stays pinned but whose Python-visible obj is None.
pub fn anonymous_memoryview(rt: &mut Rt, exporter: Value) -> PyResult<Value> {
    let value = memoryview(rt, exporter)?;
    receiver(&value).visible.set_immediate(Value::NONE);
    Ok(value)
}

unsafe fn export_view(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<BufferExport> {
    let view = receiver(&value);
    view.live(rt)?;
    let mut export = view.export.clone();
    export.object.set(value);
    if !flags.contains(BufferFlags::ND) && flags.contains(BufferFlags::FORMAT) {
        return Err(rt.raise(
            Exc::BufferError,
            "memoryview: cannot cast to unsigned bytes if the format flag is present",
        ));
    }
    if !flags.contains(BufferFlags::FORMAT) {
        export.format = Cow::Borrowed("B");
    }
    if !flags.contains(BufferFlags::ND) {
        if !view.export.contiguous(Order::C) {
            return Err(rt.raise(
                Exc::BufferError,
                "memoryview: underlying buffer is not C-contiguous",
            ));
        }
        export.shape = Dims::one(export.elements());
        export.strides = Dims::one(export.itemsize as isize);
    }
    export.add_lease(ExportCounter::acquire(view.exports()));
    Ok(export)
}

static BYTES_PROCS: BufferProcs = BufferProcs::new(bytes::buffer_export);
static VIEW_PROCS: BufferProcs = BufferProcs::new(export_view);

/// Installs memoryview and the three builtin native buffer providers after family setup.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.set_builtin_layout(BuiltinType::MemoryView, native::layout(0));
    rt.set_builtin_methods(BuiltinType::MemoryView, methods::METHODS);
    rt.ty(BuiltinType::Bytes).buffer.set(Some(&BYTES_PROCS));
    rt.ty(BuiltinType::ByteArray).buffer.set(Some(&BYTES_PROCS));
    rt.ty(BuiltinType::MemoryView).buffer.set(Some(&VIEW_PROCS));
    Ok(())
}

impl BufferExport {
    fn raw_parts(&self) -> RawParts<'_> {
        RawParts {
            buf: self.data.as_ptr().wrapping_offset(self.offset),
            len: self.nbytes,
            readonly: self.readonly,
            itemsize: self.itemsize,
            format: &self.format,
            shape: &self.shape,
            strides: &self.strides,
        }
    }
}

/// The export behind a live memoryview, for filling a C `Py_buffer`.
pub struct RawParts<'a> {
    /// Address of the first visible byte (the export's data plus its offset).
    pub buf: *mut u8,
    /// Number of bytes the view covers.
    pub len: usize,
    /// Whether writes are refused.
    pub readonly: bool,
    /// Size of one element in bytes.
    pub itemsize: usize,
    /// The `struct` format of the elements.
    pub format: &'a str,
    /// Elements per dimension.
    pub shape: &'a [usize],
    /// Byte step per dimension.
    pub strides: &'a [isize],
}

/// A buffer export held by C code (the C API's `Py_buffer`), tied to no thread and no guard.
///
/// The holder keeps [`Self::roots`] reachable for the collector while it holds the export and
/// calls [`Self::release`] exactly once, with the GIL held, in any order relative to its other
/// exports. While held, the exporter's export count stays raised (a `bytearray` refuses to
/// resize with `BufferError`, a `memoryview` refuses `release()`).
#[must_use = "a held export must be released with `HeldExport::release`"]
pub struct HeldExport {
    export: BufferExport,
    roots: HeldRoots,
}

/// The roots of a [`HeldExport`]: the exporter alone, inline (no allocation), or with the
/// objects of a Python exporter's export.
enum HeldRoots {
    One([Value; 1]),
    Many(Box<[Value]>),
}

impl HeldExport {
    /// Acquires an export of `value` with the consumer's `flags` (Python `__buffer__` methods
    /// included), as `memoryview` does.
    ///
    /// # Errors
    /// `TypeError` for a value without the buffer protocol; `BufferError` when the export
    /// cannot meet `flags`.
    pub fn acquire(rt: &mut Rt, value: Value, flags: BufferFlags) -> PyResult<Self> {
        let export = acquire(rt, value, flags)?;
        let roots = if export.python.is_empty() {
            HeldRoots::One([export.root_owner(value)])
        } else {
            HeldRoots::Many(export.roots(value).into_boxed_slice())
        };
        Ok(Self { export, roots })
    }

    /// The values the collector must keep alive while the export is held: the exporter and
    /// the objects of a Python exporter's export.
    pub fn roots(&self) -> &[Value] {
        match &self.roots {
            HeldRoots::One(roots) => roots,
            HeldRoots::Many(roots) => roots,
        }
    }

    /// The export's address, length, element format and layout.
    pub fn parts(&self) -> RawParts<'_> {
        self.export.raw_parts()
    }

    /// Bytes this export owns outside the heap (its layout vectors and root list).
    pub fn external_bytes(&self) -> usize {
        let roots = match &self.roots {
            HeldRoots::One(_) => 0,
            HeldRoots::Many(roots) => roots.len() * size_of::<Value>(),
        };
        self.export.external_bytes() + roots
    }

    /// Ends the export: the export count drops and a Python exporter's `__release_buffer__`
    /// runs (an exception it raises stays pending).
    pub fn release(self, rt: &mut Rt) {
        self.export.release(rt);
    }
}

/// The export counter of a memoryview value, made on its first use.
///
/// Acquisitions counted here (the C API's `PyObject_GetBuffer`) refuse `release()` as views
/// of the memoryview do. The view owns it; it is valid while the view lives. `None` for
/// other values.
pub fn memoryview_exports(view: &Value) -> Option<*const ExportCounter> {
    native::get::<MemoryView>(view).map(|view| Rc::as_ptr(view.exports()))
}

/// The [`RawParts`] of a memoryview value; `None` for other values and released views.
pub fn raw_parts(view: &Value) -> Option<RawParts<'_>> {
    let view = native::get::<MemoryView>(view)?;
    (!view.released.get()).then(|| view.export.raw_parts())
}

/// A live, writable, one-dimensional view within a counted native allocation. Traced
/// word operations can alias its bytes with the owner's, but not with object metadata.
/// Recheck after calls that can release the view.
pub fn counted_view<'a>(rt: &Rt, value: &'a Value) -> Option<RawParts<'a>> {
    let view = native::get::<MemoryView>(value)?;
    if view.released.get() || view.export.readonly { return None; }
    let parts = view.export.raw_parts();
    if parts.shape.len() != 1 || parts.strides != [parts.itemsize as isize] { return None; }
    // SAFETY: the live view roots and pins its owner. No Python runs and neither
    // span is dereferenced here. Check containment even for an exporter with a
    // distinct visible object, rather than inferring provenance from the owner.
    let owner = unsafe { counted_contiguous(rt, view.owner.get(), BufferFlags::SIMPLE) }?;
    let offset = parts.buf.addr().checked_sub(owner.buf.addr())?;
    (offset.checked_add(parts.len)? <= owner.len).then_some(parts)
}
