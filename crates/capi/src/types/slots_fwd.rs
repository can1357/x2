//! Forward slot bridges: the C slots of an extension type as special methods of its x2 type.
//!
//! `PyType_Ready` (the types area) calls [`add_tp_new_wrapper`] and [`add_operators`]: for every
//! non-null C slot whose dunder the type's own dict does not define yet, a `wrapper_descriptor`
//! (`__new__`: a builtin bound to the type) whose `MethodDef` is a [`NativeFn::Foreign`] body
//! of this module and whose `data` is a leaked [`ForeignSlot`]. Definitions are deduplicated by
//! `(slot table entry, C function)`, so every type sharing a C function shares one definition
//! (objects' `__new__` safety check compares definitions). The bodies port CPython 3.15.2's
//! `wrap_*` functions: argument checks with CPython's messages, the C call inside a
//! [`CallScope`], and `_Py_CheckFunctionResult` on the result.
//!
//! [`inherit_slots`] is CPython's `inherit_slots` for `PyType_Ready` of C types.

use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::{self, null_mut};
use std::collections::HashMap;

use abi::Value;
use objects::dict::{self, Dict};
use objects::number::SequenceOp;
use objects::string::Str;
use objects::{
    BufferOps, ErrArg, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, Type, TypeFlags,
    buffer, descr, intern, mro, number, tuple,
};

use super::slotdefs::{ForeignSlot, SLOTDEFS, SlotDef, SlotSuite, WrapperKind, by_name, slot_get};
use crate::ffi::{
    Py_TPFLAGS_HAVE_GC, Py_TPFLAGS_HAVE_VECTORCALL, Py_TPFLAGS_IMMUTABLETYPE,
    Py_TPFLAGS_METHOD_DESCRIPTOR, Py_hash_t, Py_ssize_t, PyObject, PyTypeObject,
};
use crate::mirror::{self, AddrMap};
use crate::{CallScope, refcnt};

use crate::alloc::PyObject_GC_Del;
use crate::mem::PyObject_Free;
use crate::object::PyObject_HashNotImplemented;

/// The registry of leaked wrapper definitions (a field of the C API state).
#[derive(Default)]
pub struct WrapperRegistry {
    /// `(slot table index or NEW_KEY, C function address)` → its definition.
    defs: HashMap<(usize, usize), &'static MethodDef>,
    /// Definition address → its slot identity.
    slots: AddrMap<&'static ForeignSlot>,
}

/// The registry key of `__new__` definitions.
const NEW_KEY: usize = usize::MAX;

/// The doc of CPython's `tp_new_wrapper` builtin.
const NEW_DOC: &str = "__new__($type, *args, **kwargs)\n--\n\nCreate and return a new object.  See help(type) for accurate signature.";

/// The definition of the forward wrapper of `slotdef` calling `func` (created once).
unsafe fn wrapper_def(slotdef: &'static SlotDef, func: *const c_void) -> &'static MethodDef {
    // SAFETY: after init (caller contract); no reference is kept across a call into x2.
    let registry = unsafe { &mut crate::state().slot_wrappers };
    let key = (slotdef.index(), func.addr());
    if let Some(&def) = registry.defs.get(&key) {
        return def;
    }
    // Definitions live as long as the process (contract §8): objects' descriptors hold
    // `&'static MethodDef`, and there is one per distinct C function, like the C tables.
    let slot: &'static ForeignSlot = Box::leak(Box::new(ForeignSlot { slotdef, func }));
    let body: objects::ForeignFn = match slotdef.wrapper {
        WrapperKind::Unary => unary_wrapper,
        WrapperKind::Binary | WrapperKind::BinaryLeft => binary_wrapper::<false>,
        WrapperKind::BinaryRight => binary_wrapper::<true>,
        WrapperKind::RichCompare(_) => richcompare_wrapper,
        _ => slot_wrapper,
    };
    let mut def = MethodDef::method(slotdef.name, NativeFn::Foreign(body))
        .with_doc(slotdef.doc)
        .with_data(ptr::from_ref(slot).expose_provenance());
    def.generic_getattro = slotdef.id == crate::ffi::Py_tp_getattro
        && func == crate::object::PyObject_GenericGetAttr as *const c_void;
    if slotdef.sequence_slot {
        def = def.as_sequence_slot();
    }
    let def: &'static MethodDef = Box::leak(Box::new(def));
    registry.defs.insert(key, def);
    registry.slots.insert(ptr::from_ref(def).addr(), slot);
    def
}

/// The `__new__` definition calling the C `tp_new` `func` (created once).
unsafe fn new_def(func: *const c_void) -> &'static MethodDef {
    // SAFETY: after init (caller contract).
    let registry = unsafe { &mut crate::state().slot_wrappers };
    let key = (NEW_KEY, func.addr());
    if let Some(&def) = registry.defs.get(&key) {
        return def;
    }
    let slotdef = by_name("__new__")
        .next()
        .unwrap_or_else(|| crate::fatal("the slot table has no __new__ entry"));
    let slot: &'static ForeignSlot = Box::leak(Box::new(ForeignSlot { slotdef, func }));
    let def = MethodDef::new(NativeFn::Foreign(tp_new_body))
        .with_doc(NEW_DOC)
        .with_data(ptr::from_ref(slot).expose_provenance());
    let def: &'static MethodDef = Box::leak(Box::new(def));
    registry.defs.insert(key, def);
    registry.slots.insert(ptr::from_ref(def).addr(), slot);
    def
}

/// The slot identity of a forward wrapper or `__new__` definition made by this module.
///
/// # Safety
/// After init, on the interpreter thread.
pub unsafe fn foreign_slot(def: &MethodDef) -> Option<&'static ForeignSlot> {
    // SAFETY: caller contract.
    let registry = unsafe { &crate::state().slot_wrappers };
    registry.slots.get(&ptr::from_ref(def).addr()).copied()
}

/// A forward wrapper's slot identity directly from its definition, without a registry lookup.
///
/// # Safety
/// `def` was made by [`wrapper_def`] or [`new_def`].
const unsafe fn own_slot(def: &MethodDef) -> &'static ForeignSlot {
    // SAFETY: those definitions carry the address of their leaked `ForeignSlot` (caller
    // contract), which lives for the process.
    unsafe { &*ptr::with_exposed_provenance::<ForeignSlot>(def.data) }
}

/// The forward wrapper slot identity of `value` (a wrapper descriptor or `__new__` builtin of
/// this module), if it is one.
///
/// # Safety
/// As for [`foreign_slot`].
pub unsafe fn foreign_slot_of(value: Value) -> Option<&'static ForeignSlot> {
    let def = descr::native_def(value)?;
    // SAFETY: forwarded caller contract.
    unsafe { foreign_slot(def) }
}

