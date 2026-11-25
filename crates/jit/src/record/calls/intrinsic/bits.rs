//! `int.bit_length`/`int.bit_count` for immediate Python ints. Wide magnitudes remain the
//! builtin's job.

use core::ops::Range;

use objects::Intrinsic;

use super::{Input, RecResult, Recorder};
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::access;

/// For the exact SSA expression `x & -x` (either operand order), return `x`. Don't look
/// through PHIs: at a back edge those refs may hold values from a different iteration.
fn isolated_low_bit(rec: &mut Recorder, r: IrRef) -> Option<IrRef> {
    let and = rec.ir().ins(r);
    if and.op() != IrOp::BAND || and.t.is_phi() || and.t.base() != IrType::INT {
        return None;
    }
    for (x, neg) in [(and.ref1(), and.ref2()), (and.ref2(), and.ref1())] {
        let neg = rec.ir().ins(neg);
        if neg.op() == IrOp::NEG && !neg.t.is_phi() && neg.ref1() == x {
            return Some(x);
        }
    }
    None
}

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    if !matches!(kind, Intrinsic::BitLength | Intrinsic::BitCount)
        || !args.is_empty()
        || !first.value(rec).is_int()
    {
        return Ok(None);
    }
    let x = first.get(rec)?;
    if rec.ty(x) != IrType::INT {
        return Ok(None);
    }
    // `bit_count` needs the population-count instruction; without it the builtin runs.
    if kind == Intrinsic::BitCount && !crate::target::popcnt() {
        return Ok(None);
    }
    let length = if kind == Intrinsic::BitCount {
        // The count of the absolute magnitude: the immediate fits 47 bits, so `i64` is exact.
        let wide = access::widen(rec, x)?;
        let magnitude = rec.emit(IrOp::ABS, IrType::I64, wide.0, 0)?;
        rec.emit(IrOp::POPCNT, IrType::I64, magnitude.0, 64)?
    } else if let Some(source) = isolated_low_bit(rec, x) {
        // The immediate widened to i64 has at most 46 trailing zeros unless zero. Shifting
        // adds one to that count. For zero, CTZ returns 64 and the mask maps it to zero.
        let wide = access::widen(rec, source)?;
        let one = rec.ki64(1)?;
        let twice = rec.emit(IrOp::BSHL, IrType::I64, wide.0, one.0)?;
        let count = rec.emit(IrOp::CTZ, IrType::I64, twice.0, 64)?;
        let mask = rec.ki64(63)?;
        rec.emit(IrOp::BAND, IrType::I64, count.0, mask.0)?
    } else {
        // Widen before ABS: |-2^46| does not fit in the immediate payload, but fits i64.
        let wide = access::widen(rec, x)?;
        let magnitude = rec.emit(IrOp::ABS, IrType::I64, wide.0, 0)?;
        let count = rec.emit(IrOp::CLZ, IrType::I64, magnitude.0, 64)?;
        let bits = rec.ki64(64)?;
        rec.emit(IrOp::SUB, IrType::I64, bits.0, count.0)?
    };
    rec.emit(IrOp::CONV, IrType::INT, length.0, conv_mode(IrType::I64, IrType::INT)).map(Some)
}
