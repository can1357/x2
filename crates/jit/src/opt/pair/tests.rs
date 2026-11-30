//! Tests of the pairing pass: what it pairs and moves, what it leaves, and differential runs
//! of paired against plain traces on the reference interpreter over special float values
//! (zeros, subnormals, negatives, infinities, NaN): the same exit, the same slots, bit for bit.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::*;
use crate::ir::CallId;
use crate::ir::dump::dump;
use crate::ir::interp::{self, Config, Env, Outcome, Width};
use crate::ir::parse::parse;
use crate::ir::types::canonical_f64;
use crate::ir::verify::verify;

const HEAD: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 flt KFLT 0x0000000000000000
k K006 flt KFLT 0x3ff0000000000000
k K008 flt KFLT 0x4049000000000000
0000 ptr BASE #0 #0
0001 ptr TH
";

/// Two interactions in a row, as an unrolled pair loop leaves them: `x = a*a + b`,
/// `m1 = 1.0 / (sqrt(x) * x)` under the guards `x >= 0` and `sqrt(x) * x != 0`, then the same
/// of `c` and `d`; the exits see the results so far.
fn straight() -> String {
    format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
0005 > flt SLOAD #3 #0x1
0006 flt MUL 0002 0002
0007 flt ADD 0006 0003
snap 1 ins 0008 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0008 > nil GE 0007 K004
0009 flt FPMATH 0007 sqrt
0010 flt MUL 0009 0007
snap 2 ins 0011 pc 2 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0009 ]
0011 > nil NE 0010 K004
0012 flt DIV K006 0010
0013 flt MUL 0004 0004
0014 flt ADD 0013 0005
snap 3 ins 0015 pc 3 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0009 5:0012 ]
0015 > nil GE 0014 K004
0016 flt FPMATH 0014 sqrt
0017 flt MUL 0016 0014
snap 4 ins 0018 pc 4 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0009 5:0012 6:0016 ]
0018 > nil NE 0017 K004
0019 flt DIV K006 0017
0020 flt ADD 0012 0019
snap 5 ins 0021 pc 5 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0009 5:0012 6:0016 7:0019 0:0020 ]
"
    )
}

/// `while x < 50.0: acc += sqrt(x) / y + sqrt(x + y) / y; x += 1.0` as the recorder leaves
/// it: slots `x`, `y`, `acc`.
fn looping() -> String {
    format!(
        "{HEAD}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0005 > nil GE 0002 K004
0006 flt FPMATH 0002 sqrt
0007 flt ADD 0002 0003
snap 2 ins 0008 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0008 > nil GE 0007 K004
0009 flt FPMATH 0007 sqrt
snap 3 ins 0010 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0010 > nil NE 0003 K004
0011 flt DIV 0006 0003
0012 flt DIV 0009 0003
0013 flt ADD 0011 0012
0014 flt ADD 0004 0013
0015 flt ADD 0002 K006
snap 4 ins 0016 pc 8 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0015 2:0014 ]
0016 > nil LT 0015 K008
snap 5 ins 0017 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0015 2:0014 ]
"
    )
}

fn load(text: &str) -> IrBuf {
    let buf = parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("{error:?}\n{text}"));
    buf
}

/// `buf` after the pass, verified; and the number of pairs it made.
fn paired(buf: &IrBuf) -> (IrBuf, usize) {
    let mut out = buf.clone();
    let pairs = pair(&mut out);
    verify(&out, None).unwrap_or_else(|error| panic!("{error:?}\n{}", dump(&out)));
    (out, pairs)
}

fn count(buf: &IrBuf, op: IrOp) -> usize {
    buf.inst_refs().filter(|&r| buf.op(r) == op).count()
}

/// The guards of `buf` in order: opcode, operand types and snapshot number.
fn guards(buf: &IrBuf) -> Vec<(IrOp, Option<u32>)> {
    buf.inst_refs()
        .filter(|&r| buf.ins(r).t.is_guard() && buf.op(r) != IrOp::SLOAD)
        .map(|r| (buf.op(r), buf.snapshot_at(r)))
        .collect()
}

/// Frame memory as a word map.
#[derive(Default)]
struct Memory(HashMap<u64, u64>);

