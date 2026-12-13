//! Overflow-check narrowing (after LuaJIT's induction-variable narrowing, jit-study.md §1.6).
//!
//! An `ADDOV`/`SUBOV`/`MULOV` whose result provably stays in the immediate int range becomes a
//! plain `ADD`/`SUB`/`MUL`. A forward pass tracks intervals through bounded integer operations
//! and signed guards against constants. It also makes `NEG`/`ABS` unchecked when the input
//! cannot be `INT_MIN`.
//!
//! For a constant delta, a guard on `x` against an int bound `n` can also prove safety if it
//! holds whenever the instruction runs: `x < n` gives `x + 1 <= n <= INT_MAX` (and `x + k` for
//! a constant `n` with `n - 1 + k <= INT_MAX`); `x <= n` needs a constant `n`; `x > n` and
//! `x >= n` bound subtractions the same way. A guard holds at the instruction when it comes
//! earlier in the same part of the trace (pre-roll or loop body), or in the pre-roll on values
//! the loop does not change. For a loop-carried `x` (`PHI x, y`) used in the body, it must hold
//! for `x` in the pre-roll and for `y` in the body, against the same loop-invariant bound,
//! since `x` at the start of each iteration is one of those two.
//!
//! A counter without a guard of its own (`s += 1` beside `i += 1` under `while i < n`) is
//! bounded through the guarded one ([`bound_counters`], jit-ir.md §11.5).

use abi::Value;

mod predicate;

use crate::ir::ops::{conv_dst, conv_mode, conv_src};
use crate::ir::types::int_raw;
use crate::ir::{CounterBound, Field, IrBuf, IrError, IrOp, IrRef, IrType, REF_BIAS, SnapEntry};
use crate::opt::mem;

/// A guard `x < n` (`strict`) or `x <= n` for an upper bound, or `x > n` / `x >= n` for a
/// lower bound.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Bound {
    /// The guard.
    at: IrRef,
    /// The bounded value.
    x: IrRef,
    /// The bound.
    n: IrRef,
    /// True for `<`/`>`, false for `<=`/`>=`.
    strict: bool,
    /// True for an upper bound.
    upper: bool,
}

/// The bounds a signed integer guard establishes (one upper and one lower).
fn bounds_of(buf: &IrBuf, at: IrRef) -> Option<[Bound; 2]> {
    let ins = buf.ins(at);
    let (a, b) = (ins.ref1(), ins.ref2());
    let (low, high, strict) = match ins.op() {
        IrOp::LT => (a, b, true),
        IrOp::LE => (a, b, false),
        IrOp::GT => (b, a, true),
        IrOp::GE => (b, a, false),
        _ => return None,
    };
    let t = buf.ty(a).base();
    if !ins.t.is_guard() || !matches!(t, IrType::INT | IrType::I64) || buf.ty(b).base() != t {
        return None;
    }
    let bound = |x: IrRef, n: IrRef, upper: bool| Bound {
        at,
        x,
        n,
        strict,
        upper,
    };
    Some([bound(low, high, true), bound(high, low, false)])
}

/// The Python int value of the `KINT` constant `r`.
fn kint(buf: &IrBuf, r: IrRef) -> Option<i64> {
    (buf.op(r) == IrOp::KINT).then(|| buf.payload(r) as i64)
}

/// Whether bound `b` keeps `x + delta` in the int range (`delta != 0`, sign matching the
/// bound's direction).
fn bound_suffices(buf: &IrBuf, b: Bound, delta: i64) -> bool {
    if buf.ty(b.n).base() != IrType::INT {
        return false;
    }
    if b.strict && delta.unsigned_abs() == 1 {
        return true;
    }
    let Some(n) = kint(buf, b.n) else {
        return false;
    };
    // The extreme value of x, then of x + delta.
    let edge = if b.strict {
        if b.upper { n - 1 } else { n + 1 }
    } else {
        n
    };
    int_raw(edge.saturating_add(delta)).is_some()
}

/// True when `r` keeps its value through every loop iteration: a constant, or an instruction
/// of the pre-roll that is not a loop-carried value.
fn invariant(buf: &IrBuf, r: IrRef, loop_ref: Option<IrRef>) -> bool {
    r.is_const() || loop_ref.is_some_and(|l| r < l && !buf.ty(r).is_phi())
}

/// Whether a bound in `bounds` proves that `x + delta` at `r` cannot overflow.
fn proven(
    buf: &IrBuf,
    bounds: &[Bound],
    phis: &[(IrRef, IrRef)],
    loop_ref: Option<IrRef>,
    r: IrRef,
    x: IrRef,
    delta: i64,
) -> bool {
    let upper = delta > 0;
    let usable = |b: &&Bound| b.upper == upper && bound_suffices(buf, **b, delta);
    let in_body = loop_ref.is_some_and(|l| r > l);
    let same_part = |at: IrRef| loop_ref.is_none_or(|l| (at < l) == (r < l));
    let direct = bounds.iter().filter(usable).any(|b| {
        b.x == x
            && b.at < r
            && (same_part(b.at) || (invariant(buf, x, loop_ref) && invariant(buf, b.n, loop_ref)))
    });
    if direct {
        return true;
    }
    let (Some(l), true) = (loop_ref, in_body) else {
        return false;
    };
    if !buf.ty(x).is_phi() {
        return false;
    }
    phis.iter().filter(|(left, _)| *left == x).any(|&(_, y)| {
        bounds.iter().filter(usable).any(|pre| {
            pre.x == x
                && pre.at < l
                && invariant(buf, pre.n, loop_ref)
                && bounds
                    .iter()
                    .filter(usable)
                    .any(|body| body.x == y && body.at > l && body.n == pre.n)
        })
    })
}

/// Whether `x + delta` at `r` moves a loop counter in its bounded direction by at most its
/// step. The body reads `x` as the previous iteration's value.
fn counted(buf: &IrBuf, loop_ref: Option<IrRef>, r: IrRef, x: IrRef, delta: i64) -> bool {
    loop_ref.is_some_and(|l| r > l)
        && buf
            .counter_bounds()
            .iter()
            .any(|bound| {
                bound.carried == x
                    && delta.signum() == bound.step.signum()
                    && delta.unsigned_abs() <= bound.step.unsigned_abs()
            })
}

/// The slot `r` loads at the loop header: an `SLOAD`, or an `UNBOX` of one.
pub(super) fn header_slot(buf: &IrBuf, r: IrRef) -> Option<u32> {
    if r.is_const() {
        return None;
    }
    let mut ins = buf.ins(r);
    if ins.op() == IrOp::UNBOX && !ins.ref1().is_const() {
        ins = buf.ins(ins.ref1());
    }
    (ins.op() == IrOp::SLOAD).then_some(u32::from(ins.op1))
}

/// An `int` slot loaded as `first` at the header and left as `last = first + step`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Counter {
    /// Its value at the header.
    pub(super) first: IrRef,
    /// Its value at the end of the pre-roll.
    pub(super) last: IrRef,
    /// The net nonzero signed change per strip; every update has the same sign. For a counter
    /// advanced by [`Self::inv`], only its sign: the direction its limit and a sign guard on
    /// the step fix.
    pub(super) step: i64,
    /// Whether every update itself prevents wrapping.
    checked: bool,
    /// The loop-invariant amount every update adds (`i += s`: a checked `ADDOV` of the counter
    /// and `s`), or `None` for constant updates.
    inv: Option<IrRef>,
}

/// The counter value `update` adds to, for a counter whose updates add the loop-invariant
/// `inv` (a checked `ADDOV` of the counter and `inv`), or a constant when `inv` is `None`.
fn update_base(buf: &IrBuf, inv: Option<IrRef>, update: IrRef) -> Option<IrRef> {
    let Some(inv) = inv else {
        return int_delta(buf, update).map(|(base, _)| base);
    };
    if update.is_const() {
        return None;
    }
    let ins = buf.ins(update);
    if ins.op() != IrOp::ADDOV || !ins.t.is_guard() || ins.t.base() != IrType::INT {
        return None;
    }
    match (ins.ref1(), ins.ref2()) {
        (base, step) | (step, base) if step == inv && base != inv => Some(base),
        _ => None,
    }
}

/// The header value and the loop-invariant step of a counter whose every update in the strip
/// adds the same loop-invariant int `inv` (`i += s`), from its value `last` at the end of the
/// pre-roll.
fn invariant_steps(buf: &IrBuf, loopmap: &[SnapEntry], last: IrRef) -> Option<(IrRef, IrRef)> {
    let ins = buf.ins(last);
    if ins.op() != IrOp::ADDOV || !ins.t.is_guard() || ins.t.base() != IrType::INT {
        return None;
    }
    let inv = [ins.ref1(), ins.ref2()].into_iter().find(|&r| {
        !r.is_const() && buf.ty(r).base() == IrType::INT && invariant_value(buf, loopmap, r)
    })?;
    let mut first = last;
    while let Some(base) = update_base(buf, Some(inv), first) {
        first = base;
    }
    (first != last).then_some((first, inv))
}

/// A phase of a monotone counter strip. `base` satisfies `limit` after `guard`: strictly
/// (`base < limit`, or `>` when descending), or with `inclusive` also `base == limit`. The
/// header value needs no body guard (`guard` `NONE`: the previous backedge admitted it).
#[derive(Clone, Copy, Debug)]
pub(super) struct Induction {
    pub(super) counter: Counter,
    pub(super) base: IrRef,
    pub(super) guard: IrRef,
    pub(super) limit: IrRef,
    pub(super) inclusive: bool,
}

/// The tightest phase admitting `base` before instruction `r`: a strict one over an inclusive
/// one.
pub(super) fn admitted(phases: &[Induction], base: IrRef, r: IrRef) -> Option<Induction> {
    phases
        .iter()
        .filter(|p| p.base == base && p.guard < r)
        .min_by_key(|p| p.inclusive)
        .copied()
}

/// Finds counters with loop-invariant limits and guards other counters with the same step
/// against overflow. The pre-roll `[FIRST, invar)` ends with the loop snapshot `loopmap`.
///
/// If `i < n` and `s - i = c` stays constant, `s + step <= n - 1 + c + step`. For a
/// descending counter `i > n`, `s + step >= n + 1 + c + step`. Guard `c + n` accordingly in
/// `i64`, under the loop snapshot and before `LOOP`, and record the proof for [`narrow`].
/// Only strict limits bound other counters so. A `CALLG` may rewrite the frame, so it rules
/// out both proofs.
///
/// The phases returned admit the strip's bases against strict and non-strict limits
/// (`i <= n` too); a guard `base != limit` after an inclusive phase makes it strict from there
/// on.
///
/// # Errors
/// The buffer is full.
pub(super) fn bound_counters(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
) -> Result<Vec<Induction>, IrError> {
    let pre_roll = || (IrRef::FIRST.0..invar.0).map(IrRef);
    if buf.regsp_mode() || pre_roll().any(|r| buf.op(r) == IrOp::CALLG) {
        return Ok(Vec::new());
    }
    let mut counters = Vec::new();
    for entry in crate::ir::snap::values(loopmap) {
        let last = entry.value();
        if entry.is_store()
            || last.is_const()
            || last >= invar
            || buf.ty(last).base() != IrType::INT
        {
            continue;
        }
        let mut first = last;
        let mut step = 0_i64;
        let mut checked = true;
        while let Some((base, delta)) = int_delta(buf, first) {
            if delta == 0 || (step != 0 && delta.signum() != step.signum()) {
                break;
            }
            // At most one immediate-int delta per IR instruction: the sum fits i64.
            step += delta;
            checked &= buf.ty(first).is_guard();
            first = base;
        }
        if step != 0 && header_slot(buf, first) == Some(entry.slot()) {
            counters.push(Counter { first, last, step, checked, inv: None });
        } else if step == 0
            && let Some((first, inv)) = invariant_steps(buf, loopmap, last)
            && header_slot(buf, first) == Some(entry.slot())
        {
            // Its direction comes from its limit: `step` is set when one is found.
            counters.push(Counter { first, last, step: 0, checked: true, inv: Some(inv) });
        }
    }
    if counters.is_empty() {
        return Ok(Vec::new());
    }
    let limits: Vec<_> = pre_roll()
        .filter_map(|r| bounds_of(buf, r))
        .flatten()
        .filter_map(|b| {
            let counter = counters
                .iter()
                .find(|c| c.last == b.x && (c.inv.is_some() || (c.step > 0) == b.upper))?;
            // A variable step goes the limit's way, as a guard on its sign checks.
            let counter = Counter {
                step: if counter.inv.is_some() { if b.upper { 1 } else { -1 } } else { counter.step },
                ..*counter
            };
            if !fixed_slot(buf, loopmap, b.n)
                && !exact_wide(buf, b.n).is_some_and(|len| {
                    let load = buf.ins(len);
                    mem::load_loc(buf, load).is_some_and(|loc| {
                        mem::lifetime(buf, load, loc) == mem::Life::Immutable
                            && invariant_length(buf, invar, loopmap, len)
                    })
                })
            {
                return None;
            }
            let mut update = counter.last;
            while !counter.checked && update != counter.first {
                let (base, delta) = int_delta(buf, update)?;
                if !buf.ty(update).is_guard()
                    && ((base == counter.first && !bound_suffices(buf, b, delta))
                        || !pre_roll()
                            .take_while(|&r| r < update)
                            .filter_map(|r| bounds_of(buf, r))
                            .flatten()
                            .any(|g| g.x == base && g.upper == b.upper && bound_suffices(buf, g, delta)))
                {
                    // An unchecked update may not wrap in either the pre-roll or the body.
                    return None;
                }
                update = base;
            }
            Some((counter, b.n, b.strict))
        })
        .collect();
    // A variable step takes the direction of its counter's first limit; limits the other way
    // are dropped, and a guard on the step's sign under the loop snapshot checks the direction.
    let mut directions: Vec<(IrRef, IrRef, i64)> = Vec::new();
    let limits: Vec<_> = limits
        .into_iter()
        .filter(|(counter, _, _)| {
            let Some(inv) = counter.inv else { return true };
            match directions.iter().find(|&&(last, _, _)| last == counter.last) {
                Some(&(_, _, step)) => step == counter.step,
                None => {
                    directions.push((counter.last, inv, counter.step));
                    true
                }
            }
        })
        .collect();
    for &(_, inv, step) in &directions {
        let zero = buf.kint(0)?;
        let op = if step > 0 { IrOp::GT } else { IrOp::LT };
        buf.emit(op, IrType::NIL.guarded(), inv.0, zero.0)?;
    }
    let guarded: Vec<_> = limits
        .iter()
        .filter(|&&(counter, _, strict)| strict && counter.inv.is_none())
        .map(|&(counter, n, _)| (counter, n))
        .collect();
    for s in counters.iter().filter(|s| s.checked && s.inv.is_none()) {
        let Some(&(i, n)) = guarded
            .iter()
            .find(|(i, _)| i.last != s.last && i.step == s.step)
        else {
            continue;
        };
        if guarded.iter().any(|(g, _)| g.last == s.last) {
            continue;
        }
        let wide = conv_mode(IrType::INT, IrType::I64);
        let sw = buf.emit(IrOp::CONV, IrType::I64, s.first.0, wide)?;
        let iw = buf.emit(IrOp::CONV, IrType::I64, i.first.0, wide)?;
        let c = buf.emit(IrOp::SUB, IrType::I64, sw.0, iw.0)?;
        let nw = match kint(buf, n) {
            Some(k) => buf.ki64(k)?,
            None => buf.emit(IrOp::CONV, IrType::I64, n.0, wide)?,
        };
        let sum = buf.emit(IrOp::ADD, IrType::I64, c.0, nw.0)?;
        let (op, limit) = if s.step > 0 {
            (IrOp::LE, Value::INT_MAX - s.step + 1)
        } else {
            (IrOp::GE, Value::INT_MIN - s.step - 1)
        };
        let limit = buf.ki64(limit)?;
        let guard = buf.emit(op, IrType::NIL.guarded(), sum.0, limit.0)?;
        buf.add_counter_bound(CounterBound {
            carried: s.last,
            step: s.step,
            guard,
        });
    }
    let mut phases = Vec::new();
    let guarded_phases = |phases: &mut Vec<Induction>, counter: Counter, base: IrRef, limit: IrRef| {
        for g in pre_roll().filter_map(|r| bounds_of(buf, r)).flatten().filter(|g| {
            g.x == base && g.upper == (counter.step > 0) && g.n == limit
        }) {
            phases.push(Induction { counter, base, guard: g.at, limit, inclusive: !g.strict });
        }
    };
    for (counter, limit, strict) in limits {
        // The carried value itself, past the loop test that compares it: a loop entered at its
        // step (`while (i < n && a[i] === b[i]) i++`) indexes with the value it just tested.
        guarded_phases(&mut phases, counter, counter.last, limit);
        let mut update = counter.last;
        while let Some(base) = update_base(buf, counter.inv, update) {
            if base == counter.first {
                let inclusive = !strict;
                phases.push(Induction { counter, base, guard: IrRef::NONE_OPERAND, limit, inclusive });
            }
            guarded_phases(&mut phases, counter, base, limit);
            if base == counter.first {
                break;
            }
            update = base;
        }
    }
    // `base <= limit` and then `base != limit`: `base < limit` (the guard's body copy compares
    // the same two values).
    let distinct = |p: &Induction| {
        pre_roll().find(|&r| {
            let ins = buf.ins(r);
            r > p.guard
                && ins.op() == IrOp::NE
                && ins.t.is_guard()
                && ((ins.ref1() == p.base && ins.ref2() == p.limit)
                    || (ins.ref1() == p.limit && ins.ref2() == p.base))
        })
    };
    let refined: Vec<_> = phases
        .iter()
        .filter(|p| p.inclusive)
        .filter_map(|p| distinct(p).map(|guard| Induction { guard, inclusive: false, ..*p }))
        .collect();
    phases.extend(refined);
    Ok(phases)
}