/// CPython's `add_operators`: one wrapper per non-null C slot of `tp` whose dunder `owner`'s
/// own dict lacks (`__hash__ = None` for `PyObject_HashNotImplemented`), in slot-table order;
/// a C buffer exporter also gets the C API's buffer operations. Runs before slot inheritance,
/// so only the type's own slots are seen. Does not refresh `owner`'s slot table.
///
/// # Safety
/// After init; `tp` is a valid type object being readied whose x2 type is `owner`.
pub unsafe fn add_operators(rt: &mut Rt, tp: *mut PyTypeObject, owner: Gc<Type>) -> PyResult<()> {
    let Some(namespace) = Gc::<Dict>::downcast(owner.dict.get()) else {
        return Err(rt.raise(Exc::SystemError, "a C type has no type dict"));
    };
    let hash_not_implemented = PyObject_HashNotImplemented as *const c_void;
    for slotdef in SLOTDEFS {
        if slotdef.wrapper == WrapperKind::None {
            continue;
        }
        // The legacy `tp_getattr`/`tp_setattr` are reached only without `tp_getattro`/
        // `tp_setattro` (`PyObject_GetAttr`'s fallback); their entries come first in the table.
        if slotdef.wrapper.is_legacy_attr() {
            // SAFETY: a valid type object (caller contract).
            let modern = unsafe {
                if slotdef.wrapper == WrapperKind::LegacyGetAttr {
                    (*tp).tp_getattro.is_some()
                } else {
                    (*tp).tp_setattro.is_some()
                }
            };
            if modern {
                continue;
            }
        }
        // SAFETY: a valid type object (caller contract).
        let func = unsafe { slot_get(tp, slotdef) };
        if func.is_null() {
            continue;
        }
        let key = intern::intern_static(rt, slotdef.name)?;
        if dict::lookup(rt, namespace, key)?.is_some() {
            continue;
        }
        if func == hash_not_implemented {
            dict::setitem(rt, namespace, key, Value::NONE)?;
            continue;
        }
        // SAFETY: after init.
        let def = unsafe { wrapper_def(slotdef, func) };
        let wrapper = descr::from_method_def(rt, owner, def)?;
        dict::setitem(rt, namespace, key, wrapper)?;
    }
    // SAFETY: a valid type object; its buffer suite is null or valid.
    let exports_buffer = unsafe {
        let procs = (*tp).tp_as_buffer;
        !procs.is_null() && (*procs).bf_getbuffer.is_some()
    };
    if exports_buffer {
        let procs: &'static BufferOps = &crate::buffer::C_BUFFER_PROCS;
        owner.buffer.set(Some(procs));
    }
    // SAFETY: a valid type object; its sequence suite is null or valid.
    let sequence = unsafe { (*tp).tp_as_sequence.as_ref() }.is_some_and(|methods| {
        methods.sq_concat.is_some()
            || methods.sq_repeat.is_some()
            || methods.sq_inplace_concat.is_some()
            || methods.sq_inplace_repeat.is_some()
    });
    if sequence {
        // `PySequence_Concat`/`Repeat` and `operator.concat` reach these slots first even when
        // `__add__`/`__mul__` are number slots (numpy's arrays): [`c_sequence_hook`].
        owner.flags.set(owner.flags().union(TypeFlags::C_SEQUENCE));
        rt.set_c_sequence_hook(Some(c_sequence_hook));
    }
    Ok(())
}

/// Records on `owner` the operations its readied C slots leave out although `owner`'s MRO
/// holds a wrapper for their dunder, so x2's protocols skip them as CPython does.
///
/// - Binary number operators (forward, reflected, in-place) with a null `nb_*` slot go into
///   [`Type::c_number_absent`]. numpy's `str_` (`tp_base` str, bases `(str, character)`, no
///   number suite of its own) shares str's suite, whose `nb_add` is null, so `str_ + array`
///   reaches the array's reflected `nb_add` instead of `str.__add__` or `generic.__radd__`.
/// - A `__getitem__` without `sq_item` (a mapping-only type: numpy's scalars) sets
///   [`TypeFlags::NO_SEQUENCE_ITEM`]: `PySequence_Check` is false, so `iter()`, `in`,
///   `reversed()` and unpacking do not fall back to indexing. Set or cleared exactly per
///   type: the flag is inherited, but numpy's `void` has `sq_item` where its base `generic`
///   has not.
///
/// # Errors
/// Interning a dunder name failed.
///
/// # Safety
/// After init; `tp` is the readied type object of `owner`, its suites inherited.
pub unsafe fn record_slot_gaps(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    owner: Gc<Type>,
) -> PyResult<()> {
    // The slot table is refreshed after `PyType_Ready`, so look the dunders up in the MRO.
    let defines = |rt: &mut Rt, name: &'static str| -> PyResult<bool> {
        let key = intern::intern_static(rt, name)?;
        Ok(Gc::<Str>::downcast(key).is_some_and(|key| mro::lookup(owner, key).is_some()))
    };
    let mut absent = 0_u128;
    for slotdef in SLOTDEFS {
        if slotdef.suite != SlotSuite::Number
            || !matches!(
                slotdef.wrapper,
                WrapperKind::Binary
                    | WrapperKind::BinaryLeft
                    | WrapperKind::BinaryRight
                    | WrapperKind::Ternary
                    | WrapperKind::TernaryRight
            )
        {
            continue;
        }
        // SAFETY: a valid type object (caller contract).
        if !unsafe { slot_get(tp, slotdef) }.is_null() {
            continue;
        }
        let Some(slot) = Slot::from_dunder(slotdef.name) else {
            continue;
        };
        let bit = u32::from(slot as u8);
        if bit < u128::BITS && defines(rt, slotdef.name)? {
            absent |= 1 << bit;
        }
    }
    owner.c_number_absent.set(absent);
    // Exact per type, both ways: the flag is inherited from the bases (numpy's `void` has
    // `sq_item` although its base `generic` has only `mp_subscript`).
    // SAFETY: a valid type object; its sequence suite is null or valid.
    let sq_item =
        unsafe { (*tp).tp_as_sequence.as_ref() }.is_some_and(|methods| methods.sq_item.is_some());
    let flags = owner.flags().without(TypeFlags::NO_SEQUENCE_ITEM);
    if !sq_item && defines(rt, "__getitem__")? {
        owner.flags.set(flags.union(TypeFlags::NO_SEQUENCE_ITEM));
    } else {
        owner.flags.set(flags);
    }
    Ok(())
}

/// The C API's [`objects::number::CSequenceHook`]: runs `op` through the `sq_concat`,
/// `sq_repeat` or in-place slot of `seq`'s C type object (an in-place operation falls back to
/// the plain slot, as `PySequence_InPlaceConcat` does); `None` when the slot is null (a
/// Python subclass of a C sequence: CPython leaves its sequence slots null too).
pub fn c_sequence_hook(
    rt: &mut Rt,
    op: SequenceOp,
    seq: Value,
    other: Value,
) -> Option<PyResult<Value>> {
    let ty = rt.type_of(seq);
    // SAFETY: the hook is installed only once the C API is initialized.
    let tp = match unsafe { super::type_to_c(rt, ty) } {
        Ok(tp) => tp,
        Err(error) => return Some(Err(error)),
    };
    // SAFETY: a valid type object; its sequence suite is null or valid.
    let methods = unsafe { (*tp).tp_as_sequence.as_ref() }?;
    let (raw, slot) = match op {
        SequenceOp::Concat | SequenceOp::InPlaceConcat => {
            let (func, slot) = match (op, methods.sq_inplace_concat) {
                (SequenceOp::InPlaceConcat, Some(func)) => (func, "sq_inplace_concat"),
                _ => (methods.sq_concat?, "sq_concat"),
            };
            // SAFETY: after init; `func` is the type's own `binaryfunc` slot.
            (unsafe { call_concat(rt, func, seq, other) }, slot)
        }
        SequenceOp::Repeat | SequenceOp::InPlaceRepeat => {
            let (func, slot) = match (op, methods.sq_inplace_repeat) {
                (SequenceOp::InPlaceRepeat, Some(func)) => (func, "sq_inplace_repeat"),
                _ => (methods.sq_repeat?, "sq_repeat"),
            };
            // SAFETY: after init; `func` is the type's own `ssizeargfunc` slot.
            (unsafe { call_repeat(rt, func, seq, other) }, slot)
        }
    };
    Some(raw.and_then(|raw| {
        check_result(rt, raw, &|rt: &mut Rt| {
            format!("{}.{slot}", c_type_name(rt, ty))
        })
    }))
}

