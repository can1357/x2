//! Object layout support: declaring a heap object, allocating it, converting between
//! [`Value`] and a typed pointer, storing values behind the write barrier, and the
//! out-of-line buffers containers own.
//!
//! A type implementer writes:
//!
//! ```text
//! #[repr(C)]
//! pub struct List { header: GcHeader, pub len: Cell<usize>, pub cap: Cell<usize>, pub items: Cell<*mut Value> }
//! unsafe impl HeapObject for List { const KIND: ObjKind = ObjKind::List; fn trace(…) { … } }
//! rt.register_kind::<List>();                                  // once, in `list::init`
//! let list: Gc<List> = rt.alloc(rt.ty(BuiltinType::List), size_of::<List>())?;
//! let value = list.value(rt);                                  // tagged `List`, or `Obj` for a subclass
//! let again = Gc::<List>::downcast(value).expect("a list");    // storage check, subclasses included
//! ```
//!
//! **Fields.** Instances of a class whose type declares fields (its `__dict__`, `__slots__`
//! members, or the fixed members of struct-like builtins such as `property`) carry them as
//! `Value`s right after the family's own content, at `round_up(content size, 8)`. The
//! allocator sizes and initialises them (to `Value::UNBOUND`), the generic trace function
//! reports them, and [`Fields`] reads and writes them. A family therefore never needs to know
//! whether its object is an instance of a subclass.
//!
//! **Zeroed means traceable.** Allocation returns zeroed content. Zero bits read as the
//! float `0.0`, which the tracer ignores, so a half-initialised object is always safe to
//! trace, even in stress mode.

use core::alloc::Layout;
use core::cell::Cell;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::{Deref, Range};
use core::ptr::{self, NonNull};
use core::slice;
use std::alloc;

use abi::{GcHeader, Kind, ObjKind, OpaqueType, Value};
use gc::{Heap, KindOps, TraceMode, Tracer};

use crate::error::{ErrArg, Exc, PyResult};
use crate::instance::Instance;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{Type, TypeFlags};

/// A heap object family's storage struct.
///
/// # Safety
/// The implementer guarantees that the struct is `#[repr(C)]` with a [`GcHeader`] as its
/// first field; that the all-zero bit pattern is a valid value of it (allocation returns
/// zeroed memory, and the collector may trace an object before its constructor finishes);
/// that [`HeapObject::trace`] reports every `Value` and object pointer it holds, including
/// those in owned buffers; and that [`HeapObject::size`] returns exactly the content size
/// the object was allocated with.
pub unsafe trait HeapObject: Sized {
    /// The storage family, written into the header at allocation.
    const KIND: ObjKind;

    /// True if the object owns memory outside the heap, freed by [`HeapObject::release`].
    const OWNS_EXTERNAL: bool = false;

    /// True if [`Self::trace`] is pure read-only and safe to run concurrently on stop-the-world
    /// parallel marking worker threads (no TLS, no C API hooks, no mutable side state).
    const PARALLEL_TRACE: bool = true;

    /// Reports every outgoing reference held by the content (not the header's type, not
    /// the trailing fields). Must not allocate, write, or run Python code.
    fn trace(&self, _tracer: &mut Tracer) {}

    /// Traces content and trailing fields together when their bounds are cached in the
    /// object. Returns `false` without tracing anything if the bounds are not cached.
    /// Only called outside the cyclic-garbage census, which needs type-specific hooks.
    fn trace_cached_fields(&self, _tracer: &mut Tracer) -> bool {
        false
    }

    /// Size of the content in bytes, header included and fields excluded: the `size`
    /// passed to [`Rt::alloc`]. Variable-size families compute it from their length.
    fn size(&self) -> usize {
        size_of::<Self>()
    }

    /// Bytes of content after the trailing fields, for a family whose objects do not all
    /// have the same members (a `function`'s tail).
    fn tail_size(&self) -> usize {
        0
    }

    /// Frees the out-of-line memory of a dying object and returns how many bytes that was.
    ///
    /// # Safety
    /// Called once, by the collector, on an unreachable object; other heap objects may
    /// already be gone, so it reads only `self` and its own buffers.
    unsafe fn release(&self) -> usize {
        0
    }
}

/// A typed pointer to a live heap object of family `T`.
///
/// Copyable, like `Value`, and kept alive the same way: by being on the native stack, in a
/// register, or in a traced field (rule G1). It dereferences to `&T`; families keep their
/// mutable state in `Cell`s and [`ValueCell`]s, so shared references are all anyone holds.
#[repr(transparent)]
pub struct Gc<T>(NonNull<T>);

impl<T> Clone for Gc<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Gc<T> {}

impl<T> PartialEq for Gc<T> {
    /// Identity.
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T> Eq for Gc<T> {}

impl<T> Hash for Gc<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl<T> fmt::Debug for Gc<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Gc({:p})", self.0)
    }
}

impl<T: HeapObject> Deref for Gc<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: a `Gc<T>` only exists for a live object of family `T` (constructor
        // contracts), and families mutate only through cells, so shared access is sound.
        unsafe { self.0.as_ref() }
    }
}

impl<T: HeapObject> Gc<T> {
    /// A typed pointer to `object`.
    ///
    /// # Safety
    /// `object` is a live heap object whose family is `T::KIND`.
    #[inline(always)]
    pub const unsafe fn from_header(object: NonNull<GcHeader>) -> Self {
        Self(object.cast())
    }