impl Env for Memory {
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

const CONFIG: Config = Config {
    base: 0x1000,
    th: 0xf000,
    max_iterations: 200,
};

/// Runs `buf` on the float slots `slots`: how it left (kind, snapshot, pc) and the slots the
/// exit restores.
fn run(buf: &IrBuf, slots: &[f64]) -> String {
    let mut memory = Memory::default();
    for (slot, value) in slots.iter().enumerate() {
        memory.store(
            CONFIG.base + 8 * slot as u64,
            Width::W64,
            canonical_f64(value.to_bits()),
        );
    }
    match interp::run(buf, &mut memory, &CONFIG).expect("runs") {
        Outcome::Exit(exit) => {
            let slots: Vec<(u32, u64)> = exit.slots.iter().map(|s| (s.slot, s.bits)).collect();
            format!(
                "{:?} snap {} pc {} {slots:x?}",
                exit.kind, exit.snapno, exit.pc
            )
        }
        Outcome::Limit { iterations } => format!("limit {iterations}"),
    }
}

/// Values that take every path: both zeros, subnormals, negatives, huge and tiny normals,
/// infinities and NaN.
const SPECIAL: [f64; 14] = [
    0.0,
    -0.0,
    1.0,
    2.25,
    -3.0,
    5e-324,
    1e-310,
    2.225_073_858_507_201_4e-308,
    1e-160,
    1e155,
    1.797_693_134_862_315_7e308,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
];

#[test]
fn two_roots_and_two_quotients_become_one_pair_each() {
    let plain = load(&straight());
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 2, "{}", dump(&out));
    assert_eq!(count(&out, IrOp::FSQRT2), 1);
    assert_eq!(count(&out, IrOp::FDIV2), 1);
    assert_eq!(count(&out, IrOp::FHI), 2);
    assert_eq!(count(&out, IrOp::FPMATH) + count(&out, IrOp::DIV), 0);
    // Every guard is where it was, in the same order and under the same snapshot.
    assert_eq!(guards(&out), guards(&plain), "{}", dump(&out));
    // The second root's operand chain moved in front of the pair, which stands where the
    // first root stood: right after the first guard.
    let text = dump(&out);
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle}\n{text}"))
    };
    assert!(at("> nil GE 0007 K004") < at("flt MUL 0004 0004"), "{text}");
    assert!(at("flt MUL 0004 0004") < at(" FSQRT2 "), "{text}");
    assert!(at(" FSQRT2 ") < at("> nil NE "), "{text}");
    // Each `FHI` directly follows its pair.
    for r in out.inst_refs().filter(|&r| out.op(r) == IrOp::FHI) {
        assert_eq!(out.ins(r).op1, r.0 - 1);
    }
}

#[test]
fn paired_and_plain_traces_leave_the_same_bits() {
    let plain = load(&straight());
    let (out, _) = paired(&plain);
    let mut kinds = std::collections::HashSet::new();
    for a in SPECIAL {
        for b in SPECIAL {
            for c in SPECIAL {
                for d in SPECIAL {
                    let slots = [a, b, c, d];
                    let expected = run(&plain, &slots);
                    assert_eq!(run(&out, &slots), expected, "{slots:?}\n{}", dump(&out));
                    kinds.insert(expected.split(' ').take(3).collect::<Vec<_>>().join(" "));
                }
            }
        }
    }
    // Every guard failed for some input, and some input passed them all.
    assert_eq!(kinds.len(), 5, "{kinds:?}");
}

#[test]
fn a_loop_is_paired_in_its_pre_roll_and_in_its_body() {
    let mut plain = load(&looping());
    crate::opt::loop_::optimize(&mut plain, &mut crate::opt::Opt::new()).expect("loops");
    verify(&plain, None).expect("verifies");
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 4, "{}", dump(&out));
    assert_eq!(guards(&out), guards(&plain), "{}", dump(&out));
    // Two pairs on each side of `LOOP`, none across it.
    let loop_ref = out
        .inst_refs()
        .find(|&r| out.op(r) == IrOp::LOOP)
        .expect("a loop");
    for op in [IrOp::FSQRT2, IrOp::FDIV2] {
        let before = out
            .inst_refs()
            .filter(|&r| out.op(r) == op && r < loop_ref)
            .count();
        assert_eq!((before, count(&out, op)), (1, 2), "{op:?}\n{}", dump(&out));
    }
    for x in SPECIAL.into_iter().chain([47.5, 49.0, 3.0]) {
        for y in SPECIAL {
            let slots = [x, y, 0.5];
            assert_eq!(
                run(&out, &slots),
                run(&plain, &slots),
                "{slots:?}\n{}",
                dump(&out)
            );
        }
    }
}

