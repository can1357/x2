//! Loop optimisation tests: golden IR before and after for recorded iterations, the undo path,
//! and differential runs through the reference interpreter (the looping trace exits where
//! iterating the plain trace exits, restoring the same frame).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use abi::Value;

use super::{LoopError, optimize, optimize_watching};
use crate::helpers::UNBOX_WIDE;
use crate::ir::dump::dump;
use crate::ir::interp::{self, Config, Env, ExitKind, Outcome, Width};
use crate::ir::parse::parse;
use crate::ir::verify::verify;
use crate::ir::{CallId, Field, IrBuf, IrOp};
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
0004 nil CALLG K006 #0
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
0004 nil CALLG K006 #0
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
0012 nil CALLG K006 #0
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

/// `while i < n: s += i; i += 1` with `s` read as a wide accumulator operand (`SLOAD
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
/// the pre-roll; the body adds on the `i64` `PHI`, and the preheader prepares the wide counter
/// and limit for `opt::narrow`.
fn wide_looped() -> String {
    trace(
        &format!("{WIDE_CONSTS}k K008 i64 KI64 1\n"),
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
0011 i64 ADD 0006 K008
0012 i64 CONV 0009 int.i64
snap 4 ins 0013 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0008 ]
0013 > nil LOOP
0014 i64 CONV 0008 int.i64
0015 > + i64 ADDOV 0014 0007
snap 5 ins 0016 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0015 2:0008 ]
0016 > + int ADDOV 0008 K004
snap 6 ins 0017 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0015 2:0016 ]
0017 > nil LT 0016 0009
snap 7 ins 0018 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0015 2:0016 ]
0018 > nil POLL
0019 i64 PHI 0007 0015
0020 int PHI 0008 0016
",
    )
}

/// Parses and verifies `text`.
fn load(text: &str) -> IrBuf {
    let buf = parse(text).unwrap_or_else(|error| panic!("parse: {error}\n{text}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("verify: {error:?}\n{text}"));
    buf
}

/// The last instruction mutates a load under `root`. Give the proof enough depth
/// to reach its address: the usual depth cap alone rejects both expressions.
fn assert_pre_roll_mutation(buf: &IrBuf, root: IrOp) {
    let invariant = |end| {
        let effects = super::PreRollEffects::new(buf, end);
        super::pre_roll_invariant(buf, end, &[], effects, buf.chain(root), 16)
    };
    let end = buf.nins();
    assert!(invariant(crate::ir::IrRef(end.0 - 1)), "\n{}", dump(buf));
    assert!(!invariant(end), "\n{}", dump(buf));
}

#[test]
fn list_reversal_changes_a_pre_roll_item() {
    let buf = load(&trace(
        "k K004 i64 KI64 0\nk K006 i64 KI64 2\n",
        "snap 0 ins 0002 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > list SLOAD #0 #0x1
0003 ptr FLOAD 0002 list.items
0004 ptr AREF 0003 K004
0005 val ALOAD 0004
0006 > int UNBOX 0005 #0
0007 ptr AREF 0003 K006
0008 nil LREV 0004 0007
snap 1 ins 0009 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
",
    ));
    assert_pre_roll_mutation(&buf, IrOp::UNBOX);
}

#[test]
fn atomic_writes_change_a_pre_roll_element() {
    for store in ["nil XASTORE 0005 K006", "nil ATSTORE 0005 0006", "i32 ATADD 0005 0006"] {
        let buf = load(&trace(
            "k K004 i64 KI64 0\nk K006 i64 KI64 1\n",
            &format!(
                "snap 0 ins 0002 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x1
0003 ptr FLOAD 0002 jsta.cell
0004 ptr FLOAD 0003 backing.data
0005 ptr AREF 0004 K004
0006 i32 XLOAD 0005 #0x2
0007 {store}
snap 1 ins 0008 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
"
            ),
        ));
        assert_pre_roll_mutation(&buf, IrOp::XLOAD);
    }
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
fn a_watched_guard_must_be_loop_invariant() {
    // `scale_plain` with a guard on `n` alone after its loop test.
    let text = scale_plain().replace(
        "snap 3 ins 0010",
        "0010 > nil GT 0008 K004\nsnap 3 ins 0011",
    );
    let guards =
        |buf: &IrBuf| -> Vec<_> { buf.inst_refs().filter(|&r| buf.op(r) == IrOp::GT).collect() };
    let plain = load(&text);
    let [varying, invariant] = guards(&plain)[..] else {
        panic!("two GT guards\n{text}");
    };
    // `n > i` is tested in every iteration: the loop is refused and the buffer left alone.
    let mut buf = load(&text);
    assert_eq!(
        optimize_watching(&mut buf, &mut Opt::new(), &[invariant, varying], None),
        Err(LoopError::Speculation)
    );
    assert_eq!(dump(&buf), dump(&plain));
    // `n > 1` stays in the pre-roll.
    let mut buf = load(&text);
    assert_eq!(
        optimize_watching(&mut buf, &mut Opt::new(), &[invariant], None),
        Ok(())
    );
    let out = dump(&buf);
    let body = &out[out.find("LOOP").expect("LOOP")..];
    // (The loop test's copy is canonicalised to `LT i n`.)
    assert!(body.contains(" LT ") && !body.contains(" GT "), "{out}");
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

/// `while 2 * i < n: d = 2 * i; i += 1` recorded from the header, where the next header's
/// `2 * i` is already computed at the end of the iteration: r0 `n`, r1 `i`, r2 `d`. The body's
/// copy of `d` is the pre-roll's `e` of the iteration before, a loop-carried value.
fn doubled_plain() -> String {
    trace(
        "k K004 int KINT 1
",
        "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > int ADDOV 0002 0002
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]
0004 > int ADDOV 0002 K004
snap 2 ins 0005 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0003 ]
0005 > int ADDOV 0004 0004
snap 3 ins 0006 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0003 ]
0006 > int SLOAD #0 #0x1
0007 > nil GT 0006 0005
snap 4 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0003 ]
",
    )
}

/// A body copy over a loop-carried value finds the recorded iteration's instruction that
/// computed it for the next iteration (LuaJIT's way to find loop-carried values): the body
/// doubles `i` once, and that pre-roll instruction becomes a `PHI`.
#[test]
fn a_body_copy_over_a_carried_value_reuses_the_recorded_next_value() {
    let out = looped(&doubled_plain());
    let text = dump(&out);
    let lp = out.chain(IrOp::LOOP);
    let doubles = out
        .inst_refs()
        .filter(|&r| r > lp && out.op(r) == IrOp::ADDOV && out.ins(r).op1 == out.ins(r).op2)
        .count();
    assert_eq!(doubles, 1, "the body doubles `i` once:\n{text}");
    assert!(
        out.inst_refs().any(|r| out.op(r) == IrOp::PHI && out.ins(r).op1 == 5 + crate::ir::REF_BIAS),
        "the pre-roll's next `2 * i` is carried:\n{text}"
    );
}

#[test]
fn a_carried_double_exits_like_the_plain_trace() {
    differential(&doubled_plain(), |rng| {
        vec![rng.value(), rng.value(), rng.value()]
    });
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

// ── range bounds (jit-ir.md §11.2) ─────────────────────────────────────────────────────────

/// Where the range iterator, the list and its items live in the range-bound tests.
const ITERATOR: u64 = 0x4000;
const LIST: u64 = 0x5000;
const ITEMS: u64 = 0x6000;

/// `for j in it: s += v[j]` over a range iterator `it` (r0), the list `v` (r1), `j` (r2) and
/// `s` (r3), as the recorder leaves it: `j` from its slot, the range bound of the first index
/// (0008–0020: the iterator's state, `GT step 0`, the step and the remaining count as `i64`,
/// `remaining - 1`, its product, `last`, `GE previous 0`, `ABC len last`; descending `LT step
/// 0`, `GE last 0`, `ABC len previous`, where `previous = current - step`), then the index and step
/// (`ITER_NEXT` at the loop's end). `extra` goes before the step.
fn range_plain(ascending: bool, extra: &str) -> String {
    let (sign, low, high) = if ascending {
        ("GT", "0018", "0017")
    } else {
        ("LT", "0017", "0018")
    };
    trace(
        "k K004 int KINT 0
k K006 int KINT 1
k K008 i64 KI64 0
k K010 i64 KI64 1
",
        &format!(
            "snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x1
0003 > int SLOAD #2 #0x1
0004 > list SLOAD #1 #0x1
0005 i64 FLOAD 0004 list.len
0006 i64 CONV 0003 int.i64
0007 > nil GE 0006 K008
0008 > int FLOAD 0002 rangeit.current
0009 > int FLOAD 0002 rangeit.step
0010 > int FLOAD 0002 rangeit.remaining
0011 > nil {sign} 0009 K004
0012 i64 CONV 0008 int.i64
0013 i64 CONV 0009 int.i64
0014 i64 CONV 0010 int.i64
0015 i64 SUB 0014 K010
0016 i64 MUL 0015 0013
0017 i64 ADD 0012 0016
0018 i64 SUB 0012 0013
0019 > nil GE {low} K008
0020 > nil ABC 0005 {high}
0021 > nil ABC 0005 0006
0022 ptr FLOAD 0004 list.items
0023 ptr AREF 0022 0006
0024 val ALOAD 0023
0025 > int UNBOX 0024 #0
0026 > int SLOAD #3 #0x1
0027 > int ADDOV 0026 0025
{extra}snap 1 ins 0028 pc 5 top 4 depth 0 flags 0 count 0 mcofs 0 [ 3:0027 ]
0028 > nil GT 0010 K004
0029 > int ADDOV 0008 0009
0030 int SUB 0010 K006
0031 ptr FREF 0002 rangeit.current
0032 nil FSTORE 0031 0029
0033 ptr FREF 0002 rangeit.remaining
0034 nil FSTORE 0033 0030
snap 2 ins 0035 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0008 3:0027 ]
"
        ),
    )
}

/// The bound [`range_plain`] records.
fn range_bound(ascending: bool, len: u16) -> crate::ir::RangeBound {
    let r = |n: u16| crate::ir::IrRef(0x8000 + n);
    crate::ir::RangeBound {
        iterator: r(2),
        len: r(len),
        current: r(3),
        shift: 0,
        ascending,
        members: [
            r(13),
            r(14),
            r(15),
            r(16),
            r(17),
            r(18),
            r(19),
            r(20),
        ],
    }
}