    /// The object behind `value` if its storage family is `T`, whatever its exact type:
    /// `downcast::<List>` accepts a list and an instance of a list subclass.
    #[inline(always)]
    pub fn downcast(value: Value) -> Option<Self> {
        let tag = T::KIND.exact_value_kind();
        if !matches!(tag, Kind::Obj) && value.is_kind(tag) {
            // SAFETY: a dedicated tag always points at a live object of its family (V2).
            return Some(unsafe { Self::from_header(heap_object(value)) });
        }
        if !value.is_obj() {
            return None;
        }
        // SAFETY: `Obj` is a heap tag.
        let object = unsafe { heap_object(value) };
        // SAFETY: a heap value points at a live, initialised object.
        let family = unsafe { object.as_ref() }.kind();
        // SAFETY: the family matches.
        (family == T::KIND).then(|| unsafe { Self::from_header(object) })
    }

    /// The object behind `value` if its type is exactly the builtin with a dedicated value
    /// tag (`str`, `list`, `dict`, `tuple`, big `int`, `function`): one compare (V2).
    ///
    /// Using it for a family without a dedicated tag is a compile error.
    #[inline(always)]
    pub fn exact(value: Value) -> Option<Self> {
        const {
            assert!(
                !matches!(T::KIND.exact_value_kind(), Kind::Obj),
                "this family has no dedicated value tag; use Rt::is_exact"
            );
        }
        if !value.is_kind(T::KIND.exact_value_kind()) {
            return None;
        }
        // SAFETY: the dedicated tag guarantees a live object of family `T` (V2).
        Some(unsafe { Self::from_header(heap_object(value)) })
    }

    /// The boxed value of this object, tagged as exact when its type is the builtin that has
    /// a dedicated tag and `Obj` otherwise.
    #[inline]
    pub fn value(self, rt: &Rt) -> Value {
        Value::heap(value_tag(rt, T::KIND, self.header().ty()), self.as_ptr())
    }

    /// The raw object pointer.
    #[inline(always)]
    pub const fn as_ptr(self) -> *mut T {
        self.0.as_ptr()
    }

    /// The object as an untyped heap pointer, for the collector and the barrier.
    #[inline(always)]
    pub const fn header_ptr(self) -> NonNull<GcHeader> {
        self.0.cast()
    }

    /// The object's header.
    #[inline(always)]
    pub const fn header(&self) -> &GcHeader {
        // SAFETY: every heap object starts with an initialised header; nothing but the
        // collector and `__class__` assignment writes it.
        unsafe { self.0.cast::<GcHeader>().as_ref() }
    }

    /// The object's Python type.
    #[inline(always)]
    pub fn ty(self) -> Gc<Type> {
        header_type(self.header_ptr())
    }

    /// The object's trailing fields (see the module docs); empty for most objects.
    #[inline]
    pub fn fields(self) -> Fields {
        // SAFETY: `self` is live and `size()` is its content size (trait contract).
        unsafe { Fields::at(self.header_ptr(), (*self).size()) }
    }

    /// `__class__` assignment: makes `ty` the object's type, behind the barrier.
    ///
    /// # Safety
    /// `ty`'s instance layout (family, field count, dict field) equals the current type's;
    /// no reference to the header is live.
    pub unsafe fn set_ty(self, rt: &Rt, ty: Gc<Type>) {
        rt.barrier(self);
        // SAFETY: the caller guarantees no other reference to the header exists.
        unsafe { (*self.header_ptr().as_ptr()).set_ty(ty.as_ptr().cast()) };
    }
}

/// The heap object behind `value`, if it is a heap value.
#[inline(always)]
pub fn object_of(value: Value) -> Option<NonNull<GcHeader>> {
    // SAFETY: checked to be a heap value.
    value.is_heap().then(|| unsafe { heap_object(value) })
}

/// The object pointer of a heap value.
///
/// # Safety
/// `value.is_heap()`.
#[inline(always)]
unsafe fn heap_object(value: Value) -> NonNull<GcHeader> {
    debug_assert!(value.is_heap(), "not a heap value: {value:?}");
    // SAFETY: heap values hold non-null object addresses (V1, V7).
    unsafe { NonNull::new_unchecked(value.as_ptr::<GcHeader>()) }
}

/// Copies `count` bytes between non-overlapping ranges.
///
/// Copies the runtime makes are mostly short (string pieces, small lists and tuples, the
/// pieces of a JS `RegExp` replacement), so up to 128 bytes are moved with a few possibly
/// overlapping fixed-size loads and stores instead of a `memcpy` call.
///
/// # Safety
/// `source..source + count` is readable, `target..target + count` writable, and they do not
/// overlap.
#[inline(always)]
pub unsafe fn copy_bytes(source: *const u8, target: *mut u8, count: usize) {
    /// Copies the first and the last `N * size_of::<T>()` bytes; together they cover
    /// `count` bytes when `N * size_of::<T>() <= count <= 2 * N * size_of::<T>()`.
    ///
    /// # Safety
    /// As for `copy_bytes`, with `count` in that range.
    #[inline(always)]
    unsafe fn ends<T: Copy, const N: usize>(source: *const u8, target: *mut u8, count: usize) {
        let tail = count - N * size_of::<T>();
        // SAFETY: both blocks lie within the caller's ranges; both are read before either
        // is written, so the overlap between them is harmless.
        unsafe {
            let head = source.cast::<[T; N]>().read_unaligned();
            let last = source.add(tail).cast::<[T; N]>().read_unaligned();
            target.cast::<[T; N]>().write_unaligned(head);
            target.add(tail).cast::<[T; N]>().write_unaligned(last);
        }
    }
    // SAFETY: each arm stays within `count` bytes of both ranges.
    unsafe {
        match count {
            0 => {}
            1 => target.write(source.read()),
            2..=3 => ends::<u16, 1>(source, target, count),
            4..=7 => ends::<u32, 1>(source, target, count),
            8..=15 => ends::<u64, 1>(source, target, count),
            16..=31 => ends::<u128, 1>(source, target, count),
            32..=63 => ends::<u128, 2>(source, target, count),
            64..=128 => ends::<u128, 4>(source, target, count),
            _ => ptr::copy_nonoverlapping(source, target, count),
        }
    }
}