/// Calls a `binaryfunc` sequence slot on `seq` and `other`.
///
/// # Safety
/// After init; `func` is a valid `binaryfunc`.
unsafe fn call_concat(rt: &mut Rt, func: BinaryFn, seq: Value, other: Value) -> PyResult<Raw> {
    let _scope = CallScope::enter(rt);
    // SAFETY: after init (caller contract); both references are released by `Owned`.
    unsafe {
        let s = Owned::new(rt, seq)?;
        let o = Owned::new(rt, other)?;
        let result = func(s.0, o.0);
        Ok(raw_object(rt, result))
    }
}

/// Calls an `ssizeargfunc` sequence slot on `seq` with the count `other`.
///
/// # Safety
/// After init; `func` is a valid `ssizeargfunc`.
unsafe fn call_repeat(rt: &mut Rt, func: SsizeArgFn, seq: Value, other: Value) -> PyResult<Raw> {
    let count = as_ssize(rt, other)?;
    let _scope = CallScope::enter(rt);
    // SAFETY: after init (caller contract); the reference is released by `Owned`.
    unsafe {
        let s = Owned::new(rt, seq)?;
        let result = func(s.0, count);
        Ok(raw_object(rt, result))
    }
}

/// CPython's `add_tp_new_wrapper`: `__new__` calling `tp->tp_new`, unless `owner`'s own dict
/// defines `__new__` already (or `tp_new` is null).
///
/// # Safety
/// As for [`add_operators`].
pub unsafe fn add_tp_new_wrapper(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    owner: Gc<Type>,
) -> PyResult<()> {
    // SAFETY: a valid type object (caller contract).
    let Some(tp_new) = (unsafe { (*tp).tp_new }) else {
        return Ok(());
    };
    let Some(namespace) = Gc::<Dict>::downcast(owner.dict.get()) else {
        return Err(rt.raise(Exc::SystemError, "a C type has no type dict"));
    };
    let key = rt.name(Name::New);
    if dict::lookup(rt, namespace, key)?.is_some() {
        return Ok(());
    }
    // SAFETY: after init.
    let def = unsafe { new_def(tp_new as *const c_void) };
    let builtin = descr::from_method_def(rt, owner, def)?;
    let key = rt.name(Name::New);
    dict::setitem(rt, namespace, key, builtin)
}

/// The `__new__` builtin calling the C `tp_new`, bound to `bound` (the type CPython's
/// `tp_new_wrapper` checks against: `bound.__new__(X)` argument errors and the static-base
/// safety check name it), without installing it anywhere. The definition is the one
/// [`add_tp_new_wrapper`] uses for the same `tp_new`.
///
/// # Safety
/// After init; `tp_new` is a C `newfunc`.
pub unsafe fn new_wrapper_value(
    rt: &mut Rt,
    tp_new: unsafe extern "C" fn(*mut PyTypeObject, *mut PyObject, *mut PyObject) -> *mut PyObject,
    bound: Gc<Type>,
) -> PyResult<Value> {
    // SAFETY: after init (caller contract).
    let def = unsafe { new_def(tp_new as *const c_void) };
    descr::from_method_def(rt, bound, def)
}

/// A C reference owned by a forward wrapper for the duration of the call, released when it
/// goes out of scope (before the wrapper's [`CallScope`] ends).
struct Owned(*mut PyObject);

impl Owned {
    /// A new reference to `value`'s C object.
    unsafe fn new(rt: &mut Rt, value: Value) -> PyResult<Self> {
        // SAFETY: after init (caller contract).
        unsafe { mirror::try_new_ref(rt, value) }.map(Self)
    }

    /// A new reference to `value`'s C object, or null for `None` (optional C arguments).
    unsafe fn new_or_null(rt: &mut Rt, value: Option<Value>) -> PyResult<Self> {
        match value {
            // SAFETY: forwarded caller contract.
            Some(value) => unsafe { Self::new(rt, value) },
            None => Ok(Self(null_mut())),
        }
    }

    /// Releases the reference to the mirror of a temporary of the call (an argument tuple or
    /// keyword dict the trampoline made), freeing it when C kept none
    /// (`mirror::release_temporary`).
    ///
    /// # Safety
    /// Inside the call's scope; the guarded object is the mirror of such a temporary (or null).
    unsafe fn release_temporary(self, rt: &mut Rt) {
        let op = core::mem::ManuallyDrop::new(self).0;
        if !op.is_null() {
            // SAFETY: caller contract; the guard's reference passes to the release.
            unsafe { mirror::release_temporary(rt, op) };
        }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the reference this guard took (or null).
        unsafe { refcnt::xdecref(self.0) };
    }
}

/// What a C slot returned: a value, or its error return (NULL or -1; an exception may or may
/// not be pending).
type Raw = Result<Value, ()>;

/// The value of an object-returning C call's result (a new reference or null).
unsafe fn raw_object(rt: &mut Rt, op: *mut PyObject) -> Raw {
    if op.is_null() {
        return Err(());
    }
    // SAFETY: a new reference returned by C (caller contract), converted inside the call's
    // scope.
    unsafe { mirror::steal_result(rt, op) }.map_err(drop)
}

/// `_Py_CheckFunctionResult` for a call of the callable `describe` names: an error return
/// without an exception and a result with an exception pending become `SystemError`s.
fn check_result(rt: &mut Rt, raw: Raw, describe: &dyn Fn(&mut Rt) -> String) -> PyResult<Value> {
    match raw {
        Err(()) if rt.is_pending() => Err(rt.raised()),
        Err(()) => {
            let name = describe(rt);
            Err(rt.raise(
                Exc::SystemError,
                format!("{name} returned NULL without setting an exception"),
            ))
        }
        Ok(_) if rt.is_pending() => {
            let name = describe(rt);
            Err(raise_from_cause(
                rt,
                format!("{name} returned a result with an exception set"),
            ))
        }
        Ok(value) => Ok(value),
    }
}

/// CPython's `_PyErr_FormatFromCause(PyExc_SystemError, message)`: a `SystemError` whose
/// `__cause__` and `__context__` are the pending exception.
pub fn raise_from_cause(rt: &mut Rt, message: String) -> objects::Raised {
    let cause = rt.take_exception();
    let _ = rt.raise(Exc::SystemError, message);
    let error = rt.take_exception();
    for (name, value) in [
        (Name::Cause, cause),
        (Name::Context, cause),
        (Name::SuppressContext, Value::TRUE),
    ] {
        if vm::traceback::set_exception_field(rt, error, name, value).is_err() {
            return rt.raised();
        }
    }
    rt.raise_value(error)
}