/// One value an index or a counter update takes: `scale * base + offset`, plus `factor * inv`
/// of a loop-invariant `inv` when `inv` is `(inv, factor)`; without a `base`, the constant
/// `offset`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Term {
    pub(super) base: Option<IrRef>,
    pub(super) scale: i64,
    pub(super) offset: i64,
    pub(super) inv: Option<(IrRef, i64)>,
    /// Two values the `SELECT` condition proved different wherever this arm is the value.
    pub(super) apart: Option<(IrRef, IrRef)>,
    /// An arm of a `SELECT`: the pre-roll may have computed the other one.
    pub(super) selected: bool,
}

/// `key` as its [`Term`]s, through at least one exact instruction, down to operands `base`
/// that `stop` accepts: checked immediate-int `ADDOV`/`SUBOV` of a constant, `ADDOV` of a value
/// `invariant` accepts (one per term), `MULOV` by a positive constant, and one int `SELECT` on a
/// `CMPEQ`/`CMPNE`, each of whose arms is a term (a constant arm a constant term). Each term is
/// the mathematical value of the key where its arm is taken, and grows with its base.
pub(super) fn terms(
    buf: &IrBuf,
    key: IrRef,
    stop: impl Fn(IrRef) -> bool,
    invariant: impl Fn(IrRef) -> bool,
) -> Option<Terms> {
    /// Keeps `scale * limit` and the offset far inside `i64` for any guest int `limit`.
    const MAX_SCALE: i64 = 1 << 12;
    let start = Term { base: None, scale: 1, offset: 0, inv: None, apart: None, selected: false };
    let mut out = Terms { items: [start; 2], len: 0 };
    // At most the two arms of the one `SELECT` are pending.
    let mut work = [(key, start, false); 2];
    let mut pending: usize = 1;
    while let Some(top) = pending.checked_sub(1) {
        pending = top;
        let (x, acc, peeled) = work[top];
        let mut push = |item| {
            *work.get_mut(pending)? = item;
            pending += 1;
            Some(())
        };
        if peeled && stop(x) {
            out.push(Term { base: Some(x), ..acc })?;
            continue;
        }
        if let Some(k) = kint(buf, x) {
            // Only an arm may be a constant.
            let offset = acc.offset.checked_add(acc.scale.checked_mul(k)?)?;
            if !acc.selected || acc.inv.is_some() || offset.unsigned_abs() > Value::INT_MAX.unsigned_abs() {
                return None;
            }
            out.push(Term { offset, ..acc })?;
            continue;
        }
        if x.is_const() {
            return None;
        }
        let ins = buf.ins(x);
        if ins.t.base() != IrType::INT {
            return None;
        }
        if ins.op() == IrOp::SELECT {
            let (cond, pair) = (ins.ref1(), ins.ref2());
            if acc.selected || cond.is_const() || pair.is_const() || buf.op(pair) != IrOp::CARG {
                return None;
            }
            let test = buf.ins(cond);
            let eq = match test.op() {
                IrOp::CMPEQ => true,
                IrOp::CMPNE => false,
                _ => return None,
            };
            let apart = Some((test.ref1(), test.ref2()));
            let arm = |apart| Term { apart, selected: true, ..acc };
            let (a, b) = (buf.ins(pair).ref1(), buf.ins(pair).ref2());
            push((a, arm(if eq { None } else { apart }), true))?;
            push((b, arm(if eq { apart } else { None }), true))?;
            continue;
        }
        if !ins.t.is_guard() {
            return None;
        }
        let constant = |r: IrRef| kint(buf, r);
        let mut inv = acc.inv;
        let (next, add, mul) = match ins.op() {
            IrOp::ADDOV => match (constant(ins.ref1()), constant(ins.ref2())) {
                (_, Some(k)) => (ins.ref1(), k, 1),
                (Some(k), _) => (ins.ref2(), k, 1),
                _ if inv.is_none() => {
                    let (y, z) = (ins.ref1(), ins.ref2());
                    let (next, addend) = match (invariant(y), invariant(z)) {
                        (false, true) => (y, z),
                        (true, false) => (z, y),
                        _ => return None,
                    };
                    inv = Some((addend, acc.scale));
                    (next, 0, 1)
                }
                _ => return None,
            },
            IrOp::SUBOV => (ins.ref1(), -constant(ins.ref2())?, 1),
            IrOp::MULOV => constant(ins.ref2())
                .map(|k| (ins.ref1(), k))
                .or_else(|| constant(ins.ref1()).map(|k| (ins.ref2(), k)))
                .filter(|&(_, k)| k > 0)
                .map(|(y, k)| (y, 0, k))?,
            _ => return None,
        };
        // key = scale * (mul * next + add) + offset
        let offset = acc.offset.checked_add(acc.scale.checked_mul(add)?)?;
        let scale = acc.scale.checked_mul(mul)?;
        if scale > MAX_SCALE || offset.unsigned_abs() > Value::INT_MAX.unsigned_abs() {
            return None;
        }
        push((next, Term { scale, offset, inv, ..acc }, true))?;
    }
    Some(out)
}

/// The [`terms`] of a key: one per arm of its `SELECT`, or the one without.
#[derive(Clone, Copy, Debug)]
pub(super) struct Terms {
    items: [Term; 2],
    len: usize,
}

impl Terms {
    /// Adds a term; `None` past the two arms.
    fn push(&mut self, term: Term) -> Option<()> {
        *self.items.get_mut(self.len)? = term;
        self.len += 1;
        Some(())
    }
}

impl core::ops::Deref for Terms {
    type Target = [Term];

    fn deref(&self) -> &[Term] {
        &self.items[..self.len]
    }
}

/// The phase admitting a term's `base` before `r` ([`admitted`]), strict where the term's arm
/// is taken only when `base != limit`.
pub(super) fn term_phase(phases: &[Induction], term: Term, r: IrRef) -> Option<Induction> {
    let base = term.base?;
    let mut phase = admitted(phases, base, r)?;
    if term.apart.is_some_and(|(u, v)| (u, v) == (base, phase.limit) || (v, u) == (base, phase.limit)) {
        phase.inclusive = false;
    }
    Some(phase)
}

/// Whether `r` keeps its pre-roll value in every iteration: a constant, a load from a header
/// slot the loop does not change, or immediate-int arithmetic of such values.
pub(super) fn invariant_value(buf: &IrBuf, loopmap: &[SnapEntry], r: IrRef) -> bool {
    fn within(buf: &IrBuf, loopmap: &[SnapEntry], r: IrRef, depth: u32) -> bool {
        if fixed_slot(buf, loopmap, r) {
            return true;
        }
        let ins = buf.ins(r);
        depth > 0
            && matches!(
                ins.op(),
                IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV
            )
            && ins.t.base() == IrType::INT
            && within(buf, loopmap, ins.ref1(), depth - 1)
            && within(buf, loopmap, ins.ref2(), depth - 1)
    }
    within(buf, loopmap, r, 4)
}

/// Whether every body value of the counter's bases is nonnegative: a pre-roll guard or `ABC`
/// proved its header or closing value nonnegative, and body bases exceed both.
pub(super) fn bases_nonnegative(buf: &IrBuf, invar: IrRef, counter: Counter) -> bool {
    let bases = [counter.first, counter.last];
    dominated_nonnegative(buf, invar, [counter.first, counter.last, counter.last])
        || (IrRef::FIRST.0..invar.0).map(IrRef).any(|r| {
            let ins = buf.ins(r);
            ins.op() == IrOp::ABC && {
                let index = buf.ins(ins.ref2());
                !ins.ref2().is_const()
                    && index.op() == IrOp::CONV
                    && index.op2 == conv_mode(IrType::INT, IrType::I64)
                    && bases.contains(&index.ref1())
            }
        })
}

/// The pre-roll's checked `ADDOV`/`SUBOV`/`MULOV` whose [`terms`] are constants or affine in
/// ascending counter phases and whose body copies cannot overflow, so that the body computes
/// them as plain arithmetic. Guards what they need, under the loop snapshot and before `LOOP`:
/// `limit <= bound` per limit, or with a loop-invariant addend `scale * limit + factor * inv +
/// high <= INT_MAX` in `i64`.
///
/// A body base exceeds its pre-roll value, so a term of one arm exceeds the pre-roll value of
/// the same instruction, which did not overflow; an arm of a `SELECT` needs nonnegative bases
/// instead ([`bases_nonnegative`]: the term is then at least its offset). Above, the base is
/// at most `limit - 1` (`limit` when inclusive, or strict past `base != limit`). A base's
/// `+ 1` under a strict back edge or bound guard is left to [`narrow`], which proves it as it
/// is.
///
/// # Errors
/// The buffer is full.
pub(super) fn bound_affine(
    buf: &mut IrBuf,
    invar: IrRef,
    loopmap: &[SnapEntry],
    phases: &[Induction],
) -> Result<Vec<IrRef>, IrError> {
    /// `scale * limit + factor * inv + high <= INT_MAX`.
    #[derive(Clone, Copy)]
    struct Need {
        limit: IrRef,
        scale: i64,
        inv: Option<(IrRef, i64)>,
        high: i128,
    }
    let mut proved: Vec<(IrRef, Vec<Need>)> = Vec::new();
    for r in (IrRef::FIRST.0..invar.0).map(IrRef) {
        let ins = buf.ins(r);
        if !matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV) {
            continue;
        }
        let ascending = |x| admitted(phases, x, r).is_some_and(|p| p.counter.step > 0);
        let Some(terms) = terms(buf, r, ascending, |x| invariant_value(buf, loopmap, x)) else {
            continue;
        };
        if let [term] = terms[..]
            && let Some(base) = term.base
            && let Some(p) = term_phase(phases, term, r)
        {
            let bound_guard = p.guard == IrRef::NONE_OPERAND || buf.op(p.guard) != IrOp::NE;
            let unit_step = ins.op() == IrOp::ADDOV && (ins.ref1() == base || ins.ref2() == base);
            if unit_step && term.offset == 1 && !p.inclusive && bound_guard {
                continue;
            }
        }
        let needs: Option<Vec<Need>> = terms
            .iter()
            .filter(|t| t.base.is_some())
            .map(|&t| {
                let p = term_phase(phases, t, r)?;
                if t.selected && (t.inv.is_some() || !bases_nonnegative(buf, invar, p.counter)) {
                    return None;
                }
                let high = i128::from(t.offset) + i128::from(t.scale) * (i128::from(p.inclusive) - 1);
                Some(Need { limit: p.limit, scale: t.scale, inv: t.inv, high })
            })
            .collect();
        if let Some(needs) = needs {
            proved.push((r, needs));
        }
    }
    // Without an invariant addend, one `limit <= bound` per limit: the least bound.
    let mut bounds: Vec<(IrRef, i128)> = Vec::new();
    let mut sums: Vec<Need> = Vec::new();
    for need in proved.iter().flat_map(|(_, needs)| needs) {
        if need.inv.is_none() {
            let bound = (i128::from(Value::INT_MAX) - need.high).div_euclid(i128::from(need.scale));
            match bounds.iter_mut().find(|(l, _)| *l == need.limit) {
                Some((_, b)) => *b = (*b).min(bound),
                None => bounds.push((need.limit, bound)),
            }
        } else if let Some(sum) = sums
            .iter_mut()
            .find(|s| (s.limit, s.scale, s.inv) == (need.limit, need.scale, need.inv))
        {
            sum.high = sum.high.max(need.high);
        } else {
            sums.push(*need);
        }
    }
    let mut failed: Vec<IrRef> = Vec::new();
    for &(limit, bound) in &bounds {
        let holds = if bound >= i128::from(Value::INT_MAX) {
            true
        } else if let Some(k) = kint(buf, limit) {
            i128::from(k) <= bound
        } else if bound < i128::from(Value::INT_MIN) {
            false
        } else {
            let k = buf.kint(bound as i64)?;
            buf.emit(IrOp::LE, IrType::NIL.guarded(), limit.0, k.0)?;
            true
        };
        if !holds {
            failed.push(limit);
        }
    }
    let wide = conv_mode(IrType::INT, IrType::I64);
    for sum in &sums {
        let Some((inv, factor)) = sum.inv else { continue };
        let mut total = buf.cse(IrOp::CONV, IrType::I64, sum.limit.0, wide)?;
        if sum.scale != 1 {
            let k = buf.ki64(sum.scale)?;
            total = buf.cse(IrOp::MUL, IrType::I64, total.0, k.0)?;
        }
        let mut addend = buf.cse(IrOp::CONV, IrType::I64, inv.0, wide)?;
        if factor != 1 {
            let k = buf.ki64(factor)?;
            addend = buf.cse(IrOp::MUL, IrType::I64, addend.0, k.0)?;
        }
        total = buf.cse(IrOp::ADD, IrType::I64, total.0, addend.0)?;
        if sum.high != 0 {
            let k = buf.ki64(sum.high as i64)?;
            total = buf.cse(IrOp::ADD, IrType::I64, total.0, k.0)?;
        }
        let max = buf.ki64(Value::INT_MAX)?;
        buf.emit(IrOp::LE, IrType::NIL.guarded(), total.0, max.0)?;
    }
    let held = |need: &Need| need.inv.is_some() || !failed.contains(&need.limit);
    Ok(proved
        .into_iter()
        .filter(|(_, needs)| needs.iter().all(held))
        .map(|(r, _)| r)
        .collect())
}

/// Whether a constant or a load from an unchanged header slot keeps its value.
pub(super) fn fixed_slot(buf: &IrBuf, loopmap: &[SnapEntry], r: IrRef) -> bool {
    r.is_const()
        || header_slot(buf, r).is_some_and(|slot| {
            !crate::ir::snap::values(loopmap).any(|e| !e.is_store() && e.slot() == slot)
        })
}

/// An i64 value the continuing path has narrowed exactly to a guest int.
pub(super) fn exact_wide(buf: &IrBuf, r: IrRef) -> Option<IrRef> {
    let ins = buf.ins(r);
    (ins.op() == IrOp::CONV && ins.t.is_guard() && ins.op2 == conv_mode(IrType::I64, IrType::INT))
        .then(|| ins.ref1())
}

fn field_unchanged(buf: &IrBuf, invar: IrRef, loc: mem::Loc, field: Field) -> bool {
    (IrRef::FIRST.0..invar.0).map(IrRef).all(|r| {
        let ins = buf.ins(r);
        match ins.op() {
            IrOp::CALLS | IrOp::CALLG => false,
            // Stores through backing.data can alias another view's elements, not metadata.
            // Unknown raw addresses still kill the proof, just as in load forwarding.
            IrOp::XSTORE => mem::store_loc(buf, ins)
                .is_some_and(|store| mem::alias(buf, store, loc) == mem::Alias::No),
            IrOp::FSTORE => Field::from_u16(buf.ins(ins.ref1()).op2)
                .is_some_and(|stored| stored.offset() != field.offset()),
            _ => true,
        }
    })
}

fn invariant_holder(buf: &IrBuf, invar: IrRef, loopmap: &[SnapEntry], r: IrRef, depth: u8) -> bool {
    if fixed_slot(buf, loopmap, r) {
        return true;
    }
    if depth == 0 || r < IrRef::FIRST || r >= invar {
        return false;
    }
    let ins = buf.ins(r);
    match ins.op() {
        IrOp::UNBOX => invariant_holder(buf, invar, loopmap, ins.ref1(), depth - 1),
        IrOp::FLOAD => {
            let Some(loc @ mem::Loc::Field { field, .. }) = mem::load_loc(buf, ins) else {
                return false;
            };
            invariant_holder(buf, invar, loopmap, ins.ref1(), depth - 1)
                && field_unchanged(buf, invar, loc, field)
        }
        _ => false,
    }
}

/// A stable sequence length. Copying still checks its substitution: memory folding
/// may use another ref. A fixed view count doesn't prove its backing is live.
pub(super) fn invariant_length(buf: &IrBuf, invar: IrRef, loopmap: &[SnapEntry], len: IrRef) -> bool {
    if len.is_const() {
        return true;
    }
    let load = buf.ins(len);
    if !invariant_holder(buf, invar, loopmap, load.ref1(), 3) {
        return false;
    }
    if load.op() == IrOp::CONV && load.op2 == conv_mode(IrType::INT, IrType::I64) {
        return true;
    }
    let Some(loc @ mem::Loc::Field { field, .. }) = mem::load_loc(buf, load) else {
        return false;
    };
    field_unchanged(buf, invar, loc, field)
}

/// Whether a pre-roll guard already establishes that one of the given indices is nonnegative.
pub(super) fn dominated_nonnegative(buf: &IrBuf, invar: IrRef, indices: [IrRef; 3]) -> bool {
    (IrRef::FIRST.0..invar.0)
        .map(IrRef)
        .filter_map(|r| bounds_of(buf, r))
        .flatten()
        .any(|b| {
            !b.upper
                && indices.contains(&b.x)
                && integer_constant(buf, b.n).is_some_and(|k| k >= -i64::from(b.strict))
        })
}

type Interval = [i64; 2];

const INT_RANGE: Interval = [Value::INT_MIN, Value::INT_MAX];
const I64_RANGE: Interval = [i64::MIN, i64::MAX];

fn range_of_type(t: IrType) -> Interval {
    match t {
        IrType::INT => INT_RANGE,
        IrType::I32 => [i64::from(i32::MIN), i64::from(i32::MAX)],
        IrType::U32 => [0, i64::from(u32::MAX)],
        IrType::U16 => [0, i64::from(u16::MAX)],
        IrType::U8 => [0, i64::from(u8::MAX)],
        IrType::BOOL => [0, 1],
        _ => I64_RANGE,
    }
}

fn intersect([a, b]: Interval, [c, d]: Interval) -> Option<Interval> {
    let (lo, hi) = (a.max(c), b.min(d));
    (lo <= hi).then_some([lo, hi])
}

/// An immediate integer constant, in its mathematical rather than register representation.
pub(super) fn integer_constant(buf: &IrBuf, r: IrRef) -> Option<i64> {
    match buf.op(r) {
        IrOp::KINT => kint(buf, r),
        IrOp::KI64 => Some(buf.payload(r) as i64),
        _ => None,
    }
}

