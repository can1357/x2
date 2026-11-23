//! Reverse slot bridges: the C slots of a type mirror call the x2 type's special methods.
//!
//! [`fill`] gives a `PyTypeObject` (a mirror of an x2 class or runtime type, or a static
//! builtin `Py*_Type`) a non-null `tp_*`/`nb_*`/`sq_*`/`mp_*`/`am_*`/`bf_*` slot exactly where
//! CPython's `update_one_slot` would: per C slot, the special methods the slot table maps to it
//! are looked up in the type's MRO; when they all come from the same C slot of an extension type
//! (a forward wrapper, [`super::slots_fwd`]) that C function is stored, when they come from a
//! builtin type its bridge is stored (so `PyFloat_Type.tp_richcompare` and a Python subclass of
//! `float` share the pointer and C code calling it on a subclass instance runs `float`'s
//! comparison), otherwise the generic port of CPython's `slot_*` function, which looks the
//! method up on `type(self)` at each call.
//!
//! All bridges are one family of functions generic over `B`: a [`BuiltinType`] index with
//! dedicated bridges (call that builtin's own special method, as its C slot would),
//! [`NEAREST`] (the same for the static type nearest to the receiver, resolved at call time:
//! every other builtin, native modules' static types such as `weakref.ref`, and the Python
//! classes presented as CPython static types), or
//! [`GENERIC`] (CPython's `slot_*`: dispatch on `type(self)`, with `SLOT1BINFULL`'s
//! reflected-operand rules for binary operators).

use core::ffi::{c_int, c_void};
use core::ptr::null;

use abi::{ObjKind, Value, rooted};
use objects::descr::NativeFunction;
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, RichOp, Rt, Slot, Type, TypeFlags, attribute, call,
    compare, container, hashing, int, intern, mro, number,
};
use objects::{MethodKind, NativeFn};

use super::slotdefs::{SlotDef, groups, slot_ptr};
use super::slots_fwd::foreign_slot_of;
use crate::ffi::{
    Py_buffer, Py_hash_t, Py_mp_length, Py_ssize_t, Py_tp_hash, Py_tp_iternext, PyNumberMethods,
    PyObject, PyTypeObject,
};
use crate::{ffi, mirror};

use crate::object::{
    _PyObject_NextNotImplemented as next_not_implemented, PyObject_GenericGetAttr,
    PyObject_GenericSetAttr, PyObject_HashNotImplemented,
};

/// The `B` of the generic bridges: CPython's `slot_*` functions (dispatch on `type(self)`).
pub const GENERIC: u8 = u8::MAX;

/// The `B` of the bridges of static types without dedicated bridges: the special method of
/// the receiver's nearest static type ([`static_owner`]: the first builtin or static-face
/// class on the MRO of `type(self)`, or of the `subtype` argument of `tp_new`), as that
/// type's C slot would run it. C code calls a base's slot on a subtype that overrides the
/// method (`PyExc_Exception->tp_init(self, ...)` from an extension exception's own
/// `tp_init`, `PyProperty_Type.tp_descr_get` from pybind11's `static_property`,
/// `PyDateTime_DateTimeType->tp_new(NaTType, ...)` from pandas' `_NaT`), where the generic
/// bridge would run the override again. One family serves all those types: a family per
/// builtin would multiply the bridge code by the number of builtins.
pub const NEAREST: u8 = u8::MAX - 1;

/// The builtin types with dedicated bridges: C code calls their slots on explicit types
/// (`PyFloat_Type.tp_richcompare(a, b)`, `PyBaseObject_Type.tp_new(t, args, kw)`) often enough
/// that resolving the owner at call time is not worth it. Slots of other builtin types get
/// the [`NEAREST`] bridges.
const DEDICATED: &[BuiltinType] = &[
    BuiltinType::Object,
    BuiltinType::Type,
    BuiltinType::Int,
    BuiltinType::Bool,
    BuiltinType::Float,
    BuiltinType::Complex,
    BuiltinType::Str,
    BuiltinType::Bytes,
    BuiltinType::ByteArray,
    BuiltinType::MemoryView,
    BuiltinType::List,
    BuiltinType::Tuple,
    BuiltinType::Dict,
    BuiltinType::Set,
    BuiltinType::FrozenSet,
    BuiltinType::FrozenDict,
    BuiltinType::Range,
    BuiltinType::Slice,
];

/// Fills every slot of `tp` from the x2 type `ty` (CPython's `update_one_slot` for each C
/// slot), writing only through `tp`'s suite pointers (null suites are skipped). A static-face
/// mirror (`mirror::present_as_static`) gets the [`NEAREST`] bridges where a class gets the
/// generic ones: its Python methods are a CPython static type's C slots.
///
/// # Safety
/// After init; `tp` is a valid type object whose suite pointers are null or point to suites
/// it owns, and whose x2 type is `ty`.
pub unsafe fn fill(rt: &mut Rt, tp: *mut PyTypeObject, ty: Gc<Type>) -> PyResult<()> {
    // SAFETY: a valid type object (caller contract); the record is read once here.
    let static_face = unsafe { super::record(tp) }.is_some_and(|record| record.static_face);
    // SAFETY: forwarded caller contract.
    unsafe { fill_slots(rt, tp, ty, false, static_face) }
}

unsafe fn fill_slots(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    ty: Gc<Type>,
    builtin_slots: bool,
    static_face: bool,
) -> PyResult<()> {
    for group in groups() {
        // SAFETY: a valid type object (caller contract).
        let ptr = unsafe { slot_ptr(tp, &group[0]) };
        if ptr.is_null() {
            continue;
        }
        let function = resolve(rt, ty, group, builtin_slots, static_face)?;
        // SAFETY: the slot's field inside `tp` or one of its suites.
        unsafe { *ptr = function };
    }
    Ok(())
}

/// [`fill`] for a static builtin type object (`PyLong_Type`, ...), using its ready slot cache.
///
/// # Safety
/// As for [`fill`]; `tp` must be the static of `builtin`.
pub unsafe fn fill_builtin(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    builtin: BuiltinType,
) -> PyResult<()> {
    let ty = rt.ty(builtin);
    // SAFETY: forwarded caller contract; the builtin's slot cache is ready.
    unsafe { fill_slots(rt, tp, ty, true, false) }
}

/// The generic `tp_setattro` (CPython's `slot_tp_setattro`), which `hackcheck` recognizes.
pub fn generic_setattro() -> *const c_void {
    tp_setattro::<GENERIC> as *const c_void
}

/// Looks up a C slot's dunder, reusing the ready builtin's Python slot where available.
fn lookup_slot(rt: &Rt, ty: Gc<Type>, name: Name, builtin_slots: bool) -> Option<Value> {
    // For builtins, even the __new__ slot is the raw MRO hit. A heap type's cached
    // __new__ can instead contain the solid base's constructor.
    if builtin_slots && let Some(&slot) = Slot::ALL.get(name as usize) {
        return ty.slot(slot);
    }
    mro::lookup_name(rt, ty, name)
}

