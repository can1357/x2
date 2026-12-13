//! Object allocation and the collector-facing object API of `objimpl.h` (contract §4.6, §9, §11).
//!
//! The head blocks of the OBJ allocator domain, `PyObject_Init`/`_PyObject_New*`, the GC
//! allocation and tracking functions, `PyType_GenericAlloc`/`PyType_GenericNew`, finalizers
//! called from deallocators, weak-reference helpers, and `PyGC_*`.
//!
//! A `PyObject_Malloc` block is a head tagged RAW followed by the requested bytes; it counts as
//! external heap memory. `PyObject_Init` turns it into a C-primary object whose kind is chosen
//! by the best builtin base of its type (`Native` over `object`, `Float`/`Complex`/`Tuple` for C
//! subtypes of those builtins, `Type` for metatypes), `NATIVE` when the C type adds fields.
//! `PyType_GenericAlloc` makes the same C-primary blocks for those kinds and, for C subtypes of
//! the other builtin families (list, dict, str, bytes, exceptions, …), the x2 object itself
//! through the builtin base's `__new__`, handing out its mirror.

use core::ffi::{c_int, c_void};
use core::ptr::null_mut;
use std::io::Write as _;

use abi::{ObjKind, RootRange, Value};
use objects::{
    BuiltinType, CObject, ErrArg, Exc, Gc, Name, PyResult, Rt, Type, TypeFlags, call, mro, typeops,
};

use crate::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, _Py_TPFLAGS_STATIC_BUILTIN, Py_TPFLAGS_HAVE_GC,
    Py_TPFLAGS_TYPE_SUBCLASS, Py_ssize_t, PyObject, PyTypeObject, PyVarObject, gcvisitobjects_t,
};
use crate::mirror::{
    self, HEAD_SIZE, HEAD_TAG_FREED, HEAD_TAG_OBJECT, HEAD_TAG_RAW, MirrorFlags, MirrorHead,
    MirrorKind,
};
use crate::{CallScope, mem, pins, refcnt};

/// `PyErr_BadInternalCall()` of `_PyObject_GC_NewVar` (CPython 3.15.2 reports its source line).
const GC_BAD_CALL: &str = "Python/gc.c:2056: bad argument to internal function";
/// `PyErr_BadInternalCall()` of `PyObject_ClearWeakRefs`.
const WEAKREF_BAD_CALL: &str = "Objects/weakrefobject.c:1044: bad argument to internal function";

/// Binds the allocator configuration to a new C API interpreter: `PYTHONMALLOC` debug hooks
/// and an empty `PyTraceMalloc_Track` table.
pub(crate) fn init() {
    mem::configure_from_env();
    crate::tracemalloc::reset();
}

// ---- the OBJ domain's default allocator: head blocks ----------------------------------------

/// The head of a raw allocation; the requested extent remains until the object binds.
const fn raw_head(class: u8, size: usize) -> MirrorHead {
    MirrorHead {
        value: Value::from_bits(size as u64),
        pins: null_mut(),
        link: u32::MAX,
        track: u32::MAX,
        kind: MirrorKind::Raw,
        reserved: class,
        flags: 0,
        tag: HEAD_TAG_RAW,
    }
}

/// A RAW head block with `size` usable bytes (zeroed when asked), or NULL.
unsafe fn new_block(size: usize, zeroed: bool) -> *mut c_void {
    if size > isize::MAX as usize - HEAD_SIZE - 15 {
        return null_mut();
    }
    let total = size.max(1) + HEAD_SIZE;
    // SAFETY: the OBJ domain is used on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: after init; the block cache counts the external bytes itself.
    let (block, class) = unsafe { mirror::block_alloc(rt, total, zeroed) };
    if block.is_null() {
        return null_mut();
    }
    let head = block.cast::<MirrorHead>();
    // SAFETY: blocks are 16-byte aligned and this one holds the head.
    unsafe { head.write(raw_head(class, size)) };
    mirror::object(head).cast()
}

/// The tag of the head before an OBJ-domain pointer.
const unsafe fn tag_of(ptr: *mut c_void) -> u32 {
    // SAFETY: OBJ-domain pointers follow a head whose last word is its tag (caller contract);
    // foreign pointers are read unaligned so that the tag test can reject them.
    unsafe { ptr.cast::<u8>().sub(4).cast::<u32>().read_unaligned() }
}

/// The OBJ domain's malloc: a RAW head block.
///
/// # Safety
/// Called through the allocator table on the interpreter thread after init.
pub(crate) unsafe extern "C" fn obj_malloc(_ctx: *mut c_void, size: usize) -> *mut c_void {
    // SAFETY: forwarded caller contract.
    unsafe { new_block(size, false) }
}

/// The OBJ domain's calloc: a zeroed RAW head block.
///
/// # Safety
/// As for [`obj_malloc`].
pub(crate) unsafe extern "C" fn obj_calloc(
    _ctx: *mut c_void,
    nelem: usize,
    elsize: usize,
) -> *mut c_void {
    let Some(size) = nelem.checked_mul(elsize) else {
        return null_mut();
    };
    // SAFETY: forwarded caller contract.
    unsafe { new_block(size, true) }
}

/// The OBJ domain's realloc: moves a RAW block, or a live object together with its binding.
///
/// # Safety
/// As for [`obj_malloc`]; `ptr` is NULL or a live OBJ block.
pub(crate) unsafe extern "C" fn obj_realloc(
    _ctx: *mut c_void,
    ptr: *mut c_void,
    size: usize,
) -> *mut c_void {
    if ptr.is_null() {
        // SAFETY: forwarded caller contract.
        return unsafe { new_block(size, false) };
    }
    // SAFETY: an OBJ block (caller contract), checked by its tag.
    unsafe {
        match tag_of(ptr) {
            HEAD_TAG_RAW => resize_block(mirror::head(ptr.cast()), size)
                .map_or(null_mut(), |head| mirror::object(head).cast()),
            HEAD_TAG_OBJECT => resize_object(ptr.cast(), size).cast(),
            HEAD_TAG_FREED => crate::fatal("PyObject_Realloc: the block was already freed"),
            _ => crate::fatal("PyObject_Realloc: the pointer was not allocated by PyObject_Malloc"),
        }
    }
}

