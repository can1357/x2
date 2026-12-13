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

use crate::ir::ops::{FPM_SQRT, XLOAD_VOLATILE, conv_guard};
use crate::ir::{Field, IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS};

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

/// Whether `ins` may move down behind a pair ([`across`]): a float operation without a guard,
/// whose only effect is its value.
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

/// Whether `ins` may move up in front of an earlier operation: a pure, unguarded float
/// operation, total unguarded conversion, or pure wrapping integer operation whose only
/// effect is its value.
fn movable_up(ins: IrIns) -> bool {
    if ins.t.is_guard() {
        return false;
    }
    if movable(ins) {
        return true;
    }
    if ins.op() == IrOp::CONV {
        return conv_guard(ins.op2) == Some(false);
    }
    match ins.t.base() {
        IrType::INT => matches!(
            ins.op(),
            IrOp::ADD
                | IrOp::SUB
                | IrOp::MUL
                | IrOp::BAND
                | IrOp::BOR
                | IrOp::BXOR
                | IrOp::BNOT
                | IrOp::BSHL
                | IrOp::BSHR
                | IrOp::BSAR
                | IrOp::MIN
                | IrOp::MAX
        ),
        IrType::I64 | IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8 => matches!(
            ins.op(),
            IrOp::ADD
                | IrOp::SUB
                | IrOp::MUL
                | IrOp::NEG
                | IrOp::BAND
                | IrOp::BOR
                | IrOp::BXOR
                | IrOp::BNOT
                | IrOp::BSHL
                | IrOp::BSHR
                | IrOp::BSAR
                | IrOp::MIN
                | IrOp::MAX
        ),
        IrType::PTR => matches!(
            ins.op(),
            IrOp::AREF | IrOp::FREF | IrOp::IREF | IrOp::ADD | IrOp::SUB
        ),
        _ => false,
    }
}