/// The function for one C slot group (CPython's `update_one_slot`); `static_face` types use
/// the [`NEAREST`] bridges in place of the generic ones (where the generic family has one).
fn resolve(
    rt: &mut Rt,
    ty: Gc<Type>,
    group: &'static [SlotDef],
    builtin_slots: bool,
    static_face: bool,
) -> PyResult<*const c_void> {
    let first = &group[0];
    let fallback = || {
        let generic = slot_function::<GENERIC>(first.id);
        if static_face && !generic.is_null() {
            slot_function::<NEAREST>(first.id)
        } else {
            generic
        }
    };
    let mut specific: *const c_void = null();
    let mut generic: *const c_void = null();
    let mut use_generic = false;
    let heap = ty.has_flags(TypeFlags::HEAP_TYPE);
    let mapping_builtin = !heap && ty.has_flags(TypeFlags::MAPPING);
    for def in group {
        let Some(found) = lookup_slot(rt, ty, def.name_id, builtin_slots) else {
            // `update_one_slot` runs for heap types only; static types keep NULL.
            if def.id == Py_tp_iternext && heap {
                specific = next_not_implemented as *const c_void;
            }
            continue;
        };
        if found.is_none() && def.id == Py_tp_hash {
            specific = PyObject_HashNotImplemented as *const c_void;
            continue;
        }
        if !heap
            && def.id == Py_mp_length
            && lookup_slot(rt, ty, Name::GetItem, builtin_slots).is_none()
        {
            // Builtin types define `mp_length` with their mapping methods only (`set` has
            // `sq_length` but no mapping suite).
            continue;
        }
        match candidate(found, def, mapping_builtin) {
            Candidate::Specific { function, own_slot } => {
                if own_slot {
                    generic = fallback();
                }
                if specific.is_null() || specific == function {
                    specific = function;
                } else if let Some(merged) = merge_with_object(first.id, specific, function) {
                    specific = merged;
                } else {
                    use_generic = true;
                }
            }
            Candidate::Mismatch => {
                use_generic = true;
                // Static builtin types keep CPython's own tables (`dict`: no `sq_item`); classes
                // and types the C API made (spec types refreshed after a class attribute
                // changed: Cython's `memoryview`) resolve the duplicate as CPython does.
                let resolves = heap || ty.c_flags.get().is_some();
                if resolves && slot_dups_allow_generic(rt, ty, def)? {
                    generic = fallback();
                }
            }
            Candidate::Python => {
                use_generic = true;
                generic = fallback();
            }
        }
    }
    Ok(if !specific.is_null() && !use_generic {
        specific
    } else {
        generic
    })
}

/// The [`NEAREST`] bridge when the two candidates of one slot are it and `object`'s bridge
/// (`__eq__` of a builtin, `__lt__` inherited from `object`): the nearest static type's
/// methods include the ones it inherits from `object`, so that bridge runs both.
fn merge_with_object(id: c_int, a: *const c_void, b: *const c_void) -> Option<*const c_void> {
    let nearest = slot_function::<NEAREST>(id);
    let object = bridge(BuiltinType::Object, id)?;
    ((a == nearest && b == object) || (a == object && b == nearest)).then_some(nearest)
}

/// CPython's `resolve_slotdups` test for a special method found as another slot's wrapper:
/// the generic function may fill `def`'s slot unless exactly one slot named like `def` is
/// filled on the type (inherited from its base) and it is another slot (`list`'s `__add__`
/// fills `sq_concat` only, so a subclass's `nb_add` stays NULL; `ndarray`'s `__getitem__`
/// fills both `mp_subscript` and `sq_item`, so a subclass's `sq_item` is the generic one).
fn slot_dups_allow_generic(rt: &mut Rt, ty: Gc<Type>, def: &'static SlotDef) -> PyResult<bool> {
    let Some(base) = ty.base.get() else {
        return Ok(true);
    };
    // SAFETY: after init.
    let tp = unsafe { super::type_to_c(rt, base) }?;
    let mut filled: Option<&'static SlotDef> = None;
    let mut count = 0;
    for candidate in super::slotdefs::by_name(def.name) {
        // SAFETY: a valid type object.
        if unsafe { super::slotdefs::slot_get(tp, candidate) }.is_null() {
            continue;
        }
        if filled.is_some_and(|seen| seen.same_slot(candidate)) {
            continue;
        }
        filled = Some(candidate);
        count += 1;
    }
    Ok(count != 1 || filled.is_some_and(|only| only.same_slot(def)))
}

/// What a special method found in the MRO means for one slot-table entry.
enum Candidate {
    /// A C function or builtin bridge with this entry's wrapper signature; `own_slot` when
    /// it implements exactly this entry's slot (CPython's `resolve_slotdups` test, which
    /// decides whether the generic function may be used instead).
    Specific {
        /// The function.
        function: *const c_void,
        /// It comes from this entry's C slot.
        own_slot: bool,
    },
    /// A wrapper of another C slot with another signature under the same name
    /// (`sq_concat`'s `__add__` for `nb_add`, a builtin's sequence `__add__`): not usable.
    Mismatch,
    /// Anything else (a Python function, another descriptor, `None`): the generic bridge.
    Python,
}

/// Classifies `found`, the MRO hit for `def`'s name.
fn candidate(found: Value, def: &'static SlotDef, mapping_builtin: bool) -> Candidate {
    // SAFETY: slot filling runs after init.
    if let Some(slot) = unsafe { foreign_slot_of(found) } {
        // CPython: a wrapper of the same name and the same `wrap_*` function gives its C
        // function to this slot even when it wraps another slot (`__len__` of `sq_length`
        // fills `mp_length`).
        return if slot.slotdef.name == def.name && slot.slotdef.wrapper == def.wrapper {
            Candidate::Specific {
                function: slot.func,
                own_slot: slot.slotdef.id == def.id,
            }
        } else {
            Candidate::Mismatch
        };
    }
    let Some(function) = Gc::<NativeFunction>::downcast(found) else {
        return Candidate::Python;
    };
    let Some(owner) = function.owner().filter(|&owner| is_native_static(owner)) else {
        return Candidate::Python;
    };
    let native = function.def();
    if native.name != def.name {
        return Candidate::Mismatch;
    }
    if def.sequence_slot != native.sequence_slot
        && matches!(
            def.name,
            "__add__" | "__mul__" | "__rmul__" | "__iadd__" | "__imul__"
        )
    {
        return Candidate::Mismatch;
    }
    if mapping_builtin
        && matches!(
            def.id,
            ffi::Py_sq_length | ffi::Py_sq_item | ffi::Py_sq_ass_item
        )
    {
        return Candidate::Mismatch;
    }
    let function = match owner.builtin.get() {
        Some(builtin) => bridge(builtin, def.id),
        None => nearest(def.id),
    };
    function.map_or(Candidate::Python, |function| Candidate::Specific {
        function,
        own_slot: true,
    })
}

/// True when `ty` is a static type x2 defines natively: a builtin, or a native module's type
/// (`weakref.ref`, `collections.deque`, ...; no `HEAP_TYPE`, not made by the C API). C code
/// calls their slots on its subtypes as on builtins' (gevent's Cython
/// `cdef class ValuedWeakRef(ref)` calls `_PyWeakref_RefType.tp_new(subtype, ...)`).
fn is_native_static(ty: Gc<Type>) -> bool {
    ty.builtin.get().is_some()
        || (!ty.has_flags(TypeFlags::HEAP_TYPE) && ty.c_flags.get().is_none())
}

/// The [`NEAREST`] bridge for slot `id`, if the family has one.
fn nearest(id: c_int) -> Option<*const c_void> {
    let function = slot_function::<NEAREST>(id);
    (!function.is_null()).then_some(function)
}

/// The bridge of `builtin` for slot `id`: its dedicated bridge, or the [`NEAREST`] one for
/// builtins without dedicated bridges (`None` for slots without one).
fn bridge(builtin: BuiltinType, id: c_int) -> Option<*const c_void> {
    if !DEDICATED.contains(&builtin) {
        return nearest(id);
    }
    if builtin == BuiltinType::Object {
        match id {
            ffi::Py_tp_getattro => return Some(PyObject_GenericGetAttr as *const c_void),
            ffi::Py_tp_setattro => return Some(PyObject_GenericSetAttr as *const c_void),
            _ => {}
        }
    }
    macro_rules! dedicated {
        ($($variant:ident),* $(,)?) => {
            match builtin {
                $(BuiltinType::$variant => slot_function::<{ BuiltinType::$variant as u8 }>(id),)*
                _ => null(),
            }
        };
    }
    let function = dedicated!(
        Object, Type, Int, Bool, Float, Complex, Str, Bytes, ByteArray, MemoryView, List, Tuple,
        Dict, Set, FrozenSet, FrozenDict, Range, Slice,
    );
    (!function.is_null()).then_some(function)
}

