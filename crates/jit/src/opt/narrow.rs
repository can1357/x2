//! Overflow-check narrowing (after LuaJIT's induction-variable narrowing, jit-study.md §1.6).
//!
//! An `ADDOV`/`SUBOV`/`MULOV` whose result provably stays in the immediate int range becomes a
//! plain `ADD`/`SUB`/`MUL`. Local operand bounds come from literals and nonnegative bit masks.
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
use crate::ir::{CounterBound, IrBuf, IrError, IrOp, IrRef, IrType, REF_BIAS, SnapEntry};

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

/// The bounds an int compare guard establishes (each guard gives one upper and one lower).
fn bounds_of(buf: &IrBuf, at: IrRef) -> Option<[Bound; 2]> {
    let ins = buf.ins(at);
    if !ins.t.is_guard() || buf.ty(ins.ref1()).base() != IrType::INT {
        return None;
    }
    let (a, b) = (ins.ref1(), ins.ref2());
    let (low, high, strict) = match ins.op() {
        IrOp::LT => (a, b, true),
        IrOp::LE => (a, b, false),
        IrOp::GT => (b, a, true),
        IrOp::GE => (b, a, false),
        _ => return None,
    };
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

/// Whether `x + delta` at `r` raises a counter in the loop body that a [`CounterBound`] keeps
/// in range: `x` is the counter's pre-roll value (the body reads it as the previous
/// iteration's) and `0 < delta <= step`.
fn counted(buf: &IrBuf, loop_ref: Option<IrRef>, r: IrRef, x: IrRef, delta: i64) -> bool {
    loop_ref.is_some_and(|l| r > l)
        && buf
            .counter_bounds()
            .iter()
            .any(|bound| bound.carried == x && 0 < delta && delta <= bound.step)
}

/// The slot `r` loads at the loop header: an `SLOAD`, or an `UNBOX` of one.
fn header_slot(buf: &IrBuf, r: IrRef) -> Option<u32> {
    if r.is_const() {
        return None;
    }
    let mut ins = buf.ins(r);
    if ins.op() == IrOp::UNBOX && !ins.ref1().is_const() {
        ins = buf.ins(ins.ref1());
    }
    (ins.op() == IrOp::SLOAD).then_some(u32::from(ins.op1))
}

/// A loop counter of the pre-roll: slot `slot` loaded as `first` at the header and left as
/// `last = first + step` in the loop snapshot.
#[derive(Clone, Copy, Debug)]
struct Counter {
    /// The slot.
    slot: u32,
    /// Its value at the header.
    first: IrRef,
    /// Its value at the end of the pre-roll.
    last: IrRef,
    /// The positive constant added.
    step: i64,
}

/// Bounds the loop counters that have no guard of their own (LuaJIT narrows only `FORL`
/// counters), before `LOOP` is emitted: the pre-roll `[FIRST, invar)` ends with the loop
/// snapshot `loopmap`.
///
/// A counter `i` (slot raised by a constant `k` per iteration) that a strict guard `i < n`
/// with a loop-invariant `n` bounds in the pre-roll (and so in every body copy) keeps any
/// other counter `s` raised by the same `k` in range: `s - i = c` stays the value it had at
/// the header, so in the body `s + k <= (n - 1 + c) + k`. One pre-roll guard `c + n <= MAX -
/// k + 1` (in `i64`, after the loop snapshot, which its exit restores; never copied into the
/// body) makes every body `s + k` overflow-free; each is recorded as a [`CounterBound`] for
/// [`narrow`]. Nothing happens in a pre-roll with a `CALLG` (it may rewrite the frame).
///
/// # Errors
/// The buffer is full.
pub fn bound_counters(buf: &mut IrBuf, invar: IrRef, loopmap: &[SnapEntry]) -> Result<(), IrError> {
    let pre_roll = || (IrRef::FIRST.0..invar.0).map(IrRef);
    if buf.regsp_mode() || pre_roll().any(|r| buf.op(r) == IrOp::CALLG) {
        return Ok(());
    }
    let entry_of = |slot: u32| {
        loopmap
            .iter()
            .find(|entry| !entry.is_frame() && !entry.is_store() && entry.slot() == slot)
            .map(|entry| entry.value())
    };
    let mut counters = Vec::new();
    for entry in loopmap {
        let last = entry.value();
        let value = !entry.is_frame() && !entry.is_store() && !last.is_const();
        if !value || last >= invar || buf.ty(last).base() != IrType::INT {
            continue;
        }
        let ins = buf.ins(last);
        if !matches!(ins.op(), IrOp::ADDOV | IrOp::ADD) {
            continue;
        }
        let Some(step) = kint(buf, ins.ref2()).filter(|step| *step > 0) else {
            continue;
        };
        let first = ins.ref1();
        if header_slot(buf, first) == Some(entry.slot()) && buf.ty(first).base() == IrType::INT {
            counters.push(Counter {
                slot: entry.slot(),
                first,
                last,
                step,
            });
        }
    }
    // The loop-invariant bounds: constants and slots the loop leaves alone.
    let fixed =
        |n: IrRef| n.is_const() || header_slot(buf, n).is_some_and(|slot| entry_of(slot).is_none());
    let guarded: Vec<(Counter, IrRef)> = pre_roll()
        .filter_map(|r| bounds_of(buf, r))
        .flatten()
        .filter(|b| b.upper && b.strict && fixed(b.n))
        .filter_map(|b| {
            let counter = counters.iter().find(|c| c.last == b.x)?;
            Some((*counter, b.n))
        })
        .collect();
    for s in &counters {
        let Some(&(i, n)) = guarded
            .iter()
            .find(|(i, _)| i.slot != s.slot && i.step == s.step)
        else {
            continue;
        };
        if guarded.iter().any(|(g, _)| g.slot == s.slot) {
            // Guarded itself: the plain rule narrows it.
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
        let limit = buf.ki64(Value::INT_MAX - s.step + 1)?;
        let guard = buf.emit(IrOp::LE, IrType::NIL.guarded(), sum.0, limit.0)?;
        buf.add_counter_bound(CounterBound {
            carried: s.last,
            step: s.step,
            guard,
        });
    }
    Ok(())
}

/// Bounds of an `int` operand at `at`. A body use of a pre-roll PHI left operand sees the
/// carried value, not necessarily the result of its defining instruction.
fn int_bounds(
    buf: &IrBuf,
    phis: &[(IrRef, IrRef)],
    loop_ref: Option<IrRef>,
    at: IrRef,
    r: IrRef,
) -> [i64; 2] {
    if let Some(k) = kint(buf, r) {
        return [k, k];
    }
    let ins = buf.ins(r);
    if ins.op() == IrOp::BAND
        && !loop_ref.is_some_and(|l| r < l && at > l && phis.iter().any(|&(left, _)| left == r))
    {
        for mask in [ins.ref1(), ins.ref2()] {
            if let Some(k) = kint(buf, mask).filter(|&k| k >= 0) {
                return [0, k];
            }
        }
    }
    [Value::INT_MIN, Value::INT_MAX]
}

fn bounds_fit(op: IrOp, [a_min, a_max]: [i64; 2], [b_min, b_max]: [i64; 2]) -> bool {
    // Int payload bounds leave room for sums and differences in i64, but not products.
    match op {
        IrOp::ADDOV => a_min + b_min >= Value::INT_MIN && a_max + b_max <= Value::INT_MAX,
        IrOp::SUBOV => a_min - b_max >= Value::INT_MIN && a_max - b_min <= Value::INT_MAX,
        IrOp::MULOV => {
            let range = i128::from(Value::INT_MIN)..=i128::from(Value::INT_MAX);
            [a_min, a_max].into_iter().all(|a| {
                [b_min, b_max]
                    .into_iter()
                    .all(|b| range.contains(&(i128::from(a) * i128::from(b))))
            })
        }
        _ => unreachable!("expected overflow-checking arithmetic"),
    }
}

/// Narrows provably safe `int` arithmetic and conversions before sinking and assembly;
/// in register mode it does nothing. Returns how many instructions were narrowed.
pub fn narrow(buf: &mut IrBuf) -> usize {
    if buf.regsp_mode() {
        return 0;
    }
    let refs: Vec<IrRef> = buf.inst_refs().collect();
    let loop_ref = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP);
    let bounds: Vec<Bound> = refs
        .iter()
        .filter_map(|r| bounds_of(buf, *r))
        .flatten()
        .collect();
    let phis: Vec<(IrRef, IrRef)> = refs
        .iter()
        .map(|r| buf.ins(*r))
        .filter(|ins| ins.op() == IrOp::PHI)
        .map(|ins| (ins.ref1(), ins.ref2()))
        .collect();
    let mut narrowed = Vec::new();
    for &r in &refs {
        let ins = buf.ins(r);
        if ins.t.base() != IrType::INT {
            continue;
        }
        let op = ins.op();
        let plain = match op {
            IrOp::ADDOV => IrOp::ADD,
            IrOp::SUBOV => IrOp::SUB,
            IrOp::MULOV => IrOp::MUL,
            _ => continue,
        };
        let (a, b) = (ins.ref1(), ins.ref2());
        let operand_bounds = |x| int_bounds(buf, &phis, loop_ref, r, x);
        let delta_proof = || {
            let step = match op {
                IrOp::ADDOV => kint(buf, b)
                    .map(|k| (a, k))
                    .or_else(|| kint(buf, a).map(|k| (b, k))),
                IrOp::SUBOV => kint(buf, b).map(|k| (a, -k)),
                _ => None,
            };
            step.is_some_and(|(x, delta)| {
                proven(buf, &bounds, &phis, loop_ref, r, x, delta)
                    || counted(buf, loop_ref, r, x, delta)
            })
        };
        if bounds_fit(op, operand_bounds(a), operand_bounds(b)) || delta_proof() {
            narrowed.push((r, plain));
        }
    }
    for &(r, plain) in &narrowed {
        if let Some(slot) = buf.ins_mut(r) {
            slot.o = plain as u8;
            slot.t = slot.t.without(IrType::GUARD);
        }
    }
    let mut changed = !narrowed.is_empty();
    let count = narrowed.len() + narrow_conv_guards(buf, &refs, &phis, &mut changed);
    if changed {
        buf.rebuild_chains();
    }
    count + loop_ref.map_or(0, |lp| predicate::run(buf, lp, &bounds, &phis))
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
        IrOp::CLZ | IrOp::CTZ => Width::U31,
        IrOp::BNOT if t == IrType::I64 => match width_of(buf, widths, ins.ref1()) {
            Width::I32 | Width::U31 => Width::I32,
            Width::Unknown => Width::Unknown,
            _ => Width::Any,
        },
        IrOp::BAND | IrOp::BOR | IrOp::BXOR if t == IrType::I64 => {
            let a = width_of(buf, widths, ins.ref1());
            let b = width_of(buf, widths, ins.ref2());
            Width::bitwise(ins.op(), a, b)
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

/// Propagates width facts across instructions and `PHI`s (fixed point) and eliminates
/// provably redundant `CONV i64.int` range guards as well as redundant `i64 -> i32/u32 -> i64`
/// sign/zero-extension chains whose input already satisfies that width across the loop.
fn narrow_conv_guards(
    buf: &mut IrBuf,
    refs: &[IrRef],
    phis: &[(IrRef, IrRef)],
    changed: &mut bool,
) -> usize {
    let n = (buf.nins().0 - REF_BIAS) as usize;
    let mut widths = vec![Width::Unknown; n];
    // Seed non-PHI definitions and iterate until PHI joins stabilize.
    for _ in 0..8 {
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
    let mut count = 0;
    for &r in refs {
        let ins = buf.ins(r);
        if ins.op() != IrOp::CONV {
            continue;
        }
        let mode = ins.op2;
        if mode == conv_mode(IrType::I64, IrType::INT) && ins.t.is_guard() {
            if width_of(buf, &widths, ins.ref1()).fits_int() {
                if let Some(slot) = buf.ins_mut(r) {
                    slot.t = slot.t.without(IrType::GUARD);
                    *changed = true;
                    count += 1;
                }
            }
            continue;
        }
        // If `r = CONV i32.i64 (CONV i64.i32 x)` (or `u32`), and `x` already has `I32` (or
        // `U32`) width across all iterations (including through `PHI`s), rewrite every non-PHI
        // use of `r` to `x`.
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
            let xw = width_of(buf, &widths, x);
            let redundant = if want_i32 { xw.is_i32() } else { xw.is_u32() };
            if redundant && !x.is_const() {
                // Only replace uses in the same section if `x` is a PHI operand (in the body,
                // a pre-roll PHI operand refers to the previous iteration's value; `r` itself
                // is already in the body if it depends on `x` after `LOOP`).
                replace_uses(buf, r, x);
                *changed = true;
                count += 1;
            }
        }
    }
    // If a `PHI int` is only carried for snapshots (no body instruction reads it) and its two
    // operands are unguarded `CONV i64.int` of a parallel `PHI i64`, point those snapshots at
    // the `i64` PHI operands instead and drop the redundant `int` PHI (exits box `i64`
    // directly as `BoxType::Wide`, and every value fits `int`).
    count += elide_snapshot_only_int_phis(buf, refs, phis, changed);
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
fn elide_snapshot_only_int_phis(
    buf: &mut IrBuf,
    refs: &[IrRef],
    phis: &[(IrRef, IrRef)],
    changed: &mut bool,
) -> usize {
    let mut dropped = 0;
    for &phi_ref in refs {
        let ins = buf.ins(phi_ref);
        if ins.op() != IrOp::PHI || ins.t.base() != IrType::INT {
            continue;
        }
        let (left, right) = (ins.ref1(), ins.ref2());
        let (Some(raw_left), Some(raw_right)) = (
            unguarded_int_source_i64(buf, left),
            unguarded_int_source_i64(buf, right),
        ) else {
            continue;
        };
        // Must have a matching `PHI i64` carrying `raw_left`/`raw_right`.
        if !phis.contains(&(raw_left, raw_right)) {
            continue;
        }
        // Only if the raw value provably fits immediate `int` (already guaranteed by
        // `unguarded_int_source_i64`, since `left` and `right` are unguarded `CONV -> int`).
        // Check that no non-PHI instruction in the trace reads `left` or `right`.
        let used_by_ins = refs.iter().any(|&r| {
            if r == phi_ref {
                return false;
            }
            let u = buf.ins(r);
            let info = u.op().info();
            (info.op1 == crate::ir::Operand::Ref && (u.op1 == left.0 || u.op1 == right.0))
                || (info.op2 == crate::ir::Operand::Ref && (u.op2 == left.0 || u.op2 == right.0))
        });
        if used_by_ins {
            continue;
        }
        // Only rewrite snapshots that do not contain deferred stores (`check_deferred_stores`
        // forbids `i64` entries alongside deferred field/inline stores) or `CALLG`.
        let has_deferred_or_callg = refs.iter().any(|&r| buf.op(r) == IrOp::CALLG)
            || (0..buf.snaps().len() as u32)
                .any(|n| buf.snap_entries(n).iter().any(|e| e.is_store()));
        if has_deferred_or_callg {
            continue;
        }
        // Verify that `raw_left` and `raw_right` are defined before every snapshot that names
        // `left` / `right`.
        let valid_snaps = (0..buf.snaps().len() as u32).all(|n| {
            let snap_ins = buf.snaps()[n as usize].ins;
            buf.snap_entries(n).iter().all(|e| {
                if e.is_frame() {
                    return true;
                }
                if e.value() == left {
                    raw_left < snap_ins
                } else if e.value() == right {
                    raw_right < snap_ins
                } else {
                    true
                }
            })
        });
        if !valid_snaps {
            continue;
        }
        // Rewrite snapshot entries from `left`/`right` to `raw_left`/`raw_right`, clear the
        // `PHI` flag on `left`/`right`, and NOP the `PHI` instruction.
        for n in 0..buf.snaps().len() as u32 {
            for entry in buf.snap_entries_mut(n) {
                if entry.is_frame() {
                    continue;
                }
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
    }
    dropped
}

/// Replaces all non-PHI uses of `old` (defined after `new`) with `new`, including snapshot
/// entries. Only called when neither `old` nor `new` carries the `PHI` flag.
fn replace_uses(buf: &mut IrBuf, old: IrRef, new: IrRef) {
    let end = buf.nins().0;
    for raw in (old.0 + 1)..end {
        let r = IrRef(raw);
        let ins = buf.ins(r);
        if ins.op() == IrOp::PHI {
            continue;
        }
        let info = ins.op().info();
        if info.op1 == crate::ir::Operand::Ref && ins.op1 == old.0 {
            if let Some(slot) = buf.ins_mut(r) {
                slot.op1 = new.0;
            }
        }
        if info.op2 == crate::ir::Operand::Ref && ins.op2 == old.0 {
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
        for entry in buf.snap_entries_mut(n) {
            if entry.is_frame() {
                continue;
            }
            if entry.value() == old {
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
    use crate::ir::{CallId, REF_BIAS};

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
        assert_eq!(narrow(&mut buf), 2);
        assert_eq!(buf.op(IrRef(REF_BIAS + 4)), IrOp::ADD);
        assert_eq!(buf.op(IrRef(REF_BIAS + 6)), IrOp::SUB);
        assert_eq!(buf.op(IrRef(REF_BIAS + 7)), IrOp::ADDOV);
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

    /// [`COUNT_PRE_ROLL`] after loop optimisation, and narrowed too; both verified.
    fn count_loops() -> (IrBuf, IrBuf) {
        let mut looped = parsed(COUNT_PRE_ROLL);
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
        let (looped, narrowed) = count_loops();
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
    fn narrowed_counters_agree_with_checked_ones() {
        let (looped, narrowed) = count_loops();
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
