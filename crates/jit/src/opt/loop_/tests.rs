//! Loop optimisation tests: golden IR before and after for recorded iterations, the undo path,
//! and differential runs through the reference interpreter (the looping trace exits where
//! iterating the plain trace exits, restoring the same frame).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use abi::Value;

use super::{LoopError, optimize};
use crate::helpers::UNBOX_WIDE;
use crate::ir::dump::dump;
use crate::ir::interp::{self, Config, Env, ExitKind, Outcome, Width};
use crate::ir::parse::parse;
use crate::ir::verify::verify;
use crate::ir::{CallId, IrBuf, IrOp};
use crate::opt::Opt;

const HEADER: &str = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
";

const FIXED: &str = "0000 ptr BASE #0 #0
0001 ptr TH
";

/// A trace text from its constant lines and its instruction and snapshot lines.
fn trace(consts: &str, body: &str) -> String {
    format!("{HEADER}{consts}{FIXED}{body}")
}

/// `while i < n: s += i; i += 1` as the recorder leaves it before the loop optimisation:
/// r0 `n`, r1 `s`, r2 `i`.
fn count_plain() -> String {
    trace(
        "k K004 int KINT 1
",
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int SLOAD #2 #0x1
0004 > int ADDOV 0003 0002
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > int ADDOV 0003 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil GT 0006 0005
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
",
    )
}

/// [`count_plain`] after the loop optimisation.
fn count_looped() -> String {
    trace(
        "k K004 int KINT 1
",
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int SLOAD #2 #0x1
0004 > + int ADDOV 0003 0002
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > + int ADDOV 0003 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil GT 0006 0005
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0005 ]
0008 > nil LOOP
0009 > + int ADDOV 0005 0004
snap 4 ins 0010 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0005 ]
0010 > + int ADDOV 0005 K004
snap 5 ins 0011 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0010 ]
0011 > nil LT 0010 0006
snap 6 ins 0012 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0010 ]
0012 > nil POLL
0013 int PHI 0004 0009
0014 int PHI 0005 0010
",
    )
}

/// `while i < n: x = x * k + 1.0; i += 1` before the loop optimisation: r0 `n`, r1 `k`
/// (loop-invariant, its type guard hoists), r2 `x`, r3 `i`.
fn scale_plain() -> String {
    trace(
        "k K004 int KINT 1
k K006 flt KFLT 0x3ff0000000000000
",
        "snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #2 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt MUL 0003 0002
0005 flt ADD 0004 K006
snap 1 ins 0006 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 ]
0006 > int SLOAD #3 #0x1
0007 > int ADDOV 0006 K004
snap 2 ins 0008 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0007 ]
0008 > int SLOAD #0 #0x1
0009 > nil GT 0008 0007
snap 3 ins 0010 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0007 ]
",
    )
}

/// [`scale_plain`] after the loop optimisation: the `SLOAD`s of `k` and `n` (and their type
/// guards) stay in the pre-roll.
fn scale_looped() -> String {
    trace(
        "k K004 int KINT 1
k K006 flt KFLT 0x3ff0000000000000
",
        "snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #2 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt MUL 0003 0002
0005 + flt ADD 0004 K006
snap 1 ins 0006 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 ]
0006 > int SLOAD #3 #0x1
0007 > + int ADDOV 0006 K004
snap 2 ins 0008 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0007 ]
0008 > int SLOAD #0 #0x1
0009 > nil GT 0008 0007
snap 3 ins 0010 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0007 ]
0010 > nil LOOP
0011 flt MUL 0005 0003
0012 + flt ADD 0011 K006
snap 4 ins 0013 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 3:0007 ]
0013 > + int ADDOV 0007 K004
snap 5 ins 0014 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 3:0013 ]
0014 > nil LT 0013 0008
snap 6 ins 0015 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 3:0013 ]
0015 > nil POLL
0016 flt PHI 0005 0012
0017 int PHI 0007 0013
",
    )
}

