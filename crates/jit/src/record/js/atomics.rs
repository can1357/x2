//! Sequentially consistent accesses to integer-indexed `ArrayBuffer` views.

use core::ops::Range;

use abi::Value;
use vm::js_runtime::buffers::{self, AtomicOp, ElemKind, VIEW_LENGTH_TRACKING, VIEW_PENDING};

use super::{bigint, conv, typed, typed_receiver};
use crate::helpers::{self, members};
use crate::ir::field::Field;
use crate::ir::{IrOp, IrRef, IrType};
use crate::record::{RecResult, Recorder, access};

/// Resolve an integer view's element in IR, then perform one atomic operation. Coercion
/// and exceptions from invalid targets or indices stay with the native.
pub(in crate::record) fn atomic_access(
    rec: &mut Recorder,
    view: usize,
    index: usize,
    values: Range<usize>,
    op: AtomicOp,
) -> RecResult<Option<IrRef>> {
    let object = rec.value(view);
    let Some(array) = buffers::typed_array(&object) else { return Ok(None) };
    let kind = array.kind();
    let flags = array.flags();
    let Some((data, bytes)) = array.byte_span() else { return Ok(None) };
    let seen = rec.value(index);
    if !kind.supports_atomics() || flags & VIEW_PENDING != 0 || !seen.is_int()
        || (op != AtomicOp::Load && array.is_readonly())
        || !usize::try_from(seen.as_int()).is_ok_and(|at| at < bytes >> kind.shift())
        || (!kind.is_bigint() && data.addr() & (kind.width() - 1) != 0)
        || !values.clone().all(|slot| {
            let value = rec.value(slot);
            if kind.is_bigint() { bigint::classify(rec, value).is_some() } else { value.is_int() }
        })
    {
        return Ok(None);
    }
    let index = rec.get(index)?;
    if rec.ty(index) != IrType::INT {
        return Ok(None);
    }
    let mut operands = [IrRef::NONE_OPERAND; 2];
    for (out, slot) in operands.iter_mut().zip(values) {
        *out = if kind.is_bigint() {
            bigint::identity_operand(rec, slot)?
        } else {
            let value = rec.get(slot)?;
            if rec.ty(value) != IrType::INT {
                return Ok(None);
            }
            value
        };
    }
    let receiver = typed_receiver(rec, view, object)?;
    typed::guard_flags(rec, receiver, flags)?;
    let index = access::widen(rec, index)?;
    let (first, count) = if flags & VIEW_LENGTH_TRACKING == 0 {
        typed::elements(rec, receiver)?
    } else {
        tracking_view(rec, receiver, kind)?
    };
    if !kind.is_bigint() && kind.shift() != 0 {
        let shift = rec.ki64(i64::from(64 - kind.shift()))?;
        let low = rec.emit(IrOp::BSHL, IrType::PTR, first.0, shift.0)?;
        let zero = access::kptr(rec, 0)?;
        rec.guard(IrOp::EQ, low, zero)?;
    }
    let at = typed::checked_element_address(rec, first, count, kind, index)?;
    if !kind.is_bigint() {
        return number(rec, op, kind, at, operands).map(Some);
    }
    let tag = rec.ki64(kind as i64)?;
    let [value, replacement] = operands;
    if op == AtomicOp::Store {
        helpers::call(rec, members::JS_ATOMIC_BIGINT_STORE, &[at, tag, value])?;
        return Ok(Some(value));
    }
    let code = rec.ki64(op as i64)?;
    let unused = rec.kval(Value::UNDEFINED)?;
    let value = if op == AtomicOp::Load { unused } else { value };
    let replacement = if op == AtomicOp::CompareExchange { replacement } else { unused };
    helpers::call(rec, members::JS_ATOMIC_BIGINT, &[at, tag, code, value, replacement]).map(Some)
}

/// Inline an aligned Number-kind atomic instruction, returning the old element, or the
/// original operand for `store`.
fn number(rec: &mut Recorder, op: AtomicOp, kind: ElemKind, at: IrRef, [value, replacement]: [IrRef; 2]) -> RecResult<IrRef> {
    let ty = typed::element_type(kind).expect("integer Number kind");
    let op = match op {
        AtomicOp::Load => IrOp::ATLOAD,
        AtomicOp::Store => IrOp::ATSTORE,
        AtomicOp::Add => IrOp::ATADD,
        AtomicOp::Sub => IrOp::ATSUB,
        AtomicOp::And => IrOp::ATAND,
        AtomicOp::Or => IrOp::ATOR,
        AtomicOp::Xor => IrOp::ATXOR,
        AtomicOp::Exchange => IrOp::ATXCHG,
        AtomicOp::CompareExchange => IrOp::ATCAS,
    };
    let rhs = if op == IrOp::ATLOAD {
        IrRef::NONE_OPERAND
    } else {
        let bits = access::widen(rec, value)?;
        let bits = conv(rec, bits, IrType::I64, ty)?;
        if op == IrOp::ATCAS {
            let swap = access::widen(rec, replacement)?;
            let swap = conv(rec, swap, IrType::I64, ty)?;
            rec.emit(IrOp::CARG, IrType::NIL, bits.0, swap.0)?
        } else {
            bits
        }
    };
    if op == IrOp::ATSTORE {
        rec.emit(op, IrType::NIL, at.0, rhs.0)?;
        return Ok(value);
    }
    let old = rec.emit(op, ty, at.0, rhs.0)?;
    typed::integer_result(rec, kind, ty, old)
}

/// Resolves a length-tracking view. A growable shared buffer's cached length is a lower
/// bound; a miss replays the native, which refreshes it from the shared store.
fn tracking_view(rec: &mut Recorder, receiver: IrRef, kind: ElemKind) -> RecResult<(IrRef, IrRef)> {
    let cell = typed::guard_live(rec, receiver)?;
    let available = rec.emit(IrOp::FLOAD, IrType::I64, cell.0, Field::BackingByteLen as u16)?;
    let offset = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::JsTaByteOffset as u16)?;
    let bytes = rec.emit(IrOp::SUB, IrType::I64, available.0, offset.0)?;
    let shift = rec.ki64(i64::from(kind.shift()))?;
    let count = rec.emit(IrOp::BSHR, IrType::I64, bytes.0, shift.0)?;
    let data = rec.emit(IrOp::FLOAD, IrType::PTR, cell.0, Field::BackingData as u16)?;
    let first = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    Ok((first, count))
}
