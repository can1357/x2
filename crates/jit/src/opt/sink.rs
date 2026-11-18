//! Allocation and store sinking (LuaJIT `lj_opt_sink.c`, jit-study.md §1.6).
//!
//! An allocation that nothing but snapshots, stores into itself and other sunk allocations
//! uses is removed from the trace together with its stores and write barriers; exits that
//! restore it materialise it from its sunk stores (`ir::sunk`, jit-ir.md §5.6).
//!
//! **Mark** (backwards over the IR, after DCE and loop optimisation): a store into an
//! allocation at a constant location ([`store_target`]) marks nothing yet, and its value is
//! marked once its owner is (nested sinking; a `NEWITER`'s sequence likewise); any other store
//! marks its address and its value; address computations (`FREF`, `AREF`, `IREF`, `FLOAD
//! list.items`) mark their operands only when they are themselves marked (used by a load or
//! another escaping use); write barriers mark nothing; a `PHI` of two allocations of the same
//! shape is remembered; every other instruction marks its operands. Without a `LOOP`, the last
//! snapshot's values are marked too (the trace's end links through it).
//!
//! **PHIs**: two allocations joined by a `PHI` are sunk only together, only when neither is
//! marked and their stores correspond (same locations in the same order, each pair of values
//! equal or joined by a `PHI` themselves): an exit in the loop body that restores the pre-roll
//! allocation (the previous iteration's object) replays the pre-roll stores, whose values then
//! hold the previous iteration's. Otherwise both are marked. Owners and PHI pairs propagate
//! marks until stable.
//!
//! **Sweep**: unmarked allocations, their stores, their barriers and the `PHI`s joining them
//! get register `RID_SINK`, every other instruction `RID_NONE`; snapshot entries of sunk
//! allocations get `SINK`; the buffer enters register mode (`sink_tags`). When nothing is sunk
//! the buffer is unchanged.
//!
//! Values a `CALLG` writes back into the frame (its snapshot's entries) never sink: the step
//! runs the interpreter on real objects.

use crate::ir::sunk::{is_alloc, store_target};
use crate::ir::{
    Field, IrBuf, IrIns, IrOp, IrRef, Operand, REF_BIAS, RID_NONE, RID_SINK, SnapEntry,
};

/// Whether the recorder runs the pass (exits materialise sunk objects, jit-ir.md §5.6).
pub const ENABLED: bool = true;

/// The instruction index of `r` when it is a recorded instruction.
fn index(r: u16) -> Option<usize> {
    (r >= REF_BIAS + 2).then(|| (r - REF_BIAS) as usize)
}

/// Marks instruction `r` (constants, `BASE`, `TH` and operand 0 are ignored).
fn mark(marked: &mut [bool], r: u16) {
    if let Some(slot) = index(r).and_then(|i| marked.get_mut(i)) {
        *slot = true;
    }
}

/// True when `r` is marked; unmarked for refs that are not recorded instructions.
fn is_marked(marked: &[bool], r: IrRef) -> bool {
    index(r.0).is_some_and(|i| marked.get(i).copied().unwrap_or(true))
}

/// Marks the reference operands of `ins`.
fn mark_operands(marked: &mut [bool], ins: IrIns) {
    let info = ins.op().info();
    if info.op1 == Operand::Ref {
        mark(marked, ins.op1);
    }
    if info.op2 == Operand::Ref {
        mark(marked, ins.op2);
    }
}

/// True for `a` and `b` allocations of the same opcode and shape.
fn same_shape(buf: &IrBuf, a: IrRef, b: IrRef) -> bool {
    let (x, y) = (buf.ins(a), buf.ins(b));
    !a.is_const()
        && !b.is_const()
        && is_alloc(x.op())
        && x.op() == y.op()
        && (x.op1 == y.op1
            || (x.op() == IrOp::VSTR
                && crate::ir::sunk::format_args(buf, x.ref1()).map(|args| args[0])
                    == crate::ir::sunk::format_args(buf, y.ref1()).map(|args| args[0])))
        && x.op2 == y.op2
}