/// `while i < n: a, b = b, a + b; i += 1`: r0 `n`, r1 `a`, r2 `b`, r3 `i`; `a` takes `b`'s
/// value, so the back edge copies PHIs into each other (they update at once).
fn fib_plain() -> String {
    trace(
        "k K004 int KINT 1
",
        "snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > int SLOAD #1 #0x1
0004 > int ADDOV 0003 0002
snap 1 ins 0005 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0002 2:0004 ]
0005 > int SLOAD #3 #0x1
0006 > int ADDOV 0005 K004
snap 2 ins 0007 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0002 2:0004 3:0006 ]
0007 > int SLOAD #0 #0x1
0008 > nil GT 0007 0006
snap 3 ins 0009 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0002 2:0004 3:0006 ]
",
    )
}

/// `while i < n: x = x * 0.5; i += 1` with `x` an int when the loop starts: the recorded
/// iteration loads `x` as an int and leaves a float in its slot.
fn unstable_plain() -> String {
    trace(
        "k K004 int KINT 1
k K006 flt KFLT 0x3fe0000000000000
",
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 flt CONV 0002 int.flt
0004 flt MUL 0003 K006
snap 1 ins 0005 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0005 > int SLOAD #2 #0x1
0006 > int ADDOV 0005 K004
snap 2 ins 0007 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0006 ]
0007 > int SLOAD #0 #0x1
0008 > nil GT 0007 0006
snap 3 ins 0009 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0006 ]
",
    )
}

/// A loop with a `CALLG` (r1 updated by the interpreter): the body loads every slot again after
/// its `CALLG`, and its snapshots there list only what the trace changed since.
fn callg_plain() -> String {
    trace(
        CALLG_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 nil CALLG K006
snap 2 ins 0005 pc 6 top 3 depth 0 flags 1 count 0 mcofs 0 [ ]
0005 > int SLOAD #2 #0x1
0006 > int ADDOV 0005 K004
snap 3 ins 0007 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0007 > int SLOAD #0 #0x1
0008 > nil GT 0007 0006
snap 4 ins 0009 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
",
    )
}

const CALLG_CONSTS: &str = "k K004 int KINT 1
k K006 u32 K32 5
";

/// [`callg_plain`] after the loop optimisation.
fn callg_looped() -> String {
    trace(
        CALLG_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 nil CALLG K006
snap 2 ins 0005 pc 6 top 3 depth 0 flags 1 count 0 mcofs 0 [ ]
0005 > int SLOAD #2 #0x1
0006 > + int ADDOV 0005 K004
snap 3 ins 0007 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0007 > int SLOAD #0 #0x1
0008 > nil GT 0007 0006
snap 4 ins 0009 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0009 > nil LOOP
0010 > int SLOAD #1 #0x1
0011 > int ADDOV 0010 K004
snap 5 ins 0012 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0006 ]
0012 nil CALLG K006
snap 6 ins 0013 pc 6 top 3 depth 0 flags 1 count 0 mcofs 0 [ ]
0013 > int SLOAD #2 #0x1
0014 > + int ADDOV 0013 K004
snap 7 ins 0015 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0014 ]
0015 > int SLOAD #0 #0x1
0016 > nil GT 0015 0014
snap 8 ins 0017 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0014 ]
0017 > nil POLL
0018 int PHI 0006 0014
",
    )
}

const FRAMED_CONSTS: &str = "k K004 int KINT 1
k K006 func KOBJ 0x100000001000
";

/// `while i < n: i = helper(i)` with `helper(x): return x + 1` inlined: r0 `n`, r2 `i`; the
/// callee's frame at slot 7 (`ret_dst` 2, resume pc 6, one argument) and its `ADDOV` guard on
/// a snapshot with the frame marker.
fn framed_plain() -> String {
    trace(
        FRAMED_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
snap 1 ins 0003 pc 1 top 9 depth 1 flags 0 count 0 mcofs 0 [ F7:K006/2/6/0/1 7:0002 ]
0003 > int ADDOV 0002 K004
snap 2 ins 0004 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]
0004 > int SLOAD #0 #0x1
0005 > nil GT 0004 0003
snap 3 ins 0006 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]
",
    )
}

