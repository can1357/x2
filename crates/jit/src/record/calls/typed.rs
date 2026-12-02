//! Calls of natives with a typed entry (ADR 0184, jit-ir.md §6.3): one typed call instead of
//! `CALLG`.
//!
//! At a call whose callee is a native function or method descriptor whose definition has a
//! [`objects::NativeSig`], the recorder takes the typed path when the call passes exactly the sig's
//! arguments positionally and each one is, at recording, a value the contract lets the typed
//! entry receive without coercion ([`accepts`]). It then guards the callee's identity and its
//! definition word (a library close may swap it), a method descriptor's receiver type, and
//! each argument's kind and range, converts the arguments exactly (an int to a double, an
//! integral float to an int only when the binding permits it), and emits the call of the
//! definition's call-table row ([`helpers::typed::native`]). Inline intrinsics take precedence.
//!
//! The entry receives the call's positional window as the interpreter passes it to the boxed
//! body's arguments: a method descriptor's receiver first, a builtin function's bound `self`
//! never.

use core::ops::Range;

use abi::Value;
use compiler::CodeFlags;
use objects::descr;
use objects::{Gc, MethodDef, SigArg, SigEffects, SigRet, Type};

use super::{Abort, Insn, RecResult, Recorder, as_float, guard_target, runtime, value_ref};
use crate::helpers::typed::{self, int_range};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::access::guard_type_is;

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
    def: &'static MethodDef,
    receiver_owner: Option<Gc<Type>>,
    args: Range<usize>,
) -> RecResult<bool> {
    let Some(sig) = def.sig else { return Ok(false) };
    if typed::disabled() {
        return Ok(false);
    }
    // A method descriptor's window starts with its receiver.
    if args.len() != sig.args.len() || (receiver_owner.is_some() && args.is_empty()) {
        return Ok(false);
    }
    // A callback, or another thread while the GIL is released, may inspect the stack:
    // inlined frames exist only in the snapshot.
    if exposes_frames(sig) && rec.depth() != 0 {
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

    guard_target(rec, callee_slot, callee, def)?;
    if args.len() == 1 && receiver_owner.is_none()
        && let Some(site) = rec.peek(args.start).filter(|r| r.is_const())
        && let Some(bits) = rec.ir().const_bits(site)
        && let Some((class, fields)) = vm::js_runtime::regexp_literal_plan(rt, def, Value::from_bits(bits))
    {
        let class_ref = rec.kobj(class.value(rt))?;
        let version = class.version.get();
        crate::deps::guard_version(rec, class.value(rt), class_ref, crate::ir::Field::TypeVersion, version, version)?;
        helpers::guard_unobserved_allocs(rec)?;
        let object = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
        for (index, value) in fields {
            let value = rec.constant(value)?;
            let slot = rec.emit(IrOp::IREF, IrType::PTR, object.0, index)?;
            rec.emit(IrOp::ISTORE, IrType::NIL, slot.0, value.0)?;
        }
        // The exit recipe sets trailing fields of the new shell using its fixed
        // physical capacity. A consumer using only the immutable program need
        // not allocate the JS wrapper, but an escaping literal is always real.
        rec.set(insn.a, object);
        return Ok(true);
    }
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

/// Calls a typed native using values supplied by an unpacked argument list.
pub(super) fn packed(
    rec: &mut Recorder,
    def: &'static MethodDef,
    owner: Option<Gc<Type>>,
    args: &[super::apply::Argument],
) -> RecResult<Option<IrRef>> {
    let Some(sig) = def.sig else { return Ok(None) };
    if typed::disabled() || sig.args.len() != args.len() || (exposes_frames(sig) && rec.depth() != 0) {
        return Ok(None);
    }
    let python_ints = def.typed_window.is_some_and(|window| window.python_ints);
    if !args.iter().zip(sig.args).all(|(arg, &kind)| accepts(arg.0, kind, python_ints)) {
        return Ok(None);
    }
    if let Some(owner) = owner {
        let Some(&receiver) = args.first() else { return Ok(None) };
        let class = runtime(rec).type_of(receiver.0);
        if !descr::receiver_fits(class, owner) {
            return Ok(None);
        }
        let live = receiver.typed(rec, crate::record::value_type(receiver.0))?;
        if rec.ty(live).base() == IrType::OBJ {
            guard_type_is(rec, live, class)?;
        }
    }
    let Some(id) = typed::native(def) else { return Ok(None) };
    let mut refs = [IrRef::NONE; vm::js_runtime::apply::MAX_PACKED_APPLY + 1];
    for ((slot, arg), &kind) in refs.iter_mut().zip(args).zip(sig.args) {
        *slot = match kind {
            SigArg::Value => arg.1,
            SigArg::Bool => arg.typed(rec, IrType::BOOL)?,
            SigArg::F64 | SigArg::F32 => {
                let number = arg.typed(rec, crate::record::value_type(arg.0))?;
                as_float(rec, number)?
            }
            _ => {
                let number = arg.typed(rec, crate::record::value_type(arg.0))?;
                integer_argument(rec, number, kind, python_ints)?
            }
        };
    }
    finish(rec, id, sig, &refs[..args.len()]).map(Some)
}

/// Whether a call by `sig` lets other code look at the running thread's frames (a callback,
/// another thread while it releases the GIL), so it is recorded only at inline depth 0.
pub(super) const fn exposes_frames(sig: &objects::NativeSig) -> bool {
    sig.effects.contains(SigEffects::CALLBACKS) || sig.effects.contains(SigEffects::YIELDS)
}

/// The typed entry of `def` when it takes exactly `count` boxed values (`SigArg::Value`) and
/// typed calls are on: the shape of a special method's typed entry, whose receiver and
/// operands are objects.
pub(super) fn takes_values(def: &MethodDef, count: usize) -> Option<&'static objects::NativeSig> {
    let sig = def.sig?;
    (!typed::disabled() && sig.args.len() == count && sig.args.iter().all(|&arg| arg == SigArg::Value))
        .then_some(sig)
}

/// A native slot's typed entry called with `receiver` (guarded by its type, which pins the
/// slot) and `args`, all boxed: `None` when `slot` is no method descriptor whose typed entry
/// takes that many values, or when its effects include callbacks inside an inlined frame.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn slot(
    rec: &mut Recorder,
    slot: Value,
    receiver: IrRef,
    args: &[IrRef],
) -> RecResult<Option<IrRef>> {
    let Some(descr::NativeEntry::Unbound { def, .. }) = descr::native_entry(slot) else {
        return Ok(None);
    };
    let Some(sig) = takes_values(def, args.len() + 1) else { return Ok(None) };
    // A callback may inspect the stack: inlined frames exist only in the snapshot.
    if exposes_frames(sig) && rec.depth() != 0 {
        return Ok(None);
    }
    let Some(id) = typed::native(def) else { return Ok(None) };
    let function = rec.kobj(slot)?;
    super::guard_definition(rec, function, def)?;
    let mut refs = Vec::with_capacity(args.len() + 1);
    refs.push(rec.boxed(receiver)?);
    for &arg in args {
        refs.push(rec.boxed(arg)?);
    }
    finish(rec, id, sig, &refs).map(Some)
}

