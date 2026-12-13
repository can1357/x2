//! Dead-code elimination (LuaJIT `lj_opt_dce.c`, jit-study.md §1.6).
//!
//! The pass first points snapshot entries that hold a box of an int, float or bool at the
//! unboxed value (exits box typed entries), then marks every instruction a snapshot restores
//! and walks the IR backwards keeping marked and side-effecting instructions and marking their
//! operands; everything else becomes a `NOP`, and the CSE chains are rebuilt.

use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS};

/// True when `ins` must stay even if nothing uses its value.
///
/// Those are stores, calls with effects, the interpreter step, write barriers, every guard but an allocation's (its exit is observable;
/// an unused allocation's failure is not), the loop structure.
pub fn has_side_effect(ins: IrIns) -> bool {
    let op = ins.op();
    (ins.t.is_guard() && op.info().class != OpClass::Alloc)
        || op.info().class == OpClass::Store
        || matches!(
            op,
            IrOp::LOOP | IrOp::PHI | IrOp::RENAME | IrOp::BASE | IrOp::TH
        )
}

/// Marks instruction `r` (constants and operand 0 are ignored).
fn mark(marked: &mut [bool], r: u16) {
    if r >= REF_BIAS
        && let Some(slot) = marked.get_mut((r - REF_BIAS) as usize)
    {
        *slot = true;
    }
}

/// Removes every instruction whose value nothing uses; returns how many became `NOP`s.
///
/// Users are snapshots, side-effecting instructions and kept instructions. Runs before sinking
/// and assembly; in register mode it does nothing.
pub fn dce(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    unbox_snapshot_entries(buf);
    let count = (buf.nins().0 - REF_BIAS) as usize;
    let mut marked = vec![false; count];
    for n in 0..buf.snaps().len() as u32 {
        for (_, entry) in crate::ir::snap::records(buf.snap_entries(n)) {
            mark(&mut marked, entry.value().0);
            if entry.is_store() {
                mark(&mut marked, entry.store_object().0);
            }
        }
    }
    let mut removed = 0;
    for index in (2..count).rev() {
        let r = IrRef(REF_BIAS + index as u16);
        let ins = buf.ins(r);
        if ins.op() == IrOp::NOP {
            continue;
        }
        if !marked[index] && !has_side_effect(ins) {
            if let Some(slot) = buf.ins_mut(r) {
                *slot = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
            }
            removed += 1;
            continue;
        }
        let info = ins.op().info();
        if info.op1 == Operand::Ref {
            mark(&mut marked, ins.op1);
        }
        if info.op2 == Operand::Ref {
            mark(&mut marked, ins.op2);
        }
    }
    if removed != 0 {
        buf.rebuild_chains();
    }
    removed
}

/// Points plain snapshot entries holding `BOX x` of a directly boxable `x` at `x`: an
/// exit boxes typed entries itself, so a box computed (and kept in a register) only for
/// snapshots becomes dead. A `PHI` operand `x` is also unboxed when `BOX x` and the snapshot
/// lie on the same side of `LOOP` and the snapshot precedes the `PHI`'s right-side update.
pub(crate) fn unbox_snapshot_entries(buf: &mut IrBuf) {
    let loop_ref = {
        let lp = buf.chain(IrOp::LOOP);
        (!lp.is_const() && lp >= IrRef::FIRST).then_some(lp)
    };
    let phi_right = |buf: &IrBuf, x: IrRef| -> Option<IrRef> {
        let mut at = buf.chain(IrOp::PHI);
        let mut earliest: Option<IrRef> = None;
        while !at.is_const() && at >= IrRef::FIRST {
            let p = buf.ins(at);
            if p.ref1() == x {
                let right = p.ref2();
                earliest = Some(earliest.map_or(right, |prev| prev.min(right)));
            }
            at = IrRef(p.prev);
        }
        earliest
    };
    for n in 0..buf.snaps().len() as u32 {
        let snap_ins = buf.snaps()[n as usize].ins;
        let mut cursor = crate::ir::snap::Cursor::default();
        while let Some((index, &entry)) = cursor.next(buf.snap_entries(n)) {
            let r = entry.value();
            if entry.flags() != 0 || r.is_const() || r.0 < REF_BIAS {
                continue;
            }
            let ins = buf.ins(r);
            if ins.op() != IrOp::BOX || ins.t.is_phi() {
                continue;
            }
            let x = ins.ref1();
            if x.is_const() {
                continue;
            }
            let t = buf.ty(x);
            if !(matches!(t.base(), IrType::INT | IrType::FLT | IrType::BOOL)
                || (t.base().is_heap() && !buf.op(x).is_sinkable()))
            {
                continue;
            }
            if t.is_phi() {
                let Some(lp) = loop_ref else {
                    continue;
                };
                if x < lp {
                    if (r <= lp && snap_ins > lp)
                        || phi_right(buf, x).is_none_or(|right| snap_ins > right)
                    {
                        continue;
                    }
                }
            }
            buf.snap_entries_mut(n)[index] = entry.with_value(x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::dump::dump;
    use crate::ir::parse::parse;
    use crate::ir::verify::verify;

    /// Runs DCE on `before` and compares the instruction lines with `after`.
    fn check(before: &str, after: &str, removed: usize) {
        let mut buf = parse(before).expect("parses");
        verify(&buf, None).expect("input verifies");
        assert_eq!(dce(&mut buf), removed);
        verify(&buf, None).expect("output verifies");
        let expected = parse(after).expect("expected parses");
        assert_eq!(dump(&buf), dump(&expected));
    }

    const HEAD: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
";

    #[test]
    fn snapshot_only_boxes_of_immediates_and_heap_loads_die() {
        // The int's box serves only the snapshot: the entry takes the int and the box dies.
        // The loaded object is reconstructed by pointer kind on exit as well.
        let before = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 val BOX 0003
0005 > obj SLOAD #1 #0x1
0006 val BOX 0005
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0004 1:0006 ]
"
        );
        let after = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 nil NOP
0005 > obj SLOAD #1 #0x1
0006 nil NOP
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 1:0005 ]
"
        );
        check(&before, &after, 2);
    }

    #[test]
    fn removes_unused_pure_instructions_and_keeps_guards_and_snapshot_values() {
        let before = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 int ADD 0002 K004
0004 > int ADDOV 0002 K004
0005 i64 CONV 0002 int.i64
0006 flt CONV 0002 int.flt
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0006 ]
"
        );
        let after = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 nil NOP
