//! Codec calls with integral offsets and primitive flags, after proving their operands.

use core::ops::Range;

use abi::Value;
use objects::string::Str;
use objects::{Gc, Intrinsic};
use vm::js_runtime::buffers::{ByteDecode, ByteEncode};

use super::{Input, RecResult, Recorder, access};
use crate::helpers::{self, natives};
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::arith;
use crate::record::js::{
    ByteSpan, byte_compare, byte_complete, byte_copy, byte_decode, byte_encode_into, byte_fill,
    byte_is_view, byte_search, byte_search_text,
};

/// The argument kinds for which coercion is either the identity or a constant.
#[derive(Clone, Copy)]
enum Scalar {
    Omitted(i64),
    Undefined(usize, i64),
    Number(usize),
    Bool(usize),
}

impl Scalar {
    fn offset(rec: &Recorder, slot: Option<usize>, default: i64) -> Option<Self> {
        let Some(slot) = slot else { return Some(Self::Omitted(default)) };
        let value = rec.value(slot);
        if value.is_undefined() {
            Some(Self::Undefined(slot, default))
        } else if value.is_int() {
            Some(Self::Number(slot))
        } else if value.is_float() {
            let number = value.as_f64();
            (number == number.trunc() && Value::int(number as i64).is_some()).then_some(Self::Number(slot))
        } else {
            None
        }
    }

    fn flag(rec: &Recorder, slot: Option<usize>) -> Option<Self> {
        let Some(slot) = slot else { return Some(Self::Omitted(0)) };
        let value = rec.value(slot);
        if value.is_undefined() {
            Some(Self::Undefined(slot, 0))
        } else {
            value.is_bool().then_some(Self::Bool(slot))
        }
    }

    fn ir(self, rec: &mut Recorder) -> RecResult<Option<IrRef>> {
        let raw = match self {
            Self::Omitted(default) => return rec.ki64(default).map(Some),
            Self::Undefined(slot, default) => {
                let value = rec.get_val(slot)?;
                let undefined = rec.kval(Value::UNDEFINED)?;
                rec.guard(IrOp::EQ, value, undefined)?;
                return rec.ki64(default).map(Some);
            }
            Self::Number(slot) => {
                let value = rec.get(slot)?;
                match rec.ty(value) {
                    IrType::INT => value,
                    IrType::I64 => access::narrow(rec, value)?,
                    IrType::FLT => rec.emit(IrOp::CONV, IrType::INT.guarded(), value.0, conv_mode(IrType::FLT, IrType::INT))?,
                    _ => return Ok(None),
                }
            }
            Self::Bool(slot) => {
                let value = rec.get(slot)?;
                if !matches!(rec.ty(value), IrType::BOOL | IrType::TRUE | IrType::FALSE) { return Ok(None) }
                arith::to_int(rec, value)?
            }
        };
        access::widen(rec, raw).map(Some)
    }
}

fn text(rec: &mut Recorder, slot: usize) -> RecResult<Option<IrRef>> {
    let source = rec.get(slot)?;
    Ok((rec.ty(source) == IrType::STR).then_some(source))
}