/// The C `tp_name` of `ty` (its x2 name when it has no C type yet).
fn c_type_name(rt: &mut Rt, ty: Gc<Type>) -> String {
    // SAFETY: after init (every caller runs inside an exported or slot function).
    match unsafe { super::type_to_c(rt, ty) } {
        // SAFETY: a valid type object; `tp_name` is a NUL-terminated string or null.
        Ok(tp) if !unsafe { (*tp).tp_name }.is_null() => unsafe {
            CStr::from_ptr((*tp).tp_name).to_string_lossy().into_owned()
        },
        _ => {
            rt.clear_exception();
            ty.display_name().to_string()
        }
    }
}

/// The class of `self_`'s MRO whose own dict holds the wrapper `def` (CPython's `d_type`).
fn defining_class(rt: &mut Rt, self_: Value, def: &'static MethodDef) -> Gc<Type> {
    let ty = rt.type_of(self_);
    let Some(key) = intern::intern_static(rt, def.name).ok() else {
        rt.clear_exception();
        return ty;
    };
    for class in mro::mro_types(ty) {
        if let Some(namespace) = Gc::<Dict>::downcast(class.dict.get())
            && let Ok(Some(found)) = dict::lookup(rt, namespace, key)
            && descr::native_def(found).is_some_and(|found| ptr::eq(found, def))
        {
            return class;
        }
        rt.clear_exception();
    }
    ty
}

/// `wrapper NAME() takes no keyword arguments` when keywords were passed to a wrapper that
/// takes none.
fn reject_keywords(rt: &mut Rt, name: &str, kwnames: Value) -> PyResult<()> {
    if kwnames.is_none() || keyword_count(kwnames) == 0 {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format!("wrapper {name}() takes no keyword arguments"),
    ))
}

/// The number of keyword arguments `kwnames` names.
fn keyword_count(kwnames: Value) -> usize {
    Gc::<objects::tuple::Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

/// CPython's `check_num_args`: `expected N argument(s), got M`.
fn check_num_args(rt: &mut Rt, args: &[Value], expected: usize) -> PyResult<()> {
    if args.len() == expected {
        return Ok(());
    }
    let plural = if expected == 1 { "" } else { "s" };
    Err(rt.raise(
        Exc::TypeError,
        format!("expected {expected} argument{plural}, got {}", args.len()),
    ))
}

/// CPython's `PyArg_UnpackTuple(args, name, min, max, ...)` count check.
fn unpack(rt: &mut Rt, name: &str, args: &[Value], min: usize, max: usize) -> PyResult<()> {
    let given = args.len();
    if (min..=max).contains(&given) {
        return Ok(());
    }
    let (bound, count) = if min == max {
        ("", min)
    } else if given < min {
        ("at least ", min)
    } else {
        ("at most ", max)
    };
    let plural = if count == 1 { "" } else { "s" };
    Err(rt.raise(
        Exc::TypeError,
        format!("{name} expected {bound}{count} argument{plural}, got {given}"),
    ))
}

/// `PyNumber_AsSsize_t(arg, PyExc_OverflowError)`.
fn as_ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    number::index_isize(rt, value, Some(Exc::OverflowError))
}

/// The positional C tuple and keyword dict (NULL without keywords) of a vectorcall-style
/// argument list. Like C methods, slots need not bind the tuple unless C lets it escape.
///
/// # Safety
/// After init, inside the call's scope.
unsafe fn pack_call(rt: &mut Rt, args: &[Value], kwnames: Value) -> PyResult<(Owned, Owned)> {
    let keywords = if kwnames.is_none() {
        0
    } else {
        keyword_count(kwnames)
    };
    let positional = args.len() - keywords;
    // SAFETY: forwarded caller contract.
    let tuple = Owned(unsafe { crate::tuple::from_values(rt, &args[..positional]) }?);
    if keywords == 0 {
        return Ok((tuple, Owned(null_mut())));
    }
    let kwargs = crate::call::kwargs_dict(rt, &args[positional..], kwnames)?;
    // SAFETY: forwarded caller contract.
    Ok((tuple, unsafe { Owned::new(rt, kwargs) }?))
}

type UnaryFn = unsafe extern "C" fn(*mut PyObject) -> *mut PyObject;
type BinaryFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject;
type TernaryFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> *mut PyObject;
type InquiryFn = unsafe extern "C" fn(*mut PyObject) -> c_int;
type LenFn = unsafe extern "C" fn(*mut PyObject) -> Py_ssize_t;
type SsizeArgFn = unsafe extern "C" fn(*mut PyObject, Py_ssize_t) -> *mut PyObject;
type SsizeObjArgFn = unsafe extern "C" fn(*mut PyObject, Py_ssize_t, *mut PyObject) -> c_int;
type ObjObjArgFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int;
type ObjObjFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> c_int;
type RichCmpFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject, c_int) -> *mut PyObject;
type HashFn = unsafe extern "C" fn(*mut PyObject) -> Py_hash_t;
type DestructorFn = unsafe extern "C" fn(*mut PyObject);
type NewFn = unsafe extern "C" fn(*mut PyTypeObject, *mut PyObject, *mut PyObject) -> *mut PyObject;
type SetAttroFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject, *mut PyObject) -> c_int;
type GetAttrFn = unsafe extern "C" fn(*mut PyObject, *mut c_char) -> *mut PyObject;
type SetAttrFn = unsafe extern "C" fn(*mut PyObject, *mut c_char, *mut PyObject) -> c_int;

/// Reinterprets a slot's `*const c_void` as its C function type.
///
/// # Safety
/// `func` is a non-null C function of type `F` (the slot's declared type).
unsafe fn cast<F: Copy>(func: *const c_void) -> F {
    debug_assert_eq!(size_of::<F>(), size_of::<*const c_void>());
    // SAFETY: caller contract: a function pointer of type `F`, the same size as a pointer.
    unsafe { core::mem::transmute_copy::<*const c_void, F>(&func) }
}

/// Formats a broken C slot result only on its error path.
#[inline]
fn wrapper_result(rt: &mut Rt, raw: Raw, def: &'static MethodDef, self_: Value) -> PyResult<Value> {
    if let Ok(value) = raw
        && !rt.is_pending()
    {
        return Ok(value);
    }
    wrapper_result_slow(rt, raw, def, self_)
}

#[cold]
#[inline(never)]
fn wrapper_result_slow(
    rt: &mut Rt,
    raw: Raw,
    def: &'static MethodDef,
    self_: Value,
) -> PyResult<Value> {
    check_result(rt, raw, &|rt| {
        let class = defining_class(rt, self_, def);
        let tp_name = c_type_name(rt, class);
        format!("<slot wrapper '{}' of '{tp_name}' objects>", def.name)
    })
}

/// The common operator wrappers are separate bodies so a resolved slot calls its C
/// function directly, without dispatching through the general wrapper-kind switch.
fn unary_wrapper(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    reject_keywords(rt, def.name, kwnames)?;
    check_num_args(rt, args, 0)?;
    let raw = {
        let _scope = CallScope::enter(rt);
        // SAFETY: this body is installed only for a unary C slot; `Owned` keeps its argument alive.
        unsafe {
            let s = Owned::new(rt, self_)?;
            raw_object(rt, cast::<UnaryFn>(own_slot(def).func)(s.0))
        }
    };
    wrapper_result(rt, raw, def, self_)
}