/// The OBJ domain's free: a RAW block is released; an object loses its binding (a companion
/// keeps a dead shell) and pins first.
///
/// # Safety
/// As for [`obj_malloc`]; `ptr` is NULL or a live OBJ block nothing uses any more.
pub(crate) unsafe extern "C" fn obj_free(_ctx: *mut c_void, ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let op = ptr.cast::<PyObject>();
    // SAFETY: an OBJ block (caller contract), checked by its tag.
    unsafe {
        match tag_of(ptr) {
            HEAD_TAG_RAW => mirror::free_object(crate::rt(), op),
            HEAD_TAG_OBJECT => {
                let head = mirror::head(op);
                if (*head).flags & MirrorFlags::QUEUED != 0 {
                    crate::fatal("PyObject_Free: the object is queued for release");
                }
                detach(op);
                if !(*head).pins.is_null() {
                    pins::clear(op);
                }
                mirror::free_object(crate::rt(), op);
            }
            HEAD_TAG_FREED => crate::fatal("PyObject_Free: the block was already freed"),
            _ => crate::fatal("PyObject_Free: the pointer was not allocated by PyObject_Malloc"),
        }
    }
}

/// Removes the binding of a headed object; a `CObject` companion forgets its block.
unsafe fn detach(op: *mut PyObject) {
    // SAFETY: a headed object (caller contract).
    unsafe {
        let head = mirror::head(op);
        if (*head).flags & MirrorFlags::BOUND == 0 {
            return;
        }
        let value = (*head).value;
        mirror::unbind(op);
        if let Some(companion) = Gc::<CObject>::downcast(value) {
            companion.set_block(0);
        }
    }
}

/// Resizes the allocation behind `head` to `size` usable bytes; `None` keeps the old block.
unsafe fn resize_block(head: *mut MirrorHead, size: usize) -> Option<*mut MirrorHead> {
    let total = size.max(1).checked_add(HEAD_SIZE)?;
    // SAFETY: the OBJ domain is used on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    // SAFETY: `head` starts a live block (caller contract).
    let old = unsafe { mirror::block_size(head) };
    // SAFETY: every block comes from the system allocator (recycled ones too); failure keeps
    // it.
    let moved = unsafe { libc::realloc(head.cast(), total) }.cast::<MirrorHead>();
    if moved.is_null() {
        return None;
    }
    // SAFETY: the moved block keeps the head; its size class is unknown now, so it is counted
    // by its usable size from here on.
    unsafe {
        (*moved).reserved = 0;
        if (*moved).flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) == 0 {
            (*moved).value = Value::from_bits(size as u64);
        }
    }
    let heap = rt.heap_mut();
    heap.note_external_free(old);
    heap.note_external_alloc(mirror::usable_size(moved.cast()));
    Some(moved)
}

/// Resizes a live object (`_PyObject_GC_Resize`): a bound object is rebound at its new address.
unsafe fn resize_object(op: *mut PyObject, size: usize) -> *mut PyObject {
    // SAFETY: a headed live object (caller contract).
    unsafe {
        let head = mirror::head(op);
        let flags = (*head).flags;
        if flags & MirrorFlags::QUEUED != 0 {
            crate::fatal("PyObject_Realloc: the object is queued for release");
        }
        let value = (*head).value;
        let bound = flags & MirrorFlags::BOUND != 0;
        if bound {
            mirror::unbind(op);
        }
        let moved = resize_block(head, size);
        let target = moved.map_or(op, mirror::object);
        if moved.is_some() {
            crate::cycles::moved(target);
        }
        if bound {
            mirror::bind(crate::rt(), target, value);
            if let Some(companion) = Gc::<CObject>::downcast(value) {
                companion.set_block(target.addr());
            }
        }
        if moved.is_some() { target } else { null_mut() }
    }
}

// ---- object initialisation ------------------------------------------------------------------

/// The mirror kind a C-primary instance of `ty` gets from its best builtin base.
fn kind_for_type(rt: &Rt, ty: Gc<Type>) -> MirrorKind {
    let flags = ty.flags();
    if flags.contains(TypeFlags::TYPE_SUBCLASS) {
        MirrorKind::Type
    } else if flags.contains(TypeFlags::INT_SUBCLASS) {
        MirrorKind::Long
    } else if flags.contains(TypeFlags::FLOAT_SUBCLASS) {
        MirrorKind::Float
    } else if mro::is_subtype(ty, rt.ty(BuiltinType::Complex)) {
        MirrorKind::Complex
    } else if flags.contains(TypeFlags::STR_SUBCLASS) {
        MirrorKind::Str
    } else if flags.contains(TypeFlags::BYTES_SUBCLASS) {
        MirrorKind::Bytes
    } else if flags.contains(TypeFlags::BYTEARRAY_SUBCLASS) {
        MirrorKind::ByteArray
    } else if flags.contains(TypeFlags::TUPLE_SUBCLASS) {
        MirrorKind::Tuple
    } else if flags.contains(TypeFlags::LIST_SUBCLASS) {
        MirrorKind::List
    } else if flags.intersects(TypeFlags::DICT_SUBCLASS.union(TypeFlags::FROZENDICT_SUBCLASS)) {
        MirrorKind::Dict
    } else if flags.intersects(TypeFlags::SET_SUBCLASS.union(TypeFlags::FROZENSET_SUBCLASS)) {
        MirrorKind::Set
    } else if flags.contains(TypeFlags::BASE_EXC_SUBCLASS) {
        MirrorKind::Exception
    } else {
        match ty.layout().kind {
            Some(ObjKind::CObject) => MirrorKind::Native,
            Some(ObjKind::Module) => MirrorKind::Module,
            Some(ObjKind::Slice) => MirrorKind::Slice,
            Some(ObjKind::Cell) => MirrorKind::Cell,
            _ if mro::is_subtype(ty, rt.ty(BuiltinType::MemoryView)) => MirrorKind::MemoryView,
            _ => MirrorKind::Object,
        }
    }
}

/// The nearest builtin type in `ty`'s base chain (`object` at worst).
fn builtin_base(ty: Gc<Type>) -> Gc<Type> {
    let mut current = ty;
    while current.builtin.get().is_none() {
        let Some(base) = current.base.get() else {
            break;
        };
        current = base;
    }
    current
}

/// The type whose `__new__` makes an empty instance of `ty`'s storage family: its builtin
/// base, or the class that introduced a family no builtin has (native stdlib types).
fn constructor_base(ty: Gc<Type>) -> Gc<Type> {
    let family = ty.layout().kind;
    let builtin = builtin_base(ty);
    if builtin.builtin.get() != Some(BuiltinType::Object) || builtin.layout().kind == family {
        return builtin;
    }
    let mut current = ty;
    while let Some(base) = current.base.get() {
        if base.layout().kind != family {
            break;
        }
        current = base;
    }
    current
}

