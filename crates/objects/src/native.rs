//! Typed, inline native payloads with GC tracing and deterministic resource destruction.

use core::any::TypeId;
use core::cell::Cell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};

use abi::{GcHeader, ObjKind, RootRange, Value};
use gc::{EphemeronOps, Liveness, Tracer};

use crate::{ErrArg, Exc, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type};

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

    /// For a [`Self::WEAK_KEYS`] payload: reports the value of every entry whose key
    /// `liveness` reports live and whose value it does not report live yet.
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
}

struct Operations {
    type_id: TypeId,
    trace: unsafe fn(*const u8, &mut Tracer),
    release: unsafe fn(*mut u8),
    /// The collector's weak-key operations of a [`NativeObject::WEAK_KEYS`] payload.
    weak_keys: Option<&'static EphemeronOps>,
}

struct For<T>(PhantomData<T>);

impl<T: NativeObject> For<T> {
    const EPHEMERONS: EphemeronOps = EphemeronOps {
        trace: trace_live_entries::<T>,
        sweep: sweep_dead_entries::<T>,
    };

    const OPERATIONS: Operations = Operations {
        type_id: TypeId::of::<T>(),
        trace: trace_payload::<T>,
        release: release_payload::<T>,
        weak_keys: if T::WEAK_KEYS { Some(&Self::EPHEMERONS) } else { None },
    };
}

