//! One trace for integer reads across changing canonical string widths. The compact
//! layout word is guarded, not the observed width, astral position, length or unit.

use objects::string::{self, Str};
use objects::Gc;

use super::{Field, IrOp, IrRef, IrType, RecResult, Recorder, conv};
use crate::ir::ops::XLOAD_READONLY;

fn layout(rec: &mut Recorder, source: IrRef) -> RecResult<(IrRef, IrRef)> {
    let back = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrUtf16Back as u16)?;
    let back = conv(rec, back, IrType::U32, IrType::I64)?;
    let complex = rec.ki64(i64::from(Str::UTF16_COMPLEX))?;
    rec.guard(IrOp::NE, back, complex)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    Ok((len, back))
}

pub(super) fn length(rec: &mut Recorder, source: IrRef) -> RecResult<IrRef> {
    let (len, back) = layout(rec, source)?;
    length_from(rec, len, back)
}

fn length_from(rec: &mut Recorder, len: IrRef, back: IrRef) -> RecResult<IrRef> {
    let one = rec.ki64(1)?;
    let extra = rec.emit(IrOp::MIN, IrType::I64, back.0, one.0)?;
    rec.emit(IrOp::ADD, IrType::I64, len.0, extra.0)
}

/// A simple-layout `charCodeAt`. A missing cache or multiple astrals keep the pure
/// general lookup. An arbitrary change in astral position does not break a BMP hit.
pub(in crate::record) fn unit(
    rec: &mut Recorder, source: IrRef, index: IrRef, text: Gc<Str>, position: Option<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(observed_back) = text.utf16_back() else { return Ok(None) };
    let n = string::len(text);
    let (len, back) = layout(rec, source)?;
    let index = conv(rec, index, IrType::INT, IrType::I64)?;
    let Some(i) = position.filter(|&i| i < n + usize::from(observed_back != 0)) else {
        let size = length_from(rec, len, back)?;
        rec.guard(IrOp::ULE, size, index)?; // includes negative indices
        return rec.kflt(f64::NAN).map(Some);
    };
    let first = rec.emit(IrOp::SUB, IrType::I64, len.0, back.0)?; // len when all BMP
    let pivot = n - observed_back as usize;
    let pair = observed_back != 0 && (i == pivot || i == pivot + 1);
    let one = rec.ki64(1)?;
    let zero = rec.ki64(0)?;
    let point = if pair {
        rec.guard(IrOp::NE, back, zero)?; // proves both the astral and width 4
        let at = if i == pivot { first } else { rec.emit(IrOp::ADD, IrType::I64, first.0, one.0)? };
        rec.guard(IrOp::EQ, index, at)?;
        first
    } else {
        // The high and low halves map to the same point; on a BMP hit neither is
        // admissible. For an all-BMP string first == len, so the bounds guard suffices.
        let diff = rec.emit(IrOp::SUB, IrType::I64, first.0, index.0)?;
        let sign = rec.ki64(63)?;
        let adjust = rec.emit(IrOp::BSAR, IrType::I64, diff.0, sign.0)?;
        let at = rec.emit(IrOp::ADD, IrType::I64, index.0, adjust.0)?;
        rec.guard(IrOp::ABC, len, at)?;
        rec.guard(IrOp::NE, at, first)?;
        at
    };
    let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
    let state = conv(rec, state, IrType::U32, IrType::I64)?;
    let flag = rec.ki64(i64::from(Str::PREFIX_FLAG))?;
    let prefix = rec.emit(IrOp::BAND, IrType::I64, state.0, flag.0)?;
    let inline = text.has_inline_units();
    rec.guard(if inline { IrOp::EQ } else { IrOp::NE }, prefix, zero)?;
    let tail = rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::StrData as u16)?;
    let data = if inline { tail } else {
        let offset = rec.ki64(Str::PREFIX_BACKING_OFFSET as i64)?;
        let slot = rec.emit(IrOp::ADD, IrType::PTR, tail.0, offset.0)?;
        let backing = rec.emit(IrOp::XLOAD, IrType::PTR, slot.0, 3 | XLOAD_READONLY)?;
        let header = rec.ki64(Str::BACKING_UNITS_OFFSET as i64)?;
        rec.emit(IrOp::ADD, IrType::PTR, backing.0, header.0)?
    };
    let raw = if pair {
        let scale = rec.ki64(2)?;
        let cp = load(rec, data, point, scale, IrType::U32, 2)?;
        let base = rec.ki64(0x10000)?;
        let scalar = rec.emit(IrOp::SUB, IrType::I64, cp.0, base.0)?;
        let (part, tag) = if i == pivot {
            let ten = rec.ki64(10)?;
            (rec.emit(IrOp::BSHR, IrType::I64, scalar.0, ten.0)?, 0xd800)
        } else {
            let mask = rec.ki64(1023)?;
            (rec.emit(IrOp::BAND, IrType::I64, scalar.0, mask.0)?, 0xdc00)
        };
        let tag = rec.ki64(tag)?;
        rec.emit(IrOp::BOR, IrType::I64, part.0, tag.0)?
    } else {
        let bits = rec.ki64(6)?;
        let stride = rec.emit(IrOp::BAND, IrType::I64, state.0, bits.0)?;
        let scale = rec.emit(IrOp::BSHR, IrType::I64, stride.0, one.0)?; // 0, 1, 2
        if inline && cfg!(target_endian = "little") {
            // A halfword at the final Latin-1 unit includes its initialized terminator.
            // Mask that high byte, but keep both bytes of two-/four-byte BMP points.
            let word = load(rec, data, point, scale, IrType::U16, 1)?;
            let multi = rec.emit(IrOp::MIN, IrType::I64, scale.0, one.0)?;
            let hi = rec.ki64(0xff00)?;
            let hi = rec.emit(IrOp::MUL, IrType::I64, multi.0, hi.0)?;
            let lo = rec.ki64(0xff)?;
            let mask = rec.emit(IrOp::BOR, IrType::I64, hi.0, lo.0)?;
            rec.emit(IrOp::BAND, IrType::I64, word.0, mask.0)?
        } else {
            // A prefix may end at its backing's capacity: never read a terminator there.
            let width = string::unit_width(text);
            let log = width.ilog2();
            let expected = rec.ki64(i64::from(log))?;
            rec.guard(IrOp::EQ, scale, expected)?;
            let ty = match width { 1 => IrType::U8, 2 => IrType::U16, _ => IrType::U32 };
            load(rec, data, point, expected, ty, log as u16)?
        }
    };
    conv(rec, raw, IrType::I64, IrType::INT).map(Some)
}

fn load(rec: &mut Recorder, data: IrRef, point: IrRef, scale: IrRef, ty: IrType, mode: u16) -> RecResult<IrRef> {
    let offset = rec.emit(IrOp::BSHL, IrType::I64, point.0, scale.0)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    let raw = rec.emit(IrOp::XLOAD, ty, at.0, mode | XLOAD_READONLY)?;
    conv(rec, raw, ty, IrType::I64)
}