/// CPython 3.15.2's `tp_basicsize` of the builtin struct behind `kind` (when the type bridge
/// cannot answer).
pub(crate) const fn builtin_basic_size(kind: MirrorKind) -> isize {
    match kind {
        MirrorKind::Long | MirrorKind::Float => 24,
        MirrorKind::Complex | MirrorKind::Tuple => 32,
        MirrorKind::Bytes => 33,
        MirrorKind::List => 40,
        MirrorKind::Dict => 48,
        MirrorKind::Str | MirrorKind::ByteArray => 64,
        MirrorKind::Exception => 72,
        MirrorKind::MemoryView => 144,
        MirrorKind::Set => 200,
        _ => size_of::<PyObject>() as isize,
    }
}

/// The `tp_basicsize` of `ty`'s builtin base.
unsafe fn base_basic_size(rt: &mut Rt, ty: Gc<Type>, kind: MirrorKind) -> isize {
    let base = builtin_base(ty);
    // SAFETY: after init (caller contract); the state reference ends here.
    if let Some(type_to_c) = unsafe { crate::state() }.type_to_c {
        // SAFETY: the registered bridge is called with a live type.
        match unsafe { type_to_c(rt, base) } {
            // SAFETY: the bridge returns a valid type object.
            Ok(tp) => return unsafe { (*tp).tp_basicsize },
            Err(_) => rt.clear_exception(),
        }
    }
    builtin_basic_size(kind)
}

/// The kind and `NATIVE` flag of a C-primary instance of `tp`, cached in the type's record
/// for the x2 type's current version.
unsafe fn c_primary_shape(rt: &mut Rt, tp: *mut PyTypeObject) -> (MirrorKind, bool) {
    // SAFETY: a valid type object (caller contract).
    let version = unsafe { mirror::type_of_c(tp) }.map_or(0, |ty| ty.version.get());
    if version != 0
        // SAFETY: as above; the record reference ends in this statement.
        && let Some(record) = unsafe { crate::types::record(tp) }
        && let Some((filled, kind, native)) = record.shape
        && filled == version
    {
        return (kind, native);
    }
    // SAFETY: forwarded caller contract.
    let shape = unsafe { compute_shape(rt, tp) };
    if version != 0
        // SAFETY: as above.
        && unsafe { mirror::type_of_c(tp) }.is_some_and(|ty| ty.version.get() == version)
        // SAFETY: as above.
        && let Some(record) = unsafe { crate::types::record(tp) }
    {
        record.shape = Some((version, shape.0, shape.1));
    }
    shape
}

/// [`c_primary_shape`] computed from the type's flags, layout and base chain.
unsafe fn compute_shape(rt: &mut Rt, tp: *mut PyTypeObject) -> (MirrorKind, bool) {
    // SAFETY: a valid type object (caller contract).
    let Some(ty) = (unsafe { mirror::type_of_c(tp) }) else {
        // SAFETY: as above.
        let metatype = unsafe { (*tp).tp_flags } & Py_TPFLAGS_TYPE_SUBCLASS != 0;
        return (
            if metatype {
                MirrorKind::Type
            } else {
                MirrorKind::Native
            },
            true,
        );
    };
    let kind = kind_for_type(rt, ty);
    let native = match kind {
        MirrorKind::Native | MirrorKind::Type => true,
        // SAFETY: a ready long subtype. Its allocator/deallocator may own C state even
        // when it inherits int's basicsize.
        MirrorKind::Long => unsafe { crate::types::native_size(tp) != 0 },
        // SAFETY: as above; after init.
        _ => unsafe { (*tp).tp_basicsize > base_basic_size(rt, ty, kind) },
    };
    (kind, native)
}

/// Stores `tp` as the type of a fresh object, with a reference when the type has a head.
unsafe fn set_new_type(op: *mut PyObject, tp: *mut PyTypeObject) {
    // SAFETY: a writable object header and a null or valid type (caller contract).
    unsafe {
        (*op).ob_type = tp;
        if !tp.is_null() && mirror::has_head(tp.cast()) {
            refcnt::incref(tp.cast());
        }
    }
}

/// `_PyObject_Init`: a RAW block becomes a C-primary object of `tp` with count 1; an object is
/// re-initialised; foreign memory (no head) becomes a statically allocated immortal object.
unsafe fn init_object(rt: &mut Rt, op: *mut PyObject, tp: *mut PyTypeObject) {
    // SAFETY: caller provides writable object storage and a valid type.
    unsafe { init_with_shape(op, tp, || c_primary_shape(rt, tp)) };
}

/// Initializes an object, using a precomputed type shape when the allocator has one.
#[inline]
unsafe fn init_with_shape(
    op: *mut PyObject,
    tp: *mut PyTypeObject,
    shape: impl FnOnce() -> (MirrorKind, bool),
) {
    // SAFETY: `op` is writable memory of at least a `PyObject` and `tp` a valid type (caller
    // contract); the head exists when the tag says so.
    unsafe {
        match tag_of(op.cast()) {
            HEAD_TAG_RAW => {
                let (kind, native) = shape();
                let head = mirror::head(op);
                (*head).kind = kind;
                (*head).flags = if native { MirrorFlags::NATIVE } else { 0 };
                (*head).tag = HEAD_TAG_OBJECT;
                (*op).ob_refcnt = 1;
                set_new_type(op, tp);
            }
            HEAD_TAG_OBJECT => {
                (*op).ob_refcnt = 1;
                set_new_type(op, tp);
            }
            _ => {
                (*op).ob_refcnt = _Py_STATIC_IMMORTAL_INITIAL_REFCNT;
                set_new_type(op, tp);
            }
        }
    }
}

/// `_PyObject_VAR_SIZE`: `tp_basicsize + nitems * tp_itemsize` rounded up to a pointer, with
/// C's unsigned wrap-around for negative counts.
unsafe fn var_size(tp: *mut PyTypeObject, nitems: Py_ssize_t) -> usize {
    // SAFETY: a valid type object (caller contract).
    let (basic, item) = unsafe { ((*tp).tp_basicsize as usize, (*tp).tp_itemsize as usize) };
    let size = basic.wrapping_add((nitems as usize).wrapping_mul(item));
    size.wrapping_add(size_of::<usize>() - 1) & !(size_of::<usize>() - 1)
}

/// Stock variable allocation, with checked digit space for long builders.
unsafe fn alloc_var_size(tp: *mut PyTypeObject, nitems: Py_ssize_t) -> Option<usize> {
    // SAFETY: caller has a valid type; only the long layout has a tagged digit tail.
    unsafe {
        if (*tp).tp_flags & crate::ffi::Py_TPFLAGS_LONG_SUBCLASS != 0 {
            crate::long::subtype_size(tp, usize::try_from(nitems).ok()?)
        } else {
            Some(var_size(tp, nitems))
        }
    }
}