#[test]
fn an_operation_that_depends_on_the_other_stays() {
    // `sqrt(sqrt(a) + b)`: the second root needs the first.
    let text = format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt FPMATH 0002 sqrt
0005 flt ADD 0004 0003
0006 flt FPMATH 0005 sqrt
0007 flt DIV 0003 0006
0008 flt DIV 0007 0002
snap 1 ins 0009 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 3:0008 ]
"
    );
    let plain = load(&text);
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 0);
    assert_eq!(dump(&out), dump(&plain));
}

#[test]
fn a_load_or_a_guarded_operation_between_them_does_not_move() {
    // The second root's operand is loaded after the first root: it cannot come first. The
    // third root's operand is there already, so the first pairs with the third.
    let text = format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt FPMATH 0002 sqrt
snap 1 ins 0005 pc 1 top 6 depth 0 flags 0 count 0 mcofs 0 [ 3:0004 ]
0005 > flt SLOAD #2 #0x1
0006 flt FPMATH 0005 sqrt
0007 flt FPMATH 0003 sqrt
snap 2 ins 0008 pc 2 top 6 depth 0 flags 0 count 0 mcofs 0 [ 3:0004 4:0006 5:0007 ]
"
    );
    let plain = load(&text);
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 1, "{}", dump(&out));
    assert_eq!(count(&out, IrOp::FPMATH), 1);
    for a in SPECIAL {
        for b in [4.0, -1.0, f64::NAN] {
            for c in [9.0, 0.0] {
                let slots = [a, b, c];
                assert_eq!(run(&out, &slots), run(&plain, &slots), "{slots:?}");
            }
        }
    }
}

#[test]
fn later_pairs_gather_behind_the_first() {
    // Four roots of four slots, each stored to its slot's exit state behind a guard: the
    // second pair moves up behind the first (its operands are loaded already).
    let mut text = format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
0005 > flt SLOAD #3 #0x1
"
    );
    let mut entries = String::new();
    for (k, slot) in (2..6).enumerate() {
        let guard = 6 + 2 * k;
        let _ = write!(
            text,
            "snap {} ins {guard:04} pc {} top 8 depth 0 flags 0 count 0 mcofs 0 [ {entries}]
{guard:04} > nil GE {slot:04} K004
{:04} flt FPMATH {slot:04} sqrt
",
            k + 1,
            k + 1,
            guard + 1
        );
        let _ = write!(entries, "{}:{:04} ", 4 + k, guard + 1);
    }
    let _ = writeln!(
        text,
        "snap 5 ins 0014 pc 5 top 8 depth 0 flags 0 count 0 mcofs 0 [ {entries}]"
    );
    let plain = load(&text);
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 2, "{}", dump(&out));
    assert_eq!(guards(&out), guards(&plain), "{}", dump(&out));
    let roots: Vec<IrRef> = out
        .inst_refs()
        .filter(|&r| out.op(r) == IrOp::FSQRT2)
        .collect();
    // Pair, its `FHI`, the next pair.
    assert_eq!(roots[1].0, roots[0].0 + 2, "{}", dump(&out));
    for a in SPECIAL {
        for b in [1.0, -1.0] {
            for c in [16.0, -0.0, f64::NAN] {
                for d in [2.0, -5e-324] {
                    let slots = [a, b, c, d];
                    assert_eq!(run(&out, &slots), run(&plain, &slots), "{slots:?}");
                }
            }
        }
    }
}

#[test]
fn divisions_follow_their_packed_producers() {
    let text = format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
0005 > flt SLOAD #3 #0x1
0006 flt FPMATH 0002 sqrt
0007 flt MUL 0002 0006
0008 flt DIV K006 0007
0009 flt FPMATH 0003 sqrt
0010 flt MUL 0003 0009
0011 flt DIV K006 0010
snap 1 ins 0012 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0008 5:0011 ]
0012 > nil GE 0004 K004
0013 flt FPMATH 0004 sqrt
0014 flt MUL 0004 0013
0015 flt DIV K006 0014
0016 flt FPMATH 0005 sqrt
0017 flt MUL 0005 0016
0018 flt DIV K006 0017
snap 2 ins 0019 pc 2 top 8 depth 0 flags 0 count 0 mcofs 0 [ 4:0008 5:0011 6:0015 7:0018 ]
"
    );
    let plain = load(&text);
    let (out, pairs) = paired(&plain);
    assert_eq!(pairs, 4);
    let packed: Vec<_> = out
        .inst_refs()
        .map(|r| out.op(r))
        .filter(|op| matches!(op, IrOp::FSQRT2 | IrOp::FDIV2))
        .collect();
    assert_eq!(
        packed,
        [IrOp::FSQRT2, IrOp::FDIV2, IrOp::FSQRT2, IrOp::FDIV2]
    );
    assert_eq!(guards(&out), guards(&plain));
    for a in SPECIAL {
        for c in SPECIAL {
            let slots = [a, f64::INFINITY, c, -0.0];
            assert_eq!(run(&out, &slots), run(&plain, &slots), "{slots:?}");
        }
    }
}