/// [`framed_plain`] after the loop optimisation: the marker is copied as it is, the loop
/// frame's part completed from the loop snapshot.
fn framed_looped() -> String {
    trace(
        FRAMED_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
snap 1 ins 0003 pc 1 top 9 depth 1 flags 0 count 0 mcofs 0 [ F7:K006/2/6/0/1 7:0002 ]
0003 > + int ADDOV 0002 K004
snap 2 ins 0004 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]
0004 > int SLOAD #0 #0x1
0005 > nil GT 0004 0003
snap 3 ins 0006 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]
0006 > nil LOOP
snap 4 ins 0007 pc 1 top 9 depth 1 flags 0 count 0 mcofs 0 [ 2:0003 F7:K006/2/6/0/1 7:0003 ]
0007 > + int ADDOV 0003 K004
snap 5 ins 0008 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0007 ]
0008 > nil LT 0007 0004
snap 6 ins 0009 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0007 ]
0009 > nil POLL
0010 int PHI 0003 0007
",
    )
}

const WIDE_CONSTS: &str = "k K004 int KINT 1
k K006 i64 KI64 -9223372036854775808
";

/// `while i < n: s += i; i += 1` with `s` read as a wide int (the recorder's `load_wide`: `SLOAD
/// val`, `unbox_wide`, its refusal guard) and accumulated in `i64`: r0 `n`, r1 `s`, r2 `i`.
fn wide_plain() -> String {
    trace(
        WIDE_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #1 #0x0
0003 i64 CALLN 0002 call:74
0004 > nil NE 0003 K006
0005 > int SLOAD #2 #0x1
0006 i64 CONV 0005 int.i64
0007 > i64 ADDOV 0006 0003
snap 1 ins 0008 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 ]
0008 > int ADDOV 0005 K004
snap 2 ins 0009 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0008 ]
0009 > int SLOAD #0 #0x1
0010 > nil GT 0009 0008
snap 3 ins 0011 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0008 ]
",
    )
}

/// [`wide_plain`] after the loop optimisation: the load, `unbox_wide` and its guard stay in
/// the pre-roll; the body adds on the `i64` `PHI`.
fn wide_looped() -> String {
    trace(
        WIDE_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #1 #0x0
0003 i64 CALLN 0002 call:74
0004 > nil NE 0003 K006
0005 > int SLOAD #2 #0x1
0006 i64 CONV 0005 int.i64
0007 > + i64 ADDOV 0006 0003
snap 1 ins 0008 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 ]
0008 > + int ADDOV 0005 K004
snap 2 ins 0009 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0008 ]
0009 > int SLOAD #0 #0x1
0010 > nil GT 0009 0008
snap 3 ins 0011 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0008 ]
0011 > nil LOOP
0012 i64 CONV 0008 int.i64
0013 > + i64 ADDOV 0012 0007
snap 4 ins 0014 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0013 2:0008 ]
0014 > + int ADDOV 0008 K004
snap 5 ins 0015 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0013 2:0014 ]
0015 > nil LT 0014 0009
snap 6 ins 0016 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0013 2:0014 ]
0016 > nil POLL
0017 i64 PHI 0007 0013
0018 int PHI 0008 0014
",
    )
}

