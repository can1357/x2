//! Typed, inline native payloads with GC tracing and deterministic resource destruction.

use core::any::TypeId;
use core::cell::Cell;
use core::marker::PhantomData;
use core::mem::{MaybeUninit, offset_of};
use core::ptr::{self, NonNull};

use abi::{GcHeader, ObjKind, RootRange, Value};
use gc::{EphemeronOps, Liveness, Tracer};

use crate::layout::Fields;
use crate::{Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};

/// A native payload whose Python references and resource destruction obey the collector.
///
/// # Safety
/// `trace` reports every GC edge, including edges in Rust-owned containers, without running
/// Python or allocating on the GC heap. Destruction may free only owned Rust/native
/// resources: it must not allocate, run Python, or dereference another GC object (sweep
/// order is unspecified). `external_bytes` is a nonallocating query that cannot collect or
/// run Python. Mutating a GC edge requires `rt.barrier_object(object_of(owner))`.
pub unsafe trait NativeObject: 'static {
    /// Reports the payload's outgoing GC edges.
    fn trace(&self, _tracer: &mut Tracer) {}

    /// Whether the payload holds weak-key entries (a JS `WeakMap`): `trace` leaves their
    /// keys and values out, and the collector settles them with
    /// [`Self::trace_live_entries`] and [`Self::sweep_dead_entries`] once marking drains
    /// (see [`gc::EphemeronOps`]). Every store of an entry runs the owner's barrier.
    const WEAK_KEYS: bool = false;

    /// For a [`Self::WEAK_KEYS`] payload: passes its entries to [`Tracer::ephemeron`] (all
    /// of them, or in a minor collection at least those with a young key or value), once
    /// per collection.
    fn trace_live_entries(&self, _liveness: &Liveness<'_>, _tracer: &mut Tracer) {}

    /// For a [`Self::WEAK_KEYS`] payload: drops every entry whose key `liveness` reports
    /// dead, without reading the dead key's object.
    fn sweep_dead_entries(&self, _liveness: &Liveness<'_>) {}

    /// Rust-owned bytes to charge to the heap; excludes this inline payload itself.
    ///
    /// This query must not allocate, collect, or run Python. Call `sync_external` after
    /// changing the owned memory, including on error paths, after releasing mutable borrows.
    fn external_bytes(&self) -> usize {
        0
    }

    /// How a payload of this type enters a heap image (ADR 0213); by default it does not,
    /// and an image of a heap holding one is refused.
    const IMAGE: NativeImage = NativeImage::Refuse;
}

/// How the payload of a native object enters a heap image (ADR 0213).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NativeImage {
    /// It cannot: it owns Rust or system resources (memory, descriptors, threads).
    Refuse,
    /// Its bytes are its whole state: `Value`s it traces, immediates and plain numbers, no
    /// pointer to memory outside the heap and none into the executable.
    Plain,
}

struct Operations {
    type_id: TypeId,
    /// Bytes reserved before trailing fields, the same for every instance of T.
    content_size: usize,
    payload_align: usize,
    trace: unsafe fn(NonNull<GcHeader>, &mut Tracer),
    release: unsafe fn(NonNull<GcHeader>),
    /// The collector's weak-key operations of a [`NativeObject::WEAK_KEYS`] payload.
    weak_keys: Option<&'static EphemeronOps>,
    /// [`NativeObject::IMAGE`].
    image: NativeImage,
}

struct For<T>(PhantomData<T>);

impl<T: NativeObject> For<T> {
    const EPHEMERONS: EphemeronOps = EphemeronOps {
        trace: trace_live_entries::<T>,
        sweep: sweep_dead_entries::<T>,
    };

    const OPERATIONS: Operations = Operations {
        type_id: TypeId::of::<T>(),
        content_size: size_of::<Native>() + size_of::<T>() + alignment_slack(align_of::<T>()),
        payload_align: align_of::<T>(),
        trace: trace_payload::<T>,
        release: release_payload::<T>,
        weak_keys: if T::WEAK_KEYS { Some(&Self::EPHEMERONS) } else { None },
        image: T::IMAGE,
    };
}

