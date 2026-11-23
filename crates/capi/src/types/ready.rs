//! `PyType_Ready` for extension types (CPython 3.15.2 `type_ready`).
//!
//! The C side follows CPython step by step (`tp_base` default, `ob_type`, `tp_bases`,
//! `tp_new` rules, `inherit_special`, the pre-header checks, slot inheritance over the MRO,
//! `type_ready_inherit_as_structs`, the `__hash__` rule, the post checks); the x2 side is one
//! `typeops::new_foreign_type` (base, MRO, subclass registration) whose namespace is then
//! filled like CPython's `type_ready_fill_dict` (`__new__`, slot wrappers, methods, members,
//! getsets), followed by one slot-table refresh.

use core::ffi::{CStr, c_char, c_int, c_ulong};
use core::ptr::{NonNull, null_mut};

use abi::{ObjKind, Value};
use objects::dict::{self, Dict};
use objects::slots::{self, Change};
use objects::tuple::{self, Tuple};
use objects::typeops::{self, ForeignTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, Name, PyResult, Rt, Type, cobject, intern, mro, string,
};

use super::builtin::{PyObject_Free, PyObject_HashNotImplemented, object_type};
use super::{
    Origin, attach_record, c_name, drop_record, ensure_ready, flags, name_tail, slots_fwd,
    str_value, type_of_c,
};
use crate::ffi::{
    _Py_TPFLAGS_MATCH_SELF, METH_COEXIST, Py_TPFLAGS_BASE_EXC_SUBCLASS, Py_TPFLAGS_BASETYPE,
    Py_TPFLAGS_BYTES_SUBCLASS, Py_TPFLAGS_DICT_SUBCLASS, Py_TPFLAGS_DISALLOW_INSTANTIATION,
    Py_TPFLAGS_HAVE_GC, Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_IMMUTABLETYPE, Py_TPFLAGS_ITEMS_AT_END,
    Py_TPFLAGS_LIST_SUBCLASS, Py_TPFLAGS_LONG_SUBCLASS, Py_TPFLAGS_MANAGED_DICT,
    Py_TPFLAGS_MANAGED_WEAKREF, Py_TPFLAGS_MAPPING, Py_TPFLAGS_PREHEADER, Py_TPFLAGS_READY,
    Py_TPFLAGS_READYING, Py_TPFLAGS_SEQUENCE, Py_TPFLAGS_TUPLE_SUBCLASS, Py_TPFLAGS_TYPE_SUBCLASS,
    Py_TPFLAGS_UNICODE_SUBCLASS, PyHeapTypeObject, PyObject, PyTypeObject, PyVarObject,
};
use crate::mirror::{HEAD_TAG_OBJECT, MirrorFlags, MirrorKind};
use crate::refcnt;

/// CPython's `MANAGED_WEAKREF_OFFSET` (`-4 * sizeof(PyObject *)`).
pub(crate) const MANAGED_WEAKREF_OFFSET: isize = -4 * size_of::<usize>() as isize;

/// The pattern-matching flags (`COLLECTION_FLAGS`).
const COLLECTION_FLAGS: c_ulong = Py_TPFLAGS_SEQUENCE | Py_TPFLAGS_MAPPING;

/// `PyType_Ready`: completes an extension type (static, or heap from a metatype's
/// `tp_alloc`) and creates its x2 type; 0, or -1 with an exception.
///
/// # Safety
/// `tp` is a valid type object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyType_Ready(tp: *mut PyTypeObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if tp.is_null() {
        let _raised = rt.raise(Exc::SystemError, "bad argument to internal function");
        return -1;
    }
    // SAFETY: valid type object (caller contract).
    crate::mirror::ret_int(unsafe { ready(rt, tp) })
}

/// The items of a tuple object read from its `PyTupleObject` layout, without binding it.
///
/// # Safety
/// `op` is a valid tuple-layout object.
unsafe fn tuple_items(op: *mut PyObject) -> Vec<*mut PyObject> {
    // SAFETY: a tuple object keeps CPython's layout with materialized items (ADR 0053).
    unsafe {
        let count = super::size_of_ssize((*op.cast::<PyVarObject>()).ob_size);
        let items = op
            .byte_add(core::mem::offset_of!(crate::tuple::PyTupleObject, ob_item))
            .cast::<*mut PyObject>();
        (0..count).map(|index| items.add(index).read()).collect()
    }
}

