//! Context variables of the C API (`context.h`): `PyContext_*`, `PyContextVar_*` and the
//! `PyContext_Type`, `PyContextVar_Type` and `PyContextToken_Type` statics.
//!
//! The objects are x2's `_contextvars` objects; the functions call their Python-level
//! methods after CPython's exact type checks. Entering and leaving a context without
//! `Context.run`, and `PyContextVar_Get`'s direct lookup, need the current-context state
//! private to the builtins crate's `_contextvars` module, which registers a
//! [`ContextHooks`] table at start-up ([`set_context_hooks`]).

use core::ffi::{CStr, c_char, c_int};
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, Ordering};

use abi::Value;
use objects::{Exc, PyResult, Rt, attribute, intern, string, tuple};
use vm::VmThread;

use crate::ffi::{PyObject, PyTypeObject};
use crate::mirror;
use crate::types::STATIC_TYPE_INIT;

/// `PyContext_Type`: the C face of `_contextvars.Context`.
#[unsafe(no_mangle)]
pub static mut PyContext_Type: PyTypeObject = PyTypeObject {
    tp_name: c"_contextvars.Context".as_ptr(),
    ..STATIC_TYPE_INIT
};

/// `PyContextVar_Type`: the C face of `_contextvars.ContextVar`.
#[unsafe(no_mangle)]
pub static mut PyContextVar_Type: PyTypeObject = PyTypeObject {
    tp_name: c"_contextvars.ContextVar".as_ptr(),
    ..STATIC_TYPE_INIT
};

/// `PyContextToken_Type`: the C face of `_contextvars.Token`.
#[unsafe(no_mangle)]
pub static mut PyContextToken_Type: PyTypeObject = PyTypeObject {
    tp_name: c"_contextvars.Token".as_ptr(),
    ..STATIC_TYPE_INIT
};

/// A `_contextvars` service taking a context.
pub type ContextHook = fn(&mut VmThread, Value) -> PyResult<()>;

/// The builtins crate's `_contextvars` services the C API forwards to.
pub struct ContextHooks {
    /// `PyContext_Enter`: makes `context` current, remembering the previous one; raises
    /// `RuntimeError("cannot enter context: <repr> is already entered")`.
    pub enter: ContextHook,
    /// `PyContext_Exit`: restores the context current before the matching enter; raises
    /// `RuntimeError` when `context` was not entered or is not the current context.
    pub exit: ContextHook,
    /// `PyContextVar_Get` of an exact `ContextVar`: its value in the current context, else
    /// `default` (`Value::MISSING` when absent), else its own default; `None` when there is
    /// none. Runs no Python.
    pub get: fn(&mut VmThread, Value, Value) -> Option<Value>,
}

static CONTEXT_HOOKS: AtomicPtr<ContextHooks> = AtomicPtr::new(null_mut());

/// Registers the builtins crate's `_contextvars` services (the last table wins).
pub fn set_context_hooks(hooks: &'static ContextHooks) {
    CONTEXT_HOOKS.store(ptr::from_ref(hooks).cast_mut(), Ordering::Release);
}

/// The registered `_contextvars` services, or `SystemError`.
fn hooks(rt: &mut Rt) -> PyResult<&'static ContextHooks> {
    let hooks = CONTEXT_HOOKS.load(Ordering::Acquire);
    if hooks.is_null() {
        return Err(rt.raise(Exc::SystemError, "the _contextvars module is not available"));
    }
    // SAFETY: only `&'static ContextHooks` references are stored.
    Ok(unsafe { &*hooks })
}

/// Binds the three statics to the `_contextvars` types (`docs/contracts/capi.md` §8); an
/// interpreter without the import system (no builtins installed) has no contexts to bind.
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: the C API runtime is a `VmThread`'s.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.modules().is_none() {
        return Ok(());
    }
    let name = intern::intern_static(&mut vm.rt, "_contextvars")?;
    let level = Value::int(0).unwrap_or(Value::NONE);
    let module = vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
    let statics = [
        (&raw mut PyContext_Type, "Context"),
        (&raw mut PyContextVar_Type, "ContextVar"),
        (&raw mut PyContextToken_Type, "Token"),
    ];
    for (tp, attr_name) in statics {
        let key = intern::intern_static(&mut vm.rt, attr_name)?;
        let ty = attribute::getattr(&mut vm.rt, module, key)?;
        let Some(ty) = objects::Gc::<objects::Type>::downcast(ty) else {
            return Err(vm.rt.raise(Exc::SystemError, "_contextvars type missing"));
        };
        // SAFETY: a static type object that is not bound yet, touched only on the interpreter
        // thread before any context object crosses into C.
        unsafe { crate::types::adopt_static(&mut vm.rt, tp, ty) }?;
    }
    Ok(())
}