/// A Native base and its end are aligned to `align_of::<Native>()`. Only a more
/// strictly aligned payload needs room to adjust its start inside the allocation.
const fn alignment_slack(align: usize) -> usize {
    align.saturating_sub(align_of::<Native>())
}

#[inline]
fn payload_at(base: *mut Native, align: usize) -> *mut u8 {
    let start = base.wrapping_add(1).cast::<u8>();
    if align <= align_of::<Native>() { start } else { start.wrapping_add(start.align_offset(align)) }
}

/// The payload of the native object `object`.
///
/// # Safety
/// `object` is a live `Native` whose published operations belong to its payload type.
unsafe fn payload_of<T>(object: NonNull<GcHeader>) -> *mut T {
    payload_at(object.cast::<Native>().as_ptr(), align_of::<T>()).cast()
}

unsafe fn trace_live_entries<T: NativeObject>(
    object: NonNull<GcHeader>,
    liveness: &Liveness<'_>,
    tracer: &mut Tracer,
) {
    // SAFETY: the collector passes back the owner `Native::trace` reported with these
    // operations, so its payload is an initialized T.
    unsafe { &*payload_of::<T>(object) }.trace_live_entries(liveness, tracer);
}

unsafe fn sweep_dead_entries<T: NativeObject>(object: NonNull<GcHeader>, liveness: &Liveness<'_>) {
    // SAFETY: as in `trace_live_entries`.
    unsafe { &*payload_of::<T>(object) }.sweep_dead_entries(liveness);
}

unsafe fn trace_payload<T: NativeObject>(object: NonNull<GcHeader>, tracer: &mut Tracer) {
    // SAFETY: the operation table belongs to the fully initialized inline T.
    unsafe { &*payload_of::<T>(object) }.trace(tracer);
}

unsafe fn release_payload<T: NativeObject>(object: NonNull<GcHeader>) {
    // SAFETY: the collector drops this initialized inline T exactly once.
    unsafe { ptr::drop_in_place(payload_of::<T>(object)) };
}

/// Shared header for every native payload; the first payload word points to static operations.
#[repr(C)]
pub struct Native {
    header: GcHeader,
    operations: Cell<*const Operations>,
    external: Cell<usize>,
}

impl Native {
    /// Byte offset of the immutable operations pointer, guarded by compiled native payload accesses.
    pub const OPERATIONS_OFFSET: usize = offset_of!(Self, operations);
    /// Byte offset, in the static operations table [`Self::OPERATIONS_OFFSET`] points to, of
    /// the payload's content size (a `usize`: the bytes before its trailing fields), for
    /// machine code locating a native subclass instance's fields.
    pub const CONTENT_SIZE_OFFSET: usize = offset_of!(Operations, content_size);

    /// Identity of this allocation's static operation table; zero before publication.
    pub fn operations_address(&self) -> usize {
        self.operations.get().addr()
    }

    /// How the payload enters a heap image; `None` before its operations were published.
    pub fn image(&self) -> Option<NativeImage> {
        // SAFETY: a non-null operations pointer names the initialized payload's static table.
        unsafe { self.operations.get().as_ref() }.map(|ops| ops.image)
    }

    /// Borrows this object's inline payload when its published type is `T`.
    #[inline]
    pub fn downcast_ref<T: NativeObject>(&self) -> Option<&T> {
        if self.payload_type() != Some(TypeId::of::<T>()) {
            return None;
        }
        // SAFETY: `payload_type()` matched `T`, so an initialized `T` lies at `payload_at`.
        Some(unsafe { &*payload_at(ptr::from_ref(self).cast_mut(), align_of::<T>()).cast::<T>() })
    }