/// What `type_ready_set_new` decided about `__new__`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NewRule {
    /// Add the `tp_new` wrapper (unless the dict has `__new__`).
    Wrap,
    /// Nothing to add.
    Keep,
}

/// CPython's `type_ready_set_new` (initial readying).
///
/// # Safety
/// `tp` is a valid type object with its final `tp_base`.
unsafe fn set_new(tp: *mut PyTypeObject) -> NewRule {
    // SAFETY: valid type objects (caller contract).
    unsafe {
        let base = (*tp).tp_base;
        if (*tp).tp_new.is_none()
            && base == object_type()
            && (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0
        {
            (*tp).tp_flags |= Py_TPFLAGS_DISALLOW_INSTANTIATION;
        }
        if (*tp).tp_flags & Py_TPFLAGS_DISALLOW_INSTANTIATION != 0 {
            (*tp).tp_new = None;
            return NewRule::Keep;
        }
        if (*tp).tp_new.is_some() {
            return NewRule::Wrap;
        }
        if !base.is_null() {
            (*tp).tp_new = (*base).tp_new;
        }
        NewRule::Keep
    }
}

/// CPython's `inherit_special`: GC flags with traverse/clear, the pre-header bits, sizes,
/// offsets, the fast-subclass bits (from the base's x2 MRO) and the inheritable C flags.
///
/// # Safety
/// After init; `tp` and `base` are valid type objects, `base` bound to `base_ty`.
#[expect(
    clippy::used_underscore_items,
    reason = "CPython's _Py_TPFLAGS_MATCH_SELF"
)]
unsafe fn inherit_special(
    rt: &Rt,
    tp: *mut PyTypeObject,
    base: *mut PyTypeObject,
    base_ty: Gc<Type>,
) {
    // SAFETY: valid type objects (caller contract).
    unsafe {
        if (*tp).tp_flags & Py_TPFLAGS_HAVE_GC == 0
            && (*base).tp_flags & Py_TPFLAGS_HAVE_GC != 0
            && (*tp).tp_traverse.is_none()
            && (*tp).tp_clear.is_none()
        {
            (*tp).tp_flags |= Py_TPFLAGS_HAVE_GC;
            if (*tp).tp_traverse.is_none() {
                (*tp).tp_traverse = (*base).tp_traverse;
            }
            if (*tp).tp_clear.is_none() {
                (*tp).tp_clear = (*base).tp_clear;
            }
        }
        (*tp).tp_flags |= (*base).tp_flags & Py_TPFLAGS_PREHEADER;
        if (*tp).tp_basicsize == 0 {
            (*tp).tp_basicsize = (*base).tp_basicsize;
        }
        if (*tp).tp_itemsize == 0 {
            (*tp).tp_itemsize = (*base).tp_itemsize;
        }
        if (*tp).tp_weaklistoffset == 0 {
            (*tp).tp_weaklistoffset = (*base).tp_weaklistoffset;
        }
        if (*tp).tp_dictoffset == 0 {
            (*tp).tp_dictoffset = (*base).tp_dictoffset;
        }
        let checks = [
            (BuiltinType::BaseException, Py_TPFLAGS_BASE_EXC_SUBCLASS),
            (BuiltinType::Type, Py_TPFLAGS_TYPE_SUBCLASS),
            (BuiltinType::Int, Py_TPFLAGS_LONG_SUBCLASS),
            (BuiltinType::Bytes, Py_TPFLAGS_BYTES_SUBCLASS),
            (BuiltinType::Str, Py_TPFLAGS_UNICODE_SUBCLASS),
            (BuiltinType::Tuple, Py_TPFLAGS_TUPLE_SUBCLASS),
            (BuiltinType::List, Py_TPFLAGS_LIST_SUBCLASS),
            (BuiltinType::Dict, Py_TPFLAGS_DICT_SUBCLASS),
        ];
        let mut bits = 0;
        if let Some(&(_, bit)) = checks
            .iter()
            .find(|&&(builtin, _)| mro::is_subtype(base_ty, rt.ty(builtin)))
        {
            bits |= bit;
        }
        bits |= (*base).tp_flags & (_Py_TPFLAGS_MATCH_SELF | Py_TPFLAGS_ITEMS_AT_END);
        (*tp).tp_flags |= bits;
    }
}