/// `base + constant` in the immediate-int domain. A checked add/sub is exact on the
/// continuing path. For a plain negative shift the caller must prove the mathematical
/// result is nonnegative (and hence within the payload); never infer that from the add.
pub(crate) fn index_shift(buf: &IrBuf, key: IrRef) -> Option<(IrRef, i64)> {
    let (base, delta) = int_delta(buf, key)?;
    (delta < 0 || buf.ty(key).is_guard()).then_some((base, delta))
}

/// `d` when `r` is `base + d` through at most four direct immediate-int updates (`int_delta`;
/// exact: checked, or plain arithmetic exact by jit-ir.md §11.5), `0` for `base` itself.
pub(super) fn offset_from(buf: &IrBuf, mut r: IrRef, base: IrRef) -> Option<i64> {
    let mut d = 0_i64;
    for _ in 0..=4 {
        if r == base {
            return Some(d);
        }
        if r.is_const() {
            return None;
        }
        let (next, delta) = int_delta(buf, r)?;
        d = d.checked_add(delta)?;
        r = next;
    }
    None
}

/// One direct immediate-int update. Exactness of unchecked arithmetic is up to the caller.
pub(super) fn int_delta(buf: &IrBuf, key: IrRef) -> Option<(IrRef, i64)> {
    let ir = buf.ins(key);
    if ir.t.base() != IrType::INT {
        return None;
    }
    match ir.op() {
        IrOp::ADD | IrOp::ADDOV => kint(buf, ir.ref2())
            .map(|k| (ir.ref1(), k))
            .or_else(|| kint(buf, ir.ref1()).map(|k| (ir.ref2(), k))),
        IrOp::SUB | IrOp::SUBOV => Some((ir.ref1(), -kint(buf, ir.ref2())?)),
        _ => None,
    }
}

fn interval_of(buf: &IrBuf, intervals: &[Interval], r: IrRef) -> Interval {
    if r.is_const() {
        integer_constant(buf, r).map_or_else(|| range_of_type(buf.ty(r).base()), |k| [k; 2])
    } else {
        intervals[usize::from(r.ins_number())]
    }
}

/// A successful signed guard against a constant refines the bounded value.
fn guard_interval(buf: &IrBuf, b: Bound, range: Interval) -> Interval {
    let Some(k) = integer_constant(buf, b.n) else {
        return range;
    };
    let one = i64::from(b.strict);
    let trim = if b.upper {
        [i64::MIN, k.saturating_sub(one)]
    } else {
        [k.saturating_add(one), i64::MAX]
    };
    intersect(range, trim).unwrap_or(range)
}

/// Mathematical endpoints, before either wrapping or the overflow guard.
fn arithmetic(op: IrOp, [a, b]: Interval, [c, d]: Interval) -> [i128; 2] {
    let (a, b, c, d) = (i128::from(a), i128::from(b), i128::from(c), i128::from(d));
    match op {
        IrOp::ADD | IrOp::ADDOV => [a + c, b + d],
        IrOp::SUB | IrOp::SUBOV => [a - d, b - c],
        _ => {
            let (ac, ad, bc, bd) = (a * c, a * d, b * c, b * d);
            [ac.min(ad).min(bc).min(bd), ac.max(ad).max(bc).max(bd)]
        }
    }
}

/// Checked arithmetic only reaches its users on success; plain arithmetic may wrap.
fn arithmetic_interval([lo, hi]: [i128; 2], range: Interval, checked: bool) -> Interval {
    let [min, max] = range.map(i128::from);
    if lo >= min && hi <= max {
        [lo as i64, hi as i64]
    } else if checked && lo <= max && hi >= min {
        [lo.max(min) as i64, hi.min(max) as i64]
    } else {
        range
    }
}

/// Widths are across all iterations, whereas the interval pass also knows the current
/// definition and any guards passed at this point in the trace.
fn range_of_width(t: IrType, w: Width) -> Interval {
    let range = range_of_type(t);
    let width = match w {
        Width::U31 => [0, i64::from(i32::MAX)],
        Width::I32 => range_of_type(IrType::I32),
        Width::U32 => range_of_type(IrType::U32),
        Width::Int47 => INT_RANGE,
        _ => return range,
    };
    intersect(range, width).unwrap_or(range)
}

fn eval_interval(buf: &IrBuf, intervals: &[Interval], r: IrRef, width: Width) -> Interval {
    let ins = buf.ins(r);
    let t = ins.t.base();
    let range = range_of_width(t, width);
    if !matches!(t, IrType::INT | IrType::I64) {
        return range;
    }
    let a = || interval_of(buf, intervals, ins.ref1());
    let b = || interval_of(buf, intervals, ins.ref2());
    let positive = || integer_constant(buf, ins.ref2()).filter(|&k| k > 0);
    let derived = match ins.op() {
        // The smallest supported buffer word occupies four bytes.
        // Empty and mismatched buffers return zero, not a negative sentinel.
        IrOp::CALLL if ins.op2 == crate::helpers::BUFFER_LEN.0 => [0, (usize::MAX / 4) as i64],
        IrOp::CONV if ins.op2 == conv_mode(IrType::I64, IrType::INT) && !ins.t.is_guard() => {
            let [lo, hi] = a();
            if lo < Value::INT_MIN || hi > Value::INT_MAX {
                range
            } else {
                [lo, hi]
            }
        }
        IrOp::CONV
            if matches!(
                conv_src(ins.op2).base(),
                IrType::INT | IrType::I64 | IrType::I32 | IrType::U32
                    | IrType::U16 | IrType::U8 | IrType::BOOL
            ) =>
        {
            a()
        }
        IrOp::CLZ | IrOp::CTZ => [0, i64::from(ins.op2)],
        IrOp::BAND => [a(), b()]
            .into_iter()
            .filter(|&[lo, _]| lo >= 0)
            .fold(range, |[_, hi], [_, upper]| [0, hi.min(upper)]),
        IrOp::MOD => positive().map_or(range, |k| [0, k - 1]),
        IrOp::BSHR if t == IrType::I64 => {
            let [lo, hi] = a();
            if lo >= 0 {
                buf.const_raw(ins.ref2())
                    .map_or(range, |k| [lo >> (k & 63), hi >> (k & 63)])
            } else {
                range
            }
        }
        IrOp::PSAR => positive().map_or(range, |k| a().map(|x| x >> k.min(63))),
        IrOp::FLOORDIV => positive().map_or(range, |k| a().map(|x| x.div_euclid(k))),
        IrOp::MIN => {
            let ([lo, hi], [bl, bh]) = (a(), b());
            [lo.min(bl), hi.min(bh)]
        }
        IrOp::MAX => {
            let ([lo, hi], [bl, bh]) = (a(), b());
            [lo.max(bl), hi.max(bh)]
        }
        // Either arm of the `CARG` pair.
        IrOp::SELECT if !ins.ref2().is_const() && buf.op(ins.ref2()) == IrOp::CARG => {
            let pair = buf.ins(ins.ref2());
            let ([lo, hi], [bl, bh]) =
                (interval_of(buf, intervals, pair.ref1()), interval_of(buf, intervals, pair.ref2()));
            [lo.min(bl), hi.max(bh)]
        }
        IrOp::NEG | IrOp::ABS => {
            let [lo, hi] = a().map(i128::from);
            let ends = if ins.op() == IrOp::NEG {
                [-hi, -lo]
            } else if lo >= 0 {
                [lo, hi]
            } else if hi <= 0 {
                [-hi, -lo]
            } else {
                [0, (-lo).max(hi)]
            };
            arithmetic_interval(ends, range, t == IrType::INT && ins.t.is_guard())
        }
        _ => return range,
    };
    intersect(range, derived).unwrap_or(range)
}

fn narrow_arithmetic(
    buf: &mut IrBuf,
    refs: &[IrRef],
    bounds: &[Bound],
    phis: &[(IrRef, IrRef)],
    loop_ref: Option<IrRef>,
    widths: &[Width],
) -> usize {
    let mut intervals = vec![I64_RANGE; widths.len()];
    let mut count = 0;
    let mut guards = bounds.iter().peekable();
    for &r in refs {
        let ins = buf.ins(r);
        let op = ins.op();
        if Some(r) == loop_ref {
            for &(left, right) in phis {
                let i = usize::from(left.ins_number());
                let t = buf.ty(left).base();
                if !matches!(t, IrType::INT | IrType::I64) {
                    continue;
                }
                // Join the pre-roll value with every possible back-edge value. The width
                // is already stable across iterations; guards in the body also hold at
                // the back edge, but must not refine the pre-roll result itself.
                let mut back = if right.is_const() {
                    interval_of(buf, &intervals, right)
                } else {
                    range_of_width(t, widths[usize::from(right.ins_number())])
                };
                for &b in guards.clone().filter(|b| b.x == right) {
                    back = guard_interval(buf, b, back);
                }
                let [lo, hi] = intervals[i];
                intervals[i] = [lo.min(back[0]), hi.max(back[1])];
            }
        }
        // Test the facts on entry, not the interval refined by this guard itself.
        let redundant = guards.peek().filter(|b| b.at == r).is_some_and(|b| {
            // bounds_of emits the upper bound first: x <= n, or x < n.
            let hi = interval_of(buf, &intervals, b.x)[1];
            let lo = interval_of(buf, &intervals, b.n)[0];
            if hi < lo || (!b.strict && hi == lo) {
                return true;
            }
            // Adjacent GE index, 0; ABC len, index with a nonnegative length:
            // every negative index already fails the unsigned ABC. Never merge
            // different exits or cross an intervening effect.
            if op != IrOp::GE || integer_constant(buf, ins.ref2()) != Some(0)
                || r.0 + 1 >= buf.nins().0
            {
                return false;
            }
            let next = IrRef(r.0 + 1);
            let abc = buf.ins(next);
            abc.op() == IrOp::ABC && abc.ref2() == ins.ref1()
                && interval_of(buf, &intervals, abc.ref1())[0] >= 0
                && buf.snapshot_at(r) == buf.snapshot_at(next)
        });
        while let Some(&b) = guards.next_if(|b| b.at == r) {
            if !b.x.is_const() {
                let i = usize::from(b.x.ins_number());
                intervals[i] = guard_interval(buf, b, intervals[i]);
                // Widening a shifted int preserves its mathematical value. Feed
                // the guard back to the int used by subsequent offset arithmetic;
                // a pre-roll conversion cannot describe a changing PHI operand.
                let def = buf.ins(b.x);
                if def.op() == IrOp::CONV && def.op2 == conv_mode(IrType::INT, IrType::I64)
                    && !def.ref1().is_const()
                    && (loop_ref.is_none_or(|lp| r < lp || b.x > lp)
                        || (!def.t.is_phi() && !buf.ty(def.ref1()).is_phi()))
                {
                    let src = usize::from(def.ref1().ins_number());
                    intervals[src] = intersect(intervals[src], intervals[i]).unwrap_or(intervals[src]);
                }
            }
        }
        let i = usize::from(r.ins_number());
        let t = ins.t.base();
        let int = t == IrType::INT;
        let a = ins.ref1();
        let b = ins.ref2();
        let mut replacement = None;
        intervals[i] = match op {
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV
                if int || t == IrType::I64 =>
            {
                let plain = match op {
                    IrOp::ADDOV => Some(IrOp::ADD),
                    IrOp::SUBOV => Some(IrOp::SUB),
                    IrOp::MULOV => Some(IrOp::MUL),
                    _ => None,
                };
                let ends = arithmetic(
                    op,
                    interval_of(buf, &intervals, a),
                    interval_of(buf, &intervals, b),
                );
                if let Some(plain) = plain {
                    let delta_proof = || {
                        let step = match op {
                            IrOp::ADDOV => kint(buf, b)
                                .map(|k| (a, k))
                                .or_else(|| kint(buf, a).map(|k| (b, k))),
                            IrOp::SUBOV => kint(buf, b).map(|k| (a, -k)),
                            _ => None,
                        };
                        step.is_some_and(|(x, delta)| {
                            proven(buf, bounds, phis, loop_ref, r, x, delta)
                                || counted(buf, loop_ref, r, x, delta)
                        })
                    };
                    let [lo, hi] = range_of_type(t).map(i128::from);
                    if ends[0] >= lo && ends[1] <= hi || int && delta_proof() {
                        replacement = Some(plain);
                    }
                }
                arithmetic_interval(ends, range_of_type(t), plain.is_some())
            }
            IrOp::NEG | IrOp::ABS if int && ins.t.is_guard() => {
                if interval_of(buf, &intervals, a)[0] > Value::INT_MIN {
                    replacement = Some(op);
                }
                eval_interval(buf, &intervals, r, widths[i])
            }
            _ => eval_interval(buf, &intervals, r, widths[i]),
        };
        if redundant && let Some(slot) = buf.ins_mut(r) {
            *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
            count += 1;
        } else if let Some(op) = replacement && let Some(slot) = buf.ins_mut(r) {
            slot.o = op as u8;
            slot.t = slot.t.without(IrType::GUARD);
            count += 1;
        }
    }
    count
}

fn guard_bounds(buf: &IrBuf) -> impl Iterator<Item = Bound> + '_ {
    buf.inst_refs().filter_map(|r| bounds_of(buf, r)).flatten()
}

fn phi_pairs(buf: &IrBuf) -> impl Iterator<Item = (IrRef, IrRef)> + '_ {
    buf.inst_refs().filter_map(|r| {
        let ins = buf.ins(r);
        (ins.op() == IrOp::PHI).then(|| (ins.ref1(), ins.ref2()))
    })
}

/// Narrows provably safe `int` arithmetic and conversions before sinking and assembly;
/// in register mode it does nothing. Returns how many instructions were narrowed.
pub fn narrow(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    let refs: Vec<IrRef> = buf.inst_refs().collect();
    let loop_ref = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP);
    let mut bounds: Vec<_> = guard_bounds(buf).collect();
    let mut phis: Vec<_> = phi_pairs(buf).collect();
    let widths = widths(buf, &refs, &phis);
    let count = narrow_arithmetic(buf, &refs, &bounds, &phis, loop_ref, &widths);
    let mut changed = count != 0;
    let count = count + fold_swar_popcnt(buf, &refs, &mut changed);
    let count = count + narrow_conv_guards(buf, &refs, &mut phis, loop_ref, &widths, &mut changed);
    if changed {
        if let Some(lp) = loop_ref {
            buf.drop_exitless_body_snaps(lp);
        }
        buf.rebuild_chains();
    }
    // Predication inserts instructions and renumbers the body, so keep it last. Use the
    // same updated PHIs as width analysis, and only guards that still exist on these refs.
    let Some(lp) = loop_ref else { return count };
    if !phis.iter().any(|&(left, _)| buf.ty(left).base() == IrType::INT) {
        return count;
    }
    if changed {
        bounds.clear();
        bounds.extend(guard_bounds(buf));
    }
    count + predicate::run(buf, lp, &bounds, &phis)
}

/// Signed/unsigned 32-bit width fact for an `i64` or `int` instruction across the whole trace
/// (including `PHI` fixed points).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Width {
    /// Bottom (unvisited) for fixed-point iteration.
    Unknown,
    /// Value is in `0..=i32::MAX` (fits both signed and unsigned 32-bit).
    U31,
    /// Value is sign-extended 32-bit (`i32::MIN..=i32::MAX`).
    I32,
    /// Value is zero-extended 32-bit (`0..=u32::MAX`).
    U32,
    /// Value fits in 47-bit signed immediate `int` (neither `I32` nor `U32` proven).
    Int47,
    /// Top: arbitrary 64-bit value.
    Any,
}

impl Width {
    const fn join(self, other: Self) -> Self {
        use Width::*;
        match (self, other) {
            (Unknown, x) | (x, Unknown) => x,
            (U31, U31) => U31,
            (I32, I32) | (U31, I32) | (I32, U31) => I32,
            (U32, U32) | (U31, U32) | (U32, U31) => U32,
            (I32 | U32 | U31 | Int47, I32 | U32 | U31 | Int47) => Int47,
            _ => Any,
        }
    }

    const fn fits_int(self) -> bool {
        !matches!(self, Self::Unknown | Self::Any)
    }

    const fn is_i32(self) -> bool {
        matches!(self, Self::I32 | Self::U31)
    }

    const fn is_u32(self) -> bool {
        matches!(self, Self::U32 | Self::U31)
    }

    const fn bitwise(op: IrOp, a: Self, b: Self) -> Self {
        use Width::*;
        match (op, a, b) {
            (IrOp::BAND, U31, _) | (IrOp::BAND, _, U31) => U31,
            (IrOp::BAND, U32, _) | (IrOp::BAND, _, U32) => U32,
            (_, U31, U31) => U31,
            (IrOp::BOR | IrOp::BXOR, U32 | U31, U32 | U31) => U32,
            (_, I32 | U31, I32 | U31) => I32,
            (_, Unknown, _) | (_, _, Unknown) => Unknown,
            _ => Any,
        }
    }
}

/// Width fact of a constant or already-computed instruction.
fn width_of(buf: &IrBuf, widths: &[Width], r: IrRef) -> Width {
    if let Some(raw) = buf.const_raw(r) {
        let t = buf.ty(r).base();
        let v = if t == IrType::INT {
            crate::ir::types::int_payload(raw)
        } else if t == IrType::I64 {
            raw as i64
        } else {
            return match t {
                IrType::I32 => Width::I32,
                IrType::U32 => Width::U32,
                IrType::U16 | IrType::U8 | IrType::BOOL => Width::U31,
                _ => Width::Any,
            };
        };
        if (0..=i64::from(i32::MAX)).contains(&v) {
            return Width::U31;
        }
        if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&v) {
            return Width::I32;
        }
        if (0..=i64::from(u32::MAX)).contains(&v) {
            return Width::U32;
        }
        if int_raw(v).is_some() {
            return Width::Int47;
        }
        return Width::Any;
    }
    if r.0 < REF_BIAS {
        return Width::Any;
    }
    widths
        .get((r.0 - REF_BIAS) as usize)
        .copied()
        .unwrap_or(Width::Any)
}