#[test]
fn the_verifier_holds_a_high_result_to_its_pair() {
    // An `FHI` reads the register its pair has just written: anything between them, or
    // anything else as its operand, is refused.
    let good = format!(
        "{HEAD}snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt FSQRT2 0002 0003
0005 flt FHI 0004
0006 flt ADD 0002 0003
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 3:0005 ]
"
    );
    load(&good);
    for (from, to) in [
        // Not adjacent.
        (
            "0005 flt FHI 0004\n0006 flt ADD 0002 0003",
            "0005 flt ADD 0002 0003\n0006 flt FHI 0004",
        ),
        // Of no pair.
        ("0004 flt FSQRT2 0002 0003", "0004 flt ADD 0002 0003"),
    ] {
        let text = good.replace(from, to).replace("3:0005", "3:0006");
        assert_ne!(text, good);
        let buf = parse(&text).expect("parses");
        let error = verify(&buf, None).expect_err("an FHI away from its pair");
        assert!(error.to_string().contains("FHI"), "{error}");
    }
    // A division pair takes its operands as two `CARG`s of floats.
    let text = good.replace("0004 flt FSQRT2 0002 0003", "0004 flt FDIV2 0002 0003");
    let buf = parse(&text).expect("parses");
    assert!(
        verify(&buf, None)
            .expect_err("FDIV2 of floats")
            .to_string()
            .contains("FDIV2")
    );
}

/// `while j < n: t = t + u[j] / (j + 1.0); j += 1` recorded as a strip of two iterations
/// (slots `n`, `j`, `t`; `u` at `0x8000`), so the second dividend is loaded behind the first
/// iteration's loop guard. `store` adds a store of the first dividend between the copies;
/// `chained` makes the second divisor read the first sum; `flags` marks the first loop guard's
/// snapshot.
fn strip(store: bool, chained: bool, flags: u8) -> String {
    let store = if store { "0013 nil XSTORE K012 0007\n" } else { "0013 nil NOP\n" };
    let divisor = if chained { "0020 flt ADD 0019 0012" } else { "0020 flt ADD 0019 K006" };
    format!(
        "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 flt KFLT 0x0000000000000000
k K006 flt KFLT 0x3ff0000000000000
k K008 int KINT 1
k K010 ptr KPTR 0x8000
k K012 ptr KPTR 0x9000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
0005 i64 CONV 0003 int.i64
0006 ptr AREF K010 0005
0007 flt XLOAD 0006 #0x3
0008 flt CONV 0003 int.flt
0009 flt ADD 0008 K006
0010 flt DIV 0007 0009
0011 nil NOP
0012 flt ADD 0004 0010
{store}0014 > int ADDOV 0003 K008
snap 1 ins 0015 pc 8 top 3 depth 0 flags {flags} count 0 mcofs 0 [ 1:0014 2:0012 ]
0015 > nil LT 0014 0002
snap 2 ins 0016 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0014 2:0012 ]
0016 i64 CONV 0014 int.i64
0017 ptr AREF K010 0016
0018 flt XLOAD 0017 #0x3
0019 flt CONV 0014 int.flt
{divisor}
0021 flt DIV 0018 0020
0022 flt ADD 0012 0021
0023 > int ADDOV 0014 K008
snap 3 ins 0024 pc 8 top 3 depth 0 flags 16 count 0 mcofs 0 [ 1:0023 2:0022 ]
0024 > nil LT 0023 0002
snap 4 ins 0025 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0023 2:0022 ]
"
    )
}

/// `strip(..)` after loop optimisation, verified.
fn looped(text: &str) -> IrBuf {
    let mut buf = load(text);
    crate::opt::loop_::optimize(&mut buf, &mut crate::opt::Opt::new()).expect("loops");
    verify(&buf, None).unwrap_or_else(|error| panic!("{error:?}\n{}", dump(&buf)));
    buf
}

