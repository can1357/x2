//! Unaligned `DataView` access to a guarded fixed-length view.

use core::ops::Range;

use abi::Value;
use objects::Intrinsic;
use vm::js_runtime::buffers::{self, ElemKind};

use super::{bigint, conv, typed};
use crate::helpers::{self, ir_ok, members};
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType};
use crate::record::{Insn, RecResult, Recorder, access};

/// The element kind and whether the intrinsic stores rather than loads.
pub(in crate::record) const fn data_view_kind(intrinsic: Intrinsic) -> Option<(ElemKind, bool)> {
    use Intrinsic::*;
    Some(match intrinsic {
        DataViewGetInt8 => (ElemKind::I8, false),
        DataViewSetInt8 => (ElemKind::I8, true),
        DataViewGetUint8 => (ElemKind::U8, false),
        DataViewSetUint8 => (ElemKind::U8, true),
        DataViewGetInt16 => (ElemKind::I16, false),
        DataViewSetInt16 => (ElemKind::I16, true),
        DataViewGetUint16 => (ElemKind::U16, false),
        DataViewSetUint16 => (ElemKind::U16, true),
        DataViewGetInt32 => (ElemKind::I32, false),
        DataViewSetInt32 => (ElemKind::I32, true),
        DataViewGetUint32 => (ElemKind::U32, false),
        DataViewSetUint32 => (ElemKind::U32, true),
        DataViewGetFloat16 => (ElemKind::F16, false),
        DataViewSetFloat16 => (ElemKind::F16, true),
        DataViewGetFloat32 => (ElemKind::F32, false),
        DataViewSetFloat32 => (ElemKind::F32, true),
        DataViewGetFloat64 => (ElemKind::F64, false),
        DataViewSetFloat64 => (ElemKind::F64, true),
        DataViewGetBigInt64 => (ElemKind::BigI64, false),
        DataViewSetBigInt64 => (ElemKind::BigI64, true),
        DataViewGetBigUint64 => (ElemKind::BigU64, false),
        DataViewSetBigUint64 => (ElemKind::BigU64, true),
        _ => return None,
    })
}

/// Stages the visible `DataView` descriptor without binding or running a property lookup.
pub(super) fn load_method(rec: &mut Recorder, insn: &Insn, object: Value, key: Value) -> RecResult<bool> {
    let Some((version, function)) = buffers::data_view_method(access::runtime_mut(rec), object, key)
    else { return Ok(false) };
    if objects::descr::native_def(function).and_then(|def| def.intrinsic).and_then(data_view_kind).is_none() {
        return Ok(false);
    }
    let receiver = rec.get(insn.b)?;
    access::guard_shape(rec, receiver, object, version)?;
    let own = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::JsDvExpandos as u16)?;
    let undefined = rec.kval(Value::UNDEFINED)?;
    rec.guard(IrOp::EQ, own, undefined)?;
    let callee = rec.constant(function)?;
    rec.set(insn.a, callee);
    rec.set(insn.a + 2, receiver);
    Ok(true)
}

/// Lowers a `DataView` accessor with primitive arguments; coercive calls keep the native.
pub(in crate::record) fn data_view_access(
    rec: &mut Recorder, object: Value, receiver: IrRef, intrinsic: Intrinsic, mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let (kind, set) = data_view_kind(intrinsic).expect("DataView access intrinsic");
    let Some(view) = buffers::builtin_data_view(access::runtime(rec), &object) else { return Ok(None) };
    let flags = view.flags();
    if !typed::fixed_length(flags) || (set && flags & buffers::VIEW_READONLY != 0) {
        return Ok(None);
    }
    let Some(offset_slot) = args.next() else { return Ok(None) };
    let offset = rec.value(offset_slot);
    if !offset.is_int() || offset.as_int() < 0
        || view.byte_length().is_none_or(|len| offset.as_int() as usize + kind.width() > len)
    {
        return Ok(None);
    }
    let value_slot = if set {
        let Some(slot) = args.next() else { return Ok(None) };
        let value = rec.value(slot);
        let supported = if kind.is_bigint() { bigint::classify(rec, value).is_some() } else { value.is_int() || value.is_float() };
        if !supported { return Ok(None) }
        Some(slot)
    } else {
        None
    };
    let endian_slot = args.next();
    if endian_slot.is_some_and(|slot| !rec.value(slot).is_bool()) { return Ok(None) }

    access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
    let index = rec.get(offset_slot)?;
    let index = conv(rec, index, IrType::INT, IrType::I64)?;
    let endian = if kind.width() == 1 { IrBuf::kbool(false) } else { endian_flag(rec, endian_slot)? };
    let value = value_slot.map(|slot| rec.get(slot)).transpose()?;
    if kind.is_bigint() && let Some(value) = value && !value.is_const() {
        bigint::guard_class(rec, value)?;
    }
    let at = address(rec, receiver, flags, kind, index)?;
    let ty = typed::element_type(kind).unwrap_or(if kind == ElemKind::F16 { IrType::U16 } else { IrType::I64 });
    if let Some(value) = value {
        let raw = match kind {
            ElemKind::F16 => {
                let number = if rec.ty(value) == IrType::INT {
                    conv(rec, value, IrType::INT, IrType::FLT)?
                } else {
                    value
                };
                let bits = helpers::call(rec, members::JS_DATAVIEW_F16_SET, &[number])?;
                conv(rec, bits, IrType::I64, IrType::U16)?
            }
            ElemKind::BigI64 | ElemKind::BigU64 => helpers::call(rec, members::JS_DATAVIEW_BIGINT_SET, &[value])?,
            _ => typed::bits(rec, kind, ty, value)?,
        };
        let (raw, ty) = if kind == ElemKind::F64 {
            // The native setter receives a boxed Number, so a float loaded from raw
            // memory must canonicalize a payload NaN before exposing its bytes again.
            let boxed = rec.emit(IrOp::BOX, IrType::VAL, raw.0, 0)?;
            (conv(rec, boxed, IrType::VAL, IrType::I64)?, IrType::I64)
        } else {
            (raw, ty)
        };
        let raw = endian_word(rec, raw, ty, endian)?;
        rec.emit(IrOp::XSTORE, IrType::NIL, at.0, raw.0)?;
        return rec.kval(Value::UNDEFINED).map(Some);
    }
    let raw = rec.emit(IrOp::XLOAD, ty, at.0, kind.shift() as u16)?;
    let raw = endian_word(rec, raw, ty, endian)?;
    match kind {
        ElemKind::F16 => {
            let bits = conv(rec, raw, ty, IrType::I64)?;
            helpers::call(rec, members::JS_DATAVIEW_F16_GET, &[bits])
        }
        ElemKind::BigI64 | ElemKind::BigU64 => {
            let signed = rec.ki64(i64::from(kind == ElemKind::BigI64))?;
            helpers::call(rec, members::JS_DATAVIEW_BIGINT_GET, &[raw, signed])
        }
        _ => typed::decode_number(rec, kind, ty, raw),
    }.map(Some)
}