/// The optimiser the recorder uses: FOLD, CSE and the memory pass (a length the loop does not
/// store stays one ref).
fn range_opt() -> Opt {
    let mut opt = Opt::new();
    opt.set_mem(Box::new(crate::opt::mem::Mem::new(crate::helpers::table())));
    opt
}

/// [`range_plain`] parsed with its bound registered.
fn range_loaded(ascending: bool, extra: &str) -> IrBuf {
    let mut buf = load(&range_plain(ascending, extra));
    buf.add_range_bound(range_bound(ascending, 5));
    buf
}

/// The instructions of `buf`'s loop body with opcode `op`.
fn body_count(buf: &IrBuf, op: IrOp) -> usize {
    let refs: Vec<_> = buf.inst_refs().collect();
    let start = refs
        .iter()
        .position(|&r| buf.op(r) == IrOp::LOOP)
        .expect("a loop");
    refs[start..].iter().filter(|&&r| buf.op(r) == op).count()
}

#[test]
fn a_range_bound_removes_the_body_index_checks() {
    for ascending in [true, false] {
        let mut buf = range_loaded(ascending, "");
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        verify(&buf, None).unwrap_or_else(|error| panic!("{error:?}\n{}", dump(&buf)));
        assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
        assert_eq!(body_count(&buf, IrOp::GE), 0, "\n{}", dump(&buf));
        // Endpoint arithmetic with no remaining use is dead.
        crate::opt::dce::dce(&mut buf);
        assert_eq!(body_count(&buf, IrOp::MUL), 0, "\n{}", dump(&buf));
    }
}

/// A second step in the recorded strip, with a check of `item - 1` between steps. The
/// endpoint checks cover the unshifted item as well: `previous >= 1`, `last < len`.
fn shifted_range_group() -> String {
    range_plain(true, "")
        .replace("GE 0018 K008", "GE 0018 K010")
        .replace(
            "snap 2 ins 0035 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0008 3:0027 ]",
            "snap 2 ins 0035 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0008 3:0027 ]
0035 > int SUBOV 0008 K006
0036 i64 CONV 0035 int.i64
0037 > nil GE 0036 K008
0038 > nil ABC 0005 0036
snap 3 ins 0039 pc 5 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0008 3:0027 ]
0039 > nil GT 0030 K004
0040 > int ADDOV 0029 0009
0041 int SUB 0030 K006
0042 nil FSTORE 0031 0040
0043 nil FSTORE 0033 0041
0044 ptr AREF 0022 0036
0045 nil ASTORE 0044 0027
snap 4 ins 0046 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0029 3:0027 ]",
        )
}

fn shifted_group_loaded(text: &str) -> IrBuf {
    let mut buf = load(text);
    let mut bound = range_bound(true, 5);
    bound.shift = -1;
    buf.add_range_bound(bound);
    buf
}

fn optimize_shifted_group(text: &str) -> IrBuf {
    let mut buf = shifted_group_loaded(text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).unwrap_or_else(|error| panic!("{error:?}\n{}", dump(&buf)));
    buf
}

#[test]
fn shifted_range_bound_covers_the_consumed_items_of_a_strip() {
    let buf = optimize_shifted_group(&shifted_range_group());
    assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
    assert_eq!(body_count(&buf, IrOp::GE), 0, "\n{}", dump(&buf));
    assert_eq!(body_count(&buf, IrOp::FSTORE), 4, "\n{}", dump(&buf));
    assert_eq!(body_count(&buf, IrOp::ASTORE), 1, "\n{}", dump(&buf));
}

#[test]
fn shifted_range_bound_rejects_unproven_indices_and_updates() {
    for (from, to) in [
        // A future guard is not a proof that the not-yet-consumed index exists.
        ("SUBOV 0008 K006", "SUBOV 0029 K006"),
        // +1 lies outside the proved [-1, 0] offsets.
        ("SUBOV 0008 K006", "ADDOV 0008 K006"),
        // The closing slot need not carry the last successfully consumed item.
        ("[ 2:0029 3:0027 ]", "[ 2:0040 3:0027 ]"),
        // A wrapping progression or a remaining count that does not decrease.
        ("0040 > int ADDOV", "0040 int ADD"),
        ("0041 int SUB 0030 K006", "0041 int ADD 0030 K006"),
    ] {
        let buf = optimize_shifted_group(&shifted_range_group().replace(from, to));
        assert!(body_count(&buf, IrOp::ABC) > 0, "{to}\n{}", dump(&buf));
    }
}

#[test]
fn shifted_range_bound_rejects_mutating_calls_and_aliased_state_writes() {
    let group = shifted_range_group();
    for tail in [
        "0046 val CALLS 0002 call:3\nsnap 4 ins 0047",
        "0046 > obj SLOAD #3 #0x1\n0047 ptr FREF 0046 rangeit.remaining\n\
         0048 nil FSTORE 0047 K006\nsnap 4 ins 0049",
    ] {
        let buf = shifted_group_loaded(&group.replace("snap 4 ins 0046", tail));
        let iterator = buf.range_bounds()[0].iterator;
        assert!(super::range_items(&buf, buf.nins(), iterator).is_none(), "{tail}");
    }
}

#[test]
fn a_length_the_body_changes_keeps_the_checks() {
    // `v` grows by one each iteration: the body reads the stored length, not the pre-roll's.
    let extra = "0028 i64 ADD 0005 K010
0029 ptr FREF 0004 list.len
0030 nil FSTORE 0029 0028
";
    let text = range_plain(true, extra)
        .replace("snap 1 ins 0028", "snap 1 ins 0031")
        .replace("0028 > nil GT 0010 K004\n0029 > int ADDOV 0008 0009\n0030 int SUB 0010 K006\n0031 ptr FREF 0002 rangeit.current\n0032 nil FSTORE 0031 0029\n0033 ptr FREF 0002 rangeit.remaining\n0034 nil FSTORE 0033 0030\nsnap 2 ins 0035",
            "0031 > nil GT 0010 K004\n0032 > int ADDOV 0008 0009\n0033 int SUB 0010 K006\n0034 ptr FREF 0002 rangeit.current\n0035 nil FSTORE 0034 0032\n0036 ptr FREF 0002 rangeit.remaining\n0037 nil FSTORE 0036 0033\nsnap 2 ins 0038");
    let mut buf = load(&text);
    buf.add_range_bound(range_bound(true, 5));
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    assert!(body_count(&buf, IrOp::ABC) >= 1, "\n{}", dump(&buf));
}

/// One rotated iteration of `while i < n: item = v[i]; i += 2` (or `i > n; i -= 2`).
/// Like the recorder, the `ABC` checks the index before the update and the loop test.
fn counted_index_plain(ascending: bool, nonnegative: bool) -> String {
    let (step, cmp) = if ascending {
        ("ADDOV", "LT")
    } else {
        ("SUBOV", "GT")
    };
    let lower = if nonnegative {
        "> nil GE 0005 K006"
    } else {
        "nil NOP"
    };
    trace(
        "k K004 int KINT 2
k K006 i64 KI64 0
k K008 i64 KI64 1
",
        &format!("snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > list SLOAD #1 #0x1
0004 i64 FLOAD 0003 list.len
0005 i64 CONV 0002 int.i64
0006 {lower}
0007 > nil ABC 0004 0005
0008 ptr FLOAD 0003 list.items
0009 ptr AREF 0008 0005
0010 val ALOAD 0009
0011 > int UNBOX 0010 #0
snap 1 ins 0012 pc 5 top 4 depth 0 flags 0 count 0 mcofs 0 [ 3:0011 ]
0012 > int {step} 0002 K004
snap 2 ins 0013 pc 6 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 3:0011 ]
0013 > int SLOAD #0 #0x1
0014 > nil {cmp} 0012 0013
snap 3 ins 0015 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 3:0011 ]
"),
    )
}

#[test]
fn range_checks_hoist_for_checked_counters_in_both_directions() {
    for (ascending, nonnegative) in [(true, true), (true, false), (false, true)] {
        let mut buf = load(&counted_index_plain(ascending, nonnegative));
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        verify(&buf, None).expect("loop verifies");
        assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
        assert_eq!(body_count(&buf, IrOp::GE), 0, "\n{}", dump(&buf));
        let lp = buf.chain(IrOp::LOOP);
        let [bound] = buf.range_bounds() else {
            panic!("expected a range bound\n{}", dump(&buf));
        };
        assert_eq!(bound.ascending, ascending);
        // Ascending, the pre-roll's ABC of the exact index bounds its copies below.
        assert_eq!(bound.members[0] == crate::ir::IrRef::NONE_OPERAND, ascending);
        let guard = if ascending { bound.members[1] } else { bound.members[0] };
        assert_eq!(buf.op(guard), if ascending { IrOp::ULE } else { IrOp::GE });
        let snap = buf.snaps()[buf.snapshot_at(guard).expect("guard snapshot") as usize];
        assert_eq!((snap.pc, snap.nent), (4, 2));
        assert!(guard < lp);
    }
}

/// `while (i < n && v[i] === x) i++` entered at its step: one iteration steps `i`, tests it
/// against `n` and only then indexes with the value it tested.
#[test]
fn a_counter_tested_before_its_index_bounds_the_limit_itself() {
    let text = trace(
        "k K004 int KINT 1
",
        "snap 0 ins 0002 pc 9 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > list SLOAD #1 #0x1
0004 > int SLOAD #0 #0x1
0005 > int ADDOV 0002 K004
snap 1 ins 0006 pc 10 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 ]
0006 > nil LT 0005 0004
0007 i64 FLOAD 0003 list.len
0008 i64 CONV 0005 int.i64
snap 2 ins 0009 pc 12 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 ]
0009 > nil ABC 0007 0008
0010 ptr FLOAD 0003 list.items
0011 ptr AREF 0010 0008
0012 val ALOAD 0011
0013 > int UNBOX 0012 #0
snap 3 ins 0014 pc 9 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0013 ]
",
    );
    let mut buf = load(&text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
    let [bound] = buf.range_bounds() else {
        panic!("expected a range bound\n{}", dump(&buf));
    };
    // `i < n` admits the index itself: `n <= len`, not `n + 1 <= len`, which fails whenever
    // `n` is the length and gave the trace up.
    let guard = bound.members[1];
    assert_eq!(buf.op(guard), IrOp::ULE, "\n{}", dump(&buf));
    assert_eq!(buf.op(buf.ins(guard).ref1()), IrOp::CONV, "\n{}", dump(&buf));
}

