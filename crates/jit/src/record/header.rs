//! Carry object facts proven by the native code of a direct guard edge, not by
//! inspecting the example interpreter frame.

use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, OpClass};
use crate::trace::{ExitKind, ExitSnapshot};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Known {
    Header(Field, u64),
    /// Inline field `index` is the same object as a live parent frame slot.
    Child { index: u16, slot: u16 },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Fact {
    pub exit: u32,
    pub slot: u16,
    pub known: Known,
}

/// Inline value stores can affect a child identity but not type or aux. Write
/// barriers only maintain GC age/card metadata and cannot re-enter the VM.
pub(super) fn preserves(op: IrOp) -> bool {
    !op.is_call_point() && (matches!(op.info().class,
        OpClass::Guard | OpClass::Pure | OpClass::Addr | OpClass::Load)
        || matches!(op, IrOp::NOP | IrOp::ISTORE | IrOp::OBAR | IrOp::ABAR))
}

pub(crate) fn collect(ir: &IrBuf, exits: &[ExitSnapshot], fixed: usize) -> Box<[Fact]> {
    let mut out = Vec::new();
    let mut active = Vec::new();
    let mut children = Vec::new();
    let mut inputs = Vec::new();
    let mut slots: Vec<(IrRef, u16)> = Vec::new();
    let mut next = IrRef::FIRST.0;
    let mut floor = next;
    for (number, (snap, exit)) in ir.snaps().iter().zip(exits).enumerate() {
        // Any guard in the snapshot can exit. A fact must precede its first instruction.
        while next < snap.ins.0 {
            let r = IrRef(next);
            let ins = ir.ins(r);
            if !preserves(ins.op()) {
                active.clear();
                children.clear();
                inputs.clear();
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
                        active.push((load.ref1(), Known::Header(field, bits)));
                    }
                }
            } else if ins.op() == IrOp::SLOAD && ins.t.base() == IrType::OBJ && ins.t.is_guard()
                && ins.op2 & crate::ir::ops::SLOAD_TYPECHECK != 0 && usize::from(ins.op1) < fixed
            {
                inputs.push((r, ins.op1));
            } else if ins.op() == IrOp::ILOAD && ins.t.base() == IrType::OBJ {
                let at = ir.ins(ins.ref1());
                if at.op() == IrOp::IREF {
                    children.push((at.ref1(), at.op2, r));
                }
            } else if ins.op() == IrOp::ISTORE {
                let at = ir.ins(ins.ref1());
                children.retain(|&(_, index, _)| at.op() == IrOp::IREF && index != at.op2);
            }
            next += 1;
        }
        if (active.is_empty() && children.is_empty()) || exit.kind != ExitKind::Guard || exit.frames.is_empty()
            || !exit.generators.is_empty() || !exit.stores.is_empty() || exit.unsinks() {
            continue;
        }
        let end = ir.snaps().get(number + 1).map_or(ir.nins(), |s| s.ins);
        let interval = snap.ins.0..end.0;
        if interval.clone().any(|r| !preserves(ir.op(IrRef(r)))) { continue; }
        let first = &exit.frames[0];
        slots.clear();
        // A fixed root-frame input absent from the restore list is untouched by the
        // parent and by its side head. Exclude header/saved words and all continuations.
        if first.flags == 0 {
            let below = (first.base_slot as usize).saturating_sub(abi::FRAME_HEADER_SLOTS);
            slots.extend(inputs.iter().copied().filter(|&(_, slot)| {
                usize::from(slot) < below && !exit.entries.iter().any(|e| e.slot == u32::from(slot))
            }));
        }
        let mut entries = ir.snap_entries(number as u32).iter();
        while let Some(entry) = entries.next() {
            if entry.is_frame() { entries.next(); continue; }
            if !entry.is_norestore() && !entry.is_store() && !entry.is_sink()
                && entry.slot() >= first.base_slot && ir.ty(entry.value()).base() == IrType::OBJ
                && let Ok(slot) = u16::try_from(entry.slot())
            {
                slots.push((entry.value(), slot));
            }
        }
        let exit = number as u32;
        let child_facts = !children.is_empty() && !interval.clone().any(|r| ir.op(IrRef(r)) == IrOp::ISTORE);
        for &(obj, slot) in &slots {
            for &(owner, known) in &active {
                if owner == obj { out.push(Fact { exit, slot, known }); }
            }
            if child_facts {
                for &(owner, index, child) in &children {
                    if owner == obj && let Some(&(_, value)) = slots.iter().find(|&&(r, _)| r == child) {
                        out.push(Fact { exit, slot, known: Known::Child { index, slot: value } });
                    }
                }
            }
        }
    }
    out.into_boxed_slice()
}