/// Evaluates the width fact of instruction `r` given current `widths`.
fn eval_width(buf: &IrBuf, widths: &[Width], r: IrRef) -> Width {
    let ins = buf.ins(r);
    let t = ins.t.base();
    match t {
        IrType::I32 => return Width::I32,
        IrType::U32 => return Width::U32,
        IrType::U16 | IrType::U8 | IrType::BOOL => return Width::U31,
        IrType::I64 | IrType::INT => {}
        _ => return Width::Any,
    }
    match ins.op() {
        IrOp::CONV => {
            let src = conv_src(ins.op2).base();
            let dst = conv_dst(ins.op2).base();
            let w = width_of(buf, widths, ins.ref1());
            match (src, dst) {
                (IrType::I32, IrType::I64 | IrType::INT) => Width::I32,
                (IrType::U32, IrType::I64 | IrType::INT) => Width::U32,
                (IrType::U16 | IrType::U8 | IrType::BOOL, IrType::I64 | IrType::INT) => Width::U31,
                (IrType::INT, IrType::I64) => {
                    if matches!(w, Width::Unknown | Width::Any) {
                        Width::Int47
                    } else {
                        w
                    }
                }
                (IrType::I64, IrType::INT) => {
                    if matches!(w, Width::Unknown | Width::Any) {
                        Width::Int47
                    } else {
                        w
                    }
                }
                (_, IrType::INT) => Width::Int47,
                _ => Width::Any,
            }
        }
        IrOp::SLOAD if t == IrType::INT && ins.op2 & crate::ir::ops::SLOAD_I32 != 0 => Width::I32,
        IrOp::CLZ | IrOp::CTZ => Width::U31,
        IrOp::BNOT => match width_of(buf, widths, ins.ref1()) {
            Width::I32 | Width::U31 => Width::I32,
            Width::Unknown => Width::Unknown,
            _ if t == IrType::INT => Width::Int47,
            _ => Width::Any,
        },
        IrOp::BAND | IrOp::BOR | IrOp::BXOR => {
            let a = width_of(buf, widths, ins.ref1());
            let b = width_of(buf, widths, ins.ref2());
            match Width::bitwise(ins.op(), a, b) {
                Width::Any if t == IrType::INT => Width::Int47,
                w => w,
            }
        }
        IrOp::BSHR if t == IrType::I64 => {
            let a = width_of(buf, widths, ins.ref1());
            let k = buf.const_raw(ins.ref2()).map(|k| k & 63);
            match (a, k) {
                (Width::Unknown, _) => Width::Unknown,
                (Width::U31, _) => Width::U31,
                (Width::U32, Some(k)) if k >= 1 => Width::U31,
                (Width::U32, _) => Width::U32,
                (_, Some(k)) if k >= 33 => Width::U31,
                (_, Some(32)) => Width::U32,
                _ => Width::Any,
            }
        }
        IrOp::BSAR if t == IrType::I64 => {
            let a = width_of(buf, widths, ins.ref1());
            let k = buf.const_raw(ins.ref2()).map(|k| k & 63);
            match (a, k) {
                (Width::Unknown, _) => Width::Unknown,
                (Width::U31, _) => Width::U31,
                (Width::I32, _) => Width::I32,
                (Width::U32, Some(k)) if k >= 1 => Width::U31,
                (Width::U32, _) => Width::U32,
                (_, Some(k)) if k >= 32 => Width::I32,
                _ => Width::Any,
            }
        }
        _ if t == IrType::INT => Width::Int47,
        _ => Width::Any,
    }
}

/// Propagates width facts across instructions and `PHI`s to a fixed point.
fn widths(buf: &IrBuf, refs: &[IrRef], phis: &[(IrRef, IrRef)]) -> Vec<Width> {
    let n = (buf.nins().0 - REF_BIAS) as usize;
    let mut widths = vec![Width::Unknown; n];
    loop {
        let mut updated = false;
        for &r in refs {
            let idx = (r.0 - REF_BIAS) as usize;
            let ins = buf.ins(r);
            if ins.op() == IrOp::PHI {
                continue;
            }
            let next = eval_width(buf, &widths, r);
            let joined = widths[idx].join(next);
            if joined != widths[idx] {
                widths[idx] = joined;
                updated = true;
            }
        }
        // A PHI left operand holds either its pre-roll definition or the back-edge value.
        for &(left, right) in phis {
            let lidx = (left.0 - REF_BIAS) as usize;
            let rwidth = width_of(buf, &widths, right);
            let joined = widths[lidx].join(rwidth);
            if joined != widths[lidx] {
                widths[lidx] = joined;
                updated = true;
            }
        }
        if !updated {
            break;
        }
    }
    widths
}

/// Eliminates redundant range guards and sign/zero-extension chains whose input already
/// satisfies the required width across the loop.
/// Computes which instructions are live (reachable from snapshots or side-effecting
/// instructions) so analyses run before `dce` do not treat dead conversions as observers.
fn live_mask(buf: &IrBuf, refs: &[IrRef]) -> Vec<bool> {
    let n = usize::from(buf.nins().0.saturating_sub(crate::ir::REF_BIAS));
    let mut live = vec![false; n];
    let mark = |live: &mut [bool], r: IrRef| {
        if !r.is_const() && r >= IrRef::FIRST {
            let idx = usize::from(r.ins_number());
            if idx < live.len() {
                live[idx] = true;
            }
        }
    };
    for s in 0..buf.snaps().len() as u32 {
        for (_, entry) in crate::ir::snap::records(buf.snap_entries(s)) {
            mark(&mut live, entry.value());
            if entry.is_store() {
                mark(&mut live, entry.store_object());
            }
        }
    }
    for &r in refs.iter().rev() {
        let idx = usize::from(r.ins_number());
        let ins = buf.ins(r);
        let op = ins.op();
        if op == IrOp::NOP {
            continue;
        }
        if crate::opt::dce::has_side_effect(ins) {
            live[idx] = true;
        }
        if !live[idx] {
            continue;
        }
        let info = op.info();
        if info.op1 == crate::ir::Operand::Ref {
            mark(&mut live, ins.ref1());
        }
        if info.op2 == crate::ir::Operand::Ref {
            mark(&mut live, ins.ref2());
        }
    }
    live
}

/// Computes which `i64` instructions have no live observer that reads bits 32..63.
///
/// Plain snapshot entries holding a `Width::I32` `i64` ref and `Width::I32` `PHI i64` cycles
/// are allowed to stay low-32-only: exits restore such entries with `SnapEntry::I32`, which
/// sign-extends the low 32 bits when boxing. When `low32_only[r]` is true, a round-trip
/// `CONV i32.i64(CONV i64.i32(x))` (or `u32`) at `r` does not change any observable result.
fn demanded_low32(
    buf: &IrBuf,
    refs: &[IrRef],
    live: &[bool],
    widths: &[Width],
    loop_ref: Option<IrRef>,
) -> Vec<bool> {
    let n = usize::from(buf.nins().0.saturating_sub(crate::ir::REF_BIAS));
    let mut low32_only = vec![true; n];
    let mark_full = |low32: &mut [bool], r: IrRef| -> bool {
        if !r.is_const() && r >= IrRef::FIRST {
            let idx = usize::from(r.ins_number());
            if idx < low32.len() && low32[idx] {
                low32[idx] = false;
                return true;
            }
        }
        false
    };
    let i32_snap_ok = |r: IrRef| {
        !r.is_const()
            && r >= IrRef::FIRST
            && buf.ty(r).base() == IrType::I64
            && width_of(buf, widths, r).is_i32()
    };
    let nsnaps = buf.snaps().len();
    for s in 0..nsnaps {
        let snap = buf.snaps()[s];
        let next_ins = buf.snaps().get(s + 1).map_or(buf.nins(), |sn| sn.ins);
        // A non-loop trace exits or links through its tail even with no guard
        // in the last interval (as in asm::snap::ExitIndex).
        let tail = loop_ref.is_none() && s + 1 == nsnaps;
        let can_exit = tail
            || snap.flags != 0
            || (snap.ins.0..next_ins.0).any(|raw| {
                let i = buf.ins(IrRef(raw));
                i.t.is_guard()
                    || matches!(
                        i.op(),
                        IrOp::CALLG | IrOp::CALLS | IrOp::CALLN | IrOp::POLL | IrOp::LOOP
                    )
            });
        if !can_exit {
            continue;
        }
        for entry in buf.snap_values(s as u32) {
            let v = entry.value();
            // Plain `i64` snapshot entries already proven `Width::I32` can be tagged
            // `SnapEntry::I32` on exit instead of forcing bits 32..63 inside the loop.
            // A linked tail stores the raw ref directly, without the exit's I32 boxing.
            if tail || entry.flags() != 0 || !i32_snap_ok(v) {
                mark_full(&mut low32_only, v);
            }
        }
    }
    let phi_refs: Vec<(IrRef, IrRef)> = refs
        .iter()
        .filter_map(|&r| {
            let ins = buf.ins(r);
            if ins.op() != IrOp::PHI {
                return None;
            }
            let (l, rr) = (ins.ref1(), ins.ref2());
            if ins.t.base() != IrType::I64
                || !width_of(buf, widths, l).is_i32()
                || !width_of(buf, widths, rr).is_i32()
            {
                mark_full(&mut low32_only, l);
                mark_full(&mut low32_only, rr);
                return None;
            }
            Some((l, rr))
        })
        .collect();
    loop {
        let mut progress = false;
        for &(l, rr) in &phi_refs {
            let l_ok = !l.is_const() && l >= IrRef::FIRST && low32_only[usize::from(l.ins_number())];
            let r_ok = !rr.is_const() && rr >= IrRef::FIRST && low32_only[usize::from(rr.ins_number())];
            if !l_ok || !r_ok {
                progress |= mark_full(&mut low32_only, l);
                progress |= mark_full(&mut low32_only, rr);
            }
        }
        for &r in refs.iter().rev() {
            let idx = usize::from(r.ins_number());
            if !live[idx] {
                continue;
            }
            let ins = buf.ins(r);
            let op = ins.op();
            if op == IrOp::NOP || op == IrOp::PHI {
                continue;
            }
            // A narrowing conversion from `i64` to a 32/16/8-bit integer never observes bits 32..63.
            if op == IrOp::CONV
                && !ins.t.is_guard()
                && conv_src(ins.op2).base() == IrType::I64
                && matches!(
                    conv_dst(ins.op2).base(),
                    IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8
                )
            {
                continue;
            }
            let r_low32 = low32_only[idx];
            if r_low32 && !ins.t.is_guard() {
                let t = ins.t.base();
                let preserves_both = t == IrType::I64
                    && matches!(
                        op,
                        IrOp::BOR | IrOp::BAND | IrOp::BXOR | IrOp::ADD | IrOp::SUB | IrOp::MUL
                    );
                let preserves_first = (t == IrType::I64 && matches!(op, IrOp::BNOT | IrOp::NEG))
                    || (t == IrType::I64
                        && op == IrOp::BSHL
                        && buf.const_raw(ins.ref2()).is_some_and(|k| k < 32))
                    || (op == IrOp::CONV
                        && (ins.op2 == conv_mode(IrType::I32, IrType::I64)
                            || ins.op2 == conv_mode(IrType::U32, IrType::I64)));
                if preserves_both {
                    continue;
                }
                if preserves_first {
                    if op.info().op2 == crate::ir::Operand::Ref {
                        progress |= mark_full(&mut low32_only, ins.ref2());
                    }
                    continue;
                }
            }
            let info = op.info();
            if info.op1 == crate::ir::Operand::Ref {
                progress |= mark_full(&mut low32_only, ins.ref1());
            }
            if info.op2 == crate::ir::Operand::Ref {
                progress |= mark_full(&mut low32_only, ins.ref2());
            }
        }
        if !progress {
            break;
        }
    }
    low32_only
}

/// Nonmutating, register-mode-independent 32-bit width and demand summary for `opt::vector`.
pub(crate) struct WordDemand {
    widths: Vec<Width>,
    low32: Vec<bool>,
}

impl WordDemand {
    /// Computes signed/unsigned 32-bit width facts and low-32 demand without inspecting
    /// opcode chains or mutating `buf`.
    pub(crate) fn compute(buf: &IrBuf, lp: IrRef) -> Self {
        let refs: Vec<IrRef> = buf.inst_refs().collect();
        let phis: Vec<(IrRef, IrRef)> = refs
            .iter()
            .filter_map(|&r| {
                let ins = buf.ins(r);
                (ins.op() == IrOp::PHI).then_some((ins.ref1(), ins.ref2()))
            })
            .collect();
        let widths = widths(buf, &refs, &phis);
        let live = live_mask(buf, &refs);
        let low32 = demanded_low32(buf, &refs, &live, &widths, Some(lp));
        Self { widths, low32 }
    }

    /// True when `r` is proven sign-extended 32-bit (`i32::MIN..=i32::MAX`).
    pub(crate) fn is_i32(&self, buf: &IrBuf, r: IrRef) -> bool {
        width_of(buf, &self.widths, r).is_i32()
    }

    /// True when `r` is proven zero-extended 32-bit (`0..=u32::MAX`).
    pub(crate) fn is_u32(&self, buf: &IrBuf, r: IrRef) -> bool {
        width_of(buf, &self.widths, r).is_u32()
    }

    /// True when no live observer reads bits 32..63 of `r`.
    #[allow(dead_code)]
    pub(crate) fn is_low32(&self, r: IrRef) -> bool {
        !r.is_const()
            && r >= IrRef::FIRST
            && self
                .low32
                .get(usize::from(r.ins_number()))
                .copied()
                .unwrap_or(false)
    }
}

fn narrow_conv_guards(
    buf: &mut IrBuf,
    refs: &[IrRef],
    phis: &mut Vec<(IrRef, IrRef)>,
    loop_ref: Option<IrRef>,
    widths: &[Width],
    changed: &mut bool,
) -> usize {
    let mut count = 0;
    // Stage 1: width-preserving guard removal and exact `i32`/`u32` conversion elision
    // (never relaxes `widths`).
    for &r in refs {
        let ins = buf.ins(r);
        if ins.op() != IrOp::CONV {
            continue;
        }
        let mode = ins.op2;
        if mode == conv_mode(IrType::I64, IrType::INT) && ins.t.is_guard() {
            if width_of(buf, widths, ins.ref1()).fits_int() {
                if let Some(slot) = buf.ins_mut(r) {
                    slot.t = slot.t.without(IrType::GUARD);
                    *changed = true;
                    count += 1;
                }
            }
            continue;
        }
        let want_i32 = mode == conv_mode(IrType::I32, IrType::I64);
        let want_u32 = mode == conv_mode(IrType::U32, IrType::I64);
        if (want_i32 || want_u32) && !ins.t.is_phi() {
            let mid = ins.ref1();
            if mid.is_const() || mid < IrRef::FIRST || buf.ty(mid).is_phi() {
                continue;
            }
            let mid_ins = buf.ins(mid);
            let matches_trunc = mid_ins.op() == IrOp::CONV
                && mid_ins.op2
                    == conv_mode(
                        IrType::I64,
                        if want_i32 { IrType::I32 } else { IrType::U32 },
                    );
            if !matches_trunc {
                continue;
            }
            let x = mid_ins.ref1();
            let xw = width_of(buf, widths, x);
            let redundant = if want_i32 { xw.is_i32() } else { xw.is_u32() };
            if redundant && !x.is_const() {
                replace_uses_with_proven_lifetime(buf, r, x);
                *changed = true;
                count += 1;
            }
        }
    }
    // Stage 2: drop or widen `PHI int`s (both snapshot-only/`CONV int.i64`-only PHIs and
    // counted induction PHIs) while `widths` is still exact, plus fold `CMP(CONV i64.int, KINT)`
    // and body-snapshot-only `int` conversions.
    crate::opt::dce::unbox_snapshot_entries(buf);
    let rewritten = elide_snapshot_only_int_phis(buf, refs, phis, loop_ref, widths, changed)
        + widen_counted_int_phis(buf, refs, loop_ref, changed);
    count += rewritten + narrow_int_cmp_and_body_snaps(buf, refs, loop_ref, changed);
    // Stage 3: demanded-low-32-bit elision runs last, after all `PHI` and snapshot rewrites
    // are final. Recompute `widths` over the final IR/PHIs so `Width::I32` facts are exact
    // for every widened `PHI i64` and snapshot entry.
    if rewritten != 0 {
        phis.clear();
        phis.extend(phi_pairs(buf));
    }
    let mut candidates: Vec<(IrRef, IrRef)> = Vec::new();
    for &r in refs {
        let ins = buf.ins(r);
        if ins.op() != IrOp::CONV || ins.t.is_phi() {
            continue;
        }
        let mode = ins.op2;
        let want_i32 = mode == conv_mode(IrType::I32, IrType::I64);
        let want_u32 = mode == conv_mode(IrType::U32, IrType::I64);
        if !want_i32 && !want_u32 {
            continue;
        }
        let mid = ins.ref1();
        if mid.is_const() || mid < IrRef::FIRST || buf.ty(mid).is_phi() {
            continue;
        }
        let mid_ins = buf.ins(mid);
        let matches_trunc = mid_ins.op() == IrOp::CONV
            && mid_ins.op2
                == conv_mode(
                    IrType::I64,
                    if want_i32 { IrType::I32 } else { IrType::U32 },
                );
        if !matches_trunc {
            continue;
        }
        let x = mid_ins.ref1();
        if !x.is_const() && !buf.ty(x).is_phi() {
            candidates.push((r, x));
        }
    }
    if candidates.is_empty() {
        return count;
    }
    let final_widths = self::widths(buf, refs, phis);
    let live = live_mask(buf, refs);
    let low32_only = demanded_low32(buf, refs, &live, &final_widths, loop_ref);
    let to_elide: Vec<(IrRef, IrRef)> = candidates
        .into_iter()
        .filter(|&(r, _)| {
            let idx = usize::from(r.ins_number());
            live[idx] && low32_only[idx]
        })
        .collect();
    // Tag plain `i64` snapshot entries whose values are in `low32_only` (and proven `I32`
    // before Stage 3) with `SnapEntry::I32` BEFORE `replace_uses`, so replacing `r` (which is
    // `Width::I32`) with `x` (whose upper 32 bits may be unspecified) preserves `SnapEntry::I32`.
    if !to_elide.is_empty() {
        for s in 0..buf.snaps().len() as u32 {
            let mut cursor = crate::ir::snap::Cursor::default();
            while let Some((idx, &entry)) = cursor.next(buf.snap_entries(s)) {
                if entry.flags() != 0 {
                    continue;
                }
                let v = entry.value();
                if !v.is_const()
                    && v >= IrRef::FIRST
                    && buf.ty(v).base() == IrType::I64
                    && low32_only[usize::from(v.ins_number())]
                    && width_of(buf, &final_widths, v).is_i32()
                {
                    buf.snap_entries_mut(s)[idx] = entry.with_flags(SnapEntry::I32);
                }
            }
        }
        for (r, x) in to_elide {
            replace_uses(buf, r, x);
            *changed = true;
            count += 1;
        }
    }
    count
}

