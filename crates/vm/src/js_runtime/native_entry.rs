//! The typed native entry: a boxed-`Value` entry point compiled code calls directly, with the
//! signature that says what it does (ADR 0198).
//!
//! `MethodDef::with_sig` lets a caller of a native skip the argument tuple and the call window
//! when the signature says the native only reads `Value`s and may write, allocate and throw.
//! The entry itself is a plain `extern "C"` function over the calling thread and its `Value`
//! arguments, so the trampoline needs no marshalling.
//!
//! Lives here rather than beside its users because nothing about it is platform-specific:
//! `color` and `wyhash` are pure computations registered the same way `internal:spawn`'s and
//! `node:net`'s natives are.

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet};

use super::{add_natives, type_error};
use crate::VmThread;
use crate::registry::StateKey;

/// Defines a typed entry over boxed `Value` arguments that runs the boxed body.
macro_rules! value_entry {
    ($entry:ident, $body:path, $($a:ident),*) => {
        extern "C" fn $entry(th: *mut abi::Thread, $($a: Value),*) -> Value {
            // SAFETY: compiled code calls typed entries with the running thread.
            let rt = unsafe { Rt::from_thread(th) };
            $body(rt, Value::NONE, &[$($a),*]).unwrap_or(Value::ERR)
        }
    };
}
pub(crate) use value_entry;

/// A sig over `Value` arguments returning a `Value` that may raise.
pub(super) const fn value_sig(entry: *const (), args: &'static [SigArg]) -> NativeSig {
    NativeSig {
        entry,
        thread: true,
        args,
        ret: SigRet::Value,
        effects: SigEffects::WRITES.union(SigEffects::ALLOCATES).union(SigEffects::THROWS),
    }
}

/// A sig over `Value` arguments returning a `Value` that may raise and run JavaScript (a
/// coercion's `toString`/`valueOf`, a user `Symbol.*` method, a replacer callback).
pub(super) const fn callback_sig(entry: *const (), args: &'static [SigArg]) -> NativeSig {
    NativeSig { entry, thread: true, args, ret: SigRet::Value, effects: SigEffects::CALLBACKS.union(SigEffects::THROWS) }
}

pub(super) const V1: &[SigArg] = &[SigArg::Value];
pub(super) const V2: &[SigArg] = &[SigArg::Value, SigArg::Value];
pub(super) const V3: &[SigArg] = &[SigArg::Value, SigArg::Value, SigArg::Value];

/// A positional native of exactly `count` arguments.
pub(super) const fn positional(name: &'static str, count: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: count, max: count, f })
}

/// The natives dict of `key`, built once per interpreter from `functions`.
///
/// # Errors
/// Allocation failures.
pub(super) fn natives_module(vm: &mut VmThread, key: &'static StateKey, functions: &'static [MethodDef]) -> PyResult<Value> {
    let cached = vm.state(key);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let module = dict::new(&mut vm.rt)?;
    let storage = Gc::<Dict>::exact(module).expect("fresh dict");
    add_natives(&mut vm.rt, storage, functions)?;
    vm.set_state(key, module);
    Ok(module)
}

/// An integral JS number in `i32`'s range.
pub(super) fn int_arg(rt: &mut Rt, value: Value, what: &str) -> PyResult<i32> {
    let number = if value.is_int() {
        Some(value.as_int())
    } else if value.is_float() && value.as_f64().fract() == 0.0 && value.as_f64().abs() < 9.0e15 {
        Some(value.as_f64() as i64)
    } else {
        None
    };
    number
        .and_then(|number| i32::try_from(number).ok())
        .ok_or_else(|| type_error(rt, format_args!("internal:spawn: {what} must be an int32")))
}