/// Emits the typed call `id` of `sig` with `refs`: the callback check after it, and a void
/// result as `None` (`undefined` in JS code).
pub(super) fn finish(
    rec: &mut Recorder,
    id: crate::ir::CallId,
    sig: &objects::NativeSig,
    refs: &[IrRef],
) -> RecResult<IrRef> {
    let result = helpers::call(rec, id, refs)?;
    if sig.effects.contains(SigEffects::CALLBACKS) {
        // A callback's exception stays pending while the entry returns: it raises here.
        helpers::call(rec, helpers::EXC_PENDING, &[])?;
    }
    if sig.ret != SigRet::Void {
        return Ok(result);
    }
    if rec.code().has_flags(CodeFlags::JS) {
        rec.kval(Value::UNDEFINED)
    } else {
        rec.kval(Value::NONE)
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
            let number = rec.get(slot)?;
            integer_argument(rec, number, kind, python_ints)
        }
    }
}

fn integer_argument(rec: &mut Recorder, number: IrRef, kind: SigArg, python_ints: bool) -> RecResult<IrRef> {
    let (low, high) = int_range(kind).unwrap_or((i64::MIN, i64::MAX));
    let ty = rec.ty(number).base();
    // `get` or the unpacked operand guards the recorded tag. Python bindings
    // must not take an existing ref with another numeric representation.
    if python_ints && ty != IrType::INT {
        return Err(Abort("Python native integer argument is not an immediate int"));
    }
    let int = if ty == IrType::FLT {
        rec.emit(IrOp::CONV, IrType::INT.guarded(), number.0, conv_mode(IrType::FLT, IrType::INT))?
    } else {
        number
    };
    let raw = rec.emit(IrOp::CONV, IrType::I64, int.0, conv_mode(IrType::INT, IrType::I64))?;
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