/// Returns the `i64` source of an unguarded `CONV i64.int` (or `CONV narrow.int` paired with
/// a `CONV narrow.i64` in the same trace), or `None`.
fn unguarded_int_source_i64(buf: &IrBuf, r: IrRef) -> Option<IrRef> {
    if r.is_const() || r < IrRef::FIRST {
        return None;
    }
    let ins = buf.ins(r);
    if ins.op() != IrOp::CONV || ins.t.is_guard() || conv_dst(ins.op2).base() != IrType::INT {
        return None;
    }
    let src = ins.ref1();
    if src.is_const() || src < IrRef::FIRST {
        return None;
    }
    let src_ty = conv_src(ins.op2).base();
    if src_ty == IrType::I64 {
        return Some(src);
    }
    if matches!(src_ty, IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8) {
        let wide_mode = conv_mode(src_ty, IrType::I64);
        let end = buf.nins().0;
        for raw in (src.0 + 1)..end {
            let cand = IrRef(raw);
            let c = buf.ins(cand);
            if c.op() == IrOp::CONV && c.op1 == src.0 && c.op2 == wide_mode {
                return Some(cand);
            }
        }
    }
    None
}

/// Drops a `PHI int` whose pre-roll and body operands are unguarded conversions from a
/// parallel `PHI i64` when no instruction (other than the `PHI` itself) uses either `int`
/// operand, rewriting snapshot entries to the `i64` operands. That frees the loop body from
/// computing a `<< 17` shift and holding a second PHI register solely for cold exits.
/// Checks that every non-PHI instruction reading `target` is an unguarded, non-PHI
/// `CONV int.i64`, collecting those conversions, and (when `limit` is `Some(bound)`) that no
/// use of a body conversion extends past `bound`.
fn only_conv_to_i64_uses(
    buf: &IrBuf,
    refs: &[IrRef],
    live: &[bool],
    phi_ref: IrRef,
    target: IrRef,
    lp: Option<IrRef>,
    limit: Option<IrRef>,
) -> Option<Vec<IrRef>> {
    let mut convs = Vec::new();
    let mode = conv_mode(IrType::INT, IrType::I64);
    for &r in refs {
        if r == phi_ref || !live[usize::from(r.ins_number())] {
            continue;
        }
        let u = buf.ins(r);
        let info = u.op().info();
        let uses_op1 = info.op1 == crate::ir::Operand::Ref && u.op1 == target.0;
        let uses_op2 = info.op2 == crate::ir::Operand::Ref && u.op2 == target.0;
        if !uses_op1 && !uses_op2 {
            continue;
        }
        if u.op() == IrOp::CONV && uses_op1 && !uses_op2 && u.op2 == mode && !u.t.is_phi() {
            if let Some(bound) = limit
                && lp.is_some_and(|l| r > l)
            {
                // Every use of `r` must precede `bound` so replacing `r` with a left-side
                // PHI operand does not read across the PHI's right-side redefinition.
                let past_bound = refs.iter().any(|&v| {
                    if v <= r || !live[usize::from(v.ins_number())] {
                        return false;
                    }
                    let vi = buf.ins(v);
                    let vinfo = vi.op().info();
                    let reads = (vinfo.op1 == crate::ir::Operand::Ref && vi.op1 == r.0)
                        || (vinfo.op2 == crate::ir::Operand::Ref && vi.op2 == r.0);
                    reads && (vi.op() == IrOp::PHI || v > bound)
                }) || (0..buf.snaps().len() as u32).any(|n| {
                    let snap_ins = buf.snaps()[n as usize].ins;
                    snap_ins > bound
                        && buf.snap_values(n).any(|e| e.value() == r)
                });
                if past_bound {
                    return None;
                }
            }
            convs.push(r);
        } else {
            return None;
        }
    }
    Some(convs)
}

fn elide_snapshot_only_int_phis(
    buf: &mut IrBuf,
    refs: &[IrRef],
    phis: &[(IrRef, IrRef)],
    loop_ref: Option<IrRef>,
    widths: &[Width],
    changed: &mut bool,
) -> usize {
    if !refs.iter().any(|&r| {
        let ins = buf.ins(r);
        ins.op() == IrOp::PHI && ins.t.base() == IrType::INT
    }) {
        return 0;
    }
    // Only rewrite snapshots when the loop has no `CALLG`, no deferred stores, and no body
    // `FSTORE`/`ISTORE`/`ASTORE` that `opt::defer` could otherwise defer (a wide `i64`
    // snapshot entry makes an exit allocating, blocking store deferral).
    let has_deferred_or_callg = refs.iter().any(|&r| buf.op(r) == IrOp::CALLG)
        || loop_ref.is_some_and(|lp| {
            refs.iter()
                .any(|&r| r > lp && matches!(buf.op(r), IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE))
        })
        || (0..buf.snaps().len() as u32)
            .any(|n| buf.snap_values(n).any(|e| e.is_store()));
    if has_deferred_or_callg {
        return 0;
    }
    let live = live_mask(buf, refs);
    let live = live.as_slice();
    let mut dropped = 0;
    for &phi_ref in refs {
        let ins = buf.ins(phi_ref);
        if ins.op() != IrOp::PHI || ins.t.base() != IrType::INT {
            continue;
        }
        let (left, right) = (ins.ref1(), ins.ref2());
        // Path 1: a matching `PHI i64` already carries `raw_left`/`raw_right`.
        if let (Some(raw_left), Some(raw_right)) = (
            unguarded_int_source_i64(buf, left),
            unguarded_int_source_i64(buf, right),
        ) && phis.contains(&(raw_left, raw_right))
            && let Some(left_convs) =
                only_conv_to_i64_uses(buf, refs, live, phi_ref, left, loop_ref, Some(raw_right))
            && let Some(right_convs) =
                only_conv_to_i64_uses(buf, refs, live, phi_ref, right, loop_ref, None)
        {
            let valid_snaps = (0..buf.snaps().len() as u32).all(|n| {
                let snap_ins = buf.snaps()[n as usize].ins;
                buf.snap_values(n).all(|e| {
                    if e.value() == left {
                        raw_left < snap_ins && snap_ins <= raw_right
                    } else if e.value() == right {
                        raw_right < snap_ins
                    } else {
                        true
                    }
                })
            });
            if valid_snaps {
                for u in left_convs {
                    replace_uses_with_proven_lifetime(buf, u, raw_left);
                    if let Some(slot) = buf.ins_mut(u) {
                        *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                    }
                }
                for u in right_convs {
                    replace_uses_with_proven_lifetime(buf, u, raw_right);
                    if let Some(slot) = buf.ins_mut(u) {
                        *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                    }
                }
                for n in 0..buf.snaps().len() as u32 {
                    for entry in buf.snap_values_mut(n) {
                        if entry.value() == left {
                            *entry = entry.with_value(raw_left);
                        } else if entry.value() == right {
                            *entry = entry.with_value(raw_right);
                        }
                    }
                }
                if let Some(slot) = buf.ins_mut(left) {
                    slot.t = slot.t.without(IrType::PHI);
                }
                if let Some(slot) = buf.ins_mut(right) {
                    slot.t = slot.t.without(IrType::PHI);
                }
                if let Some(slot) = buf.ins_mut(phi_ref) {
                    *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                }
                *changed = true;
                dropped += 1;
                continue;
            }
        }
        // Path 2: standalone `PHI int` whose operands are unguarded narrow->int conversions
        // (`i32`/`u32`/`u16`/`u8`) and whose only body users convert it straight back to `i64`.
        // Widen both operands and the `PHI` in-place to `i64` so neither `<< 17` nor `>> 17`
        // runs in the loop.
        let Some(lp) = loop_ref else {
            continue;
        };
        if left.is_const() || right.is_const() || left < IrRef::FIRST || right <= lp {
            continue;
        }
        let (li, ri) = (buf.ins(left), buf.ins(right));
        if li.op() != IrOp::CONV
            || ri.op() != IrOp::CONV
            || li.t.is_guard()
            || ri.t.is_guard()
            || conv_dst(li.op2).base() != IrType::INT
            || conv_dst(ri.op2).base() != IrType::INT
        {
            continue;
        }
        let (lt, rt) = (conv_src(li.op2).base(), conv_src(ri.op2).base());
        let narrow = |t: IrType| matches!(t, IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8);
        if !narrow(lt) || !narrow(rt) {
            continue;
        }
        let Some(left_convs) =
            only_conv_to_i64_uses(buf, refs, live, phi_ref, left, loop_ref, Some(right))
        else {
            continue;
        };
        if !left_convs.iter().any(|&u| u > lp) {
            continue;
        }
        let Some(right_convs) =
            only_conv_to_i64_uses(buf, refs, live, phi_ref, right, loop_ref, None)
        else {
            continue;
        };
        // If `right` converts from a redundant `CONV i64.i32(x)` (or `u32`) whose `x` already
        // satisfies that width across the loop, bypass the narrowing conversion too.
        let direct_right = {
            let mid = ri.ref1();
            if !mid.is_const() && mid > lp && !buf.ty(mid).is_phi() {
                let mi = buf.ins(mid);
                let ok = mi.op() == IrOp::CONV
                    && ((lt == IrType::I32
                        && rt == IrType::I32
                        && mi.op2 == conv_mode(IrType::I64, IrType::I32)
                        && width_of(buf, widths, mi.ref1()).is_i32())
                        || (rt == IrType::U32
                            && mi.op2 == conv_mode(IrType::I64, IrType::U32)
                            && width_of(buf, widths, mi.ref1()).is_u32()));
                if ok && !mi.ref1().is_const() && mi.ref1() > lp && !buf.ty(mi.ref1()).is_phi() {
                    let x = mi.ref1();
                    let snaps_ok = (0..buf.snaps().len() as u32).all(|n| {
                        let snap_ins = buf.snaps()[n as usize].ins;
                        buf.snap_values(n)
                            .all(|e| e.value() != right || x < snap_ins)
                    });
                    // A round trip like `x = x | 0` can start at the conversion of
                    // this PHI's left operand. We remove that conversion below, so
                    // keep the distinct right definition on the back edge.
                    (snaps_ok && !left_convs.contains(&x)).then_some(x)
                } else {
                    None
                }
            } else {
                None
            }
        };
        // Clear any dead readers of `left`/`right` so none observe the widened type before DCE,
        // without wiping unrelated preheader values (such as `init_i64` for later passes).
        for &r in refs {
            if !live[usize::from(r.ins_number())] && buf.op(r) != IrOp::NOP {
                let ui = buf.ins(r);
                let info = ui.op().info();
                let reads = (info.op1 == crate::ir::Operand::Ref
                    && (ui.op1 == left.0 || ui.op1 == right.0))
                    || (info.op2 == crate::ir::Operand::Ref
                        && (ui.op2 == left.0 || ui.op2 == right.0));
                if reads && let Some(slot) = buf.ins_mut(r) {
                    *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                }
            }
        }
        if let Some(slot) = buf.ins_mut(left) {
            slot.t = IrType::I64.with(IrType::PHI);
            slot.op2 = conv_mode(lt, IrType::I64);
        }
        let final_right = if let Some(x) = direct_right {
            if let Some(slot) = buf.ins_mut(right) {
                slot.t = slot.t.without(IrType::PHI);
            }
            if let Some(slot) = buf.ins_mut(x) {
                slot.t = slot.t.with(IrType::PHI);
            }
            for n in 0..buf.snaps().len() as u32 {
                for entry in buf.snap_values_mut(n) {
                    if entry.value() == right {
                        *entry = entry.with_value(x);
                    }
                }
            }
            x
        } else {
            if let Some(slot) = buf.ins_mut(right) {
                slot.t = IrType::I64.with(IrType::PHI);
                slot.op2 = conv_mode(rt, IrType::I64);
            }
            right
        };
        if let Some(slot) = buf.ins_mut(phi_ref) {
            slot.t = IrType::I64;
            slot.op2 = final_right.0;
        }
        for u in left_convs {
            replace_uses_with_proven_lifetime(buf, u, left);
            if let Some(slot) = buf.ins_mut(u) {
                *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
            }
        }
        for u in right_convs {
            replace_uses_with_proven_lifetime(buf, u, final_right);
            if let Some(slot) = buf.ins_mut(u) {
                *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
            }
        }
        *changed = true;
        dropped += 1;
    }
    dropped
}

/// Finds an invariant `i64` representation of `limit` (a pre-loop `int` or `KINT`) defined
/// before `lp`.
fn pre_loop_i64(buf: &mut IrBuf, lp: IrRef, limit: IrRef) -> Option<IrRef> {
    if limit.is_const() {
        let k = kint(buf, limit)?;
        return buf.ki64(k).ok();
    }
    if limit < IrRef::FIRST || limit >= lp || buf.ty(limit).is_phi() {
        return None;
    }
    let ins = buf.ins(limit);
    if ins.op() == IrOp::CONV
        && ins.op2 == conv_mode(IrType::I64, IrType::INT)
        && !ins.ref1().is_const()
        && ins.ref1() >= IrRef::FIRST
        && ins.ref1() < lp
        && !buf.ty(ins.ref1()).is_phi()
    {
        return Some(ins.ref1());
    }
    let mode = conv_mode(IrType::INT, IrType::I64);
    for raw in IrRef::FIRST.0..lp.0 {
        let r = IrRef(raw);
        let c = buf.ins(r);
        if c.op() == IrOp::CONV && c.op1 == limit.0 && c.op2 == mode && !c.t.is_phi() {
            return Some(r);
        }
    }
    None
}

/// An earlier strip increment computing `left + offset`. The last increment is the
/// PHI's back edge, not an ordinary value eligible for duplicate-ADD substitution.
fn strip_intermediate(chain: &[(IrRef, i64)], before: IrRef, offset: i64) -> Option<IrRef> {
    let (_, intermediates) = chain.split_last()?;
    let mut sum = 0_i64;
    for &(node, step) in intermediates {
        if node >= before {
            break;
        }
        sum = sum.checked_add(step)?;
        if sum == offset {
            return Some(node);
        }
    }
    None
}