/// Raises `MemoryError()` and returns NULL.
fn no_memory<T>(rt: &mut Rt) -> *mut T {
    let _ = rt.raise(Exc::MemoryError, ErrArg::Empty);
    null_mut()
}

/// `PyObject_Init`: initialises the `PyObject_Malloc` block `op` as an instance of `tp` (count 1);
/// NULL `op` raises `MemoryError`.
///
/// # Safety
/// `op` is NULL or a block of at least `tp_basicsize` bytes; `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Init(op: *mut PyObject, tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if op.is_null() {
        return no_memory(rt);
    }
    // SAFETY: forwarded caller contract.
    unsafe { init_object(rt, op, tp) };
    op
}

/// `PyObject_InitVar`: [`PyObject_Init`] plus `ob_size = size`.
///
/// # Safety
/// As for [`PyObject_Init`], with room for `size` items.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_InitVar(
    op: *mut PyVarObject,
    tp: *mut PyTypeObject,
    size: Py_ssize_t,
) -> *mut PyVarObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if op.is_null() {
        return no_memory(rt);
    }
    // SAFETY: forwarded caller contract.
    unsafe {
        init_object(rt, op.cast(), tp);
        (*op).ob_size = size;
    }
    op
}

/// Fast path for `_PyObject_New` and `_PyObject_GC_New` when the default OBJ malloc is
/// active: allocates the head block and initializes its final kind/flags in one step.
///
/// # Safety
/// `tp` is a valid type object; on the interpreter thread after init.
#[inline]
unsafe fn fast_new_object(rt: &mut Rt, tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: a valid type (caller contract).
    let size = unsafe { (*tp).tp_basicsize as usize };
    if size > isize::MAX as usize - HEAD_SIZE - 15 {
        return no_memory(rt);
    }
    // SAFETY: a valid type (caller contract).
    let (kind, native) = unsafe { c_primary_shape(rt, tp) };
    // SAFETY: after init; the block cache counts the external bytes itself.
    let (block, class) = unsafe { mirror::block_alloc(rt, size.max(1) + HEAD_SIZE, false) };
    if block.is_null() {
        return no_memory(rt);
    }
    let head = block.cast::<MirrorHead>();
    let op = mirror::object(head);
    let value = if kind == MirrorKind::Long {
        Value::from_bits(size as u64)
    } else {
        Value::UNBOUND
    };
    // SAFETY: the block is 16-byte aligned and holds the head and object.
    unsafe {
        head.write(MirrorHead {
            value,
            pins: null_mut(),
            link: u32::MAX,
            track: u32::MAX,
            kind,
            reserved: class,
            flags: if native { MirrorFlags::NATIVE } else { 0 },
            tag: HEAD_TAG_OBJECT,
        });
        (*op).ob_refcnt = 1;
        set_new_type(op, tp);
    }
    op
}

/// `_PyObject_New`: a `PyObject_Malloc` block of `tp_basicsize` initialised as `tp`
/// (`MemoryError` on failure).
///
/// # Safety
/// `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_New(tp: *mut PyTypeObject) -> *mut PyObject {
    if mem::uses_default_object_malloc() {
        // SAFETY: exported-function contract and valid type (caller contract).
        return unsafe { fast_new_object(crate::rt(), tp) };
    }
    // SAFETY: a valid type; the OBJ domain on the interpreter thread.
    unsafe {
        let op = mem::PyObject_Malloc((*tp).tp_basicsize as usize).cast::<PyObject>();
        PyObject_Init(op, tp)
    }
}

/// `_PyObject_NewVar`: a `PyObject_Malloc` block for `nitems` items initialised as `tp`.
///
/// # Safety
/// `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_NewVar(
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> *mut PyVarObject {
    // SAFETY: a valid type; the OBJ domain on the interpreter thread.
    unsafe {
        let Some(size) = alloc_var_size(tp, nitems) else {
            return no_memory(crate::rt());
        };
        let op = mem::PyObject_Malloc(size).cast::<PyVarObject>();
        PyObject_InitVar(op, tp, nitems)
    }
}

/// CPython's `new_reference`: count 1 for a fresh or free-listed block, `ob_type` and its
/// reference untouched (`docs/contracts/capi.md` §11).
///
/// A RAW block becomes a C-primary object of the `ob_type` the caller stored, as under
/// [`PyObject_Init`]. An OBJECT block is one whose `tp_dealloc` kept the memory on a C free
/// list: its `DEALLOC` (and `ORPHAN`) flag would make `_Py_Dealloc` ignore its next death, so
/// both are cleared; the kind, `NATIVE`, GC tracking, `FINALIZED` (CPython keeps the finalized
/// bit across untracking too) and the pins carry over. Memory without a head stays a static
/// immortal object.
///
/// # Safety
/// After init, on the interpreter thread; `op` is a `PyObject_Malloc` block (RAW with a valid
/// `ob_type`, or an object whose deallocation kept it) or statically allocated object memory.
unsafe fn new_reference(op: *mut PyObject) {
    // SAFETY: caller contract; the head exists when the tag says so.
    unsafe {
        match tag_of(op.cast()) {
            HEAD_TAG_RAW => {
                let tp = (*op).ob_type;
                if tp.is_null() {
                    crate::fatal("_Py_NewReference of a PyObject_Malloc block without a type");
                }
                let (kind, native) = c_primary_shape(crate::rt(), tp);
                let head = mirror::head(op);
                (*head).kind = kind;
                (*head).flags = if native { MirrorFlags::NATIVE } else { 0 };
                (*head).tag = HEAD_TAG_OBJECT;
                (*op).ob_refcnt = 1;
            }
            HEAD_TAG_OBJECT => {
                (*mirror::head(op)).flags &= !(MirrorFlags::DEALLOC | MirrorFlags::ORPHAN);
                refcnt::set_count(op, 1);
            }
            HEAD_TAG_FREED => crate::fatal("_Py_NewReference of a freed block"),
            _ => (*op).ob_refcnt = _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
        }
    }
}

/// `_Py_NewReference` (`cpython/object.h`): initialises the count of a freshly allocated or
/// free-listed object to 1 ([`new_reference`]).
///
/// # Safety
/// As for [`new_reference`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_NewReference(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { new_reference(op) };
}

/// `_Py_NewReferenceNoTotal`: [`_Py_NewReference`] without CPython's debug-build reference
/// total, which x2 does not keep.
///
/// # Safety
/// As for [`new_reference`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_NewReferenceNoTotal(op: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { new_reference(op) };
}