/// Parses and verifies `text`.
fn load(text: &str) -> IrBuf {
    let buf = parse(text).unwrap_or_else(|error| panic!("parse: {error}\n{text}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("verify: {error:?}\n{text}"));
    buf
}

/// The loop optimisation of `text`, verified.
fn looped(text: &str) -> IrBuf {
    let mut buf = load(text);
    optimize(&mut buf, &mut Opt::new()).unwrap_or_else(|error| panic!("{error:?}\n{text}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("verify: {error:?}\n{}", dump(&buf)));
    buf
}

/// Checks that `input` optimises to `expected`.
fn golden(input: &str, expected: &str) {
    let out = looped(input);
    let expected = load(expected);
    assert_eq!(dump(&out), dump(&expected), "\n--- got:\n{}", dump(&out));
}

#[test]
fn count_loop_gets_a_body_and_phis() {
    golden(&count_plain(), &count_looped());
}

#[test]
fn invariant_loads_and_guards_stay_in_the_pre_roll() {
    golden(&scale_plain(), &scale_looped());
    let out = looped(&scale_plain());
    let text = dump(&out);
    let body = &text[text.find("LOOP").expect("LOOP")..];
    assert!(!body.contains("SLOAD"), "no load in the body\n{text}");
}

#[test]
fn a_callg_reloads_slots_and_ends_the_snapshot_merge() {
    golden(&callg_plain(), &callg_looped());
}

#[test]
fn snapshots_inside_inlined_frames_keep_their_markers() {
    golden(&framed_plain(), &framed_looped());
}

#[test]
fn a_wide_accumulator_loops_on_its_i64_without_unboxing_again() {
    golden(&wide_plain(), &wide_looped());
    let out = looped(&wide_plain());
    let text = dump(&out);
    let body = &text[text.find("LOOP").expect("LOOP")..];
    assert!(!body.contains("CALLN"), "no unbox_wide in the body\n{text}");
    assert!(
        !body.contains("BOX"),
        "no box of the i64 in the body\n{text}"
    );
}

/// A pre-roll load that something besides `unbox_wide` reads is not forwarded as the `i64`.
#[test]
fn a_load_with_another_reader_is_not_forwarded_as_wide() {
    let text = trace(
        WIDE_CONSTS,
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #1 #0x0
0003 i64 CALLN 0002 call:74
0004 > nil NE 0003 K006
0005 > int UNBOX 0002 #0
0006 > int SLOAD #2 #0x1
0007 i64 CONV 0006 int.i64
0008 > i64 ADDOV 0007 0003
snap 1 ins 0009 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0008 2:0005 ]
",
    );
    let mut buf = load(&text);
    let before = dump(&buf);
    assert!(
        optimize(&mut buf, &mut Opt::new()).is_err(),
        "\n{}",
        dump(&buf)
    );
    assert_eq!(
        dump(&buf),
        before,
        "a failed loop leaves the trace unchanged"
    );
}

#[test]
fn values_carried_into_each_other_get_one_phi_each() {
    let out = looped(&fib_plain());
    let phis = out.inst_refs().filter(|&r| out.op(r) == IrOp::PHI).count();
    assert_eq!(phis, 3, "\n{}", dump(&out));
}

#[test]
fn a_type_unstable_slot_leaves_the_trace_unchanged() {
    let mut buf = load(&unstable_plain());
    let before = dump(&buf);
    let result = optimize(&mut buf, &mut Opt::new());
    assert_eq!(result, Err(LoopError::TypeInstability));
    assert_eq!(
        dump(&buf),
        before,
        "the undo restores the recorded iteration"
    );
    verify(&buf, None).expect("verifies");
}

#[test]
fn a_trace_without_a_loop_snapshot_is_refused() {
    let text = trace(
        "",
        "snap 0 ins 0002 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
",
    );
    let mut buf = load(&text);
    assert_eq!(
        optimize(&mut buf, &mut Opt::new()),
        Err(LoopError::NotALoop)
    );
    assert_eq!(dump(&buf), dump(&load(&text)));
}

// ── differential runs ──────────────────────────────────────────────────────────────────────

/// Where the frame's slot 0 is.
const FRAME: u64 = 0x1000;
/// Where the thread is (its poll word reads 0).
const THREAD: u64 = 0x8000;

/// Memory as a word map; unknown words read 0.
#[derive(Default)]
struct Memory {
    words: HashMap<u64, u64>,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        let word = self.words.get(&addr).copied().unwrap_or(0);
        match width {
            Width::W64 => word,
            _ => word & ((1_u64 << (width.bytes() * 8)) - 1),
        }
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.words.insert(addr, bits);
    }

    fn alloc(&mut self, op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("{} in a loop test", op.name())
    }

    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        assert_eq!(id, UNBOX_WIDE, "call {} in a loop test", id.0);
        unbox_wide(args[0]) as u64
    }

    fn step(&mut self, pc: u32) {
        panic!("CALLG at {pc} in a loop test")
    }

    fn barrier(&mut self, _owner: u64) {}
}

impl Memory {
    /// A frame holding `slots`.
    fn frame(slots: &[u64]) -> Self {
        let mut memory = Self::default();
        for (index, &bits) in slots.iter().enumerate() {
            memory.words.insert(FRAME + 8 * index as u64, bits);
        }
        memory
    }

    /// Writes the values an exit restores into the frame (a wide int outside the immediate
    /// range as a [`big`] int).
    fn restore(&mut self, exit: &interp::Exit) {
        for slot in &exit.slots {
            let bits = if slot.big {
                big(slot.bits as i64)
            } else {
                slot.bits
            };
            self.words.insert(FRAME + 8 * u64::from(slot.slot), bits);
        }
    }

    /// The frame's first `count` slots.
    fn slots(&self, count: usize) -> Vec<u64> {
        (0..count)
            .map(|index| {
                self.words
                    .get(&(FRAME + 8 * index as u64))
                    .copied()
                    .unwrap_or(0)
            })
            .collect()
    }
}

/// The values of the stand-in big ints, by their frame word.
static BIGS: LazyLock<Mutex<HashMap<u64, i64>>> = LazyLock::new(Mutex::default);

/// A big int `value` (outside the immediate range) in a test frame: a heap-tagged word that
/// the `unbox_wide` stand-in maps back to `value`.
fn big(value: i64) -> u64 {
    let bits = 0xfffe_0000_0000_0000 | (value as u64 & 0xffff_ffff_ffff);
    BIGS.lock().expect("big ints").insert(bits, value);
    bits
}

/// The `unbox_wide` helper on test frame words: an immediate int or a [`big`] int; `i64::MIN`
/// for anything else.
fn unbox_wide(bits: u64) -> i64 {
    let value = Value::from_bits(bits);
    if value.is_int() {
        return value.as_int();
    }
    BIGS.lock()
        .expect("big ints")
        .get(&bits)
        .copied()
        .unwrap_or(i64::MIN)
}

/// Runs `buf` once on `memory`.
fn run(buf: &IrBuf, memory: &mut Memory, max_iterations: u64) -> Outcome {
    let config = Config {
        base: FRAME,
        th: THREAD,
        max_iterations,
    };
    interp::run(buf, memory, &config)
        .unwrap_or_else(|error| panic!("interpreter: {error}\n{}", dump(buf)))
}

/// Where a run left the loop: the resume pc and the frame after the exit's restore; `None`
/// when it ran `limit` iterations without leaving.
type Left = Option<(u32, Vec<u64>)>;

/// Iterates the plain trace (each run is one iteration ending at the loop snapshot) from
/// `slots` until a guard exits, at most `limit` times.
fn iterate_plain(plain: &IrBuf, slots: &[u64], limit: u64) -> Left {
    let mut memory = Memory::frame(slots);
    for _ in 0..limit {
        let Outcome::Exit(exit) = run(plain, &mut memory, 1) else {
            panic!("a plain trace does not loop");
        };
        memory.restore(&exit);
        if exit.kind != ExitKind::End {
            assert_eq!(exit.kind, ExitKind::Guard);
            return Some((exit.pc, memory.slots(slots.len())));
        }
    }
    None
}

/// Runs the looping trace from `slots` for at most `limit` iterations.
fn run_looped(looped: &IrBuf, slots: &[u64], limit: u64) -> Left {
    let mut memory = Memory::frame(slots);
    match run(looped, &mut memory, limit) {
        Outcome::Exit(exit) => {
            assert_eq!(exit.kind, ExitKind::Guard, "a loop leaves through a guard");
            memory.restore(&exit);
            Some((exit.pc, memory.slots(slots.len())))
        }
        Outcome::Limit { .. } => None,
    }
}

/// A xorshift generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// An int in `low..high`.
    fn int(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next() % (high - low) as u64) as i64
    }

    /// A loop counter, a bound or an accumulator: small, negative, or near the immediate
    /// range's ends (so overflow guards exit too).
    fn value(&mut self) -> u64 {
        let v = match self.next() % 6 {
            0 => Value::INT_MAX - self.int(0, 40),
            1 => Value::INT_MIN + self.int(0, 40),
            2 => -self.int(0, 50),
            _ => self.int(0, 60),
        };
        Value::int(v).expect("immediate").to_bits()
    }

    /// A float frame value.
    fn float(&mut self) -> u64 {
        let pick = [
            0.0,
            -0.0,
            0.5,
            -1.25,
            3.0,
            1e300,
            -1e-300,
            f64::INFINITY,
            f64::NAN,
        ];
        let f = pick[(self.next() % pick.len() as u64) as usize];
        Value::from_f64(f).to_bits()
    }
}

