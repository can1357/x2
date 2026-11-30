//! Attribute access entry points: `getattr`, `getattr` with a default, `setattr`,
//! `delattr`.
//!
//! **Dispatch.** The type's `__getattribute__` / `__setattr__` / `__delattr__` slot decides:
//! when it is still `object`'s, the generic algorithm `attrs::generic_getattr` /
//! `attrs::generic_setattr` runs directly; when it is still `type`'s and the object is a
//! class, `typeops::type_getattr` / `typeops::type_setattr` run directly; any override is
//! called through the slot. `__getattr__` then handles a miss, whether the miss was an
//! `AttributeError` or the generic algorithm's exception-free `None`.
//!
//! **Misses without exceptions.** [`getattr_opt`] returns `Ok(None)` for a missing
//! attribute; on the default path no `AttributeError` object is ever created (PLAN.md §2.5),
//! which keeps `hasattr`, `getattr(o, n, d)` and `__class_getitem__` probes cheap.

use core::fmt;
use core::hint::cold_path;

use abi::Value;

use crate::attrs;
use crate::call::call_method_value;
use crate::error::{Exc, PyResult, Raised};
use crate::exceptions;
use crate::layout::Gc;
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::Str;
use crate::typeobj::{Type, TypeFlags};
use crate::typeops;

/// `obj.name` (`getattr(obj, name)`); `name` must be a `str`.
pub fn getattr(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Value> {
    check_name(rt, name)?;
    match lookup(rt, obj, name) {
        Ok(Some(value)) => Ok(value),
        Ok(None) => {
            let raised = missing(rt, obj, name);
            Err(attribute_error_context(rt, obj, name, raised))
        }
        Err(raised) => Err(attribute_error_context(rt, obj, name, raised)),
    }
}

/// CPython's `set_attribute_error_context` on a failed `obj.name`: a pending
/// `AttributeError` that has neither `name` nor `obj` gets both (for "Did you mean"
/// suggestions); any other exception passes through untouched.
#[cold]
fn attribute_error_context(rt: &mut Rt, obj: Value, name: Value, raised: Raised) -> Raised {
    if rt.pending_matches(Exc::AttributeError) {
        let exception = rt.exception_value();
        exceptions::set_attribute_error_context(rt, exception, name, obj);
    }
    raised
}

/// `getattr(obj, name, <miss>)`: `Ok(None)` instead of `AttributeError`.
pub fn getattr_opt(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    check_name(rt, name)?;
    if let Some(hook) = rt.shared.get().module_getattr_opt
        && rt.type_of(obj).slot(Slot::GetAttribute)
            == rt.ty(BuiltinType::Module).slot(Slot::GetAttribute)
    {
        if let Some(value) = hook(rt, obj, name)? {
            return Ok(Some(value));
        }
        // A module subclass's own `__getattr__` (pygments' lazy `_automodule`).
        let Some(fallback) = rt.type_of(obj).slot(Slot::GetAttr) else {
            return Ok(None);
        };
        return match call_method_value(rt, fallback, obj, &[name], Value::NONE) {
            Ok(value) => Ok(Some(value)),
            Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
            Err(raised) => Err(raised),
        };
    }
    match lookup(rt, obj, name) {
        Ok(found) => Ok(found),
        Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => {
            cold_path();
            Err(raised)
        }
    }
}

/// `obj.name = value`.
pub fn setattr(rt: &mut Rt, obj: Value, name: Value, value: Value) -> PyResult<()> {
    check_name(rt, name)?;
    store(rt, obj, name, Some(value))
}

/// `del obj.name`.
pub fn delattr(rt: &mut Rt, obj: Value, name: Value) -> PyResult<()> {
    check_name(rt, name)?;
    store(rt, obj, name, None)
}

/// The `__getattribute__` step of `obj.name` alone, without the `__getattr__` fallback.
///
/// The fallback's pre-step (objects-api §16.4): `Ok(None)` for a miss, an `AttributeError`
/// raised by `__getattribute__` included (it is caught, so nothing is pending). `name` must
/// be a `str`. The value of the load is then `type(obj).__getattr__(obj, name)` as is.
pub fn getattribute_opt(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    match getattribute(rt, obj, name) {
        Ok(found) => Ok(found),
        Err(_) if rt.catch(Exc::AttributeError) => Ok(None),
        Err(raised) => Err(raised),
    }
}

/// Whether a method load can skip `__getattribute__` for the generic descriptor rules.
///
/// The resolved slot, not the storage family or the C type's base, decides this: an
/// override or a wrapper copied from an unrelated type must run.
#[inline]
pub fn uses_generic_getattribute(rt: &Rt, ty: Gc<Type>) -> bool {
    let method = ty.slot(Slot::GetAttribute);
    method == rt.ty(BuiltinType::Object).slot(Slot::GetAttribute)
        || method.is_some_and(|method| {
            matches!(
                crate::descr::native_entry(method),
                Some(crate::descr::NativeEntry::Unbound { def, owner })
                    if def.generic_getattro && crate::descr::receiver_fits(ty, owner)
            )
        })
}

/// `type(obj).__getattribute__(obj, name)`, with the generic algorithms run directly;
/// `Ok(None)` is a miss that raised nothing.
fn getattribute(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    let getattribute = rt.type_of(obj).slot(Slot::GetAttribute);
    if getattribute == rt.ty(BuiltinType::Object).slot(Slot::GetAttribute) {
        attrs::generic_getattr(rt, obj, name)
    } else if let Some(class) = Gc::<Type>::downcast(obj)
        && getattribute == rt.ty(BuiltinType::Type).slot(Slot::GetAttribute)
    {
        typeops::type_getattr(rt, class, name)
    } else if let Some(method) = getattribute {
        call_method_value(rt, method, obj, &[name], Value::NONE).map(Some)
    } else {
        Ok(None)
    }
}

/// `__getattribute__`, then `__getattr__` on a miss. `Ok(None)` is a miss that raised
/// nothing.
fn lookup(rt: &mut Rt, obj: Value, name: Value) -> PyResult<Option<Value>> {
    let ty = rt.type_of(obj);
    let Some(fallback) = ty.slot(Slot::GetAttr) else {
        return getattribute(rt, obj, name);
    };
    if let Some(value) = getattribute_opt(rt, obj, name)? {
        return Ok(Some(value));
    }
    call_method_value(rt, fallback, obj, &[name], Value::NONE).map(Some)
}

/// `__setattr__` (`Some`) or `__delattr__` (`None`).
fn store(rt: &mut Rt, obj: Value, name: Value, value: Option<Value>) -> PyResult<()> {
    let slot = if value.is_some() {
        Slot::SetAttr
    } else {
        Slot::DelAttr
    };
    let method = rt.type_of(obj).slot(slot);
    if method == rt.ty(BuiltinType::Object).slot(slot) {
        return attrs::generic_setattr(rt, obj, name, value);
    }
    if let Some(class) = Gc::<Type>::downcast(obj)
        && method == rt.ty(BuiltinType::Type).slot(slot)
    {
        return typeops::type_setattr(rt, class, name, value);
    }
    match (method, value) {
        (Some(method), Some(value)) => {
            call_method_value(rt, method, obj, &[name, value], Value::NONE).map(drop)
        }
        (Some(method), None) => call_method_value(rt, method, obj, &[name], Value::NONE).map(drop),
        (None, _) => {
            let (verb, ty) = (
                if value.is_some() { "assign to" } else { "del" },
                rt.type_name(obj),
            );
            Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "'{ty}' object has no attributes ({verb} .{})",
                    NameText(name)
                ),
            ))
        }
    }
}