fn binary_wrapper<const REFLECTED: bool>(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    reject_keywords(rt, def.name, kwnames)?;
    check_num_args(rt, args, 1)?;
    let raw = {
        let _scope = CallScope::enter(rt);
        // SAFETY: this body is installed only for a binary C slot.
        unsafe {
            let s = Owned::new(rt, self_)?;
            let o = Owned::new(rt, args[0])?;
            let f = cast::<BinaryFn>(own_slot(def).func);
            let result = if REFLECTED { f(o.0, s.0) } else { f(s.0, o.0) };
            raw_object(rt, result)
        }
    };
    wrapper_result(rt, raw, def, self_)
}

fn richcompare_wrapper(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    reject_keywords(rt, def.name, kwnames)?;
    check_num_args(rt, args, 1)?;
    // SAFETY: this body is installed only for a `tp_richcompare` wrapper.
    let slot = unsafe { own_slot(def) };
    let WrapperKind::RichCompare(op) = slot.slotdef.wrapper else {
        unreachable!("not a rich comparison wrapper");
    };
    let raw = {
        let _scope = CallScope::enter(rt);
        // SAFETY: the live operands and this definition's `richcmpfunc`.
        unsafe {
            let s = Owned::new(rt, self_)?;
            let o = Owned::new(rt, args[0])?;
            raw_object(rt, cast::<RichCmpFn>(slot.func)(s.0, o.0, op))
        }
    };
    wrapper_result(rt, raw, def, self_)
}

/// The body of the remaining forward slot wrappers: `def.data` is its [`ForeignSlot`];
/// the receiver was checked by the descriptor.
fn slot_wrapper(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    // SAFETY: only `wrapper_def` definitions have this body.
    let slot = unsafe { own_slot(def) };
    let slotdef = slot.slotdef;
    if !slotdef.keywords {
        reject_keywords(rt, slotdef.name, kwnames)?;
    }
    // SAFETY: `slot.func` is the C function of this slot (registered by add_operators).
    let raw = unsafe {
        call_wrapped(
            rt,
            slotdef.wrapper,
            slotdef.name,
            slot.func,
            self_,
            args,
            kwnames,
        )
    }?;
    wrapper_result(rt, raw, def, self_)
}

/// Runs the `wrap_*` logic of `kind` for `func`. `Err` is an argument error raised before the
/// call; `Ok(Err(()))` the C function's error return.
#[expect(clippy::too_many_lines, reason = "one arm per CPython wrap_* function")]
unsafe fn call_wrapped(
    rt: &mut Rt,
    kind: WrapperKind,
    name: &'static str,
    func: *const c_void,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Raw> {
    // Argument checks and conversions that may run Python happen before the scope.
    match kind {
        WrapperKind::None => Err(rt.raise(Exc::SystemError, "a slot without a wrapper was called")),
        WrapperKind::Unary
        | WrapperKind::Binary
        | WrapperKind::BinaryLeft
        | WrapperKind::BinaryRight
        | WrapperKind::RichCompare(_) => unreachable!("has a dedicated wrapper"),
        WrapperKind::Ternary | WrapperKind::TernaryRight => {
            if !(1..=2).contains(&args.len()) {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("expected 1 or 2 arguments, got {}", args.len()),
                ));
            }
            let third = args.get(1).copied().unwrap_or(Value::NONE);
            let _scope = CallScope::enter(rt);
            // SAFETY: as above.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let o = Owned::new(rt, args[0])?;
                let t = Owned::new(rt, third)?;
                let result = if kind == WrapperKind::TernaryRight {
                    cast::<TernaryFn>(func)(o.0, s.0, t.0)
                } else {
                    cast::<TernaryFn>(func)(s.0, o.0, t.0)
                };
                Ok(raw_object(rt, result))
            }
        }
        WrapperKind::InquiryPred | WrapperKind::Len | WrapperKind::Hash => {
            check_num_args(rt, args, 0)?;
            let result = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    match kind {
                        WrapperKind::InquiryPred => cast::<InquiryFn>(func)(s.0) as isize,
                        WrapperKind::Len => cast::<LenFn>(func)(s.0),
                        _ => cast::<HashFn>(func)(s.0),
                    }
                }
            };
            if result == -1 && rt.is_pending() {
                return Ok(Err(()));
            }
            if kind == WrapperKind::InquiryPred {
                return Ok(Ok(Value::from_bool(result != 0)));
            }
            Ok(objects::int::from_i64(rt, result as i64).map_err(drop))
        }
        WrapperKind::IndexArg => {
            check_num_args(rt, args, 1)?;
            let index = as_ssize(rt, args[0])?;
            let _scope = CallScope::enter(rt);
            // SAFETY: as above.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let result = cast::<SsizeArgFn>(func)(s.0, index);
                Ok(raw_object(rt, result))
            }
        }
        WrapperKind::SqItem => {
            check_num_args(rt, args, 1)?;
            // SAFETY: after init.
            let index = unsafe { getindex(rt, self_, args[0]) }?;
            let _scope = CallScope::enter(rt);
            // SAFETY: as above.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let result = cast::<SsizeArgFn>(func)(s.0, index);
                Ok(raw_object(rt, result))
            }
        }
        WrapperKind::SqSetItem | WrapperKind::SqDelItem => {
            let value = if kind == WrapperKind::SqSetItem {
                unpack(rt, name, args, 2, 2)?;
                Some(args[1])
            } else {
                check_num_args(rt, args, 1)?;
                None
            };
            // SAFETY: after init.
            let index = unsafe { getindex(rt, self_, args[0]) }?;
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let v = Owned::new_or_null(rt, value)?;
                    cast::<SsizeObjArgFn>(func)(s.0, index, v.0)
                }
            };
            Ok(none_unless_error(status == -1 && rt.is_pending()))
        }
        WrapperKind::ObjObjArg | WrapperKind::DelItem => {
            let value = if kind == WrapperKind::ObjObjArg {
                unpack(rt, name, args, 2, 2)?;
                Some(args[1])
            } else {
                check_num_args(rt, args, 1)?;
                None
            };
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let k = Owned::new(rt, args[0])?;
                    let v = Owned::new_or_null(rt, value)?;
                    cast::<ObjObjArgFn>(func)(s.0, k.0, v.0)
                }
            };
            Ok(none_unless_error(status == -1 && rt.is_pending()))
        }
        WrapperKind::ObjObj => {
            check_num_args(rt, args, 1)?;
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let v = Owned::new(rt, args[0])?;
                    cast::<ObjObjFn>(func)(s.0, v.0)
                }
            };
            if status == -1 && rt.is_pending() {
                return Ok(Err(()));
            }
            Ok(Ok(Value::from_bool(status != 0)))
        }
        WrapperKind::Call | WrapperKind::Init => {
            let _scope = CallScope::enter(rt);
            // SAFETY: as above.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let (a, k) = pack_call(rt, args, kwnames)?;
                let result = if kind == WrapperKind::Call {
                    let result = cast::<TernaryFn>(func)(s.0, a.0, k.0);
                    raw_object(rt, result)
                } else {
                    let status = cast::<ObjObjArgFn>(func)(s.0, a.0, k.0);
                    none_unless_error(status < 0)
                };
                k.release_temporary(rt);
                Ok(result)
            }
        }
        WrapperKind::SetAttr | WrapperKind::DelAttr => {
            let value = if kind == WrapperKind::SetAttr {
                unpack(rt, name, args, 2, 2)?;
                Some(args[1])
            } else {
                check_num_args(rt, args, 1)?;
                None
            };
            let what = if kind == WrapperKind::SetAttr {
                "__setattr__"
            } else {
                "__delattr__"
            };
            // SAFETY: after init; `func` is a setattrofunc.
            unsafe { hackcheck(rt, self_, func, what) }?;
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let n = Owned::new(rt, args[0])?;
                    let v = Owned::new_or_null(rt, value)?;
                    cast::<SetAttroFn>(func)(s.0, n.0, v.0)
                }
            };
            Ok(none_unless_error(status < 0))
        }
        WrapperKind::LegacyGetAttr => {
            check_num_args(rt, args, 1)?;
            check_attr_name(rt, args[0])?;
            let _scope = CallScope::enter(rt);
            // SAFETY: as above; `func` is a getattrfunc; the UTF-8 text lives as long as `n`.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let n = Owned::new(rt, args[0])?;
                let text = crate::unicode::PyUnicode_AsUTF8(n.0);
                if text.is_null() {
                    return Ok(Err(()));
                }
                let result = cast::<GetAttrFn>(func)(s.0, text.cast_mut());
                Ok(raw_object(rt, result))
            }
        }
        WrapperKind::LegacySetAttr | WrapperKind::LegacyDelAttr => {
            let value = if kind == WrapperKind::LegacySetAttr {
                unpack(rt, name, args, 2, 2)?;
                Some(args[1])
            } else {
                check_num_args(rt, args, 1)?;
                None
            };
            check_attr_name(rt, args[0])?;
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above; `func` is a setattrfunc (NULL value deletes); the UTF-8
                // text lives as long as `n`.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let n = Owned::new(rt, args[0])?;
                    let v = Owned::new_or_null(rt, value)?;
                    let text = crate::unicode::PyUnicode_AsUTF8(n.0);
                    if text.is_null() {
                        return Ok(Err(()));
                    }
                    cast::<SetAttrFn>(func)(s.0, text.cast_mut(), v.0)
                }
            };
            Ok(none_unless_error(status < 0))
        }
        WrapperKind::Next => {
            check_num_args(rt, args, 0)?;
            let result = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let result = cast::<UnaryFn>(func)(s.0);
                    raw_object(rt, result)
                }
            };
            if result.is_err() && !rt.is_pending() {
                return Err(rt.raise(Exc::StopIteration, ErrArg::Empty));
            }
            Ok(result)
        }
        WrapperKind::DescrGet => {
            unpack(rt, name, args, 1, 2)?;
            let instance = Some(args[0]).filter(|value| !value.is_none());
            let owner = args.get(1).copied().filter(|value| !value.is_none());
            if instance.is_none() && owner.is_none() {
                return Err(rt.raise(Exc::TypeError, "__get__(None, None) is invalid"));
            }
            let _scope = CallScope::enter(rt);
            // SAFETY: as above.
            unsafe {
                let s = Owned::new(rt, self_)?;
                let i = Owned::new_or_null(rt, instance)?;
                let o = Owned::new_or_null(rt, owner)?;
                let result = cast::<TernaryFn>(func)(s.0, i.0, o.0);
                Ok(raw_object(rt, result))
            }
        }
        WrapperKind::DescrSet | WrapperKind::DescrDelete => {
            let value = if kind == WrapperKind::DescrSet {
                unpack(rt, name, args, 2, 2)?;
                Some(args[1])
            } else {
                check_num_args(rt, args, 1)?;
                None
            };
            let status = {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    let i = Owned::new(rt, args[0])?;
                    let v = Owned::new_or_null(rt, value)?;
                    cast::<ObjObjArgFn>(func)(s.0, i.0, v.0)
                }
            };
            Ok(none_unless_error(status < 0))
        }
        WrapperKind::Del => {
            check_num_args(rt, args, 0)?;
            {
                let _scope = CallScope::enter(rt);
                // SAFETY: as above.
                unsafe {
                    let s = Owned::new(rt, self_)?;
                    // Once per object (PEP 442): x2's finalizer reaches tp_finalize through
                    // `__del__`, and tp_dealloc's PyObject_CallFinalizerFromDealloc must not
                    // run it again.
                    crate::alloc::finalize_once(s.0, cast::<DestructorFn>(func));
                }
            }
            Ok(Ok(Value::NONE))
        }
        WrapperKind::Buffer => {
            check_num_args(rt, args, 1)?;
            Ok(buffer::dunder_buffer(rt, self_, args[0]).map_err(drop))
        }
        WrapperKind::ReleaseBuffer => {
            check_num_args(rt, args, 1)?;
            Ok(buffer::dunder_release_buffer(rt, self_, args[0]).map_err(drop))
        }
    }
}