/// Compares two byte ranges of the same `count`; short ones (most strings compared as dict
/// keys or against one-character constants) with a few fixed-size loads instead of `memcmp`.
/// Long ranges at the same address are equal without reading them: strings that share their
/// units (slices and prefixes of one text, compared by `startsWith` or as keys) often are.
///
/// # Safety
/// Both ranges are readable for `count` bytes.
#[inline(always)]
pub(crate) unsafe fn equal_bytes(a: *const u8, b: *const u8, count: usize) -> bool {
    /// Compares the first and the last `size_of::<T>()` bytes, which cover `count` when
    /// `size_of::<T>() <= count <= 2 * size_of::<T>()`.
    ///
    /// # Safety
    /// As for `equal_bytes`, with `count` in that range.
    #[inline(always)]
    unsafe fn ends<T: Copy + PartialEq>(a: *const u8, b: *const u8, count: usize) -> bool {
        let tail = count - size_of::<T>();
        // SAFETY: both loads of each range lie within its `count` bytes.
        unsafe {
            a.cast::<T>().read_unaligned() == b.cast::<T>().read_unaligned()
                && a.add(tail).cast::<T>().read_unaligned()
                    == b.add(tail).cast::<T>().read_unaligned()
        }
    }
    // SAFETY: each arm stays within `count` bytes of both ranges.
    unsafe {
        match count {
            0 => true,
            1 => a.read() == b.read(),
            2..=3 => ends::<u16>(a, b, count),
            4..=7 => ends::<u32>(a, b, count),
            8..=15 => ends::<u64>(a, b, count),
            16..=32 => ends::<u128>(a, b, count),
            _ => ptr::eq(a, b) || slice::from_raw_parts(a, count) == slice::from_raw_parts(b, count),
        }
    }
}

/// Copies `count` values between non-overlapping ranges; up to 16 values move with a few
/// fixed-size loads and stores instead of a `memcpy` call.
///
/// Storing values into a heap object needs the owner's barrier afterwards.
///
/// # Safety
/// `source` is readable and `target` writable for `count` values, and the ranges do not
/// overlap.
#[inline(always)]
pub unsafe fn copy_values(source: *const Value, target: *mut Value, count: usize) {
    // SAFETY: forwarded caller contract.
    unsafe { copy_bytes(source.cast(), target.cast(), count * size_of::<Value>()) };
}

/// The storage family of `value`'s object, if it is a heap value.
#[inline]
pub fn family_of(value: Value) -> Option<ObjKind> {
    // SAFETY: a heap value points at a live object with an initialised header.
    object_of(value).map(|object| unsafe { object.as_ref() }.kind())
}

/// The type stored in `object`'s header.
#[inline(always)]
pub(crate) fn header_type(object: NonNull<GcHeader>) -> Gc<Type> {
    // SAFETY: `object` is live; every object's type is set at allocation (bootstrap fixes
    // `type`'s own header before its next allocation) and is a live `Type`.
    unsafe {
        let ty = object.as_ref().ty();
        debug_assert!(!ty.is_null(), "object without a type");
        Gc::from_header(NonNull::new_unchecked(ty.cast::<GcHeader>()))
    }
}

/// The value tag for an object of `family` whose type is `ty` (V2).
#[inline(always)]
fn value_tag(rt: &Rt, family: ObjKind, ty: *mut OpaqueType) -> Kind {
    match BuiltinType::exact_for_family(family) {
        Some(id) if rt.ty(id).as_ptr().cast::<OpaqueType>() == ty => family.exact_value_kind(),
        _ => Kind::Obj,
    }
}

/// One `Value` stored inside a heap object, read freely and written behind the barrier.
#[repr(transparent)]
pub struct ValueCell(Cell<Value>);

impl ValueCell {
    /// A cell holding `value`.
    pub const fn new(value: Value) -> Self {
        Self(Cell::new(value))
    }

    /// The stored value.
    #[inline(always)]
    pub const fn get(&self) -> Value {
        self.0.get()
    }

    /// Stores `value` into this cell of `owner`, running the write barrier on `owner` (G3).
    #[inline(always)]
    pub fn set<T: HeapObject>(&self, rt: &Rt, owner: Gc<T>, value: Value) {
        rt.barrier(owner);
        self.0.set(value);
    }

    /// Stores an immediate (int, float, bool, `None`, a special); no barrier is needed
    /// because no heap edge is created.
    #[inline(always)]
    pub fn set_immediate(&self, value: Value) {
        debug_assert!(!value.is_heap(), "heap values need the barrier: use set");
        self.0.set(value);
    }
}

impl fmt::Debug for ValueCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

/// The trailing `Value` fields of one object (see the module docs).
///
/// Holds the owner pointer, so it keeps the owner alive like a `Gc` does. The fields sit
/// inside the owner's own allocation, never in a resizable buffer, so a `Fields` stays
/// valid across allocation and Python calls (G2 does not apply).
#[derive(Clone, Copy, Debug)]
pub struct Fields {
    owner: NonNull<GcHeader>,
    start: NonNull<Value>,
    len: usize,
}

impl Fields {
    /// The fields of `owner`, whose content is `content_size` bytes.
    ///
    /// # Safety
    /// `owner` is live and `content_size` is its content size.
    #[inline]
    pub(crate) unsafe fn at(owner: NonNull<GcHeader>, content_size: usize) -> Self {
        // SAFETY: the caller guarantees a live owner; the fields start inside its slot.
        let start = unsafe { owner.byte_add(fields_offset(content_size)) }.cast::<Value>();
        // SAFETY: the owner's type pointer is either null (only `type` itself, during its
        // own allocation) or a live type object.
        let ty = unsafe { owner.as_ref() }.ty().cast::<Type>();
        let len = if ty.is_null() {
            0
        } else {
            // SAFETY: a non-null owner type pointer refers to a live type object.
            crate::instance::trailing_fields(unsafe { (*ty).layout() })
        };
        Self { owner, start, len }
    }

