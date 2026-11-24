//! `<`, `<=`, `>`, `>=` of two exact strs without an interpreter step, for `CMP_*`,
//! `CMP_K`, `BR_CMP_VV`/`BR_CMP_VK` and the `JavaScript` relational operators.
//!
//! A one-character Latin-1 operand against a constant one-character Latin-1 str (or a str
//! loaded from the Latin-1 char table) compares the two units as integers, after guarding the
//! observed operand's shape (SpiderMonkey's `visitCompareSSingle`, PyPy's `STR_CMP` of two
//! length-1 strs). Otherwise one pure helper: Python's code-point order (`string::compare`,
//! what `str` rich comparison uses), or `JavaScript`'s `IsLessThan` on UTF-16 code units
//! (`js_compare_lt`). The two orders differ for astral code points against U+E000..U+FFFF,
//! so neither language uses the other's.

use abi::Value;
use objects::Gc;
use objects::string::{self, Str};

use super::{Mode, RecResult, Recorder, Scratch, access};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};

/// How an operand of a one-character comparison yields its unit.
enum Unit {
    /// The unit is this `i64` ref: a constant's code point or a char-table index.
    Known(IrRef),
    /// A one-character inline Latin-1 str at recording, whose shape must be guarded.
    Observed,
}

/// The unit source of `r` (value `value`) when it is a one-character Latin-1 str.
fn unit_of(rec: &mut Recorder, r: IrRef, value: Value) -> RecResult<Option<Unit>> {
    let Some(text) = Gc::<Str>::exact(value) else {
        return Ok(None);
    };
    if r.is_const() && rec.ir().op(r) == IrOp::KOBJ {
        return match string::single_code_point(text).filter(|&point| point < 256) {
            Some(point) => Ok(Some(Unit::Known(rec.ki64(i64::from(point))?))),
            None => Ok(None),
        };
    }
    if let Some(unit) = access::cached_latin1_unit(rec, r) {
        return Ok(Some(Unit::Known(unit)));
    }
    let inline_latin1 = string::len(text) == 1
        && text.has_inline_units()
        && string::unit_width(text) == 1
        && rec.ty(r).base() == IrType::STR;
    Ok(inline_latin1.then_some(Unit::Observed))
}

/// The unit of `text` as an `i64`; an observed operand is guarded to be one inline Latin-1
/// unit long first.
fn unit_ref(rec: &mut Recorder, text: IrRef, unit: Unit) -> RecResult<IrRef> {
    if let Unit::Known(r) = unit {
        return Ok(r);
    }
    let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
    let one = rec.ki64(1)?;
    rec.guard(IrOp::EQ, len, one)?;
    let state = rec.emit(IrOp::FLOAD, IrType::U32, text.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    let mask = rec.ki64(i64::from(6 | Str::PREFIX_FLAG))?;
    let wide_or_indirect = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, wide_or_indirect, zero)?;
    let unit = rec.emit(IrOp::FLOAD, IrType::U8, text.0, Field::StrData as u16)?;
    rec.emit(IrOp::CONV, IrType::I64, unit.0, conv_mode(IrType::U8, IrType::I64))
}

/// The comparison of the exact strs `x` and `y` (typed `str` refs or constants, in source
/// order, with their values at recording) for an ordering operator: `Numeric` operands (the
/// two units, or the Python order against 0) or, for `JavaScript` (`js_op`, the `JS_OP_*`
/// selector), the helper's bool against `True` as `Identity`.
pub(super) fn compare(
    rec: &mut Recorder,
    (x, vx): (IrRef, Value),
    (y, vy): (IrRef, Value),
    js_op: Option<u32>,
) -> RecResult<Scratch> {
    let ux = unit_of(rec, x, vx)?;
    let uy = unit_of(rec, y, vy)?;
    let known = |unit: &Option<Unit>| matches!(unit, Some(Unit::Known(_)));
    if (known(&ux) || known(&uy))
        && let (Some(ux), Some(uy)) = (ux, uy)
    {
        return Ok(Scratch {
            x: unit_ref(rec, x, ux)?,
            y: unit_ref(rec, y, uy)?,
            mode: Mode::Numeric { flt: false },
        });
    }
    Ok(match js_op {
        None => Scratch {
            x: helpers::call(rec, helpers::STR_COMPARE, &[x, y])?,
            y: rec.ki64(0)?,
            mode: Mode::Numeric { flt: false },
        },
        Some(op) => {
            let op = rec.ki64(i64::from(op))?;
            Scratch {
                x: helpers::call(rec, helpers::JS_STR_COMPARE, &[x, y, op])?,
                y: rec.kval(Value::TRUE)?,
                mode: Mode::Identity,
            }
        }
    })
}