/// Widens a counted `PHI int (left, right)` whose body update is an unguarded `ADD left, KINT`
/// and whose body uses are only `CONV int.i64`, invariant comparisons, and snapshots into a
/// `PHI i64 (init_i64, right)`, eliminating the per-iteration `asr #17` conversion.
fn widen_counted_int_phis(
    buf: &mut IrBuf,
    refs: &[IrRef],
    loop_ref: Option<IrRef>,
    changed: &mut bool,
) -> usize {
    let Some(lp) = loop_ref else {
        return 0;
    };
    let has_deferred_or_callg = refs.iter().any(|&r| buf.op(r) == IrOp::CALLG)
        || refs
            .iter()
            .any(|&r| r > lp && matches!(buf.op(r), IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE))
        || (0..buf.snaps().len() as u32)
            .any(|n| buf.snap_values(n).any(|e| e.is_store()));
    if has_deferred_or_callg {
        return 0;
    }
    let live = live_mask(buf, refs);
    let mode_to_i64 = conv_mode(IrType::INT, IrType::I64);
    let mut widened = 0;
    for &phi_ref in refs {
        let ins = buf.ins(phi_ref);
        if ins.op() != IrOp::PHI || ins.t.base() != IrType::INT {
            continue;
        }
        let (left, right) = (ins.ref1(), ins.ref2());
        if left.is_const() || right.is_const() || left < IrRef::FIRST || left >= lp || right <= lp {
            continue;
        }
        // Walk a 1..=8 step `ADD(..., KINT)` chain from `right` back to `left` (1 step for plain
        // loops, 2..=4 steps for strip-unrolled loops).
        let mut chain: Vec<(IrRef, i64)> = Vec::new();
        let mut cur = right;
        let mut closed = false;
        for _ in 0..8 {
            let ci = buf.ins(cur);
            if ci.op() != IrOp::ADD
                || ci.t.is_guard()
                || ci.t.base() != IrType::INT
                || (cur != right && ci.t.is_phi())
            {
                break;
            }
            let (prev, step) = if let Some(k) = kint(buf, ci.ref2()) {
                (ci.ref1(), k)
            } else if let Some(k) = kint(buf, ci.ref1()) {
                (ci.ref2(), k)
            } else {
                break;
            };
            chain.push((cur, step));
            if prev == left {
                closed = true;
                break;
            }
            if prev.is_const() || prev <= lp || prev >= cur {
                break;
            }
            cur = prev;
        }
        if !closed {
            continue;
        }
        chain.reverse();
        // Need an existing preheader `i64` initial value equal to `left` before `lp`:
        // `ADD(CONV first int.i64, step)` when `left` is `ADDOV/ADD(first, step)`.
        let left_ins = buf.ins(left);
        let init_i64 = if matches!(left_ins.op(), IrOp::ADD | IrOp::ADDOV) {
            let (first, left_step) = if let Some(k) = kint(buf, left_ins.ref2()) {
                (left_ins.ref1(), Some(k))
            } else if let Some(k) = kint(buf, left_ins.ref1()) {
                (left_ins.ref2(), Some(k))
            } else {
                (IrRef::NONE_OPERAND, None)
            };
            if let Some(k) = left_step
                && !first.is_const()
                && first >= IrRef::FIRST
                && first < left
            {
                let first_i64 = (IrRef::FIRST.0..lp.0).map(IrRef).find(|&r| {
                    let c = buf.ins(r);
                    c.op() == IrOp::CONV && c.op1 == first.0 && c.op2 == mode_to_i64 && !c.t.is_phi()
                });
                first_i64.and_then(|fi| {
                    (fi.0 + 1..lp.0).map(IrRef).find(|&r| {
                        let c = buf.ins(r);
                        c.op() == IrOp::ADD
                            && c.t.base() == IrType::I64
                            && !c.t.is_phi()
                            && ((c.ref1() == fi && buf.const_raw(c.ref2()) == Some(k as u64))
                                || (c.ref2() == fi && buf.const_raw(c.ref1()) == Some(k as u64)))
                    })
                })
            } else {
                None
            }
        } else {
            None
        };
        let Some(init_i64) = init_i64 else {
            continue;
        };
        let is_node = |raw: u16| raw == left.0 || chain.iter().any(|&(c, _)| c.0 == raw);
        let mut convs: Vec<(IrRef, IrRef)> = Vec::new();
        let mut cmps: Vec<(IrRef, bool, IrRef, IrRef)> = Vec::new();
        let mut ok = true;
        for &r in refs {
            if r == phi_ref
                || r == init_i64
                || chain.iter().any(|&(c, _)| c == r)
                || !live[usize::from(r.ins_number())]
            {
                continue;
            }
            let u = buf.ins(r);
            let info = u.op().info();
            let u1 = info.op1 == crate::ir::Operand::Ref && is_node(u.op1);
            let u2 = info.op2 == crate::ir::Operand::Ref && is_node(u.op2);
            if !u1 && !u2 {
                continue;
            }
            // Pre-roll users of `left` (before `lp`) stay on `left`, which remains `IrType::INT`.
            if r < lp && (!u1 || u.op1 == left.0) && (!u2 || u.op2 == left.0) {
                continue;
            }
            if u.op() == IrOp::CONV && u.op2 == mode_to_i64 && !u.t.is_phi() && !u2 {
                let node = u.ref1();
                if node == left {
                    // Check no use of `r` extends past `right`.
                    let past = refs.iter().any(|&v| {
                        if v <= r || !live[usize::from(v.ins_number())] {
                            return false;
                        }
                        let vi = buf.ins(v);
                        let vinfo = vi.op().info();
                        let reads = (vinfo.op1 == crate::ir::Operand::Ref && vi.op1 == r.0)
                            || (vinfo.op2 == crate::ir::Operand::Ref && vi.op2 == r.0);
                        reads && (vi.op() == IrOp::PHI || v > right)
                    }) || (0..buf.snaps().len() as u32).any(|n| {
                        buf.snaps()[n as usize].ins > right
                            && buf.snap_values(n).any(|e| e.value() == r)
                    });
                    if past {
                        ok = false;
                        break;
                    }
                }
                convs.push((r, node));
            } else if matches!(
                u.op(),
                IrOp::LT | IrOp::LE | IrOp::GT | IrOp::GE | IrOp::EQ | IrOp::NE
            ) && u1 != u2
            {
                let (node, other) = if u1 {
                    (u.ref1(), u.ref2())
                } else {
                    (u.ref2(), u.ref1())
                };
                if node == left && r > right {
                    ok = false;
                    break;
                }
                let Some(other_i64) = pre_loop_i64(buf, lp, other) else {
                    ok = false;
                    break;
                };
                cmps.push((r, u1, node, other_i64));
            } else {
                ok = false;
                break;
            }
        }
        if !ok || !convs.iter().any(|&(_, node)| node == left) {
            continue;
        }
        // Check no body snapshot reads `left` after `right`.
        let bad_snap = (0..buf.snaps().len() as u32).any(|n| {
            let snap_ins = buf.snaps()[n as usize].ins;
            snap_ins > right
                && buf.snap_values(n).any(|e| e.value() == left)
        });
        if bad_snap {
            continue;
        }
        let mut step_refs = Vec::with_capacity(chain.len());
        for &(_, step) in &chain {
            let Ok(k) = buf.ki64(step) else {
                step_refs.clear();
                break;
            };
            step_refs.push(k);
        }
        if step_refs.len() != chain.len() {
            continue;
        }
        // Clear dead body instructions that might still read chain nodes as `int` before DCE.
        for &r in refs {
            if r > lp && !live[usize::from(r.ins_number())] && buf.op(r) != IrOp::NOP {
                if let Some(slot) = buf.ins_mut(r) {
                    *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                }
            }
        }
        if let Some(slot) = buf.ins_mut(left) {
            slot.t = slot.t.without(IrType::PHI);
        }
        if let Some(slot) = buf.ins_mut(init_i64) {
            slot.t = slot.t.with(IrType::PHI);
        }
        for (idx, &(c, _)) in chain.iter().enumerate() {
            let prev = if idx == 0 { init_i64 } else { chain[idx - 1].0 };
            if let Some(slot) = buf.ins_mut(c) {
                slot.t = if c == right {
                    IrType::I64.with(IrType::PHI)
                } else {
                    IrType::I64
                };
                slot.op1 = prev.0;
                slot.op2 = step_refs[idx].0;
            }
        }
        if let Some(slot) = buf.ins_mut(phi_ref) {
            slot.t = IrType::I64;
            slot.op1 = init_i64.0;
            slot.op2 = right.0;
        }
        // Before replacing `CONV(left, int.i64)` with `init_i64`, fold any redundant strip-unroll
        // `i64 ADD(conv_left, cum_step)` into the already-widened intermediate chain node `c_m`.
        for &(u, node) in &convs {
            if node == left && chain.len() > 1 {
                for &r in refs {
                    if r <= u || !live[usize::from(r.ins_number())] {
                        continue;
                    }
                    let ai = buf.ins(r);
                    if ai.op() != IrOp::ADD || ai.t.base() != IrType::I64 || ai.t.is_phi() || ai.t.is_guard() {
                        continue;
                    }
                    let off = if ai.ref1() == u {
                        buf.const_raw(ai.ref2()).map(|v| v as i64)
                    } else if ai.ref2() == u {
                        buf.const_raw(ai.ref1()).map(|v| v as i64)
                    } else {
                        None
                    };
                    if let Some(k) = off
                        && let Some(cm) = strip_intermediate(&chain, r, k)
                    {
                        replace_uses(buf, r, cm);
                        if let Some(slot) = buf.ins_mut(r) {
                            *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                        }
                    }
                }
            }
            let target = if node == left { init_i64 } else { node };
            replace_uses_with_proven_lifetime(buf, u, target);
            if let Some(slot) = buf.ins_mut(u) {
                *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
            }
        }
        for (cmp_ref, in_op1, node, other_i64) in cmps {
            let target = if node == left { init_i64 } else { node };
            if let Some(slot) = buf.ins_mut(cmp_ref) {
                if in_op1 {
                    slot.op1 = target.0;
                    slot.op2 = other_i64.0;
                } else {
                    slot.op1 = other_i64.0;
                    slot.op2 = target.0;
                }
            }
        }
        for n in 0..buf.snaps().len() as u32 {
            if buf.snaps()[n as usize].ins < lp {
                continue;
            }
            for entry in buf.snap_values_mut(n) {
                if entry.value() == left {
                    *entry = entry.with_value(init_i64);
                }
            }
        }
        *changed = true;
        widened += 1;
    }
    widened
}

/// Folds comparisons `CMP(unguarded CONV i64.int(x), KINT(k))` into `CMP(x, KI64(k))` and
/// redirects body-only snapshot entries away from redundant `int` conversions/duplicates onto
/// the existing `i64` value (`BoxType::Wide`), eliminating dead `lsl #17` / duplicate `ADD`s
/// kept alive solely for cold exits.
fn narrow_int_cmp_and_body_snaps(
    buf: &mut IrBuf,
    refs: &[IrRef],
    loop_ref: Option<IrRef>,
    changed: &mut bool,
) -> usize {
    let mut count = 0;
    let conv_i64_int = conv_mode(IrType::I64, IrType::INT);
    // 1. Fold `CMP(unguarded CONV i64.int(x), KINT(k))` -> `CMP(x, KI64(k))`.
    for &r in refs {
        let ins = buf.ins(r);
        if !matches!(
            ins.op(),
            IrOp::LT | IrOp::LE | IrOp::GT | IrOp::GE | IrOp::EQ | IrOp::NE
        ) {
            continue;
        }
        let (a, b) = (ins.ref1(), ins.ref2());
        let try_side = |val: IrRef, kref: IrRef| -> Option<(IrRef, i64)> {
            let k = kint(buf, kref)?;
            if val.is_const() || val < IrRef::FIRST || buf.ty(val).is_phi() {
                return None;
            }
            let vi = buf.ins(val);
            if vi.op() == IrOp::CONV
                && !vi.t.is_guard()
                && vi.op2 == conv_i64_int
                && !vi.ref1().is_const()
                && !buf.ty(vi.ref1()).is_phi()
            {
                Some((vi.ref1(), k))
            } else {
                None
            }
        };
        if let Some((x, k)) = try_side(a, b) {
            if let Ok(ki) = buf.ki64(k)
                && let Some(slot) = buf.ins_mut(r)
            {
                slot.op1 = x.0;
                slot.op2 = ki.0;
                *changed = true;
                count += 1;
            }
        } else if let Some((x, k)) = try_side(b, a) {
            if let Ok(ki) = buf.ki64(k)
                && let Some(slot) = buf.ins_mut(r)
            {
                slot.op1 = ki.0;
                slot.op2 = x.0;
                *changed = true;
                count += 1;
            }
        }
    }
    let Some(lp) = loop_ref else {
        return count;
    };
    let has_deferred_or_callg = refs.iter().any(|&r| buf.op(r) == IrOp::CALLG)
        || refs
            .iter()
            .any(|&r| r > lp && matches!(buf.op(r), IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE))
        || (0..buf.snaps().len() as u32)
            .any(|n| buf.snap_values(n).any(|e| e.is_store()));
    if has_deferred_or_callg {
        return count;
    }
    // 2. For body snapshots (`snap.ins > lp`), redirect plain entries holding:
    //    - an unguarded `CONV i64.int(x)` -> `x` (when `x` is not a PHI)
    //    - an unguarded `int ADD(a, b)` when a matching `i64 ADD(a_i64, b_i64)` already
    //      exists before the snapshot (like `2 * c` and `2 * c + 1` in `twoBlocks`)
    //    - an unguarded snapshot-only `CONV narrow.int(x)` -> rewrite `r` in-place to
    //      `CONV narrow.i64(x)` (zero-cost on arm64).
    let int_to_i64_equiv = |buf: &IrBuf, r: IrRef| -> Option<IrRef> {
        if r.is_const() || r < IrRef::FIRST || buf.ty(r).is_phi() {
            return None;
        }
        let ins = buf.ins(r);
        if ins.op() == IrOp::CONV
            && !ins.t.is_guard()
            && ins.op2 == conv_i64_int
            && !ins.ref1().is_const()
            && !buf.ty(ins.ref1()).is_phi()
        {
            return Some(ins.ref1());
        }
        None
    };
    // Map `int ADD` in the body to its already-computed `i64 ADD` equivalent when present.
    let mut add_i64: Vec<(IrRef, IrRef)> = Vec::new();
    for &r in refs {
        if r <= lp || buf.ty(r).is_phi() {
            continue;
        }
        let ins = buf.ins(r);
        if ins.op() != IrOp::ADD || ins.t.base() != IrType::INT || ins.t.is_guard() {
            continue;
        }
        let equiv = |x: IrRef| -> Option<IrRef> {
            int_to_i64_equiv(buf, x)
                .or_else(|| add_i64.iter().find(|&&(k, _)| k == x).map(|&(_, v)| v))
        };
        let (a, b) = (ins.ref1(), ins.ref2());
        let (a_i64, b_i64) = if let (Some(ai), Some(bi)) = (equiv(a), equiv(b)) {
            (ai, bi)
        } else if let (Some(ai), Some(kb)) = (equiv(a), kint(buf, b)) {
            let Ok(ki) = buf.ki64(kb) else { continue };
            (ai, ki)
        } else if let (Some(ka), Some(bi)) = (kint(buf, a), equiv(b)) {
            let Ok(ki) = buf.ki64(ka) else { continue };
            (ki, bi)
        } else {
            continue;
        };
        // Find an already-emitted `i64 ADD(a_i64, b_i64)` in the body.
        let found = ((lp.0 + 1)..buf.nins().0).map(IrRef).find(|&cand| {
            let ci = buf.ins(cand);
            ci.op() == IrOp::ADD
                && ci.t.base() == IrType::I64
                && !ci.t.is_phi()
                && ((ci.ref1() == a_i64 && ci.ref2() == b_i64)
                    || (ci.ref1() == b_i64 && ci.ref2() == a_i64))
        });
        if let Some(wide) = found {
            add_i64.push((r, wide));
        }
    }
    for n in 0..buf.snaps().len() as u32 {
        let snap_ins = buf.snaps()[n as usize].ins;
        if snap_ins <= lp {
            continue;
        }
        let mut cursor = crate::ir::snap::Cursor::default();
        while let Some((idx, &entry)) = cursor.next(buf.snap_entries(n)) {
            if entry.flags() != 0 {
                continue;
            }
            let r = entry.value();
            if r.is_const() || r <= lp || buf.ty(r).is_phi() {
                continue;
            }
            if let Some(x) = int_to_i64_equiv(buf, r)
                && x < snap_ins
            {
                buf.snap_entries_mut(n)[idx] = entry.with_value(x);
                *changed = true;
                count += 1;
            } else if let Some(&(_, wide)) = add_i64.iter().find(|&&(k, _)| k == r) {
                let next_snap_ins = buf
                    .snaps()
                    .get(n as usize + 1)
                    .map_or(buf.nins(), |sn| sn.ins);
                if wide < snap_ins {
                    buf.snap_entries_mut(n)[idx] = entry.with_value(wide);
                    *changed = true;
                    count += 1;
                } else if wide == snap_ins
                    && IrRef(wide.0 + 1) <= next_snap_ins
                    && !crate::opt::dce::has_side_effect(buf.ins(wide))
                {
                    if let Some(snap_mut) = buf.snap_mut(n) {
                        snap_mut.ins = IrRef(wide.0 + 1);
                    }
                    buf.snap_entries_mut(n)[idx] = entry.with_value(wide);
                    *changed = true;
                    count += 1;
                }
            }
        }
    }
    // 3. Rewrite body-only snapshot-only `CONV narrow.int` -> `CONV narrow.i64` in place.
    let live = live_mask(buf, refs);
    for &r in refs {
        if r <= lp || !live[usize::from(r.ins_number())] {
            continue;
        }
        let ins = buf.ins(r);
        if ins.op() != IrOp::CONV
            || ins.t.is_guard()
            || ins.t.is_phi()
            || conv_dst(ins.op2).base() != IrType::INT
        {
            continue;
        }
        let src_ty = conv_src(ins.op2).base();
        if !matches!(src_ty, IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8) {
            continue;
        }
        // Only if NO live instruction reads `r` (only snapshots do).
        let used_by_live = refs.iter().any(|&u| {
            if u <= r || !live[usize::from(u.ins_number())] {
                return false;
            }
            let ui = buf.ins(u);
            let info = ui.op().info();
            (info.op1 == crate::ir::Operand::Ref && ui.op1 == r.0)
                || (info.op2 == crate::ir::Operand::Ref && ui.op2 == r.0)
        });
        if used_by_live {
            continue;
        }
        // Clear any dead readers of `r` so no dead instruction sees the widened type.
        for &u in refs {
            if u > r && !live[usize::from(u.ins_number())] && buf.op(u) != IrOp::NOP {
                let ui = buf.ins(u);
                let info = ui.op().info();
                if (info.op1 == crate::ir::Operand::Ref && ui.op1 == r.0)
                    || (info.op2 == crate::ir::Operand::Ref && ui.op2 == r.0)
                {
                    if let Some(slot) = buf.ins_mut(u) {
                        *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                    }
                }
            }
        }
        let src_ref = ins.ref1();
        let new_mode = conv_mode(src_ty, IrType::I64);
        if let Some(slot) = buf.ins_mut(r) {
            slot.t = IrType::I64;
            slot.op2 = new_mode;
            *changed = true;
            count += 1;
        }
        // Deduplicate any later identical `CONV src_ref src_ty.i64` in the body so RA keeps
        // both in one register instead of emitting a `mov` between identical copies.
        for &u in refs {
            if u <= r {
                continue;
            }
            let ui = buf.ins(u);
            if ui.op() == IrOp::CONV
                && ui.ref1() == src_ref
                && ui.op2 == new_mode
                && !ui.t.is_phi()
                && !ui.t.is_guard()
            {
                replace_uses(buf, u, r);
                if let Some(slot) = buf.ins_mut(u) {
                    *slot = crate::ir::IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                }
            }
        }
    }
    count
}

/// Unwraps a zero-extending `CONV u32.i64(CONV i64.u32(x))`, returning `(u32_i64_ref, x)`.
fn unwrap_u32_i64(buf: &IrBuf, r: IrRef) -> Option<(IrRef, IrRef)> {
    if r.is_const() || r < IrRef::FIRST {
        return None;
    }
    let ins = buf.ins(r);
    if ins.op() == IrOp::CONV && ins.op2 == conv_mode(IrType::U32, IrType::I64) {
        let mid = ins.ref1();
        if !mid.is_const() && mid >= IrRef::FIRST {
            let mi = buf.ins(mid);
            if mi.op() == IrOp::CONV && mi.op2 == conv_mode(IrType::I64, IrType::U32) {
                return Some((r, mi.ref1()));
            }
        }
    }
    None
}

/// Unwraps `CONV int.i64(x_int)` or `CONV i64.int(x_i64)` to compare underlying values across
/// `int`/`i64` arithmetic boundaries.
fn strip_int_conv(buf: &IrBuf, r: IrRef) -> IrRef {
    if r.is_const() || r < IrRef::FIRST {
        return r;
    }
    let ins = buf.ins(r);
    if ins.op() == IrOp::CONV {
        if ins.op2 == conv_mode(IrType::INT, IrType::I64)
            || ins.op2 == conv_mode(IrType::I64, IrType::INT)
        {
            return ins.ref1();
        }
        if ins.op2 == conv_mode(IrType::I32, IrType::INT) {
            let mid = ins.ref1();
            if !mid.is_const() && mid >= IrRef::FIRST {
                let mi = buf.ins(mid);
                if mi.op() == IrOp::CONV && mi.op2 == conv_mode(IrType::I64, IrType::I32) {
                    return mi.ref1();
                }
            }
        }
    }
    r
}