/// `PyObject_GetAttr`'s check of an attribute name before a legacy `tp_getattr`/`tp_setattr`
/// call: a `str` (subclasses included).
fn check_attr_name(rt: &mut Rt, name: Value) -> PyResult<()> {
    if rt.type_of(name).flags().contains(TypeFlags::STR_SUBCLASS) {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "attribute name must be string, not '{}'",
            rt.type_name(name)
        ),
    ))
}

/// `None`, or the error return when `failed`.
const fn none_unless_error(failed: bool) -> Raw {
    if failed { Err(()) } else { Ok(Value::NONE) }
}

/// CPython's `getindex`: `index(arg)`, a negative index adjusted by the type's `sq_length`.
///
/// A key without `__index__` raises what CPython's subscription of a sequence-only type
/// raises (`n['x']` reaches this wrapper in x2, CPython's `PySequence_GetItem` there).
unsafe fn getindex(rt: &mut Rt, self_: Value, arg: Value) -> PyResult<isize> {
    if rt.type_of(arg).slot(objects::Slot::Index).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "sequence index must be integer, not '{}'",
                rt.type_name(arg)
            ),
        ));
    }
    let index = as_ssize(rt, arg)?;
    if index >= 0 {
        return Ok(index);
    }
    let ty = rt.type_of(self_);
    // SAFETY: after init (caller contract).
    let tp = unsafe { super::type_to_c(rt, ty) }?;
    // SAFETY: a valid type object; its sequence suite is null or valid.
    let sq_length = unsafe {
        let sequence = (*tp).tp_as_sequence;
        if sequence.is_null() {
            None
        } else {
            (*sequence).sq_length
        }
    };
    let Some(sq_length) = sq_length else {
        return Ok(index);
    };
    let length = {
        let _scope = CallScope::enter(rt);
        // SAFETY: after init; a C `lenfunc`.
        unsafe {
            let s = Owned::new(rt, self_)?;
            sq_length(s.0)
        }
    };
    if length < 0 {
        if !rt.is_pending() {
            return Err(rt.raise(Exc::SystemError, "error return without exception set"));
        }
        return Err(rt.raised());
    }
    Ok(index + length)
}

