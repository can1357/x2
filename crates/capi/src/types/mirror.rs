//! `PyTypeObject` mirrors of x2 types without a static (contract §8, origin "mirror"), and
//! the `MirrorKind::Type` operations shared with heap types made from specs.
//!
//! A mirror is a `PyHeapTypeObject` bound to its x2 type, created the first time the type
//! crosses into C. Its sizes, offsets and allocator come from its *layout base* (the nearest
//! static or extension-defined type on its `__base__` chain), its flags from the x2 flags,
//! its slots from W4's reverse bridges (C slots inherited from a C base stay the C
//! functions), and it is refilled whenever the x2 type's version changed. Instances of
//! Python subclasses of C types are deallocated through [`subtype_dealloc`], which chains to
//! the C base's deallocator as CPython's `subtype_dealloc` does.

use core::ffi::{c_int, c_void};
use core::ptr::null_mut;
use std::ffi::CString;

use abi::Value;
use objects::{Exc, Gc, PyResult, Rt, Type, TypeFlags, mro};

use super::builtin::{PyObject_GC_Del, PyType_GenericAlloc, object_type, type_name_text};
use super::flags::{SHARED_MASK, shared_bits};
use super::ready::MANAGED_WEAKREF_OFFSET;
use super::{Origin, attach_record, drop_record, record, slots_rev, type_of_c, type_to_c};
use crate::ffi::{
    Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_TPFLAGS_HAVE_GC, Py_TPFLAGS_HAVE_VECTORCALL,
    Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_MANAGED_DICT, Py_TPFLAGS_MANAGED_WEAKREF, Py_TPFLAGS_READY,
    PyHeapTypeObject, PyObject, PyTypeObject, visitproc,
};
use crate::mirror::{KindOps, MirrorKind};
use crate::refcnt;

/// The operations of `MirrorKind::Type` (mirrors and spec-made heap types).
pub(crate) static TYPE_KIND_OPS: KindOps = KindOps {
    size: kind_size,
    init: kind_init,
    bind: Some(kind_bind),
    refresh: Some(kind_refresh),
    clear: Some(kind_clear),
    live_size: None,
    set_live_size: None,
};

/// The size of a type object whose metatype is `meta`: a `PyHeapTypeObject`, or the C
/// metatype's larger `tp_basicsize` (numpy's `_DTypeMeta`).
///
/// # Safety
/// After init.
pub(crate) unsafe fn type_object_size(rt: &Rt, meta: Gc<Type>) -> usize {
    let mut size = size_of::<PyHeapTypeObject>();
    for class in mro::base_chain(meta) {
        // SAFETY: after init (caller contract).
        if let Some(op) = unsafe { crate::mirror::lookup(class.value(rt)) } {
            // SAFETY: a bound C object of a type is a type object.
            let basic = unsafe { (*op.cast::<PyTypeObject>()).tp_basicsize };
            size = size.max(super::size_of_ssize(basic));
            break;
        }
    }
    size
}

/// `KindOps::size` of `MirrorKind::Type`.
fn kind_size(rt: &Rt, value: Value) -> usize {
    let meta = rt.type_of(value);
    // SAFETY: kinds are used after init only.
    unsafe { type_object_size(rt, meta) }
}

/// Creates the mirror of `ty` (borrowed result: the mirror stays bound while `ty` lives).
///
/// # Safety
/// After init; `ty` has no C object.
pub(crate) unsafe fn create(rt: &mut Rt, ty: Gc<Type>) -> PyResult<*mut PyTypeObject> {
    let value = ty.value(rt);
    let meta = rt.type_of(value);
    // SAFETY: after init.
    let meta_tp = unsafe { type_to_c(rt, meta) }?;
    // SAFETY: after init.
    if let Some(op) = unsafe { crate::mirror::lookup(value) } {
        return Ok(op.cast());
    }
    // SAFETY: after init.
    let size = unsafe { type_object_size(rt, meta) };
    // SAFETY: after init; `meta_tp` is a valid type object.
    let op = unsafe { crate::mirror::alloc_object(rt, size, MirrorKind::Type, meta_tp) }?;
    // SAFETY: a fresh headed object; `ty` has no C object.
    unsafe { crate::mirror::bind(rt, op, value) };
    // SAFETY: a fresh bound mirror of `value`.
    if let Err(raised) = unsafe { kind_init(rt, op, value) } {
        // SAFETY: the mirror is ours alone; `kind_clear` copes with partial fields.
        unsafe {
            crate::mirror::unbind(op);
            crate::mirror::free_mirror(rt, op);
        }
        return Err(raised);
    }
    // SAFETY: our creation reference; a bound mirror at count 0 stays while `ty` lives.
    unsafe { refcnt::decref(op) };
    Ok(op.cast())
}