/// `gc_alloc`: a `PyObject_Malloc` block of `size` bytes, or NULL with `MemoryError`.
unsafe fn gc_alloc(rt: &mut Rt, size: usize) -> *mut PyObject {
    if size > isize::MAX as usize {
        return no_memory(rt);
    }
    // SAFETY: the OBJ domain on the interpreter thread.
    let op = unsafe { mem::PyObject_Malloc(size) }.cast::<PyObject>();
    if op.is_null() {
        return no_memory(rt);
    }
    op
}

/// `_PyObject_GC_New`: as `_PyObject_New` for a GC type; the object is not tracked yet.
///
/// # Safety
/// `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GC_New(tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if mem::uses_default_object_malloc() {
        // SAFETY: a valid type (caller contract).
        return unsafe { fast_new_object(rt, tp) };
    }
    // SAFETY: a valid type.
    let op = unsafe { gc_alloc(rt, (*tp).tp_basicsize as usize) };
    if !op.is_null() {
        // SAFETY: a fresh block of the type's size.
        unsafe { init_object(rt, op, tp) };
    }
    op
}

/// `_PyObject_GC_NewVar`: as `_PyObject_NewVar` for a GC type; a negative count raises
/// `SystemError`.
///
/// # Safety
/// `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GC_NewVar(
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> *mut PyVarObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if nitems < 0 {
        let _ = rt.raise(Exc::SystemError, GC_BAD_CALL);
        return null_mut();
    }
    // SAFETY: a valid type.
    let Some(size) = (unsafe { alloc_var_size(tp, nitems) }) else {
        return no_memory(rt);
    };
    // SAFETY: allocator called on the interpreter thread.
    let op = unsafe { gc_alloc(rt, size) }.cast::<PyVarObject>();
    if !op.is_null() {
        // SAFETY: a fresh block with room for `nitems` items.
        unsafe {
            init_object(rt, op.cast(), tp);
            (*op).ob_size = nitems;
        }
    }
    op
}

/// `PyUnstable_Object_GC_NewWithExtraData`: a GC object with `extra_size` zeroed bytes after
/// `tp_basicsize` (everything after the `PyObject` header zeroed).
///
/// # Safety
/// `tp` is a valid type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Object_GC_NewWithExtraData(
    tp: *mut PyTypeObject,
    extra_size: usize,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid type.
    let size = unsafe { (*tp).tp_basicsize as usize }.wrapping_add(extra_size);
    // SAFETY: as above.
    let op = unsafe { gc_alloc(rt, size) };
    if !op.is_null() {
        // SAFETY: a fresh block of `size >= sizeof(PyObject)` bytes.
        unsafe {
            op.cast::<u8>()
                .add(size_of::<PyObject>())
                .write_bytes(0, size.saturating_sub(size_of::<PyObject>()));
            init_object(rt, op, tp);
        }
    }
    op
}

/// `_PyObject_GC_Resize`: resizes a var object to `nitems` items (it may move; `MemoryError`
/// leaves it unchanged).
///
/// # Safety
/// `op` is a `PyObject_Malloc` var object nothing else refers to by address.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_GC_Resize(
    op: *mut PyVarObject,
    nitems: Py_ssize_t,
) -> *mut PyVarObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object and type.
    let size = unsafe { var_size((*op).ob_base.ob_type, nitems) };
    if size > isize::MAX as usize {
        return no_memory(rt);
    }
    // SAFETY: an OBJ block (caller contract).
    let moved = unsafe { mem::PyObject_Realloc(op.cast(), size) }.cast::<PyVarObject>();
    if moved.is_null() {
        // SAFETY: the runtime of this call (the realloc's own reference ended).
        return no_memory(unsafe { crate::rt() });
    }
    // SAFETY: the resized object.
    unsafe { (*moved).ob_size = nitems };
    moved
}

// ---- GC tracking ----------------------------------------------------------------------------

/// The flags of a headed object (`None` for statics and blocks that are not objects).
unsafe fn object_flags(op: *mut PyObject) -> Option<u16> {
    // SAFETY: a valid object (caller contract).
    unsafe {
        if !mirror::has_head(op) || (*mirror::head(op)).tag != HEAD_TAG_OBJECT {
            return None;
        }
        Some((*mirror::head(op)).flags)
    }
}

/// `_PyObject_AssertFailed`: reports a broken object invariant and aborts.
unsafe fn assert_failed(op: *mut PyObject, location: &str, function: &str, message: &str) -> ! {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{location}: {function}: Assertion failed: {message}");
    let _ = writeln!(
        err,
        "Enable tracemalloc to get the memory block allocation traceback\n"
    );
    // SAFETY: a valid object (caller contract).
    unsafe {
        let _ = writeln!(err, "object address  : {op:p}");
        let _ = writeln!(err, "object refcount : {}", refcnt::count(op));
        let tp = (*op).ob_type;
        let _ = writeln!(err, "object type     : {tp:p}");
        if !tp.is_null() && !(*tp).tp_name.is_null() {
            let name = core::ffi::CStr::from_ptr((*tp).tp_name).to_string_lossy();
            let _ = writeln!(err, "object type name: {name}");
        }
    }
    let _ = writeln!(err);
    let _ = err.flush();
    drop(err);
    crate::fatal("_PyObject_AssertFailed: _PyObject_AssertFailed")
}

/// `PyObject_GC_Track`: marks `op` tracked; tracking a tracked object is a fatal error.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GC_Track(op: *mut c_void) {
    let op = op.cast::<PyObject>();
    // SAFETY: a valid object (caller contract).
    unsafe {
        let Some(flags) = object_flags(op) else {
            return;
        };
        if flags & MirrorFlags::TRACKED != 0 {
            assert_failed(
                op,
                "Python/gc.c:1939",
                "PyObject_GC_Track",
                "object already tracked by the garbage collector",
            );
        }
        crate::cycles::track(op);
    }
}

/// `PyObject_GC_UnTrack`: marks `op` untracked (untracked objects are left alone).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GC_UnTrack(op: *mut c_void) {
    let op = op.cast::<PyObject>();
    // SAFETY: a valid object (caller contract).
    unsafe {
        if object_flags(op).is_some() {
            crate::cycles::untrack(op);
        }
    }
}

/// `PyObject_GC_Del`: untracks and frees a GC object's memory (`tp_free` of GC types).
///
/// # Safety
/// `op` is an object allocated by the OBJ domain whose last reference is gone.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GC_Del(op: *mut c_void) {
    if mem::uses_default_object_free() {
        // SAFETY: `obj_free` -> `free_object` untracks when `TRACKED` is set.
        unsafe { obj_free(null_mut(), op) };
        return;
    }
    // SAFETY: forwarded caller contract.
    unsafe {
        PyObject_GC_UnTrack(op);
        mem::PyObject_Free(op);
    }
}