    /// `len` fields of `owner` starting at `start`.
    ///
    /// # Safety
    /// `owner` is live and `start` addresses its `len` trailing fields.
    #[inline(always)]
    pub(crate) const unsafe fn from_parts(owner: NonNull<GcHeader>, start: NonNull<Value>, len: usize) -> Self {
        Self { owner, start, len }
    }

    /// Number of fields.
    #[inline(always)]
    pub const fn len(self) -> usize {
        self.len
    }

    /// True when the object has no fields.
    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Field `index`; panics when out of range.
    #[inline]
    pub fn get(self, index: usize) -> Value {
        assert!(index < self.len, "field {index} out of range");
        // SAFETY: in range of the fields the owner was allocated with.
        unsafe { self.start.add(index).read() }
    }

    /// Stores `value` into field `index` behind the barrier; panics when out of range.
    #[inline]
    pub fn set(self, rt: &Rt, index: usize, value: Value) {
        assert!(index < self.len, "field {index} out of range");
        if value.is_heap() {
            rt.barrier_object(self.owner);
        }
        // SAFETY: in range; fields are only accessed through raw reads and writes.
        unsafe { self.start.add(index).write(value) };
    }

    /// Reports every trailing field to the collector.
    fn trace(self, tracer: &mut Tracer) {
        // SAFETY: the owner is live; its trailing fields are initialized at allocation.
        tracer.values(unsafe { slice::from_raw_parts(self.start.as_ptr(), self.len) });
    }

    /// The owning object.
    #[inline(always)]
    pub const fn owner(self) -> NonNull<GcHeader> {
        self.owner
    }

    /// Field 0; the others follow it.
    #[inline(always)]
    pub const fn as_ptr(self) -> NonNull<Value> {
        self.start
    }
}

/// `UNBOUND` fields for [`Rt::alloc_uninit_fields`] to copy into a new object: a copy of
/// constant length compiles to inline loads and stores, where a fill loop (or an array
/// store) becomes a call to the platform's pattern fill.
static UNBOUND_FIELDS: [Value; 16] = [Value::UNBOUND; 16];

/// Byte offset of the fields of an object whose content is `content_size` bytes.
#[inline(always)]
pub const fn fields_offset(content_size: usize) -> usize {
    content_size.next_multiple_of(size_of::<Value>())
}

/// Total allocation size for `content_size` bytes of content plus `fields` fields.
#[inline]
fn object_size(content_size: usize, fields: usize) -> Option<usize> {
    content_size
        .checked_next_multiple_of(size_of::<Value>())?
        .checked_add(fields.checked_mul(size_of::<Value>())?)
}

/// The collector's trace entry for family `T`: content, then trailing fields.
unsafe fn trace_object<T: HeapObject>(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: the collector passes live objects of the registered family `T::KIND`.
    let this = unsafe { object.cast::<T>().as_ref() };
    if tracer.mode() == TraceMode::Census {
        this.trace(tracer);
        // SAFETY: as above; this family's `size` is the object's content size.
        unsafe { trace_census_fields(object, this.size(), tracer) };
    } else if !this.trace_cached_fields(tracer) {
        this.trace(tracer);
        // SAFETY: as above.
        unsafe { Fields::at(object, this.size()) }.trace(tracer);
    }
}

/// Reports trailing fields for the cyclic-garbage census, honoring the type's hook.
///
/// # Safety
/// `object` is live with `content` bytes before its trailing fields.
#[cold]
#[inline(never)]
unsafe fn trace_census_fields(object: NonNull<GcHeader>, content: usize, tracer: &mut Tracer) {
    // SAFETY: the caller guarantees a live object and the correct content size.
    let fields = unsafe { Fields::at(object, content) };
    // SAFETY: the live object's type is either null or a live type object.
    let ty = unsafe { object.as_ref().ty().cast::<Type>().as_ref() };
    if let Some(hook) = ty.and_then(|ty| ty.census_fields.get()) {
        hook(fields, tracer);
    } else {
        fields.trace(tracer);
    }
}

/// The collector's size entry for family `T`: content plus trailing fields.
unsafe fn size_object<T: HeapObject>(object: NonNull<GcHeader>) -> usize {
    // SAFETY: the collector passes live objects of the registered family.
    let this = unsafe { object.cast::<T>().as_ref() };
    let content = this.size();
    // SAFETY: as above.
    let fields = unsafe { Fields::at(object, content) }.len();
    fields_offset(content) + fields * size_of::<Value>() + this.tail_size()
}

/// The collector's release entry for family `T`.
unsafe fn release_object<T: HeapObject>(object: NonNull<GcHeader>) -> usize {
    // SAFETY: the collector calls this once on a dying object of family `T`.
    unsafe { object.cast::<T>().as_ref().release() }
}

/// The tail-size entry for family `T`: what follows the fields.
unsafe fn tail_size<T: HeapObject>(object: NonNull<GcHeader>) -> usize {
    // SAFETY: called on live objects of family `T` only.
    unsafe { object.cast::<T>().as_ref() }.tail_size()
}

/// The content-size entry for family `T`, used to find the fields of untyped objects.
unsafe fn content_size<T: HeapObject>(object: NonNull<GcHeader>) -> usize {
    // SAFETY: called on live objects of family `T` only.
    unsafe { object.cast::<T>().as_ref() }.size()
}