/// `KindOps::init` of `MirrorKind::Type`: fills a fresh mirror of the x2 type `value`.
unsafe fn kind_init(rt: &mut Rt, op: *mut PyObject, value: Value) -> PyResult<()> {
    let Some(ty) = Gc::<Type>::downcast(value) else {
        return Err(rt.raise(Exc::SystemError, "a type mirror of a non-type"));
    };
    let tp = op.cast::<PyTypeObject>();
    let heap = op.cast::<PyHeapTypeObject>();
    // SAFETY: a fresh zeroed `PyHeapTypeObject`-sized mirror (caller contract).
    unsafe {
        let fresh = attach_record(tp, Origin::Mirror);
        fresh.busy = true;
        let name = CString::new(type_name_text(ty)).unwrap_or_default();
        (*tp).tp_name = name.as_ptr();
        fresh.name = Some(name);
        (*tp).tp_cache = ty.header_ptr().as_ptr().cast();
        (*tp).tp_as_async = &raw mut (*heap).as_async;
        (*tp).tp_as_number = &raw mut (*heap).as_number;
        (*tp).tp_as_mapping = &raw mut (*heap).as_mapping;
        (*tp).tp_as_sequence = &raw mut (*heap).as_sequence;
        (*tp).tp_as_buffer = &raw mut (*heap).as_buffer;
        (*heap).ht_name = crate::mirror::try_new_ref(rt, ty.name.get())?;
        let qualname = ty.qualname.get();
        (*heap).ht_qualname = crate::mirror::try_new_ref(
            rt,
            if qualname.is_unbound() {
                ty.name.get()
            } else {
                qualname
            },
        )?;
        let result = fill_mirror(rt, tp, ty);
        if let Some(record) = super::record(tp) {
            record.busy = false;
            if result.is_ok() {
                record.version = ty.version.get();
            }
        }
        result
    }
}

/// The type object of `ty`, a Python class standing in for a CPython static type named
/// `qualified` (`module.Name`; the classes of the datetime C API over `_pydatetime`), with
/// the face of a static type: no `Py_TPFLAGS_HEAPTYPE` (so static C types may derive from
/// it, and `PyType_GetModule` refuses it), `qualified` as `tp_name` (`%T`, `_PyType_Name`),
/// CPython's `sizes` (`[tp_basicsize, tp_itemsize, tp_dictoffset, tp_weaklistoffset]`, also
/// `__basicsize__` and friends: C subtypes lay their fields out after the CPython struct), the
/// static type's slot bridges (`slots_rev::NEAREST`) and deallocator chain ends
/// ([`static_face_dealloc`]). Borrowed, like [`type_to_c`]'s result.
///
/// # Safety
/// After init.
pub(crate) unsafe fn present_as_static(
    rt: &mut Rt,
    ty: Gc<Type>,
    qualified: &str,
    sizes: [i64; 4],
) -> PyResult<*mut PyTypeObject> {
    // SAFETY: after init (caller contract).
    let tp = unsafe { type_to_c(rt, ty) }?;
    // SAFETY: a bound type object; its record owns `tp_name`.
    unsafe {
        let Some(record) = record(tp) else {
            return Ok(tp);
        };
        if record.origin != Origin::Mirror || record.static_face {
            return Ok(tp);
        }
        record.static_face = true;
        let name = CString::new(qualified).unwrap_or_default();
        (*tp).tp_name = name.as_ptr();
        record.name = Some(name);
        ty.c_sizes.set(Some(sizes));
        // The mirror was filled before the face: refill it as the static type.
        record.busy = true;
        let result = fill_mirror(rt, tp, ty);
        if let Some(record) = super::record(tp) {
            record.busy = false;
        }
        result?;
    }
    Ok(tp)
}

