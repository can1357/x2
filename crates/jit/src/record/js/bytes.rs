//! Guarded byte intervals for Node Buffer and WHATWG text codecs.

use abi::Value;
use objects::string::{self, Str};
use objects::Gc;
use vm::js_runtime::buffers::{self, BackingCell, ByteDecode, VIEW_READONLY};

use super::{typed, typed_receiver};
use crate::helpers::{self, ir_ok, natives};
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType};
use crate::record::{RecResult, Recorder, access};

/// A recorded fixed-length byte view with VM-owned storage, before emitting any guards.
#[derive(Clone, Copy)]
pub(in crate::record) struct ByteSpan(usize);

impl ByteSpan {
    /// Rejects views with shared or exported storage, dynamic lengths or write protection.
    pub(in crate::record) fn of(rec: &Recorder, slot: usize, write: bool) -> Option<Self> {
        let object = rec.value(slot);
        let array = buffers::typed_array(&object)?;
        if !typed::fixed_length(array.flags()) || (write && array.flags() & VIEW_READONLY != 0) {
            return None;
        }
        array.private_comparison_span()?;
        Some(Self(slot))
    }

    fn resolve(self, rec: &mut Recorder) -> RecResult<Span> {
        let object = rec.value(self.0);
        let array = buffers::typed_array(&object).expect("planned byte view");
        let owner = typed_receiver(rec, self.0, object)?;
        let (data, count) = typed::view(rec, array, owner)?;
        let cell = rec.emit(IrOp::FLOAD, IrType::PTR, owner.0, Field::JsTaCell as u16)?;
        let state_at = rec.ki64(BackingCell::STATE_OFFSET as i64)?;
        let state_at = rec.emit(IrOp::ADD, IrType::PTR, cell.0, state_at.0)?;
        let state = rec.emit(IrOp::XLOAD, IrType::U8, state_at.0, 0)?;
        let private = ir_ok(rec.ir().k32(IrType::U8, u32::from(BackingCell::PRIVATE_STATE)))?;
        rec.guard(IrOp::EQ, state, private)?;
        let exports_at = rec.ki64(BackingCell::EXPORT_COUNT_OFFSET as i64)?;
        let exports_at = rec.emit(IrOp::ADD, IrType::PTR, cell.0, exports_at.0)?;
        let exports = rec.emit(IrOp::XLOAD, IrType::I64, exports_at.0, 3)?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::EQ, exports, zero)?;
        let length = match array.kind().shift() {
            0 => count,
            shift => {
                let shift = rec.ki64(i64::from(shift))?;
                rec.emit(IrOp::BSHL, IrType::I64, count.0, shift.0)?
            }
        };
        Ok(Span { data, length, owner })
    }
}

struct Span {
    data: IrRef,
    length: IrRef,
    owner: IrRef,
}

impl Span {
    fn keep(&self, rec: &mut Recorder) -> RecResult<()> {
        rec.emit(IrOp::USE, IrType::NIL, self.owner.0, 0)?;
        Ok(())
    }
}

/// Proves `ArrayBuffer.isView` on an observed view by guarding its class, not its storage.
pub(in crate::record) fn byte_is_view(rec: &mut Recorder, slot: usize) -> RecResult<Option<IrRef>> {
    let value = rec.value(slot);
    if buffers::typed_array(&value).is_none() && buffers::data_view(&value).is_none() {
        return Ok(None);
    }
    typed_receiver(rec, slot, value)?;
    Ok(Some(IrBuf::kbool(true)))
}

/// Lexicographic order of two live, guarded byte intervals.
pub(in crate::record) fn byte_compare(rec: &mut Recorder, left: ByteSpan, right: ByteSpan) -> RecResult<IrRef> {
    let (a, b) = (left.resolve(rec)?, right.resolve(rec)?);
    let result = helpers::call(rec, natives::JS_BYTE_COMPARE, &[a.data, a.length, b.data, b.length])?;
    a.keep(rec)?;
    b.keep(rec)?;
    rec.emit(IrOp::CONV, IrType::INT, result.0, conv_mode(IrType::I64, IrType::INT))
}

/// Copies possibly overlapping intervals; the checked destination offset folds into its address.
pub(in crate::record) fn byte_copy(
    rec: &mut Recorder, dest: ByteSpan, at: IrRef, source: ByteSpan, start: IrRef, end: IrRef,
) -> RecResult<IrRef> {
    let (dest, source) = (dest.resolve(rec)?, source.resolve(rec)?);
    let zero = rec.ki64(0)?;
    let at = rec.emit(IrOp::MAX, IrType::I64, at.0, zero.0)?;
    let at = rec.emit(IrOp::MIN, IrType::I64, at.0, dest.length.0)?;
    let out = rec.emit(IrOp::ADD, IrType::PTR, dest.data.0, at.0)?;
    let room = rec.emit(IrOp::SUB, IrType::I64, dest.length.0, at.0)?;
    // Prove the result immediate before the store: replaying an overlapping copy is not safe.
    let max = rec.ki64(Value::INT_MAX)?;
    rec.guard(IrOp::ULE, room, max)?;
    let result = helpers::call(rec, natives::JS_BYTE_COPY, &[out, room, source.data, source.length, start, end])?;
    dest.keep(rec)?;
    source.keep(rec)?;
    rec.emit(IrOp::CONV, IrType::INT, result.0, conv_mode(IrType::I64, IrType::INT))
}