/// The bridge of family `B` for the C slot `id`; null when the slot has none (`tp_getattr`,
/// `tp_setattr`, and for [`GENERIC`] the sequence concatenation and repetition slots, which
/// CPython never fills for classes).
fn slot_function<const B: u8>(id: c_int) -> *const c_void {
    let generic = B == GENERIC;
    match id {
        ffi::Py_tp_repr => unary::<B, { Slot::Repr as u8 }> as *const c_void,
        ffi::Py_tp_str => unary::<B, { Slot::Str as u8 }> as *const c_void,
        ffi::Py_tp_hash => tp_hash::<B> as *const c_void,
        ffi::Py_tp_call => tp_call::<B> as *const c_void,
        ffi::Py_tp_getattro => tp_getattro::<B> as *const c_void,
        ffi::Py_tp_setattro => tp_setattro::<B> as *const c_void,
        ffi::Py_tp_richcompare => tp_richcompare::<B> as *const c_void,
        ffi::Py_tp_iter => tp_iter::<B> as *const c_void,
        ffi::Py_tp_iternext => tp_iternext::<B> as *const c_void,
        ffi::Py_tp_descr_get => tp_descr_get::<B> as *const c_void,
        ffi::Py_tp_descr_set => tp_descr_set::<B> as *const c_void,
        ffi::Py_tp_init => tp_init::<B> as *const c_void,
        ffi::Py_tp_new => tp_new::<B> as *const c_void,
        ffi::Py_tp_finalize => tp_finalize::<B> as *const c_void,
        ffi::Py_bf_getbuffer => bf_getbuffer as *const c_void,
        ffi::Py_bf_releasebuffer => bf_releasebuffer as *const c_void,
        ffi::Py_am_await => unary::<B, { Slot::Await as u8 }> as *const c_void,
        ffi::Py_am_aiter => unary::<B, { Slot::AIter as u8 }> as *const c_void,
        ffi::Py_am_anext => unary::<B, { Slot::ANext as u8 }> as *const c_void,
        ffi::Py_nb_add => nb_binary::<B, 0> as *const c_void,
        ffi::Py_nb_subtract => nb_binary::<B, 1> as *const c_void,
        ffi::Py_nb_multiply => nb_binary::<B, 2> as *const c_void,
        ffi::Py_nb_remainder => nb_binary::<B, 3> as *const c_void,
        ffi::Py_nb_divmod => nb_binary::<B, 4> as *const c_void,
        ffi::Py_nb_lshift => nb_binary::<B, 5> as *const c_void,
        ffi::Py_nb_rshift => nb_binary::<B, 6> as *const c_void,
        ffi::Py_nb_and => nb_binary::<B, 7> as *const c_void,
        ffi::Py_nb_xor => nb_binary::<B, 8> as *const c_void,
        ffi::Py_nb_or => nb_binary::<B, 9> as *const c_void,
        ffi::Py_nb_floor_divide => nb_binary::<B, 10> as *const c_void,
        ffi::Py_nb_true_divide => nb_binary::<B, 11> as *const c_void,
        ffi::Py_nb_matrix_multiply => nb_binary::<B, 12> as *const c_void,
        ffi::Py_nb_power => nb_power::<B> as *const c_void,
        ffi::Py_nb_negative => unary::<B, { Slot::Neg as u8 }> as *const c_void,
        ffi::Py_nb_positive => unary::<B, { Slot::Pos as u8 }> as *const c_void,
        ffi::Py_nb_absolute => unary::<B, { Slot::Abs as u8 }> as *const c_void,
        ffi::Py_nb_invert => unary::<B, { Slot::Invert as u8 }> as *const c_void,
        ffi::Py_nb_int => unary::<B, { Slot::Int as u8 }> as *const c_void,
        ffi::Py_nb_float => unary::<B, { Slot::Float as u8 }> as *const c_void,
        ffi::Py_nb_index => unary::<B, { Slot::Index as u8 }> as *const c_void,
        ffi::Py_nb_bool => nb_bool::<B> as *const c_void,
        ffi::Py_nb_inplace_add => inplace::<B, { Slot::IAdd as u8 }> as *const c_void,
        ffi::Py_nb_inplace_subtract => inplace::<B, { Slot::ISub as u8 }> as *const c_void,
        ffi::Py_nb_inplace_multiply => inplace::<B, { Slot::IMul as u8 }> as *const c_void,
        ffi::Py_nb_inplace_remainder => inplace::<B, { Slot::IMod as u8 }> as *const c_void,
        ffi::Py_nb_inplace_lshift => inplace::<B, { Slot::ILShift as u8 }> as *const c_void,
        ffi::Py_nb_inplace_rshift => inplace::<B, { Slot::IRShift as u8 }> as *const c_void,
        ffi::Py_nb_inplace_and => inplace::<B, { Slot::IAnd as u8 }> as *const c_void,
        ffi::Py_nb_inplace_xor => inplace::<B, { Slot::IXor as u8 }> as *const c_void,
        ffi::Py_nb_inplace_or => inplace::<B, { Slot::IOr as u8 }> as *const c_void,
        ffi::Py_nb_inplace_floor_divide => inplace::<B, { Slot::IFloorDiv as u8 }> as *const c_void,
        ffi::Py_nb_inplace_true_divide => inplace::<B, { Slot::ITrueDiv as u8 }> as *const c_void,
        ffi::Py_nb_inplace_matrix_multiply => {
            inplace::<B, { Slot::IMatMul as u8 }> as *const c_void
        }
        ffi::Py_nb_inplace_power => inplace_power::<B> as *const c_void,
        ffi::Py_mp_length | ffi::Py_sq_length => length::<B> as *const c_void,
        ffi::Py_mp_subscript => mp_subscript::<B> as *const c_void,
        ffi::Py_mp_ass_subscript => mp_ass_subscript::<B> as *const c_void,
        ffi::Py_sq_item => sq_item::<B> as *const c_void,
        ffi::Py_sq_ass_item => sq_ass_item::<B> as *const c_void,
        ffi::Py_sq_contains => sq_contains::<B> as *const c_void,
        ffi::Py_sq_concat if !generic => sq_concat::<B, { Slot::Add as u8 }> as *const c_void,
        ffi::Py_sq_inplace_concat if !generic => {
            sq_concat::<B, { Slot::IAdd as u8 }> as *const c_void
        }
        ffi::Py_sq_repeat if !generic => sq_repeat::<B, { Slot::Mul as u8 }> as *const c_void,
        ffi::Py_sq_inplace_repeat if !generic => {
            sq_repeat::<B, { Slot::IMul as u8 }> as *const c_void
        }
        _ => null(),
    }
}

// ---------------------------------------------------------------------------------------
// Shared machinery

/// The slot named by its `u8` index.
fn slot_at(index: u8) -> Slot {
    Slot::ALL[usize::from(index)]
}

/// The type whose special methods family `B` calls for `self_`.
fn owner_of(rt: &Rt, b: u8, self_: Value) -> Gc<Type> {
    match b {
        GENERIC => rt.type_of(self_),
        NEAREST => static_owner(rt, rt.type_of(self_)),
        _ => rt.ty(BuiltinType::ALL[usize::from(b)]),
    }
}

/// The [`NEAREST`] owner for `ty`: the first class of its MRO that is a native static type
/// ([`is_native_static`]) or a static-face class (`ty` itself when none is, which the
/// `object` at the end of every MRO rules out). Extension types are skipped: their C slots
/// are what called the bridge.
fn static_owner(rt: &Rt, ty: Gc<Type>) -> Gc<Type> {
    mro::mro_types(ty)
        .find(|&class| is_native_static(class) || is_static_face(rt, class))
        .unwrap_or(ty)
}

/// True when `ty` is a Python class presented as a CPython static type
/// (`mirror::present_as_static`).
fn is_static_face(rt: &Rt, ty: Gc<Type>) -> bool {
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return false;
    }
    // SAFETY: bridges run after init; the record reference ends in this expression.
    unsafe {
        mirror::lookup(ty.value(rt))
            .and_then(|op| super::record(op.cast()))
            .is_some_and(|record| record.static_face)
    }
}

/// True when family `B` may call its owner's method with receiver `value` (always for
/// [`GENERIC`] and [`NEAREST`], whose owner comes from the receiver).
fn fits(rt: &Rt, b: u8, value: Value) -> bool {
    b == GENERIC || b == NEAREST || mro::is_subtype(rt.type_of(value), owner_of(rt, b, value))
}