/// The stores into `alloc` between `alloc` and `end`, as `(target, value)` in order.
fn stores_of(buf: &IrBuf, alloc: IrRef, end: IrRef) -> Vec<(crate::ir::sunk::SunkTarget, IrRef)> {
    let mut out = Vec::new();
    let mut r = IrRef(alloc.0 + 1);
    while r < end {
        let ins = buf.ins(r);
        if let Some((owner, target)) = store_target(buf, ins)
            && owner == alloc
        {
            out.push((target, ins.ref2()));
        }
        r = IrRef(r.0 + 1);
    }
    out
}

/// Whether the pre-roll allocation `left` and the body allocation `right` of a `PHI` have
/// corresponding stores (module docs).
fn stores_correspond(
    buf: &IrBuf,
    left: IrRef,
    right: IrRef,
    loop_ref: IrRef,
    phis: &[(IrRef, IrRef)],
) -> bool {
    let pre = stores_of(buf, left, loop_ref);
    let body = stores_of(buf, right, buf.nins());
    pre.len() == body.len()
        && pre
            .iter()
            .zip(&body)
            .all(|((ta, va), (tb, vb))| ta == tb && (va == vb || phis.contains(&(*va, *vb))))
}

/// The value entries of a snapshot map, skipping frame and generator markers and their data
/// words; each with whether it is an image slot (after a generator marker).
fn value_entries(entries: &[SnapEntry]) -> impl Iterator<Item = (bool, SnapEntry)> + '_ {
    let mut index = 0;
    let mut image = false;
    core::iter::from_fn(move || {
        while let Some(entry) = entries.get(index) {
            if entry.is_frame() {
                image |= entry.is_gen();
                index += 2;
            } else {
                index += 1;
                return Some((image, *entry));
            }
        }
        None
    })
}