/// Iterations a differential run allows.
const LIMIT: u64 = 200;

/// Checks that the loop optimisation of `plain` leaves the loop where iterating `plain`
/// leaves it, for frames from `frame`.
fn differential(plain: &str, frame: impl Fn(&mut Rng) -> Vec<u64>) {
    let plain = load(plain);
    let mut optimised = plain.clone();
    optimize(&mut optimised, &mut Opt::new()).expect("optimises");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200 {
        let slots = frame(&mut rng);
        // The looping run's limit counts back edges: the pre-roll plus `LIMIT` body runs.
        let expected = iterate_plain(&plain, &slots, LIMIT + 1);
        let got = run_looped(&optimised, &slots, LIMIT);
        assert_eq!(
            got,
            expected,
            "frame {slots:x?}\n--- plain:\n{}\n--- looped:\n{}",
            dump(&plain),
            dump(&optimised)
        );
    }
}

#[test]
fn count_loop_exits_like_the_plain_trace() {
    differential(&count_plain(), |rng| {
        vec![rng.value(), rng.value(), rng.value()]
    });
}

#[test]
fn float_loop_exits_like_the_plain_trace() {
    differential(&scale_plain(), |rng| {
        let k = if rng.next() % 5 == 0 {
            rng.value()
        } else {
            rng.float()
        };
        let x = if rng.next() % 5 == 0 {
            rng.value()
        } else {
            rng.float()
        };
        vec![rng.value(), k, x, rng.value()]
    });
}

/// The wide accumulator from immediates near the range's ends (crossing 2**46 in the loop),
/// from big ints near 2**46, 2**62 and 2**63 - 1 (crossing 2**63 exits) and below -2**46.
#[test]
fn wide_loop_exits_like_the_plain_trace() {
    differential(&wide_plain(), |rng| {
        let s = match rng.next() % 5 {
            0 => rng.value(),
            1 => big((1 << 46) + rng.int(0, 100)),
            2 => big((1 << 62) + rng.int(0, 1000)),
            3 => big(i64::MAX - rng.int(0, 2000)),
            _ => big(-(1 << 46) - 1 - rng.int(0, 40)),
        };
        let small = |rng: &mut Rng| Value::int(rng.int(0, 60)).expect("immediate").to_bits();
        vec![small(rng), s, small(rng)]
    });
}

#[test]
fn swapping_loop_exits_like_the_plain_trace() {
    differential(&fib_plain(), |rng| {
        vec![rng.value(), rng.value(), rng.value(), rng.value()]
    });
}

#[test]
fn framed_loop_exits_like_the_plain_trace() {
    differential(&framed_plain(), |rng| {
        vec![rng.value(), rng.value(), rng.value()]
    });
}