/// Calls the special method `slot` of family `B`'s owner on `self_`; `Ok(None)` when the
/// owner does not define it.
fn dunder(rt: &mut Rt, b: u8, self_: Value, slot: Slot, args: &[Value]) -> PyResult<Option<Value>> {
    let owner = owner_of(rt, b, self_);
    method_of(rt, owner, self_, slot, args)
}

/// Calls `owner`'s special method `slot` on `self_`; `Ok(None)` when `owner` does not define
/// it.
fn method_of(
    rt: &mut Rt,
    owner: Gc<Type>,
    self_: Value,
    slot: Slot,
    args: &[Value],
) -> PyResult<Option<Value>> {
    let Some(method) = owner.slot(slot) else {
        return Ok(None);
    };
    call::call_method_value(rt, method, self_, args, Value::NONE).map(Some)
}

/// [`dunder`], raising `AttributeError(name)` when the method is missing (CPython's
/// `vectorcall_method`).
fn required(rt: &mut Rt, b: u8, self_: Value, slot: Slot, args: &[Value]) -> PyResult<Value> {
    match dunder(rt, b, self_, slot, args)? {
        Some(value) => Ok(value),
        None => Err(rt.raise(Exc::AttributeError, slot.dunder())),
    }
}

/// The x2 value of a C argument.
unsafe fn arg(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: a valid object passed by C (caller contract).
    unsafe { mirror::value(rt, op) }
}

/// The x2 value of an optional C argument (`NULL` → `None`).
unsafe fn arg_or_none(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    if op.is_null() {
        Ok(Value::NONE)
    } else {
        // SAFETY: forwarded caller contract.
        unsafe { arg(rt, op) }
    }
}

/// Runs an object-returning slot body: a new reference, or NULL with the exception pending.
unsafe fn object_slot(body: impl FnOnce(&mut Rt) -> PyResult<Value>) -> *mut PyObject {
    // SAFETY: C calls slots on the interpreter thread after init.
    let rt = unsafe { crate::rt() };
    let result = body(rt);
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// Runs a status slot body: 0, or -1 with the exception pending.
unsafe fn status_slot(body: impl FnOnce(&mut Rt) -> PyResult<()>) -> c_int {
    // SAFETY: as for `object_slot`.
    let rt = unsafe { crate::rt() };
    mirror::ret_int(body(rt))
}

/// Runs a predicate slot body: 0 or 1, or -1 with the exception pending.
unsafe fn bool_slot(body: impl FnOnce(&mut Rt) -> PyResult<bool>) -> c_int {
    // SAFETY: as for `object_slot`.
    let rt = unsafe { crate::rt() };
    mirror::ret_bool(body(rt))
}

/// The arguments of a `PyObject_Call`-style C call (`args` tuple, `kwargs` dict or NULL),
/// rooted, as vectorcall arguments after `prefix`, passed to `body` with their keyword names.
fn with_call_args<R>(
    rt: &mut Rt,
    prefix: Option<Value>,
    args: Value,
    kwargs: Value,
    body: impl FnOnce(&mut Rt, &[Value], Value) -> PyResult<R>,
) -> PyResult<R> {
    let Some(positional) = Gc::<Tuple>::downcast(args) else {
        return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
    };
    let keywords = Gc::<Dict>::downcast(kwargs);
    let skip = usize::from(prefix.is_some());
    let count = tuple::len(positional);
    let keyword_count = keywords.map_or(0, dict::len);
    rooted(rt, skip + count + 2 * keyword_count, |rt, slots| {
        if let Some(first) = prefix {
            slots.set(0, first);
        }
        for index in 0..count {
            slots.set(skip + index, tuple::item(positional, index));
        }
        let mut kwnames = Value::NONE;
        if let Some(keywords) = keywords {
            let names_at = skip + count + keyword_count;
            let mut cursor = 0;
            let mut index = 0;
            while let Some((key, value)) = dict::next_item(keywords, &mut cursor) {
                if index == keyword_count {
                    break;
                }
                slots.set(skip + count + index, value);
                slots.set(names_at + index, key);
                index += 1;
            }
            kwnames = tuple::from_slice(rt, &slots[names_at..names_at + index])?;
            return body(rt, &slots[..skip + count + index], kwnames);
        }
        body(rt, &slots[..skip + count], kwnames)
    })
}

// ---------------------------------------------------------------------------------------
// Type slots

/// `tp_repr`, `tp_str`, the async slots and the unary number slots: `f(self)`.
unsafe extern "C" fn unary<const B: u8, const S: u8>(object: *mut PyObject) -> *mut PyObject {
    // SAFETY: C slot calls run after init with valid objects.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            required(rt, B, object, slot_at(S), &[])
        })
    }
}

/// CPython's `slot_tp_hash`.
unsafe extern "C" fn tp_hash<const B: u8>(object: *mut PyObject) -> Py_hash_t {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    let result = (|| -> PyResult<Py_hash_t> {
        // SAFETY: a valid object.
        let value = unsafe { arg(rt, object) }?;
        let method = owner_of(rt, B, value)
            .slot(Slot::Hash)
            .filter(|m| !m.is_none());
        let Some(method) = method else {
            return Err(rt.raise(
                Exc::TypeError,
                format!("unhashable type: '{}'", rt.type_name(value)),
            ));
        };
        let result = call::call_method_value(rt, method, value, &[], Value::NONE)?;
        if !rt.has_type_flags(result, TypeFlags::INT_SUBCLASS) {
            return Err(rt.raise(Exc::TypeError, "__hash__ method should return an integer"));
        }
        let hash = match int::to_i64(result) {
            Some(small) => small,
            None => hashing::hash(rt, result)?,
        };
        let hash = isize::try_from(hash).unwrap_or(-2);
        Ok(if hash == -1 { -2 } else { hash })
    })();
    result.unwrap_or(-1)
}

/// CPython's `slot_tp_call`.
unsafe extern "C" fn tp_call<const B: u8>(
    object: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let args = arg(rt, args)?;
            let kwargs = arg_or_none(rt, kwargs)?;
            let Some(method) = owner_of(rt, B, object).slot(Slot::Call) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("'{}' object is not callable", rt.type_name(object)),
                ));
            };
            with_call_args(rt, None, args, kwargs, |rt, values, kwnames| {
                call::call_method_value(rt, method, object, values, kwnames)
            })
        })
    }
}

/// CPython's `slot_tp_getattr_hook` (generic: the full attribute protocol of `type(self)`)
/// or the owner's `__getattribute__`, then its `__getattr__` on `AttributeError`.
unsafe extern "C" fn tp_getattro<const B: u8>(
    object: *mut PyObject,
    name: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let name = arg(rt, name)?;
            if B == GENERIC {
                return attribute::getattr(rt, object, name);
            }
            let found = required(rt, B, object, Slot::GetAttribute, &[name]);
            if found.is_err() && rt.pending_matches(Exc::AttributeError) {
                let owner = owner_of(rt, B, object);
                if let Some(getattr) = owner.slot(Slot::GetAttr) {
                    rt.clear_exception();
                    return call::call_method_value(rt, getattr, object, &[name], Value::NONE);
                }
            }
            found
        })
    }
}

/// CPython's `slot_tp_setattro`: `__setattr__(name, value)`, or `__delattr__(name)` for a
/// NULL value.
unsafe extern "C" fn tp_setattro<const B: u8>(
    object: *mut PyObject,
    name: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        status_slot(|rt| {
            let object = arg(rt, object)?;
            let name = arg(rt, name)?;
            if value.is_null() {
                required(rt, B, object, Slot::DelAttr, &[name]).map(drop)
            } else {
                let value = arg(rt, value)?;
                required(rt, B, object, Slot::SetAttr, &[name, value]).map(drop)
            }
        })
    }
}

