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
//! loop body) are paired at `A`'s position or gathered earlier. Their operands must be
//! available there: each is a constant, comes before the pair's position, or is computed
//! by a *chain* of pure float instructions whose operands are available in turn. The chain
//! (at most [`MAX_CHAIN`] instructions) moves up in front of `A`. `B` must not depend on `A`,
//! and the two are at most [`MAX_SPAN`] instructions apart (the chain's values and `B`'s
//! result stay in registers that much longer).
//!
//! When `B`'s operands cannot move up (they are loaded or computed behind a guard, as in the
//! next copy of a strip-unrolled loop body), `A` moves down to `B` instead, with the float
//! operations between them that read it ([`across`]): the guards between them then exit
//! through `A`'s snapshot, replaying from before `A` with nothing committed.
//!
//! Otherwise nothing else moves, so every guard keeps its place, its snapshot and what that snapshot
//! restores. The values are the same bits: IEEE square root and division are correctly
//! rounded in every lane. The moved instructions and `B` now run before guards that used to
//! come first (a guard `x >= 0.0` before `sqrt(x)`, `y != 0.0` before `x / y`): they cannot
//! trap (floating-point exceptions are masked) and have no effect but their value, which
//! nothing reads before the guard has passed.

mod across;

use crate::ir::ops::FPM_SQRT;
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS};

/// Whether pairs may also form across guards ([`across`]). Apple's cores divide a scalar
/// `f64` per cycle, so there packing two quotients only adds lane moves to a loop that the
/// sequential sum or the issue width bounds (measured on an M4: 0.51–0.55 ns per iteration of
/// a reduction `t += u[j] / d(j)` scalar, 0.59–0.62 ns paired). Other processors run a
/// scalar `divsd`/`fdiv` every 4–7 cycles and both lanes of `divpd`/`fdiv .2d` in the same
/// time.
pub const ACROSS_GUARDS: bool = !cfg!(all(target_arch = "aarch64", target_vendor = "apple"));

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

/// The instructions at or after `floor` that the operations `roots` are computed by, in
/// trace order (the roots themselves excluded), collected into `moved`. Returns the placement
/// or `None` when an instruction cannot move or one root depends on another. When `after_sqrt`
/// a packed root in the chain raises the placement to just after both lanes are available.
fn chain(
    buf: &IrBuf,
    floor: IrRef,
    roots: &[IrRef],
    after_sqrt: bool,
    moved: &mut Vec<IrRef>,
) -> Option<IrRef> {
    moved.clear();
    let mut at = floor;
    let mut pinned = IrRef::NONE_OPERAND;
    let mut i = 0;
    while i < roots.len() + moved.len() {
        let r = if i < roots.len() {
            roots[i]
        } else {
            moved[i - roots.len()]
        };
        i += 1;
        if r < at {
            continue;
        }
        let ins = buf.ins(r);
        let info = ins.op().info();
        for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            let operand = IrRef(operand);
            if mode != Operand::Ref || operand < at {
                continue;
            }
            if roots.contains(&operand) {
                return None;
            }
            let dep = buf.ins(operand);
            if after_sqrt {
                // A packed producer stays put. Its lanes become available together after
                // FHI. Schedule its consumer there rather than after all subsequent roots.
                let end = match dep.op() {
                    IrOp::FSQRT2 => Some(IrRef(operand.0 + 2)),
                    IrOp::FHI if buf.op(dep.ref1()) == IrOp::FSQRT2 => Some(IrRef(operand.0 + 1)),
                    _ => None,
                };
                if let Some(end) = end {
                    if end > roots[0] {
                        return None;
                    }
                    at = end;
                    continue;
                }
            }
            if !movable(dep) {
                if !after_sqrt || operand >= roots[0] {
                    return None;
                }
                // A later producer may raise `at` past this load. Never move the load.
                pinned = pinned.max(operand);
            } else if !moved.contains(&operand) {
                if moved.len() == MAX_CHAIN {
                    return None;
                }
                moved.push(operand);
            }
        }
    }
    if pinned >= at {
        return None;
    }
    if at != floor {
        moved.retain(|&r| r >= at);
    }
    moved.sort_unstable();
    Some(at)
}