/// CPython's `type_ready_preheader`: managed dict and weakref offsets.
///
/// # Safety
/// `tp` is a valid type object.
unsafe fn preheader(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<()> {
    // SAFETY: valid type object (caller contract).
    unsafe {
        let name = c_name(tp);
        let flags = (*tp).tp_flags;
        if flags & Py_TPFLAGS_MANAGED_DICT != 0 {
            if (*tp).tp_dictoffset > 0 || (*tp).tp_dictoffset < -1 {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "type {name} has the Py_TPFLAGS_MANAGED_DICT flag but tp_dictoffset is set"
                    ),
                ));
            }
            if flags & Py_TPFLAGS_HAVE_GC == 0 {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("type {name} has the Py_TPFLAGS_MANAGED_DICT flag but not Py_TPFLAGS_HAVE_GC flag"),
                ));
            }
            (*tp).tp_dictoffset = -1;
        }
        if flags & Py_TPFLAGS_MANAGED_WEAKREF != 0 {
            if (*tp).tp_weaklistoffset != 0 && (*tp).tp_weaklistoffset != MANAGED_WEAKREF_OFFSET {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("type {name} has the Py_TPFLAGS_MANAGED_WEAKREF flag but tp_weaklistoffset is set"),
                ));
            }
            if flags & Py_TPFLAGS_HAVE_GC == 0 {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("type {name} has the Py_TPFLAGS_MANAGED_WEAKREF flag but not Py_TPFLAGS_HAVE_GC flag"),
                ));
            }
            (*tp).tp_weaklistoffset = MANAGED_WEAKREF_OFFSET;
        }
    }
    Ok(())
}

/// The x2 instance layout of an extension type whose best base is `best` (contract §9):
/// over `object`, a Python class whose solid base is `object` (one adding at most a
/// `__dict__`, such as `_pydatetime.tzinfo`: CPython's base there is a C type of
/// `sizeof(PyObject)`), or another C layout, instances are `CObject` blocks of `tp_basicsize`
/// bytes (a type adding no C fields to its base keeps the base's layout, so it is no solid
/// base); over a
/// builtin layout, the builtin's family (the C payload lives in the mirror). A dict field is
/// added when instances have a dict.
///
/// # Safety
/// `tp` is a valid type object after `inherit_special`/`preheader`; `best_tp` is `best`'s C
/// type object.
unsafe fn foreign_layout(
    rt: &Rt,
    tp: *mut PyTypeObject,
    best: Gc<Type>,
    best_tp: *mut PyTypeObject,
) -> InstanceLayout {
    // SAFETY: valid type objects (caller contract).
    let (basic, item, dict_offset, best_basic, best_item) = unsafe {
        (
            (*tp).tp_basicsize,
            (*tp).tp_itemsize,
            (*tp).tp_dictoffset,
            (*best_tp).tp_basicsize,
            (*best_tp).tp_itemsize,
        )
    };
    let base_layout = best.layout();
    let object = rt.ty(BuiltinType::Object);
    let over_object =
        base_layout.kind == Some(ObjKind::Instance) && mro::solid_base(best) == object;
    let mut layout = if over_object || base_layout.kind == Some(ObjKind::CObject) {
        if best != object && basic == best_basic && item == best_item {
            base_layout
        } else {
            let size = u32::try_from(basic)
                .unwrap_or(u32::MAX)
                .max(cobject::BARE_SIZE);
            let (fields, dict_field) = if base_layout.has_dict() {
                (base_layout.fields, base_layout.dict_field)
            } else {
                (0, InstanceLayout::NO_FIELD)
            };
            cobject::layout(fields, dict_field, size)
        }
    } else {
        base_layout
    };
    if dict_offset != 0 && !layout.has_dict() {
        layout.dict_field = layout.fields;
        layout.fields += 1;
    }
    layout
}

/// Inserts `value` under the C string `name` unless the namespace has it (`setdefault`), or
/// unconditionally when `force`; `doc_pending` makes an x2-inserted `__doc__` yield to a C
/// descriptor named `__doc__`, as CPython sets `__doc__` after the tables.
fn put(
    rt: &mut Rt,
    ns: Gc<Dict>,
    key: Value,
    value: Value,
    force: bool,
    doc_pending: &mut bool,
) -> PyResult<()> {
    let is_doc = *doc_pending && key == rt.name(Name::Doc);
    if force || is_doc || dict::lookup(rt, ns, key)?.is_none() {
        if is_doc {
            *doc_pending = false;
        }
        dict::setitem(rt, ns, key, value)?;
    }
    Ok(())
}

