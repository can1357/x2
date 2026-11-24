//! Calls of natives with a typed entry (ADR 0184, jit-ir.md §6.3): one typed call instead of
//! `CALLG`.
//!
//! At a call whose callee is a native function or method descriptor whose definition has a
//! [`NativeSig`], the recorder takes the typed path when the call passes exactly the sig's
//! arguments positionally and each one is, at recording, a value the contract lets the typed
//! entry receive without coercion ([`accepts`]). It then guards the callee's identity and its
//! definition word (a library close may swap it), a method descriptor's receiver type, and
//! each argument's kind and range, converts the arguments exactly (an int to a double, an
//! integral float to an int only when the binding permits it), and emits the call of the
//! definition's call-table row ([`helpers::typed::native`]). Anything else keeps the existing paths.
//!
//! The entry receives the call's positional window as the interpreter passes it to the boxed
//! body's arguments: a method descriptor's receiver first, a builtin function's bound `self`
//! never.

use core::ops::Range;

use abi::Value;
use compiler::CodeFlags;
use objects::descr::{self, NativeEntry, NativeFunction};
use objects::{MethodDef, NativeSig, SigArg, SigEffects, SigRet};

use super::{Abort, Insn, RecResult, Recorder, as_float, guard_identity, runtime, value_ref};
use crate::helpers::typed::{self, int_range};
use crate::helpers;
use crate::ir::ops::{XLOAD_WIDTH, conv_mode};
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::access::{guard_type_is, kptr};

/// The largest magnitude of an immediate int's payload, which `CONV flt→int` produces.
const IMMEDIATE_LIMIT: f64 = (1_u64 << 46) as f64;

/// Records the call of `callee` (in `callee_slot`) with the positional arguments in `args`
/// through its definition's typed entry; `Ok(false)`, with nothing emitted, when it has none
/// or the call does not qualify.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    args: Range<usize>,
) -> RecResult<bool> {
    if typed::disabled() {
        return Ok(false);
    }
    let Some((def, sig, receiver_owner)) = target(callee) else {
        return Ok(false);
    };
    // A method descriptor's window starts with its receiver.
    if args.len() != sig.args.len() || (receiver_owner.is_some() && args.is_empty()) {
        return Ok(false);
    }
    // A callback may inspect the stack: inlined frames exist only in the snapshot.
    if sig.effects.contains(SigEffects::CALLBACKS) && rec.depth() != 0 {
        return Ok(false);
    }
    let rt = runtime(rec);
    if let Some(owner) = receiver_owner
        && !descr::receiver_fits(rt.type_of(rec.value(args.start)), owner)
    {
        return Ok(false);
    }
    let python_ints = def.typed_window.is_some_and(|window| window.python_ints);
    if !args
        .clone()
        .zip(sig.args)
        .all(|(slot, &kind)| accepts(rec.value(slot), kind, python_ints))
    {
        return Ok(false);
    }
    let Some(id) = typed::native(def) else {
        return Ok(false);
    };

    let target = value_ref(rec, callee_slot)?;
    guard_identity(rec, target, callee)?;
    // The definition word: replaced only by a call (a `bun:ffi` library's `close`), so the
    // load is shared and hoisted until a call that may store.
    let word = callee.addr() + NativeFunction::DEF_OFFSET;
    let at = kptr(rec, word)?;
    let current = rec.emit(IrOp::XLOAD, IrType::PTR, at.0, XLOAD_WIDTH)?;
    let expected = kptr(rec, core::ptr::from_ref(def).addr())?;
    rec.guard(IrOp::EQ, current, expected)?;
    if receiver_owner.is_some() {
        let receiver = rec.get(args.start)?;
        if rec.ty(receiver).base() == IrType::OBJ {
            let ty = runtime(rec).type_of(rec.value(args.start));
            guard_type_is(rec, receiver, ty)?;
        }
    }
    let mut refs = Vec::with_capacity(sig.args.len());
    for (slot, &kind) in args.zip(sig.args) {
        refs.push(argument(rec, slot, kind, python_ints)?);
    }
    let result = helpers::call(rec, id, &refs)?;
    if sig.effects.contains(SigEffects::CALLBACKS) {
        // A callback's exception stays pending while the entry returns: it raises here.
        helpers::call(rec, helpers::EXC_PENDING, &[])?;
    }
    let result = if sig.ret == SigRet::Void {
        if rec.code().has_flags(CodeFlags::JS) {
            rec.kval(Value::UNDEFINED)?
        } else {
            IrRef::NONE
        }
    } else {
        result
    };
    rec.set(insn.a, result);
    Ok(true)
}

/// The definition, sig and (for a method descriptor) receiver owner of a native callee whose
/// definition has a sig.
fn target(
    callee: Value,
) -> Option<(&'static MethodDef, &'static NativeSig, Option<objects::Gc<objects::Type>>)> {
    match descr::native_entry(callee)? {
        NativeEntry::Bound { def, .. } => Some((def, def.sig?, None)),
        NativeEntry::Unbound { def, owner } => Some((def, def.sig?, Some(owner))),
    }
}

