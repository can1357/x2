//! Last real uses (jit-ir.md §11.3): for every instruction, the last instruction that reads its
//! value as an operand.
//!
//! Past that point only snapshots need the value, so a register
//! allocator may keep it in a spill slot and never reload it for the code that follows.

use crate::ir::{IrBuf, IrOp, IrRef, Operand, REF_BIAS};

/// `last[r - REF_BIAS]`: the last instruction that reads `r` as an operand, or `r` itself.
///
/// A `CARG` stands for the call it feeds, a `PHI` reads both operands at the loop's back
/// edge; `r` itself when no instruction reads it (its uses, if any, are snapshot entries).
pub fn last_real_uses(buf: &IrBuf) -> Vec<IrRef> {
    let count = usize::from(buf.nins().0 - REF_BIAS);
    let mut last: Vec<IrRef> = (REF_BIAS..buf.nins().0).map(IrRef).collect();
    // Backwards: a `CARG`'s own last use (its call, later in the trace) is known when it is
    // reached.
    for index in (0..count).rev() {
        let user = IrRef(REF_BIAS + index as u16);
        let ins = buf.ins(user);
        if ins.op() == IrOp::NOP {
            continue;
        }
        let at = if ins.op() == IrOp::CARG {
            last[index]
        } else {
            user
        };
        let info = ins.op().info();
        for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            if mode != Operand::Ref || operand < REF_BIAS || operand >= buf.nins().0 {
                continue;
            }
            let slot = &mut last[usize::from(operand - REF_BIAS)];
            if at > *slot {
                *slot = at;
            }
        }
    }
    last
}

/// The instructions whose value some snapshot after their last real use still holds: the
/// values a loop keeps alive only for its exits, with that last use.
pub fn snapshot_only(buf: &IrBuf) -> Vec<(IrRef, IrRef)> {
    let last = last_real_uses(buf);
    let mut out: Vec<(IrRef, IrRef)> = Vec::new();
    for n in 0..buf.snaps().len() {
        let snap = buf.snaps()[n];
        for entry in buf.snap_entries(n as u32) {
            let r = entry.value();
            if r.is_const() || r.0 < REF_BIAS || r >= buf.nins() || entry.is_frame() {
                continue;
            }
            let until = last[usize::from(r.0 - REF_BIAS)];
            if snap.ins > until && !out.iter().any(|(value, _)| *value == r) {
                out.push((r, until));
            }
        }
    }
    out.sort_unstable();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::parse::parse;

    #[test]
    fn last_uses_follow_calls_and_snapshot_only_values_are_listed() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 > int ADDOV 0003 K004
snap 1 ins 0005 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 1:0004 ]
0005 > nil GT 0004 K004
snap 2 ins 0006 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 1:0004 ]
";
        let buf = parse(text).expect("parses");
        let last = last_real_uses(&buf);
        let at = |n: u16| last[usize::from(n)];
        // `SLOAD` 0002 is last read by 0003, `ADDOV` 0003 by 0004, 0004 by the guard 0005.
        assert_eq!(at(2), IrRef(REF_BIAS + 3));
        assert_eq!(at(3), IrRef(REF_BIAS + 4));
        assert_eq!(at(4), IrRef(REF_BIAS + 5));
        // 0002 is held by both snapshots after 0003; 0004 by the snapshot at 0006 after 0005.
        assert_eq!(
            snapshot_only(&buf),
            vec![
                (IrRef(REF_BIAS + 2), IrRef(REF_BIAS + 3)),
                (IrRef(REF_BIAS + 4), IrRef(REF_BIAS + 5)),
            ]
        );
    }
}