/// An interned key from a C name.
///
/// # Safety
/// `name` is a NUL-terminated string.
unsafe fn key_of(rt: &mut Rt, name: *const c_char) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    let text = unsafe { str_value(rt, name) }?;
    match Gc::<string::Str>::downcast(text) {
        Some(text) => intern::intern(rt, text),
        None => Ok(text),
    }
}

/// CPython's `type_add_methods`/`type_add_members`/`type_add_getset` over the C tables.
///
/// # Safety
/// After init; `tp` is a valid type object bound to `ty`, its tables sentinel-terminated.
unsafe fn add_tables(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ty: Gc<Type>,
    ns: Gc<Dict>,
    doc_pending: &mut bool,
) -> PyResult<()> {
    // SAFETY: the tables are valid and sentinel-terminated (caller contract).
    unsafe {
        let mut method = (*tp).tp_methods;
        while !method.is_null() && !(*method).ml_name.is_null() {
            let key = key_of(rt, (*method).ml_name)?;
            let value = crate::descr::method_value(rt, ty, method)?;
            put(
                rt,
                ns,
                key,
                value,
                (*method).ml_flags & METH_COEXIST != 0,
                doc_pending,
            )?;
            method = method.add(1);
        }
        let mut member = (*tp).tp_members;
        while !member.is_null() && !(*member).name.is_null() {
            let key = key_of(rt, (*member).name)?;
            let value = crate::descr::member_value(rt, ty, member)?;
            put(rt, ns, key, value, false, doc_pending)?;
            member = member.add(1);
        }
        let mut getset = (*tp).tp_getset;
        while !getset.is_null() && !(*getset).name.is_null() {
            let key = key_of(rt, (*getset).name)?;
            let value = crate::descr::getset_value(rt, ty, getset)?;
            put(rt, ns, key, value, false, doc_pending)?;
            getset = getset.add(1);
        }
    }
    Ok(())
}

/// Readies `tp` (see [`PyType_Ready`]); a type that is ready already succeeds at once.
///
/// # Safety
/// After init; `tp` is a valid type object.
pub(crate) unsafe fn ready(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<()> {
    // SAFETY: valid type object (caller contract).
    unsafe {
        if type_of_c(tp).is_some() {
            if (*tp).tp_flags & Py_TPFLAGS_READY != 0 || (*tp).tp_flags & Py_TPFLAGS_READYING == 0 {
                return Ok(());
            }
        } else {
            // A READY bit without a binding is left from an interpreter that ended.
            (*tp).tp_flags &= !Py_TPFLAGS_READY;
        }
        if (*tp).tp_flags & Py_TPFLAGS_READYING != 0 {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!("type {} is being readied", c_name(tp)),
            ));
        }
        let headed = crate::mirror::has_head(tp.cast());
        if headed {
            let head = crate::mirror::head(tp.cast());
            if (*head).tag != HEAD_TAG_OBJECT || (*head).kind != MirrorKind::Type {
                return Err(rt.raise(
                    Exc::SystemError,
                    "PyType_Ready of an object that is not a type object",
                ));
            }
            if (*head).flags & (MirrorFlags::BOUND | MirrorFlags::IMMEDIATE) != 0 {
                return Ok(());
            }
            if (*head).flags & MirrorFlags::ORPHAN != 0 {
                // The type object of a class the collector freed while C objects of it were
                // still being deallocated (`gc_hooks::orphan`): its C fields stay usable, but
                // it has no x2 type to give Python, and readying it again would make another.
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("type {} was collected", c_name(tp)),
                ));
            }
        }
        if !headed && (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            // A static type has per-interpreter contents (ADR 0113): pristine in every other
            // interpreter, which readies it itself.
            crate::binding::static_type(tp);
        }
        if (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE == 0 {
            (*tp).tp_flags |= Py_TPFLAGS_IMMUTABLETYPE;
        }
        (*tp).tp_flags |= Py_TPFLAGS_READYING;
        let result = ready_steps(rt, tp, headed);
        (*tp).tp_flags &= !Py_TPFLAGS_READYING;
        if result.is_err() && type_of_c(tp).is_some() {
            unbind_failed(rt, tp, headed);
        }
        result
    }
}