/// Whether an unguarded, non-volatile memory load at `r` may move up to `at`: nothing in
/// `at..r` is a guard, a side effect, or a call point, so every check protecting `r` already
/// holds at `at` and memory is unchanged in between.
fn movable_load_up(buf: &IrBuf, at: IrRef, r: IrRef) -> bool {
    let ins = buf.ins(r);
    if ins.t.is_guard() || ins.t.is_phi() {
        return false;
    }
    let ok = match ins.op() {
        IrOp::XLOAD => ins.op2 & XLOAD_VOLATILE == 0,
        IrOp::ALOAD | IrOp::ILOAD => true,
        IrOp::FLOAD => !matches!(
            Field::from_u16(ins.op2),
            None | Some(Field::ThPoll | Field::HdrGc)
        ),
        _ => false,
    };
    ok && (at.0..r.0).all(|k| {
        let mid = buf.ins(IrRef(k));
        !mid.t.is_guard() && !mid.op().info().side_effect() && !mid.op().is_call_point()
    })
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
            if !movable_up(dep) && !movable_load_up(buf, at, operand) {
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

/// What stands at a position of the reordered tail.
#[derive(Clone, Copy)]
enum Slot {
    /// The old instruction of this index (relative to `REF_BIAS`).
    Old(usize),
    /// The `CARG` of the dividends (false) or the divisors (true).
    Arg(bool),
    /// The paired operation.
    Pair,
    /// Its `FHI`.
    High,
}

/// Composed ref remapping and scratch storage reused across pairs of one [`pair`] pass.
///
/// Each pair rewrites only the tail from `at.min(a)` onward and updates `snap.ins`, while
/// snapshot maps, range/counter bounds and opcode chains wait until `across::plan` needs
/// them or the pass finishes.
#[derive(Default)]
pub(super) struct Batch {
    total_map: Vec<IrRef>,
    dirty_chains: bool,
    order: Vec<Slot>,
    step_map: Vec<IrRef>,
    tail: Vec<IrIns>,
    after: Vec<u16>,
    starts: Vec<IrRef>,
}

impl Batch {
    fn flush_metadata(&mut self, buf: &mut IrBuf) {
        if !self.total_map.is_empty() {
            buf.remap_metadata(&self.total_map);
            self.total_map.clear();
        }
    }

    fn finish(&mut self, buf: &mut IrBuf) {
        self.flush_metadata(buf);
        if self.dirty_chains {
            buf.rebuild_chains();
            self.dirty_chains = false;
        }
    }
}

/// Replaces `a` and `b` (of kind `kind`, `a` first) by one paired operation in front of the
/// instruction `at`, with the instructions `chain` in front of it and `trailing` behind it;
/// returns the ref after the last instruction placed there. `at` is at or before `a`, or it
/// is `b` when `a` and `trailing` move down ([`across`]).
fn apply(
    buf: &mut IrBuf,
    batch: &mut Batch,
    kind: Kind,
    at: IrRef,
    (a, b): (IrRef, IrRef),
    chain: &[IrRef],
    trailing: &[IrRef],
) -> Option<IrRef> {
    let count = usize::from(buf.nins().0 - REF_BIAS);
    let added = if kind == Kind::Div { 2 } else { 0 };
    if count + added > 0x7fff {
        return None;
    }
    let lo = at.min(a);
    let start = usize::from(lo.0 - REF_BIAS);
    let tail_count = count - start;
    let index = |r: IrRef| usize::from(r.0 - REF_BIAS);
    let tail_index = |r: IrRef| usize::from(r.0 - lo.0);
    debug_assert!(chain.windows(2).all(|w| w[0] < w[1]));
    debug_assert!(trailing.windows(2).all(|w| w[0] < w[1]));
    debug_assert!(chain.iter().all(|&r| r >= lo) && trailing.iter().all(|&r| r >= lo));

    batch.order.clear();
    batch.order.reserve(tail_count + added);
    batch.step_map.clear();
    batch.step_map.resize(tail_count, IrRef(0));
    let place = |order: &mut Vec<Slot>, slot: Slot| {
        order.push(slot);
        IrRef(lo.0 + (order.len() - 1) as u16)
    };
    let mut ci = 0;
    let mut ti = 0;
    for old in start..count {
        let r = IrRef(REF_BIAS + old as u16);
        if r == at {
            for &moved in chain {
                batch.step_map[tail_index(moved)] =
                    place(&mut batch.order, Slot::Old(index(moved)));
            }
            if kind == Kind::Div {
                place(&mut batch.order, Slot::Arg(false));
                place(&mut batch.order, Slot::Arg(true));
            }
            batch.step_map[tail_index(a)] = place(&mut batch.order, Slot::Pair);
            batch.step_map[tail_index(b)] = place(&mut batch.order, Slot::High);
            for &moved in trailing {
                batch.step_map[tail_index(moved)] =
                    place(&mut batch.order, Slot::Old(index(moved)));
            }
        }
        while ci < chain.len() && chain[ci] < r {
            ci += 1;
        }
        let in_chain = ci < chain.len() && chain[ci] == r;
        while ti < trailing.len() && trailing[ti] < r {
            ti += 1;
        }
        let in_trailing = ti < trailing.len() && trailing[ti] == r;
        if r != a && r != b && !in_chain && !in_trailing {
            batch.step_map[old - start] = place(&mut batch.order, Slot::Old(old));
        }
    }
    // `IrBuf::reorder` starts each snapshot behind everything that came before it, which an
    // instruction moved down would drag along. When `a` moves down, a snapshot starts at the
    // first instruction at or after its old start that stayed (the group for `b`).
    let pair = batch.step_map[tail_index(a)];
    let explicit = if at > a {
        // The `CARG`s of a division pair stand in front of it.
        let group = IrRef(pair.0 - if kind == Kind::Div { 2 } else { 0 });
        let end_ref = IrRef(lo.0 + batch.order.len() as u16);
        let stayed = |r: IrRef| r != a && r != b && trailing.binary_search(&r).is_err();
        batch.starts.clear();
        batch.starts.extend(buf.snaps().iter().map(|snap| {
            if snap.ins < lo {
                snap.ins
            } else {
                (snap.ins.0..buf.nins().0)
                    .map(IrRef)
                    .find(|&r| r == b || stayed(r))
                    .map_or(end_ref, |r| {
                        if r == b {
                            group
                        } else {
                            batch.step_map[tail_index(r)]
                        }
                    })
            }
        }));
        true
    } else {
        false
    };
    let (first, second) = (buf.ins(a), buf.ins(b));
    let step_map = &batch.step_map;
    let remap = |r: u16| {
        if r >= lo.0 {
            step_map[usize::from(r - lo.0)].0
        } else {
            r
        }
    };
    batch.tail.clear();
    batch.tail.reserve(batch.order.len());
    for &slot in &batch.order {
        let ins = match slot {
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
        };
        batch.tail.push(ins);
    }
    if batch.total_map.is_empty() {
        batch
            .total_map
            .extend((0..count).map(|i| IrRef(REF_BIAS + i as u16)));
    }
    let explicit_starts = explicit.then_some(batch.starts.as_slice());
    buf.replace_tail_and_snap_ins(
        start,
        &batch.tail,
        &batch.step_map,
        explicit_starts,
        &mut batch.after,
    )
    .ok()?;
    for r in &mut batch.total_map {
        if r.0 >= lo.0 {
            *r = batch.step_map[usize::from(r.0 - lo.0)];
        }
    }
    batch.dirty_chains = true;
    Some(IrRef(pair.0 + 2 + trailing.len() as u16))
}

/// Pairs the operations of `kind` among the instructions `from..until` (one part of the
/// trace); returns the number of pairs and the part's new end.
///
/// The pairs gather behind the first one where they can (each with its chain in front of
/// it): the operations a divider must run one after the other then reach it together,
/// before the code that waits for their results fills the processor's scheduler.
fn pair_part(
    buf: &mut IrBuf,
    batch: &mut Batch,
    kind: Kind,
    from: IrRef,
    mut until: IrRef,
    has_sqrt: bool,
    across_guards: bool,
) -> (usize, IrRef) {
    let mut pairs = 0;
    // Where the next pair goes when it can move that far: behind the last one made.
    let mut gather: Option<IrRef> = None;
    let pipeline = kind == Kind::Div && has_sqrt;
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
            Some((at, b)) => apply(buf, batch, kind, at, (a, b), &moved, &[]),
            None if across_guards => {
                batch.flush_metadata(buf);
                across::plan(buf, kind, a, until)
                    .and_then(|plan| across::apply(buf, batch, kind, a, plan))
            }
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
    let mut batch = Batch::default();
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
        let (sqrt_made, end) =
            pair_part(buf, &mut batch, Kind::Sqrt, from, until, false, across_guards);
        pairs += sqrt_made;
        until = end;
        let has_sqrt = sqrt_made > 0
            || (from.0..buf.nins().0)
                .rev()
                .any(|r| buf.op(IrRef(r)) == IrOp::FSQRT2);
        let (div_made, end) = pair_part(
            buf,
            &mut batch,
            Kind::Div,
            from,
            until,
            has_sqrt,
            across_guards,
        );
        pairs += div_made;
        until = end;
        if until >= buf.nins() || buf.op(until) != IrOp::LOOP {
            batch.finish(buf);
            return pairs;
        }
        from = IrRef(until.0 + 1);
    }
}

#[cfg(test)]
mod tests;