#[test]
fn an_induction_bound_keeps_checks_for_a_changing_length() {
    let text = counted_index_plain(true, true).replace(
        "snap 3 ins 0015",
        "0015 i64 ADD 0004 K008\n0016 ptr FREF 0003 list.len\n0017 nil FSTORE 0016 0015\nsnap 3 ins 0018",
    );
    let mut buf = load(&text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    assert_eq!(body_count(&buf, IrOp::ABC), 1, "\n{}", dump(&buf));
    assert!(buf.range_bounds().is_empty());
}

#[test]
fn wrapping_updates_keep_their_body_bounds_checks() {
    for (ascending, checked, wrapping) in [(true, "ADDOV", "ADD"), (false, "SUBOV", "SUB")] {
        let checked = format!("> int {checked}");
        let text = counted_index_plain(ascending, true)
            .replace(checked.as_str(), &format!("int {wrapping}"));
        let mut buf = load(&text);
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        assert_eq!(body_count(&buf, IrOp::ABC), 1, "\n{}", dump(&buf));
        assert!(buf.range_bounds().is_empty());
    }
}

#[test]
fn an_induction_bound_failure_resumes_at_the_loop_header() {
    for (ascending, first, limit, next) in [(true, 0, 9, 2), (false, 7, -2, 5)] {
        let mut buf = load(&counted_index_plain(ascending, true));
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        let int = |v| Value::int(v).expect("immediate").to_bits();
        let list = crate::ir::types::box_bits(crate::ir::IrType::LIST, LIST).expect("box");
        let mut memory = Memory::frame(&[int(limit), list, int(first), int(0)]);
        memory.words.insert(LIST + u64::from(Field::ListLen.offset()), 8);
        memory.words.insert(LIST + u64::from(Field::ListItems.offset()), ITEMS);
        memory.words.insert(ITEMS + 8 * first as u64, int(42));
        let Outcome::Exit(exit) = run(&buf, &mut memory, LIMIT) else {
            panic!("expected an exit");
        };
        assert_eq!((exit.kind, exit.pc, exit.iterations), (ExitKind::Guard, 4, 0));
        memory.restore(&exit);
        assert_eq!(memory.slots(4), [int(limit), list, int(next), int(42)]);
    }
}

/// One rotated iteration of `while i < n: item = v[last - i]; i += 1`: the index falls as the
/// counter rises; r0 `n`, r1 `v`, r2 `i`, r3 `item`, r4 `last` (a slot the loop keeps).
fn falling_index_plain() -> String {
    trace(
        "k K004 int KINT 1\n",
        "snap 0 ins 0002 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > list SLOAD #1 #0x1
0004 i64 FLOAD 0003 list.len
0005 > int SLOAD #4 #0x1
0006 > int SUBOV 0005 0002
0007 i64 CONV 0006 int.i64
0008 > nil ABC 0004 0007
0009 ptr FLOAD 0003 list.items
0010 ptr AREF 0009 0007
0011 val ALOAD 0010
0012 > int UNBOX 0011 #0
snap 1 ins 0013 pc 5 top 5 depth 0 flags 0 count 0 mcofs 0 [ 3:0012 ]
0013 > int ADDOV 0002 K004
snap 2 ins 0014 pc 6 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0012 ]
0014 > int SLOAD #0 #0x1
0015 > nil LT 0013 0014
snap 3 ins 0016 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0012 ]
",
    )
}

/// Runs [`falling_index_plain`], optimised, over an eight-item list holding `20 + k` at `k`:
/// the exit's kind, pc and back edges, and the slots it restores.
fn run_falling(first: i64, limit: i64, last: i64) -> (ExitKind, u32, u64, Vec<u64>) {
    let mut buf = load(&falling_index_plain());
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&buf)));
    let int = |v| Value::int(v).expect("immediate").to_bits();
    let list = crate::ir::types::box_bits(crate::ir::IrType::LIST, LIST).expect("box");
    let mut memory = Memory::frame(&[int(limit), list, int(first), int(0), int(last)]);
    memory.words.insert(LIST + u64::from(Field::ListLen.offset()), 8);
    memory.words.insert(LIST + u64::from(Field::ListItems.offset()), ITEMS);
    for k in 0..8 {
        memory.words.insert(ITEMS + 8 * k, int(20 + k as i64));
    }
    let Outcome::Exit(exit) = run(&buf, &mut memory, LIMIT) else {
        panic!("expected an exit\n{}", dump(&buf));
    };
    memory.restore(&exit);
    (exit.kind, exit.pc, exit.iterations, memory.slots(5))
}

#[test]
fn a_falling_index_of_a_rising_counter_drops_the_body_checks() {
    let mut buf = load(&falling_index_plain());
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
    // The preheader guard `last + 1 >= n`: the largest admitted `i` is `n - 1`.
    let lp = buf.chain(IrOp::LOOP);
    let guards: Vec<_> = buf.inst_refs().filter(|&r| r < lp && buf.op(r) == IrOp::GE).collect();
    assert_eq!(guards.len(), 1, "\n{}", dump(&buf));
    let snap = buf.snaps()[buf.snapshot_at(guards[0]).expect("guard snapshot") as usize];
    assert_eq!(snap.pc, 4);
}

#[test]
fn a_falling_index_proof_leaves_the_loop_only_where_an_index_could_fail() {
    let int = |v| Value::int(v).expect("immediate").to_bits();
    let list = crate::ir::types::box_bits(crate::ir::IrType::LIST, LIST).expect("box");
    // `n <= last + 1`: every index from `last` down to `last - n + 1 >= 0` is read, and the
    // loop leaves at its test with the last item `v[last - n + 1]`.
    let (kind, pc, _, slots) = run_falling(0, 8, 7);
    assert_eq!((kind, pc), (ExitKind::Guard, 6));
    assert_eq!(slots, [int(8), list, int(8), int(20), int(7)]);
    let (kind, pc, _, slots) = run_falling(2, 5, 6);
    assert_eq!((kind, pc), (ExitKind::Guard, 6));
    assert_eq!(slots, [int(5), list, int(5), int(22), int(6)]);
    // `n > last + 1` would reach a negative index: the preheader guard leaves at the loop
    // header after the pre-roll, where the interpreter goes on and fails the check itself.
    let (kind, pc, iterations, slots) = run_falling(0, 9, 7);
    assert_eq!((kind, pc, iterations), (ExitKind::Guard, 4, 0));
    assert_eq!(slots, [int(9), list, int(1), int(27), int(7)]);
    // An index past the end fails the pre-roll's own check, before anything is read.
    let (kind, pc, iterations, slots) = run_falling(0, 3, 8);
    assert_eq!((kind, pc, iterations), (ExitKind::Guard, 4, 0));
    assert_eq!(slots, [int(3), list, int(0), int(0), int(8)]);
}

#[test]
fn a_falling_index_of_a_changing_value_keeps_its_checks() {
    // The loop writes `last` (r4 now the item read): the index is no fixed value minus the
    // counter.
    let text = falling_index_plain().replace(
        "snap 3 ins 0016 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0012 ]",
        "snap 3 ins 0016 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0012 4:0012 ]",
    );
    let mut buf = load(&text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    assert_eq!(body_count(&buf, IrOp::ABC), 1, "\n{}", dump(&buf));
}

/// Two recorded phases of `a[i] = a[i - 1]`, including the fixed view's independent
/// liveness check. `0026` reads through the same backing store `0018` just wrote.
fn typed_strip(ascending: bool) -> String {
    let (step, cmp) = if ascending { ("ADDOV", "LT") } else { ("SUBOV", "GT") };
    trace(
        "k K004 int KINT 1\nk K006 i64 KI64 0\n",
        &format!("snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > obj SLOAD #0 #0x1
0004 ptr FLOAD 0003 jsta.cell
0005 i64 FLOAD 0003 jsta.byte_end
0006 i64 FLOAD 0004 backing.byte_len
0007 > nil ULE 0005 0006
0008 i64 FLOAD 0003 jsta.length
0009 ptr FLOAD 0004 backing.data
0010 > int SUBOV 0002 K004
0011 i64 CONV 0010 int.i64
0012 > nil ABC 0008 0011
0013 ptr ADD 0009 0011
0014 u8 XLOAD 0013 #0x0
0015 i64 CONV 0002 int.i64
0016 > nil ABC 0008 0015
0017 ptr ADD 0009 0015
0018 nil XSTORE 0017 0014
0019 > int {step} 0002 K004
0020 > int SLOAD #1 #0x1
snap 1 ins 0021 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0019 ]
0021 > nil {cmp} 0019 0020
0022 int SUB 0019 K004
0023 i64 CONV 0022 int.i64
0024 > nil ABC 0008 0023
0025 ptr ADD 0009 0023
0026 u8 XLOAD 0025 #0x0
0027 i64 CONV 0019 int.i64
0028 > nil ABC 0008 0027
0029 ptr ADD 0009 0027
0030 nil XSTORE 0029 0026
0031 int {unchecked} 0019 K004
snap 2 ins 0032 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0031 ]
0032 > nil {cmp} 0031 0020
snap 3 ins 0033 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0031 ]
", unchecked = if ascending { "ADD" } else { "SUB" }),
    )
}