/// `_PyObject_IS_GC`: the type has `Py_TPFLAGS_HAVE_GC` and `tp_is_gc` (if any) agrees.
unsafe fn is_gc(op: *mut PyObject) -> bool {
    // SAFETY: a valid object and type (caller contract).
    unsafe {
        let tp = (*op).ob_type;
        if tp.is_null() || (*tp).tp_flags & Py_TPFLAGS_HAVE_GC == 0 {
            return false;
        }
        (*tp).tp_is_gc.is_none_or(|is_gc| is_gc(op) != 0)
    }
}

/// `PyObject_IS_GC`: 1 when `op` implements the garbage collector protocol.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_IS_GC(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    c_int::from(unsafe { is_gc(op) })
}

/// `PyObject_GC_IsTracked`: 1 for a GC object that is tracked (a C object marked by
/// `PyObject_GC_Track`, or the mirror of an x2 object, which the collector traces).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GC_IsTracked(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        let tracked = object_flags(op).is_some_and(|flags| {
            flags & MirrorFlags::TRACKED != 0
                || flags & (MirrorFlags::BOUND | MirrorFlags::NATIVE) == MirrorFlags::BOUND
        });
        c_int::from(tracked && is_gc(op))
    }
}

/// `PyObject_GC_IsFinalized`: 1 for a GC object whose `tp_finalize` ran.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_GC_IsFinalized(op: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe {
        let finalized = object_flags(op).is_some_and(|flags| flags & MirrorFlags::FINALIZED != 0);
        c_int::from(finalized && is_gc(op))
    }
}

// ---- generic allocation -----------------------------------------------------------------------

/// `_PyType_AllocNoTrack`: a zeroed instance of `tp` with room for `nitems` items.
unsafe fn alloc_no_track(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> PyResult<*mut PyObject> {
    // SAFETY: `tp` is valid (caller contract). One shape dispatch is shared by allocation and
    // initialization; do not probe the type again after allocating.
    let (kind, native) = unsafe { c_primary_shape(rt, tp) };
    if kind == MirrorKind::Long {
        // SAFETY: the allocator is called on the interpreter thread for a ready long type.
        return unsafe { alloc_long_no_track(rt, tp, nitems, native) };
    }

    // SAFETY: a valid type (caller contract).
    let size = unsafe { var_size(tp, nitems.wrapping_add(1)) };
    if size > isize::MAX as usize {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    if !matches!(
        kind,
        MirrorKind::Native
            | MirrorKind::Type
            | MirrorKind::Float
            | MirrorKind::Complex
            | MirrorKind::Tuple
    ) {
        // SAFETY: a valid type. Computing any of these kinds requires its x2 type.
        let ty = unsafe { mirror::type_of_c(tp) }.expect("x2-native allocation kind");
        return x2_instance(rt, ty, kind, nitems);
    }
    // The stock allocator can initialize the final head once. A custom allocator (including
    // the debug allocator) still sees the original allocation request and raw-block init.
    // SAFETY: ready type and the OBJ domain on this thread.
    let op = unsafe {
        if mem::uses_default_object_calloc() {
            if size > isize::MAX as usize - HEAD_SIZE - 15 {
                return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
            }
            let flags = if native { MirrorFlags::NATIVE } else { 0 };
            mirror::alloc_object_with_flags(rt, size, kind, tp, flags)?
        } else {
            let op = mem::PyObject_Calloc(1, size).cast::<PyObject>();
            if op.is_null() {
                return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
            }
            init_with_shape(op, tp, || (kind, native));
            op
        }
    };
    // SAFETY: a fresh allocation of the instance size.
    unsafe {
        if (*tp).tp_itemsize != 0 {
            (*op.cast::<PyVarObject>()).ob_size = nitems;
        }
    }
    Ok(op)
}

/// Allocates a zero-valued long with room for the C constructor's digits.
#[inline(never)]
unsafe fn alloc_long_no_track(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
    native: bool,
) -> PyResult<*mut PyObject> {
    let Some(count) = usize::try_from(nitems).ok().and_then(|n| n.checked_add(1)) else {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    // SAFETY: a valid ready long type (caller contract).
    let Some(size) = (unsafe { crate::long::subtype_size(tp, count) }) else {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    };
    // SAFETY: the OBJ domain on the interpreter thread.
    let op = unsafe { mem::PyObject_Calloc(1, size) }.cast::<PyObject>();
    if op.is_null() {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    // SAFETY: fresh zeroed block of the long subtype's checked extent.
    unsafe {
        init_with_shape(op, tp, || (MirrorKind::Long, native));
        (*op.cast::<crate::statics::StaticLong>()).lv_tag = 1;
    }
    Ok(op)
}

/// An empty x2 instance of `ty` (bytes get `nitems` zero bytes C fills in place; str, bytes and
/// instances over `object` are built directly, other families by their builtin base's
/// `__new__`), as a new reference to its mirror.
fn x2_instance(
    rt: &mut Rt,
    ty: Gc<Type>,
    kind: MirrorKind,
    nitems: Py_ssize_t,
) -> PyResult<*mut PyObject> {
    let value = match kind {
        // Built directly: `bytes.__new__`/`str.__new__` refuse a C subtype with its own
        // `tp_new` ("is not safe"), and C fills the bytes in place.
        MirrorKind::Bytes => crate::bytes::alloc_subtype(rt, ty, nitems.max(0) as usize)?,
        MirrorKind::Str => crate::unicode::alloc_subtype(rt, ty)?,
        _ if ty.layout().kind == Some(ObjKind::Instance)
            && constructor_base(ty) == rt.ty(BuiltinType::Object) =>
        {
            // What `object.__new__` makes, without its checks: CPython's `tp_alloc` runs no
            // `__new__`, and a C type with its own `tp_new` over a Python class (a static
            // `tzinfo` subclass) is refused by `object.__new__` ("is not safe").
            objects::instance::new(rt, ty)?
        }
        _ => {
            let base = constructor_base(ty);
            let name = rt.name(Name::New);
            let Some(new) = typeops::type_getattr(rt, base, name)? else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("cannot create '{}' instances", ty.display_name()),
                ));
            };
            let class = ty.value(rt);
            call::call(rt, new, &[class], Value::NONE)?
        }
    };
    // SAFETY: after init; `value` is held in this frame.
    unsafe { mirror::try_new_ref(rt, value) }
}

/// `PyType_GenericAlloc`: a zeroed instance of `tp` with room for `nitems` items, tracked when
/// the type is a GC type.
///
/// # Safety
/// `tp` is a valid, ready type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GenericAlloc(
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    unsafe { generic_alloc(crate::rt(), tp, nitems) }
}