/// Matches `BAND(x, K)` or `BAND(K, x)` for `i64` constant `mask`, returning `x`.
fn match_band_k(buf: &IrBuf, r: IrRef, mask: u64) -> Option<IrRef> {
    if r.is_const() || r < IrRef::FIRST {
        return None;
    }
    let ins = buf.ins(r);
    if ins.op() != IrOp::BAND || ins.t.base() != IrType::I64 {
        return None;
    }
    if buf.const_raw(ins.ref2()) == Some(mask) {
        Some(ins.ref1())
    } else if buf.const_raw(ins.ref1()) == Some(mask) {
        Some(ins.ref2())
    } else {
        None
    }
}

/// Matches `BSHR(u32_i64(x), k)`, returning `(u32_i64_ref, x)`.
fn match_u32_bshr(buf: &IrBuf, r: IrRef, shift: u64) -> Option<(IrRef, IrRef)> {
    if r.is_const() || r < IrRef::FIRST {
        return None;
    }
    let ins = buf.ins(r);
    if ins.op() != IrOp::BSHR || ins.t.base() != IrType::I64 || buf.const_raw(ins.ref2()) != Some(shift) {
        return None;
    }
    unwrap_u32_i64(buf, ins.ref1())
}

/// Matches an `ADD`/`ADDOV` in `i64` or `int` (peeling `CONV int.i64`), returning `(a, b)` in
/// their `i64` (unwrapped) form.
fn match_add_operands(buf: &IrBuf, r: IrRef) -> Option<(IrRef, IrRef)> {
    let base = strip_int_conv(buf, r);
    if base.is_const() || base < IrRef::FIRST {
        return None;
    }
    let ins = buf.ins(base);
    if !matches!(ins.op(), IrOp::ADD | IrOp::ADDOV) {
        return None;
    }
    Some((strip_int_conv(buf, ins.ref1()), strip_int_conv(buf, ins.ref2())))
}

/// Recognises the standard 4-step 32-bit SWAR Hamming-weight sequence:
///   `x1 = x0 - ((u32(x0) >>> 1) & 0x55555555)`
///   `x2 = (x1 & 0x33333333) + ((u32(x1) >>> 2) & 0x33333333)`
///   `x3 = (x2 + (u32(x2) >>> 4)) & 0x0f0f0f0f`
///   `out = u32(x3 * 0x01010101) >>> 24`
/// and replaces `out` in-place with `IrOp::POPCNT(u32(x0), 64)` when the target has hardware
/// popcount. Exact for every integer `x0` (bits 32..63 never affect the low-32-bit weight).
fn fold_swar_popcnt(buf: &mut IrBuf, refs: &[IrRef], changed: &mut bool) -> usize {
    if !crate::target::popcnt() {
        return 0;
    }
    let mut folded = 0;
    for &r in refs {
        let ins = buf.ins(r);
        if ins.t.is_phi() || ins.t.is_guard() {
            continue;
        }
        // Step 4: `u32(MUL(x3, 0x01010101)) >>> 24`
        let Some((_, prod)) = match_u32_bshr(buf, r, 24) else {
            continue;
        };
        if prod.is_const() || prod < IrRef::FIRST {
            continue;
        }
        let pi = buf.ins(prod);
        if pi.op() != IrOp::MUL || pi.t.base() != IrType::I64 {
            continue;
        }
        let x3 = if buf.const_raw(pi.ref2()) == Some(0x0101_0101) {
            pi.ref1()
        } else if buf.const_raw(pi.ref1()) == Some(0x0101_0101) {
            pi.ref2()
        } else {
            continue;
        };
        // Step 3: `(x2 + (u32(x2) >>> 4)) & 0x0f0f0f0f`
        let Some(sum3) = match_band_k(buf, x3, 0x0f0f_0f0f) else {
            continue;
        };
        let Some((s3a, s3b)) = match_add_operands(buf, sum3) else {
            continue;
        };
        let x2 = if let Some((_, base)) = match_u32_bshr(buf, s3a, 4)
            && strip_int_conv(buf, base) == strip_int_conv(buf, s3b)
        {
            base
        } else if let Some((_, base)) = match_u32_bshr(buf, s3b, 4)
            && strip_int_conv(buf, base) == strip_int_conv(buf, s3a)
        {
            base
        } else {
            continue;
        };
        // Step 2: `(x1 & 0x33333333) + ((u32(x1) >>> 2) & 0x33333333)`
        let Some((s2a, s2b)) = match_add_operands(buf, x2) else {
            continue;
        };
        let (Some(m2a), Some(m2b)) = (
            match_band_k(buf, s2a, 0x3333_3333),
            match_band_k(buf, s2b, 0x3333_3333),
        ) else {
            continue;
        };
        let x1 = if let Some((_, base)) = match_u32_bshr(buf, m2a, 2)
            && strip_int_conv(buf, base) == strip_int_conv(buf, m2b)
        {
            base
        } else if let Some((_, base)) = match_u32_bshr(buf, m2b, 2)
            && strip_int_conv(buf, base) == strip_int_conv(buf, m2a)
        {
            base
        } else {
            continue;
        };
        // Step 1: `x0 - ((u32(x0) >>> 1) & 0x55555555)`
        let x1_base = strip_int_conv(buf, x1);
        if x1_base.is_const() || x1_base < IrRef::FIRST {
            continue;
        }
        let sub = buf.ins(x1_base);
        if !matches!(sub.op(), IrOp::SUB | IrOp::SUBOV) {
            continue;
        }
        let x0_lhs = strip_int_conv(buf, sub.ref1());
        let rhs = strip_int_conv(buf, sub.ref2());
        let Some(shr1) = match_band_k(buf, rhs, 0x5555_5555) else {
            continue;
        };
        let Some((u32_x0, x0_rhs)) = match_u32_bshr(buf, shr1, 1) else {
            continue;
        };
        if strip_int_conv(buf, x0_rhs) != x0_lhs || buf.ty(u32_x0).is_phi() {
            continue;
        }
        if let Some(slot) = buf.ins_mut(r) {
            *slot = crate::ir::IrIns::new(IrOp::POPCNT, IrType::I64, u32_x0.0, 64);
            *changed = true;
            folded += 1;
        }
    }
    folded
}

/// Replaces all non-PHI uses of `old` (defined after `new`) with `new`, including snapshot
/// entries. Only called when neither `old` nor `new` carries the `PHI` flag.
fn replace_uses(buf: &mut IrBuf, old: IrRef, new: IrRef) {
    debug_assert!(new < old && !buf.ty(new).is_phi());
    replace_uses_with_proven_lifetime(buf, old, new);
}