/// Calls `f` with the C references a bound type mirror owns that mirror references of its x2
/// type (`tp_base`, `tp_bases`, `tp_mro`, `tp_dict`, as [`fill_mirror`] last synced them),
/// for the C API's cycle detection (`cycles::owned`): their liveness comes from the x2
/// graph. Without them a class whose type object reached C stayed alive through its own
/// `tp_mro` (the tuple's mirror, counted by the type, holds the type). Fields that no longer
/// match the x2 type (it changed since the last fill) are not reported, and neither are the
/// fields of C-defined types, whose owners C code may have set.
///
/// # Safety
/// After init; `op` is a bound, headed type object.
pub(crate) unsafe fn visit_owned(op: *mut PyObject, f: &mut dyn FnMut(*mut PyObject)) {
    let tp = op.cast::<PyTypeObject>();
    // SAFETY: a valid type object (caller contract); the record reference ends here.
    if unsafe { record(tp) }.is_none_or(|record| record.origin != Origin::Mirror) {
        return;
    }
    // SAFETY: as above.
    let Some(ty) = (unsafe { type_of_c(tp) }) else {
        return;
    };
    // SAFETY: as above; each field is null or a counted reference.
    unsafe {
        let base = (*tp).tp_base;
        if !base.is_null() && type_of_c(base).is_some() && type_of_c(base) == ty.base.get() {
            f(base.cast());
        }
        // The head's value, not the bindings map: the collector holds the map while it asks.
        let mirrors = |field: *mut PyObject, value: Value| {
            !field.is_null()
                && crate::mirror::has_head(field)
                && crate::mirror::flags_of(field) & crate::mirror::MirrorFlags::BOUND != 0
                && (*crate::mirror::head(field)).value == value
        };
        for (field, value) in [
            ((*tp).tp_bases, ty.bases.get()),
            ((*tp).tp_mro, ty.mro.get()),
            ((*tp).tp_dict, ty.dict.get()),
        ] {
            if mirrors(field, value) {
                f(field);
            }
        }
    }
}

/// Breaks the cycle of a type mirror the collector found garbage (its x2 type died while
/// its own fields kept it counted, `cycles::clear_garbage`): releases `tp_mro`, whose tuple
/// holds the type, as CPython's `type_clear` does. `tp_base`, `tp_bases` and `tp_dict` stay:
/// instances in the same garbage are deallocated after this, through `subtype_dealloc`'s walk
/// of `tp_base` to their C base's deallocator; the rest goes when the count reaches zero
/// ([`kind_clear`]).
///
/// # Safety
/// After init; `op` is a held type mirror whose value died.
pub(crate) unsafe fn clear_owned(op: *mut PyObject) {
    let tp = op.cast::<PyTypeObject>();
    // SAFETY: a valid type object (caller contract); the record reference ends here.
    if unsafe { record(tp) }.is_none_or(|record| record.origin != Origin::Mirror) {
        return;
    }
    // SAFETY: the field is detached before it is released (releasing may run C
    // deallocators).
    unsafe {
        let mro = core::mem::replace(&mut (*tp).tp_mro, null_mut());
        refcnt::xdecref(mro);
    }
}

/// The C type object that lays out instances of `ty`: the nearest static or
/// extension-defined type on its `__base__` chain after itself (`PyBaseObject_Type` at
/// worst). The chain, not the MRO: in `class M(Mixin, Engine)` the layout is `Engine`'s.
///
/// # Safety
/// After init.
pub(crate) unsafe fn layout_base(rt: &Rt, ty: Gc<Type>) -> *mut PyTypeObject {
    for class in mro::base_chain(ty).skip(1) {
        // SAFETY: after init (caller contract).
        if let Some(op) = unsafe { crate::mirror::lookup(class.value(rt)) } {
            let tp = op.cast::<PyTypeObject>();
            // SAFETY: a bound type object.
            if unsafe { record(tp) }.is_none_or(|record| record.origin != Origin::Mirror) {
                return tp;
            }
        }
    }
    object_type()
}

/// Replaces the owned reference in `field` by a new reference to `value`'s C object unless
/// it already refers to it.
///
/// # Safety
/// After init; `field` holds null or an owned reference.
unsafe fn sync_field(rt: &mut Rt, field: *mut *mut PyObject, value: Value) -> PyResult<()> {
    // SAFETY: caller contract.
    unsafe {
        let current = *field;
        if !current.is_null() && crate::mirror::lookup(value) == Some(current) {
            return Ok(());
        }
        let fresh = crate::mirror::try_new_ref(rt, value)?;
        *field = fresh;
        refcnt::xdecref(current);
    }
    Ok(())
}

