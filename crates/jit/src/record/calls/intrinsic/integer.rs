//! Python's `is_integer` methods and the non-coercing JS `Number` predicates.

use core::ops::Range;

use abi::CmpOp;
use objects::Intrinsic;

use super::{Input, RecResult, Recorder};
use crate::ir::ops::FPM_TRUNC;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::arith::compare_guard;

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let seen = first.value(rec);
    match kind {
        Intrinsic::IntIsInteger if args.is_empty() && seen.is_int() => {}
        Intrinsic::FloatIsInteger if args.is_empty() && seen.is_float() => {}
        // These statics ignore extra positional arguments and never coerce their first.
        Intrinsic::NumberIsInteger | Intrinsic::NumberIsSafeInteger => {}
        _ => return Ok(None),
    }
    if !seen.is_int() && !seen.is_float() {
        if let Input::Slot(slot) = first
            && rec.peek(slot).is_some_and(|r| rec.ty(r) == IrType::I64)
        {
            // A typed read of a wide non-immediate would allocate a boxed integer.
            return Ok(None);
        }
        let x = first.get(rec)?;
        let ty = rec.ty(x);
        if ty == IrType::VAL {
            // A special (e.g. undefined) has no dedicated IR type.
            if !x.is_const() {
                let expected = rec.kval(seen)?;
                rec.guard(IrOp::EQ, x, expected)?;
            }
        } else if ty.kind().is_none() || matches!(ty, IrType::INT | IrType::FLT) {
            return Ok(None);
        }
        return Ok(Some(IrBuf::kbool(false)));
    }
    let x = first.get(rec)?;
    if seen.is_int() && rec.ty(x) == IrType::INT {
        // The entire immediate payload fits in a binary64 significand.
        return Ok(Some(IrBuf::kbool(true)));
    }
    if !seen.is_float() || rec.ty(x) != IrType::FLT {
        return Ok(None);
    }

    let n = seen.as_f64();
    let (op, limit, within) = if kind == Intrinsic::NumberIsSafeInteger {
        const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
        (CmpOp::Le, MAX_SAFE, n.abs() <= MAX_SAFE)
    } else {
        (CmpOp::Lt, f64::INFINITY, n.is_finite())
    };
    if within {
        let integral = n.trunc() == n;
        let whole = rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_TRUNC)?;
        rec.guard(compare_guard(CmpOp::Eq, true, integral), x, whole)?;
        if !integral {
            return Ok(Some(IrBuf::kbool(false)));
        }
    }
    // Infinities equal their truncation. The ordered magnitude check rules out both
    // infinities and NaNs, as well as out-of-range safe integers, without converting to int.
    let abs = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
    let bound = rec.kflt(limit)?;
    rec.guard(compare_guard(op, true, within), abs, bound)?;
    Ok(Some(IrBuf::kbool(within)))
}
