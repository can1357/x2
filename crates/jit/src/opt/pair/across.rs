//! Pairing across guards (jit-ir.md §5.12, "Across guards").
//!
//! In a strip-unrolled loop body the second copy's divisor is computed, and its dividend
//! loaded, behind the first copy's guards (the loop's own bound among them), so it cannot move
//! up to the first division. The first operation `A` moves down to the second, `B`, instead,
//! with every instruction between them that reads it (each a float operation without a guard:
//! the reduction `t += q` of the first copy), right behind the pair.
//!
//! A guard between `A` and the pair can then no longer exit with a state holding `A` or a value
//! computed from it: every snapshot from the one `A` runs under (`S`) to the last one that
//! names a moved value is redirected to `S` (`IrBuf::replay_snapshot_ranges`). Such an exit
//! resumes the interpreter before `A` with nothing done since: that is exact when nothing from
//! the start of `S` to the end of the last redirected snapshot has an effect (no store, call
//! with effects, allocation, poll or loop boundary), and the redirected snapshots carry no
//! flag but `SNAP_BRANCH` (which only classifies side traces). The interpreter then executes
//! the first copy again and leaves where the failed guard would have. Snapshots that name no
//! moved value keep their own state.
//!
//! The additions keep their order: the first copy's sum is computed from the pair's first
//! lane before the second copy's from its second, so the result is the same bits.

use super::{Kind, MAX_CHAIN, MAX_SPAN, movable};
use crate::ir::snap::SNAP_BRANCH;
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, OpClass, Operand, REF_BIAS};

/// A pairing of `A` with a later operation `b` that moves `A` down.
pub(super) struct Plan {
    /// The second operation.
    b: IrRef,
    /// The instructions between `A` and `b` that read `A`, in trace order.
    moved: Vec<IrRef>,
    /// The snapshots redirected to the first of them, inclusive.
    replay: Option<(u32, u32)>,
}

/// The instructions that `ins` reads.
fn operands(ins: IrIns) -> impl Iterator<Item = IrRef> {
    let info = ins.op().info();
    [(info.op1, ins.op1), (info.op2, ins.op2)]
        .into_iter()
        .filter(|&(mode, r)| mode == Operand::Ref && r >= REF_BIAS)
        .map(|(_, r)| IrRef(r))
}

/// Whether the interpreter may run `ins` again after an exit to a snapshot before it: it has
/// no effect but its value or its guard.
fn replayable(ins: IrIns) -> bool {
    match ins.op().info().class {
        OpClass::Guard | OpClass::Pure | OpClass::Addr | OpClass::Load | OpClass::Const => true,
        OpClass::Struct => ins.op() == IrOp::NOP,
        OpClass::Store | OpClass::Alloc => false,
    }
}

/// Whether snapshot `n` restores one of `values` (sorted).
fn names(buf: &IrBuf, n: u32, values: &[IrRef]) -> bool {
    let mut entries = buf.snap_entries(n).iter();
    while let Some(entry) = entries.next() {
        if values.binary_search(&entry.value()).is_ok()
            || (entry.is_store() && values.binary_search(&entry.store_object()).is_ok())
        {
            return true;
        }
        if entry.is_frame() {
            // The marker's data word is not a ref.
            let _ = entries.next();
        }
    }
    false
}

/// Plans the pairing of the operation `a` (of kind `kind`) with the nearest later one before
/// `until` that does not read it, moving `a` down (module docs). `None` when an instruction
/// reading `a` cannot move, or a snapshot that must be redirected cannot be.
pub(super) fn plan(buf: &IrBuf, kind: Kind, a: IrRef, until: IrRef) -> Option<Plan> {
    let end = until.0.min(a.0.saturating_add(MAX_SPAN + 1));
    // `a` and what reads it so far, in trace order (sorted).
    let mut tainted = vec![a];
    let b = (a.0 + 1..end).map(IrRef).find(|&r| {
        let ins = buf.ins(r);
        let reads = operands(ins).any(|o| tainted.binary_search(&o).is_ok());
        if reads {
            tainted.push(r);
        }
        !reads && super::kind(ins) == Some(kind)
    })?;
    let moved = tainted.split_off(1);
    if moved.len() > MAX_CHAIN || !moved.iter().all(|&r| movable(buf.ins(r))) {
        return None;
    }
    tainted.extend_from_slice(&moved);
    let first = buf.snapshot_at(a)?;
    let last = (first..=buf.snapshot_at(b)?).rev().find(|&n| names(buf, n, &tainted));
    if let Some(last) = last {
        let snaps = buf.snaps();
        if snaps[first as usize..=last as usize].iter().any(|s| s.flags & !SNAP_BRANCH != 0) {
            return None;
        }
        let stop = snaps.get(last as usize + 1).map_or(buf.nins(), |s| s.ins);
        // A body's first guards exit through the loop snapshot, which starts at `LOOP`: the
        // state at the header of the iteration under way.
        let start = snaps[first as usize].ins;
        if !(start.0..stop.0)
            .map(IrRef)
            .all(|r| replayable(buf.ins(r)) || (r == start && buf.op(r) == IrOp::LOOP))
        {
            return None;
        }
    }
    Some(Plan { b, moved, replay: last.map(|last| (first, last)) })
}

/// Makes the pair `plan` describes for `a`; returns the ref after the moved instructions.
pub(super) fn apply(buf: &mut IrBuf, kind: Kind, a: IrRef, plan: Plan) -> Option<IrRef> {
    // The redirection alone keeps the trace exact (the region replays), so it goes first:
    // the reordering cannot fail once it fits.
    if usize::from(buf.nins().ins_number()) + 2 > 0x7fff {
        return None;
    }
    if let Some(range) = plan.replay {
        buf.replay_snapshot_ranges(&[range]).ok()?;
    }
    super::apply(buf, kind, plan.b, (a, plan.b), &[], &plan.moved)
}
