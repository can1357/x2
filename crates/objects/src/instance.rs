//! Describes the `Instance` storage family.
//!
//! The `Instance` storage family: objects whose whole state lives in the trailing `Value`
//! fields their type declares (contract §4.4). Instances of `object` and of user classes
//! deriving only from `object`, and the struct-like builtins (`float`, `complex`, `property`,
//! dict views, `callable_iterator`, …) all use it. Instance attributes are reached through
//! `crate::attrs`.
//!
//! The family struct is the header plus the inline-value counts, so every `Instance`-family
//! type has the same `basic_size` (`size_of::<Instance>()`) and differs only in its field
//! count; a subclass instance therefore keeps the field indices of its base.
//!
//! **Inline values** (objects-api §15.1). Instances of ordinary classes carry `capacity`
//! attribute value slots right after the struct, indexed by the class's shared keys
//! (`Type::shared_keys`, managed by `crate::attrs`); the type-declared fields follow them. `live`
//! is the number of usable slots: `capacity`, or 0 once the instance's `__dict__` has been
//! materialised. Objects allocated with `size_of::<Instance>()` have no inline slots.
//!
//! Also here: the types of the three constants that are immediates, `NoneType`,
//! `NotImplementedType` and `ellipsis`.

use core::cell::Cell;
use core::ptr;
use core::slice;

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::error::{Exc, PyResult};
use crate::int;
use crate::layout::{Gc, HeapObject};
use crate::names::Name;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{InstanceLayout, MethodDef, NativeFn, Type};
use crate::typeops;

/// The `Instance` family: a header, `capacity` inline attribute values, then the type's
/// fields.
#[repr(C)]
pub struct Instance {
    header: GcHeader,
    /// Inline value slots allocated after the struct; fixed for the object's lifetime.
    capacity: Cell<u32>,
    /// Usable inline slots: `capacity`, or 0 once the `__dict__` is materialised.
    live: Cell<u32>,
}

// SAFETY: `#[repr(C)]` with the header first; all-zero is valid (no inline slots); `trace`
// reports every inline slot (the shared trace walks the fields after them); `size` is the
// struct plus the inline slots, exactly what `new` allocates (and `size_of::<Self>()` for the
// capacity-0 objects other packages allocate).
unsafe impl HeapObject for Instance {
    const KIND: ObjKind = ObjKind::Instance;

    fn trace(&self, tracer: &mut Tracer) {
        let capacity = self.capacity.get() as usize;
        if capacity != 0 {
            // SAFETY: `capacity` slots follow the struct and are initialised before
            // `capacity` is published (`new`).
            tracer.values(unsafe { slice::from_raw_parts(self.values(), capacity) });
        }
    }

    fn size(&self) -> usize {
        size_of::<Self>() + self.capacity.get() as usize * size_of::<Value>()
    }
}

impl Instance {
    /// The first inline value slot.
    #[inline(always)]
    const fn values(&self) -> *mut Value {
        ptr::from_ref(self).cast_mut().cast::<u8>().wrapping_add(size_of::<Self>()).cast()
    }

    /// Number of usable inline slots (0 when the instance has none or its dict is
    /// materialised).
    #[inline(always)]
    pub const fn live(&self) -> usize {
        self.live.get() as usize
    }

    /// Inline slot `index` (`< live()`), `UNBOUND` when unset.
    #[inline(always)]
    pub(crate) const fn slot(&self, index: usize) -> Value {
        assert!(index < self.capacity.get() as usize, "inline slot out of range");
        // SAFETY: in range of the initialised inline slots.
        unsafe { self.values().add(index).read() }
    }
}

impl Gc<Instance> {
    /// Stores into inline slot `index` (`< live()`), behind the barrier; `UNBOUND` clears.
    #[inline]
    pub(crate) fn set_slot(self, rt: &Rt, index: usize, value: Value) {
        assert!(index < self.capacity.get() as usize, "inline slot {index} out of range");
        rt.barrier(self);
        // SAFETY: in range of the inline slots, which live inside the object.
        unsafe { self.values().add(index).write(value) };
    }