/// Sinks the allocations nothing but snapshots and their own stores use (module docs);
/// returns how many were sunk. Does nothing in register mode or without allocations.
pub fn sink(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    let refs: Vec<IrRef> = buf.inst_refs().collect();
    if !refs.iter().any(|r| is_alloc(buf.op(*r))) {
        return 0;
    }
    let count = refs.len();
    let mut marked = vec![false; count];
    let loop_ref = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP);
    if loop_ref.is_none()
        && let Some(last) = buf.snaps().len().checked_sub(1)
    {
        for (_, entry) in value_entries(buf.snap_entries(last as u32)) {
            mark(&mut marked, entry.value().0);
        }
    }
    for &r in &refs {
        if buf.op(r) == IrOp::CALLG
            && let Some(n) = buf.snapshot_at(r)
        {
            for (_, entry) in value_entries(buf.snap_entries(n)) {
                mark(&mut marked, entry.value().0);
            }
        }
    }
    // Image slots after a generator marker are written into the generator by the exit, which
    // does not materialise sunk objects there: their values never sink.
    for n in 0..buf.snaps().len() as u32 {
        for (image, entry) in value_entries(buf.snap_entries(n)) {
            if image {
                mark(&mut marked, entry.value().0);
            }
        }
    }
    let mut all_phis = Vec::new();
    let mut alloc_phis = Vec::new();
    // `(owner, value)`: `value` is stored into allocation `owner` at a constant location (or
    // is a `NEWITER`'s sequence); it escapes only if `owner` does (nested sinking).
    let mut nested: Vec<(IrRef, IrRef)> = Vec::new();
    for &r in refs.iter().rev() {
        let ins = buf.ins(r);
        let marked_here = is_marked(&marked, r);
        match ins.op() {
            IrOp::NOP | IrOp::OBAR | IrOp::ABAR => {}
            IrOp::NEWITER => nested.push((r, ins.ref1())),
            op if is_alloc(op) => {}
            IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE => {
                if let Some((owner, _)) = store_target(buf, ins) {
                    nested.push((owner, ins.ref2()));
                } else {
                    mark(&mut marked, ins.op1);
                    mark(&mut marked, ins.op2);
                }
            }
            IrOp::FREF | IrOp::AREF | IrOp::IREF => {
                if marked_here {
                    mark_operands(&mut marked, ins);
                }
            }
            IrOp::FLOAD if ins.op2 == Field::ListItems as u16 => {
                if marked_here {
                    mark_operands(&mut marked, ins);
                }
            }
            IrOp::PHI => {
                all_phis.push((ins.ref1(), ins.ref2()));
                if same_shape(buf, ins.ref1(), ins.ref2()) {
                    alloc_phis.push((ins.ref1(), ins.ref2()));
                } else {
                    mark_operands(&mut marked, ins);
                }
            }
            _ => mark_operands(&mut marked, ins),
        }
    }
    if loop_ref.is_none() {
        for &(left, right) in &alloc_phis {
            mark(&mut marked, left.0);
            mark(&mut marked, right.0);
        }
    }
    loop {
        let mut changed = false;
        for &(owner, value) in &nested {
            if is_marked(&marked, owner) && !is_marked(&marked, value) {
                mark(&mut marked, value.0);
                changed |= is_marked(&marked, value);
            }
        }
        if let Some(loop_ref) = loop_ref {
            for &(left, right) in &alloc_phis {
                let (ml, mr) = (is_marked(&marked, left), is_marked(&marked, right));
                if ml && mr {
                    continue;
                }
                if ml || mr || !stores_correspond(buf, left, right, loop_ref, &all_phis) {
                    mark(&mut marked, left.0);
                    mark(&mut marked, right.0);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    let sunk_alloc =
        |buf: &IrBuf, r: IrRef| is_alloc(buf.op(r)) && !is_marked(&marked, r) && !r.is_const();
    let tags: Vec<u8> = refs
        .iter()
        .map(|&r| {
            let ins = buf.ins(r);
            let sunk = match ins.op() {
                op if is_alloc(op) => sunk_alloc(buf, r),
                IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE => {
                    store_target(buf, ins).is_some_and(|(owner, _)| sunk_alloc(buf, owner))
                }
                IrOp::OBAR | IrOp::ABAR => sunk_alloc(buf, ins.ref1()),
                // A PHI of a sunk pair gets no register either (LuaJIT `sink_sweep_ins`):
                // the assembler would otherwise assign registers to the sunk operands.
                IrOp::PHI => sunk_alloc(buf, ins.ref2()),
                _ => false,
            };
            if sunk { RID_SINK } else { RID_NONE }
        })
        .collect();
    let sunk = refs
        .iter()
        .zip(&tags)
        .filter(|(r, tag)| **tag == RID_SINK && is_alloc(buf.op(**r)))
        .count();
    if sunk == 0 {
        return 0;
    }
    let sunk_refs: Vec<IrRef> = refs
        .iter()
        .zip(&tags)
        .filter(|(r, tag)| **tag == RID_SINK && is_alloc(buf.op(**r)))
        .map(|(r, _)| *r)
        .collect();
    for (r, tag) in refs.iter().zip(tags) {
        if let Some(ins) = buf.ins_mut(*r) {
            ins.set_regsp(tag, 0);
        }
    }
    for n in 0..buf.snaps().len() as u32 {
        let entries = buf.snap_entries_mut(n);
        let mut i = 0;
        while let Some(entry) = entries.get_mut(i) {
            if entry.is_frame() {
                i += 2;
                continue;
            }
            if sunk_refs.contains(&entry.value()) {
                *entry = entry.with_flags(SnapEntry::SINK);
            }
            i += 1;
        }
    }
    buf.sink_tags = true;
    sunk
}

#[cfg(test)]
mod tests;