    /// The Rust payload's identity, or `None` before its operations were published.
    #[inline]
    pub fn payload_type(&self) -> Option<TypeId> {
        // SAFETY: a non-null operations pointer names the initialized payload's static table.
        unsafe { self.operations.get().as_ref() }.map(|ops| ops.type_id)
    }
}

// SAFETY: header-first C layout with zero-valid cells; the operations pointer is published
// only after T is initialized. Its callbacks trace all payload edges and destroy only T.
unsafe impl HeapObject for Native {
    const KIND: ObjKind = ObjKind::Native;
    const OWNS_EXTERNAL: bool = true;
    const PARALLEL_TRACE: bool = false;

    fn trace(&self, tracer: &mut Tracer) {
        let operations = self.operations.get();
        if !operations.is_null() {
            // SAFETY: a non-null operations table identifies an initialized inline payload.
            unsafe { ((*operations).trace)(NonNull::from(&self.header), tracer) };
            // SAFETY: as above; the table is static.
            if let Some(ops) = unsafe { (*operations).weak_keys } {
                tracer.ephemerons(NonNull::from(&self.header), ops);
            }
        }
    }

    #[inline]
    fn size(&self) -> usize {
        // SAFETY: a non-null operations pointer is the initialized payload's static table.
        unsafe { self.operations.get().as_ref() }.map_or(size_of::<Self>(), |ops| ops.content_size)
    }

    unsafe fn release(&self) -> usize {
        let operations = self.operations.get();
        if !operations.is_null() {
            // SAFETY: the collector calls this once; NativeObject's destructor contract applies.
            unsafe { ((*operations).release)(NonNull::from(&self.header)) };
        }
        self.external.get()
    }
}

/// Registers the shared Native family once, before any native payload is allocated.
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Native>();
}

/// Instance layout for a native type, optionally with trailing slots or a dict field.
pub const fn layout(fields: u16) -> InstanceLayout {
    InstanceLayout {
        fields,
        basic_size: size_of::<Native>() as u32,
        ..InstanceLayout::family(ObjKind::Native)
    }
}

/// Payload edges [`alloc`] roots from a buffer on the native stack; more go to a vector.
const INLINE_EDGES: usize = 8;

thread_local! {
    /// The tracer [`alloc`] collects a payload's edges with, kept with its capacity so that
    /// rooting them allocates nothing.
    static EDGES: Cell<Tracer> = const { Cell::new(Tracer::new()) };
}

/// Allocates T inline, rooting even references hidden in its Rust-owned containers.
pub fn alloc<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    let mut inline = [MaybeUninit::<Value>::uninit(); INLINE_EDGES];
    let mut spilled = Vec::new();
    let count = EDGES.with(|edges| {
        let mut tracer = edges.take();
        value.trace(&mut tracer);
        let mut count = 0;
        while let Some(object) = tracer.pop() {
            // SAFETY: NativeObject::trace reports only complete, live GC objects.
            let edge = unsafe { rt.box_object(object) };
            match inline.get_mut(count) {
                Some(slot) => {
                    slot.write(edge);
                }
                None => spilled.push(edge),
            }
            count += 1;
        }
        edges.set(tracer);
        count
    });
    // The range covers only the slots written above.
    let mut roots = RootRange::new(inline.as_ptr().cast::<Value>(), count.min(INLINE_EDGES));
    let mut more = RootRange::new(spilled.as_ptr(), spilled.len());
    // SAFETY: both nodes and their never-resized value buffers stay in place until unlink.
    unsafe {
        rt.th.link_roots(&raw mut roots);
        rt.th.link_roots(&raw mut more);
    }
    let result = alloc_payload(rt, ty, value);
    // SAFETY: the ranges were linked above and no early return bypasses this unlink.
    unsafe {
        rt.th.unlink_roots(&raw mut more);
        rt.th.unlink_roots(&raw mut roots);
    }
    result
}