0004 > int ADDOV 0002 K004
0005 nil NOP
0006 flt CONV 0002 int.flt
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0006 ]
"
        );
        check(&before, &after, 2);
    }

    #[test]
    fn keeps_operands_of_stores_and_removes_dead_chains() {
        let before = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x1
0003 ptr FREF 0002 cell.contents
0004 nil FSTORE 0003 K004
0005 ptr IREF 0002 #1
0006 flt ILOAD 0005
0007 val BOX 0006
"
        );
        let after = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x1
0003 ptr FREF 0002 cell.contents
0004 nil FSTORE 0003 K004
0005 nil NOP
0006 nil NOP
0007 nil NOP
"
        );
        check(&before, &after, 3);
    }

    #[test]
    fn unused_allocations_go_despite_their_guard() {
        let before = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > tuple NEWTUPLE #1
0003 > list NEWLIST #0
snap 1 ins 0004 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
"
        );
        let after = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 nil NOP
0003 > list NEWLIST #0
snap 1 ins 0004 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
"
        );
        check(&before, &after, 1);
    }

    #[test]
    fn an_allocation_a_use_keeps_stays() {
        // The instance of a class with a finalizer (`record::calls::class_call`).
        let before = format!(
            "{HEAD}k K006 obj KOBJ 0x1000
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj NEWOBJ K006 #0
0003 nil USE 0002
0004 > tuple NEWTUPLE #1
"
        );
        let after = format!(
            "{HEAD}k K006 obj KOBJ 0x1000
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj NEWOBJ K006 #0
0003 nil USE 0002
0004 nil NOP
"
        );
        check(&before, &after, 1);
    }

    #[test]
    fn chains_are_rebuilt() {
        let text = format!(
            "{HEAD}snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 int ADD 0002 K004
0004 int ADD 0003 K004
snap 1 ins 0005 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 ]
"
        );
        let mut buf = parse(&text).expect("parses");
        assert_eq!(dce(&mut buf), 1);
        assert_eq!(buf.chain(IrOp::ADD), IrRef(REF_BIAS + 3));
        assert_eq!(buf.ins(IrRef(REF_BIAS + 3)).prev, 0);
        let again = buf
            .cse(
                IrOp::ADD,
                crate::ir::IrType::INT,
                REF_BIAS + 2,
                buf.ins(IrRef(REF_BIAS + 3)).op2,
            )
            .expect("room");
        assert_eq!(again, IrRef(REF_BIAS + 3));
    }

    #[test]
    fn register_mode_is_left_alone() {
        let text = format!("{HEAD}0002 int ADD K004 K004\n");
        let mut buf = parse(&text).expect("parses");
        buf.sink_tags = true;
        assert_eq!(dce(&mut buf), 0);
        assert_eq!(buf.op(IrRef(REF_BIAS + 2)), IrOp::ADD);
    }
}