/// Repeats a potentially aliased pattern across a checked writable interval.
pub(in crate::record) fn byte_fill(
    rec: &mut Recorder, dest: ByteSpan, pattern: ByteSpan, start: IrRef, end: IrRef,
) -> RecResult<IrRef> {
    let (dest, pattern) = (dest.resolve(rec)?, pattern.resolve(rec)?);
    helpers::call(rec, natives::JS_BYTE_FILL, &[dest.data, dest.length, pattern.data, pattern.length, start, end])?;
    dest.keep(rec)?;
    pattern.keep(rec)?;
    Ok(dest.owner)
}

/// Searches a guarded byte interval for another live view.
pub(in crate::record) fn byte_search(
    rec: &mut Recorder, hay: ByteSpan, needle: ByteSpan, from: IrRef, reverse: bool,
) -> RecResult<IrRef> {
    let (hay, needle) = (hay.resolve(rec)?, needle.resolve(rec)?);
    let reverse = rec.ki64(i64::from(reverse))?;
    let result = helpers::call(rec, natives::JS_BYTE_SEARCH, &[hay.data, hay.length, needle.data, needle.length, from, reverse])?;
    hay.keep(rec)?;
    needle.keep(rec)?;
    access::narrow(rec, result)
}

/// Searches a byte interval for UTF-8 text, borrowing ASCII directly when the flag is guarded.
pub(in crate::record) fn byte_search_text(
    rec: &mut Recorder, hay: ByteSpan, slot: usize, text: IrRef, from: IrRef, reverse: bool,
) -> RecResult<IrRef> {
    let hay = hay.resolve(rec)?;
    let reverse = rec.ki64(i64::from(reverse))?;
    let ascii = string::is_ascii(Gc::<Str>::exact(rec.value(slot)).expect("planned string needle"));
    let helper = if ascii {
        let state = rec.emit(IrOp::FLOAD, IrType::U32, text.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let mask = rec.ki64(i64::from(Str::ASCII_FLAG))?;
        let bit = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
        rec.guard(IrOp::EQ, bit, mask)?;
        natives::JS_BYTE_SEARCH_ASCII
    } else {
        natives::JS_BYTE_SEARCH_TEXT
    };
    let result = helpers::call(rec, helper, &[hay.data, hay.length, text, from, reverse])?;
    hay.keep(rec)?;
    if ascii { access::narrow(rec, result) } else { Ok(result) }
}

/// Decodes the guarded byte interval using the format's already evaluated flags.
pub(in crate::record) fn byte_decode(
    rec: &mut Recorder, source: ByteSpan, start: IrRef, end: IrRef, format: ByteDecode, flags: IrRef,
) -> RecResult<IrRef> {
    let source = source.resolve(rec)?;
    // The format occupies the low byte, separate from the independent boolean flags.
    let shift = rec.ki64(8)?;
    let flags = rec.emit(IrOp::BSHL, IrType::I64, flags.0, shift.0)?;
    let format = rec.ki64(format as i64)?;
    let options = rec.emit(IrOp::BOR, IrType::I64, flags.0, format.0)?;
    let result = helpers::call(rec, natives::JS_BYTE_DECODE, &[source.data, source.length, start, end, options])?;
    source.keep(rec)?;
    Ok(result)
}

/// Computes the UTF-8-complete prefix length of a checked byte interval.
pub(in crate::record) fn byte_complete(rec: &mut Recorder, source: ByteSpan, start: IrRef, end: IrRef) -> RecResult<IrRef> {
    let source = source.resolve(rec)?;
    let result = helpers::call(rec, natives::JS_BYTE_COMPLETE, &[source.data, source.length, start, end])?;
    source.keep(rec)?;
    access::narrow(rec, result)
}

/// Encodes complete UTF-8 scalars into a checked writable view after a valid index conversion.
pub(in crate::record) fn byte_encode_into(rec: &mut Recorder, text: IrRef, dest: ByteSpan, offset: IrRef) -> RecResult<IrRef> {
    let dest = dest.resolve(rec)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::GE, offset, zero)?;
    let result = helpers::call(rec, natives::JS_BYTE_ENCODE_INTO, &[text, dest.data, dest.length, offset])?;
    dest.keep(rec)?;
    Ok(result)
}