/// CPython's `slot_tp_richcompare`: the comparison method for `op`, `NotImplemented` when
/// missing (or, for a builtin bridge, when `self` is not an instance of the builtin).
unsafe extern "C" fn tp_richcompare<const B: u8>(
    object: *mut PyObject,
    other: *mut PyObject,
    op: c_int,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let other = arg(rt, other)?;
            let slot = match op {
                ffi::Py_LT => Slot::Lt,
                ffi::Py_LE => Slot::Le,
                ffi::Py_EQ => Slot::Eq,
                ffi::Py_NE => Slot::Ne,
                ffi::Py_GT => Slot::Gt,
                ffi::Py_GE => Slot::Ge,
                _ => return Err(rt.raise(Exc::SystemError, "Bad internal call!")),
            };
            if fits(rt, B, object) {
                return Ok(dunder(rt, B, object, slot, &[other])?.unwrap_or(Value::NOT_IMPLEMENTED));
            }
            // A builtin's comparison accepts the builtin on either side (`float`'s takes
            // `1 < 2.0`): the reflected comparison of the other operand.
            if fits(rt, B, other) {
                let reflected = match slot {
                    Slot::Lt => Slot::Gt,
                    Slot::Le => Slot::Ge,
                    Slot::Gt => Slot::Lt,
                    Slot::Ge => Slot::Le,
                    same => same,
                };
                return Ok(
                    dunder(rt, B, other, reflected, &[object])?.unwrap_or(Value::NOT_IMPLEMENTED)
                );
            }
            Ok(Value::NOT_IMPLEMENTED)
        })
    }
}

/// CPython's `slot_tp_iter`: `__iter__()`; `__iter__ = None` is not iterable.
unsafe extern "C" fn tp_iter<const B: u8>(object: *mut PyObject) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let method = owner_of(rt, B, object).slot(Slot::Iter);
            match method {
                Some(method) if !method.is_none() => {
                    call::call_method_value(rt, method, object, &[], Value::NONE)
                }
                _ => Err(rt.raise(
                    Exc::TypeError,
                    format!("'{}' object is not iterable", rt.type_name(object)),
                )),
            }
        })
    }
}

/// CPython's `slot_tp_iternext` (`__next__()`, a `StopIteration` left pending); a builtin
/// bridge ends without an exception, as builtin iterators' C slots do.
unsafe extern "C" fn tp_iternext<const B: u8>(object: *mut PyObject) -> *mut PyObject {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: a valid object.
        let object = unsafe { arg(rt, object) }?;
        required(rt, B, object, Slot::Next, &[])
    })();
    if result.is_err() && rt.pending_matches(Exc::StopIteration) && ends_silently(rt, B, object) {
        rt.clear_exception();
        return core::ptr::null_mut();
    }
    // SAFETY: as above.
    unsafe { mirror::ret(rt, result) }
}

/// True when the C `tp_iternext` of `object`'s type ends without an exception: builtin
/// iterators (static types), unless their `StopIteration` carries a value (a generator's
/// return value).
fn ends_silently(rt: &mut Rt, b: u8, object: *mut PyObject) -> bool {
    if b == GENERIC {
        // SAFETY: a valid object; its value was converted above.
        let Ok(value) = (unsafe { mirror::value(rt, object) }) else {
            return false;
        };
        if rt.type_of(value).has_flags(TypeFlags::HEAP_TYPE) {
            return false;
        }
    }
    let exception = rt.take_exception();
    let silent = intern::intern_static(rt, "value")
        .and_then(|key| attribute::getattr(rt, exception, key))
        .is_ok_and(|value| value.is_none());
    rt.clear_exception();
    let _ = rt.raise_value(exception);
    silent
}

/// CPython's `slot_tp_descr_get`: `__get__(instance or None, owner or None)`.
unsafe extern "C" fn tp_descr_get<const B: u8>(
    object: *mut PyObject,
    instance: *mut PyObject,
    owner: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let instance = arg_or_none(rt, instance)?;
            let owner = arg_or_none(rt, owner)?;
            required(rt, B, object, Slot::Get, &[instance, owner])
        })
    }
}

/// CPython's `slot_tp_descr_set`: `__set__(instance, value)`, or `__delete__(instance)`.
unsafe extern "C" fn tp_descr_set<const B: u8>(
    object: *mut PyObject,
    instance: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        status_slot(|rt| {
            let object = arg(rt, object)?;
            let instance = arg(rt, instance)?;
            if value.is_null() {
                required(rt, B, object, Slot::Delete, &[instance]).map(drop)
            } else {
                let value = arg(rt, value)?;
                required(rt, B, object, Slot::Set, &[instance, value]).map(drop)
            }
        })
    }
}

/// CPython's `slot_tp_init`: `__init__(*args, **kwargs)`, which must return `None`.
unsafe extern "C" fn tp_init<const B: u8>(
    object: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        status_slot(|rt| {
            let object = arg(rt, object)?;
            let args = arg(rt, args)?;
            let kwargs = arg_or_none(rt, kwargs)?;
            let Some(method) = owner_of(rt, B, object).slot(Slot::Init) else {
                return Err(rt.raise(Exc::AttributeError, "__init__"));
            };
            let result = with_call_args(rt, None, args, kwargs, |rt, values, kwnames| {
                call::call_method_value(rt, method, object, values, kwnames)
            })?;
            if result.is_none() {
                Ok(())
            } else {
                Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "__init__() should return None, not '{}'",
                        rt.type_name(result)
                    ),
                ))
            }
        })
    }
}

/// CPython's `slot_tp_new`: `type.__new__(type, *args, **kwargs)` (generic: the attribute of
/// the type; a builtin bridge: the builtin's own `__new__`; [`NEAREST`]: [`nearest_new`]).
unsafe extern "C" fn tp_new<const B: u8>(
    subtype: *mut PyTypeObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    if B == BuiltinType::Object as u8 {
        // SAFETY: forwarded caller contract.
        return unsafe { object_new_c(subtype, args, kwargs) };
    }
    // SAFETY: C passes a ready type and live args/kwargs on the interpreter thread after init.
    unsafe {
        if B == BuiltinType::Int as u8
            && subtype != crate::types::builtin::static_type(BuiltinType::Int)
        {
            let rt = crate::rt();
            let result = (|| {
                let ty = super::ensure_ready(rt, subtype)?;
                rooted(rt, 3, |rt, roots| {
                    roots.set(0, ty.value(rt));
                    roots.set(1, arg(rt, args)?);
                    roots.set(2, arg_or_none(rt, kwargs)?);
                    with_call_args(rt, None, roots[1], roots[2], |rt, values, kwnames| {
                        // with_call_args roots values; it has finished reading args and kwargs.
                        roots.set(1, kwnames);
                        roots.set(2, int::parse_new(rt, ty, values, roots[1])?);
                        crate::long::allocate_subtype(rt, subtype, roots[2])
                    })
                })
            })();
            return result.unwrap_or(core::ptr::null_mut());
        }
        object_slot(|rt| {
            let subtype = arg(rt, subtype.cast())?;
            let args = arg(rt, args)?;
            let kwargs = arg_or_none(rt, kwargs)?;
            if B == NEAREST {
                return nearest_new(rt, subtype, args, kwargs);
            }
            let new = if B == GENERIC {
                let key = rt.name(objects::Name::New);
                attribute::getattr(rt, subtype, key)?
            } else {
                match rt.ty(BuiltinType::ALL[usize::from(B)]).slot(Slot::New) {
                    Some(new) => new,
                    None => return Err(rt.raise(Exc::AttributeError, "__new__")),
                }
            };
            if B == GENERIC {
                return with_call_args(rt, Some(subtype), args, kwargs, |rt, values, kwnames| {
                    call::call(rt, new, values, kwnames)
                });
            }
            with_call_args(rt, None, args, kwargs, |rt, values, kwnames| {
                builtin_new(rt, new, subtype, values, kwnames)
            })
        })
    }
}

