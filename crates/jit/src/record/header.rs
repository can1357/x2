//! Carry object header equalities across a direct native guard edge. These are
//! facts proved by machine code, not by inspecting the example interpreter frame.

use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, OpClass};
use crate::trace::{ExitKind, ExitSnapshot};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Fact {
    pub exit: u32,
    pub slot: u32,
    pub field: Field,
    pub bits: u64,
}

/// No unknown effects between the proof and its consumer. An inline slot
/// store writes after the object's header; calls (even pure helpers), other
/// stores, allocation and loop back edges conservatively forget everything.
pub(super) fn preserves(op: IrOp) -> bool {
    !op.is_call_point() && (matches!(op.info().class,
        OpClass::Guard | OpClass::Pure | OpClass::Addr | OpClass::Load)
        || matches!(op, IrOp::NOP | IrOp::ISTORE))
}

pub(crate) fn collect(ir: &IrBuf, exits: &[ExitSnapshot]) -> Box<[Fact]> {
    let mut out = Vec::new();
    let mut active = Vec::new();
    let mut next = IrRef::FIRST.0;
    let mut floor = next;
    for (number, (snap, exit)) in ir.snaps().iter().zip(exits).enumerate() {
        // Any guard belonging to this snapshot may take its exit: only facts
        // established strictly before its first instruction hold on all edges.
        while next < snap.ins.0 {
            let ins = ir.ins(IrRef(next));
            if !preserves(ins.op()) {
                active.clear();
                floor = next + 1;
            } else if ins.op() == IrOp::EQ && ins.t.is_guard() {
                let (load, k) = if ins.ref1().is_const() {
                    (ins.ref2(), ins.ref1())
                } else { (ins.ref1(), ins.ref2()) };
                if load.0 >= floor && k.is_const() {
                    let load = ir.ins(load);
                    if load.op() == IrOp::FLOAD && let Some(field) = Field::from_u16(load.op2)
                        && matches!(field, Field::HdrType | Field::HdrAux)
                        && let Some(bits) = ir.const_raw(k)
                    {
                        active.push((load.ref1(), field, bits));
                    }
                }
            }
            next += 1;
        }
        if active.is_empty() || exit.kind != ExitKind::Guard || exit.frames.is_empty()
            || !exit.generators.is_empty() || !exit.stores.is_empty() || exit.unsinks() {
            continue;
        }
        // A snapshot may also cover instructions after its first guard; no
        // path through that range may invalidate a fact before another guard.
        let end = ir.snaps().get(number + 1).map_or(ir.nins(), |s| s.ins);
        if (snap.ins.0..end.0).any(|r| !preserves(ir.op(IrRef(r)))) { continue; }
        let mut entries = ir.snap_entries(number as u32).iter();
        while let Some(entry) = entries.next() {
            if entry.is_frame() { entries.next(); continue; }
            if entry.is_norestore() || entry.is_store() || entry.is_sink() { continue; }
            // seed_parent_values eagerly captures these slots, but not root slots.
            if entry.slot() < exit.frames[0].base_slot || ir.ty(entry.value()).base() != IrType::OBJ { continue; }
            for &(obj, field, bits) in &active {
                if obj == entry.value() {
                    out.push(Fact { exit: number as u32, slot: entry.slot(), field, bits });
                }
            }
        }
    }
    out.into_boxed_slice()
}
