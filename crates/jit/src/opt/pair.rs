//! Packing of square roots and divisions two at a time (ADR 0171, jit-ir.md §5.12).
//!
//! A divider serves one scalar `sqrtsd`/`divsd` at a time but both lanes of a `sqrtpd`/`divpd`
//! in about the same time, so straight-line float code with many independent square roots and
//! divisions (the pair interactions of an n-body step, once the loops over the pairs are
//! unrolled into one trace) runs as fast as its divider. This pass replaces two `FPMATH sqrt`
//! by one [`IrOp::FSQRT2`] and two `flt` `DIV` by one [`IrOp::FDIV2`], each followed by the
//! [`IrOp::FHI`] that yields the second result. The results stay scalar `flt` values: no
//! other pass, no snapshot and no spill slot ever holds a vector.
//!
//! Two operations `A` and `B` (`B` later, in the same part of the trace: the pre-roll or the
//! loop body) are paired at `A`'s position. What `B` computes from must be available there:
//! every operand of `B` is a constant, comes before `A`, or is computed by a *chain* of pure
//! float instructions between `A` and `B` whose own operands are of the same kinds; the chain
//! (at most [`MAX_CHAIN`] instructions) moves up in front of `A`. `B` must not depend on `A`,
//! and the two are at most [`MAX_SPAN`] instructions apart (the chain's values and `B`'s
//! result stay in registers that much longer).
//!
//! Nothing else moves, so every guard keeps its place, its snapshot and what that snapshot
//! restores. The values are the same bits: IEEE square root and division are correctly
//! rounded in every lane. The moved instructions and `B` now run before guards that used to
//! come first (a guard `x >= 0.0` before `sqrt(x)`, `y != 0.0` before `x / y`): they cannot
//! trap (floating-point exceptions are masked) and have no effect but their value, which
//! nothing reads before the guard has passed.

use crate::ir::ops::FPM_SQRT;
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS};

/// Most instructions a pairing moves in front of its first operation.
pub const MAX_CHAIN: usize = 24;

/// Most instructions between a pair's place and its second operation.
pub const MAX_SPAN: u16 = 640;

/// The operation a pair is made of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// `FPMATH x sqrt`.
    Sqrt,
    /// `DIV x y` on `flt`.
    Div,
}

/// The kind of pairable operation instruction `ins` is, if any.
fn kind(ins: IrIns) -> Option<Kind> {
    if ins.t.base() != IrType::FLT || ins.t.is_guard() {
        return None;
    }
    match ins.op() {
        IrOp::FPMATH if ins.op2 == FPM_SQRT => Some(Kind::Sqrt),
        IrOp::DIV => Some(Kind::Div),
        _ => None,
    }
}

/// Whether `ins` may move up in the trace: a float operation without a guard, whose only
/// effect is its value.
fn movable(ins: IrIns) -> bool {
    ins.t.base() == IrType::FLT
        && !ins.t.is_guard()
        && matches!(
            ins.op(),
            IrOp::ADD
                | IrOp::SUB
                | IrOp::MUL
                | IrOp::DIV
                | IrOp::NEG
                | IrOp::ABS
                | IrOp::MIN
                | IrOp::MAX
                | IrOp::FPMATH
                | IrOp::MULERR
        )
}

/// The instructions at or after `at` that the operations `roots` are computed by, in trace
/// order (the roots themselves excluded); `None` when one of them cannot move in front of
/// `at`, or one root depends on another.
fn chain(buf: &IrBuf, at: IrRef, roots: &[IrRef]) -> Option<Vec<IrRef>> {
    let mut chain: Vec<IrRef> = Vec::new();
    let mut work = roots.to_vec();
    while let Some(r) = work.pop() {
        let ins = buf.ins(r);
        let info = ins.op().info();
        for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            let operand = IrRef(operand);
            if mode != Operand::Ref || operand.0 < REF_BIAS || operand < at {
                continue;
            }
            if chain.contains(&operand) {
                continue;
            }
            if roots.contains(&operand) || chain.len() == MAX_CHAIN || !movable(buf.ins(operand)) {
                return None;
            }
            chain.push(operand);
            work.push(operand);
        }
    }
    chain.sort_unstable();
    Some(chain)
}

