//! `weakrefobject.h`: `PyWeakref_NewRef/NewProxy/GetRef/GetObject/IsDead` and
//! `PyUnstable_Object_ClearWeakRefsNoCallbacks`.
//!
//! Weak references are x2 `weakref` objects (`objects::weakref`); a reference to an extension
//! instance refers to its companion, so it dies when the collector finds the companion
//! unreachable (`docs/contracts/capi.md` §9), and its callback runs at the next poll. The
//! `_PyWeakref_RefType`/`ProxyType`/`CallableProxyType` statics are the types bridge's.

use core::ffi::c_int;
use core::ptr::null_mut;

use abi::Value;
use objects::weakref::{self as wr, WeakKind, WeakRef};
use objects::{Exc, Gc, PyResult, Rt, Slot, Type, attribute, intern};

use crate::ffi::{PyObject, PyTypeObject};
use crate::mirror;
use crate::pins::{PinKey, Role};
use crate::statics;
use crate::types::builtin::{
    _PyWeakref_CallableProxyType, _PyWeakref_ProxyType, _PyWeakref_RefType,
};

/// The x2 type behind one of the weak-reference statics, or `_weakref.<name>`.
///
/// # Safety
/// After [`crate::init`]; `tp` is one of the weak-reference type statics.
unsafe fn weak_type(rt: &mut Rt, tp: *mut PyTypeObject, name: &'static str) -> PyResult<Gc<Type>> {
    // SAFETY: a valid static type object (caller contract).
    if let Some(ty) = unsafe { mirror::type_of_c(tp) } {
        return Ok(ty);
    }
    let module = rt.import_module("_weakref")?;
    let name = intern::intern_static(rt, name)?;
    let ty = attribute::getattr(rt, module, name)?;
    Gc::<Type>::downcast(ty)
        .ok_or_else(|| rt.raise(Exc::SystemError, "_weakref types are not available"))
}

/// A reference (`proxy` false) or proxy to `target` with `callback` (`None` for none),
/// reusing the basic one when there is no callback (`PyWeakref_NewRef`/`NewProxy`).
fn new_reference(rt: &mut Rt, target: Value, callback: Value, proxy: bool) -> PyResult<Value> {
    let (basic, tp, name) = if !proxy {
        (WeakKind::BasicRef, &raw mut _PyWeakref_RefType, "ref")
    } else if target.is_func() || rt.type_of(target).slot(Slot::Call).is_some() {
        (
            WeakKind::BasicProxy,
            &raw mut _PyWeakref_CallableProxyType,
            "CallableProxyType",
        )
    } else {
        (
            WeakKind::BasicProxy,
            &raw mut _PyWeakref_ProxyType,
            "ProxyType",
        )
    };
    if callback.is_none()
        && let Some(existing) = wr::basic(rt, target, basic)
    {
        return Ok(existing.value(rt));
    }
    // SAFETY: after init; `tp` is a weak-reference static.
    let class = unsafe { weak_type(rt, tp, name) }?;
    let kind = if callback.is_none() {
        basic
    } else {
        WeakKind::Other
    };
    wr::allocate(rt, class, target, callback, kind).map(|reference| reference.value(rt))
}

/// `PyWeakref_NewRef` / `PyWeakref_NewProxy` on C objects.
///
/// # Safety
/// Exported-function contract; `ob` valid, `callback` null or valid.
unsafe fn new_ref_or_proxy(
    ob: *mut PyObject,
    callback: *mut PyObject,
    proxy: bool,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let result = unsafe { mirror::value(rt, ob) }.and_then(|target| {
        let callback = if callback.is_null() {
            Value::NONE
        } else {
            // SAFETY: a valid object (caller contract).
            unsafe { mirror::value(rt, callback) }?
        };
        new_reference(rt, target, callback, proxy)
    });
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(rt, result) }
}

/// `PyWeakref_NewRef`: a weak reference to `ob` (new reference); the basic one is reused when
/// `callback` is null or `None`. `TypeError` when `ob` does not support weak references.
///
/// # Safety
/// Exported-function contract; `ob` valid, `callback` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWeakref_NewRef(
    ob: *mut PyObject,
    callback: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { new_ref_or_proxy(ob, callback, false) }
}