/// Replaces `a` and `b` (of kind `kind`, `a` first) by one paired operation in front of the
/// instruction `at`, with the instructions `chain` in front of it and `trailing` behind it;
/// returns the ref after the last instruction placed there. `at` is at or before `a`, or it
/// is `b` when `a` and `trailing` move down ([`across`]).
fn apply(
    buf: &mut IrBuf,
    kind: Kind,
    at: IrRef,
    (a, b): (IrRef, IrRef),
    chain: &[IrRef],
    trailing: &[IrRef],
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
            for &moved in trailing {
                map[index(moved)] = place(&mut order, Slot::Old(index(moved)));
            }
        }
        if r != a && r != b && !chain.contains(&r) && !trailing.contains(&r) {
            map[old] = place(&mut order, Slot::Old(old));
        }
    }
    // `IrBuf::reorder` starts each snapshot behind everything that came before it, which an
    // instruction moved down would drag along. When `a` moves down, a snapshot starts at the
    // first instruction at or after its old start that stayed (the group for `b`).
    let starts: Vec<IrRef> = if at > a {
        // The `CARG`s of a division pair stand in front of it.
        let group = IrRef(map[index(a)].0 - if kind == Kind::Div { 2 } else { 0 });
        let stayed = |r: IrRef| r != a && r != b && !trailing.contains(&r);
        buf.snaps()
            .iter()
            .map(|snap| {
                (snap.ins.0..buf.nins().0)
                    .map(IrRef)
                    .find(|&r| r == b || stayed(r))
                    .map_or(IrRef(REF_BIAS + order.len() as u16), |r| if r == b { group } else { map[index(r)] })
            })
            .collect()
    } else {
        Vec::new()
    };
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
    for (n, start) in starts.into_iter().enumerate() {
        if let Some(snap) = buf.snap_mut(n as u32) {
            snap.ins = start;
        }
    }
    Some(IrRef(pair.0 + 2 + trailing.len() as u16))
}

/// Pairs the operations of `kind` among the instructions `from..until` (one part of the
/// trace); returns the number of pairs and the part's new end.
///
/// The pairs gather behind the first one where they can (each with its chain in front of
/// it): the operations a divider must run one after the other then reach it together,
/// before the code that waits for their results fills the processor's scheduler.
fn pair_part(buf: &mut IrBuf, kind: Kind, from: IrRef, mut until: IrRef, across_guards: bool) -> (usize, IrRef) {
    let mut pairs = 0;
    // Where the next pair goes when it can move that far: behind the last one made.
    let mut gather: Option<IrRef> = None;
    let pipeline = kind == Kind::Div && buf.chain(IrOp::FSQRT2) >= from;
    let mut moved = Vec::new();
    let mut a = from;
    while a < until {
        if self::kind(buf.ins(a)) != Some(kind) {
            a = IrRef(a.0 + 1);
            continue;
        }
        let end = until.0.min(a.0.saturating_add(MAX_SPAN + 1));
        let plan = (a.0 + 1..end).map(IrRef).find_map(|b| {
            if self::kind(buf.ins(b)) != Some(kind) {
                return None;
            }
            // Keep divider work early, but don't keep two square roots and their inputs
            // alive across later independent pairs when their quotient can already issue.
            let floor = gather
                .unwrap_or(from)
                .max(IrRef(b.0.saturating_sub(MAX_SPAN)));
            if floor < a
                && (pipeline || gather == Some(floor))
                && let Some(at) = chain(buf, floor, &[a, b], pipeline, &mut moved)
                && (at != floor || gather == Some(at))
            {
                return Some((at, b));
            }
            chain(buf, a, &[a, b], false, &mut moved).map(|at| (at, b))
        });
        let before = buf.nins();
        let made = match plan {
            Some((at, b)) => apply(buf, kind, at, (a, b), &moved, &[]),
            None if across_guards => across::plan(buf, kind, a, until)
                .and_then(|plan| across::apply(buf, kind, a, plan)),
            None => None,
        };
        match made {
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
    pair_with(buf, ACROSS_GUARDS)
}

/// [`pair`], pairing across guards when `across_guards`.
fn pair_with(buf: &mut IrBuf, across_guards: bool) -> usize {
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
            let (made, end) = pair_part(buf, kind, from, until, across_guards);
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