/// Like [`replace_uses`], but `new` may be a PHI operand. `old` must not be one.
/// The caller must prove that `new` dominates every rewritten use and snapshot. For
/// a carried left operand, its value for this iteration must still be available at
/// each of those points, not already overwritten by the right operand.
fn replace_uses_with_proven_lifetime(buf: &mut IrBuf, old: IrRef, new: IrRef) {
    debug_assert!(!buf.ty(old).is_phi());
    let end = buf.nins().0;
    for raw in (old.0 + 1)..end {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        if ins.op() == IrOp::PHI {
            continue;
        }
        let info = ins.op().info();
        if info.op1 == crate::ir::Operand::Ref && ins.op1 == old.0 {
            debug_assert!(new < r);
            if let Some(slot) = buf.ins_mut(r) {
                slot.op1 = new.0;
            }
        }
        if info.op2 == crate::ir::Operand::Ref && ins.op2 == old.0 {
            debug_assert!(new < r);
            if let Some(slot) = buf.ins_mut(r) {
                slot.op2 = new.0;
            }
        }
    }
    for n in 0..buf.snaps().len() as u32 {
        let snap = buf.snaps()[n as usize];
        if snap.ins <= old {
            continue;
        }
        for entry in buf.snap_values_mut(n) {
            if entry.value() == old {
                debug_assert!(new < snap.ins);
                *entry = entry.with_value(new);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use abi::Value;

    use super::*;
    use crate::ir::interp::{self, Config, Env, Outcome, Width};
    use crate::ir::parse::parse;
    use crate::ir::verify::verify;
    use crate::ir::{CallId, IrIns, REF_BIAS};

    /// `while i < n: s += 1; i += 1` after loop optimisation (r0 = n, r1 = s, r2 = i).
    fn count_loop(step: &str, guard: &str) -> String {
        format!(
            "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 int KINT {step}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 > int SLOAD #2 #0x1
0005 > + int ADDOV 0004 K006
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil {guard} 0005 0006
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0008 > nil LOOP
0009 > int ADDOV 0003 K004
snap 4 ins 0010 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0005 ]
0010 > int ADDOV 0005 K006
snap 5 ins 0011 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0010 ]
0011 > nil {guard} 0010 0006
0012 int PHI 0003 0009
0013 int PHI 0005 0010
"
        )
    }

    fn parsed(text: &str) -> IrBuf {
        let buf = parse(text).expect("parses");
        verify(&buf, None).expect("verifies");
        buf
    }

    #[test]
    fn the_counting_loop_increment_loses_its_overflow_check() {
        let mut buf = parsed(&count_loop("1", "LT"));
        assert_eq!(narrow(&mut buf), 1);
        verify(&buf, None).expect("narrowed verifies");
        let body = buf.ins(IrRef(REF_BIAS + 10));
        assert_eq!(body.op(), IrOp::ADD);
        assert!(!body.t.is_guard());
        // The pre-roll increment has no guard before it; `s += 1` has no bound.
        assert_eq!(buf.op(IrRef(REF_BIAS + 5)), IrOp::ADDOV);
        assert_eq!(buf.op(IrRef(REF_BIAS + 9)), IrOp::ADDOV);
        assert_eq!(buf.chain(IrOp::ADD), IrRef(REF_BIAS + 10));
    }

    #[test]
    fn unprovable_steps_keep_their_checks() {
        // A step of 2 against a variable bound, and a non-strict bound.
        for (step, guard) in [("2", "LT"), ("1", "LE")] {
            let mut buf = parsed(&count_loop(step, guard));
            assert_eq!(narrow(&mut buf), 0, "{step} {guard}");
        }
    }

    #[test]
    fn a_pre_roll_guard_alone_does_not_cover_a_loop_carried_value() {
        let text =
            count_loop("1", "LT").replace("0011 > nil LT 0010 0006", "0011 > nil LT 0009 0006");
        let mut buf = parse(&text).expect("parses");
        assert_eq!(narrow(&mut buf), 0);
    }

    #[test]
    fn constant_bounds_allow_larger_steps_and_subtraction() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 100
k K006 int KINT 7
k K008 int KINT -100
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > nil LE 0002 K004
0004 > int ADDOV 0002 K006
0005 > nil GT 0002 K008
0006 > int SUBOV 0002 K006
0007 > int ADDOV 0004 K006
snap 1 ins 0008 pc 1 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0006 1:0007 ]
";
        let mut buf = parsed(text);
        assert_eq!(narrow(&mut buf), 3);
        assert_eq!(buf.op(IrRef(REF_BIAS + 4)), IrOp::ADD);
        assert_eq!(buf.op(IrRef(REF_BIAS + 6)), IrOp::SUB);
        assert_eq!(buf.op(IrRef(REF_BIAS + 7)), IrOp::ADD);
    }

    #[test]
    fn masked_arithmetic_narrows_only_when_both_result_bounds_fit() {
        let text = format!(
            "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 8388608
k K006 int KINT 8388607
k K008 int KINT -8388608
k K010 int KINT -8388609
k K012 int KINT {}
k K014 int KINT {}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 int BAND 0002 K004
0004 int BAND K006 0002
0005 > int ADDOV 0003 0004
0006 > int SUBOV 0003 0004
0007 > int MULOV 0003 0004
0008 > int MULOV 0003 K008
0009 > int MULOV 0003 0003
0010 > int MULOV 0003 K010
0011 > int ADDOV 0003 K012
0012 > int SUBOV K014 0003
",
            Value::INT_MAX,
            Value::INT_MIN
        );
        let mut buf = parsed(&text);
        assert_eq!(narrow(&mut buf), 4);
        verify(&buf, None).expect("narrowed verifies");
        for (i, expected, guarded) in [
            (5, IrOp::ADD, false),
            (6, IrOp::SUB, false),
            (7, IrOp::MUL, false),
            (8, IrOp::MUL, false), // Lower product endpoint is exactly INT_MIN.
            (9, IrOp::MULOV, true), // Upper product endpoint is INT_MAX + 1.
            (10, IrOp::MULOV, true),
            (11, IrOp::ADDOV, true),
            (12, IrOp::SUBOV, true),
        ] {
            let ins = buf.ins(IrRef(REF_BIAS + i));
            assert_eq!(ins.op(), expected, "instruction {i}");
            assert_eq!(ins.t.is_guard(), guarded, "instruction {i}");
        }
    }

    #[test]
    fn word_store_bounds_follow_sign_extension_and_payload_bits() {
        let mut buf = parsed("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 int KINT 4
k K008 i64 KI64 -2147483648
k K010 i64 KI64 2147483647
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 i32 XLOAD 0000 #0x2
0003 int CONV 0002 i32.int
0004 int BXOR 0003 K004
0005 i64 CONV 0004 int.i64
0006 > nil GE 0005 K008
0007 > nil LE 0005 K010
0008 > int MULOV 0004 K006
0009 > i64 MULOV 0005 0005
0010 > nil LE 0009 K010
0011 u32 XLOAD 0001 #0x2
0012 i64 CONV 0011 u32.i64
0013 > i64 MULOV 0012 0012
0014 > nil LE 0012 K010
");
        narrow(&mut buf);
        verify(&buf, None).expect("narrowed word stores verify");
        let op = |n| buf.op(IrRef(REF_BIAS + n));
        assert_eq!([op(6), op(7), op(8), op(9)], [IrOp::NOP, IrOp::NOP, IrOp::MUL, IrOp::MUL]);
        // A signed square need not fit i32; even i64 is too small for every unsigned square.
        assert_eq!([op(10), op(13), op(14)], [IrOp::LE, IrOp::MULOV, IrOp::LE]);
    }

    #[test]
    fn word_guards_on_a_cached_widening_do_not_constrain_its_carried_input() {
        let mut buf = parsed("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 0
k K006 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > + int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
snap 1 ins 0004 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 ]
0004 > nil LOOP
0005 > nil GE 0003 K004
0006 > nil GE 0002 K006
0007 + int BNOT 0002
0008 int PHI 0002 0007
");
        narrow(&mut buf);
        verify(&buf, None).expect("narrowed loop verifies");
        assert_eq!(buf.op(IrRef(REF_BIAS + 6)), IrOp::GE);
    }

    #[test]
    fn word_index_sign_and_abc_merge_only_at_the_same_exit() {
        for (len, between, abc, expected) in [
            ("u32 XLOAD 0000 #0x2", "", "0006", IrOp::NOP),
            ("i32 XLOAD 0000 #0x2", "", "0006", IrOp::GE),
            ("u32 XLOAD 0000 #0x2", "snap 1 ins 0006 pc 1 top 0 depth 0 flags 0 count 0 mcofs 0 [ ]\n", "0006", IrOp::GE),
            ("u32 XLOAD 0000 #0x2", "0006 nil XSTORE 0000 0004\n", "0007", IrOp::GE),
        ] {
            let ty = &len[..3];
            let mut buf = parsed(&format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 0 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 {len}
0003 i64 CONV 0002 {ty}.i64
0004 i64 XLOAD 0001 #0x3
0005 > nil GE 0004 K004
{between}{abc} > nil ABC 0003 0004
"));
            narrow(&mut buf);
            verify(&buf, None).expect("narrowed bounds verify");
            assert_eq!(buf.op(IrRef(REF_BIAS + 5)), expected);
            assert_eq!(buf.op(buf.inst_refs().last().unwrap()), IrOp::ABC);
        }
    }

    #[test]
    fn bounded_division_bits_and_arithmetic_feed_later_checks() {
        let mut buf = parsed("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 256
k K006 i64 KI64 8
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 CLZ 0003 #64
0005 > int CONV 0004 i64.int
0006 i64 CTZ 0003 #32
0007 > int CONV 0006 i64.int
0008 u32 CONV 0003 i64.u32
0009 int CONV 0008 u32.int
0010 > int MOD 0002 K004
0011 > int PSAR 0002 K006
0012 > int FLOORDIV 0002 K004
0013 int MIN 0009 0010
0014 int MAX 0011 0012
0015 > int ABS 0014
0016 > int NEG 0002
0017 int ADD 0005 0007
0018 > int MULOV 0017 0013
0019 > int ADDOV 0018 0015
0020 > int SUBOV 0019 0009
0021 > int MULOV 0009 0009
");
        assert_eq!(narrow(&mut buf), 6);
        verify(&buf, None).expect("narrowed verifies");
        let ins = |n| buf.ins(IrRef(REF_BIAS + n));
        assert!(!ins(15).t.is_guard());
        assert!(ins(16).t.is_guard());
        for (n, op) in [(18, IrOp::MUL), (19, IrOp::ADD), (20, IrOp::SUB), (21, IrOp::MULOV)] {
            assert_eq!(ins(n).op(), op);
        }
    }

    #[test]
    fn only_dominating_signed_guards_exclude_int_min() {
        let mut buf = parsed(&format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT {}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int ABS 0002
0004 > nil LT K004 0002
0005 > int NEG 0002
0006 > int ABS 0002
", Value::INT_MIN));
        assert_eq!(narrow(&mut buf), 2);
        verify(&buf, None).expect("narrowed verifies");
        assert!(buf.ty(IrRef(REF_BIAS + 3)).is_guard());
        assert!(!buf.ty(IrRef(REF_BIAS + 5)).is_guard());
        assert!(!buf.ty(IrRef(REF_BIAS + 6)).is_guard());
    }

    #[test]
    fn a_pre_roll_mask_does_not_bound_the_carried_value() {
        let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 255
k K006 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 + int BAND 0002 K004
0004 > int ADDOV 0003 K006
snap 1 ins 0005 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 1:0004 ]
0005 > nil LOOP
0006 > int ADDOV 0003 K006
0007 + int BOR 0003 0002
0008 int PHI 0003 0007
";
        let mut buf = parsed(text);
        assert_eq!(narrow(&mut buf), 1);
        assert_eq!(buf.op(IrRef(REF_BIAS + 4)), IrOp::ADD);
        let body = buf.ins(IrRef(REF_BIAS + 6));
        assert_eq!(body.op(), IrOp::ADDOV);
        assert!(body.t.is_guard());
    }

    #[test]
    fn both_phi_inputs_must_exclude_int_min() {
        let text = format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT {}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > + int SLOAD #0 #0x1
0003 > nil GT 0002 K004
snap 1 ins 0004 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 ]
0004 > nil LOOP
0005 > int ABS 0002
0006 + int BNOT 0002
0007 > nil GT 0006 K004
0008 int PHI 0002 0006
", Value::INT_MIN);
        for (back, expected) in [("> nil GT 0006 K004", 1), ("nil NOP", 0)] {
            let mut buf = parsed(&text.replace("> nil GT 0006 K004", back));
            assert_eq!(narrow(&mut buf), expected);
            assert_eq!(buf.ty(IrRef(REF_BIAS + 5)).is_guard(), expected == 0);
            verify(&buf, None).expect("narrowed verifies");
        }
    }

    /// Memory as aligned words.
    #[derive(Default)]
    struct Frame(HashMap<u64, u64>);

    impl Env for Frame {
        fn load(&mut self, addr: u64, _width: Width) -> u64 {
            self.0.get(&addr).copied().unwrap_or(0)
        }
        fn store(&mut self, addr: u64, _width: Width, bits: u64) {
            self.0.insert(addr, bits);
        }
        fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
            0
        }
        fn call(&mut self, _id: CallId, _args: &[u64]) -> u64 {
            0
        }
        fn step(&mut self, _pc: u32) {}
        fn barrier(&mut self, _owner: u64) {}
    }

    /// `while i < n: s += 1; i += 1` as recorded (r0 = n, r1 = s, r2 = i), before loop
    /// optimisation.
    const COUNT_PRE_ROLL: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 > int SLOAD #2 #0x1
0005 > int ADDOV 0004 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil LT 0005 0006
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
";

    /// The recorded counter trace after loop optimisation, and narrowed too; both verified.
    fn count_loops(text: &str) -> (IrBuf, IrBuf) {
        let mut looped = parsed(text);
        let mut opt = crate::opt::Opt::new();
        let result = crate::opt::loop_::optimize(&mut looped, &mut opt);
        result.expect("loops");
        verify(&looped, None).expect("looped verifies");
        let mut narrowed = looped.clone();
        narrow(&mut narrowed);
        verify(&narrowed, None).expect("narrowed verifies");
        (looped, narrowed)
    }

    #[test]
    fn a_counter_in_step_with_a_bounded_one_is_narrowed_in_the_body() {
        let (looped, narrowed) = count_loops(COUNT_PRE_ROLL);
        let text = crate::ir::dump::dump(&narrowed);
        let l = narrowed.chain(IrOp::LOOP);
        // One pre-roll guard on `s - i + n`, then no overflow check left in the body.
        assert_eq!(narrowed.counter_bounds().len(), 1, "{text}");
        let guard = narrowed.counter_bounds()[0].guard;
        assert!(guard < l && narrowed.op(guard) == IrOp::LE, "{text}");
        for r in narrowed.inst_refs().filter(|r| *r > l) {
            assert_ne!(narrowed.op(r), IrOp::ADDOV, "{text}");
        }
        assert!(
            looped
                .inst_refs()
                .any(|r| r > l && looped.op(r) == IrOp::ADDOV),
            "{text}"
        );
    }

    #[test]
    fn counters_decreasing_together_lose_their_body_underflow_checks() {
        let plain = COUNT_PRE_ROLL.replace("ADDOV", "SUBOV").replace("nil LT", "nil GT");
        let (_, narrowed) = count_loops(&plain);
        let lp = narrowed.chain(IrOp::LOOP);
        let [bound] = narrowed.counter_bounds() else {
            panic!("expected one counter bound\n{}", crate::ir::dump::dump(&narrowed));
        };
        assert_eq!(bound.step, -1);
        assert!(bound.guard < lp && narrowed.op(bound.guard) == IrOp::GE);
        assert!(
            narrowed
                .inst_refs()
                .filter(|r| *r > lp)
                .all(|r| narrowed.op(r) != IrOp::SUBOV)
        );
    }

    #[test]
    fn narrowed_counters_agree_with_checked_ones() {
        let (looped, narrowed) = count_loops(COUNT_PRE_ROLL);
        let config = Config {
            base: 0x1000,
            th: 0x2000,
            max_iterations: 100,
        };
        let run = |buf: &IrBuf, n: i64, s: i64, i: i64| {
            let mut frame = Frame::default();
            for (slot, v) in [n, s, i].into_iter().enumerate() {
                let bits = Value::int(v).expect("immediate").to_bits();
                frame.store(0x1000 + 8 * slot as u64, Width::W64, bits);
            }
            match interp::run(buf, &mut frame, &config).expect("runs") {
                Outcome::Exit(exit) => (exit.kind, exit.pc, exit.slots, exit.iterations),
                Outcome::Limit { iterations } => panic!("limit after {iterations}"),
            }
        };
        // Far from the limit both leave at the loop's own bound.
        for (n, s, i) in [
            (10, 0, 0),
            (50, -7, 3),
            (Value::INT_MAX, 5, Value::INT_MAX - 9),
        ] {
            assert_eq!(
                run(&looped, n, s, i),
                run(&narrowed, n, s, i),
                "{n} {s} {i}"
            );
        }
        // Near it the narrowed loop leaves at its header, before any body iteration, with the
        // pre-roll's state: the interpreter goes on from there.
        let (kind, pc, slots, iterations) = run(&narrowed, 10, Value::INT_MAX - 3, 0);
        assert_eq!((kind, pc, iterations), (interp::ExitKind::Guard, 4, 0));
        let s = slots
            .iter()
            .find(|slot| slot.slot == 1)
            .expect("s restored");
        let expected = Value::int(Value::INT_MAX - 2).expect("immediate").to_bits();
        assert_eq!(s.bits, expected);
    }

    #[test]
    fn counted_products_check_the_rectangle_not_just_the_diagonal() {
        // i * (n - i): the two ends of the loop can both fit while its interior overflows.
        let plain = parsed("trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int SLOAD #1 #0x1
0004 > nil LT 0003 0002
snap 1 ins 0005 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0005 > nil LOOP
0006 > int SUBOV 0002 0003
0007 > int MULOV 0006 0003
0008 > + int ADDOV 0003 K004
snap 2 ins 0009 pc 8 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0007 ]
0009 > nil LT 0008 0002
0010 int PHI 0003 0008
");
        let mut predicated = plain.clone();
        narrow(&mut predicated);
        verify(&predicated, None).expect("predicated trace verifies");
        let lp = predicated.chain(IrOp::LOOP);
        assert!(predicated.chain(IrOp::MULOV) < lp && predicated.chain(IrOp::MUL) > lp);
        let run = |buf: &IrBuf, n, first| {
            let config = Config { base: 0x1000, th: 0x2000, max_iterations: 100 };
            let mut frame = Frame::default();
            for (slot, x) in [n, first].into_iter().enumerate() {
                frame.store(config.base + 8 * slot as u64, Width::W64, Value::int(x).unwrap().to_bits());
            }
            match interp::run(buf, &mut frame, &config).expect("executes") {
                Outcome::Exit(exit) => (exit.pc, exit.slots, exit.iterations),
                Outcome::Limit { .. } => panic!("did not exit"),
            }
        };
        for (n, first) in [(12, -3), (-8, -20), (1 << 32, (1 << 32) - 4)] {
            assert_eq!(run(&predicated, n, first), run(&plain, n, first));
        }
        let (pc, slots, iterations) = run(&predicated, 1 << 25, 1);
        assert_eq!((pc, iterations), (4, 0));
        assert_eq!(slots.iter().find(|s| s.slot == 1).unwrap().bits, Value::int(1).unwrap().to_bits());
    }

    /// Runs `buf` with int slots `values` (r0, r1, ...) until it exits.
    fn exit_of(buf: &IrBuf, values: &[i64]) -> (u32, Vec<interp::SlotValue>, u64) {
        let config = Config { base: 0x1000, th: 0x2000, max_iterations: 100 };
        let mut frame = Frame::default();
        for (slot, x) in values.iter().enumerate() {
            frame.store(config.base + 8 * slot as u64, Width::W64, Value::int(*x).unwrap().to_bits());
        }
        match interp::run(buf, &mut frame, &config).expect("executes") {
            Outcome::Exit(exit) => (exit.pc, exit.slots, exit.iterations),
            Outcome::Limit { .. } => panic!("did not exit"),
        }
    }

    #[test]
    fn strip_adds_can_reuse_earlier_increments_but_not_the_back_edge() {
        let [a, b, back, later] = [3, 5, 7, 9].map(|n| IrRef(REF_BIAS + n));
        let chain = [(a, -2), (b, -2), (back, -2)];
        assert_eq!(strip_intermediate(&chain, back, -4), Some(b));
        assert_eq!(strip_intermediate(&chain, b, -4), None);
        assert_eq!(strip_intermediate(&chain, later, -6), None);
    }

    #[test]
    fn widening_a_strided_index_preserves_an_independent_product_predicate() {
        // A two-step index j and a unit-stride product counter i. The snapshot also
        // observes j + 2, computed a second time from the wide index.
        let plain = parsed("trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 int KINT 2
k K008 i64 KI64 2
k K010 int KINT 201
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > int SLOAD #3 #0x1
0006 i64 CONV 0004 int.i64
0007 > + int ADDOV 0004 K006
0008 i64 ADD 0006 K008
0009 > nil LT 0003 0002
0010 > nil LT 0007 K010
snap 1 ins 0011 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0007 ]
0011 > nil LOOP
0012 i64 CONV 0007 int.i64
0013 int ADD 0007 K006
0014 i64 ADD 0012 K008
0015 > int MULOV 0003 0005
0016 > + int ADDOV 0003 K004
0017 + int ADD 0013 K006
snap 2 ins 0018 pc 8 top 6 depth 0 flags 0 count 0 mcofs 0 [ 1:0016 2:0017 4:0015 5:0014 ]
0018 > nil LT 0016 0002
0019 > nil LT 0017 K010
0020 int PHI 0007 0017
0021 int PHI 0003 0016
");
        let mut narrowed = plain.clone();
        narrow(&mut narrowed);
        verify(&narrowed, None).expect("mixed-width loop verifies");
        let lp = narrowed.chain(IrOp::LOOP);
        assert!(narrowed.chain(IrOp::MULOV) < lp && narrowed.chain(IrOp::MUL) > lp);
        let back = narrowed.inst_refs().find_map(|r| {
            let ins = narrowed.ins(r);
            (ins.op() == IrOp::PHI && ins.t.base() == IrType::I64).then(|| ins.ref2())
        }).expect("widened index");
        let snap = narrowed.snapshot_at(narrowed.chain(IrOp::LT)).unwrap();
        let mid = narrowed.snap_values(snap).find(|e| e.slot() == 5).unwrap().value();
        assert_eq!(mid, narrowed.ins(back).ref1());
        assert!(!narrowed.ty(mid).is_phi());
        for values in [[9, 1, 7, 5], [12, 0, 191, -13]] {
            assert_eq!(exit_of(&narrowed, &values), exit_of(&plain, &values));
        }
        // An overflowing endpoint must leave with the pre-roll index, not its back edge.
        let (pc, slots, iterations) = exit_of(&narrowed, &[10, 1, 0, 1 << 43]);
        assert_eq!((pc, iterations), (4, 0));
        assert_eq!(slots.iter().find(|s| s.slot == 2).unwrap().bits, Value::int(2).unwrap().to_bits());
    }

    #[test]
    fn unguarded_tail_restores_zero_extended_integers() {
        let mut buf = parsed("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 u32 CONV 0003 i64.u32
0005 i64 CONV 0004 u32.i64
snap 1 ins 0006 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ 0:0005 ]
");
        narrow(&mut buf);
        verify(&buf, None).expect("narrowed verifies");
        let (_, slots, _) = exit_of(&buf, &[-1]);
        assert_eq!(slots[0].bits, Value::int(i64::from(u32::MAX)).unwrap().to_bits());
    }

    #[test]
    fn ranges_flow_through_plain_sums_into_products_and_sign_guards() {
        // `d = (i + j) * (i + j + 1) + i` for j in [j0, n): `i + j` is already plain (an affine
        // counter sum), the product is checked and has a JavaScript sign guard.
        let plain = parsed("trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > nil LT 0003 0002
snap 1 ins 0006 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0006 > nil LOOP
0007 int ADD 0003 0004
0008 int ADD 0007 K004
snap 2 ins 0009 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0009 > int MULOV 0008 0007
0010 int BOR 0008 0007
0011 > nil GE 0010 K006
snap 3 ins 0012 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0012 > int ADDOV 0009 0004
0013 > + int ADDOV 0003 K004
snap 4 ins 0014 pc 8 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0013 3:0012 ]
0014 > nil LT 0013 0002
0015 int PHI 0003 0013
");
        let mut predicated = plain.clone();
        narrow(&mut predicated);
        verify(&predicated, None).expect("predicated trace verifies");
        let lp = predicated.chain(IrOp::LOOP);
        let body: Vec<IrIns> = predicated.inst_refs().filter(|&r| r > lp).map(|r| predicated.ins(r)).collect();
        assert!(!body.iter().any(|ins| matches!(ins.op(), IrOp::MULOV | IrOp::GE)), "{body:?}");
        assert!(!body.iter().any(|ins| ins.op() == IrOp::ADDOV && !ins.ref2().is_const()), "{body:?}");
        // In range both run the same iterations; the largest result here is
        // (2^23 - 2) * (2^23 - 1) + (2^23 - 8) = 2^46 - 2^24 - 6, just below the int limit.
        for values in [[12, 0, 3], [100, 5, 1000], [7, 0, 8_388_600]] {
            assert_eq!(exit_of(&predicated, &values), exit_of(&plain, &values), "{values:?}");
        }
        // A corner product beyond the int range, or a negative factor at the first iteration:
        // the predicated loop leaves at its header before any body iteration, with j as the
        // pre-roll left it.
        for values in [[7, 0, 8_388_602], [5, 0, -3]] {
            let (pc, slots, iterations) = exit_of(&predicated, &values);
            assert_eq!((pc, iterations), (4, 0), "{values:?}");
            assert_eq!(slots.iter().find(|s| s.slot == 1).unwrap().bits, Value::int(0).unwrap().to_bits());
        }
    }

    #[test]
    fn negations_and_shifts_of_ranged_differences_are_predicated() {
        // `d = (-(i - j)) * (-(i - j)) >> 1 + 1` for j in [j0, n): checked SUBOV, NEG, MULOV and
        // ADDOV in the body; the shift keeps the range.
        let plain = parsed("trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
k K006 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > nil LT 0003 0002
snap 1 ins 0006 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0006 > nil LOOP
0007 > int SUBOV 0004 0003
0008 > int NEG 0007
0009 > int MULOV 0008 0007
0010 > int PSAR 0009 K006
0011 > int ADDOV 0010 K004
0012 > + int ADDOV 0003 K004
snap 2 ins 0013 pc 8 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0012 3:0011 ]
0013 > nil LT 0012 0002
0014 int PHI 0003 0012
");
        let mut predicated = plain.clone();
        narrow(&mut predicated);
        verify(&predicated, None).expect("predicated trace verifies");
        let lp = predicated.chain(IrOp::LOOP);
        let body: Vec<IrIns> = predicated.inst_refs().filter(|&r| r > lp).map(|r| predicated.ins(r)).collect();
        assert!(!body.iter().any(|ins| matches!(ins.op(), IrOp::MULOV | IrOp::SUBOV)), "{body:?}");
        assert!(body.iter().any(|ins| ins.op() == IrOp::NEG && !ins.t.is_guard()), "{body:?}");
        for values in [[12, 0, 3], [9, 2, -40], [30, 0, 1_000_000]] {
            assert_eq!(exit_of(&predicated, &values), exit_of(&plain, &values), "{values:?}");
        }
        // i - j reaches INT_MIN at j = 2, whose negation overflows: the header refuses before
        // any iteration.
        let (pc, _, iterations) = exit_of(&predicated, &[3, 0, Value::INT_MIN + 2]);
        assert_eq!((pc, iterations), (4, 0));
    }

    #[test]
    fn narrowed_and_checked_loops_agree_up_to_the_int_limit() {
        let plain = parsed(&count_loop("1", "LT"));
        let mut narrowed = plain.clone();
        narrow(&mut narrowed);
        let config = Config {
            base: 0x1000,
            th: 0x2000,
            max_iterations: 100,
        };
        for (n, s, i) in [
            (Value::INT_MAX, 0, Value::INT_MAX - 5),
            (Value::INT_MAX, Value::INT_MAX - 3, 0),
            (10, 0, 0),
        ] {
            let run = |buf: &IrBuf| {
                let mut frame = Frame::default();
                for (slot, v) in [n, s, i].into_iter().enumerate() {
                    let bits = Value::int(v).expect("immediate").to_bits();
                    frame.store(0x1000 + 8 * slot as u64, Width::W64, bits);
                }
                match interp::run(buf, &mut frame, &config).expect("runs") {
                    Outcome::Exit(exit) => (exit.kind, exit.pc, exit.slots, exit.iterations),
                    Outcome::Limit { iterations } => panic!("limit after {iterations}"),
                }
            };
            assert_eq!(run(&plain), run(&narrowed), "{n} {s} {i}");
        }
    }
}
