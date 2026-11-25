//! The physical root frame is not the trace's SSA slot map. Check the memory reads on
//! the final native path, including loads introduced by loop copying and snapshots
//! retained for replay at an earlier bytecode PC. No check is emitted in machine code.

use compiler::LiveSets;

use super::{Abort, RecResult};
use crate::ir::{IrBuf, IrOp, IrRef, snap::published_pc};

/// Since the last full synchronization, a physical slot is reliable only if *every*
/// potentially collecting publication kept it. A snapshot entry has its own SSA source;
/// an omitted live entry, like an SLOAD, relies on the physical frame instead. CALLG
/// first consumes its snapshot, then leaves the interpreter's authoritative frame.
/// A return link's final snapshot belongs to the physical caller, not to this root.
pub(super) fn check(ir: &IrBuf, sets: &LiveSets, words: usize, returning: bool) -> RecResult<()> {
    let row_at = |r: IrRef| {
        let pc = published_pc(ir, r);
        if pc as usize >= words {
            return Err(Abort("unknown JS publication PC"));
        }
        sets.row_containing(pc).ok_or(Abort("unknown JS publication PC"))
    };
    let mut kept = Vec::<u64>::new(); // Empty until the first collection in this segment.
    let mut checked = None;
    let mut visit = |r: IrRef, tail: bool| -> RecResult<()> {
        let ins = (!tail).then(|| ir.ins(r));
        let op = ins.map(|ins| ins.op());
        if let Some(ins) = ins && ins.op() == IrOp::SLOAD {
            let slot = usize::from(ins.op1);
            if slot < sets.framesize() as usize && !kept.is_empty()
                && kept[slot / 64] & (1 << (slot % 64)) == 0
            {
                return Err(Abort("SLOAD of a collected JS local"));
            }
        }
        let collecting = ins.is_some_and(crate::helpers::collecting_publication);
        if (tail || ins.is_some_and(|ins| ins.t.is_guard()) || op == Some(IrOp::CALLG))
            && !kept.is_empty() && let Some(n) = ir.snapshot_at(r) && checked != Some(n)
        {
            let snap = ir.snaps()[n as usize];
            if !snap.is_sync() {
                let row = row_at(r)?;
                let mut entries = ir.snap_entries(n).iter().take_while(|e| !e.is_frame())
                    .filter(|e| !e.is_norestore() && !e.is_store()).peekable();
                // Root entries are ordered by slot. Walk only slots which now need a
                // value but whose physical copy an earlier publication may have cleared.
                // A ready-to-run interpreter needs inputs, not the pre-instruction
                // contents of destinations its helper might fill before collecting.
                // The latter are collector roots during execution (below), but never
                // a reason to recover an already-dead value on a guard exit.
                for (word, &valid) in kept.iter().enumerate() {
                    let mut missing = sets.input_word(row, word) & !valid;
                    while missing != 0 {
                        let slot = (64 * word) as u32 + missing.trailing_zeros();
                        while entries.next_if(|e| e.slot() < slot).is_some() {}
                        if entries.next_if(|e| e.slot() == slot).is_none() {
                            return Err(Abort("JS snapshot relies on a collected local"));
                        }
                        missing &= missing - 1;
                    }
                }
            }
            checked = Some(n);
        }
        if collecting {
            let row = row_at(r)?;
            let mask = sets.temporaries(row);
            if kept.is_empty() {
                kept.extend_from_slice(mask);
            } else {
                for (word, &live) in kept.iter_mut().zip(mask) {
                    *word &= live;
                }
            }
            checked = None;
        } else if op == Some(IrOp::CALLG) {
            kept.clear();
            checked = None;
        }
        Ok(())
    };
    if !crate::ir::verify::walk_gc_paths(ir, |r| visit(r, false))? && !returning {
        visit(ir.nins(), true)?;
    }
    Ok(())
}