/// True when `value`'s type is exactly the x2 type behind `tp`.
fn is_exact(rt: &Rt, value: Value, tp: *mut PyTypeObject) -> bool {
    // SAFETY: a bound static type object.
    unsafe { mirror::type_of_c(tp) }.is_some_and(|ty| rt.type_of(value).value(rt) == ty.value(rt))
}

/// The value of `op` when it is exactly of type `tp`, else `TypeError("an instance of <what>
/// was expected")`.
///
/// # Safety
/// `op` is a valid object.
unsafe fn checked(
    rt: &mut Rt,
    op: *mut PyObject,
    tp: *mut PyTypeObject,
    what: &str,
) -> PyResult<Value> {
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    if is_exact(rt, value, tp) {
        Ok(value)
    } else {
        Err(rt.raise(
            Exc::TypeError,
            format!("an instance of {what} was expected"),
        ))
    }
}

/// The value of `op` when it is exactly a `contextvars.Context`, else `TypeError`.
///
/// # Safety
/// `op` is a valid object.
pub(crate) unsafe fn context_value(rt: &mut Rt, op: *mut PyObject) -> PyResult<Value> {
    // SAFETY: caller contract; the static's address.
    unsafe { checked(rt, op, &raw mut PyContext_Type, "Context") }
}

/// Calls `object.<method>(*args)`.
fn call_method(
    vm: &mut VmThread,
    object: Value,
    method: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let key = intern::intern_static(&mut vm.rt, method)?;
    // The `_contextvars` types are final and their instances have no `__dict__`, so the
    // class attribute is the instance attribute: call it unbound, without a bound method.
    let ty = vm.rt.type_of(object);
    if let Some(name) = objects::Gc::<string::Str>::downcast(key)
        && let Some(function) = objects::mro::lookup_cached(&vm.rt, ty, name)
    {
        return objects::call::call_method_value(&mut vm.rt, function, object, args, Value::NONE);
    }
    let bound = attribute::getattr(&mut vm.rt, object, key)?;
    vm::call::call_value(vm, bound, args, Value::NONE)
}

/// The x2 type behind `tp` as a value.
fn type_value(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<Value> {
    // SAFETY: a static type object.
    match unsafe { mirror::type_of_c(tp) } {
        Some(ty) => Ok(ty.value(rt)),
        None => Err(rt.raise(Exc::SystemError, "the _contextvars types are not ready")),
    }
}

/// `PyContext_New`: a new empty context (new reference).
#[unsafe(no_mangle)]
pub extern "C" fn PyContext_New() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let class = type_value(&mut vm.rt, &raw mut PyContext_Type)?;
        vm::call::call_value(vm, class, &[], Value::NONE)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyContext_Copy`: a shallow copy of `ctx` (new reference).
///
/// # Safety
/// `ctx` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContext_Copy(ctx: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid object (caller contract); the static's address.
        let ctx = unsafe { checked(&mut vm.rt, ctx, &raw mut PyContext_Type, "Context") }?;
        call_method(vm, ctx, "copy", &[])
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyContext_CopyCurrent`: `contextvars.copy_context()` (new reference).
#[unsafe(no_mangle)]
pub extern "C" fn PyContext_CopyCurrent() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        let name = intern::intern_static(&mut vm.rt, "_contextvars")?;
        let level = Value::int(0).unwrap_or(Value::NONE);
        let module =
            vm::import::import_name(vm, name, Value::NONE, Value::NONE, Value::NONE, level)?;
        call_method(vm, module, "copy_context", &[])
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// Runs a context hook on a checked context; 0 or -1.
///
/// # Safety
/// `ctx` is a valid object.
unsafe fn enter_or_exit(ctx: *mut PyObject, select: fn(&ContextHooks) -> ContextHook) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid object (caller contract); the static's address.
        let ctx = unsafe { checked(&mut vm.rt, ctx, &raw mut PyContext_Type, "Context") }?;
        let hooks = hooks(&mut vm.rt)?;
        select(hooks)(vm, ctx)
    })();
    if result.is_ok() { 0 } else { -1 }
}

/// `PyContext_Enter`: makes `ctx` the current context; 0 or -1.
///
/// # Safety
/// `ctx` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContext_Enter(ctx: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { enter_or_exit(ctx, |hooks| hooks.enter) }
}

/// `PyContext_Exit`: restores the context current before `PyContext_Enter(ctx)`; 0 or -1.
///
/// # Safety
/// `ctx` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContext_Exit(ctx: *mut PyObject) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { enter_or_exit(ctx, |hooks| hooks.exit) }
}

