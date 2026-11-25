//! Predicate checked integer arithmetic in a counted loop at its endpoints. The pre-roll
//! has already executed; a failed predicate resumes the loop header, not an inlined frame
//! or a bytecode whose operands have not yet been computed.

use super::{Bound, bounds_of, kint};
use crate::ir::ops::conv_mode;
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, Operand};

/// Keep speculative work and common-subexpression lookup bounded. The endpoints of unrolled
/// copies are identical, so the usual cost is independent of the unroll factor.
const MAX_HEADER: usize = 48;

struct Header {
    at: IrRef,
    code: Vec<IrIns>,
}

impl Header {
    fn emit(&mut self, op: IrOp, ty: IrType, a: IrRef, b: u16) -> Option<IrRef> {
        let ins = IrIns::new(op, ty, a.0, b);
        let i = match self.code.iter().position(|old| *old == ins) {
            Some(i) => i,
            None if self.code.len() < MAX_HEADER => {
                self.code.push(ins);
                self.code.len() - 1
            }
            None => return None,
        };
        self.at.0.checked_add(i as u16).map(IrRef)
    }
}

/// A unit-stride recurrence `start -> ... -> back`, with a strict upper bound before each
/// increment. This proves monotonicity even for plain (wrapping) ADD: its input is less
/// than an immediate integer, hence at most INT_MAX - 1.
fn recurrence(
    buf: &IrBuf,
    lp: IrRef,
    start: IrRef,
    back: IrRef,
    bounds: &[Bound],
) -> Option<(IrRef, Vec<IrRef>)> {
    let strict_at = |x, lo, hi, n| {
        bounds.iter().any(|b| {
            b.x == x && b.n == n && b.upper && b.strict && b.at > lo && b.at < hi
        })
    };
    let n = bounds.iter().find_map(|b| {
        (b.x == start && b.upper && b.strict && b.at < lp && b.n < lp
            && !buf.ty(b.n).is_phi() && buf.ty(b.n).base() == IrType::INT
            && strict_at(back, back, buf.nins(), b.n)).then_some(b.n)
    })?;
    let mut steps = Vec::new();
    let mut cur = back;
    while cur != start {
        if cur <= lp || steps.len() >= MAX_HEADER {
            return None;
        }
        let ins = buf.ins(cur);
        if !matches!(ins.op(), IrOp::ADD | IrOp::ADDOV) {
            return None;
        }
        let prev = if kint(buf, ins.ref2()) == Some(1) {
            ins.ref1()
        } else if kint(buf, ins.ref1()) == Some(1) {
            ins.ref2()
        } else {
            return None;
        };
        if prev != start && !strict_at(prev, lp, cur, n) {
            return None;
        }
        steps.push(cur);
        cur = prev;
    }
    (!steps.is_empty()).then_some((n, steps))
}

type Range = [IrRef; 2];

fn operand(buf: &IrBuf, lp: IrRef, ranges: &[Option<Range>], r: IrRef) -> Option<Range> {
    if r < lp && !buf.ty(r).is_phi() {
        Some([r; 2])
    } else {
        ranges[usize::from(r.ins_number())]
    }
}

/// An integer derived from a zero-extended uint32, possibly shifted logically. The shift
/// and truncation themselves stay in place; this is only a conservative bound on their result.
fn from_uint32(buf: &IrBuf, r: IrRef) -> bool {
    let ins = buf.ins(r);
    if ins.op() != IrOp::CONV || ins.op2 != conv_mode(IrType::I64, IrType::INT) {
        return false;
    }
    let mut raw = ins.ref1();
    if buf.op(raw) == IrOp::BSHR {
        raw = buf.ins(raw).ref1();
    }
    let src = buf.ins(raw);
    // A PHI left operand in the pre-roll need not retain its defining width in the body.
    !buf.ty(ins.ref1()).is_phi() && !src.t.is_phi() && src.op() == IrOp::CONV
        && src.op2 == conv_mode(IrType::U32, IrType::I64)
}

fn apply(buf: &mut IrBuf, header: Header, replacements: &[(IrRef, IrOp)]) -> Option<usize> {
    let extra = u16::try_from(header.code.len()).ok()?;
    buf.nins().0.checked_add(extra)?;
    let move_ref = |r: u16| if r < header.at.0 { r } else { r + extra };
    let mut map = Vec::with_capacity(usize::from(buf.nins().ins_number()));
    let mut code = Vec::with_capacity(usize::from(buf.nins().ins_number()) + usize::from(extra));
    let mut next = replacements.iter().peekable();
    for r in buf.inst_refs() {
        if r == header.at {
            code.extend_from_slice(&header.code);
        }
        map.push(IrRef(move_ref(r.0)));
        let mut ins = buf.ins(r);
        let info = ins.op().info();
        if info.op1 == Operand::Ref {
            ins.op1 = move_ref(ins.op1);
        }
        if info.op2 == Operand::Ref {
            ins.op2 = move_ref(ins.op2);
        }
        if let Some(&&(old, new)) = next.peek() && r == old {
            next.next();
            ins = if new == IrOp::NOP {
                IrIns::new(new, IrType::NIL, 0, 0)
            } else {
                IrIns::new(new, ins.t.without(IrType::GUARD), ins.op1, ins.op2)
            };
        }
        code.push(ins);
    }
    // The endpoint guards execute before the PHI register shuffle. Keep their
    // exit separate from LOOP's, even though both restore the same guest slots.
    let snap = buf.snapshot_at(header.at)?;
    buf.duplicate_snapshot(snap).ok()?;
    // The checked instruction count above guarantees that the reordered code fits.
    buf.reorder(code, &map).ok()?;
    buf.snap_mut(snap + 1)?.ins = IrRef(move_ref(header.at.0));
    Some(replacements.len())
}