impl Rt {
    /// Registers family `T` with the collector; each module does this in its `init` before
    /// allocating any object of the family.
    pub fn register_kind<T: HeapObject>(&mut self) {
        let ops = KindOps {
            trace: Some(trace_object::<T>),
            size: size_object::<T>,
            release: if T::OWNS_EXTERNAL {
                Some(release_object::<T>)
            } else {
                None
            },
        };
        self.shared.get_mut().heap.register_kind(T::KIND, ops);
        self.shared
            .get_mut()
            .heap
            .set_kind_parallel_safe(T::KIND, T::PARALLEL_TRACE);
        self.shared.get_mut().content_sizes[T::KIND as usize] = Some(content_size::<T>);
        self.shared.get_mut().tail_sizes[T::KIND as usize] = Some(tail_size::<T>);
    }

    /// Allocates an object of family `T` and Python type `ty`: `size` bytes of zeroed content
    /// (header included, at least `size_of::<T>()`), followed by `ty`'s fields set to
    /// `Value::UNBOUND`. Registers the object for finalization when `ty` has `__del__`
    /// ([`crate::finalize`]). May collect; raises `MemoryError` when the heap is exhausted.
    #[inline]
    pub fn alloc<T: HeapObject>(&mut self, ty: Gc<Type>, size: usize) -> PyResult<Gc<T>> {
        // A type without trailing fields or `__del__` (every exact builtin: list, tuple,
        // dict, iterators, functions, …): the object is `size` bytes, usually the caller's
        // constant, so the heap's size class and payload clearing fold at compile time.
        if crate::instance::trailing_fields(ty.layout()) == 0
            && !ty.has_flags(TypeFlags::HAS_FINALIZER)
        {
            debug_assert!(
                size >= size_of::<T>() && ty.layout().kind == Some(T::KIND),
                "{:?} instances are not {:?}",
                ty.layout().kind,
                T::KIND
            );
            let object = self.alloc_object(T::KIND, ty.as_ptr().cast(), size)?;
            // SAFETY: freshly allocated with family `T::KIND`.
            return Ok(unsafe { Gc::from_header(object) });
        }
        self.alloc_with_fields(ty, size)
    }

    /// [`Rt::alloc`] of a type with trailing fields or a finalizer, out of line.
    #[inline(never)]
    fn alloc_with_fields<T: HeapObject>(&mut self, ty: Gc<Type>, size: usize) -> PyResult<Gc<T>> {
        let total = self.object_total::<T>(ty, size)?;
        let object = self.alloc_object(T::KIND, ty.as_ptr().cast(), total)?;
        Ok(self.finish_object(ty, object, size, true))
    }