/// Fills (or refills) a mirror from its x2 type: flags, sizes and offsets from the layout
/// base, `tp_base`, `tp_bases`, `tp_dict`, reverse slots and the non-slot functions.
///
/// # Safety
/// After init; `tp` is a type mirror bound to `ty`.
pub(crate) unsafe fn fill_mirror(rt: &mut Rt, tp: *mut PyTypeObject, ty: Gc<Type>) -> PyResult<()> {
    // SAFETY: after init.
    let layout_tp = unsafe { layout_base(rt, ty) };
    let heap_class = ty.has_flags(TypeFlags::HEAP_TYPE);
    // SAFETY: a type mirror (caller contract); the record reference ends here.
    let static_face = unsafe { record(tp) }.is_some_and(|record| record.static_face);
    // SAFETY: valid type objects (caller contract); owned fields are swapped through
    // `sync_field`.
    unsafe {
        let mut flags = shared_bits(ty) | Py_TPFLAGS_READY | Py_TPFLAGS_HAVE_GC;
        (*tp).tp_basicsize = (*layout_tp).tp_basicsize;
        (*tp).tp_itemsize = (*layout_tp).tp_itemsize;
        if (*layout_tp).tp_dictoffset != 0 {
            (*tp).tp_dictoffset = (*layout_tp).tp_dictoffset;
        } else if heap_class && mro::has_instance_dict(ty) {
            flags |= Py_TPFLAGS_MANAGED_DICT;
            (*tp).tp_dictoffset = -1;
        } else {
            (*tp).tp_dictoffset = 0;
        }
        if (*layout_tp).tp_weaklistoffset != 0 {
            (*tp).tp_weaklistoffset = (*layout_tp).tp_weaklistoffset;
        } else if heap_class && mro::has_weakref(rt, ty) {
            flags |= Py_TPFLAGS_MANAGED_WEAKREF;
            (*tp).tp_weaklistoffset = MANAGED_WEAKREF_OFFSET;
        } else {
            (*tp).tp_weaklistoffset = 0;
        }
        if static_face {
            flags &= !Py_TPFLAGS_HEAPTYPE;
            // CPython's struct size (`present_as_static`), which C subtypes lay their fields
            // after; the mirror of an instance is sized by its datetime kind.
            if let Some([basic, item, _, _]) = ty.c_sizes.get() {
                (*tp).tp_basicsize = basic as isize;
                (*tp).tp_itemsize = item as isize;
            }
        }
        (*tp).tp_flags = flags;

        let base_tp = match ty.base.get() {
            Some(base) => type_to_c(rt, base)?,
            None => null_mut(),
        };
        if (*tp).tp_base != base_tp {
            if !base_tp.is_null() {
                refcnt::incref(base_tp.cast());
            }
            let old = (*tp).tp_base;
            (*tp).tp_base = base_tp;
            if !old.is_null() {
                refcnt::decref(old.cast());
            }
        }
        sync_field(rt, &raw mut (*tp).tp_bases, ty.bases.get())?;
        sync_field(rt, &raw mut (*tp).tp_dict, ty.dict.get())?;
        // C reads `tp_mro` directly (numpy's `_descr_from_subtype`); the tuple holds the type
        // itself, a cycle through C objects the collector explains ([`visit_owned`]).
        sync_field(rt, &raw mut (*tp).tp_mro, ty.mro.get())?;

        slots_rev::fill(rt, tp, ty)?;

        // A class statement's type allocates generically whatever its C base's `tp_alloc`
        // is (CPython's `type_new`).
        (*tp).tp_alloc = if heap_class {
            Some(PyType_GenericAlloc)
        } else {
            (*layout_tp).tp_alloc.or(Some(PyType_GenericAlloc))
        };
        (*tp).tp_free = Some(PyObject_GC_Del);
        // A static face ends the chains of its C subtypes' slots, which call it as their
        // base's (Cython's `tp_dealloc` of `_Timestamp` calls `datetime`'s).
        if static_face {
            (*tp).tp_dealloc = Some(static_face_dealloc);
            (*tp).tp_traverse = Some(static_face_traverse);
            (*tp).tp_clear = Some(static_face_clear);
        } else {
            (*tp).tp_dealloc = Some(subtype_dealloc);
            (*tp).tp_traverse = Some(subtype_traverse);
            (*tp).tp_clear = Some(subtype_clear);
        }
        (*tp).tp_is_gc = (*layout_tp).tp_is_gc;
        (*tp).tp_del = None;
        let keeps_call = (*layout_tp).tp_flags & Py_TPFLAGS_HAVE_VECTORCALL != 0
            && (*tp).tp_call.map(|f| f as *const c_void)
                == (*layout_tp).tp_call.map(|f| f as *const c_void);
        if keeps_call {
            (*tp).tp_flags |= Py_TPFLAGS_HAVE_VECTORCALL;
            (*tp).tp_vectorcall_offset = (*layout_tp).tp_vectorcall_offset;
        } else {
            (*tp).tp_vectorcall_offset = 0;
        }
        (*tp).tp_version_tag = ty.version.get();
    }
    Ok(())
}