/// `PyContextVar_New`: a new context variable named `name`, with `def` as its default
/// unless null (new reference).
///
/// # Safety
/// `name` is NUL-terminated; `def` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContextVar_New(
    name: *const c_char,
    def: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        if name.is_null() {
            return Err(vm
                .rt
                .raise(Exc::SystemError, "NULL string passed to the C API"));
        }
        // SAFETY: caller contract.
        let text = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        let name = string::from_str(&mut vm.rt, &text)?;
        let class = type_value(&mut vm.rt, &raw mut PyContextVar_Type)?;
        if def.is_null() {
            return vm::call::call_value(vm, class, &[name], Value::NONE);
        }
        // SAFETY: valid object (caller contract).
        let default = unsafe { mirror::value(&mut vm.rt, def) }?;
        let keyword = intern::intern_static(&mut vm.rt, "default")?;
        let kwnames = tuple::from_slice(&mut vm.rt, &[keyword])?;
        vm::call::call_value(vm, class, &[name, default], kwnames)
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyContextVar_Get`: stores the variable's value in the current context (else
/// `default_value`, else its default) as a new reference in `*value`, or null when there is
/// none; 0, or -1 on error.
///
/// # Safety
/// `var` is a valid object; `default_value` null or valid; `value` writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContextVar_Get(
    var: *mut PyObject,
    default_value: *mut PyObject,
    value: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // Fast path for exact `ContextVar` mirrors: avoids `type_of_c` and `rt.type_of`.
        let var = if !var.is_null()
            // SAFETY: valid object (caller contract).
            && unsafe { (*var).ob_type } == &raw mut PyContextVar_Type
            // SAFETY: as above.
            && unsafe { mirror::has_head(var) }
        {
            // SAFETY: headed object.
            let head = unsafe { mirror::head(var) };
            // SAFETY: head is valid.
            let (tag, flags, current) = unsafe { ((*head).tag, (*head).flags, (*head).value) };
            if tag == mirror::HEAD_TAG_OBJECT && flags & mirror::MirrorFlags::BOUND != 0 {
                current
            } else {
                // SAFETY: valid object (caller contract); the static's address.
                unsafe { checked(&mut vm.rt, var, &raw mut PyContextVar_Type, "ContextVar") }?
            }
        } else {
            // SAFETY: valid object (caller contract); the static's address.
            unsafe { checked(&mut vm.rt, var, &raw mut PyContextVar_Type, "ContextVar") }?
        };
        let default = if default_value.is_null() {
            Value::MISSING
        } else {
            // SAFETY: valid object (caller contract).
            unsafe { mirror::value(&mut vm.rt, default_value) }?
        };
        // A direct HAMT probe: `_decimal` reads its context variable on every operation.
        // Without the builtins crate's services, `ContextVar.get` itself.
        let hooks = CONTEXT_HOOKS.load(Ordering::Acquire);
        if !hooks.is_null() {
            // SAFETY: only `&'static ContextHooks` references are stored.
            return Ok((unsafe { &*hooks }.get)(vm, var, default));
        }
        let args: &[Value] = if default.is_missing() { &[] } else { &[default] };
        match call_method(vm, var, "get", args) {
            Ok(found) => Ok(Some(found)),
            Err(_) if vm.rt.catch(Exc::LookupError) => Ok(None),
            Err(raised) => Err(raised),
        }
    })();
    match result {
        Ok(Some(found)) => {
            // SAFETY: exported-function contract.
            match unsafe { mirror::try_new_ref(&mut vm.rt, found) } {
                Ok(op) => {
                    // SAFETY: writable output (caller contract).
                    unsafe { *value = op };
                    0
                }
                Err(_) => {
                    // SAFETY: writable output (caller contract).
                    unsafe { *value = null_mut() };
                    -1
                }
            }
        }
        Ok(None) => {
            // SAFETY: writable output (caller contract).
            unsafe { *value = null_mut() };
            0
        }
        Err(_) => {
            // SAFETY: writable output (caller contract).
            unsafe { *value = null_mut() };
            -1
        }
    }
}

/// `PyContextVar_Set`: sets the variable in the current context; the reset token (new
/// reference).
///
/// # Safety
/// `var` and `value` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContextVar_Set(
    var: *mut PyObject,
    value: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid object (caller contract); the static's address.
        let var = unsafe { checked(&mut vm.rt, var, &raw mut PyContextVar_Type, "ContextVar") }?;
        // SAFETY: valid object (caller contract).
        let value = unsafe { mirror::value(&mut vm.rt, value) }?;
        call_method(vm, var, "set", &[value])
    })();
    // SAFETY: exported-function contract.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PyContextVar_Reset`: restores the variable to its state before the `set` that returned
/// `token`; 0 or -1.
///
/// # Safety
/// `var` and `token` are valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContextVar_Reset(var: *mut PyObject, token: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| {
        // SAFETY: valid objects (caller contract); the statics' addresses.
        let var = unsafe { checked(&mut vm.rt, var, &raw mut PyContextVar_Type, "ContextVar") }?;
        // SAFETY: as above.
        let token = unsafe { checked(&mut vm.rt, token, &raw mut PyContextToken_Type, "Token") }?;
        call_method(vm, var, "reset", &[token])
    })();
    if result.is_ok() { 0 } else { -1 }
}
