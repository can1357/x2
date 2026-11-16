//! `isinstance` and `issubclass` (CPython's `PyObject_IsInstance` / `PyObject_IsSubclass`),
//! with `__instancecheck__`/`__subclasscheck__` overrides on metaclasses and the abstract
//! protocol (`__class__`, `__bases__`) for class-like objects that are not types.

use abi::Value;

use crate::attribute;
use crate::call::call;
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::mro;
use crate::names::Name;
use crate::number::truthy;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::slots;
use crate::tuple::{self, Tuple};
use crate::typeobj::Type;

/// `isinstance(instance, cls)`; `cls` may be a class, a class-like object or a tuple of
/// them (nested).
pub fn isinstance(rt: &mut Rt, instance: Value, cls: Value) -> PyResult<bool> {
    let instance_type = rt.type_of(instance);
    if Gc::<Type>::downcast(cls) == Some(instance_type) {
        return Ok(true);
    }
    if rt.type_of(cls) == rt.ty(BuiltinType::Type) {
        return object_isinstance(rt, instance, cls);
    }
    if let Some(classes) = Gc::<Tuple>::downcast(cls) {
        rt.check_native_stack(" in __instancecheck__")?;
        for index in 0..tuple::len(classes) {
            if isinstance(rt, instance, tuple::item(classes, index))? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(checker) = slots::lookup_special(rt, cls, Name::InstanceCheck)? {
        rt.check_native_stack(" in __instancecheck__")?;
        let result = call(rt, checker, &[instance], Value::NONE)?;
        return truthy(rt, result);
    }
    object_isinstance(rt, instance, cls)
}

/// `issubclass(derived, cls)`; `cls` may be a class, a class-like object or a tuple of them
/// (nested).
pub fn issubclass(rt: &mut Rt, derived: Value, cls: Value) -> PyResult<bool> {
    if rt.type_of(cls) == rt.ty(BuiltinType::Type) {
        if derived == cls {
            return Ok(true);
        }
        return recursive_issubclass(rt, derived, cls);
    }
    if let Some(classes) = Gc::<Tuple>::downcast(cls) {
        rt.check_native_stack(" in __subclasscheck__")?;
        for index in 0..tuple::len(classes) {
            if issubclass(rt, derived, tuple::item(classes, index))? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(checker) = slots::lookup_special(rt, cls, Name::SubclassCheck)? {
        rt.check_native_stack(" in __subclasscheck__")?;
        let result = call(rt, checker, &[derived], Value::NONE)?;
        return truthy(rt, result);
    }
    recursive_issubclass(rt, derived, cls)
}

/// `type.__instancecheck__`: the instance's type (or its `__class__`) derives from `cls`;
/// for a class-like `cls`, the abstract protocol (CPython's `object_isinstance`).
pub(super) fn object_isinstance(rt: &mut Rt, instance: Value, cls: Value) -> PyResult<bool> {
    let class_name = rt.name(Name::Class);
    if let Some(class) = Gc::<Type>::downcast(cls) {
        if mro::is_subtype(rt.type_of(instance), class) {
            return Ok(true);
        }
        let Some(declared) = attribute::getattr_opt(rt, instance, class_name)? else {
            return Ok(false);
        };
        return Ok(match Gc::<Type>::downcast(declared) {
            Some(declared) if declared != rt.type_of(instance) => mro::is_subtype(declared, class),
            _ => false,
        });
    }
    check_class(
        rt,
        cls,
        "isinstance() arg 2 must be a type, a tuple of types, or a union",
    )?;
    match attribute::getattr_opt(rt, instance, class_name)? {
        Some(declared) => abstract_issubclass(rt, declared, cls),
        None => Ok(false),
    }
}

/// `type.__subclasscheck__`: the MRO for two types, the abstract protocol otherwise
/// (CPython's `recursive_issubclass`).
pub(super) fn recursive_issubclass(rt: &mut Rt, derived: Value, cls: Value) -> PyResult<bool> {
    if let (Some(derived), Some(cls)) = (Gc::<Type>::downcast(derived), Gc::<Type>::downcast(cls)) {
        return Ok(mro::is_subtype(derived, cls));
    }
    check_class(rt, derived, "issubclass() arg 1 must be a class")?;
    check_class(
        rt,
        cls,
        "issubclass() arg 2 must be a class, a tuple of classes, or a union",
    )?;
    abstract_issubclass(rt, derived, cls)
}

/// `cls.__bases__` if it is a tuple (CPython's `abstract_get_bases`); `None` otherwise.
fn abstract_bases(rt: &mut Rt, cls: Value) -> PyResult<Option<Gc<Tuple>>> {
    let bases_name = rt.name(Name::Bases);
    Ok(attribute::getattr_opt(rt, cls, bases_name)?.and_then(Gc::<Tuple>::downcast))
}

/// Requires `cls` to have a tuple `__bases__`, raising `TypeError(message)` otherwise.
fn check_class(rt: &mut Rt, cls: Value, message: &'static str) -> PyResult<()> {
    if abstract_bases(rt, cls)?.is_some() {
        return Ok(());
    }
    Err(rt.raise(Exc::TypeError, message))
}

/// Walks `derived.__bases__` looking for `cls` by identity (CPython's
/// `abstract_issubclass`).
fn abstract_issubclass(rt: &mut Rt, derived: Value, cls: Value) -> PyResult<bool> {
    let mut current = derived;
    loop {
        if current == cls {
            return Ok(true);
        }
        let Some(bases) = abstract_bases(rt, current)? else {
            return Ok(false);
        };
        match tuple::len(bases) {
            0 => return Ok(false),
            1 => current = tuple::item(bases, 0),
            count => {
                rt.check_native_stack(" in __issubclass__")?;
                for index in 0..count {
                    if abstract_issubclass(rt, tuple::item(bases, index), cls)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
        }
    }
}
