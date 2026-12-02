//! `Atomics` namespace calls take the view as their first explicit argument.

use core::ops::Range;

use objects::Intrinsic;
use vm::js_runtime::buffers::AtomicOp;

use super::{Input, RecResult, Recorder};
use crate::ir::IrRef;
use crate::record::js::atomic_access;

/// Lower a sequentially consistent call on a guarded integer typed array.
pub(super) fn lower(rec: &mut Recorder, kind: Intrinsic, first: Input, mut args: Range<usize>) -> RecResult<Option<IrRef>> {
    let (Input::Slot(view), Some(index)) = (first, args.next()) else { return Ok(None) };
    let op = match kind {
        Intrinsic::AtomicsLoad => AtomicOp::Load,
        Intrinsic::AtomicsStore => AtomicOp::Store,
        Intrinsic::AtomicsAdd => AtomicOp::Add,
        Intrinsic::AtomicsSub => AtomicOp::Sub,
        Intrinsic::AtomicsAnd => AtomicOp::And,
        Intrinsic::AtomicsOr => AtomicOp::Or,
        Intrinsic::AtomicsXor => AtomicOp::Xor,
        Intrinsic::AtomicsExchange => AtomicOp::Exchange,
        Intrinsic::AtomicsCompareExchange => AtomicOp::CompareExchange,
        _ => unreachable!("Atomics intrinsic"),
    };
    let count = match op {
        AtomicOp::Load => 0,
        AtomicOp::CompareExchange => 2,
        _ => 1,
    };
    if args.len() < count {
        return Ok(None);
    }
    atomic_access(rec, view, index, args.start..args.start + count, op)
}
