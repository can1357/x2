//! Overflow-check narrowing (after LuaJIT's induction-variable narrowing, jit-study.md §1.6).
//!
//! An `ADDOV x, k` or `SUBOV x, k` with a constant `k` whose result provably stays in
//! the immediate int range becomes a plain `ADD`/`SUB` (one overflow branch less per loop
//! iteration, e.g. `i += 1` under `while i < n`).
//!
//! The proof is a guard on `x` against an int bound `n` that holds whenever the instruction
//! runs: `x < n` gives `x + 1 <= n <= INT_MAX` (and `x + k` for a constant `n` with
//! `n - 1 + k <= INT_MAX`); `x <= n` needs a constant `n`; `x > n` and `x >= n` bound
//! subtractions the same way. A guard holds at the instruction when it comes earlier in the
//! same part of the trace (pre-roll or loop body), or in the pre-roll on values the loop does
//! not change; for a loop-carried `x` (`PHI x, y`) used in the body it must hold for `x` in the
//! pre-roll and for `y` in the body, against the same loop-invariant bound, since `x` at the
//! start of each iteration is one of those two.
//!
//! A counter without a guard of its own (`s += 1` beside `i += 1` under `while i < n`) is
//! bounded through the guarded one ([`bound_counters`], jit-ir.md §11.5).

use abi::Value;

use crate::ir::ops::conv_mode;
use crate::ir::types::int_raw;
use crate::ir::{CounterBound, IrBuf, IrError, IrOp, IrRef, IrType, SnapEntry};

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

/// Narrows every provably safe `ADDOV`/`SUBOV` with a constant operand to `ADD`/`SUB` (before
/// sinking and assembly; in register mode it does nothing). Returns how many were narrowed.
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
        let (plain, sign) = match ins.op() {
            IrOp::ADDOV => (IrOp::ADD, 1),
            IrOp::SUBOV => (IrOp::SUB, -1),
            _ => continue,
        };
        let (x, k) = if let Some(k) = kint(buf, ins.ref2()) {
            (ins.ref1(), k)
        } else if let (IrOp::ADDOV, Some(k)) = (ins.op(), kint(buf, ins.ref1())) {
            (ins.ref2(), k)
        } else {
            continue;
        };
        let delta = sign * k;
        if delta == 0
            || proven(buf, &bounds, &phis, loop_ref, r, x, delta)
            || counted(buf, loop_ref, r, x, delta)
        {
            narrowed.push((r, plain));
        }
    }
    for &(r, plain) in &narrowed {
        if let Some(slot) = buf.ins_mut(r) {
            slot.o = plain as u8;
            slot.t = slot.t.without(IrType::GUARD);
        }
    }
    if !narrowed.is_empty() {
        buf.rebuild_chains();
    }
    narrowed.len()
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