/// `PyWeakref_NewProxy`: a weak proxy to `ob` (`CallableProxyType` for callables).
///
/// # Safety
/// Exported-function contract; `ob` valid, `callback` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWeakref_NewProxy(
    ob: *mut PyObject,
    callback: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { new_ref_or_proxy(ob, callback, true) }
}

/// The x2 weak reference of `op`, or `None` when it is not one (null included).
///
/// # Safety
/// After [`crate::init`]; `op` null or valid.
unsafe fn reference_of(rt: &mut Rt, op: *mut PyObject) -> PyResult<Option<Gc<WeakRef>>> {
    if op.is_null() {
        return Ok(None);
    }
    // SAFETY: a valid object (caller contract).
    let value = unsafe { mirror::value(rt, op) }?;
    Ok(Gc::<WeakRef>::downcast(value))
}

/// `PyWeakref_GetRef`: 1 and `*pobj` = a new reference to the referent, 0 and null when it
/// died, -1 and null with `TypeError("expected a weakref")` for anything else.
///
/// # Safety
/// Exported-function contract; `reference` null or valid, `pobj` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWeakref_GetRef(
    reference: *mut PyObject,
    pobj: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (caller contract).
    let (object, rc) = match unsafe { reference_of(rt, reference) } {
        Ok(Some(weak)) => match weak.target() {
            // SAFETY: exported-function contract.
            Some(target) => match unsafe { mirror::new_ref(rt, target) } {
                op if op.is_null() => (op, -1),
                op => (op, 1),
            },
            None => (null_mut(), 0),
        },
        Ok(None) => {
            let _raised = rt.raise(Exc::TypeError, "expected a weakref");
            (null_mut(), -1)
        }
        Err(_) => (null_mut(), -1),
    };
    // SAFETY: valid pointer (caller contract).
    unsafe { *pobj = object };
    rc
}

/// `PyWeakref_GetObject` (deprecated): the referent as a *borrowed* reference (kept alive by
/// a pin on the reference), `Py_None` when it died; `SystemError` (null) for a non-weakref.
///
/// # Safety
/// Exported-function contract; `reference` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWeakref_GetObject(reference: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (caller contract).
    match unsafe { reference_of(rt, reference) } {
        Ok(Some(weak)) => match weak.target() {
            // SAFETY: `reference` is valid; the pin keeps the referent's C object alive while
            // the reference lives.
            Some(target) => unsafe {
                mirror::borrow_in(rt, reference, PinKey::Role(Role::WeakrefTarget), target)
            },
            None => statics::none(),
        },
        Ok(None) => {
            // CPython 3.15.2's `PyErr_BadInternalCall()` in `PyWeakref_GetObject`.
            let _raised = rt.raise(
                Exc::SystemError,
                "Objects/weakrefobject.c:1001: bad argument to internal function",
            );
            null_mut()
        }
        Err(_) => null_mut(),
    }
}

/// `PyWeakref_IsDead`: 1 when the referent died, 0 when alive, -1 with
/// `TypeError("expected a weakref, got T")` for anything else.
///
/// # Safety
/// Exported-function contract; `reference` null or valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyWeakref_IsDead(reference: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (caller contract).
    match unsafe { reference_of(rt, reference) } {
        Ok(Some(weak)) => c_int::from(weak.target().is_none()),
        Ok(None) => {
            if reference.is_null() {
                let _raised = crate::object::null_error(rt);
                return -1;
            }
            // SAFETY: a valid object.
            let name = unsafe { mirror::value(rt, reference) }.and_then(|value| {
                let ty = rt.type_of(value);
                objects::typeops::fully_qualified_name(rt, ty)
            });
            if let Ok(name) = name {
                let _raised = rt.raise(Exc::TypeError, format!("expected a weakref, got {name}"));
            }
            -1
        }
        Err(_) => -1,
    }
}

/// `PyUnstable_Object_ClearWeakRefsNoCallbacks`: nothing to clear. The weak references to a
/// C object are x2 references to its x2 object (companion or mirror value), which the
/// collector clears when that object dies, before a C deallocator can run.
///
/// # Safety
/// `obj` is a valid object.
#[unsafe(no_mangle)]
pub const unsafe extern "C" fn PyUnstable_Object_ClearWeakRefsNoCallbacks(_obj: *mut PyObject) {}