fn run_typed_strip(text: &str, first: i64, limit: i64, len: u64) -> (u32, i64, Memory) {
    let mut buf = load(text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&buf)));
    let obj = crate::ir::types::box_bits(crate::ir::IrType::OBJ, LIST).unwrap();
    let int = |v| Value::int(v).unwrap().to_bits();
    let mut mem = Memory::frame(&[obj, int(limit), int(first)]);
    mem.words.extend([
        (LIST + u64::from(Field::JsTaCell.offset()), ITERATOR),
        (LIST + u64::from(Field::JsTaByteEnd.offset()), len),
        (LIST + u64::from(Field::JsTaLength.offset()), len),
        (ITERATOR + u64::from(Field::BackingByteLen.offset()), len),
        (ITERATOR + u64::from(Field::BackingData.offset()), ITEMS),
    ]);
    for k in 0..8 { mem.words.insert(ITEMS + k, k + 20); }
    let Outcome::Exit(exit) = run(&buf, &mut mem, LIMIT) else { panic!("expected exit") };
    mem.restore(&exit);
    (exit.pc, Value::from_bits(mem.slots(3)[2]).as_int(), mem)
}

#[test]
fn induction_strips_keep_aliased_bytes_and_stop_at_both_edges() {
    for (asc, first, limit) in [(true, 1, 8), (false, 7, 0)] {
        let text = typed_strip(asc);
        let mut buf = load(&text);
        optimize(&mut buf, &mut range_opt()).unwrap();
        assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
        let (pc, i, mem) = run_typed_strip(&text, first, limit, 8);
        assert_eq!((pc, i), (6, limit));
        let bytes = (0..8).map(|k| mem.words[&(ITEMS + k)]).collect::<Vec<_>>();
        assert_eq!(bytes, if asc { vec![20; 8] } else { vec![20,20,21,22,23,24,25,26] });

        // One past either limit must leave at the header after just the pre-roll.
        let (pc, i, _) = run_typed_strip(&text, first, if asc { 9 } else { -1 }, 8);
        assert_eq!((pc, i), (4, if asc { 3 } else { 5 }));
    }
}

#[test]
fn induction_strips_require_a_prior_phase_guard_and_live_backing() {
    let text = typed_strip(true);
    // Move the middle loop test just after both of that phase's ABCs. The update
    // still cannot overflow, but the earlier accesses cannot use its future admission.
    let reordered = text
        .replace("0021 > nil LT 0019 0020", "0021 i64 CONV 0019 int.i64")
        .replace("0027 i64 CONV 0019 int.i64", "0027 > nil ABC 0008 0021")
        .replace("0028 > nil ABC 0008 0027", "0028 > nil LT 0019 0020")
        .replace("0029 ptr ADD 0009 0027", "0029 ptr ADD 0009 0021");
    let mut buf = load(&reordered);
    optimize(&mut buf, &mut range_opt()).unwrap();
    assert!(body_count(&buf, IrOp::ABC) > 0, "\n{}", dump(&buf));
    // `i + 1` can still be proved from the header, but requires limit + 1 <= len.
    let (pc, i, _) = run_typed_strip(&reordered, 1, 8, 8);
    assert_eq!((pc, i), (4, 3));

    // Shrink through the backing cell, not the view: its fixed count is unchanged.
    // The next body must exit at the live-view guard without performing another store.
    let shrink = text.replace("snap 3 ins 0033", "0033 ptr FREF 0004 backing.byte_len\n\
        0034 nil FSTORE 0033 K006\nsnap 3 ins 0035");
    let (pc, i, mem) = run_typed_strip(&shrink, 1, 8, 8);
    assert_eq!((pc, i, mem.words[&(ITEMS + 3)]), (4, 3, 23));

    for tail in [
        // An unknown raw pointer may point into the view header.
        "0033 nil XSTORE 0004 0026\nsnap 3 ins 0034",
        "0033 val CALLS 0003 call:3\nsnap 3 ins 0034",
    ] {
        let mut buf = load(&text.replace("snap 3 ins 0033", tail));
        optimize(&mut buf, &mut range_opt()).unwrap();
        assert!(body_count(&buf, IrOp::ABC) > 0, "{tail}\n{}", dump(&buf));
    }
}

#[test]
fn induction_view_length_limit_covers_only_nonpositive_shifts() {
    let text = typed_strip(true)
        .replace("0020 > int SLOAD #1 #0x1", "0020 > int CONV 0008 i64.int");
    let mut buf = load(&text);
    optimize(&mut buf, &mut range_opt()).unwrap();
    assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));

    // i < a.length cannot prove a[i + 1]. Keep that access checked rather than
    // install a preheader requiring length + 1 <= length on every entry.
    let ahead = text.replace("0010 > int SUBOV", "0010 > int ADDOV")
        .replace("0022 int SUB", "0022 > int ADDOV");
    let (pc, i, _) = run_typed_strip(&ahead, 1, 0, 8);
    assert_eq!((pc, i), (4, 7));
}

#[test]
fn induction_strips_preserve_shift_overflow_independently_of_view_bounds() {
    let text = typed_strip(true)
        .replace("k K006 i64 KI64 0", "k K006 i64 KI64 0\nk K008 int KINT 4")
        .replace("0010 > int SUBOV 0002 K004", "0010 > int ADDOV 0002 K008")
        .replace("0022 int SUB 0019 K004", "0022 > int ADDOV 0019 K008");
    // The i64 length covers even limit + 4. The *guest int* computation of i + 4 is
    // unchecked in the body only under `limit <= INT_MAX - 3`: past it the loop leaves at
    // the header after the pre-roll, before any body iteration could overflow.
    let max = Value::INT_MAX;
    let (pc, i, _) = run_typed_strip(&text, max - 6, max, max as u64 + 4);
    assert_eq!((pc, i), (4, max - 4));
    let (pc, i, _) = run_typed_strip(&text, max - 9, max - 3, max as u64 + 4);
    assert_eq!((pc, i), (6, max - 3));
}

/// One iteration of a DP row over typed arrays of 8-byte elements, as the recorder leaves it:
/// `for (j = first; j <= m; j++) { x = row[j]; if (j === m) leave; row[j] = x + av[p] +
/// bv[3 * j] + bv[3 * j + 2]; }` with r0 `row`, r1 `m`, r2 `j`, r3 `bv`, r4 `av`, r5 `p`.
/// `row[j]` is read before the `NE`, under the inclusive back-edge bound; the rest after it.
/// Its first snapshot is past the header (pc 3), apart from the loop's own (pc 4).
fn dp_row() -> String {
    trace(
        "k K004 int KINT 1\nk K006 int KINT 3\nk K008 int KINT 2\n",
        "snap 0 ins 0002 pc 3 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > obj SLOAD #0 #0x1
0004 ptr FLOAD 0003 jsta.cell
0005 i64 FLOAD 0003 jsta.byte_end
0006 i64 FLOAD 0004 backing.byte_len
0007 > nil ULE 0005 0006
0008 i64 FLOAD 0003 jsta.length
0009 i64 CONV 0002 int.i64
0010 > nil ABC 0008 0009
0011 ptr FLOAD 0004 backing.data
0012 i64 FLOAD 0003 jsta.byte_offset
0013 ptr ADD 0011 0012
0014 ptr AREF 0013 0009
0015 i64 XLOAD 0014 #0x3
0016 > int SLOAD #1 #0x1
snap 1 ins 0017 pc 5 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0017 > nil NE 0016 0002
0018 > int MULOV 0002 K006
0019 > obj SLOAD #4 #0x1
0020 ptr FLOAD 0019 jsta.cell
0021 i64 FLOAD 0019 jsta.byte_end
0022 i64 FLOAD 0020 backing.byte_len
0023 > nil ULE 0021 0022
0024 i64 FLOAD 0019 jsta.length
0025 > int SLOAD #5 #0x1
0026 i64 CONV 0025 int.i64
0027 > nil ABC 0024 0026
0028 ptr FLOAD 0020 backing.data
0029 i64 FLOAD 0019 jsta.byte_offset
0030 ptr ADD 0028 0029
0031 ptr AREF 0030 0026
0032 i64 XLOAD 0031 #0x3
0033 > obj SLOAD #3 #0x1
0034 ptr FLOAD 0033 jsta.cell
0035 i64 FLOAD 0033 jsta.byte_end
0036 i64 FLOAD 0034 backing.byte_len
0037 > nil ULE 0035 0036
0038 i64 FLOAD 0033 jsta.length
0039 i64 CONV 0018 int.i64
0040 > nil ABC 0038 0039
0041 ptr FLOAD 0034 backing.data
0042 i64 FLOAD 0033 jsta.byte_offset
0043 ptr ADD 0041 0042
0044 ptr AREF 0043 0039
0045 i64 XLOAD 0044 #0x3
0046 > int ADDOV 0018 K008
0047 i64 CONV 0046 int.i64
0048 > nil ABC 0038 0047
0049 ptr AREF 0043 0047
0050 i64 XLOAD 0049 #0x3
0051 i64 ADD 0032 0045
0052 i64 ADD 0051 0050
0053 i64 ADD 0052 0015
0054 nil XSTORE 0014 0053
0055 > int ADDOV 0002 K004
snap 2 ins 0056 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]
0056 > nil LE 0055 0016
snap 3 ins 0057 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]
",
    )
}

/// The memory of a [`dp_row`] run.
#[derive(Clone, Copy, Debug)]
struct DpCase {
    first: i64,
    m: i64,
    row_len: u64,
    bv_len: u64,
    p: i64,
    /// `av` views `row`'s buffer from its second element on (else a buffer of its own).
    av_on_row: bool,
    /// `av` views the buffer of r6 (a second row) from its second element on.
    av_on_second: bool,
}

impl DpCase {
    fn memory(self) -> (Vec<u64>, Memory) {
        const ROW: u64 = 0x5000;
        const BV: u64 = 0x5100;
        const AV: u64 = 0x5200;
        const SECOND: u64 = 0x5300;
        let int = |v: i64| Value::int(v).expect("immediate").to_bits();
        let obj = |at| crate::ir::types::box_bits(crate::ir::IrType::OBJ, at).expect("box");
        let slots =
            vec![obj(ROW), int(self.m), int(self.first), obj(BV), obj(AV), int(self.p), obj(SECOND)];
        let mut memory = Memory::frame(&slots);
        let mut view = |view: u64, cell: u64, data: u64, offset: u64, len: u64, bytes: u64| {
            memory.words.extend([
                (view + u64::from(Field::JsTaCell.offset()), cell),
                (view + u64::from(Field::JsTaByteOffset.offset()), offset),
                (view + u64::from(Field::JsTaLength.offset()), len),
                (view + u64::from(Field::JsTaByteEnd.offset()), offset + 8 * len),
                (cell + u64::from(Field::BackingData.offset()), data),
                (cell + u64::from(Field::BackingByteLen.offset()), bytes),
            ]);
            for k in 0..len.min(64) {
                memory.words.insert(data + offset + 8 * k, data / 0x100 + k);
            }
        };
        view(ROW, 0x4000, 0x10_0000, 0, self.row_len, 8 * self.row_len);
        view(BV, 0x4100, 0x20_0000, 0, self.bv_len, 8 * self.bv_len);
        view(SECOND, 0x4300, 0x40_0000, 0, self.row_len, 8 * self.row_len);
        let len = self.row_len.saturating_sub(1);
        if self.av_on_second {
            view(AV, 0x4300, 0x40_0000, 8, len, 8 * self.row_len);
        } else if self.av_on_row {
            view(AV, 0x4000, 0x10_0000, 8, len, 8 * self.row_len);
        } else {
            view(AV, 0x4200, 0x8_0000, 0, 8, 64);
        }
        (slots, memory)
    }
}