/// Requires an attribute name to be a `str`.
#[inline(always)]
fn check_name(rt: &mut Rt, name: Value) -> PyResult<()> {
    if name.is_str() || rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Ok(());
    }
    Err(bad_name(rt, name))
}

/// `TypeError: attribute name must be string, not 'X'`.
#[cold]
#[inline(never)]
fn bad_name(rt: &mut Rt, name: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!(
            "attribute name must be string, not '{}'",
            rt.type_name(name)
        ),
    )
}

/// The `AttributeError` for a miss on the default path.
fn missing(rt: &mut Rt, obj: Value, name: Value) -> Raised {
    if let Some(class) = Gc::<Type>::downcast(obj) {
        return rt.raise(
            Exc::AttributeError,
            format_args!(
                "type object '{}' has no attribute '{}'",
                class.display_name(),
                NameText(name)
            ),
        );
    }
    rt.raise(
        Exc::AttributeError,
        format_args!(
            "'{}' object has no attribute '{}'",
            rt.type_name(obj),
            NameText(name)
        ),
    )
}

/// Displays an attribute name (already checked to be a `str`).
struct NameText(Value);

impl fmt::Display for NameText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(text) = Gc::<Str>::downcast(self.0) {
            return fmt::Display::fmt(&*text, f);
        }
        f.write_str("?")
    }
}