/// Refreshes a type object whose x2 type changed since it was filled (mirrors and
/// spec-made heap types; statics never change).
///
/// # Safety
/// After init; `tp` is a valid type object.
pub(crate) unsafe fn refresh_type(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<()> {
    // SAFETY: valid type object (caller contract).
    let Some(record) = (unsafe { record(tp) }) else {
        return Ok(());
    };
    if record.busy || !matches!(record.origin, Origin::Mirror | Origin::CHeap) {
        return Ok(());
    }
    let origin = record.origin;
    let filled = record.version;
    // SAFETY: as above.
    let Some(ty) = (unsafe { type_of_c(tp) }) else {
        return Ok(());
    };
    if filled == ty.version.get() {
        return Ok(());
    }
    record.busy = true;
    let result = if origin == Origin::Mirror {
        // SAFETY: a mirror bound to `ty`.
        unsafe { fill_mirror(rt, tp, ty) }
    } else {
        // SAFETY: a spec-made heap type bound to `ty`: C bits stay, x2 bits follow `ty`,
        // slots follow the namespace (CPython's `update_slot`).
        unsafe {
            let own = Py_TPFLAGS_DISALLOW_INSTANTIATION;
            (*tp).tp_flags = ((*tp).tp_flags & (!SHARED_MASK | own))
                | (shared_bits(ty) & !own)
                | Py_TPFLAGS_READY
                | Py_TPFLAGS_HEAPTYPE;
            ty.c_flags.set(Some((*tp).tp_flags));
            slots_rev::fill(rt, tp, ty)
        }
    };
    // SAFETY: as above.
    if let Some(record) = unsafe { super::record(tp) } {
        record.busy = false;
        if result.is_ok() {
            record.version = ty.version.get();
        }
    }
    // SAFETY: as above.
    unsafe { (*tp).tp_version_tag = ty.version.get() };
    result
}

/// `KindOps::refresh` of `MirrorKind::Type`.
unsafe fn kind_refresh(rt: &mut Rt, op: *mut PyObject) {
    let had_exception = rt.is_pending();
    // SAFETY: a type object of this kind (KindOps contract).
    if unsafe { refresh_type(rt, op.cast()) }.is_err() && !had_exception {
        rt.clear_exception();
    }
}

/// `KindOps::bind` of `MirrorKind::Type`: a type object allocated by a metatype's
/// `tp_alloc` crosses into Python before `PyType_Ready`.
unsafe fn kind_bind(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: a type object of this kind (KindOps contract).
    let name = unsafe { super::c_name(op.cast()) };
    Err(rt.raise(
        Exc::SystemError,
        format_args!(
            "type object '{name}' was not created by PyType_FromSpec or readied by PyType_Ready"
        ),
    ))
}

/// `KindOps::clear` of `MirrorKind::Type`: releases the references the type object owns.
#[expect(
    clippy::used_underscore_binding,
    reason = "CPython's PyHeapTypeObject._ht_tpname"
)]
unsafe fn kind_clear(_rt: &mut Rt, op: *mut PyObject) {
    let tp = op.cast::<PyTypeObject>();
    let heap = op.cast::<PyHeapTypeObject>();
    // SAFETY: a type object of this kind whose last reference is gone; owned fields are
    // detached before they are released (releasing may run C deallocators).
    unsafe {
        let owned = [
            core::mem::replace(&mut (*tp).tp_base, null_mut()).cast::<PyObject>(),
            core::mem::replace(&mut (*tp).tp_dict, null_mut()),
            core::mem::replace(&mut (*tp).tp_bases, null_mut()),
            core::mem::replace(&mut (*tp).tp_mro, null_mut()),
            core::mem::replace(&mut (*heap).ht_name, null_mut()),
            core::mem::replace(&mut (*heap).ht_qualname, null_mut()),
            core::mem::replace(&mut (*heap).ht_slots, null_mut()),
            core::mem::replace(&mut (*heap).ht_module, null_mut()),
        ];
        (*tp).tp_name = c"?".as_ptr();
        (*tp).tp_doc = core::ptr::null();
        (*heap)._ht_tpname = null_mut();
        (*tp).tp_cache = null_mut();
        drop_record(tp);
        for reference in owned {
            refcnt::xdecref(reference);
        }
    }
}