/// Where a run of `buf` from `memory` leaves the loop, iterating `plain` (the interpreter's
/// stand-in) on from the loop header after an exit there: the resume pc, the frame and memory.
fn dp_left(buf: &IrBuf, plain: &IrBuf, mut memory: Memory, slots: usize) -> (u32, Vec<u64>, Vec<(u64, u64)>) {
    let mut runs = 0;
    let mut current = buf;
    loop {
        runs += 1;
        assert!(runs < 2 * LIMIT, "the loop does not leave\n{}", dump(buf));
        let limit = if std::ptr::eq(current, plain) { 1 } else { LIMIT };
        let Outcome::Exit(exit) = run(current, &mut memory, limit) else {
            panic!("no exit within {LIMIT} iterations\n{}", dump(current));
        };
        memory.restore(&exit);
        if exit.kind == ExitKind::End || exit.pc == 4 {
            current = plain;
            continue;
        }
        let frame = memory.slots(slots);
        let mut words: Vec<(u64, u64)> = memory.words.into_iter().collect();
        words.sort_unstable();
        return (exit.pc, frame, words);
    }
}

/// The looping trace of `text` leaves where iterating it does, with the same frame and
/// memory; a hoisted guard may only leave at the loop header (pc 4), with exact state. The
/// pc the looping trace itself leaves at.
fn dp_agrees(text: &str, case: DpCase) -> u32 {
    let plain = load(text);
    let mut looped = plain.clone();
    optimize(&mut looped, &mut range_opt()).expect("optimises");
    verify(&looped, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&looped)));
    let (slots, memory) = case.memory();
    let expected = dp_left(&plain, &plain, case.memory().1, slots.len());
    let got = dp_left(&looped, &plain, memory, slots.len());
    assert_eq!(got, expected, "{case:?}\n{}", dump(&looped));
    let Outcome::Exit(exit) = run(&looped, &mut case.memory().1, LIMIT) else {
        panic!("no exit\n{}", dump(&looped))
    };
    exit.pc
}

#[test]
fn a_dp_row_proves_scaled_indices_and_forwards_the_invariant_element() {
    let mut buf = load(&dp_row());
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&buf)));
    let text = dump(&buf);
    for op in [IrOp::ABC, IrOp::MULOV, IrOp::ADDOV] {
        assert_eq!(body_count(&buf, op), 0, "{}\n{text}", op.name());
    }
    // row[j], bv[3j] and bv[3j + 2]: av[p] is the pre-roll's value.
    assert_eq!(body_count(&buf, IrOp::XLOAD), 3, "\n{text}");
    let clean = DpCase {
        first: 1, m: 8, row_len: 9, bv_len: 24, p: 3, av_on_row: false, av_on_second: false,
    };
    // Leaves at `j === m` from the body.
    assert_eq!(dp_agrees(&dp_row(), clean), 5);
    for case in [
        // row[m] is read before the `NE`: one too few elements, or bv[3m - 1] beyond bv.
        DpCase { row_len: 8, ..clean },
        DpCase { bv_len: 23, ..clean },
        // av[p] is row[p + 1], which the loop writes.
        DpCase { av_on_row: true, p: 4, ..clean },
    ] {
        assert_eq!(dp_agrees(&dp_row(), case), 4, "{case:?}");
    }
    // 3 * j + 2 overflows the guest int for j = INT_MAX / 3 (= 3 * k): unchecked in the body
    // only while j < m <= k + 1.
    let k = Value::INT_MAX / 3;
    let huge = |m| DpCase { first: m - 3, m, row_len: 1 << 50, bv_len: 1 << 52, ..clean };
    assert_eq!(dp_agrees(&dp_row(), huge(k)), 5);
    assert_eq!(dp_agrees(&dp_row(), huge(k + 1)), 4);
    assert_eq!(dp_agrees(&dp_row(), huge(k + 2)), 4);
}

#[test]
fn dp_rows_leave_like_the_plain_trace() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..400 {
        let case = DpCase {
            first: rng.int(-3, 10),
            m: rng.int(-3, 12),
            row_len: rng.int(0, 14) as u64,
            bv_len: rng.int(0, 40) as u64,
            p: rng.int(-1, 9),
            av_on_row: rng.next() % 3 == 0,
            av_on_second: false,
        };
        dp_agrees(&dp_row(), case);
    }
}

#[test]
fn dp_rows_keep_checks_the_proofs_do_not_cover() {
    let count = |text: &str, op| {
        let mut buf = load(text);
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        body_count(&buf, op)
    };
    // `m` changes in the loop (`m -= 1`): it bounds nothing.
    let shrinking = dp_row()
        .replace("0055 > int ADDOV 0002 K004", "0055 > int ADDOV 0002 K004\n0056 > int SUBOV 0016 K004")
        .replace("snap 2 ins 0056 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]\n0056 > nil LE 0055 0016\nsnap 3 ins 0057 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]",
            "snap 2 ins 0057 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 1:0056 2:0055 ]\n0057 > nil LE 0055 0056\nsnap 3 ins 0058 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 1:0056 2:0055 ]");
    assert_eq!(count(&shrinking, IrOp::ABC), 3);
    assert_eq!(count(&shrinking, IrOp::MULOV), 1);
    // Counting down (`j >= m; j--`): the row check hoists, the scaled ones stay.
    let down = dp_row()
        .replace("0055 > int ADDOV 0002 K004", "0055 > int SUBOV 0002 K004")
        .replace("0056 > nil LE 0055 0016", "0056 > nil GE 0055 0016");
    assert_eq!(count(&down, IrOp::ABC), 2);
    assert_eq!(count(&down, IrOp::MULOV), 1);
    // The invariant element is row[p], through the view the loop stores to: no guard tells
    // its elements apart.
    let same = dp_row().replace("0031 ptr AREF 0030 0026", "0031 ptr AREF 0013 0026");
    assert_eq!(count(&same, IrOp::XLOAD), 4);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for _ in 0..200 {
        let case = DpCase {
            first: rng.int(-3, 12),
            m: rng.int(-3, 10),
            row_len: rng.int(0, 14) as u64,
            bv_len: rng.int(0, 40) as u64,
            p: rng.int(-1, 9),
            av_on_row: rng.next() % 3 == 0,
            av_on_second: false,
        };
        for text in [&shrinking, &down, &same] {
            dp_agrees(text, case);
        }
    }
}

#[test]
fn a_view_the_loop_swaps_is_not_guarded_apart() {
    // `[row, second] = [second, row]` at the end of every iteration: the next iteration
    // stores through the other row, which `av` may view.
    let swapped = dp_row()
        .replace("0055 > int ADDOV 0002 K004", "0055 > int ADDOV 0002 K004\n0056 > obj SLOAD #6 #0x1")
        .replace("snap 2 ins 0056 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]\n0056 > nil LE 0055 0016\nsnap 3 ins 0057 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0055 ]",
            "snap 2 ins 0057 pc 6 top 7 depth 0 flags 0 count 0 mcofs 0 [ 0:0056 2:0055 6:0003 ]\n0057 > nil LE 0055 0016\nsnap 3 ins 0058 pc 4 top 7 depth 0 flags 0 count 0 mcofs 0 [ 0:0056 2:0055 6:0003 ]");
    let mut buf = load(&swapped);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    assert_eq!(body_count(&buf, IrOp::XLOAD), 4, "\n{}", dump(&buf));
    assert!(!buf.inst_refs().any(|r| buf.op(r) == IrOp::MAX), "\n{}", dump(&buf));
    let mut rng = Rng(0x5851_f42d_4c95_7f2d);
    for _ in 0..200 {
        let case = DpCase {
            first: rng.int(0, 6),
            m: rng.int(0, 12),
            row_len: rng.int(0, 14) as u64,
            bv_len: rng.int(0, 40) as u64,
            p: rng.int(-1, 9),
            av_on_row: false,
            av_on_second: rng.next() % 2 == 0,
        };
        dp_agrees(&swapped, case);
    }
}