/// The body of `PyType_GenericAlloc` when the runtime is already available.
///
/// # Safety
/// `tp` is a valid, ready type and this thread holds the interpreter GIL.
unsafe fn generic_alloc(rt: &mut Rt, tp: *mut PyTypeObject, nitems: Py_ssize_t) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    let Ok(op) = (unsafe { alloc_no_track(rt, tp, nitems) }) else {
        return null_mut();
    };
    // SAFETY: a valid type and the fresh object.
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HAVE_GC != 0 && object_flags(op).is_some() {
            crate::cycles::track(op);
        }
    }
    op
}

/// `tp->tp_alloc(tp, 0)`, used by both `object_new` and `PyType_GenericNew`.
///
/// # Safety
/// `tp` is a valid, ready type; custom allocators are called from a C call scope.
pub(crate) unsafe fn generic_new_instance(rt: &mut Rt, tp: *mut PyTypeObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    match unsafe { (*tp).tp_alloc } {
        Some(alloc)
            if !core::ptr::fn_addr_eq(
                alloc,
                PyType_GenericAlloc
                    as unsafe extern "C" fn(*mut PyTypeObject, Py_ssize_t) -> *mut PyObject,
            ) =>
        {
            // SAFETY: the type's installed allocator.
            unsafe { alloc(tp, 0) }
        }
        // SAFETY: valid, ready type.
        _ => unsafe { generic_alloc(rt, tp, 0) },
    }
}

/// `bytes_alloc`: the `tp_alloc` of the static `bytes` type, `PyType_GenericAlloc` at an address
/// of its own.
///
/// CPython's `inherit_slots` copies a slot only from a base whose value differs from that
/// base's own base, so a C subtype with bases `(bytes, X)` (numpy's `np.bytes_`) inherits
/// `bytes`'s allocator only because `bytes_alloc` is not `object`'s `PyType_GenericAlloc`;
/// otherwise it would take `X`'s `tp_alloc`.
///
/// # Safety
/// As for [`PyType_GenericAlloc`].
pub(crate) unsafe extern "C" fn bytes_alloc(
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyType_GenericAlloc(tp, nitems) }
}

/// `_PyType_AllocNoTrack`: the `tp_alloc` of the static `dict`, `frozendict`, `set` and
/// `frozenset` types, [`PyType_GenericAlloc`] without tracking.
///
/// It also gives those types an allocator of their own, so C subtypes inherit it as from
/// CPython (see [`bytes_alloc`]).
///
/// # Safety
/// As for [`PyType_GenericAlloc`].
pub(crate) unsafe extern "C" fn type_alloc_no_track(
    tp: *mut PyTypeObject,
    nitems: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    unsafe { alloc_no_track(rt, tp, nitems) }.unwrap_or(null_mut())
}

/// `PyType_GenericNew`: `type->tp_alloc(type, 0)`, ignoring the arguments.
///
/// # Safety
/// `tp` is a valid, ready type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_GenericNew(
    tp: *mut PyTypeObject,
    _args: *mut PyObject,
    _kwds: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract and a valid type (caller contract).
    unsafe { generic_new_instance(crate::rt(), tp) }
}

// ---- finalizers and weak references ---------------------------------------------------------

/// True when the type of `op` is a GC type (`_PyType_IS_GC`).
unsafe fn has_gc_type(op: *mut PyObject) -> bool {
    // SAFETY: a valid object and type (caller contract).
    unsafe { (*(*op).ob_type).tp_flags & Py_TPFLAGS_HAVE_GC != 0 }
}

/// `PyObject_CallFinalizer`: runs `tp_finalize`; for GC types once per object (`FINALIZED`), for
/// other types at every call, as CPython.
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFinalizer(op: *mut PyObject) {
    // SAFETY: a valid object and type (caller contract).
    unsafe {
        let Some(finalize) = (*(*op).ob_type).tp_finalize else {
            return;
        };
        if has_gc_type(op) {
            finalize_once(op, finalize);
        } else {
            finalize(op);
        }
    }
}

/// Runs `finalize(op)` unless the finalizer of `op` already ran, recording that it ran
/// (`FINALIZED` on headed objects; statics have no flag and always run).
///
/// The `__del__` wrapper of `tp_finalize`, which the runtime's finalizer queue calls when an
/// extension object's companion dies (CPython's collector calls `tp_finalize` there), uses it so
/// the deallocator's `PyObject_CallFinalizerFromDealloc` does not repeat the finalizer. For GC
/// types the flag stays set for the object's life, as CPython's; for other types it only covers
/// the current death: the deallocator consumes it and the runtime clears it when the finalizer
/// resurrected the object (ADR 0054).
///
/// # Safety
/// `op` is a valid object; `finalize` is a `tp_finalize` function for it.
pub(crate) unsafe fn finalize_once(
    op: *mut PyObject,
    finalize: unsafe extern "C" fn(*mut PyObject),
) {
    // SAFETY: a valid object (caller contract).
    unsafe {
        if object_flags(op).is_some() {
            let head = mirror::head(op);
            if (*head).flags & MirrorFlags::FINALIZED != 0 {
                return;
            }
            (*head).flags |= MirrorFlags::FINALIZED;
        }
        finalize(op);
    }
}

/// `PyObject_CallFinalizerFromDealloc`: runs the finalizer of a dying object under a temporary
/// reference; -1 when it resurrected the object (the deallocator must stop), else 0.
///
/// # Safety
/// `op` is a valid object whose count is zero (inside its `tp_dealloc`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallFinalizerFromDealloc(op: *mut PyObject) -> c_int {
    // SAFETY: a valid object (caller contract).
    unsafe {
        if refcnt::count(op) != 0 {
            assert_failed(
                op,
                "Objects/object.c:599",
                "PyObject_CallFinalizerFromDealloc",
                "PyObject_CallFinalizerFromDealloc called on object with a non-zero refcount",
            );
        }
        if !has_gc_type(op) && object_flags(op).is_some() {
            // The runtime already ran the finalizer for this death (the companion's `__del__`).
            let head = mirror::head(op);
            if (*head).flags & MirrorFlags::FINALIZED != 0 {
                (*head).flags &= !MirrorFlags::FINALIZED;
                return 0;
            }
        }
        refcnt::set_count(op, 1);
        PyObject_CallFinalizer(op);
        let remaining = refcnt::count(op).saturating_sub(1);
        refcnt::set_count(op, remaining);
        if remaining == 0 {
            return 0;
        }
        if object_flags(op).is_some() {
            (*mirror::head(op)).flags &= !MirrorFlags::DEALLOC;
        }
        -1
    }
}