/// Undoes the binding of a type whose readying failed after its x2 type was created.
///
/// # Safety
/// After init; `tp` is a valid type object bound by [`ready_steps`].
unsafe fn unbind_failed(rt: &Rt, tp: *mut PyTypeObject, headed: bool) {
    // SAFETY: caller contract.
    unsafe {
        if headed {
            crate::mirror::unbind(tp.cast());
        } else if let Some(ty) = type_of_c(tp) {
            crate::mirror::bindings_remove(crate::state(), ty.value(rt).addr());
        }
        (*tp).tp_cache = null_mut();
        drop_record(tp);
    }
}

/// The steps of `type_ready` (see the module docs).
///
/// # Safety
/// After init; `tp` is a valid, unbound type object marked READYING.
#[expect(clippy::too_many_lines, reason = "CPython's type_ready, step by step")]
unsafe fn ready_steps(rt: &mut Rt, tp: *mut PyTypeObject, headed: bool) -> PyResult<()> {
    // SAFETY: valid type object (caller contract); every pointer read below comes from it or
    // from type objects it refers to, which C keeps alive.
    unsafe {
        if (*tp).tp_name.is_null() {
            return Err(rt.raise(Exc::SystemError, "Type does not define the tp_name field."));
        }
        let heap = (*tp).tp_flags & Py_TPFLAGS_HEAPTYPE != 0;
        let name = c_name(tp);

        // tp_base, its readiness, ob_type.
        if (*tp).tp_base.is_null() {
            (*tp).tp_base = object_type();
            if heap {
                refcnt::incref(object_type().cast());
            }
        }
        let base = (*tp).tp_base;
        let base_ty = ensure_ready(rt, base)?;
        if (*tp).ob_base.ob_base.ob_type.is_null() {
            (*tp).ob_base.ob_base.ob_type = (*base).ob_base.ob_base.ob_type;
        }
        let meta_ty = ensure_ready(rt, (*tp).ob_base.ob_base.ob_type)?;

        // tp_bases (readying C bases first; the tuple is read without binding it).
        let bases_value = if (*tp).tp_bases.is_null() {
            let base_value = base_ty.value(rt);
            tuple::from_slice(rt, &[base_value])?
        } else {
            let bases_op = (*tp).tp_bases;
            let bases_type = (*bases_op).ob_type;
            if !bases_type.is_null() && (*bases_type).tp_flags & Py_TPFLAGS_TUPLE_SUBCLASS != 0 {
                for item in tuple_items(bases_op) {
                    if !item.is_null() && crate::mirror::is_type_object(item) {
                        ensure_ready(rt, item.cast())?;
                    }
                }
            }
            crate::mirror::value(rt, bases_op)?
        };
        let Some(bases_tuple) = Gc::<Tuple>::downcast(bases_value) else {
            return Err(rt.raise(Exc::TypeError, "tp_bases must be a tuple"));
        };
        let mut bases = Vec::with_capacity(tuple::len(bases_tuple));
        for index in 0..tuple::len(bases_tuple) {
            match Gc::<Type>::downcast(tuple::item(bases_tuple, index)) {
                Some(class) => bases.push(class),
                None => return Err(rt.raise(Exc::TypeError, "bases must be types")),
            }
        }

        // tp_new, inheritance of the special fields, pre-header.
        let new_rule = set_new(tp);
        inherit_special(rt, tp, base, base_ty);
        preheader(rt, tp)?;

        // The x2 type.
        let best = mro::ready_best_base(rt, bases_tuple)?;
        let best_tp = super::type_to_c(rt, best)?;
        let layout = foreign_layout(rt, tp, best, best_tp);
        // Every C type is a non-heap type for x2 (ADR 0072): its stored name is CPython's
        // `tp_name` (which x2's messages show), `__name__`/`__module__` derive from it, and its
        // `__doc__`/`__text_signature__` derive from the internal docstring.
        let own_flags = flags::x2_flags(tp).without(objects::TypeFlags::HEAP_TYPE);
        let namespace_value = if (*tp).tp_dict.is_null() {
            dict::new(rt)?
        } else {
            crate::mirror::value(rt, (*tp).tp_dict)?
        };
        let Some(ns) = Gc::<Dict>::downcast(namespace_value) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("type {name} has a tp_dict that is not a dict"),
            ));
        };
        let doc_key = rt.name(Name::Doc);
        let mut doc_pending = dict::lookup(rt, ns, doc_key)?.is_none();
        let doc = if (*tp).tp_doc.is_null() {
            Value::NONE
        } else {
            string::from_str(rt, &CStr::from_ptr((*tp).tp_doc).to_string_lossy())?
        };
        let heap_type = tp.cast::<PyHeapTypeObject>();
        let type_name = string::from_str(rt, &name)?;
        let held_qualname = if heap && headed {
            (*heap_type).ht_qualname
        } else {
            null_mut()
        };
        let qualname = if held_qualname.is_null() {
            string::from_str(rt, name_tail(&name))?
        } else {
            crate::mirror::value(rt, held_qualname)?
        };
        let spec = ForeignTypeSpec {
            name: type_name,
            qualname,
            module: Value::UNBOUND,
            doc,
            metatype: meta_ty,
            bases: &bases,
            layout,
            flags: own_flags,
            namespace: ns,
            native_data: Value::UNBOUND,
            c_sizes: Some([
                (*tp).tp_basicsize as i64,
                (*tp).tp_itemsize as i64,
                (*tp).tp_dictoffset as i64,
                (*tp).tp_weaklistoffset as i64,
            ]),
        };
        let ty = typeops::new_foreign_type(rt, &spec)?;
        if ty.base.get() != Some(base_ty) {
            rt.barrier(ty);
            ty.c_base.set(Some(base_ty));
        }
        let ty_value = ty.value(rt);

        // Binding.
        (*tp).tp_cache = ty.header_ptr().as_ptr().cast();
        if headed {
            crate::mirror::bind(rt, tp.cast(), ty_value);
        } else {
            crate::mirror::bindings_insert(
                crate::state(),
                ty_value.addr(),
                NonNull::new_unchecked(tp.cast()),
            );
            crate::add_root(ty_value);
        }
        // A spec-made type has its record (owning `tp_name`/`tp_doc`) already.
        let origin = if headed {
            Origin::CHeap
        } else {
            Origin::CStatic
        };
        let record = match super::record(tp) {
            Some(record) => record,
            None => attach_record(tp, origin),
        };
        record.origin = origin;
        record.version = ty.version.get();

        // Static types cannot have heap bases (type_ready_mro).
        if !heap {
            for class in mro::mro_types(ty).skip(1) {
                let class_tp = super::type_to_c(rt, class)?;
                if (*class_tp).tp_flags & Py_TPFLAGS_HEAPTYPE != 0 {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "type '{:.100}' is not dynamically allocated but its base type '{:.100}' is dynamically allocated",
                            name,
                            c_name(class_tp)
                        ),
                    ));
                }
            }
        }

        // tp_dict, tp_bases, tp_mro (owned references; C reads them directly).
        if (*tp).tp_dict.is_null() {
            (*tp).tp_dict = crate::mirror::try_new_ref(rt, namespace_value)?;
        }
        if (*tp).tp_bases.is_null() {
            (*tp).tp_bases = crate::mirror::try_new_ref(rt, bases_value)?;
        }
        if (*tp).tp_mro.is_null() {
            (*tp).tp_mro = crate::mirror::try_new_ref(rt, ty.mro.get())?;
        }

        // type_ready_fill_dict.
        if new_rule == NewRule::Wrap {
            slots_fwd::add_tp_new_wrapper(rt, tp, ty)?;
        } else if let Some(tp_new) = (*tp).tp_new
            && layout.kind == Some(ObjKind::CObject)
        {
            // A type whose instances are C blocks, with an inherited tp_new whose `__new__` an
            // MRO lookup would find as x2's own `object.__new__` (a type over object without
            // Py_tp_new): CPython's lookup finds `object.__new__` running the inherited C
            // function (`object_new`: allocation through `tp_alloc`), while x2's own makes
            // x2 instances. The type gets the wrapper of its C tp_new, bound to `object` for
            // CPython's checks and messages. (Types with x2-family instances keep x2's
            // `object.__new__`, which is what the inherited bridge runs for them anyway.)
            let object = rt.ty(BuiltinType::Object);
            let found = mro::lookup_name(rt, ty, Name::New);
            if found.is_some() && found == mro::lookup_name(rt, object, Name::New) {
                let wrapper = slots_fwd::new_wrapper_value(rt, tp_new, object)?;
                let key = rt.name(Name::New);
                dict::setitem(rt, ns, key, wrapper)?;
            }
        }
        slots_fwd::add_operators(rt, tp, ty)?;
        add_tables(rt, tp, ty, ns, &mut doc_pending)?;

        // type_ready_inherit.
        for class in mro::mro_types(ty).skip(1) {
            let class_tp = super::type_to_c(rt, class)?;
            slots_fwd::inherit_slots(rt, tp, class_tp)?;
            if (*tp).tp_flags & COLLECTION_FLAGS == 0 {
                (*tp).tp_flags |= (*class_tp).tp_flags & COLLECTION_FLAGS;
            }
        }
        if (*tp).tp_as_async.is_null() {
            (*tp).tp_as_async = (*base).tp_as_async;
        }
        if (*tp).tp_as_number.is_null() {
            (*tp).tp_as_number = (*base).tp_as_number;
        }
        if (*tp).tp_as_sequence.is_null() {
            (*tp).tp_as_sequence = (*base).tp_as_sequence;
        }
        if (*tp).tp_as_mapping.is_null() {
            (*tp).tp_as_mapping = (*base).tp_as_mapping;
        }
        if (*tp).tp_as_buffer.is_null() {
            (*tp).tp_as_buffer = (*base).tp_as_buffer;
        }
        // SAFETY: `tp` is `ty`'s type object, its suites inherited.
        slots_fwd::record_slot_gaps(rt, tp, ty)?;
        let gc = (*tp).tp_flags & Py_TPFLAGS_HAVE_GC != 0;
        let plain_free: unsafe extern "C" fn(*mut core::ffi::c_void) = PyObject_Free;
        let free_is_plain = (*tp)
            .tp_free
            .is_none_or(|free| core::ptr::fn_addr_eq(free, plain_free));
        if gc && (*tp).tp_flags & Py_TPFLAGS_BASETYPE != 0 && free_is_plain {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("type '{name:.100}' participates in gc and is a base type but has inappropriate tp_free slot"),
            ));
        }

        // type_ready_set_hash.
        if (*tp).tp_hash.is_none() {
            let hash_key = rt.name(Name::Hash);
            if dict::lookup(rt, ns, hash_key)?.is_none() {
                dict::setitem(rt, ns, hash_key, Value::NONE)?;
                (*tp).tp_hash = Some(PyObject_HashNotImplemented);
            }
        }

        // type_ready_managed_dict, type_ready_post_checks.
        if (*tp).tp_flags & Py_TPFLAGS_MANAGED_DICT != 0 && !heap {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!("type {name} has the Py_TPFLAGS_MANAGED_DICT flag but not Py_TPFLAGS_HEAPTYPE flag"),
            ));
        }
        if gc && (*tp).tp_traverse.is_none() {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!(
                    "type {name} has the Py_TPFLAGS_HAVE_GC flag but has no traverse function"
                ),
            ));
        }
        if (*tp).tp_flags & Py_TPFLAGS_MANAGED_DICT != 0 {
            if (*tp).tp_dictoffset != -1 {
                return Err(rt.raise(
                    Exc::SystemError,
                    format_args!("type {name} has the Py_TPFLAGS_MANAGED_DICT flag but tp_dictoffset is set to incompatible value"),
                ));
            }
        } else if (*tp).tp_dictoffset < size_of::<PyObject>() as isize
            && (*tp).tp_dictoffset + (*tp).tp_basicsize <= 0
        {
            return Err(rt.raise(
                Exc::SystemError,
                format_args!("type {name} has a tp_dictoffset that is too small"),
            ));
        }

        // A type left without tp_new cannot be called (CPython's type_call tests tp_new; x2
        // tests the flag, which subclasses do not inherit, as they do not inherit a NULL
        // tp_new once their own `__new__` lookup finds one).
        if (*tp).tp_new.is_none() {
            ty.flags
                .set(ty.flags().union(objects::TypeFlags::DISALLOW_INSTANTIATION));
        }
        // The x2 slot table sees the filled namespace; the C type is ready.
        slots::type_modified(rt, ty, Change::Hierarchy)?;
        (*tp).tp_flags |= Py_TPFLAGS_READY;
        ty.c_flags.set(Some((*tp).tp_flags));
        (*tp).tp_version_tag = ty.version.get();
        if let Some(record) = super::record(tp) {
            record.version = ty.version.get();
        }
    }
    Ok(())
}