    /// [`Rt::alloc`] without clearing the content: only the header and the trailing fields
    /// (`UNBOUND`) are written.
    ///
    /// # Safety
    /// Before the next call that can allocate, collect or verify, the caller initialises
    /// every byte of the content that `T`'s trace and size functions read (an all-zero
    /// pattern where it has nothing better), and until then the object is reachable from
    /// nothing traced except native locals.
    #[inline(always)]
    pub unsafe fn alloc_uninit<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        // As in `alloc`: without trailing fields or `__del__` the size stays the caller's
        // constant, so the size class folds.
        if crate::instance::trailing_fields(ty.layout()) == 0
            && !ty.has_flags(TypeFlags::HAS_FINALIZER)
        {
            // SAFETY: forwarded caller contract; there are no fields to initialise.
            let object = unsafe {
                self.shared
                    .get_mut()
                    .heap
                    .alloc_uninit(T::KIND, ty.as_ptr().cast(), size)
            };
            let Ok(object) = object else {
                return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
            };
            // SAFETY: freshly allocated with family `T::KIND`.
            return Ok(unsafe { Gc::from_header(object) });
        }
        // SAFETY: forwarded caller contract.
        unsafe { self.alloc_uninit_with_fields(ty, size) }
    }

    /// [`Rt::alloc_uninit`] of a type the caller knows to have `FIELDS` trailing fields and no
    /// `__del__` (an exact builtin with a `__dict__` field, such as `function`): with a
    /// constant `size` the total, its size class and the field stores fold at compile time.
    ///
    /// # Safety
    /// As [`Rt::alloc_uninit`].
    #[inline(always)]
    pub unsafe fn alloc_uninit_fields<T: HeapObject, const FIELDS: usize>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        debug_assert!(
            crate::instance::trailing_fields(ty.layout()) == FIELDS
                && !ty.has_flags(TypeFlags::HAS_FINALIZER)
                && ty.layout().kind == Some(T::KIND),
            "not a {FIELDS}-field type without a finalizer"
        );
        let Some(total) = object_size(size, FIELDS) else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        // SAFETY: forwarded caller contract; the fields are initialised below.
        let object = unsafe {
            self.shared
                .get_mut()
                .heap
                .alloc_uninit(T::KIND, ty.as_ptr().cast(), total)
        };
        let Ok(object) = object else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        // SAFETY: the object was just allocated with room for `FIELDS` values there.
        let start = unsafe { object.byte_add(fields_offset(size)) }.cast::<Value>();
        if FIELDS <= UNBOUND_FIELDS.len() {
            // SAFETY: as above; the source is a static of at least `FIELDS` values.
            unsafe { ptr::copy_nonoverlapping(UNBOUND_FIELDS.as_ptr(), start.as_ptr(), FIELDS) };
        } else {
            for index in 0..FIELDS {
                // SAFETY: as above.
                unsafe { start.add(index).write(Value::UNBOUND) };
            }
        }
        // SAFETY: freshly allocated with family `T::KIND`.
        Ok(unsafe { Gc::from_header(object) })
    }

    /// Allocates an exact-builtin, immutable, fieldless leaf object (`NO_FIELDS`, no release
    /// function, permanent rooted `ty`) in `Space::Noscan`.
    ///
    /// # Safety
    /// As [`Self::alloc_uninit`]; additionally `ty` must be a permanently rooted exact builtin
    /// type with zero trailing fields and no finalizer, and the object must never acquire
    /// outgoing heap edges or external memory requiring a release callback.
    #[inline(always)]
    pub unsafe fn alloc_uninit_noscan<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        debug_assert!(
            crate::instance::trailing_fields(ty.layout()) == 0
                && !ty.has_flags(TypeFlags::HAS_FINALIZER)
                && ty.layout().kind == Some(T::KIND)
                && !T::OWNS_EXTERNAL,
            "not a fieldless exact builtin noscan leaf"
        );
        // SAFETY: forwarded caller contract.
        let object = unsafe {
            self.shared
                .get_mut()
                .heap
                .alloc_noscan_uninit(T::KIND, ty.as_ptr().cast(), size)
        };
        let Ok(object) = object else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        // SAFETY: freshly allocated with family `T::KIND`.
        Ok(unsafe { Gc::from_header(object) })
    }

    /// [`Rt::alloc_uninit`] of a type with trailing fields or a finalizer, out of line.
    ///
    /// # Safety
    /// As [`Rt::alloc_uninit`].
    #[inline(never)]
    unsafe fn alloc_uninit_with_fields<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        let total = self.object_total::<T>(ty, size)?;
        // SAFETY: forwarded caller contract; the fields are initialised below.
        let object = unsafe {
            self.shared
                .get_mut()
                .heap
                .alloc_uninit(T::KIND, ty.as_ptr().cast(), total)
        };
        let Ok(object) = object else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        Ok(self.finish_object(ty, object, size, true))
    }

    /// [`Rt::alloc`] for a family with a release function that this object never needs: the
    /// sweep frees it without calling `T::release` (`gc::Heap::alloc_unreleased`).
    ///
    /// # Safety
    /// Until the object dies, nothing gives it memory `T::release` would have to free.
    #[inline(always)]
    pub unsafe fn alloc_unreleased<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        let total = self.object_total::<T>(ty, size)?;
        // SAFETY: forwarded caller contract.
        let object = unsafe {
            self.shared
                .get_mut()
                .heap
                .alloc_unreleased(T::KIND, ty.as_ptr().cast(), total)
        };
        let Ok(object) = object else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        Ok(self.finish_object(ty, object, size, true))
    }

    /// Allocates uninitialized content that needs no release, initializing trailing fields.
    ///
    /// # Safety
    /// The caller initializes every content byte the tracer, finalizer, verifier or heap
    /// walker reads before the next allocation, safepoint or other heap observation.
    /// No later payload state may require its family's release callback.
    #[inline]
    pub unsafe fn alloc_uninit_unreleased<T: HeapObject>(
        &mut self, ty: Gc<Type>, size: usize,
    ) -> PyResult<Gc<T>> {
        if crate::instance::trailing_fields(ty.layout()) == 0
            && !ty.has_flags(TypeFlags::HAS_FINALIZER)
        {
            // SAFETY: forwarded caller contract; there are no trailing fields.
            let object = unsafe {
                self.shared.get_mut().heap.alloc_uninit_unreleased(T::KIND, ty.as_ptr().cast(), size)
            };
            let Ok(object) = object else { return Err(self.raise(Exc::MemoryError, ErrArg::Empty)); };
            // SAFETY: freshly allocated with family `T::KIND`.
            return Ok(unsafe { Gc::from_header(object) });
        }
        let total = self.object_total::<T>(ty, size)?;
        // SAFETY: forwarded caller contract; trailing fields are initialized below.
        let object = unsafe {
            self.shared.get_mut().heap.alloc_uninit_unreleased(T::KIND, ty.as_ptr().cast(), total)
        };
        let Ok(object) = object else { return Err(self.raise(Exc::MemoryError, ErrArg::Empty)); };
        Ok(self.finish_object(ty, object, size, true))
    }

    /// [`Rt::alloc_uninit`] that leaves the object unregistered for finalization even when
    /// `ty` has `__del__`: for a native type whose own `__del__` the caller knows has nothing
    /// to do for this instance (vm's `async for` step awaitable, awaited at once, whose
    /// `__del__` only warns about one never awaited).
    ///
    /// # Safety
    /// As [`Rt::alloc_uninit`].
    #[inline(always)]
    pub unsafe fn alloc_uninit_unfinalized<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        size: usize,
    ) -> PyResult<Gc<T>> {
        let total = self.object_total::<T>(ty, size)?;
        // SAFETY: forwarded caller contract; the fields are initialised below.
        let object = unsafe {
            self.shared
                .get_mut()
                .heap
                .alloc_uninit(T::KIND, ty.as_ptr().cast(), total)
        };
        let Ok(object) = object else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        Ok(self.finish_object(ty, object, size, false))
    }

    /// The total allocation size of a `T` with `size` content bytes and `ty`'s fields.
    #[inline(always)]
    fn object_total<T: HeapObject>(&mut self, ty: Gc<Type>, size: usize) -> PyResult<usize> {
        debug_assert!(
            size >= size_of::<T>(),
            "content smaller than the family struct"
        );
        debug_assert!(
            ty.layout().kind == Some(T::KIND),
            "{:?} instances are not {:?}",
            ty.layout().kind,
            T::KIND
        );
        match object_size(size, crate::instance::trailing_fields(ty.layout())) {
            Some(total) => Ok(total),
            None => Err(self.raise(Exc::MemoryError, ErrArg::Empty)),
        }
    }

    /// Writes `ty`'s trailing fields of a fresh object and, with `register`, registers it for
    /// finalization.
    #[inline(always)]
    fn finish_object<T: HeapObject>(
        &mut self,
        ty: Gc<Type>,
        object: NonNull<GcHeader>,
        size: usize,
        register: bool,
    ) -> Gc<T> {
        let fields = crate::instance::trailing_fields(ty.layout());
        if fields != 0 {
            // SAFETY: the object was just allocated with room for `fields` values there.
            let start = unsafe { object.byte_add(fields_offset(size)) }.cast::<Value>();
            for index in 0..fields {
                // Volatile stores keep this short loop (a `__dict__` field and a few slots)
                // from becoming a `memset_pattern16` library call.
                // SAFETY: as above.
                unsafe { start.add(index).write_volatile(Value::UNBOUND) };
            }
        }
        if register && ty.has_flags(TypeFlags::HAS_FINALIZER) {
            self.shared.get_mut().heap.register_finalizer(object);
        }
        // SAFETY: freshly allocated with family `T::KIND`.
        unsafe { Gc::from_header(object) }
    }

    /// Allocates `size` raw bytes with a header naming `family` and `ty`; the bootstrap path
    /// for `type` itself, whose type does not exist yet.
    #[inline(always)]
    pub(crate) fn alloc_object(
        &mut self,
        family: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> PyResult<NonNull<GcHeader>> {
        if let Ok(object) = self.shared.get_mut().heap.alloc(family, ty, size) {
            return Ok(object);
        }
        Err(self.raise(Exc::MemoryError, ErrArg::Empty))
    }

    /// The boxed value of an untyped heap object, tagged by the same rule as [`Gc::value`].
    ///
    /// # Safety
    /// `object` is a live heap object.
    pub unsafe fn box_object(&self, object: NonNull<GcHeader>) -> Value {
        // SAFETY: the caller guarantees a live object.
        let header = unsafe { object.as_ref() };
        Value::heap(value_tag(self, header.kind(), header.ty()), object.as_ptr())
    }

    /// The trailing fields of the object behind `value`; `None` for immediates.
    #[inline]
    pub fn fields(&self, value: Value) -> Option<Fields> {
        self.shared().fields(value)
    }

    /// Write barrier for a store into `owner` (G3); see [`ValueCell::set`].
    #[inline(always)]
    pub fn barrier<T>(&self, owner: Gc<T>) {
        self.barrier_object(owner.0.cast());
    }

    /// Records new heap edges in the specified logical slots of a list or hash table.
    /// Replacing the backing storage requires [`Rt::barrier`] instead.
    #[inline]
    pub fn barrier_range<T>(&self, owner: Gc<T>, extent: usize, slots: Range<usize>) {
        // SAFETY: Gc points at the live owner. Callers use the visitor's logical slot numbers.
        unsafe {
            self.shared
                .get()
                .heap
                .barrier_range(owner.0.cast(), extent, slots);
        }
    }

    /// Records writes to logical list or dict slots with the owner's inline card-cache check.
    #[inline(always)]
    pub(crate) fn barrier_cached<T>(
        &self,
        owner: Gc<T>,
        extent: usize,
        slots: Range<usize>,
    ) {
        // SAFETY: the owner is live, and the slots belong to its visitor.
        unsafe { Heap::barrier_cached_for(owner.0.cast(), extent, slots, || self.heap()) };
    }

    /// Whether an indexed leaf store of this value must call the barrier before a safepoint.
    #[inline(always)]
    pub fn needs_indexed_barrier<T>(&self, owner: Gc<T>, index: usize, value: Value) -> bool {
        // SAFETY: `owner` is live; this lookup does not allocate or call guest code.
        value.is_heap()
            && unsafe { Heap::needs_indexed_barrier(owner.0.cast(), index, || self.heap()) }
    }

    /// Write barrier for a store into an untyped owner.
    #[inline(always)]
    pub fn barrier_object(&self, owner: NonNull<GcHeader>) {
        // SAFETY: `owner` is a live object of this runtime. The heap lookup cannot allocate.
        unsafe { Heap::barrier_for(owner, || self.heap()) };
    }

    /// Allocates a garbage-collected buffer of `cap` uninitialised elements (a heap object of
    /// `ObjKind::Buffer`). The owner reports it from its trace function with
    /// `Tracer::buffer` and runs the barrier after publishing it; there is no free: the
    /// buffer dies when no owner reports it any more. May collect.
    pub fn heap_buffer<E: Copy>(&mut self, cap: usize) -> PyResult<NonNull<E>> {
        let Some(bytes) = cap
            .checked_mul(size_of::<E>())
            .filter(|&n| isize::try_from(n).is_ok())
        else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        match self.shared.get_mut().heap.alloc_buffer(bytes) {
            Ok(buffer) => Ok(buffer.cast()),
            Err(_) => Err(self.raise(Exc::MemoryError, ErrArg::Empty)),
        }
    }

    /// [`Rt::heap_buffer`] for storage expected to keep growing: a large one reserves room to
    /// grow in place for longer ([`gc::Heap::alloc_growable_buffer`]). May collect.
    pub fn growable_heap_buffer<E: Copy>(&mut self, cap: usize) -> PyResult<NonNull<E>> {
        let Some(bytes) = cap
            .checked_mul(size_of::<E>())
            .filter(|&n| isize::try_from(n).is_ok())
        else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        match self.shared.get_mut().heap.alloc_growable_buffer(bytes) {
            Ok(buffer) => Ok(buffer.cast()),
            Err(_) => Err(self.raise(Exc::MemoryError, ErrArg::Empty)),
        }
    }

    /// Grows `buffer` (from [`Rt::heap_buffer`] or [`Rt::growable_heap_buffer`]) to `new_cap`
    /// elements where it is, without collecting, moving or copying it: whether it did
    /// ([`gc::Heap::try_grow_buffer`]). Every pointer into it stays valid.
    pub fn try_grow_heap_buffer<E: Copy>(&mut self, buffer: NonNull<E>, new_cap: usize) -> bool {
        new_cap
            .checked_mul(size_of::<E>())
            .filter(|&n| isize::try_from(n).is_ok())
            .is_some_and(|bytes| self.shared.get_mut().heap.try_grow_buffer(buffer.cast(), bytes))
    }

    /// A new garbage-collected buffer of `new_cap` elements holding the first
    /// `min(used, new_cap)` elements of `buffer`; the old buffer is left to the collector.
    /// May collect.
    ///
    /// # Safety
    /// `buffer` came from [`Rt::heap_buffer`] or this function, holds at least `used`
    /// initialised elements, and is still reported by its owner.
    pub unsafe fn resize_heap_buffer<E: Copy>(
        &mut self,
        buffer: NonNull<E>,
        used: usize,
        new_cap: usize,
    ) -> PyResult<NonNull<E>> {
        let Some(bytes) = new_cap
            .checked_mul(size_of::<E>())
            .filter(|&n| isize::try_from(n).is_ok())
        else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        let used_bytes = used.min(new_cap) * size_of::<E>();
        // SAFETY: forwarded caller contract.
        match unsafe {
            self.shared
                .get_mut()
                .heap
                .resize_buffer(buffer.cast(), used_bytes, bytes)
        } {
            Ok(buffer) => Ok(buffer.cast()),
            Err(_) => Err(self.raise(Exc::MemoryError, ErrArg::Empty)),
        }
    }

    /// Allocates an out-of-line buffer of `cap` uninitialised elements, charged to the
    /// collection budget. A zero-byte request returns a dangling, non-null pointer.
    pub fn buffer_alloc<E: Copy>(&mut self, cap: usize) -> PyResult<NonNull<E>> {
        let Ok(layout) = Layout::array::<E>(cap) else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        if layout.size() == 0 {
            return Ok(NonNull::dangling());
        }
        // SAFETY: the layout has a nonzero size.
        let Some(buffer) = NonNull::new(unsafe { alloc::alloc(layout) }) else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        self.shared
            .get_mut()
            .heap
            .note_external_alloc(layout.size());
        Ok(buffer.cast())
    }

    /// Resizes a buffer from [`Rt::buffer_alloc`] to `new_cap` elements, keeping the first
    /// `min(old_cap, new_cap)`. On failure the old buffer is untouched and `MemoryError` is
    /// raised. Every pointer into the old buffer is dead afterwards (G2).
    ///
    /// # Safety
    /// `buffer` came from this runtime's buffer functions with capacity `old_cap`.
    pub unsafe fn buffer_resize<E: Copy>(
        &mut self,
        buffer: NonNull<E>,
        old_cap: usize,
        new_cap: usize,
    ) -> PyResult<NonNull<E>> {
        let Ok(new_layout) = Layout::array::<E>(new_cap) else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        let old_bytes = size_of::<E>() * old_cap;
        if old_bytes == 0 {
            return self.buffer_alloc(new_cap);
        }
        if new_layout.size() == 0 {
            // SAFETY: forwarded caller contract.
            unsafe { self.buffer_free(buffer, old_cap) };
            return Ok(NonNull::dangling());
        }
        // SAFETY: `buffer` was allocated with this alignment and `old_bytes` (caller
        // contract), and the new size is nonzero and fits `isize` (checked by `Layout`).
        let grown = unsafe {
            let old_layout = Layout::from_size_align_unchecked(old_bytes, align_of::<E>());
            alloc::realloc(buffer.as_ptr().cast(), old_layout, new_layout.size())
        };
        let Some(grown) = NonNull::new(grown) else {
            return Err(self.raise(Exc::MemoryError, ErrArg::Empty));
        };
        self.shared.get_mut().heap.note_external_free(old_bytes);
        self.shared
            .get_mut()
            .heap
            .note_external_alloc(new_layout.size());
        Ok(grown.cast())
    }

    /// Frees a buffer a live object stops using (for example `list.clear()`).
    ///
    /// # Safety
    /// `buffer` came from this runtime's buffer functions with capacity `cap` and is not
    /// used afterwards.
    pub unsafe fn buffer_free<E: Copy>(&mut self, buffer: NonNull<E>, cap: usize) {
        // SAFETY: forwarded caller contract.
        let bytes = unsafe { release_buffer(buffer, cap) };
        self.shared.get_mut().heap.note_external_free(bytes);
    }
}

