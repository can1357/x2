//! Web base64 on a primitive Latin-1 string. The native call ignores extra arguments
//! after evaluating them; neither operation coerces those arguments.

use core::ops::Range;

use objects::string::{self, Str};
use objects::{Gc, Intrinsic};

use super::{Input, RecResult, Recorder};
use crate::helpers::{self, natives};
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};

pub(super) fn lower(
    rec: &mut Recorder,
    kind: Intrinsic,
    first: Input,
    _args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let helper = match kind {
        Intrinsic::Atob => natives::JS_ATOB,
        Intrinsic::Btoa => natives::JS_BTOA,
        _ => return Ok(None),
    };
    let Some(text) = Gc::<Str>::exact(first.value(rec)) else { return Ok(None) };
    if string::unit_width(text) != 1 {
        return Ok(None);
    }
    let source = first.get(rec)?;
    if rec.ty(source) != IrType::STR {
        return Ok(None);
    }
    // Width 0/1 means Latin-1; prefix storage is fine because the helper borrows the
    // payload through its rooted owner rather than assuming inline storage.
    let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    let mask = rec.ki64(6)?;
    let wide = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, wide, zero)?;
    let result = helpers::call(rec, helper, &[source])?;
    if kind == Intrinsic::Atob {
        // Malformed digits or padding: replay the native to construct its DOMException.
        let invalid = rec.kval(abi::Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, invalid)?;
    }
    Ok(Some(result))
}