/// The payload of the native object `object`.
///
/// # Safety
/// `object` is a live `Native` whose published operations belong to its payload type.
unsafe fn payload_of<T>(object: NonNull<GcHeader>) -> *const T {
    // SAFETY: caller contract; the header is the first field of `Native`.
    unsafe { object.cast::<Native>().as_ref() }.payload().cast::<T>()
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

unsafe fn trace_payload<T: NativeObject>(payload: *const u8, tracer: &mut Tracer) {
    // SAFETY: the operation table belongs to the fully initialized inline T.
    unsafe { &*payload.cast::<T>() }.trace(tracer);
}

unsafe fn release_payload<T: NativeObject>(payload: *mut u8) {
    // SAFETY: the collector drops this initialized inline T exactly once.
    unsafe { ptr::drop_in_place(payload.cast::<T>()) };
}

/// Shared header for every native payload; the first payload word points to static operations.
#[repr(C)]
pub struct Native {
    header: GcHeader,
    operations: Cell<*const Operations>,
    payload_offset: Cell<usize>,
    content_size: Cell<usize>,
    external: Cell<usize>,
}

impl Native {
    /// The Rust payload's identity, or `None` before its operations were published.
    #[inline]
    pub fn payload_type(&self) -> Option<TypeId> {
        // SAFETY: a non-null operations pointer names the initialized payload's static table.
        unsafe { self.operations.get().as_ref() }.map(|ops| ops.type_id)
    }

    #[inline]
    const fn payload(&self) -> *mut u8 {
        ptr::from_ref(self)
            .cast_mut()
            .cast::<u8>()
            .wrapping_add(self.payload_offset.get())
    }
}

// SAFETY: header-first C layout with zero-valid cells; the operations pointer is published
// only after T is initialized. Its callbacks trace all payload edges and destroy only T.
unsafe impl HeapObject for Native {
    const KIND: ObjKind = ObjKind::Native;
    const OWNS_EXTERNAL: bool = true;

    fn trace(&self, tracer: &mut Tracer) {
        let operations = self.operations.get();
        if !operations.is_null() {
            // SAFETY: a non-null operations table identifies an initialized inline payload.
            unsafe { ((*operations).trace)(self.payload(), tracer) };
            // SAFETY: as above; the table is static.
            if let Some(ops) = unsafe { (*operations).weak_keys } {
                tracer.ephemerons(NonNull::from(&self.header), ops);
            }
        }
    }

    fn size(&self) -> usize {
        self.content_size.get().max(size_of::<Self>())
    }

    unsafe fn release(&self) -> usize {
        let operations = self.operations.get();
        if !operations.is_null() {
            // SAFETY: the collector calls this once; NativeObject's destructor contract applies.
            unsafe { ((*operations).release)(self.payload()) };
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

/// [`alloc`] for a payload whose every edge is a `Value` held inline in `value`: the
/// conservative native-stack scan sees those edges while `value` lives, so no edge buffer is
/// linked (a short-lived iterator over a collection allocates at the rate it is stepped).
///
/// # Safety
/// `value.trace` reports only `Value`s stored directly in `value`, none held in Rust-owned
/// containers (heap memory the collector does not scan).
pub unsafe fn alloc_direct<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    alloc_payload(rt, ty, value)
}

/// The payload of `value`, an object already known to hold an initialized `T`, without
/// [`get`]'s family and payload-type checks (a compiled trace guarded the object's type).
///
/// # Safety
/// `value` is a live `Native` whose published payload is a `T`, for example an object of a
/// type that only [`alloc`] of `T` instantiates. The borrow cannot outlive the rooted `value`.
#[inline(always)]
pub unsafe fn get_unchecked<T: NativeObject>(value: &Value) -> &T {
    if const { align_of::<T>() <= align_of::<Native>() } {
        // SAFETY: Native's size is a multiple of its alignment, so alloc_payload
        // needs no padding before this T. The caller guarantees a live Native
        // with an initialized T, and keeps its Value rooted for this borrow.
        return unsafe { &*value.as_ptr::<Native>().add(1).cast::<T>() };
    }
    // SAFETY: caller contract; a heap value's address is its header, never null.
    unsafe { &*payload_of::<T>(NonNull::new_unchecked(value.as_ptr::<GcHeader>())) }
}

/// The allocation and publication step of [`alloc`], called only while `value`'s edges are
/// rooted there.
#[inline]
fn alloc_payload<T: NativeObject>(rt: &mut Rt, ty: Gc<Type>, value: T) -> PyResult<Value> {
    let Some(size) = size_of::<Native>()
        .checked_add(align_of::<T>() - 1)
        .and_then(|size| size.checked_add(size_of::<T>()))
    else {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    // SAFETY: the four `Native` fields are cleared below and the payload written before
    // anything can allocate; until then only this frame refers to the object.
    let object = unsafe { rt.alloc_uninit::<Native>(ty, size)? };
    let base = object.as_ptr().cast::<u8>();
    // SAFETY: the content holds the whole `Native`; zero is a valid value of its cells.
    unsafe {
        base.add(size_of::<GcHeader>())
            .write_bytes(0, size_of::<Native>() - size_of::<GcHeader>());
    }
    let address = base.addr() + size_of::<Native>();
    let offset = address.next_multiple_of(align_of::<T>()) - base.addr();
    object.content_size.set(size);
    object.payload_offset.set(offset);
    let external = value.external_bytes();
    // SAFETY: allocation includes enough alignment padding and space for T, and its
    // trailing fields start after the full content size, not inside the payload.
    unsafe { base.add(offset).cast::<T>().write(value) };
    object.operations.set(&For::<T>::OPERATIONS);
    object.external.set(external);
    rt.barrier(object);
    if external != 0 {
        rt.heap_mut().note_external_alloc(external);
    }
    Ok(object.value(rt))
}

fn typed<T: NativeObject>(value: &Value) -> Option<Gc<Native>> {
    let object = Gc::<Native>::downcast(*value)?;
    (object.payload_type() == Some(TypeId::of::<T>())).then_some(object)
}

/// Returns an inline T only when the storage family and Rust payload type both match.
///
/// The borrow is tied to the caller's rooted Value, as with tuple/bytes borrowed views.
pub fn get<T: NativeObject>(value: &Value) -> Option<&T> {
    let object = typed::<T>(value)?;
    // SAFETY: type identity matched and payload_offset accounts for T's alignment; the
    // returned borrow cannot outlive the caller's rooted Value.
    Some(unsafe { &*object.payload().cast::<T>() })
}

/// The object of `owner` when its initialized payload holds the `len` bytes at `field`, for a
/// store into that field to name the owner its write barrier needs (`vm::binding::Slot`).
pub fn holder(owner: &Value, field: *const u8, len: usize) -> Option<NonNull<GcHeader>> {
    let object = Gc::<Native>::downcast(*owner)?;
    if object.operations.get().is_null() {
        return None;
    }
    let start = object.payload().addr();
    let end = object.as_ptr().addr().checked_add(object.content_size.get())?;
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
    let Some(object) = typed::<T>(owner) else {
        return false;
    };
    // SAFETY: typed matched T, and NativeObject's size query cannot allocate or run Python.
    let current = unsafe { &*object.payload().cast::<T>() }.external_bytes();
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