/// Frees a buffer from [`Rt::buffer_alloc`] inside a [`HeapObject::release`] and returns its
/// size in bytes, which `release` passes back to the collector.
///
/// # Safety
/// `buffer` came from the runtime's buffer functions with capacity `cap` and is not used
/// afterwards.
pub unsafe fn release_buffer<E: Copy>(buffer: NonNull<E>, cap: usize) -> usize {
    let bytes = size_of::<E>() * cap;
    if bytes != 0 {
        // SAFETY: allocated by `buffer_alloc`/`buffer_resize` with exactly this layout.
        unsafe {
            alloc::dealloc(
                buffer.as_ptr().cast(),
                Layout::from_size_align_unchecked(bytes, align_of::<E>()),
            );
        }
    }
    bytes
}

impl crate::runtime::RtShared {
    /// The trailing fields of the object behind `value`; `None` for immediates.
    #[inline]
    pub fn fields(&self, value: Value) -> Option<Fields> {
        let object = object_of(value)?;
        // SAFETY: a heap value points at a live object.
        let family = unsafe { object.as_ref() }.kind();
        if family == ObjKind::Instance {
            // Native library state lives in instance fields: skip the table's indirect call.
            // SAFETY: the family tag says the live object is an `Instance`.
            let size = unsafe { object.cast::<Instance>().as_ref() }.size();
            // SAFETY: `size` is the instance's content size.
            return Some(unsafe { Fields::at(object, size) });
        }
        let size = self.content_sizes[family as usize]?;
        // SAFETY: `size` is the registered content-size function of the object's family.
        Some(unsafe { Fields::at(object, size(object)) })
    }
}
