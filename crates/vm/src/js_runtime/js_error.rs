//! The JS errors x2's natives throw, built without running JavaScript: a builtin error class
//! (or `internal:errors`' coded subclass, when the module that owns the code registered it)
//! with `message`, an optional hidden `code`, and `Error`'s own initializer for name and stack.
//!
//! Lives here rather than in `bun:ffi`, which needs it first, because nothing about it is
//! platform-specific: `Bun.color` and `Bun.hash` throw the same errors on every platform
//! (`bun:ffi` itself stays unix-only for its SysV/AAPCS trampolines).

use abi::Value;
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{Gc, Name, PyResult, Raised, Rt, attribute, attrs, call, mro};

use super::properties::{self, Property};
use super::{
    JS_ERROR_TYPE, JS_RANGE_ERROR_TYPE, JS_TYPE_ERROR_TYPE, name, new_str, registered, vm_of,
};
use crate::registry::StateKey;

/// `(NodeError, NodeTypeError, NodeRangeError)` from `internal:errors`, registered by the
/// module whose errors carry a code (`bun:ffi`).
static ERROR_CLASSES: StateKey = StateKey::new("js.ffi.error_classes");

/// Registers the coded error classes [`new_error`] uses.
pub(super) fn set_error_classes(vm: &mut crate::VmThread, classes: Value) {
    vm.set_state(&ERROR_CLASSES, classes);
}

/// The JavaScript error classes the natives throw.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ErrorKind {
    Error,
    TypeError,
    RangeError,
}

/// A new error of `kind` with `message`, carrying `code` (as Node's coded errors do: an
/// instance of `internal:errors`' coded subclass, `String(e)` reading
/// `TypeError [CODE]: message`, `code` a hidden own property) when given. Runs no
/// JavaScript.
///
/// # Errors
/// Allocation failures.
pub(super) fn new_error(rt: &mut Rt, kind: ErrorKind, code: Option<&str>, message: &str) -> PyResult<Value> {
    let coded = code.and_then(|_| {
        let classes = Gc::<Tuple>::downcast(vm_of(rt).state(&ERROR_CLASSES))?;
        let index = match kind {
            ErrorKind::Error => 0,
            ErrorKind::TypeError => 1,
            ErrorKind::RangeError => 2,
        };
        Gc::<Type>::downcast(tuple::item(classes, index))
    });
    let base = registered(
        rt,
        match kind {
            ErrorKind::Error => &JS_ERROR_TYPE,
            ErrorKind::TypeError => &JS_TYPE_ERROR_TYPE,
            ErrorKind::RangeError => &JS_RANGE_ERROR_TYPE,
        },
    )?;
    let class = coded.unwrap_or(base);
    let text = new_str(rt, message)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(0, text);
        // `__new__` (the exception allocator, native) of the class, then `Error`'s native
        // initializer (message, name, stack): a coded class's own constructor is
        // JavaScript, which these natives must not run.
        let class_value = class.value(rt);
        let key = rt.name(Name::New);
        let allocate = attribute::getattr(rt, class_value, key)?;
        let error = call::call(rt, allocate, &[class_value], Value::NONE)?;
        roots.set(1, error);
        let init = mro::lookup_name(rt, base, Name::Init).expect("Error defines __init__");
        roots.set(2, init);
        call::call_with_self(rt, init, error, &[text], Value::NONE)?;
        if let Some(code) = code {
            let value = new_str(rt, code)?;
            set_own(rt, error, "code", value, false)?;
        }
        Ok(error)
    })
}

/// Stores an own data property (writable, configurable; enumerable or not) on an error.
pub(super) fn set_own(rt: &mut Rt, object: Value, key: &'static str, value: Value, enumerable: bool) -> PyResult<()> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, object);
        roots.set(1, value);
        let key = name(rt, key)?;
        let Some(storage) = attrs::instance_dict(rt, object)? else {
            return Ok(());
        };
        properties::save(rt, storage, key, Property::data(value, true, enumerable, true))
    })
}

/// Raises `error` (an exception instance), or the failure of building it.
pub(super) fn raise(rt: &mut Rt, error: PyResult<Value>) -> Raised {
    match error {
        Ok(error) => rt.raise_value(error),
        Err(raised) => raised,
    }
}

/// Throws a new error ([`new_error`]).
pub(super) fn throw(rt: &mut Rt, kind: ErrorKind, code: Option<&str>, message: &str) -> Raised {
    let error = new_error(rt, kind, code, message);
    raise(rt, error)
}

/// Throws Bun's `throwInvalidArguments`: a `TypeError` coded `ERR_INVALID_ARG_TYPE`.
pub(super) fn invalid_arguments(rt: &mut Rt, message: &str) -> Raised {
    throw(rt, ErrorKind::TypeError, Some("ERR_INVALID_ARG_TYPE"), message)
}
