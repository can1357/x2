//! Legacy `String.prototype.substr(start, length)`. On a BMP source each code point
//! occupies one UTF-16 unit, so the normal substring kernel can copy the selected range.

use core::ops::Range;

use objects::string::{self, Str};
use objects::{Gc, Intrinsic};

use super::{Input, RecResult, Recorder};
use crate::helpers::{self, natives};
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::access::widen;

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    if kind != Intrinsic::Substr {
        return Ok(None);
    }
    let Some(text) = Gc::<Str>::exact(first.value(rec)) else { return Ok(None) };
    let start = args.next();
    let count = args.next();
    if string::unit_width(text) > 2
        || start.is_some_and(|slot| !rec.value(slot).is_int())
        || count.is_some_and(|slot| !rec.value(slot).is_int())
    {
        return Ok(None);
    }

    let source = first.get(rec)?;
    let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    // The low three bits encode width 0 (empty), 1, 2, or 4. Prefix storage is OK:
    // the kernel resolves the source payload, not the trace.
    let four = rec.ki64(4)?;
    let astral = rec.emit(IrOp::BAND, IrType::I64, state.0, four.0)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, astral, zero)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    let lo = if let Some(slot) = start {
        let index = rec.get(slot)?;
        let index = widen(rec, index)?;
        if rec.value(slot).as_int() < 0 {
            rec.guard(IrOp::LT, index, zero)?;
            let relative = rec.emit(IrOp::ADD, IrType::I64, len.0, index.0)?;
            rec.emit(IrOp::MAX, IrType::I64, relative.0, zero.0)?
        } else {
            rec.guard(IrOp::GE, index, zero)?;
            rec.emit(IrOp::MIN, IrType::I64, index.0, len.0)?
        }
    } else {
        zero
    };
    let hi = if let Some(slot) = count {
        let count = rec.get(slot)?;
        let count = widen(rec, count)?;
        let count = rec.emit(IrOp::MAX, IrType::I64, count.0, zero.0)?;
        let remaining = rec.emit(IrOp::SUB, IrType::I64, len.0, lo.0)?;
        let count = rec.emit(IrOp::MIN, IrType::I64, count.0, remaining.0)?;
        rec.emit(IrOp::ADD, IrType::I64, lo.0, count.0)?
    } else {
        len
    };
    helpers::call(rec, natives::JS_SUBSTR, &[source, lo, hi]).map(Some)
}