/// The base of `op`'s type whose C slot (`slot` of a type) a mirror's slot chains to.
///
/// From a mirror's own slot (`from_face` false: `op`'s type is a class), the first type of the
/// base chain whose slot is neither `own` nor `face`. From a static face's slot (`from_face`:
/// a C subtype's slot calls its base's, Cython's `tp_dealloc` the `datetime` face's), the same
/// walk resumed after the nearest type whose slot is `face`, as CPython's `datetime_dealloc`
/// is the end of that chain; restarting at `type(op)` would call the C subtype's slot again.
///
/// # Safety
/// `op` is a valid object with a valid type.
unsafe fn chained_base(
    op: *mut PyObject,
    slot: impl Fn(*mut PyTypeObject) -> *const c_void,
    own: *const c_void,
    face: *const c_void,
    from_face: bool,
) -> *mut PyTypeObject {
    // SAFETY: valid type objects along the base chain (caller contract).
    unsafe {
        let mut base = (*op).ob_type;
        if from_face {
            while !base.is_null() && slot(base) != face {
                base = (*base).tp_base;
            }
        }
        while !base.is_null() && (slot(base) == own || slot(base) == face) {
            base = (*base).tp_base;
        }
        base
    }
}

/// `tp_dealloc` of `ty`.
unsafe fn dealloc_of(tp: *mut PyTypeObject) -> *const c_void {
    // SAFETY: a valid type object (caller contract).
    unsafe { (*tp).tp_dealloc }.map_or(core::ptr::null(), |f| f as *const c_void)
}

/// `tp_traverse` of `ty`.
unsafe fn traverse_of(tp: *mut PyTypeObject) -> *const c_void {
    // SAFETY: a valid type object (caller contract).
    unsafe { (*tp).tp_traverse }.map_or(core::ptr::null(), |f| f as *const c_void)
}

/// `tp_clear` of `ty`.
unsafe fn clear_of(tp: *mut PyTypeObject) -> *const c_void {
    // SAFETY: a valid type object (caller contract).
    unsafe { (*tp).tp_clear }.map_or(core::ptr::null(), |f| f as *const c_void)
}

/// The deallocator [`chained_base`] finds, or `type(op)`'s `tp_free` (the builtin mirror
/// release without one).
///
/// # Safety
/// `op` is a dying object.
unsafe fn chain_dealloc(op: *mut PyObject, base: *mut PyTypeObject) {
    // SAFETY: a dying object with a valid type (caller contract).
    unsafe {
        match base.as_ref().and_then(|base| base.tp_dealloc) {
            Some(dealloc) => dealloc(op),
            None => match (*(*op).ob_type).tp_free {
                Some(free) => free(op.cast()),
                None => crate::mirror::builtin_dealloc(op),
            },
        }
    }
}

