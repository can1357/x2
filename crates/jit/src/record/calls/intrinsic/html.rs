//! `Bun.escapeHTML` on a primitive string; object coercions stay with the native.

use core::ops::Range;

use objects::Intrinsic;

use super::{Input, RecResult, Recorder};
use crate::helpers::{self, members};
use crate::ir::{IrRef, IrType};

/// Call the coercion-free HTML kernel on a trace-guarded primitive string.
pub(super) fn lower(
    rec: &mut Recorder,
    _: Intrinsic,
    first: Input,
    _: Range<usize>,
) -> RecResult<Option<IrRef>> {
    if !first.value(rec).is_str() {
        return Ok(None);
    }
    let source = first.get(rec)?;
    if rec.ty(source) != IrType::STR {
        return Ok(None);
    }
    helpers::call(rec, members::JS_ESCAPE_HTML, &[source]).map(Some)
}