/// A DP row whose column index is a `SELECT` and whose last access has a loop-invariant
/// offset: `for (j = first; j <= m; j++) { x = row[j]; q = j === m ? 0 : 3 * j;
/// row[j] = x + bv[q] + bv[q + 2] + dir[j + off]; }` with r0 `row`, r1 `m`, r2 `j`, r3 `bv`,
/// r4 `dir`, r5 `off`.
fn dp_select() -> String {
    trace(
        "k K004 int KINT 1\nk K006 int KINT 3\nk K008 int KINT 2\nk K010 int KINT 0\n",
        "snap 0 ins 0002 pc 3 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > obj SLOAD #0 #0x1
0004 ptr FLOAD 0003 jsta.cell
0005 i64 FLOAD 0003 jsta.byte_end
0006 i64 FLOAD 0004 backing.byte_len
0007 > nil ULE 0005 0006
0008 i64 FLOAD 0003 jsta.length
0009 i64 CONV 0002 int.i64
0010 > nil ABC 0008 0009
0011 ptr FLOAD 0004 backing.data
0012 i64 FLOAD 0003 jsta.byte_offset
0013 ptr ADD 0011 0012
0014 ptr AREF 0013 0009
0015 i64 XLOAD 0014 #0x3
0016 > int SLOAD #1 #0x1
snap 1 ins 0017 pc 5 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]
0017 bool CMPEQ 0002 0016
0018 > int MULOV 0002 K006
0019 nil CARG K010 0018
0020 int SELECT 0017 0019
0021 > obj SLOAD #3 #0x1
0022 ptr FLOAD 0021 jsta.cell
0023 i64 FLOAD 0021 jsta.byte_end
0024 i64 FLOAD 0022 backing.byte_len
0025 > nil ULE 0023 0024
0026 i64 FLOAD 0021 jsta.length
0027 i64 CONV 0020 int.i64
0028 > nil ABC 0026 0027
0029 ptr FLOAD 0022 backing.data
0030 i64 FLOAD 0021 jsta.byte_offset
0031 ptr ADD 0029 0030
0032 ptr AREF 0031 0027
0033 i64 XLOAD 0032 #0x3
0034 > int ADDOV 0020 K008
0035 i64 CONV 0034 int.i64
0036 > nil ABC 0026 0035
0037 ptr AREF 0031 0035
0038 i64 XLOAD 0037 #0x3
0039 > obj SLOAD #4 #0x1
0040 ptr FLOAD 0039 jsta.cell
0041 i64 FLOAD 0039 jsta.byte_end
0042 i64 FLOAD 0040 backing.byte_len
0043 > nil ULE 0041 0042
0044 i64 FLOAD 0039 jsta.length
0045 > int SLOAD #5 #0x1
0046 > int ADDOV 0002 0045
0047 i64 CONV 0046 int.i64
0048 > nil ABC 0044 0047
0049 ptr FLOAD 0040 backing.data
0050 i64 FLOAD 0039 jsta.byte_offset
0051 ptr ADD 0049 0050
0052 ptr AREF 0051 0047
0053 i64 XLOAD 0052 #0x3
0054 i64 ADD 0033 0038
0055 i64 ADD 0054 0053
0056 i64 ADD 0055 0015
0057 nil XSTORE 0014 0056
0058 > int ADDOV 0002 K004
snap 2 ins 0059 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 ]
0059 > nil LE 0058 0016
snap 3 ins 0060 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 ]
",
    )
}

/// The memory of a [`dp_select`] run: three views of buffers of their own.
#[derive(Clone, Copy, Debug)]
struct SelectCase {
    first: i64,
    m: i64,
    off: i64,
    row_len: u64,
    bv_len: u64,
    dir_len: u64,
}

impl SelectCase {
    fn memory(self) -> (Vec<u64>, Memory) {
        let int = |v: i64| Value::int(v).expect("immediate").to_bits();
        let obj = |at| crate::ir::types::box_bits(crate::ir::IrType::OBJ, at).expect("box");
        let slots = vec![obj(0x5000), int(self.m), int(self.first), obj(0x5100), obj(0x5200), int(self.off)];
        let mut memory = Memory::frame(&slots);
        for (view, cell, data, len) in [
            (0x5000, 0x4000, 0x10_0000, self.row_len),
            (0x5100, 0x4100, 0x20_0000, self.bv_len),
            (0x5200, 0x4200, 0x30_0000, self.dir_len),
        ] {
            memory.words.extend([
                (view + u64::from(Field::JsTaCell.offset()), cell),
                (view + u64::from(Field::JsTaLength.offset()), len),
                (view + u64::from(Field::JsTaByteEnd.offset()), 8 * len),
                (cell + u64::from(Field::BackingData.offset()), data),
                (cell + u64::from(Field::BackingByteLen.offset()), 8 * len),
            ]);
            for k in 0..len.min(64) {
                memory.words.insert(data + 8 * k, data / 0x100 + k);
            }
        }
        (slots, memory)
    }
}

/// [`dp_agrees`] for a [`SelectCase`].
fn select_agrees(text: &str, case: SelectCase) -> u32 {
    let plain = load(text);
    let mut looped = plain.clone();
    optimize(&mut looped, &mut range_opt()).expect("optimises");
    verify(&looped, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&looped)));
    let (slots, memory) = case.memory();
    let expected = dp_left(&plain, &plain, case.memory().1, slots.len());
    let got = dp_left(&looped, &plain, memory, slots.len());
    assert_eq!(got, expected, "{case:?}\n{}", dump(&looped));
    let Outcome::Exit(exit) = run(&looped, &mut case.memory().1, LIMIT) else {
        panic!("no exit\n{}", dump(&looped))
    };
    exit.pc
}

#[test]
fn selected_and_offset_indices_are_proved_through_their_arms() {
    let mut buf = load(&dp_select());
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&buf)));
    for op in [IrOp::ABC, IrOp::MULOV, IrOp::ADDOV] {
        assert_eq!(body_count(&buf, op), 0, "{}\n{}", op.name(), dump(&buf));
    }
    let clean = SelectCase { first: 1, m: 8, off: 5, row_len: 9, bv_len: 24, dir_len: 14 };
    // Leaves at `j <= m` from the body, a negative offset too (its pre-roll ABC bounds it).
    assert_eq!(select_agrees(&dp_select(), clean), 6);
    assert_eq!(select_agrees(&dp_select(), SelectCase { off: -1, ..clean }), 6);
    assert_eq!(select_agrees(&dp_select(), SelectCase { off: -2, ..clean }), 5);
    for case in [
        // row[m]; bv[3 * (m - 1) + 2]; dir[m + off].
        SelectCase { row_len: 8, ..clean },
        SelectCase { bv_len: 23, ..clean },
        SelectCase { dir_len: 13, ..clean },
    ] {
        assert_eq!(select_agrees(&dp_select(), case), 4, "{case:?}");
    }
    // 3 * j + 2 of the arm stops at INT_MAX for j = INT_MAX / 3 = k (so m = k + 1);
    // j + off at m + off = INT_MAX.
    let k = Value::INT_MAX / 3;
    let huge = |m, off| SelectCase { first: m - 3, m, off, row_len: 1 << 50, bv_len: 1 << 52, dir_len: 1 << 52 };
    assert_eq!(select_agrees(&dp_select(), huge(k, 0)), 6);
    assert_eq!(select_agrees(&dp_select(), huge(k + 1, 0)), 4);
    assert_eq!(select_agrees(&dp_select(), huge(10, Value::INT_MAX - 10)), 6);
    assert_eq!(select_agrees(&dp_select(), huge(10, Value::INT_MAX - 9)), 4);
}

#[test]
fn select_rows_leave_like_the_plain_trace() {
    let max = Value::INT_MAX;
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for round in 0..600 {
        let mut case = SelectCase {
            first: rng.int(-2, 7),
            m: rng.int(-2, 11),
            off: rng.int(-3, 10),
            row_len: rng.int(0, 13) as u64,
            bv_len: rng.int(0, 33) as u64,
            dir_len: rng.int(0, 25) as u64,
        };
        if round % 4 == 0 {
            // Near the int limit: the offset sum or the arm's product.
            case.row_len = 1 << 50;
            case.dir_len = 1 << 52;
            case.bv_len = 1 << 52;
            if round % 8 == 0 {
                case.off = (max - case.m - rng.int(-2, 3)).min(max);
            } else {
                case.m = max / 3 + rng.int(-2, 3);
                case.first = case.m - rng.int(0, 5);
            }
        }
        select_agrees(&dp_select(), case);
    }
}

#[test]
fn select_rows_keep_checks_the_proofs_do_not_cover() {
    let count = |text: &str, op| {
        let mut buf = load(text);
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        body_count(&buf, op)
    };
    // An arm that is neither a constant nor affine in the counter: bv[off].
    let variable = dp_select().replace("0019 nil CARG K010 0018", "0019 nil CARG 0016 0018");
    assert_eq!(count(&variable, IrOp::ABC), 2);
    // The offset changes in the loop (`off += 1`): it is no invariant addend.
    let moving = dp_select()
        .replace("0058 > int ADDOV 0002 K004", "0058 > int ADDOV 0002 K004\n0059 > int ADDOV 0045 K004")
        .replace("snap 2 ins 0059 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 ]\n0059 > nil LE 0058 0016\nsnap 3 ins 0060 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 ]",
            "snap 2 ins 0060 pc 6 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 5:0059 ]\n0060 > nil LE 0058 0016\nsnap 3 ins 0061 pc 4 top 6 depth 0 flags 0 count 0 mcofs 0 [ 2:0058 5:0059 ]");
    assert_eq!(count(&moving, IrOp::ABC), 1);
    assert!(count(&moving, IrOp::ADDOV) >= 1);
    // A condition about another value leaves the arm inclusive: 3 * m + 2 must fit.
    let other = dp_select().replace("0017 bool CMPEQ 0002 0016", "0017 bool CMPEQ 0002 K010");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200 {
        let case = SelectCase {
            first: rng.int(-2, 7),
            m: rng.int(-2, 11),
            off: rng.int(-3, 10),
            row_len: rng.int(0, 13) as u64,
            bv_len: rng.int(0, 33) as u64,
            dir_len: rng.int(0, 25) as u64,
        };
        for text in [&variable, &moving, &other] {
            select_agrees(text, case);
        }
    }
    let tight = SelectCase { first: 1, m: 8, off: 0, row_len: 9, bv_len: 24, dir_len: 9 };
    assert_eq!(select_agrees(&other, tight), 4);
}

