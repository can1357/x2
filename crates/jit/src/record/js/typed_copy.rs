//! Copying typed-array builtins. The trace owns layout and bounds guards; only the
//! builtin species may allocate without observable constructor lookup.

use core::ops::Range;

use abi::Value;
use objects::dict;
use objects::list::{self, List};
use objects::{Gc, Intrinsic};
use vm::js_runtime::buffers::{self, ElemKind, JsTypedArray, VIEW_LENGTH_TRACKING, VIEW_PENDING};

use super::typed;
use crate::helpers::{self, members};
use crate::ir::{IrOp, IrRef, IrType, field::Field, ops::{XLOAD_VALUE, XLOAD_WIDTH}};
use crate::record::{RecResult, Recorder, access};

#[derive(Clone, Copy)]
enum Bound {
    Int(usize, i64),
    Default(Option<usize>),
}

impl Bound {
    fn of(rec: &Recorder, slot: Option<usize>) -> Option<Self> {
        let Some(slot) = slot else { return Some(Self::Default(None)) };
        let seen = rec.value(slot);
        if seen.is_int() {
            Some(Self::Int(slot, seen.as_int()))
        } else {
            seen.is_undefined().then_some(Self::Default(Some(slot)))
        }
    }

    const fn seen(self, default: i64) -> i64 {
        match self { Self::Int(_, value) => value, Self::Default(_) => default }
    }

    fn emit(self, rec: &mut Recorder, default: i64) -> RecResult<IrRef> {
        match self {
            Self::Int(slot, _) => {
                let int = rec.get(slot)?;
                access::widen(rec, int)
            }
            Self::Default(slot) => {
                if let Some(slot) = slot {
                    let value = rec.get_val(slot)?;
                    let undefined = rec.kval(Value::UNDEFINED)?;
                    super::guard_identity(rec, value, undefined)?;
                }
                rec.ki64(default)
            }
        }
    }
}

fn live_array(value: &Value) -> Option<&JsTypedArray> {
    let array = buffers::typed_array(value)?;
    if array.flags() & VIEW_PENDING != 0 || array.byte_span().is_none()
        || (array.flags() & VIEW_LENGTH_TRACKING != 0
            && buffers::array_buffer(&array.published_buffer()).is_some_and(|buffer| buffer.is_shared()))
    {
        return None;
    }
    Some(array)
}

/// Lowers copying methods of live typed arrays on their non-coercive paths.
pub(in crate::record) fn lower(
    rec: &mut Recorder, mode: Intrinsic, this: Value, receiver: IrRef, mut args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(array) = live_array(&this) else { return Ok(None) };
    let kind = array.kind();
    if mode == Intrinsic::TypedArraySet {
        if array.is_readonly() { return Ok(None) }
        return set(rec, this, receiver, array, args);
    }
    let moving = mode == Intrinsic::TypedArrayCopyWithin;
    let target = if moving {
        if array.is_readonly() { return Ok(None) }
        let Some(target) = Bound::of(rec, args.next()) else { return Ok(None) };
        Some(target)
    } else {
        None
    };
    let (Some(start), Some(end)) = (Bound::of(rec, args.next()), Bound::of(rec, args.next())) else { return Ok(None) };
    let species = if moving {
        None
    } else {
        let Some(plan) = buffers::default_copy_species(access::runtime_mut(rec), this) else { return Ok(None) };
        Some(plan)
    };
    if let Some((prototype, parent, key)) = species {
        let version = access::runtime(rec).type_of(this).version.get();
        access::guard_shape(rec, receiver, this, version)?;
        if !typed::guard_own_absent(rec, receiver, this, key)? { return Ok(None) }
        let proto = rec.kobj(prototype.value(access::runtime(rec)))?;
        if !access::guard_descriptor_table(rec, proto, prototype)? { return Ok(None) }
        let Some(slot) = dict::find_fast(access::runtime(rec), prototype, key).flatten()
            .and_then(|index| u32::try_from(index).ok())
        else { return Ok(None) };
        // SAFETY: the keys version pins the current storage and the entry for `key`.
        let value = unsafe { dict::value_slot(prototype, slot) };
        let address = access::kptr(rec, value.addr())?;
        let constructor = rec.emit(IrOp::XLOAD, IrType::VAL, address.0, XLOAD_VALUE | XLOAD_WIDTH)?;
        let class = access::runtime(rec).type_of(this).value(access::runtime(rec));
        let expected = rec.kobj(class)?;
        super::guard_identity(rec, constructor, expected)?;
        let link = rec.emit(IrOp::FLOAD, IrType::VAL, proto.0, Field::DictPrototype as u16)?;
        let parent = rec.constant(parent)?;
        super::guard_identity(rec, link, parent)?;
    } else {
        guard_class(rec, receiver, this)?;
    }
    let (data, length) = typed::copy_view(rec, array, receiver)?;
    let start = start.emit(rec, 0)?;
    let end = end.emit(rec, i64::MAX)?;
    if let Some(target) = target {
        let target = target.emit(rec, 0)?;
        let kind = kind_ref(rec, kind)?;
        helpers::call(rec, members::JS_TYPED_COPY_WITHIN, &[data, length, kind, target, start, end])?;
        return Ok(Some(receiver));
    }
    if mode == Intrinsic::TypedArraySlice {
        helpers::call(rec, members::JS_TYPED_SLICE, &[receiver, data, length, start, end]).map(Some)
    } else {
        let helper = if array.published_buffer().is_undefined() {
            members::JS_TYPED_SUBARRAY_PUBLISH
        } else {
            let buffer = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::JsTaBuffer as u16)?;
            let undefined = rec.kval(Value::UNDEFINED)?;
            rec.guard(IrOp::NE, buffer, undefined)?;
            members::JS_TYPED_SUBARRAY
        };
        helpers::call(rec, helper, &[receiver, length, start, end]).map(Some)
    }
}