/// [`alloc`] for a payload whose every edge is a `Value` held inline in `value`.
///
/// The conservative native-stack scan sees those edges while `value` lives, so no edge
/// buffer is linked (a short-lived iterator over a collection allocates at the rate it is
/// stepped).
///
/// # Safety
/// `value.trace` reports only `Value`s stored directly in `value`, none held in Rust-owned
/// containers (heap memory the collector does not scan).
#[inline]
pub unsafe fn alloc_direct<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    alloc_payload(rt, ty, value)
}

/// [`alloc_direct`] of a payload `init` writes where it stays: one too large to build and
/// move, or one that points into itself.
///
/// # Safety
/// As for [`alloc_direct`]. `init` fully initializes the `T` at the address it is given, to a
/// payload without external bytes, and neither allocates on the GC heap nor runs Python.
#[inline]
pub unsafe fn alloc_direct_in_place<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, init: impl FnOnce(*mut T)) -> PyResult<Value> {
    // SAFETY: only this frame refers to the object until all its fields are initialized
    // below. No allocating operation intervenes.
    let object = unsafe { rt.alloc_uninit::<Native>(ty, For::<T>::OPERATIONS.content_size)? };
    let base = object.as_ptr();
    // SAFETY: as in `write_payload`, with `init` writing the payload in its place.
    unsafe {
        let payload = payload_at(base, align_of::<T>()).cast::<T>();
        init(payload);
        debug_assert_eq!((*payload).external_bytes(), 0);
        (&raw mut (*base).external).write(Cell::new(0));
        (&raw mut (*base).operations).write(Cell::new(&For::<T>::OPERATIONS));
    }
    rt.barrier(object);
    Ok(object.value(rt))
}

/// Allocates a native payload whose only resources are inline data and traced heap edges.
///
/// # Safety
/// Edges must be stored inline, as for [`alloc_direct`]. Skipping destruction must remain
/// valid for the payload throughout its lifetime.
#[inline]
pub unsafe fn alloc_unreleased_direct<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    debug_assert_eq!(value.external_bytes(), 0);
    // SAFETY: the caller guarantees that both the current and all later payloads need no release.
    let object = unsafe { rt.alloc_unreleased::<Native>(ty, For::<T>::OPERATIONS.content_size)? };
    Ok(write_payload(rt, object, value, 0))
}

/// Allocates and publishes a complete inline native payload without pre-clearing it.
///
/// # Safety
/// Edges must be stored inline, as for [`alloc_direct`]. Skipping destruction must remain
/// valid for the payload throughout its lifetime.
#[inline]
pub unsafe fn alloc_uninit_unreleased_direct<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    debug_assert_eq!(value.external_bytes(), 0);
    // SAFETY: the next step writes the complete payload the native walker reads, then
    // publishes its operations table. No observer or safepoint intervenes.
    let object = unsafe { rt.alloc_uninit_unreleased::<Native>(ty, For::<T>::OPERATIONS.content_size)? };
    Ok(write_payload(rt, object, value, 0))
}

/// The operation table word for a fully initialized compiled allocation of `T`.
#[inline]
pub fn operations_word<T: NativeObject>() -> usize {
    ptr::from_ref(&For::<T>::OPERATIONS).addr()
}

/// The payload of `value`, an object already known to hold an initialized `T`, without
/// [`get`]'s family and payload-type checks (a compiled trace guarded the object's type).
///
/// # Safety
/// `value` is a live `Native` whose published payload is a `T`, for example an object of a
/// type that only [`alloc`] of `T` instantiates. The borrow cannot outlive the rooted `value`.
#[inline(always)]
pub unsafe fn get_unchecked<T: NativeObject>(value: &Value) -> &T {
    // SAFETY: the caller guarantees a live Native holding an initialized T. The
    // payload follows Native directly unless T needs stricter alignment.
    unsafe { &*payload_at(value.as_ptr::<Native>(), align_of::<T>()).cast::<T>() }
}

