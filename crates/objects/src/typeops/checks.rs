//! `isinstance` and `issubclass` (CPython's `PyObject_IsInstance` / `PyObject_IsSubclass`),
//! with `__instancecheck__`/`__subclasscheck__` overrides on metaclasses and the abstract
//! protocol (`__class__`, `__bases__`) for class-like objects that are not types.

use std::sync::OnceLock;

use abi::{Kind, Value};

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
use crate::string::Str;
use crate::tuple::{self, Tuple};
use crate::typeobj::{Type, TypeFlags};

/// A metaclass's remembered answers, `(rt, subclass, cls, instance)`: what
/// `cls.__subclasscheck__(subclass)` returns (`instance` false), or what
/// `cls.__instancecheck__` returns for an object whose type and `__class__` are both
/// `subclass` (`instance` true), when the method is known to answer from a cache without
/// running anything a program can observe; `None` when the method must run. Changes nothing.
pub type CachedCheck = fn(&mut Rt, Gc<Type>, Gc<Type>, bool) -> PyResult<Option<bool>>;

/// The registered [`CachedCheck`].
static CACHED_CHECK: OnceLock<CachedCheck> = OnceLock::new();

/// Registers the [`CachedCheck`] [`isinstance`] and [`issubclass`] ask before they call an
/// overridden `__instancecheck__` or `__subclasscheck__` (`_abc` installs `ABCMeta`'s). It
/// finds its state through the runtime it is given, so one function serves every interpreter.
pub fn set_cached_check(check: CachedCheck) {
    // A second registration (another interpreter's `_abc`) registers the same function.
    let _ = CACHED_CHECK.set(check);
}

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
    if let Some(check) = CACHED_CHECK.get()
        && let Some(class) = Gc::<Type>::downcast(cls)
        && let Some(found) = check(rt, instance_type, class, true)?
        && (instance.kind() != Kind::Obj || plain_class_attribute(rt, instance_type))
    {
        return Ok(found);
    }
    if let Some(checker) = slots::lookup_special(rt, cls, Name::InstanceCheck)? {
        rt.check_native_stack(" in __instancecheck__")?;
        let result = call(rt, checker, &[instance], Value::NONE)?;
        return truthy(rt, result);
    }
    object_isinstance(rt, instance, cls)
}

/// [`isinstance`] answered without Python, an allocation or a lookup, `None` when only the
/// general protocol can tell.
///
/// `cls` is a class or a flat exact tuple of classes whose metaclass is exactly `type` (so no
/// `__instancecheck__` override applies). A subtype check that succeeds answers, as CPython's
/// `PyObject_TypeCheck` does before anything else; a failed one answers only when the
/// instance's `__class__` is its type: a builtin with a dedicated value tag, or a type that
/// neither overrides `__getattribute__` nor finds another `__class__` than `object`'s
/// (otherwise `__class__` may name a different class).
pub fn isinstance_quick(rt: &Rt, instance: Value, cls: Value) -> Option<bool> {
    let ty = rt.type_of(instance);
    // CPython's `PyObject_IsInstance` answers `type(inst) is cls` before anything else.
    if Gc::<Type>::downcast(cls) == Some(ty) {
        return Some(true);
    }
    let tagged = instance.kind() != Kind::Obj || plain_class_attribute(rt, ty);
    let metatype = rt.ty(BuiltinType::Type);
    let class_of = |candidate: Value| {
        Gc::<Type>::downcast(candidate).filter(|_| rt.type_of(candidate) == metatype)
    };
    if let Some(class) = class_of(cls) {
        let found = mro::is_subtype(ty, class);
        return (found || tagged).then_some(found);
    }
    // Like CPython's `object_recursive_isinstance`, the first matching entry answers; an
    // entry before it that is not a plain class, or whose failed check needs `__class__`,
    // sends the whole check to the protocol.
    let classes = Gc::<Tuple>::exact(cls)?;
    for index in 0..tuple::len(classes) {
        if mro::is_subtype(ty, class_of(tuple::item(classes, index))?) {
            return Some(true);
        }
        if !tagged {
            return None;
        }
    }
    Some(false)
}

/// Whether `instance.__class__` is `ty` for every instance of `ty`: no `__getattribute__`
/// override, and the `__class__` an MRO lookup finds is `object`'s (a data descriptor, so no
/// instance dict can shadow it). Method-cache lookups only.
fn plain_class_attribute(rt: &Rt, ty: Gc<Type>) -> bool {
    if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) {
        return false;
    }
    let Some(name) = Gc::<Str>::downcast(rt.name(Name::Class)) else {
        return false;
    };
    let object = rt.ty(BuiltinType::Object);
    mro::lookup_cached(rt, ty, name) == mro::lookup_cached(rt, object, name)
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
    if let Some(check) = CACHED_CHECK.get()
        && let (Some(subclass), Some(class)) = (Gc::<Type>::downcast(derived), Gc::<Type>::downcast(cls))
        && let Some(found) = check(rt, subclass, class, false)?
    {
        return Ok(found);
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