/// CPython's `hackcheck`: refuses `base.__setattr__(obj, ...)` when it would skip a C-level
/// `tp_setattro` override between `base` and `type(obj)` (the "Carlo Verre hack").
unsafe fn hackcheck(rt: &mut Rt, self_: Value, func: *const c_void, what: &str) -> PyResult<()> {
    let ty = rt.type_of(self_);
    // SAFETY: after init (caller contract).
    let tp = unsafe { super::type_to_c(rt, ty) }?;
    let python_setattro = super::slots_rev::generic_setattro();
    // SAFETY: a valid type object.
    let own = unsafe { (*tp).tp_setattro }.map_or(ptr::null(), |f| f as *const c_void);
    let mut defining = tp;
    if let Some(classes) = Gc::<objects::tuple::Tuple>::downcast(ty.mro.get()) {
        for index in (0..tuple::len(classes)).rev() {
            let Some(class) = Gc::<Type>::downcast(tuple::item(classes, index)) else {
                continue;
            };
            // SAFETY: after init.
            let base = unsafe { super::type_to_c(rt, class) }?;
            // SAFETY: a valid type object.
            let setattro =
                unsafe { (*base).tp_setattro }.map_or(ptr::null(), |f| f as *const c_void);
            if setattro == python_setattro {
                continue;
            }
            if setattro == own {
                defining = base;
                break;
            }
        }
    }
    let mut base = defining;
    while !base.is_null() {
        // SAFETY: a valid type object of the base chain.
        let setattro = unsafe { (*base).tp_setattro }.map_or(ptr::null(), |f| f as *const c_void);
        if setattro == func {
            break;
        }
        if setattro != python_setattro {
            // SAFETY: a valid type object.
            let name = unsafe { c_name((*tp).tp_name) };
            return Err(rt.raise(
                Exc::TypeError,
                format!("can't apply this {what} to {name} object"),
            ));
        }
        // SAFETY: as above.
        base = unsafe { (*base).tp_base };
    }
    Ok(())
}