/// The allocation and publication step of [`alloc`], called only while `value`'s edges are
/// rooted there.
#[inline]
fn alloc_payload<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    let external = value.external_bytes();
    // SAFETY: only this frame refers to the object until all its fields are initialized
    // below. No allocating operation intervenes.
    let object = unsafe { rt.alloc_uninit::<Native>(ty, For::<T>::OPERATIONS.content_size)? };
    Ok(write_payload(rt, object, value, external))
}

#[inline(always)]
fn write_payload<T: NativeObject>(rt: &mut Rt, object: Gc<Native>, value: T, external: usize) -> Value {
    let base = object.as_ptr();
    // SAFETY: the allocation includes Native and enough room for an aligned T. Write
    // through raw pointers until every field is initialized, publishing the table last.
    unsafe {
        payload_at(base, align_of::<T>()).cast::<T>().write(value);
        (&raw mut (*base).external).write(Cell::new(external));
        (&raw mut (*base).operations).write(Cell::new(&For::<T>::OPERATIONS));
    }
    rt.barrier(object);
    if external != 0 {
        rt.heap_mut().note_external_alloc(external);
    }
    object.value(rt)
}

fn typed<T: NativeObject>(value: Value) -> Option<Gc<Native>> {
    let object = Gc::<Native>::downcast(value)?;
    (object.payload_type() == Some(TypeId::of::<T>())).then_some(object)
}

/// Returns an inline T only when the storage family and Rust payload type both match.
///
/// The borrow is tied to the caller's rooted Value, as with tuple/bytes borrowed views.
pub fn get<T: NativeObject>(value: &Value) -> Option<&T> {
    typed::<T>(*value)?;
    // SAFETY: the storage family and payload type matched above.
    Some(unsafe { get_unchecked::<T>(value) })
}

/// Trailing field `index` of the native object `object` (§4.4), found from its payload's
/// static content size without the family dispatch of [`crate::Rt::fields`]; `UNBOUND` past
/// its type's fields. The JS own-property lookups of native receivers read their dict here.
#[inline]
pub fn field(object: Gc<Native>, index: usize) -> Value {
    // SAFETY: the content size is `size`'s, the live object's; its fields follow it.
    let fields = unsafe { Fields::at(object.header_ptr(), object.size()) };
    if index < fields.len() { fields.get(index) } else { Value::UNBOUND }
}

/// The object of `owner` when its initialized payload holds the `len` bytes at `field`, for a
/// store into that field to name the owner its write barrier needs (`vm::binding::Slot`).
pub fn holder(owner: &Value, field: *const u8, len: usize) -> Option<NonNull<GcHeader>> {
    let object = Gc::<Native>::downcast(*owner)?;
    // SAFETY: a non-null table describes the initialized payload.
    let ops = unsafe { object.operations.get().as_ref() }?;
    let start = payload_at(object.as_ptr(), ops.payload_align).addr();
    let size = ops.content_size - size_of::<Native>() - alignment_slack(ops.payload_align);
    let end = start.checked_add(size)?;
    let address = field.addr();
    (address >= start && address.checked_add(len)? <= end).then(|| NonNull::from(&object.header))
}

/// Updates owned-memory accounting without allocating, collecting, or running Python.
///
/// Call after any owned-memory change, including before error returns, after dropping
/// interior-mutability guards and before another operation may allocate. Growth is charged
/// to the next allocation's collection budget; shrinkage removes the live-byte charge.
/// Returns false only for a non-Native value or a different/uninitialized payload type.
pub fn sync_external<T: NativeObject>(rt: &mut Rt, owner: &Value) -> bool {
    let Some(object) = typed::<T>(*owner) else {
        return false;
    };
    // SAFETY: typed matched T, and NativeObject's size query cannot allocate or run Python.
    let current = unsafe { get_unchecked::<T>(owner) }.external_bytes();
    let previous = object.external.get();
    if current == previous {
        return true;
    }
    if current > previous {
        rt.heap_mut().note_external_alloc(current - previous);
    } else {
        rt.heap_mut().note_external_free(previous - current);
    }
    object.external.set(current);
    true
}