fn set(rec: &mut Recorder, this: Value, receiver: IrRef, target: &JsTypedArray, mut args: Range<usize>) -> RecResult<Option<IrRef>> {
    let Some(source_slot) = args.next() else { return Ok(None) };
    let Some(offset) = Bound::of(rec, args.next()) else { return Ok(None) };
    let Ok(seen) = usize::try_from(offset.seen(0)) else { return Ok(None) };
    let Some(remaining) = target.length().checked_sub(seen) else { return Ok(None) };
    let source = rec.value(source_slot);
    let kind = target.kind();
    let from = if let Some(from) = live_array(&source) {
        if from.kind().is_bigint() != kind.is_bigint() || from.length() > remaining {
            return Ok(None);
        }
        Some(from)
    } else if let Some(items) = Gc::<List>::exact(source)
        && list::len(items) <= remaining && buffers::dense_set_source(items, kind)
    {
        None
    } else {
        return Ok(None);
    };

    guard_class(rec, receiver, this)?;
    let (dst, length) = typed::copy_view(rec, target, receiver)?;
    let offset = offset.emit(rec, 0)?;
    let dst_kind = kind_ref(rec, kind)?;
    if let Some(from) = from {
        let src_receiver = super::typed_receiver(rec, source_slot, source)?;
        let (src, count) = typed::copy_view(rec, from, src_receiver)?;
        rec.guard(IrOp::ULE, offset, length)?;
        let remaining = rec.emit(IrOp::SUB, IrType::I64, length.0, offset.0)?;
        rec.guard(IrOp::ULE, count, remaining)?;
        let dst = typed::element_address(rec, dst, kind, offset)?;
        let src_kind = kind_ref(rec, from.kind())?;
        helpers::call(rec, members::JS_TYPED_SET_COPY, &[dst, dst_kind, src, src_kind, count])?;
    } else {
        let items = rec.get(source_slot)?;
        let result = helpers::call(rec, members::JS_TYPED_SET_ARRAY, &[dst, length, items, offset, dst_kind])?;
        rec.guard_accepted(result)?;
    }
    rec.kval(Value::UNDEFINED).map(Some)
}

fn guard_class(rec: &mut Recorder, receiver: IrRef, observed: Value) -> RecResult<()> {
    let class = access::runtime(rec).type_of(observed);
    access::guard_type_is(rec, receiver, class)
}

fn kind_ref(rec: &mut Recorder, kind: ElemKind) -> RecResult<IrRef> {
    rec.ki64(kind as i64)
}