/// Read the optional endianness without specializing to a slot's observed boolean value.
fn endian_flag(rec: &mut Recorder, slot: Option<usize>) -> RecResult<IrRef> {
    let Some(slot) = slot else { return Ok(IrBuf::kbool(false)) };
    let value = rec.get_val(slot)?;
    if rec.ty(value) == IrType::VAL {
        return rec.emit(IrOp::UNBOX, IrType::BOOL.guarded(), value.0, 0);
    }
    Ok(value)
}

/// Guard both the view's placement in live storage and the byte window inside the view.
fn address(rec: &mut Recorder, view: IrRef, flags: u8, kind: ElemKind, index: IrRef) -> RecResult<IrRef> {
    let actual = rec.emit(IrOp::FLOAD, IrType::U8, view.0, Field::JsDvFlags as u16)?;
    let flags = ir_ok(rec.ir().k32(IrType::U8, u32::from(flags)))?;
    rec.guard(IrOp::EQ, actual, flags)?;
    let cell = rec.emit(IrOp::FLOAD, IrType::PTR, view.0, Field::JsDvCell as u16)?;
    if !typed::no_shrink(rec)? {
        let end = rec.emit(IrOp::FLOAD, IrType::I64, view.0, Field::JsDvByteEnd as u16)?;
        let available = rec.emit(IrOp::FLOAD, IrType::I64, cell.0, Field::BackingByteLen as u16)?;
        // Detach sets the available length to zero. A zero-length view cannot pass the next guard.
        rec.guard(IrOp::ULE, end, available)?;
    }
    let length = rec.emit(IrOp::FLOAD, IrType::I64, view.0, Field::JsDvByteLength as u16)?;
    let limit = if kind.width() == 1 {
        length
    } else {
        // The number of valid start positions. An unsigned index guard then rejects
        // negative offsets without checking their sign on every iteration.
        let tail = rec.ki64(kind.width() as i64 - 1)?;
        rec.guard(IrOp::ULT, tail, length)?;
        rec.emit(IrOp::SUB, IrType::I64, length.0, tail.0)?
    };
    rec.guard(IrOp::ABC, limit, index)?;
    let data = rec.emit(IrOp::FLOAD, IrType::PTR, cell.0, Field::BackingData as u16)?;
    let offset = rec.emit(IrOp::FLOAD, IrType::I64, view.0, Field::JsDvByteOffset as u16)?;
    let first = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    rec.emit(IrOp::ADD, IrType::PTR, first.0, index.0)
}

/// Map between a native-endian word and the supplied byte order, without changing its type.
fn endian_word(rec: &mut Recorder, raw: IrRef, ty: IrType, endian: IrRef) -> RecResult<IrRef> {
    if ty == IrType::U8 { return Ok(raw) }
    let (native, reversed) = if cfg!(target_endian = "little") { (IrType::TRUE, IrType::FALSE) } else { (IrType::FALSE, IrType::TRUE) };
    if rec.ty(endian) == native { return Ok(raw) }
    let swapped = rec.emit(IrOp::BSWAP, ty, raw.0, 0)?;
    if rec.ty(endian) == reversed { return Ok(swapped) }
    let (little, big) = if cfg!(target_endian = "little") { (raw, swapped) } else { (swapped, raw) };
    let pair = rec.emit(IrOp::CARG, IrType::NIL, little.0, big.0)?;
    rec.emit(IrOp::SELECT, ty, endian.0, pair.0)
}
