//! Small JS builtins whose call can be replaced without running user coercions.

use core::ops::Range;

use abi::Value;
use objects::{Gc, MethodDef, string::Str};
use vm::js_runtime::{JsLeaf, parse_int_decimal_radix};

use super::super::{Insn, RecResult, Recorder, access, as_float, guard_target, helpers, value_ref};
use crate::helpers::natives;
use crate::ir::ops::{FPM_SQRT, conv_mode};
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::{arith, slice_use};

/// Record the selected builtin once its input shape requires no coercion through user code.
pub(super) fn record(
    rec: &mut Recorder, insn: &Insn, (callee_slot, callee, def): (usize, Value, &'static MethodDef),
    leaf: JsLeaf, receiver: Option<usize>, mut args: Range<usize>,
) -> RecResult<bool> {
    use JsLeaf::*;
    let limit = match leaf {
        StringSubstring | ParseInt | ObjectIs | Pow => 2,
        Sign => 1,
        Random => 0,
        Hypot => args.len(),
        _ => unreachable!("specialized JS leaf"),
    };
    args.end = args.end.min(args.start + limit);
    let [a, b] = [observed(rec, &args, 0), observed(rec, &args, 1)];
    match leaf {
        StringSubstring
            if receiver.is_none_or(|slot| Gc::<Str>::exact(rec.value(slot)).is_none())
                || ![a, b].into_iter().all(|v| v.is_int() || v.is_undefined()) =>
        {
            return Ok(false);
        }
        ParseInt if !(Gc::<Str>::exact(a).is_some() && primitive_number(b) || a.is_int() && parse_int_decimal_radix(b)) => {
            return Ok(false);
        }
        Pow | Sign | Hypot if !args.clone().all(|slot| primitive_number(rec.value(slot))) => {
            return Ok(false);
        }
        _ => {}
    }

    guard_target(rec, callee_slot, callee, def)?;
    let result = match leaf {
        StringSubstring => {
            let text = rec.get(receiver.expect("substring receiver"))?;
            let text = access::slice_typed(rec, text, IrType::STR)?;
            let lo = operand(rec, &args, 0)?;
            let hi = operand(rec, &args, 1)?;
            slice_use::js_producer(rec, insn, leaf, text, [lo, hi]);
            let lo = slice_use::js_bound(rec, (lo, a), 0)?;
            let hi = slice_use::js_bound(rec, (hi, b), i64::MAX)?;
            helpers::call(rec, natives::JS_STR_SUBSTRING, &[text, lo, hi])?
        }
        ParseInt if a.is_int() => {
            // With a decimal radix the immediate Number has no exponent in its string form.
            if b.is_int() {
                let radix = rec.get(args.start + 1)?;
                let radix = access::slice_typed(rec, radix, IrType::INT)?;
                let expected = rec.kint(b.as_int())?;
                rec.guard(IrOp::EQ, radix, expected)?;
            } else if args.len() == 2 {
                guarded_arg(rec, args.start + 1, b)?;
            }
            let input = rec.get(args.start)?;
            access::slice_typed(rec, input, IrType::INT)?
        }
        ParseInt => {
            let text = rec.get(args.start)?;
            let text = access::slice_typed(rec, text, IrType::STR)?;
            let radix = if args.len() == 2 {
                guarded_arg(rec, args.start + 1, b)?
            } else {
                rec.kval(Value::UNDEFINED)?
            };
            helpers::call(rec, natives::JS_PARSE_INT, &[text, radix])?
        }
        ObjectIs => same_value(rec, &args, a, b)?,
        Pow => {
            let x = number(rec, &args, 0, a)?;
            let y = number(rec, &args, 1, b)?;
            arith::js_pow(rec, x, y, (a, b))?
        }
        Sign => sign(rec, &args, a)?,
        Hypot => hypot(rec, args)?,
        Random => random(rec)?,
        _ => unreachable!("specialized JS leaf"),
    };
    rec.set(insn.a, result);
    Ok(true)
}

const fn numeric(v: Value) -> bool {
    v.is_int() || v.is_float()
}

const fn primitive_number(v: Value) -> bool {
    numeric(v) || v.is_undefined() || v.is_none() || v.is_bool()
}

fn observed(rec: &Recorder, args: &Range<usize>, index: usize) -> Value {
    args.clone().nth(index).map_or(Value::UNDEFINED, |slot| rec.value(slot))
}

fn operand(rec: &mut Recorder, args: &Range<usize>, index: usize) -> RecResult<IrRef> {
    if let Some(slot) = args.clone().nth(index) { value_ref(rec, slot) } else { rec.kval(Value::UNDEFINED) }
}

fn guarded_arg(rec: &mut Recorder, slot: usize, value: Value) -> RecResult<IrRef> {
    let operand = rec.get(slot)?;
    if value.is_undefined() && rec.ir().const_bits(operand) != Some(value.to_bits()) {
        let undef = rec.kval(Value::UNDEFINED)?;
        let boxed = rec.boxed(operand)?;
        rec.guard(IrOp::EQ, boxed, undef)?;
    }
    Ok(operand)
}

fn number(rec: &mut Recorder, args: &Range<usize>, index: usize, value: Value) -> RecResult<IrRef> {
    let Some(slot) = args.clone().nth(index) else { return rec.kflt(f64::NAN) };
    let operand = guarded_arg(rec, slot, value)?;
    if numeric(value) { return Ok(operand); }
    if value.is_bool() { return arith::to_int(rec, operand); }
    rec.kflt(if value.is_undefined() { f64::NAN } else { 0.0 })
}

fn same_value(rec: &mut Recorder, args: &Range<usize>, a: Value, b: Value) -> RecResult<IrRef> {
    if !numeric(a) || !numeric(b) {
        let x = operand(rec, args, 0)?;
        let y = operand(rec, args, 1)?;
        return helpers::call(rec, natives::JS_SAME_VALUE, &[x, y]);
    }
    let x = rec.get(args.start)?;
    let y = rec.get(args.start + 1)?;
    if rec.ty(x) == IrType::INT && rec.ty(y) == IrType::INT {
        return rec.emit(IrOp::CMPEQ, IrType::BOOL, x.0, y.0);
    }
    let x = as_float(rec, x)?;
    let y = as_float(rec, y)?;
    // Only equal doubles need a bit comparison: narrowing retains the sign of either zero,
    // and cannot distinguish two identical nonzero doubles.
    let word = |rec: &mut Recorder, value: IrRef| {
        let w = rec.emit(IrOp::F32PACK, IrType::U32, value.0, 0)?;
        rec.emit(IrOp::CONV, IrType::I64, w.0, conv_mode(IrType::U32, IrType::I64))
    };
    let (xb, yb) = (word(rec, x)?, word(rec, y)?);
    let equal_bits = rec.emit(IrOp::CMPEQ, IrType::BOOL, xb.0, yb.0)?;
    let equal = rec.emit(IrOp::CMPEQ, IrType::BOOL, x.0, y.0)?;
    let equal_numbers = select(rec, equal, equal_bits, equal)?;
    let x_nan = rec.emit(IrOp::CMPNE, IrType::BOOL, x.0, x.0)?;
    let y_nan = rec.emit(IrOp::CMPNE, IrType::BOOL, y.0, y.0)?;
    select(rec, x_nan, y_nan, equal_numbers)
}

fn sign(rec: &mut Recorder, args: &Range<usize>, value: Value) -> RecResult<IrRef> {
    let x = number(rec, args, 0, value)?;
    let [zero, positive, negative] = if rec.ty(x) == IrType::INT {
        [rec.kint(0)?, rec.kint(1)?, rec.kint(-1)?]
    } else {
        [rec.kflt(0.0)?, rec.kflt(1.0)?, rec.kflt(-1.0)?]
    };
    let lt = rec.emit(IrOp::CMPLT, IrType::BOOL, x.0, zero.0)?;
    let gt = rec.emit(IrOp::CMPLT, IrType::BOOL, zero.0, x.0)?;
    let nonpositive = select(rec, lt, negative, x)?;
    select(rec, gt, positive, nonpositive)
}

fn hypot(rec: &mut Recorder, args: Range<usize>) -> RecResult<IrRef> {
    let n = args.len();
    if n == 0 { return rec.kflt(0.0); }
    let component = |rec: &mut Recorder, i| {
        let value = observed(rec, &args, i);
        let r = number(rec, &args, i, value)?;
        as_float(rec, r)
    };
    let x = component(rec, 0)?;
    match n {
        1 => rec.emit(IrOp::ABS, IrType::FLT, x.0, 0),
        2 => {
            let y = component(rec, 1)?;
            helpers::call(rec, natives::JS_HYPOT2, &[x, y])
        }
        3 => {
            let (y, z) = (component(rec, 1)?, component(rec, 2)?);
            helpers::call(rec, natives::JS_HYPOT3, &[x, y, z])
        }
        _ => {
            let mut max = rec.kflt(0.0)?;
            let mut sum = max;
            for i in 0..n {
                let value = if i == 0 { x } else { component(rec, i)? };
                let abs = rec.emit(IrOp::ABS, IrType::FLT, value.0, 0)?;
                sum = helpers::call(rec, natives::JS_HYPOT_STEP, &[max, sum, abs])?;
                let larger = rec.emit(IrOp::CMPLT, IrType::BOOL, max.0, abs.0)?;
                max = select(rec, larger, abs, max)?;
            }
            let inf = rec.kflt(f64::INFINITY)?;
            let infinite = rec.emit(IrOp::CMPEQ, IrType::BOOL, max.0, inf.0)?;
            let root = rec.emit(IrOp::FPMATH, IrType::FLT, sum.0, FPM_SQRT)?;
            let norm = rec.emit(IrOp::MUL, IrType::FLT, root.0, max.0)?;
            select(rec, infinite, max, norm)
        }
    }
}

fn random(rec: &mut Recorder) -> RecResult<IrRef> {
    use vm::js_runtime::{RANDOM_BITS, RANDOM_SHIFTS};

    // The trace belongs to this realm; its globals have seeded the state and the GIL
    // serializes access with other threads. Plain memory lets unrolled draws forward it.
    let realm = access::runtime_mut(rec).shared_mut();
    let realm = access::kptr(rec, (&raw mut *realm).addr())?;
    let low_addr = rec.emit(IrOp::FREF, IrType::PTR, realm.0, Field::RealmRandomState as u16)?;
    let stride = rec.ki64(size_of::<u64>() as i64)?;
    let high_addr = rec.emit(IrOp::ADD, IrType::PTR, low_addr.0, stride.0)?;
    let low = rec.emit(IrOp::XLOAD, IrType::I64, low_addr.0, 3)?;
    let high = rec.emit(IrOp::XLOAD, IrType::I64, high_addr.0, 3)?;
    let mix = |rec: &mut Recorder, value: IrRef, op, shift| {
        let amount = rec.ki64(i64::from(shift))?;
        let shifted = rec.emit(op, IrType::I64, value.0, amount.0)?;
        rec.emit(IrOp::BXOR, IrType::I64, value.0, shifted.0)
    };
    let [left, right, other] = RANDOM_SHIFTS;
    let x = mix(rec, low, IrOp::BSHL, left)?;
    let x = mix(rec, x, IrOp::BSHR, right)?;
    let y = mix(rec, high, IrOp::BSHR, other)?;
    let next = rec.emit(IrOp::BXOR, IrType::I64, x.0, y.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, low_addr.0, high.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, high_addr.0, next.0)?;
    let sum = rec.emit(IrOp::ADD, IrType::I64, high.0, next.0)?;
    let mask = rec.ki64((1_i64 << RANDOM_BITS) - 1)?;
    let bits = rec.emit(IrOp::BAND, IrType::I64, sum.0, mask.0)?;
    let fraction = rec.emit(IrOp::CONV, IrType::FLT, bits.0, conv_mode(IrType::I64, IrType::FLT))?;
    let scale = rec.kflt(1.0 / (1_u64 << RANDOM_BITS) as f64)?;
    rec.emit(IrOp::MUL, IrType::FLT, fraction.0, scale.0)
}

fn select(rec: &mut Recorder, test: IrRef, yes: IrRef, no: IrRef) -> RecResult<IrRef> {
    let pair = rec.emit(IrOp::CARG, IrType::NIL, yes.0, no.0)?;
    rec.emit(IrOp::SELECT, rec.ty(yes).base(), test.0, pair.0)
}