/// [`NEAREST`]'s `tp_new` (CPython's `BaseException_new`, `datetime_new`, ...): the `__new__`
/// of `subtype`'s nearest static type, run with `cls = subtype`.
///
/// C calls it on an explicit base from an extension subtype's own `tp_new`
/// (`PyExc_ValueError->tp_new(subtype, args, kwargs)`, a `PyO3`
/// `#[pyclass(extends=PyValueError)]`, Cython's `cdef class _NaT(datetime)`); the generic
/// `slot_tp_new` would look `__new__` up on `subtype` and run that subtype's constructor
/// again. A native static type's body runs directly ([`builtin_new`]); a static-face class's
/// Python `__new__` runs with `subtype` marked as under construction
/// (`Rt::with_static_construction`), so the `object.__new__(subtype)` it makes allocates as
/// CPython's `tp_alloc` would, without the static-base safety check (an extension type with
/// its own `tp_new` sits between them). Instances that are C blocks get no mark:
/// `object.__new__` cannot build them.
fn nearest_new(rt: &mut Rt, cls: Value, args: Value, kwargs: Value) -> PyResult<Value> {
    let Some(subtype) = Gc::<Type>::downcast(cls) else {
        return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
    };
    let owner = static_owner(rt, subtype);
    if is_native_static(owner) {
        let Some(new) = owner.slot(Slot::New) else {
            return Err(rt.raise(Exc::AttributeError, "__new__"));
        };
        return with_call_args(rt, None, args, kwargs, |rt, values, kwnames| {
            builtin_new(rt, new, cls, values, kwnames)
        });
    }
    let key = rt.name(objects::Name::New);
    let owner_value = owner.value(rt);
    let new = attribute::getattr(rt, owner_value, key)?;
    let marked = subtype.layout().kind != Some(ObjKind::CObject);
    with_call_args(rt, Some(cls), args, kwargs, |rt, values, kwnames| {
        if marked {
            rt.with_static_construction(subtype, |rt| call::call(rt, new, values, kwnames))
        } else {
            call::call(rt, new, values, kwnames)
        }
    })
}

/// A builtin's `__new__` body run with `cls = subtype`, as C's `PyX_Type.tp_new(subtype, ...)`
/// runs the builtin's constructor: no `tp_new_wrapper` checks (the subtype check and the
/// static-base safety check belong to the Python-level `X.__new__(cls)`).
fn builtin_new(
    rt: &mut Rt,
    new: Value,
    subtype: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let keywords = Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len);
    let body = objects::descr::native_def(new).and_then(|def| match def.kind {
        MethodKind::New(function) => Some((def, function)),
        _ => None,
    });
    let result = match body {
        Some((_, NativeFn::Keywords(f))) => Some(f(rt, subtype, args, kwnames)),
        Some((def, NativeFn::Foreign(f))) => Some(f(rt, def, subtype, args, kwnames)),
        Some((_, NativeFn::NoArgs(f))) if keywords == 0 && args.is_empty() => Some(f(rt, subtype)),
        Some((_, NativeFn::OneArg(f))) if keywords == 0 && args.len() == 1 => {
            Some(f(rt, subtype, args[0]))
        }
        Some((_, NativeFn::Positional { min, max, f }))
            if keywords == 0
                && args.len() >= usize::from(min)
                && (max == NativeFn::VARARGS || args.len() <= usize::from(max)) =>
        {
            Some(f(rt, subtype, args))
        }
        _ => None,
    };
    if let Some(result) = result {
        return result;
    }
    // Not a native body, or arguments it rejects: the full call raises its error.
    let mut values = Vec::with_capacity(args.len() + 1);
    values.push(subtype);
    values.extend_from_slice(args);
    rooted(rt, values.len(), |rt, slots| {
        slots.copy_from_slice(0, &values);
        call::call(rt, new, slots, kwnames)
    })
}

/// True when `new` is `object.__new__`'s C slot ([`object_new_c`] or the reverse slot that
/// forwards to it).
pub fn is_object_new(
    new: unsafe extern "C" fn(*mut PyTypeObject, *mut PyObject, *mut PyObject) -> *mut PyObject,
) -> bool {
    core::ptr::fn_addr_eq(new, object_new_c as unsafe extern "C" fn(_, _, _) -> _)
        || core::ptr::fn_addr_eq(
            new,
            tp_new::<{ BuiltinType::Object as u8 }> as unsafe extern "C" fn(_, _, _) -> _,
        )
}

/// CPython's `object_new` for C: `PyBaseObject_Type.tp_new`, and the `tp_new` of C types
/// that inherit `object`'s. Types whose instances are C blocks (`CObject` layout: extension
/// types and their Python subclasses) get CPython's argument checks, then `tp_alloc(type, 0)`
/// (`PyType_GenericAlloc` when unset); every other type is instantiated by x2's
/// `object.__new__`.
///
/// # Safety
/// C calls it with a valid type object, an argument tuple and a dict or NULL.
pub unsafe extern "C" fn object_new_c(
    subtype: *mut PyTypeObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    let checked = (|| -> PyResult<bool> {
        // SAFETY: valid objects (caller contract).
        let cls = unsafe { arg(rt, subtype.cast()) }?;
        let Some(ty) = Gc::<Type>::downcast(cls) else {
            return Err(rt.raise(Exc::SystemError, "bad argument to internal function"));
        };
        if ty.layout().kind != Some(abi::ObjKind::CObject) {
            return Ok(false);
        }
        // SAFETY: valid objects.
        let positional = unsafe { arg(rt, args) }?;
        // SAFETY: as above.
        let keywords = unsafe { arg_or_none(rt, kwargs) }?;
        let excess = Gc::<Tuple>::downcast(positional).is_some_and(|t| tuple::len(t) != 0)
            || Gc::<Dict>::downcast(keywords).is_some_and(|d| dict::len(d) != 0);
        if excess {
            let object_new = [
                object_new_c as *const c_void,
                tp_new::<{ BuiltinType::Object as u8 }> as *const c_void,
            ];
            let object_init = tp_init::<{ BuiltinType::Object as u8 }> as *const c_void;
            // SAFETY: a valid type object.
            let (new, init) = unsafe {
                (
                    (*subtype).tp_new.map_or(null(), |f| f as *const c_void),
                    (*subtype).tp_init.map_or(null(), |f| f as *const c_void),
                )
            };
            if !object_new.contains(&new) {
                return Err(rt.raise(
                    Exc::TypeError,
                    "object.__new__() takes exactly one argument (the type to instantiate)",
                ));
            }
            if init == object_init {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{}() takes no arguments", ty.display_name()),
                ));
            }
        }
        if ty.has_flags(TypeFlags::ABSTRACT) {
            // x2's `object.__new__` raises CPython's abstract-class error.
            let new = rt.ty(BuiltinType::Object).slot(Slot::New);
            if let Some(new) = new {
                call::call(rt, new, &[cls], Value::NONE)?;
            }
        }
        Ok(true)
    })();
    match checked {
        // SAFETY: a valid type object; the allocator returns a new reference or NULL.
        Ok(true) => unsafe { crate::alloc::generic_new_instance(rt, subtype) },
        Ok(false) => {
            // SAFETY: valid objects (caller contract).
            unsafe {
                object_slot(|rt| {
                    let cls = arg(rt, subtype.cast())?;
                    let args = arg(rt, args)?;
                    let kwargs = arg_or_none(rt, kwargs)?;
                    let Some(new) = rt.ty(BuiltinType::Object).slot(Slot::New) else {
                        return Err(rt.raise(Exc::AttributeError, "__new__"));
                    };
                    with_call_args(rt, Some(cls), args, kwargs, |rt, values, kwnames| {
                        call::call(rt, new, values, kwnames)
                    })
                })
            }
        }
        Err(_) => core::ptr::null_mut(),
    }
}

/// CPython's `slot_tp_finalize`: `__del__()`, an exception reported as unraisable, the
/// pending exception kept.
unsafe extern "C" fn tp_finalize<const B: u8>(object: *mut PyObject) {
    // SAFETY: as for `unary`.
    let vm = unsafe { crate::vm() };
    let saved = vm.rt.take_exception();
    // SAFETY: a valid object.
    if let Ok(value) = unsafe { arg(&mut vm.rt, object) } {
        let method = owner_of(&vm.rt, B, value).slot(Slot::Del);
        if let Some(method) = method
            && call::call_method_value(&mut vm.rt, method, value, &[], Value::NONE).is_err()
        {
            vm::traceback::write_unraisable(vm, method);
        }
    }
    vm.rt.clear_exception();
    if !saved.is_none() {
        let _ = vm.rt.raise_value(saved);
    }
}

// ---------------------------------------------------------------------------------------
// Number slots