fn predicate(
    buf: &mut IrBuf,
    lp: IrRef,
    start: IrRef,
    n: IrRef,
    steps: &[IrRef],
) -> Option<usize> {
    let zero = buf.kint(0).ok()?;
    let one = buf.kint(1).ok()?;
    let mut header = Header { at: lp, code: Vec::new() };
    // start < n, so subtracting one cannot overflow.
    let last = header.emit(IrOp::SUB, IrType::INT, n, one.0)?;
    let mut ranges = vec![None; usize::from(buf.nins().ins_number())];
    ranges[usize::from(start.ins_number())] = Some([start, last]);
    let mut replacements = Vec::new();
    let mut product = false;
    for raw in lp.0 + 1..buf.nins().0 {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        if let Some(bounds) = bounds_of(buf, r)
            && let Some(b) = bounds.iter().find(|b| b.upper && b.strict && b.n == n && steps.contains(&b.x))
        {
            // After this guard the unrolled induction variable is in the very same interval.
            ranges[usize::from(b.x.ins_number())] = Some([start, last]);
        } else if ins.op() == IrOp::ABC && ins.ref1() < lp && !buf.ty(ins.ref1()).is_phi() {
            let idx = buf.ins(ins.ref2());
            if ins.ref2() > lp && idx.op() == IrOp::CONV && idx.op2 == conv_mode(IrType::INT, IrType::I64)
                && operand(buf, lp, &ranges, idx.ref1()) == Some([start, last])
            {
                header.emit(IrOp::GE, IrType::NIL.guarded(), start, zero.0)?;
                let end = header.emit(IrOp::CONV, IrType::I64, n, conv_mode(IrType::INT, IrType::I64))?;
                header.emit(IrOp::ULE, IrType::NIL.guarded(), end, ins.op1)?;
                replacements.push((r, IrOp::NOP));
            }
        } else if from_uint32(buf, r) {
            ranges[usize::from(r.ins_number())] = Some([zero, buf.kint(i64::from(u32::MAX)).ok()?]);
        } else if ins.t.base() == IrType::INT && ins.t.is_guard()
            && matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV)
            && !steps.contains(&r)
        {
            let Some([al, ah]) = operand(buf, lp, &ranges, ins.ref1()) else { continue };
            let Some([bl, bh]) = operand(buf, lp, &ranges, ins.ref2()) else { continue };
            if al == ah && bl == bh { continue; }
            let mut check = |a, b: IrRef| header.emit(ins.op(), IrType::INT.guarded(), a, b.0);
            let op = match ins.op() {
                IrOp::MULOV => {
                    // A bilinear function achieves both extrema at corners, for either sign.
                    // Don't propagate one corner as the product bound or assume nonzero.
                    for a in [al, ah] {
                        for b in [bl, bh] {
                            check(a, b)?;
                        }
                    }
                    product = true;
                    IrOp::MUL
                }
                op => {
                    let (lo, hi, plain) = if op == IrOp::ADDOV {
                        (check(al, bl)?, check(ah, bh)?, IrOp::ADD)
                    } else {
                        (check(al, bh)?, check(ah, bl)?, IrOp::SUB)
                    };
                    ranges[usize::from(r.ins_number())] = Some([lo, hi]);
                    plain
                }
            };
            replacements.push((r, op));
        }
    }
    if !product {
        return None;
    }
    apply(buf, header, &replacements)
}

/// Gate versioning on eliminating a checked product, not merely cheap compare/branches.
/// A pre-header predicate may exit early, but cannot expose an unchecked Number or change
/// the sign of a zero (the original zero/sign guards remain).
pub(super) fn run(buf: &mut IrBuf, lp: IrRef, bounds: &[Bound], phis: &[(IrRef, IrRef)]) -> usize {
    if buf.chain(IrOp::MULOV) <= lp
        || phis.iter().any(|&(left, _)| !buf.ty(left).is_phi())
        || !buf.snapshot_at(lp).is_some_and(|s| {
            let snap = buf.snaps()[s as usize];
            snap.ins == lp && snap.depth == 0 && !snap.is_sync()
        })
    {
        return 0;
    }
    for &(start, back) in phis {
        if buf.ty(start).base() == IrType::INT
            && let Some((n, steps)) = recurrence(buf, lp, start, back, bounds)
            && let Some(count) = predicate(buf, lp, start, n, &steps)
        {
            return count;
        }
    }
    0
}