/// `tp_dealloc` of mirrors (CPython's `subtype_dealloc`): chains to the deallocator of the
/// nearest base that has its own, and releases the instance's reference to a heap type
/// whose base is not one. Plain mirrors of x2 objects are freed as builtin mirrors.
///
/// # Safety
/// Called by `_Py_Dealloc`/deallocator chains with a dying object.
pub(crate) unsafe extern "C" fn subtype_dealloc(op: *mut PyObject) {
    // SAFETY: a dying object with a valid type (caller contract).
    unsafe {
        let tp = (*op).ob_type;
        let base = chained_base(
            op,
            |tp| dealloc_of(tp),
            subtype_dealloc as *const c_void,
            static_face_dealloc as *const c_void,
            false,
        );
        let needs_decref = (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE != 0
            && (base.is_null() || (*base).tp_flags & Py_TPFLAGS_HEAPTYPE == 0)
            && crate::mirror::flags_of(op) & crate::mirror::MirrorFlags::NATIVE != 0;
        let owner = tp.cast::<PyObject>();
        if needs_decref {
            refcnt::incref(owner);
        }
        chain_dealloc(op, base);
        if needs_decref {
            // The instance's own reference (taken by its allocation) and ours.
            refcnt::decref(owner);
            refcnt::decref(owner);
        }
    }
}

/// `tp_dealloc` of a static face (`present_as_static`): the end of a C subtype's
/// deallocator chain, as CPython's `datetime_dealloc` is (see [`chained_base`]).
///
/// # Safety
/// Called by `_Py_Dealloc`/deallocator chains with a dying object.
unsafe extern "C" fn static_face_dealloc(op: *mut PyObject) {
    // SAFETY: a dying object with a valid type (caller contract).
    unsafe {
        let base = chained_base(
            op,
            |tp| dealloc_of(tp),
            subtype_dealloc as *const c_void,
            static_face_dealloc as *const c_void,
            true,
        );
        chain_dealloc(op, base);
    }
}

/// `tp_traverse` of mirrors (CPython's `subtype_traverse`).
///
/// # Safety
/// Called by C traversal with a valid object.
unsafe extern "C" fn subtype_traverse(
    op: *mut PyObject,
    visit: visitproc,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: a valid object with a valid type (caller contract).
    unsafe {
        let tp = (*op).ob_type;
        let base = chained_base(
            op,
            |tp| traverse_of(tp),
            subtype_traverse as *const c_void,
            static_face_traverse as *const c_void,
            false,
        );
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE != 0
            && (base.is_null() || (*base).tp_flags & Py_TPFLAGS_HEAPTYPE == 0)
            && let Some(visit) = visit
        {
            let result = visit(tp.cast(), arg);
            if result != 0 {
                return result;
            }
        }
        match base.as_ref().and_then(|base| base.tp_traverse) {
            Some(traverse) => traverse(op, visit, arg),
            None => 0,
        }
    }
}

/// `tp_traverse` of a static face: the rest of a C subtype's traversal chain past the face
/// (see [`chained_base`]).
///
/// # Safety
/// Called by C traversal with a valid object.
unsafe extern "C" fn static_face_traverse(
    op: *mut PyObject,
    visit: visitproc,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: a valid object with a valid type (caller contract).
    unsafe {
        let base = chained_base(
            op,
            |tp| traverse_of(tp),
            subtype_traverse as *const c_void,
            static_face_traverse as *const c_void,
            true,
        );
        match base.as_ref().and_then(|base| base.tp_traverse) {
            Some(traverse) => traverse(op, visit, arg),
            None => 0,
        }
    }
}

/// `tp_clear` of mirrors (CPython's `subtype_clear`).
///
/// # Safety
/// Called by C code with a valid object.
unsafe extern "C" fn subtype_clear(op: *mut PyObject) -> c_int {
    // SAFETY: a valid object with a valid type (caller contract).
    unsafe { clear_chain(op, false) }
}

/// `tp_clear` of a static face: the rest of a C subtype's clear chain past the face (see
/// [`chained_base`]).
///
/// # Safety
/// Called by C code with a valid object.
unsafe extern "C" fn static_face_clear(op: *mut PyObject) -> c_int {
    // SAFETY: a valid object with a valid type (caller contract).
    unsafe { clear_chain(op, true) }
}

/// The `tp_clear` [`chained_base`] finds, run on `op`.
///
/// # Safety
/// `op` is a valid object.
unsafe fn clear_chain(op: *mut PyObject, from_face: bool) -> c_int {
    // SAFETY: a valid object with a valid type (caller contract).
    unsafe {
        let base = chained_base(
            op,
            |tp| clear_of(tp),
            subtype_clear as *const c_void,
            static_face_clear as *const c_void,
            from_face,
        );
        match base.as_ref().and_then(|base| base.tp_clear) {
            Some(clear) => clear(op),
            None => 0,
        }
    }
}