    /// Retires the inline slots after the dict has taken over their values: clears them and
    /// sets `live` to 0, permanently.
    pub(crate) fn retire_inline(self, rt: &Rt) {
        for index in 0..self.capacity.get() as usize {
            self.set_slot(rt, index, Value::UNBOUND);
        }
        self.live.set(0);
    }
}

/// The instance behind `obj` when it has usable inline slots.
#[inline]
pub(crate) fn inline_instance(obj: Value) -> Option<Gc<Instance>> {
    Gc::<Instance>::downcast(obj).filter(|instance| instance.live.get() != 0)
}

/// Inline attribute value `index` of `obj` (objects-api §15.3): `None` when `obj` has no
/// usable inline slots, `index` is past them, or the slot is unset. Safe on any value.
#[inline]
pub fn inline_value(obj: Value, index: u32) -> Option<Value> {
    let instance = Gc::<Instance>::downcast(obj)?;
    if index >= instance.live.get() {
        return None;
    }
    let value = instance.slot(index as usize);
    (!value.is_unbound()).then_some(value)
}

/// Overwrites inline attribute value `index` of `obj` when that slot is set; `false` (nothing
/// stored) otherwise, so the caller takes the generic path. Safe on any value.
#[inline]
pub fn set_inline_value(rt: &Rt, obj: Value, index: u32, value: Value) -> bool {
    let Some(instance) = Gc::<Instance>::downcast(obj) else {
        return false;
    };
    if index >= instance.live.get() || instance.slot(index as usize).is_unbound() {
        return false;
    }
    instance.set_slot(rt, index as usize, value);
    true
}

/// Trailing field `field` of `obj` (§4.4); `UNBOUND` when unset or absent. Safe on any value.
#[inline]
pub fn field(rt: &Rt, obj: Value, field: u32) -> Value {
    match rt.fields(obj) {
        Some(fields) if (field as usize) < fields.len() => fields.get(field as usize),
        _ => Value::UNBOUND,
    }
}

/// Stores into trailing field `field` of `obj` behind the barrier; nothing when absent.
#[inline]
pub fn set_field(rt: &Rt, obj: Value, field: u32, value: Value) {
    if let Some(fields) = rt.fields(obj)
        && (field as usize) < fields.len()
    {
        fields.set(rt, field as usize, value);
    }
}

/// The layout of an `Instance`-family type with `fields` fields and no `__dict__`.
pub const fn layout(fields: u16) -> InstanceLayout {
    InstanceLayout {
        fields,
        basic_size: size_of::<Instance>() as u32,
        ..InstanceLayout::family(ObjKind::Instance)
    }
}

/// Registers the family and sets the layouts and namespaces of `object`'s storage and of
/// `NoneType`, `NotImplementedType` and `ellipsis` (§5.3).
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Instance>();
    for builtin in [
        BuiltinType::Object,
        BuiltinType::NoneType,
        BuiltinType::NotImplementedType,
        BuiltinType::Ellipsis,
    ] {
        rt.set_builtin_layout(builtin, layout(0));
    }
    rt.set_builtin_methods(BuiltinType::NoneType, NONE_METHODS);
    rt.set_builtin_methods(BuiltinType::NotImplementedType, NOT_IMPLEMENTED_METHODS);
    rt.set_builtin_methods(BuiltinType::Ellipsis, ELLIPSIS_METHODS);
    Ok(())
}

/// Gets the state saved for an object.
///
/// The state `pickle` and `copy` save for `object` (CPython's `_PyObject_GetState`):
/// `object.__getstate__()`, honouring an overriding `__getstate__`; the default gives
/// `None` without state, the instance dict, or `(dict or None, slots)` for `__slots__`
/// members. May run Python code (`__getstate__`, `copyreg._slotnames`).
pub fn getstate(rt: &mut Rt, object: Value) -> PyResult<Value> {
    typeops::object_getstate(rt, object, false)
}

/// A new instance of `ty` (an `Instance`-family type), every field `UNBOUND`, with the
/// type's inline attribute capacity (`Type::inline_capacity`, §15.1). Runs no Python code.
pub fn new(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let capacity = usize::from(ty.inline_capacity.get());
    let size = size_of::<Instance>() + capacity * size_of::<Value>();
    let instance = rt.alloc::<Instance>(ty, size)?;
    if capacity != 0 {
        let values = instance.values();
        for index in 0..capacity {
            // SAFETY: the allocation has room for `capacity` slots after the struct; nothing
            // can trace them before `capacity` is published below.
            unsafe { values.add(index).write(Value::UNBOUND) };
        }
        instance.capacity.set(capacity as u32);
        instance.live.set(capacity as u32);
    }
    Ok(instance.value(rt))
}

