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
use crate::ir::{Field, IrBuf, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS};
use crate::opt::mem::{Alias, Loc, alias, load_loc, store_loc};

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
    for (_, entry) in crate::ir::snap::records(buf.snap_entries(n)) {
        if values.binary_search(&entry.value()).is_ok()
            || (entry.is_store() && values.binary_search(&entry.store_object()).is_ok())
        {
            return true;
        }
    }
    false
}

/// Whether a store at `s` (strictly between `a` and `b`) may move behind `b` in trace order:
/// a non-guarded field, inline or item store of a non-pointer scalar value whose location is
/// disjoint from every load between `s` and `b` (for example a `range` iterator's `current`
/// and `remaining` updates between strip-unrolled copies).
fn movable_store(buf: &IrBuf, s: IrRef, b: IrRef) -> bool {
    let ins = buf.ins(s);
    if ins.t.is_guard() || !matches!(ins.op(), IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE) {
        return false;
    }
    let val_ty = buf.ty(ins.ref2()).base();
    if val_ty.is_heap() || matches!(val_ty, IrType::VAL | IrType::PTR) {
        return false;
    }
    let Some(loc) = store_loc(buf, ins) else {
        return false;
    };
    if matches!(
        loc,
        Loc::Raw { .. }
            | Loc::Field {
                field: Field::GenImageTop | Field::GenState | Field::GenPc,
                ..
            }
    ) {
        return false;
    }
    // Uses chain-free `opt::mem::alias` because `Batch` defers chain rebuilds across pairs.
    (s.0 + 1..b.0).map(IrRef).all(|r| {
        let other = buf.ins(r);
        if other.op().info().class != OpClass::Load || other.op() == IrOp::SLOAD {
            return true;
        }
        load_loc(buf, other).is_some_and(|other_loc| alias(buf, loc, other_loc) == Alias::No)
    })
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
    let mut moved = tainted.split_off(1);
    if !moved
        .iter()
        .all(|&r| movable(buf.ins(r)) || movable_store(buf, r, b))
    {
        return None;
    }
    let mut has_store = moved.iter().any(|&r| buf.ins(r).op().is_memory_store());
    let mut extra_stores = Vec::new();
    for r in (a.0 + 1..b.0).map(IrRef) {
        if buf.ins(r).op().is_memory_store() && moved.binary_search(&r).is_err() {
            if !movable_store(buf, r, b) {
                return None;
            }
            extra_stores.push(r);
            has_store = true;
        }
    }
    if moved.len() + extra_stores.len() > MAX_CHAIN {
        return None;
    }
    if !extra_stores.is_empty() {
        moved.extend(extra_stores);
        moved.sort_unstable();
    }
    tainted.extend_from_slice(&moved);
    tainted.sort_unstable();
    let first = buf.snapshot_at(a)?;
    let snap_b = buf.snapshot_at(b)?;
    let last = if has_store {
        Some(snap_b)
    } else {
        (first..=snap_b).rev().find(|&n| names(buf, n, &tainted))
    };
    if let Some(last) = last {
        let snaps = buf.snaps();
        if snaps[first as usize..=last as usize].iter().any(|s| s.flags & !SNAP_BRANCH != 0) {
            return None;
        }
        let stop = snaps.get(last as usize + 1).map_or(buf.nins(), |s| s.ins);
        // A body's first guards exit through the loop snapshot, which starts at `LOOP`: the
        // state at the header of the iteration under way.
        let start = snaps[first as usize].ins;
        if !(start.0..stop.0).map(IrRef).all(|r| {
            let ins = buf.ins(r);
            if has_store && r > b && ins.t.is_guard() {
                return false;
            }
            replayable(ins)
                || (r == start && ins.op() == IrOp::LOOP)
                || (has_store && r > a && r < b && moved.binary_search(&r).is_ok())
        }) {
            return None;
        }
    }
    Some(Plan { b, moved, replay: last.map(|last| (first, last)) })
}

/// Makes the pair `plan` describes for `a`; returns the ref after the moved instructions.
pub(super) fn apply(
    buf: &mut IrBuf,
    batch: &mut super::Batch,
    kind: Kind,
    a: IrRef,
    plan: Plan,
) -> Option<IrRef> {
    // The redirection alone keeps the trace exact (the region replays), so it goes first:
    // the reordering cannot fail once it fits.
    if usize::from(buf.nins().ins_number()) + 2 > 0x7fff {
        return None;
    }
    if let Some(range) = plan.replay {
        buf.replay_snapshot_ranges(&[range]).ok()?;
    }
    super::apply(buf, batch, kind, plan.b, (a, plan.b), &[], &plan.moved)
}