/// Whether `value` may be passed to a typed entry as `kind` without coercion
/// (`objects::native_sig::SigArg`), as far as the trace converts it exactly: an integer kind
/// takes an in-range int, or (unless the binding requires Python ints) an integral float
/// representable by `CONV flt→int` and inside the kind's range.
fn accepts(value: Value, kind: SigArg, python_ints: bool) -> bool {
    let number = value.is_int() || value.is_float();
    match kind {
        SigArg::Value => true,
        SigArg::Bool => value.is_bool(),
        SigArg::F64 | SigArg::F32 => number,
        _ => {
            let Some((low, high)) = int_range(kind) else {
                return false;
            };
            let integer = if value.is_int() {
                Some(value.as_int())
            } else if !python_ints && value.is_float() {
                let x = value.as_f64();
                (x.fract() == 0.0 && x.abs() < IMMEDIATE_LIMIT).then_some(x as i64)
            } else {
                None
            };
            integer.is_some_and(|x| (low..=high).contains(&x))
        }
    }
}

/// The ref passed for slot `slot` as `kind` ([`accepts`] held at recording): guarded and
/// converted exactly.
fn argument(rec: &mut Recorder, slot: usize, kind: SigArg, python_ints: bool) -> RecResult<IrRef> {
    match kind {
        SigArg::Value => value_ref(rec, slot),
        SigArg::Bool => {
            let value = rec.get_val(slot)?;
            match rec.ty(value).base() {
                IrType::BOOL => Ok(value),
                IrType::TRUE => rec.ki64(1),
                IrType::FALSE => rec.ki64(0),
                IrType::VAL => rec.emit(IrOp::UNBOX, IrType::BOOL.guarded(), value.0, 0),
                _ => {
                    // Another typed ref of a bool slot: its kind guard holds the constant.
                    let value = rec.get(slot)?;
                    rec.ki64(i64::from(rec.ty(value).base() == IrType::TRUE))
                }
            }
        }
        SigArg::F64 | SigArg::F32 => {
            let number = rec.get(slot)?;
            as_float(rec, number)
        }
        _ => {
            let (low, high) = int_range(kind).unwrap_or((i64::MIN, i64::MAX));
            let number = rec.get(slot)?;
            let ty = rec.ty(number).base();
            // `get` guards the observed tag on load/unbox. Don't pass an existing ref
            // with a different representation to a binding that requires that exact tag.
            if python_ints && ty != IrType::INT {
                return Err(Abort("Python native integer argument is not an immediate int"));
            }
            let int = if ty == IrType::FLT {
                rec.emit(
                    IrOp::CONV,
                    IrType::INT.guarded(),
                    number.0,
                    conv_mode(IrType::FLT, IrType::INT),
                )?
            } else {
                number
            };
            let raw = rec.emit(IrOp::CONV, IrType::I64, int.0, conv_mode(IrType::INT, IrType::I64))?;
            // Every immediate is inside `i64`; narrower and unsigned kinds guard their range.
            let payload = -(1_i64 << 46)..(1_i64 << 46);
            if low > payload.start {
                let bound = rec.ki64(low)?;
                rec.guard(IrOp::GE, raw, bound)?;
            }
            if high < payload.end {
                let bound = rec.ki64(high)?;
                rec.guard(IrOp::LE, raw, bound)?;
            }
            Ok(raw)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_kinds_take_integral_numbers_in_range() {
        let accepts = |v, k| accepts(v, k, false);
        assert!(accepts(Value::from_f64(-0.0), SigArg::I32), "-0 is the integer 0");
        assert!(accepts(Value::from_f64(4_294_967_295.0), SigArg::U32));
        assert!(!accepts(Value::from_f64(4_294_967_296.0), SigArg::U32));
        assert!(!accepts(Value::from_f64(0.5), SigArg::I64));
        assert!(!accepts(Value::from_f64(f64::NAN), SigArg::I8));
        assert!(!accepts(Value::from_f64(2f64.powi(53)), SigArg::I64), "beyond immediates");
        assert!(accepts(Value::int(-128).expect("immediate"), SigArg::I8));
        assert!(!accepts(Value::int(-129).expect("immediate"), SigArg::I8));
        assert!(!accepts(Value::int(-1).expect("immediate"), SigArg::Ptr));
        assert!(!accepts(Value::from_bool(true), SigArg::I32), "a bool is no number here");
    }

    #[test]
    fn python_integer_parameters_require_an_immediate_int() {
        let int = |n| Value::int(n).expect("immediate");
        for kind in [SigArg::I32, SigArg::U32] {
            assert!(accepts(int(7), kind, true));
            assert!(!accepts(Value::from_f64(7.0), kind, true));
            assert!(!accepts(Value::from_bool(true), kind, true));
        }
        assert!(!accepts(int(-1), SigArg::U32, true));
        assert!(accepts(Value::from_f64(7.0), SigArg::F64, true));
        assert!(accepts(int(7), SigArg::F64, true));
        assert!(accepts(Value::from_bool(true), SigArg::Bool, true));
    }

    #[test]
    fn floats_and_bools_take_their_kinds() {
        let accepts = |v, k| accepts(v, k, false);
        assert!(accepts(Value::int(3).expect("immediate"), SigArg::F32));
        assert!(accepts(Value::from_f64(f64::NAN), SigArg::F64));
        assert!(accepts(Value::from_bool(false), SigArg::Bool));
        assert!(!accepts(Value::int(1).expect("immediate"), SigArg::Bool));
        assert!(accepts(Value::NONE, SigArg::Value));
    }
}