/// The binary operators: `(method, reflected method, nb_* offset)`, in `nb_binary`'s `OP`
/// order.
const BINARY: [(Slot, Slot, usize); 13] = [
    (
        Slot::Add,
        Slot::RAdd,
        core::mem::offset_of!(PyNumberMethods, nb_add),
    ),
    (
        Slot::Sub,
        Slot::RSub,
        core::mem::offset_of!(PyNumberMethods, nb_subtract),
    ),
    (
        Slot::Mul,
        Slot::RMul,
        core::mem::offset_of!(PyNumberMethods, nb_multiply),
    ),
    (
        Slot::Mod,
        Slot::RMod,
        core::mem::offset_of!(PyNumberMethods, nb_remainder),
    ),
    (
        Slot::DivMod,
        Slot::RDivMod,
        core::mem::offset_of!(PyNumberMethods, nb_divmod),
    ),
    (
        Slot::LShift,
        Slot::RLShift,
        core::mem::offset_of!(PyNumberMethods, nb_lshift),
    ),
    (
        Slot::RShift,
        Slot::RRShift,
        core::mem::offset_of!(PyNumberMethods, nb_rshift),
    ),
    (
        Slot::And,
        Slot::RAnd,
        core::mem::offset_of!(PyNumberMethods, nb_and),
    ),
    (
        Slot::Xor,
        Slot::RXor,
        core::mem::offset_of!(PyNumberMethods, nb_xor),
    ),
    (
        Slot::Or,
        Slot::ROr,
        core::mem::offset_of!(PyNumberMethods, nb_or),
    ),
    (
        Slot::FloorDiv,
        Slot::RFloorDiv,
        core::mem::offset_of!(PyNumberMethods, nb_floor_divide),
    ),
    (
        Slot::TrueDiv,
        Slot::RTrueDiv,
        core::mem::offset_of!(PyNumberMethods, nb_true_divide),
    ),
    (
        Slot::MatMul,
        Slot::RMatMul,
        core::mem::offset_of!(PyNumberMethods, nb_matrix_multiply),
    ),
];

/// The `nb_*` function at `offset` in the C type of `ty` (null when it has none).
fn number_slot(rt: &mut Rt, ty: Gc<Type>, offset: usize) -> PyResult<*const c_void> {
    // SAFETY: after init.
    let tp = unsafe { super::type_to_c(rt, ty) }?;
    // SAFETY: a valid type object; its number suite is null or valid and `offset` is a field
    // offset of `PyNumberMethods`.
    Ok(unsafe {
        let suite = (*tp).tp_as_number;
        if suite.is_null() {
            null()
        } else {
            *suite.cast::<u8>().add(offset).cast::<*const c_void>()
        }
    })
}

/// CPython's `method_is_overloaded(left, right, name)`: `type(right)` has `name` and it
/// differs from `type(left)`'s.
fn method_is_overloaded(rt: &mut Rt, left: Value, right: Value, slot: Slot) -> PyResult<bool> {
    let key = rt.name(slot.name());
    let right_type = rt.type_of(right).value(rt);
    let Some(theirs) = attribute::getattr_opt(rt, right_type, key)? else {
        return Ok(false);
    };
    let left_type = rt.type_of(left).value(rt);
    let Some(ours) = attribute::getattr_opt(rt, left_type, key)? else {
        return Ok(true);
    };
    compare::compare_bool(rt, ours, theirs, RichOp::Ne)
}

/// CPython's `vectorcall_maybe`: `type(args[0]).slot(*args)`, `NotImplemented` when missing.
fn call_maybe(rt: &mut Rt, slot: Slot, args: &[Value]) -> PyResult<Value> {
    Ok(call::call_slot(rt, slot, args[0], &args[1..])?.unwrap_or(Value::NOT_IMPLEMENTED))
}

/// CPython's `SLOT1BINFULL`: the binary operator `(op, rop)` on `self_` and `other`, with
/// `extra` arguments after the operands (`pow`'s modulus); `test` is this bridge, which marks
/// the types whose operator comes from Python code.
fn binary_full(
    rt: &mut Rt,
    (op, rop, offset): (Slot, Slot, usize),
    test: *const c_void,
    self_: Value,
    other: Value,
    extra: &[Value],
) -> PyResult<Value> {
    let self_type = rt.type_of(self_);
    let other_type = rt.type_of(other);
    let same = self_type.value(rt) == other_type.value(rt);
    let mut do_other = !same && number_slot(rt, other_type, offset)? == test;
    if number_slot(rt, self_type, offset)? == test {
        if do_other
            && mro::is_subtype(other_type, self_type)
            && method_is_overloaded(rt, self_, other, rop)?
        {
            let (args, count) = operands(other, self_, extra);
            let result = call_maybe(rt, rop, &args[..count])?;
            if result != Value::NOT_IMPLEMENTED {
                return Ok(result);
            }
            do_other = false;
        }
        let (args, count) = operands(self_, other, extra);
        let result = call_maybe(rt, op, &args[..count])?;
        if result != Value::NOT_IMPLEMENTED || same {
            return Ok(result);
        }
    }
    if do_other {
        let (args, count) = operands(other, self_, extra);
        return call_maybe(rt, rop, &args[..count]);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// `[first, second, *extra]` (at most one extra argument: `pow`'s modulus) and its length.
fn operands(first: Value, second: Value, extra: &[Value]) -> ([Value; 3], usize) {
    let third = extra.first().copied().unwrap_or(Value::NONE);
    ([first, second, third], 2 + extra.len().min(1))
}

/// A builtin's binary operator: its method when `a` is an instance, its reflected method
/// when `b` is, else `NotImplemented` (CPython's builtin binary slots accept the builtin on
/// either side).
fn builtin_binary(
    rt: &mut Rt,
    b: u8,
    (op, rop): (Slot, Slot),
    a: Value,
    other: Value,
    extra: &[Value],
) -> PyResult<Value> {
    if fits(rt, b, a) {
        let (args, count) = operands(a, other, extra);
        return Ok(dunder(rt, b, a, op, &args[1..count])?.unwrap_or(Value::NOT_IMPLEMENTED));
    }
    if fits(rt, b, other) {
        let (args, count) = operands(other, a, extra);
        return Ok(dunder(rt, b, other, rop, &args[1..count])?.unwrap_or(Value::NOT_IMPLEMENTED));
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// [`NEAREST`]'s binary operator: the operator of the static type nearest to `a` when that
/// type's slot is this bridge (`test`), else the reflected operator of the one nearest to
/// `other` when its slot is, else `NotImplemented` (CPython calls a type's binary slot with
/// the operands in place, so either may be the instance of the type that owns it).
fn nearest_binary(
    rt: &mut Rt,
    (op, rop, offset): (Slot, Slot, usize),
    test: *const c_void,
    a: Value,
    other: Value,
    extra: &[Value],
) -> PyResult<Value> {
    for (receiver, operand, method) in [(a, other, op), (other, a, rop)] {
        let owner = static_owner(rt, rt.type_of(receiver));
        if number_slot(rt, owner, offset)? == test {
            let (args, count) = operands(receiver, operand, extra);
            let result = method_of(rt, owner, receiver, method, &args[1..count])?;
            return Ok(result.unwrap_or(Value::NOT_IMPLEMENTED));
        }
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// The binary number slots (`nb_add`, ...): CPython's `slot_nb_*` or a builtin's operator.
unsafe extern "C" fn nb_binary<const B: u8, const OP: usize>(
    a: *mut PyObject,
    b: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let a = arg(rt, a)?;
            let b = arg(rt, b)?;
            let (op, rop, offset) = BINARY[OP];
            let test = nb_binary::<B, OP> as *const c_void;
            match B {
                GENERIC => binary_full(rt, (op, rop, offset), test, a, b, &[]),
                NEAREST => nearest_binary(rt, (op, rop, offset), test, a, b, &[]),
                _ => builtin_binary(rt, B, (op, rop), a, b, &[]),
            }
        })
    }
}

/// `nb_power`: CPython's `slot_nb_power` (the binary rules, with the modulus passed on when
/// it is not `None`) or a builtin's `pow`.
unsafe extern "C" fn nb_power<const B: u8>(
    a: *mut PyObject,
    b: *mut PyObject,
    modulus: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let a = arg(rt, a)?;
            let b = arg(rt, b)?;
            let modulus = arg_or_none(rt, modulus)?;
            let extra: &[Value] = if modulus.is_none() { &[] } else { &[modulus] };
            let operator = (
                Slot::Pow,
                Slot::RPow,
                core::mem::offset_of!(PyNumberMethods, nb_power),
            );
            let test = nb_power::<B> as *const c_void;
            match B {
                GENERIC => binary_full(rt, operator, test, a, b, extra),
                NEAREST => nearest_binary(rt, operator, test, a, b, extra),
                _ => builtin_binary(rt, B, (Slot::Pow, Slot::RPow), a, b, extra),
            }
        })
    }
}