/// The namespace of `NoneType`.
static NONE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(none_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(none_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(none_bool)).with_doc("True if self else False"),
    MethodDef::method("__hash__", NativeFn::NoArgs(none_hash)).with_doc("Return hash(self)."),
    MethodDef::method("__eq__", NativeFn::OneArg(none_eq)).with_doc("Return self==value."),
    MethodDef::method("__ne__", NativeFn::OneArg(none_ne)).with_doc("Return self!=value."),
    MethodDef::method("__lt__", NativeFn::OneArg(unordered)).with_doc("Return self<value."),
    MethodDef::method("__le__", NativeFn::OneArg(unordered)).with_doc("Return self<=value."),
    MethodDef::method("__gt__", NativeFn::OneArg(unordered)).with_doc("Return self>value."),
    MethodDef::method("__ge__", NativeFn::OneArg(unordered)).with_doc("Return self>=value."),
];

/// The namespace of `NotImplementedType`.
static NOT_IMPLEMENTED_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(not_implemented_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(not_implemented_repr))
        .with_doc("Return repr(self)."),
    MethodDef::method("__bool__", NativeFn::NoArgs(not_implemented_bool))
        .with_doc("True if self else False"),
    MethodDef::method("__reduce__", NativeFn::NoArgs(not_implemented_repr))
        .with_doc("Helper for pickle."),
];

/// The namespace of `ellipsis`.
static ELLIPSIS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(ellipsis_new))
        .with_doc("Create and return a new object.  See help(type) for accurate signature."),
    MethodDef::method("__repr__", NativeFn::NoArgs(ellipsis_repr)).with_doc("Return repr(self)."),
    MethodDef::method("__reduce__", NativeFn::NoArgs(ellipsis_repr)).with_doc("Helper for pickle."),
];

/// `TypeError: X takes no arguments` unless the call has none.
fn no_arguments(rt: &mut Rt, args: &[Value], type_name: &str) -> PyResult<()> {
    if args.is_empty() {
        return Ok(());
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("{type_name} takes no arguments"),
    ))
}

/// `NoneType()`: the `None` singleton.
fn none_new(rt: &mut Rt, _cls: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    no_arguments(rt, args, "NoneType")?;
    Ok(Value::NONE)
}

/// `repr(None)`.
const fn none_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::NoneText))
}

/// `bool(None)`.
const fn none_bool(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

/// `hash(None)`: a constant since CPython 3.12.
fn none_hash(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    int::from_i64(rt, 0xFCA8_6420)
}

/// `None == other`: true only for `None`.
const fn none_eq(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_none() {
        Value::TRUE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// `None != other`.
const fn none_ne(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(if other.is_none() {
        Value::FALSE
    } else {
        Value::NOT_IMPLEMENTED
    })
}

/// Orderings of `None`: `NotImplemented`.
const fn unordered(_rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Ok(Value::NOT_IMPLEMENTED)
}

/// `NotImplementedType()`: the `NotImplemented` singleton.
fn not_implemented_new(
    rt: &mut Rt,
    _cls: Value,
    args: &[Value],
    _kwnames: Value,
) -> PyResult<Value> {
    no_arguments(rt, args, "NotImplementedType")?;
    Ok(Value::NOT_IMPLEMENTED)
}

/// `repr(NotImplemented)`.
const fn not_implemented_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::NotImplementedText))
}

/// `bool(NotImplemented)` is an error.
fn not_implemented_bool(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "NotImplemented should not be used in a boolean context",
    ))
}

/// `ellipsis()`: the `Ellipsis` singleton.
fn ellipsis_new(rt: &mut Rt, _cls: Value, args: &[Value], _kwnames: Value) -> PyResult<Value> {
    no_arguments(rt, args, "EllipsisType")?;
    Ok(Value::ELLIPSIS)
}

/// `repr(Ellipsis)`.
const fn ellipsis_repr(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(rt.name(Name::EllipsisText))
}