/// `PyObject_ClearWeakRefs`: nothing to clear; `SystemError` for NULL, a type without weak
/// references, or a live object.
///
/// Weak references to a C object live on its x2 object and are cleared by the collector when
/// that dies.
///
/// # Safety
/// `op` is NULL or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_ClearWeakRefs(op: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object and type when non-null.
    let bad = op.is_null()
        || unsafe { (*(*op).ob_type).tp_weaklistoffset == 0 || refcnt::count(op) != 0 };
    if bad {
        let _ = rt.raise(Exc::SystemError, WEAKREF_BAD_CALL);
    }
}

/// The weak-reference list slot handed out for objects whose weak references live in x2.
static mut NO_WEAKREFS: *mut PyObject = null_mut();

/// True when `op`'s C memory is authoritative: a static, a C-primary block or a `NATIVE` one.
unsafe fn c_storage(op: *mut PyObject) -> bool {
    // SAFETY: a valid object (caller contract).
    unsafe {
        object_flags(op).is_none_or(|flags| {
            flags & MirrorFlags::NATIVE != 0
                || flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) == 0
        })
    }
}

/// `PyObject_GET_WEAKREFS_LISTPTR`: the `tp_weaklistoffset` slot of a C object; an empty slot for
/// objects whose weak references the runtime keeps (x2 objects, managed weak references,
/// static builtin types).
///
/// # Safety
/// `op` is a valid object.
#[unsafe(no_mangle)]
#[expect(clippy::used_underscore_items, reason = "CPython constant names")]
pub unsafe extern "C" fn PyObject_GET_WEAKREFS_LISTPTR(op: *mut PyObject) -> *mut *mut PyObject {
    // SAFETY: a valid object and type (caller contract).
    unsafe {
        let tp = (*op).ob_type;
        let static_builtin = mirror::is_type_object(op)
            && (*op.cast::<PyTypeObject>()).tp_flags & _Py_TPFLAGS_STATIC_BUILTIN != 0;
        let offset = (*tp).tp_weaklistoffset;
        if offset > 0 && !static_builtin && c_storage(op) {
            return op.byte_offset(offset).cast();
        }
        let slot = &raw mut NO_WEAKREFS;
        slot.write(null_mut());
        slot
    }
}

// ---- the collector --------------------------------------------------------------------------

/// `PyGC_Collect`: a full collection with the pending exception kept; the number of objects
/// collected (0 while automatic collection is disabled).
///
/// # Safety
/// On the interpreter thread after the C API is initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyGC_Collect() -> Py_ssize_t {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if !vm.rt.heap().automatic_collection() {
        return 0;
    }
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    let before = vm.rt.heap().stats().objects_collected;
    vm.rt.heap_mut().collect();
    if vm.service_collector_queues().is_err() {
        vm.rt.clear_exception();
    }
    let collected = vm
        .rt
        .heap()
        .stats()
        .objects_collected
        .saturating_sub(before);
    if let Some(exception) = saved {
        let _ = vm.rt.raise_value(exception);
    }
    Py_ssize_t::try_from(collected).unwrap_or(Py_ssize_t::MAX)
}

/// `PyGC_Enable`: turns automatic collection on; the previous state.
///
/// # Safety
/// As for [`PyGC_Collect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyGC_Enable() -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let previous = rt.heap().automatic_collection();
    rt.heap_mut().set_automatic_collection(true);
    rt.thread().request_poll(abi::Thread::POLL_WEAKREF);
    c_int::from(previous)
}

/// `PyGC_Disable`: turns automatic collection off; the previous state.
///
/// # Safety
/// As for [`PyGC_Collect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyGC_Disable() -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let previous = rt.heap().automatic_collection();
    rt.heap_mut().set_automatic_collection(false);
    c_int::from(previous)
}

/// `PyGC_IsEnabled`: 1 while automatic collection is on.
///
/// # Safety
/// As for [`PyGC_Collect`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyGC_IsEnabled() -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    c_int::from(rt.heap().automatic_collection())
}

/// True for the objects `gc.get_objects()` lists (CPython tracks containers, not atoms).
fn gc_listed(rt: &Rt, value: Value) -> bool {
    let ty = rt.type_of(value);
    if ty.has_flags(TypeFlags::HEAP_TYPE) {
        return true;
    }
    match ty.builtin.get() {
        Some(
            BuiltinType::Object
            | BuiltinType::Int
            | BuiltinType::Bool
            | BuiltinType::Float
            | BuiltinType::Complex
            | BuiltinType::Str
            | BuiltinType::Bytes
            | BuiltinType::ByteArray
            | BuiltinType::Range
            | BuiltinType::Code
            | BuiltinType::NoneType
            | BuiltinType::NotImplementedType
            | BuiltinType::Ellipsis
            | BuiltinType::UndefinedType,
        ) => false,
        Some(BuiltinType::Type) => {
            Gc::<Type>::downcast(value).is_some_and(|ty| ty.has_flags(TypeFlags::HEAP_TYPE))
        }
        _ => true,
    }
}

/// `PyUnstable_GC_VisitObjects`: calls `callback(op, arg)` for a snapshot of the live container
/// objects (`gc.get_objects()`), with automatic collection off, until it returns 0.
///
/// # Safety
/// As for [`PyGC_Collect`]; `callback` is a valid function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_GC_VisitObjects(callback: gcvisitobjects_t, arg: *mut c_void) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let Some(callback) = callback else {
        return;
    };
    let enabled = rt.heap().automatic_collection();
    rt.heap_mut().set_automatic_collection(false);
    let mut values = Vec::new();
    rt.heap().visit_objects(|object| {
        // SAFETY: heap visitors yield allocated objects with initialised headers.
        if !unsafe { object.as_ref() }.ty().is_null() {
            // SAFETY: an allocated object; nothing runs during the visit.
            values.push(unsafe { rt.box_object(object) });
        }
    });
    values.retain(|&value| gc_listed(rt, value));
    let mut roots = RootRange::new(values.as_ptr(), values.len());
    // SAFETY: `values` is neither moved nor resized until the range is unlinked below.
    unsafe { rt.thread_mut().link_roots(&raw mut roots) };
    for &value in &values {
        // SAFETY: after init; `value` is rooted.
        let op = unsafe { mirror::new_ref(rt, value) };
        if op.is_null() {
            rt.clear_exception();
            continue;
        }
        let scope = CallScope::enter(rt);
        // SAFETY: a valid callback with a new reference it may use until the decref.
        let more = unsafe { callback(op, arg) };
        drop(scope);
        // SAFETY: the reference taken above.
        unsafe { refcnt::decref(op) };
        if more == 0 {
            break;
        }
    }
    // SAFETY: linked above.
    unsafe { rt.thread_mut().unlink_roots(&raw mut roots) };
    rt.heap_mut().set_automatic_collection(enabled);
}