pub(super) fn lower(rec: &mut Recorder, kind: Intrinsic, first: Input, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use Intrinsic::*;
    let Input::Slot(first) = first else { return Ok(None) };
    let arg = |i| args.clone().nth(i);
    macro_rules! plan {
        ($p:expr) => { match $p { Some(value) => value, None => return Ok(None) } };
    }
    let result = match kind {
        ByteIsView => return byte_is_view(rec, first),
        ByteCompare => {
            let a = plan!(ByteSpan::of(rec, first, false));
            let b = plan!(ByteSpan::of(rec, plan!(arg(0)), false));
            byte_compare(rec, a, b)?
        }
        ByteCopy => {
            let dest = plan!(ByteSpan::of(rec, first, true));
            let source = plan!(ByteSpan::of(rec, plan!(arg(1)), false));
            let at = plan!(Scalar::offset(rec, arg(0), 0));
            let start = plan!(Scalar::offset(rec, arg(2), 0));
            let end = plan!(Scalar::offset(rec, arg(3), i64::MAX));
            let (at, start, end) = (plan!(at.ir(rec)?), plan!(start.ir(rec)?), plan!(end.ir(rec)?));
            byte_copy(rec, dest, at, source, start, end)?
        }
        ByteFillPattern => {
            let dest = plan!(ByteSpan::of(rec, first, true));
            let pattern = plan!(ByteSpan::of(rec, plan!(arg(0)), false));
            let start = plan!(Scalar::offset(rec, arg(1), 0));
            let end = plan!(Scalar::offset(rec, arg(2), i64::MAX));
            let (start, end) = (plan!(start.ir(rec)?), plan!(end.ir(rec)?));
            byte_fill(rec, dest, pattern, start, end)?
        }
        ByteIndexOf | ByteLastIndexOf => {
            let hay = plan!(ByteSpan::of(rec, first, false));
            let needle = plan!(arg(0));
            let reverse = kind == ByteLastIndexOf;
            let from = plan!(Scalar::offset(rec, arg(1), if reverse { i64::MAX } else { 0 }));
            if Gc::<Str>::exact(rec.value(needle)).is_some() {
                let text = plan!(text(rec, needle)?);
                let from = plan!(from.ir(rec)?);
                byte_search_text(rec, hay, needle, text, from, reverse)?
            } else {
                let needle = plan!(ByteSpan::of(rec, needle, false));
                let from = plan!(from.ir(rec)?);
                byte_search(rec, hay, needle, from, reverse)?
            }
        }
        ByteUtf8Length | ByteEncodeInto | ByteEncodeUtf8Buffer | ByteEncodeUtf8 | ByteEncodeLatin1
        | ByteEncodeUtf16 | ByteDecodeBase64 | ByteDecodeHex => {
            plan!(Gc::<Str>::exact(rec.value(first)));
            match kind {
                ByteUtf8Length => {
                    let text = plan!(text(rec, first)?);
                    let length = helpers::call(rec, natives::JS_BYTE_UTF8_LEN, &[text])?;
                    access::narrow(rec, length)?
                }
                ByteEncodeInto => {
                    let dest = plan!(ByteSpan::of(rec, plan!(arg(0)), true));
                    let offset = plan!(Scalar::offset(rec, arg(1), 0));
                    if let Some(slot) = arg(1) {
                        let v = rec.value(slot);
                        if (v.is_int() && v.as_int() < 0) || (v.is_float() && v.as_f64() < 0.0) {
                            return Ok(None);
                        }
                    }
                    let (text, offset) = (plan!(text(rec, first)?), plan!(offset.ir(rec)?));
                    byte_encode_into(rec, text, dest, offset)?
                }
                ByteEncodeUtf8Buffer => {
                    let ctor = plan!(arg(0));
                    let class = rec.value(ctor);
                    if !vm::js_runtime::buffers::is_buffer_encoder_class(super::runtime(rec), class) {
                        return Ok(None);
                    }
                    let text = plan!(text(rec, first)?);
                    let ctor = access::value_ref(rec, ctor)?;
                    let result = helpers::call(rec, natives::JS_BYTE_ENCODE_BUFFER, &[text, ctor])?;
                    rec.guard_accepted(result)?;
                    result
                }
                _ => {
                    let format = match kind {
                        ByteEncodeUtf8 => ByteEncode::Utf8,
                        ByteEncodeLatin1 => ByteEncode::Latin1,
                        ByteEncodeUtf16 => ByteEncode::Utf16,
                        ByteDecodeBase64 => ByteEncode::Base64,
                        ByteDecodeHex => ByteEncode::Hex,
                        _ => unreachable!(),
                    };
                    let text = plan!(text(rec, first)?);
                    let format = rec.ki64(format as i64)?;
                    helpers::call(rec, natives::JS_BYTE_ENCODE, &[text, format])?
                }
            }
        }
        _ => {
            let source = plan!(ByteSpan::of(rec, first, false));
            let start = plan!(Scalar::offset(rec, arg(0), 0));
            let end = plan!(Scalar::offset(rec, arg(1), i64::MAX));
            if kind == ByteUtf8CompleteLength {
                let (start, end) = (plan!(start.ir(rec)?), plan!(end.ir(rec)?));
                return byte_complete(rec, source, start, end).map(Some);
            }
            let format = match kind {
                ByteDecodeUtf8 => ByteDecode::Utf8,
                ByteDecodeLatin1 => ByteDecode::Latin1,
                ByteDecodeAscii => ByteDecode::Ascii,
                ByteDecodeWindows1252 => ByteDecode::Windows1252,
                ByteDecodeUtf16Le => ByteDecode::Utf16Le,
                ByteDecodeUtf16Be => ByteDecode::Utf16Be,
                ByteEncodeBase64 => ByteDecode::Base64,
                ByteEncodeHex => ByteDecode::Hex,
                _ => unreachable!(),
            };
            let flag = match format {
                ByteDecode::Utf8 | ByteDecode::Utf16Le | ByteDecode::Utf16Be | ByteDecode::Base64 => {
                    plan!(Scalar::flag(rec, arg(2)))
                }
                _ => Scalar::Omitted(0),
            };
            let bom = match format {
                ByteDecode::Utf8 => plan!(Scalar::flag(rec, arg(3))),
                _ => Scalar::Omitted(0),
            };
            let (start, end) = (plan!(start.ir(rec)?), plan!(end.ir(rec)?));
            let (flag, bom) = (plan!(flag.ir(rec)?), plan!(bom.ir(rec)?));
            let one = rec.ki64(1)?;
            let bom = rec.emit(IrOp::BSHL, IrType::I64, bom.0, one.0)?;
            let flags = rec.emit(IrOp::BOR, IrType::I64, flag.0, bom.0)?;
            byte_decode(rec, source, start, end, format, flags)?
        }
    };
    Ok(Some(result))
}