#[test]
fn select_arms_are_checked_on_their_own() {
    // `j === m ? 10 : 3 * j`: the constant arm needs bv[12] when the last column reads it.
    let far = dp_select()
        .replace("k K010 int KINT 0\n", "k K010 int KINT 0\nk K012 int KINT 10\n")
        .replace("0019 nil CARG K010 0018", "0019 nil CARG K012 0018");
    let short = SelectCase { first: 1, m: 3, off: 0, row_len: 4, bv_len: 12, dir_len: 9 };
    assert_eq!(select_agrees(&far, short), 4);
    assert_eq!(select_agrees(&far, SelectCase { bv_len: 13, ..short }), 6);
    // `j === 0 ? 4 : 3 * j` read at `q - 4`: from j = 1 on the arm is negative, which the
    // pre-roll (j = 0, the other arm) never checked.
    let low = dp_select()
        .replace("k K010 int KINT 0\n", "k K010 int KINT 0\nk K012 int KINT 4\nk K014 int KINT -4\n")
        .replace("0017 bool CMPEQ 0002 0016", "0017 bool CMPEQ 0002 K010")
        .replace("0019 nil CARG K010 0018", "0019 nil CARG K012 0018")
        .replace("0034 > int ADDOV 0020 K008", "0034 > int ADDOV 0020 K014");
    let zero = SelectCase { first: 0, m: 6, off: 0, row_len: 7, bv_len: 24, dir_len: 9 };
    assert_eq!(select_agrees(&low, zero), 4);
    let mut rng = Rng(0x5851_f42d_4c95_7f2d);
    for _ in 0..200 {
        let case = SelectCase {
            first: rng.int(-2, 7),
            m: rng.int(-2, 11),
            off: rng.int(-3, 10),
            row_len: rng.int(0, 13) as u64,
            bv_len: rng.int(0, 33) as u64,
            dir_len: rng.int(0, 25) as u64,
        };
        select_agrees(&far, case);
        select_agrees(&low, case);
    }
}

/// `while (i < n) { i' = i + 1; a[i'] = a[i + 2] + a[i']; i = i'; }` (r0 `a`, r1 `n`, r2 `i`):
/// the pre-roll converts `i'`, which the body's `i + 2` (`i'` loop-carried) widens through.
fn carried_conversion() -> String {
    trace(
        "k K004 int KINT 1\nk K006 int KINT 2\n",
        "snap 0 ins 0002 pc 3 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > obj SLOAD #0 #0x1
0004 ptr FLOAD 0003 jsta.cell
0005 i64 FLOAD 0003 jsta.length
0006 ptr FLOAD 0004 backing.data
0007 > int ADDOV 0002 K006
0008 i64 CONV 0007 int.i64
0009 > nil ABC 0005 0008
0010 ptr AREF 0006 0008
0011 i64 XLOAD 0010 #0x3
0012 > int ADDOV 0002 K004
0013 i64 CONV 0012 int.i64
0014 > nil ABC 0005 0013
0015 ptr AREF 0006 0013
0016 i64 XLOAD 0015 #0x3
0017 i64 ADD 0011 0016
0018 nil XSTORE 0015 0017
0019 > int SLOAD #1 #0x1
snap 1 ins 0020 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 ]
0020 > nil LT 0012 0019
snap 2 ins 0021 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0012 ]
",
    )
}

#[test]
fn a_widened_index_carries_the_pre_rolls_conversion() {
    let int = |v: i64| Value::int(v).expect("immediate").to_bits();
    let obj = crate::ir::types::box_bits(crate::ir::IrType::OBJ, LIST).expect("box");
    let plain = load(&carried_conversion());
    let mut looped = plain.clone();
    optimize(&mut looped, &mut range_opt()).expect("optimises");
    verify(&looped, None).unwrap_or_else(|e| panic!("{e:?}\n{}", dump(&looped)));
    for first in -1..4 {
        for n in [0, 3, 7, 11] {
            for len in [5, 9, 13, 14] {
                let memory = || {
                    let slots = vec![obj, int(n), int(first)];
                    let mut memory = Memory::frame(&slots);
                    memory.words.extend([
                        (LIST + u64::from(Field::JsTaCell.offset()), ITERATOR),
                        (LIST + u64::from(Field::JsTaLength.offset()), len),
                        (ITERATOR + u64::from(Field::BackingData.offset()), ITEMS),
                    ]);
                    for k in 0..len {
                        memory.words.insert(ITEMS + 8 * k, 3 * k + 1);
                    }
                    memory
                };
                let expected = dp_left(&plain, &plain, memory(), 3);
                let got = dp_left(&looped, &plain, memory(), 3);
                assert_eq!(got, expected, "{first} {n} {len}\n{}", dump(&looped));
            }
        }
    }
}

/// The frame and memory of a range-bound run: an iterator state, a list of `len` ints.
fn range_memory(rng: &mut Rng) -> (Vec<u64>, Vec<(u64, u64)>) {
    let int = |v: i64| Value::int(v).expect("immediate").to_bits();
    let steps = [1, 2, 3, -1, -2];
    let step = steps[(rng.next() % steps.len() as u64) as usize];
    let current = rng.int(-3, 9);
    let remaining = rng.int(0, 8);
    let len = rng.int(0, 11);
    let mut words = vec![
        (
            ITERATOR + u64::from(Field::RangeItCurrent.offset()),
            int(current),
        ),
        (ITERATOR + u64::from(Field::RangeItStep.offset()), int(step)),
        (
            ITERATOR + u64::from(Field::RangeItRemaining.offset()),
            int(remaining),
        ),
        (LIST + u64::from(Field::ListLen.offset()), len as u64),
        (LIST + u64::from(Field::ListItems.offset()), ITEMS),
    ];
    for k in 0..len as u64 {
        words.push((ITEMS + 8 * k, int(rng.int(-5, 5))));
    }
    let slots = vec![
        crate::ir::types::box_bits(crate::ir::IrType::OBJ, ITERATOR).expect("box"),
        crate::ir::types::box_bits(crate::ir::IrType::LIST, LIST).expect("box"),
        int(rng.int(-2, 11)),
        int(rng.int(-20, 20)),
    ];
    (slots, words)
}

#[test]
fn range_bounded_loops_exit_like_the_plain_trace() {
    for plain in [
        range_loaded(true, ""),
        range_loaded(false, ""),
        shifted_group_loaded(&shifted_range_group()),
    ] {
        let mut optimised = plain.clone();
        optimize(&mut optimised, &mut range_opt()).expect("optimises");
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..300 {
            let (slots, words) = range_memory(&mut rng);
            let fill = |memory: &mut Memory| {
                for &(addr, bits) in &words {
                    memory.words.insert(addr, bits);
                }
            };
            let mut expected_memory = Memory::frame(&slots);
            fill(&mut expected_memory);
            let mut expected = None;
            for _ in 0..=LIMIT {
                let Outcome::Exit(exit) = run(&plain, &mut expected_memory, 1) else {
                    panic!("a plain trace does not loop");
                };
                expected_memory.restore(&exit);
                if exit.kind != ExitKind::End {
                    expected = Some((exit.pc, expected_memory.slots(slots.len())));
                    break;
                }
            }
            let mut got_memory = Memory::frame(&slots);
            fill(&mut got_memory);
            let got = match run(&optimised, &mut got_memory, LIMIT) {
                Outcome::Exit(exit) => {
                    got_memory.restore(&exit);
                    Some((exit.pc, got_memory.slots(slots.len())))
                }
                Outcome::Limit { .. } => None,
            };
            assert_eq!(got, expected, "{words:x?} {slots:x?}\n{}", dump(&optimised));
        }
    }
}

// ── the cap on carried values ──────────────────────────────────────────────────────────────

/// `while n > cell.a: cell.a += 1; cell.b += 2` on an instance's two inline values: each
/// iteration stores what the next one loads, so forwarding carries both in registers.
fn cells_plain() -> String {
    trace(
        "k K004 obj KOBJ 0x5000
k K006 int KINT 1
k K008 int KINT 2
",
        "snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 ptr IREF K004 #0
0003 > int ILOAD 0002
0004 > int ADDOV 0003 K006
0005 val BOX 0004
0006 nil ISTORE 0002 0005
0007 ptr IREF K004 #1
0008 > int ILOAD 0007
0009 > int ADDOV 0008 K008
0010 val BOX 0009
0011 nil ISTORE 0007 0010
0012 > int SLOAD #0 #0x1
0013 > nil GT 0012 0004
snap 1 ins 0014 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
",
    )
}