/// A C string as text (`?` for null).
unsafe fn c_name(name: *const c_char) -> String {
    if name.is_null() {
        return "?".to_owned();
    }
    // SAFETY: a NUL-terminated C string (caller contract).
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

/// The body of `__new__` builtins calling a C `tp_new` (CPython's `tp_new_wrapper` after
/// objects' argument and safety checks): `self_` is the class to instantiate.
fn tp_new_body(
    rt: &mut Rt,
    def: &'static MethodDef,
    self_: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    // SAFETY: only `new_def` definitions have this body.
    let slot = unsafe { own_slot(def) };
    let Some(subtype) = Gc::<Type>::downcast(self_) else {
        return Err(rt.raise(Exc::SystemError, "__new__() called with non-type 'self'"));
    };
    // SAFETY: after init.
    let subtype_c = unsafe { super::type_to_c(rt, subtype) }?;
    // CPython's tp_new_wrapper calls `type->tp_new` of the class holding the builtin as read
    // now: C code may assign `tp_new` after PyType_Ready (numpy's string DTypes).
    // SAFETY: `subtype_c` is the C type of `subtype`.
    let owner = unsafe { cached_new_owner(rt, subtype, subtype_c, def) };
    let owner_c = if owner == subtype {
        subtype_c
    } else {
        // SAFETY: after init.
        unsafe { super::type_to_c(rt, owner) }?
    };
    // SAFETY: a valid type object.
    let current = unsafe { (*owner_c).tp_new };
    let describe = move |rt: &mut Rt| {
        let owner = new_owner(rt, subtype, def);
        // SAFETY: after init.
        let address = unsafe { super::type_to_c(rt, owner) }.map_or(0, |tp| tp.addr());
        rt.clear_exception();
        format!("<built-in method __new__ of type object at {address:#x}>")
    };
    // SAFETY: this definition's slot is a `newfunc`.
    let func = current.unwrap_or_else(|| unsafe { cast::<NewFn>(slot.func) });
    let alloc_only = ptr::fn_addr_eq(func, crate::alloc::PyType_GenericNew as NewFn)
        || (args.is_empty()
            && super::slots_rev::is_object_new(func)
            && subtype.layout().kind == Some(abi::ObjKind::CObject)
            && !subtype.has_flags(TypeFlags::ABSTRACT));
    let raw = {
        let _scope = CallScope::enter(rt);
        // SAFETY: a valid type object and its `newfunc`. The default constructors only
        // delegate to tp_alloc in these cases; custom allocators still run.
        unsafe {
            if alloc_only {
                let result = crate::alloc::generic_new_instance(rt, subtype_c);
                raw_object(rt, result)
            } else {
                let (a, k) = pack_call(rt, args, kwnames)?;
                let result = func(subtype_c, a.0, k.0);
                let raw = raw_object(rt, result);
                k.release_temporary(rt);
                raw
            }
        }
    };
    check_result(rt, raw, &describe)
}

/// [`new_owner`] through `subtype`'s record, which keeps the answer for one definition while
/// the x2 type's version holds (any change to its namespace, bases or MRO, or a base's, bumps
/// it).
///
/// # Safety
/// After init; `subtype_c` is the C type of `subtype`.
unsafe fn cached_new_owner(
    rt: &mut Rt,
    subtype: Gc<Type>,
    subtype_c: *mut PyTypeObject,
    def: &'static MethodDef,
) -> Gc<Type> {
    let version = subtype.version.get();
    let key = ptr::from_ref(def).addr();
    if version != 0
        // SAFETY: a valid type object (caller contract); the reference ends in this statement.
        && let Some(record) = unsafe { super::record(subtype_c) }
        && let Some((found, filled, owner)) = record.new_owner
        && found == key
        && filled == version
    {
        // SAFETY: the class was on `subtype`'s MRO at this version, so it is alive.
        return unsafe { Gc::from_header(owner) };
    }
    let owner = new_owner(rt, subtype, def);
    if version != 0
        && subtype.version.get() == version
        // SAFETY: as above.
        && let Some(record) = unsafe { super::record(subtype_c) }
    {
        record.new_owner = Some((key, version, owner.header_ptr()));
    }
    owner
}

/// The class of `subtype`'s MRO whose own `__new__` is `def`.
fn new_owner(rt: &mut Rt, subtype: Gc<Type>, def: &'static MethodDef) -> Gc<Type> {
    let key = rt.name(Name::New);
    for class in mro::mro_types(subtype) {
        if let Some(namespace) = Gc::<Dict>::downcast(class.dict.get())
            && let Ok(Some(found)) = dict::lookup(rt, namespace, key)
            && descr::native_def(found).is_some_and(|found| ptr::eq(found, def))
        {
            return class;
        }
        rt.clear_exception();
    }
    subtype
}

/// CPython's `inherit_slots(type, base)` for `PyType_Ready` of C types: copies the slots
/// `tp` leaves null from `base` when `base` defines them (differently from its own base), with
/// CPython's pairing rules (`tp_getattr`/`tp_getattro`, `tp_setattr`/`tp_setattro`,
/// `tp_richcompare`/`tp_hash` unless the type's dict defines `__eq__` or `__hash__`,
/// `Py_TPFLAGS_HAVE_VECTORCALL` with `tp_call`, `Py_TPFLAGS_METHOD_DESCRIPTOR` with
/// `tp_descr_get`, `tp_free` by the GC flag). Suites are inherited only into suites `tp`
/// already has.
///
/// # Safety
/// After init; `tp` and `base` are valid type objects (`tp` being readied, `base` ready).
#[expect(clippy::too_many_lines, reason = "CPython's slot-by-slot copy")]
pub unsafe fn inherit_slots(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    base: *mut PyTypeObject,
) -> PyResult<()> {
    macro_rules! copy_suite {
        ($suite:ident, [$($field:ident),* $(,)?]) => {
            // SAFETY: valid type objects; suite pointers are null or valid (caller contract).
            unsafe {
                let own = (*tp).$suite;
                let theirs = (*base).$suite;
                if !own.is_null() && !theirs.is_null() {
                    let basebase = (*base).tp_base;
                    let grand = if basebase.is_null() { null_mut() } else { (*basebase).$suite };
                    $(
                        if (*own).$field.is_none()
                            && let Some(f) = (*theirs).$field
                            && (grand.is_null()
                                || (*grand).$field.map(|g| g as *const c_void) != Some(f as *const c_void))
                        {
                            (*own).$field = Some(f);
                        }
                    )*
                }
            }
        };
    }
    copy_suite!(
        tp_as_number,
        [
            nb_add,
            nb_subtract,
            nb_multiply,
            nb_remainder,
            nb_divmod,
            nb_power,
            nb_negative,
            nb_positive,
            nb_absolute,
            nb_bool,
            nb_invert,
            nb_lshift,
            nb_rshift,
            nb_and,
            nb_xor,
            nb_or,
            nb_int,
            nb_float,
            nb_inplace_add,
            nb_inplace_subtract,
            nb_inplace_multiply,
            nb_inplace_remainder,
            nb_inplace_power,
            nb_inplace_lshift,
            nb_inplace_rshift,
            nb_inplace_and,
            nb_inplace_xor,
            nb_inplace_or,
            nb_true_divide,
            nb_floor_divide,
            nb_inplace_true_divide,
            nb_inplace_floor_divide,
            nb_index,
            nb_matrix_multiply,
            nb_inplace_matrix_multiply,
        ]
    );
    copy_suite!(tp_as_async, [am_await, am_aiter, am_anext, am_send]);
    copy_suite!(
        tp_as_sequence,
        [
            sq_length,
            sq_concat,
            sq_repeat,
            sq_item,
            sq_ass_item,
            sq_contains,
            sq_inplace_concat,
            sq_inplace_repeat,
        ]
    );
    copy_suite!(tp_as_mapping, [mp_length, mp_subscript, mp_ass_subscript]);
    copy_suite!(tp_as_buffer, [bf_getbuffer, bf_releasebuffer]);

    // SAFETY: valid type objects (caller contract).
    let basebase = unsafe { (*base).tp_base };
    // Used inside `unsafe` blocks only: `base` and `basebase` are valid type objects.
    macro_rules! defined {
        ($field:ident) => {
            (*base).$field.is_some()
                && (basebase.is_null()
                    || (*basebase).$field.map(|f| f as *const c_void)
                        != (*base).$field.map(|f| f as *const c_void))
        };
    }
    macro_rules! copy_slot {
        ($field:ident) => {
            // SAFETY: valid type objects.
            unsafe {
                if (*tp).$field.is_none() && defined!($field) {
                    (*tp).$field = (*base).$field;
                }
            }
        };
    }
    copy_slot!(tp_dealloc);
    // SAFETY: valid type objects.
    unsafe {
        if (*tp).tp_getattr.is_none() && (*tp).tp_getattro.is_none() {
            (*tp).tp_getattr = (*base).tp_getattr;
            (*tp).tp_getattro = (*base).tp_getattro;
        }
        if (*tp).tp_setattr.is_none() && (*tp).tp_setattro.is_none() {
            (*tp).tp_setattr = (*base).tp_setattr;
            (*tp).tp_setattro = (*base).tp_setattro;
        }
    }
    copy_slot!(tp_repr);
    // SAFETY: valid type objects.
    unsafe {
        if (*tp).tp_vectorcall_offset == 0
            && (*base).tp_vectorcall_offset != 0
            && (basebase.is_null()
                || (*basebase).tp_vectorcall_offset != (*base).tp_vectorcall_offset)
        {
            (*tp).tp_vectorcall_offset = (*base).tp_vectorcall_offset;
        }
        if (*tp).tp_call.is_none() && (*base).tp_flags & Py_TPFLAGS_HAVE_VECTORCALL != 0 {
            (*tp).tp_flags |= Py_TPFLAGS_HAVE_VECTORCALL;
        }
    }
    copy_slot!(tp_call);
    copy_slot!(tp_str);
    // SAFETY: valid type objects.
    if unsafe { (*tp).tp_richcompare.is_none() && (*tp).tp_hash.is_none() } {
        // SAFETY: after init; a valid type object.
        if !unsafe { overrides_hash(rt, tp) }? {
            // SAFETY: valid type objects.
            unsafe {
                (*tp).tp_richcompare = (*base).tp_richcompare;
                (*tp).tp_hash = (*base).tp_hash;
            }
        }
    }
    copy_slot!(tp_iter);
    copy_slot!(tp_iternext);
    copy_slot!(tp_descr_get);
    // SAFETY: valid type objects.
    unsafe {
        if let Some(get) = (*base).tp_descr_get
            && (*tp).tp_descr_get.map(|f| f as *const c_void) == Some(get as *const c_void)
            && (*tp).tp_flags & Py_TPFLAGS_IMMUTABLETYPE != 0
            && (*base).tp_flags & Py_TPFLAGS_METHOD_DESCRIPTOR != 0
        {
            (*tp).tp_flags |= Py_TPFLAGS_METHOD_DESCRIPTOR;
        }
    }
    copy_slot!(tp_descr_set);
    // SAFETY: valid type objects.
    unsafe {
        if (*tp).tp_dictoffset == 0
            && (*base).tp_dictoffset != 0
            && (basebase.is_null() || (*basebase).tp_dictoffset != (*base).tp_dictoffset)
        {
            (*tp).tp_dictoffset = (*base).tp_dictoffset;
        }
    }
    copy_slot!(tp_init);
    copy_slot!(tp_alloc);
    copy_slot!(tp_is_gc);
    copy_slot!(tp_finalize);
    // SAFETY: valid type objects.
    unsafe {
        let gc = (*tp).tp_flags & Py_TPFLAGS_HAVE_GC;
        if gc == (*base).tp_flags & Py_TPFLAGS_HAVE_GC {
            if (*tp).tp_free.is_none() && defined!(tp_free) {
                (*tp).tp_free = (*base).tp_free;
            }
        } else if gc != 0
            && (*tp).tp_free.is_none()
            && (*base).tp_free.map(|f| f as *const c_void) == Some(PyObject_Free as *const c_void)
        {
            (*tp).tp_free = Some(PyObject_GC_Del);
        }
    }
    Ok(())
}

/// CPython's `overrides_hash`: the type's own dict defines `__eq__` or `__hash__`.
unsafe fn overrides_hash(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<bool> {
    // SAFETY: a valid type object (caller contract).
    let Some(ty) = (unsafe { mirror::type_of_c(tp) }) else {
        return Ok(false);
    };
    let Some(namespace) = Gc::<Dict>::downcast(ty.dict.get()) else {
        return Ok(false);
    };
    for name in [Name::Eq, Name::Hash] {
        let key = rt.name(name);
        if dict::contains(rt, namespace, key)? {
            return Ok(true);
        }
    }
    Ok(false)
}