/// Replaces `a` and `b` (of kind `kind`, `a` first) by one paired operation in front of the
/// instruction `at` (at or before `a`), with the instructions `chain` in front of it; returns
/// the ref after the pair's last instruction.
fn apply(
    buf: &mut IrBuf,
    kind: Kind,
    at: IrRef,
    (a, b): (IrRef, IrRef),
    chain: &[IrRef],
) -> Option<IrRef> {
    /// What stands at a position of the new order.
    #[derive(Clone, Copy)]
    enum Slot {
        /// The old instruction of this index.
        Old(usize),
        /// The `CARG` of the dividends (false) or the divisors (true).
        Arg(bool),
        /// The paired operation.
        Pair,
        /// Its `FHI`.
        High,
    }
    let count = usize::from(buf.nins().0 - REF_BIAS);
    let index = |r: IrRef| usize::from(r.0 - REF_BIAS);
    let mut order: Vec<Slot> = Vec::with_capacity(count + 3);
    let mut map = vec![IrRef(0); count];
    let place = |order: &mut Vec<Slot>, slot: Slot| {
        order.push(slot);
        IrRef(REF_BIAS + (order.len() - 1) as u16)
    };
    for old in 0..count {
        let r = IrRef(REF_BIAS + old as u16);
        if r == at {
            for &moved in chain {
                map[index(moved)] = place(&mut order, Slot::Old(index(moved)));
            }
            if kind == Kind::Div {
                place(&mut order, Slot::Arg(false));
                place(&mut order, Slot::Arg(true));
            }
            map[index(a)] = place(&mut order, Slot::Pair);
            map[index(b)] = place(&mut order, Slot::High);
        }
        if r != a && r != b && !chain.contains(&r) {
            map[old] = place(&mut order, Slot::Old(old));
        }
    }
    let remap = |r: u16| {
        if r >= REF_BIAS {
            map[usize::from(r - REF_BIAS)].0
        } else {
            r
        }
    };
    let (first, second) = (buf.ins(a), buf.ins(b));
    let pair = map[index(a)];
    let insts: Vec<IrIns> = order
        .iter()
        .map(|&slot| match slot {
            Slot::Old(old) => {
                let ins = buf.ins(IrRef(REF_BIAS + old as u16));
                let info = ins.op().info();
                let operand =
                    |mode: Operand, r: u16| if mode == Operand::Ref { remap(r) } else { r };
                IrIns::new(
                    ins.op(),
                    ins.t,
                    operand(info.op1, ins.op1),
                    operand(info.op2, ins.op2),
                )
            }
            Slot::Arg(divisors) => {
                let (x, y) = if divisors {
                    (first.op2, second.op2)
                } else {
                    (first.op1, second.op1)
                };
                IrIns::new(IrOp::CARG, IrType::NIL, remap(x), remap(y))
            }
            Slot::Pair => match kind {
                Kind::Sqrt => {
                    IrIns::new(IrOp::FSQRT2, first.t, remap(first.op1), remap(second.op1))
                }
                Kind::Div => IrIns::new(IrOp::FDIV2, first.t, pair.0 - 2, pair.0 - 1),
            },
            Slot::High => IrIns::new(IrOp::FHI, second.t, pair.0, 0),
        })
        .collect();
    buf.reorder(insts, &map).ok()?;
    Some(IrRef(pair.0 + 2))
}

/// Pairs the operations of `kind` among the instructions `from..until` (one part of the
/// trace); returns the number of pairs and the part's new end.
///
/// The pairs gather behind the first one where they can (each with its chain in front of
/// it): the operations a divider must run one after the other then reach it together,
/// before the code that waits for their results fills the processor's scheduler.
fn pair_part(buf: &mut IrBuf, kind: Kind, from: IrRef, mut until: IrRef) -> (usize, IrRef) {
    let mut pairs = 0;
    // Where the next pair goes when it can move that far: behind the last one made.
    let mut gather: Option<IrRef> = None;
    let mut a = from;
    while a < until {
        if self::kind(buf.ins(a)) != Some(kind) {
            a = IrRef(a.0 + 1);
            continue;
        }
        let places = [gather.filter(|at| *at < a), Some(a)];
        // The nearest later operation that can join `a`, at the earliest place.
        let plan = (a.0 + 1..until.0).map(IrRef).find_map(|b| {
            if self::kind(buf.ins(b)) != Some(kind) {
                return None;
            }
            places.iter().flatten().find_map(|&at| {
                if b.0 - at.0 > MAX_SPAN {
                    return None;
                }
                let roots: &[IrRef] = if at == a { &[b] } else { &[a, b] };
                // (In place, `b` must not depend on `a` either.)
                let chain = chain(buf, at, roots)?;
                (!chain.contains(&a)).then_some((at, b, chain))
            })
        });
        let before = buf.nins();
        match plan.and_then(|(at, b, chain)| apply(buf, kind, at, (a, b), &chain)) {
            Some(next) => {
                pairs += 1;
                until = IrRef(until.0 + (buf.nins().0 - before.0));
                gather = Some(next);
                // Every operation left of this kind comes after the pair.
                a = next;
            }
            None => a = IrRef(a.0 + 1),
        }
    }
    (pairs, until)
}

/// Pairs the square roots and the divisions of the trace (module docs); returns the number
/// of pairs made. Does nothing once the buffer is in register mode (after sinking).
pub fn pair(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    let mut pairs = 0;
    // The parts: the pre-roll up to `LOOP`, the body up to its `PHI`s; all of a trace without
    // a loop.
    let mut from = IrRef::FIRST;
    loop {
        let stop = |r: &IrRef| matches!(buf.op(*r), IrOp::LOOP | IrOp::PHI);
        let mut until = (from.0..buf.nins().0)
            .map(IrRef)
            .find(stop)
            .unwrap_or_else(|| buf.nins());
        for kind in [Kind::Sqrt, Kind::Div] {
            let (made, end) = pair_part(buf, kind, from, until);
            pairs += made;
            until = end;
        }
        if until >= buf.nins() || buf.op(until) != IrOp::LOOP {
            return pairs;
        }
        from = IrRef(until.0 + 1);
    }
}

#[cfg(test)]
mod tests;