/// [`cells_plain`] optimised for a backend carrying `gpr` values, verified.
fn cells_looped(gpr: usize) -> IrBuf {
    let mut buf = load(&cells_plain());
    let carried = super::Carried {
        gpr,
        fpr: super::MAX_PHI,
    };
    super::optimize_within(&mut buf, &mut range_opt(), carried)
        .unwrap_or_else(|error| panic!("{error:?}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("verify: {error:?}\n{}", dump(&buf)));
    buf
}

#[test]
fn forwarded_loads_over_the_cap_are_loaded_again() {
    // Room for both: each cell's value is a `PHI`, the body loads nothing.
    let free = cells_looped(2);
    assert_eq!(body_count(&free, IrOp::PHI), 2, "\n{}", dump(&free));
    assert_eq!(body_count(&free, IrOp::ILOAD), 0, "\n{}", dump(&free));
    // Room for one: the other cell is read from memory in the body.
    let one = cells_looped(1);
    assert_eq!(body_count(&one, IrOp::PHI), 1, "\n{}", dump(&one));
    assert_eq!(body_count(&one, IrOp::ILOAD), 1, "\n{}", dump(&one));
    // Room for none: both are.
    let none = cells_looped(0);
    assert_eq!(body_count(&none, IrOp::PHI), 0, "\n{}", dump(&none));
    assert_eq!(body_count(&none, IrOp::ILOAD), 2, "\n{}", dump(&none));
    // Every body store stays: the next iteration's load reads it.
    for buf in [&free, &one, &none] {
        assert_eq!(body_count(buf, IrOp::ISTORE), 2, "\n{}", dump(buf));
    }
}

/// `while n > cell.a: cell.a += 1.0; cell.b += 1.0` on two float inline values, or with
/// `swap` `cell.a, cell.b = cell.b, cell.a`, optimised for a backend with no float register
/// to carry a value in.
fn float_cells_looped(swap: bool) -> IrBuf {
    let (first, second) = if swap {
        ("0006", "0003")
    } else {
        ("0004", "0007")
    };
    let text = trace(
        "k K004 obj KOBJ 0x5000
k K006 flt KFLT 0x3ff0000000000000
",
        &format!(
            "snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 ptr IREF K004 #0
0003 > flt ILOAD 0002
0004 flt ADD 0003 K006
0005 ptr IREF K004 #1
0006 > flt ILOAD 0005
0007 flt ADD 0006 K006
0008 nil ISTORE 0002 {first}
0009 nil ISTORE 0005 {second}
0010 > flt SLOAD #0 #0x1
0011 > nil GT 0010 {first}
snap 1 ins 0012 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
"
        ),
    );
    let mut buf = load(&text);
    let carried = super::Carried {
        gpr: super::MAX_PHI,
        fpr: 0,
    };
    super::optimize_within(&mut buf, &mut range_opt(), carried)
        .unwrap_or_else(|error| panic!("{error:?}"));
    verify(&buf, None).unwrap_or_else(|error| panic!("verify: {error:?}\n{}", dump(&buf)));
    buf
}

#[test]
fn floats_carried_apart_are_not_capped() {
    // Each value feeds only its own next value: both stay `PHI`s whatever the cap (the
    // assembler keeps them in spill slots).
    let apart = float_cells_looped(false);
    assert_eq!(body_count(&apart, IrOp::PHI), 2, "\n{}", dump(&apart));
    assert_eq!(body_count(&apart, IrOp::ILOAD), 0, "\n{}", dump(&apart));
    // Each the other's next value, they need shuffling: over the cap they are loaded again.
    let crossed = float_cells_looped(true);
    assert_eq!(body_count(&crossed, IrOp::PHI), 0, "\n{}", dump(&crossed));
    assert_eq!(body_count(&crossed, IrOp::ILOAD), 2, "\n{}", dump(&crossed));
}

#[test]
fn capped_loops_exit_like_the_plain_trace() {
    let plain = load(&cells_plain());
    let int = |v: i64| Value::int(v).expect("immediate").to_bits();
    let cell = |index: u16| 0x5000 + u64::from(crate::ir::field::inline_value_offset(index));
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for gpr in [0, 1, 2] {
        let optimised = cells_looped(gpr);
        for _ in 0..60 {
            let (n, a, b) = (rng.int(-5, 80), rng.int(-5, 40), rng.int(0, 9));
            let b = if rng.int(0, 5) == 0 {
                // The second cell's add overflows after a few iterations.
                Value::INT_MAX - b
            } else {
                b
            };
            let slots = [int(n), int(0)];
            let fresh = || {
                let mut memory = Memory::frame(&slots);
                memory.words.insert(cell(0), int(a));
                memory.words.insert(cell(1), int(b));
                memory
            };
            // The plain trace, iterated until a guard leaves.
            let mut expected = fresh();
            let mut left = None;
            for _ in 0..=LIMIT {
                let Outcome::Exit(exit) = run(&plain, &mut expected, 1) else {
                    panic!("a plain trace does not loop");
                };
                if exit.kind != ExitKind::End {
                    left = Some(exit.pc);
                    break;
                }
            }
            let mut got = fresh();
            let pc = match run(&optimised, &mut got, LIMIT) {
                Outcome::Exit(exit) => Some(exit.pc),
                Outcome::Limit { .. } => None,
            };
            assert_eq!(
                pc,
                left,
                "n {n} a {a} b {b} cap {gpr}\n{}",
                dump(&optimised)
            );
            for index in [0, 1] {
                assert_eq!(
                    got.words.get(&cell(index)),
                    expected.words.get(&cell(index)),
                    "cell {index}: n {n} a {a} b {b} cap {gpr}\n{}",
                    dump(&optimised)
                );
            }
        }
    }
}

#[test]
fn reassociate_preserves_pinned_rmw_select_recurrence() {
    // Same-address `row[j]` load/store with a snapshot-pinned `v = min(d, u)` and a
    // SELECT-wrapped loop recurrence `l = d if cond else min(v, l) + 1`: `reassociate` must
    // neither misclassify `row[j]` as later than `l` nor duplicate the pinned `min(d, u)`.
    let text = trace(
        "k K004 int KINT 1\n",
        "snap 0 ins 0002 pc 4 top 7 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > list SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > int SLOAD #3 #0x1
0006 > int SLOAD #4 #0x1
0007 > int SLOAD #5 #0x1
0008 i64 FLOAD 0002 list.len
0009 i64 CONV 0003 int.i64
0010 > nil ABC 0008 0009
0011 ptr FLOAD 0002 list.items
0012 ptr AREF 0011 0009
0013 val ALOAD 0012
0014 > int UNBOX 0013 #0
0015 int MIN 0004 0014
0016 int MIN 0015 0005
snap 1 ins 0017 pc 5 top 7 depth 0 flags 0 count 0 mcofs 0 [ 6:0015 ]
0017 > int ADDOV 0016 K004
0018 bool CMPEQ 0003 0006
0019 nil CARG 0004 0017
0020 int SELECT 0018 0019
0021 nil ASTORE 0012 0020
0022 > int ADDOV 0003 K004
snap 2 ins 0023 pc 6 top 7 depth 0 flags 0 count 0 mcofs 0 [ 1:0022 2:0014 3:0020 ]
0023 > nil LT 0022 0007
snap 3 ins 0024 pc 4 top 7 depth 0 flags 0 count 0 mcofs 0 [ 1:0022 2:0014 3:0020 ]
",
    );
    let mut buf = load(&text);
    optimize(&mut buf, &mut Opt::new()).expect("optimises");
    verify(&buf, None).expect("verifies");
    assert_eq!(body_count(&buf, IrOp::MIN), 2, "\n{}", dump(&buf));
}

/// Whether the pre-roll guards that the end of an iterator's chain, an `i64`, is at most
/// `INT_MAX` and at least `INT_MIN` ([`super::range_advances`]).
fn guards_range_end(buf: &IrBuf) -> bool {
    let lp = buf.chain(IrOp::LOOP);
    let bound = |op: IrOp, limit: i64| {
        buf.inst_refs().any(|r| {
            let ins = buf.ins(r);
            r < lp
                && ins.op() == op
                && ins.t.is_guard()
                && ins.ref2().is_const()
                && buf.op(ins.ref2()) == IrOp::KI64
                && buf.payload(ins.ref2()) as i64 == limit
        })
    };
    bound(IrOp::LE, Value::INT_MAX) && bound(IrOp::GE, Value::INT_MIN)
}

#[test]
fn range_advances_are_unchecked_in_the_body() {
    for ascending in [true, false] {
        let mut buf = range_loaded(ascending, "");
        optimize(&mut buf, &mut range_opt()).expect("optimises");
        verify(&buf, None).expect("loop verifies");
        // The sum keeps its overflow check; `current + step` is a plain `ADD`.
        assert_eq!(body_count(&buf, IrOp::ADDOV), 1, "\n{}", dump(&buf));
        assert!(guards_range_end(&buf), "\n{}", dump(&buf));
    }
}

#[test]
fn a_range_count_that_does_not_go_down_keeps_checked_advances() {
    // No chain `range_items` accepts: the end it would guard bounds nothing.
    let text = range_plain(true, "").replace("0030 int SUB 0010 K006", "0030 int ADD 0010 K006");
    let mut buf = load(&text);
    buf.add_range_bound(range_bound(true, 5));
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    assert_eq!(body_count(&buf, IrOp::ADDOV), 2, "\n{}", dump(&buf));
    assert!(!guards_range_end(&buf), "\n{}", dump(&buf));
}

#[test]
fn a_constant_index_limit_is_hoisted_like_a_length() {
    // A JavaScript array index check, `ULT i (2^32 - 1)`, in place of the `ABC`.
    let text = counted_index_plain(true, true)
        .replace("k K008 i64 KI64 1\n", "k K008 i64 KI64 1\nk K010 i64 KI64 4294967295\n")
        .replace("0007 > nil ABC 0004 0005", "0007 > nil ULT 0005 K010");
    let mut buf = load(&text);
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    assert_eq!(body_count(&buf, IrOp::ULT), 0, "\n{}", dump(&buf));
    let lp = buf.chain(IrOp::LOOP);
    let hoisted = buf.inst_refs().any(|r| {
        let ins = buf.ins(r);
        r < lp && ins.op() == IrOp::ULE && buf.op(ins.ref2()) == IrOp::KI64
            && buf.payload(ins.ref2()) == 4_294_967_295
    });
    assert!(hoisted, "\n{}", dump(&buf));
}

/// One rotated iteration of `while i < n: item = v[i]; i += s` with a loop-invariant `s`
/// (slot 4): r0 `n`, r1 `v`, r2 `i`, r3 `item`.
fn variable_step_plain() -> String {
    trace(
        "k K004 int KINT 2
k K006 i64 KI64 0
k K008 i64 KI64 1
",
        "snap 0 ins 0002 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #2 #0x1
0003 > list SLOAD #1 #0x1
0004 i64 FLOAD 0003 list.len
0005 i64 CONV 0002 int.i64
0006 > nil GE 0005 K006
0007 > nil ABC 0004 0005
0008 ptr FLOAD 0003 list.items
0009 ptr AREF 0008 0005
0010 val ALOAD 0009
0011 > int UNBOX 0010 #0
snap 1 ins 0012 pc 5 top 5 depth 0 flags 0 count 0 mcofs 0 [ 3:0011 ]
0012 > int SLOAD #4 #0x1
0013 > int ADDOV 0002 0012
snap 2 ins 0014 pc 6 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0011 ]
0014 > int SLOAD #0 #0x1
0015 > nil LT 0013 0014
snap 3 ins 0016 pc 4 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0013 3:0011 ]
",
    )
}

#[test]
fn a_loop_invariant_step_is_a_counted_phase() {
    let mut buf = load(&variable_step_plain());
    optimize(&mut buf, &mut range_opt()).expect("optimises");
    verify(&buf, None).expect("loop verifies");
    // The index check and its sign check are hoisted, as for a constant step.
    assert_eq!(body_count(&buf, IrOp::ABC), 0, "\n{}", dump(&buf));
    assert_eq!(body_count(&buf, IrOp::GE), 0, "\n{}", dump(&buf));
    // The direction the limit assumed: `s > 0`, guarded once before `LOOP`.
    let lp = buf.chain(IrOp::LOOP);
    let step = crate::ir::IrRef(0x8000 + 12);
    let signed = buf.inst_refs().any(|r| {
        let ins = buf.ins(r);
        r < lp && ins.op() == IrOp::GT && ins.ref1() == step && ins.t.is_guard()
    });
    assert!(signed, "\n{}", dump(&buf));
    // `i + s` is unchecked in the body (`n + s - 1 <= INT_MAX` before `LOOP`).
    assert_eq!(body_count(&buf, IrOp::ADDOV), 0, "\n{}", dump(&buf));
}