/// `buf` after the pass with pairing across guards on or off, verified; and the pairs made.
fn paired_across(buf: &IrBuf, across: bool) -> (IrBuf, usize) {
    let mut out = buf.clone();
    let pairs = pair_with(&mut out, across);
    verify(&out, None).unwrap_or_else(|error| panic!("{error:?}\n{}", dump(&out)));
    (out, pairs)
}

/// Runs the strip loop `buf` from `n`, `j`, `t` over `u` and lets the interpreter finish from
/// its exit (the guest loop, in the same operation order): the final `j` and the bits of `t`.
fn settled(buf: &IrBuf, n: i64, j: i64, t: f64, u: &[f64]) -> (i64, u64) {
    use abi::Value;
    let mut memory = Memory::default();
    let int = |x: i64| Value::int(x).expect("immediate").to_bits();
    for (slot, bits) in [int(n), int(j), canonical_f64(t.to_bits())].into_iter().enumerate() {
        memory.store(CONFIG.base + 8 * slot as u64, Width::W64, bits);
    }
    for (k, x) in u.iter().enumerate() {
        memory.store(0x8000 + 8 * k as u64, Width::W64, x.to_bits());
    }
    let Outcome::Exit(exit) = interp::run(buf, &mut memory, &CONFIG).expect("runs") else {
        panic!("no exit\n{}", dump(buf));
    };
    assert!(exit.pc == 4 || exit.pc == 8, "{exit:?}");
    let slot = |s: u32, bits: u64| exit.slots.iter().find(|v| v.slot == s).map_or(bits, |v| v.bits);
    let mut j = Value::from_bits(slot(1, int(j))).as_int();
    let mut t = f64::from_bits(slot(2, canonical_f64(t.to_bits())));
    while j < n {
        t = t + u[j as usize] / (j as f64 + 1.0);
        j += 1;
    }
    (j, canonical_f64(t.to_bits()))
}

#[test]
fn strip_copies_pair_across_the_loop_guard_and_keep_the_sum_in_order() {
    let plain = looped(&strip(false, false, 16));
    assert_eq!(paired_across(&plain, false).1, 0, "{}", dump(&plain));
    let (out, pairs) = paired_across(&plain, true);
    // One pair in the pre-roll, one in the body.
    assert_eq!((pairs, count(&out, IrOp::FDIV2), count(&out, IrOp::DIV)), (2, 2, 0), "{}", dump(&out));
    // Lane 0 is added to the running sum first, then lane 1 to that: `(t + q0) + q1`.
    for r in out.inst_refs().filter(|&r| out.op(r) == IrOp::FDIV2) {
        let high = IrRef(r.0 + 1);
        assert_eq!((out.op(high), out.ins(high).op1), (IrOp::FHI, r.0));
        let sum_of = |lane: IrRef| {
            out.inst_refs()
                .find(|&s| out.op(s) == IrOp::ADD && [out.ins(s).op1, out.ins(s).op2].contains(&lane.0))
                .unwrap_or_else(|| panic!("no sum of {lane:?}\n{}", dump(&out)))
        };
        let (first, second) = (sum_of(r), sum_of(high));
        assert!(first < second, "{}", dump(&out));
        assert!([out.ins(second).op1, out.ins(second).op2].contains(&first.0), "{}", dump(&out));
    }
    // Every run, also one leaving through the second copy's loop guard (which now resumes
    // before the first copy), ends in the same state bit for bit, NaN, -0 and infinities
    // included.
    let u: Vec<f64> = SPECIAL.iter().chain(SPECIAL.iter()).copied().collect();
    for t in SPECIAL {
        for j in 0..3 {
            for n in j + 1..j + 10 {
                let expected = settled(&plain, n, j, t, &u);
                assert_eq!(settled(&out, n, j, t, &u), expected, "{n} {j} {t}\n{}", dump(&out));
            }
        }
    }
}

#[test]
fn a_store_a_dependence_or_a_flagged_exit_keeps_the_copies_apart() {
    for (text, why) in [
        (strip(true, false, 16), "a store between the copies cannot replay"),
        (strip(false, true, 16), "the second divisor reads the first sum"),
        (strip(false, false, 16 | 8), "a declined exit keeps its own snapshot"),
    ] {
        let plain = looped(&text);
        let (out, pairs) = paired_across(&plain, true);
        assert_eq!((pairs, count(&out, IrOp::FDIV2)), (0, 0), "{why}\n{}", dump(&out));
    }
}
