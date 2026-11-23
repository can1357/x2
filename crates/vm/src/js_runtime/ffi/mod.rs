//! `internal:ffi`: the natives behind `bun:ffi` (`lib/ts/bun/ffi.ts`), ported from Bun 1.4.4
//! (`src/js/bun/ffi.ts`, `src/runtime/ffi/`, the engine's `JSC::FFI`).
//!
//! - [`library`]: `dlopen`, `linkSymbols`, `CFunction`, the library handle and `close()`.
//!   Every symbol is a native function with a leaked `MethodDef` and `NativeSig` (ADR 0184):
//!   compiled code calls the C symbol itself when its signature is ABI-direct, else a
//!   TinyCC-compiled wrapper over boxed values ([`codegen`]).
//! - [`callback`]: `JSCallback` trampolines (also TinyCC-compiled) and threadsafe dispatch.
//! - [`memory`]: `ptr`, `read.*`, `toArrayBuffer`, `CString`.
//! - [`cc`]: `cc()`, compiling C sources with TinyCC.
//! - [`convert`]: argument and result conversions, as Bun's engine does them.
//!
//! The natives throw the errors Bun's do; coded ones (`ERR_INVALID_ARG_TYPE`, …) are
//! instances of `internal:errors`' Node error classes, which `ffi.ts` hands over at load
//! ([`init`]) so that no native needs to run JavaScript to build them.

mod callback;
mod cc;
mod codegen;
mod convert;
mod library;
mod memory;
mod signature;
mod types;

use abi::Value;
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::typeobj::Type;
use objects::{Gc, MethodDef, Name, NativeFn, PyResult, Raised, Rt, attribute, attrs, call, mro};

use super::properties::{self, Property};
use super::{
    JS_ERROR_TYPE, JS_RANGE_ERROR_TYPE, JS_TYPE_ERROR_TYPE, add_natives, arg, name, new_str, registered, vm_of,
};
use crate::VmThread;
use crate::registry::StateKey;

pub(super) use callback::{release_thread, run_threadsafe, threadsafe_queued, threadsafe_wait_handle};
pub use cc::{ffi_cc_disabled, set_ffi_cc_disabled};

/// The natives dict, built once per interpreter.
static MODULE: StateKey = StateKey::new("js.ffi.natives");
/// `(NodeError, NodeTypeError, NodeRangeError)` from `internal:errors`.
static ERROR_CLASSES: StateKey = StateKey::new("js.ffi.error_classes");

static NATIVES: &[MethodDef] = &[
    // Read their declarations through JS property access, so they can run getters.
    MethodDef::method("dlopen", NativeFn::Positional { min: 2, max: 2, f: library::dlopen }),
    MethodDef::method("linkSymbols", NativeFn::Positional { min: 1, max: 1, f: library::link_symbols }),
    MethodDef::method("cfunction", NativeFn::Positional { min: 2, max: 2, f: library::cfunction }),
    MethodDef::method("viewSource", NativeFn::Positional { min: 2, max: 2, f: library::view_source }),
    MethodDef::method("cc", NativeFn::Positional { min: 1, max: 1, f: cc::cc }),
    MethodDef::method("callback", NativeFn::Positional { min: 3, max: 3, f: callback::create }),
    // Unmaps or retires code that compiled callers may hold.
    MethodDef::method("close", NativeFn::Positional { min: 1, max: 1, f: library::close }),
    MethodDef::method("closeCallback", NativeFn::Positional { min: 2, max: 2, f: callback::close }),
    // Runs once at load with `internal:errors`' classes.
    MethodDef::method("init", NativeFn::Positional { min: 3, max: 3, f: init }),
    memory::PTR,
    memory::TO_ARRAY_BUFFER,
    memory::CSTRING,
];

/// `internal:ffi`: the natives dict, with `read` holding the `read.*` functions.
///
/// # Errors
/// Allocation failures.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    abi::rooted(vm, 2, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let storage = Gc::<Dict>::exact(value).expect("fresh dict");
        add_natives(&mut vm.rt, storage, NATIVES)?;
        let read = dict::new(&mut vm.rt)?;
        roots.set(1, read);
        add_natives(&mut vm.rt, Gc::<Dict>::exact(read).expect("fresh dict"), memory::READERS)?;
        let key = name(&mut vm.rt, "read")?;
        dict::setitem(&mut vm.rt, storage, key, read)?;
        vm.set_state(&MODULE, value);
        Ok(value)
    })
}

/// `init(NodeError, NodeTypeError, NodeRangeError)`.
fn init(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let classes = tuple::from_slice(rt, &args[..3])?;
    vm_of(rt).set_state(&ERROR_CLASSES, classes);
    Ok(Value::UNDEFINED)
}

/// The JavaScript error classes `bun:ffi` throws.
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

/// The positional argument `index`, `undefined` when absent.
pub(super) fn argument(args: &[Value], index: usize) -> Value {
    arg(args, index)
}