/// The in-place number slots: `__iop__(other)` (CPython's `SLOT1`).
unsafe extern "C" fn inplace<const B: u8, const S: u8>(
    a: *mut PyObject,
    b: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let a = arg(rt, a)?;
            let b = arg(rt, b)?;
            required(rt, B, a, slot_at(S), &[b])
        })
    }
}

/// `nb_inplace_power`: `__ipow__(other)` (CPython ignores the modulus).
unsafe extern "C" fn inplace_power<const B: u8>(
    a: *mut PyObject,
    b: *mut PyObject,
    _modulus: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let a = arg(rt, a)?;
            let b = arg(rt, b)?;
            required(rt, B, a, Slot::IPow, &[b])
        })
    }
}

/// CPython's `slot_nb_bool`: `__bool__()`, which must return a bool (generic: x2's truth
/// test, which applies the same rule and message).
unsafe extern "C" fn nb_bool<const B: u8>(object: *mut PyObject) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        bool_slot(|rt| {
            let object = arg(rt, object)?;
            if B == GENERIC {
                return number::truthy(rt, object);
            }
            let result = required(rt, B, object, Slot::Bool, &[])?;
            number::bool_result(rt, object, result)
        })
    }
}

// ---------------------------------------------------------------------------------------
// Mapping and sequence slots

/// `mp_length`/`sq_length`: `__len__()` as a non-negative size.
unsafe extern "C" fn length<const B: u8>(object: *mut PyObject) -> Py_ssize_t {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: a valid object.
        let object = unsafe { arg(rt, object) }?;
        let length = required(rt, B, object, Slot::Len, &[])?;
        container::length_result(rt, length)
            .map(|length| isize::try_from(length).unwrap_or(isize::MAX))
    })();
    mirror::ret_ssize(result)
}

/// `mp_subscript`: `__getitem__(key)`.
unsafe extern "C" fn mp_subscript<const B: u8>(
    object: *mut PyObject,
    key: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let key = arg(rt, key)?;
            required(rt, B, object, Slot::GetItem, &[key])
        })
    }
}

/// `mp_ass_subscript`: `__setitem__(key, value)`, or `__delitem__(key)`.
unsafe extern "C" fn mp_ass_subscript<const B: u8>(
    object: *mut PyObject,
    key: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        status_slot(|rt| {
            let object = arg(rt, object)?;
            let key = arg(rt, key)?;
            store_item(rt, B, object, key, value)
        })
    }
}

/// `__setitem__(key, value)` or, for a NULL value, `__delitem__(key)`.
unsafe fn store_item(
    rt: &mut Rt,
    b: u8,
    object: Value,
    key: Value,
    value: *mut PyObject,
) -> PyResult<()> {
    if value.is_null() {
        required(rt, b, object, Slot::DelItem, &[key]).map(drop)
    } else {
        // SAFETY: a valid object (caller contract).
        let value = unsafe { arg(rt, value) }?;
        required(rt, b, object, Slot::SetItem, &[key, value]).map(drop)
    }
}

/// The index a bridge passes on: builtin `sq_item`/`sq_ass_item` slots take no negative
/// index (they raise their type's "index out of range"), which an index past any length
/// reproduces; the generic bridge passes `index` as is (CPython's `slot_sq_item`).
const fn builtin_index(b: u8, index: Py_ssize_t) -> Py_ssize_t {
    if b != GENERIC && index < 0 {
        Py_ssize_t::MAX
    } else {
        index
    }
}

/// `sq_item`: `__getitem__(i)`.
unsafe extern "C" fn sq_item<const B: u8>(
    object: *mut PyObject,
    index: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let index = int::from_i64(rt, builtin_index(B, index) as i64)?;
            required(rt, B, object, Slot::GetItem, &[index])
        })
    }
}

/// `sq_ass_item`: `__setitem__(i, value)`, or `__delitem__(i)`.
unsafe extern "C" fn sq_ass_item<const B: u8>(
    object: *mut PyObject,
    index: Py_ssize_t,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        status_slot(|rt| {
            let object = arg(rt, object)?;
            let index = int::from_i64(rt, builtin_index(B, index) as i64)?;
            store_item(rt, B, object, index, value)
        })
    }
}

/// CPython's `slot_sq_contains`: `bool(__contains__(value))`; `__contains__ = None` is not a
/// container.
unsafe extern "C" fn sq_contains<const B: u8>(
    object: *mut PyObject,
    value: *mut PyObject,
) -> c_int {
    // SAFETY: as for `unary`.
    unsafe {
        bool_slot(|rt| {
            let object = arg(rt, object)?;
            let value = arg(rt, value)?;
            match owner_of(rt, B, object).slot(Slot::Contains) {
                Some(method) if !method.is_none() => {
                    let result =
                        call::call_method_value(rt, method, object, &[value], Value::NONE)?;
                    number::truthy(rt, result)
                }
                _ => Err(rt.raise(
                    Exc::TypeError,
                    format!("'{}' object is not a container", rt.type_name(object)),
                )),
            }
        })
    }
}

/// A builtin's `sq_concat`/`sq_inplace_concat`: `__add__(other)`/`__iadd__(other)`.
unsafe extern "C" fn sq_concat<const B: u8, const S: u8>(
    a: *mut PyObject,
    b: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let a = arg(rt, a)?;
            let b = arg(rt, b)?;
            required(rt, B, a, slot_at(S), &[b])
        })
    }
}

/// A builtin's `sq_repeat`/`sq_inplace_repeat`: `__mul__(n)`/`__imul__(n)`.
unsafe extern "C" fn sq_repeat<const B: u8, const S: u8>(
    object: *mut PyObject,
    count: Py_ssize_t,
) -> *mut PyObject {
    // SAFETY: as for `unary`.
    unsafe {
        object_slot(|rt| {
            let object = arg(rt, object)?;
            let count = int::from_i64(rt, count as i64)?;
            required(rt, B, object, slot_at(S), &[count])
        })
    }
}

// ---------------------------------------------------------------------------------------
// Buffer slots

/// True when `function` is this module's reverse `bf_getbuffer` (it exports the x2 value's
/// buffer, so a C exporter's own function lies further down the base chain).
pub fn is_reverse_getbuffer(function: crate::ffi::getbufferproc) -> bool {
    function.is_some_and(|f| f as *const c_void == bf_getbuffer as *const c_void)
}

/// True when `function` is this module's reverse `bf_releasebuffer`.
pub fn is_reverse_releasebuffer(function: crate::ffi::releasebufferproc) -> bool {
    function.is_some_and(|f| f as *const c_void == bf_releasebuffer as *const c_void)
}

/// `bf_getbuffer` of x2 objects: the buffer protocol of the x2 value (CPython's
/// `slot_bf_getbuffer` for classes with `__buffer__`; the native export for builtins).
unsafe extern "C" fn bf_getbuffer(
    object: *mut PyObject,
    view: *mut Py_buffer,
    flags: c_int,
) -> c_int {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object.
    match unsafe { arg(rt, object) } {
        // SAFETY: `view` is the caller's buffer struct.
        Ok(value) => unsafe { crate::buffer::fill_from_value(rt, value, view, flags) },
        Err(_) => -1,
    }
}

/// `bf_releasebuffer` of x2 objects: releases a view [`bf_getbuffer`] filled.
unsafe extern "C" fn bf_releasebuffer(_object: *mut PyObject, view: *mut Py_buffer) {
    // SAFETY: as for `unary`.
    let rt = unsafe { crate::rt() };
    // SAFETY: a view filled by `bf_getbuffer`.
    unsafe { crate::buffer::release_view(rt, view) };
}
