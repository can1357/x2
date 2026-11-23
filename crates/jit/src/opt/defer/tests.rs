//! Store-deferral tests: the pass on the `for i in range(n): s += i` loop and its variants,
//! and differential runs of deferred against plain traces on the reference interpreter.

use std::collections::HashMap;
use std::fmt::Write as _;

use abi::Value;

use super::*;
use crate::ir::interp::{self, Config, Env, Outcome, Width};
use crate::ir::parse::parse;
use crate::ir::verify::verify;
use crate::ir::{CallId, Field, REF_BIAS};

/// The range iterator object.
const ITER: u64 = 0x2_0000;
/// Its type (the `hdr.type` guard's constant).
const ITER_TYPE: u64 = 0x9000;

/// `s += i` over `for i in range(...)` after loop optimisation (x2-w10 `bench/micro/for_range`
/// trace 3): r0 `s`, r1 `i`, r2 the range iterator, with `body` inserted before the loop's end.
fn range_loop(body: &str) -> String {
    format!(
        "trace 3 start 9
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 ptr KPTR {ITER_TYPE:#x}
k K006 int KINT 0
k K008 int KINT 1
k K010 int KINT -1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 9 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > + int ADDOV 0003 0002
snap 1 ins 0005 pc 10 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0004 ]
0005 > obj SLOAD #2 #0x1
0006 ptr FLOAD 0005 hdr.type
0007 > nil EQ 0006 K004
0008 > + int FLOAD 0005 rangeit.current
0009 > int FLOAD 0005 rangeit.step
0010 > int FLOAD 0005 rangeit.remaining
0011 > nil GT 0010 K006
0012 > + int ADDOV 0009 0008
0013 + int ADD 0010 K010
0014 ptr FREF 0005 rangeit.current
0015 nil FSTORE 0014 0012
0016 ptr FREF 0005 rangeit.remaining
0017 nil FSTORE 0016 0013
snap 2 ins 0018 pc 9 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0004 1:0008 ]
0018 > nil LOOP
0019 > + int ADDOV 0008 0004
snap 3 ins 0020 pc 10 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0019 1:0008 ]
0020 > nil GT 0013 K006
0021 > + int ADDOV 0012 0009
0022 + int ADD 0013 K010
0023 nil FSTORE 0014 0021
0024 nil FSTORE 0016 0022
{body}snap 4 ins 0025 pc 9 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0019 1:0012 ]
0025 > nil POLL
0026 int PHI 0004 0019
0027 int PHI 0008 0012
0028 int PHI 0012 0021
0029 int PHI 0013 0022
"
    )
}

/// Memory as a word map; calls and steps do nothing.
#[derive(Default)]
struct Memory {
    words: HashMap<u64, u64>,
    barriers: usize,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, _width: Width) -> u64 {
        self.words.get(&addr).copied().unwrap_or(0)
    }
    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.words.insert(addr, bits);
    }
    fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        0
    }
    fn call(&mut self, _id: CallId, _args: &[u64]) -> u64 {
        0
    }
    fn step(&mut self, _pc: u32) {}
    fn barrier(&mut self, _owner: u64) {
        self.barriers += 1;
    }
}

fn int(v: i64) -> u64 {
    Value::int(v).expect("immediate").to_bits()
}

const CONFIG: Config = Config {
    base: 0x1000,
    th: 0xf000,
    max_iterations: 1000,
};

/// Runs `buf` with `s`, `i` and an iterator at `current`, `step`, `remaining`; returns the exit
/// (kind, pc, slots) and the iterator's fields afterwards.
fn run(buf: &IrBuf, current: i64, step: i64, remaining: i64) -> (String, [u64; 2]) {
    let mut memory = Memory::default();
    let boxed_iter = crate::ir::types::box_bits(crate::ir::IrType::OBJ, ITER).expect("boxes");
    for (slot, bits) in [int(0), int(0), boxed_iter].into_iter().enumerate() {
        memory.store(CONFIG.base + 8 * slot as u64, Width::W64, bits);
    }
    memory.store(ITER, Width::W64, ITER_TYPE);
    let field = |f: Field| ITER + u64::from(f.offset());
    memory.store(field(Field::RangeItCurrent), Width::W64, int(current));
    memory.store(field(Field::RangeItStep), Width::W64, int(step));
    memory.store(field(Field::RangeItRemaining), Width::W64, int(remaining));
    let outcome = interp::run(buf, &mut memory, &CONFIG).expect("runs");
    let summary = match outcome {
        Outcome::Exit(exit) => format!("{:?} pc {} {:?}", exit.kind, exit.pc, exit.slots),
        Outcome::Limit { iterations } => format!("limit {iterations}"),
    };
    let fields = [
        memory.load(field(Field::RangeItCurrent), Width::W64),
        memory.load(field(Field::RangeItRemaining), Width::W64),
    ];
    (summary, fields)
}

fn parsed(text: &str) -> IrBuf {
    let buf = parse(text).expect("parses");
    verify(&buf, None).expect("verifies");
    buf
}

#[test]
fn the_range_iterator_stores_move_to_the_exits() {
    let mut deferred = parsed(&range_loop(""));
    assert_eq!(defer_stores(&mut deferred), 2);
    verify(&deferred, None).expect("deferred verifies");
    for store in [15, 17, 23, 24] {
        assert_eq!(
            deferred.ins(IrRef(REF_BIAS + store)).r(),
            RID_SINK,
            "{store:04}"
        );
    }
    let text = crate::ir::dump::dump(&deferred);
    // Before the pre-roll stores: nothing; between them and the body's: the pre-roll values
    // (in the body the PHIs' current ones); after the body's: theirs.
    assert!(
        text.contains("snap 1 ins 0005 pc 10 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0004 ]")
    );
    assert!(
        text.contains("[ S0005.rangeit.current=0012 S0005.rangeit.remaining=0013 0:0019 1:0008 ]")
    );
    assert!(
        text.contains("[ S0005.rangeit.current=0021 S0005.rangeit.remaining=0022 0:0019 1:0012 ]")
    );
}

#[test]
fn deferred_and_plain_loops_leave_the_same_state() {
    let plain = parsed(&range_loop(""));
    let mut deferred = plain.clone();
    defer_stores(&mut deferred);
    // Exits at the pre-roll's exhaustion guard, the body's, an overflow of `i + step`, and
    // after many iterations.
    let cases = [
        (0, 1, 0),
        (0, 1, 1),
        (0, 1, 5),
        (3, -2, 40),
        (Value::INT_MAX - 3, 2, 9),
    ];
    for (current, step, remaining) in cases {
        assert_eq!(
            run(&plain, current, step, remaining),
            run(&deferred, current, step, remaining),
            "{current} {step} {remaining}"
        );
    }
}

#[test]
fn observers_keep_the_stores() {
    // A load of one field keeps that field's stores and lets the other field defer; a helper
    // that may read memory or a raw load that may alias anything keeps both.
    let observers = [
        ("0030 > int FLOAD 0005 rangeit.current\n", 1),
        ("0030 val CALLS 0005 call:0\n", 0),
        ("0030 i64 XLOAD 0005 #0x3\n", 0),
        // A collection point: a list's `len` deferred past it would hide its new items from
        // the collector (`out.append((i, i + 1))`).
        ("0030 > tuple NEWTUPLE #2\n", 0),
    ];
    for (body, deferred) in observers {
        let text = range_loop_with(&body.replace("0030", "0025"));
        let mut buf = parse(&text).unwrap_or_else(|error| panic!("{body}: {error}"));
        assert_eq!(defer_stores(&mut buf), deferred, "{body}");
        // `rangeit.current`'s stores (0015, 0023) stay in every case.
        for store in [15, 23] {
            assert_ne!(
                buf.ins(IrRef(REF_BIAS + store)).r(),
                RID_SINK,
                "{body} {store:04}"
            );
        }
    }
}

#[test]
fn traces_without_a_loop_are_left_alone() {
    let text = range_loop("")
        .split("0018 > nil LOOP")
        .next()
        .expect("pre-roll")
        .to_owned();
    let mut buf = parse(&text).expect("parses");
    let before = buf.clone();
    assert_eq!(defer_stores(&mut buf), 0);
    assert_eq!(buf, before);
}

#[test]
fn deferral_stops_at_allocating_exits() {
    // A wide int in a later snapshot: its exit boxes it (allocates) before anything else.
    let text = range_loop("")
        .replace(
            "snap 4 ins 0025 pc 9 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0019 1:0012 ]",
            "snap 4 ins 0025 pc 9 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0019 1:0012 2:K012 ]",
        )
        .replace(
            "k K010 int KINT -1\n",
            "k K010 int KINT -1\nk K012 i64 KI64 7\n",
        );
    let mut buf = parse(&text).expect("parses");
    assert_eq!(defer_stores(&mut buf), 0);
}

#[test]
fn the_verifier_rejects_a_collection_while_a_store_is_deferred() {
    let mut deferred = parsed(&range_loop(""));
    defer_stores(&mut deferred);
    // The loop's POLL turned into an allocation: a collection there would trace the
    // iterator's stale fields.
    let text =
        crate::ir::dump::dump(&deferred).replace("0025 > nil POLL", "0025 > tuple NEWTUPLE #1");
    let buf = parse(&text).expect("parses");
    let error = verify(&buf, None).expect_err("collection point after a deferred store");
    assert!(
        error
            .to_string()
            .contains("may collect or read memory while a store from"),
        "{error}"
    );
}

/// `range_loop` with `body` (one instruction numbered 0025) before the loop's `POLL`.
fn range_loop_with(body: &str) -> String {
    // Any guard in the injected instruction exits after both stores, like POLL.
    range_loop("").replace(
        "0025 > nil POLL\n0026 int PHI 0004 0019\n0027 int PHI 0008 0012\n0028 int PHI 0012 0021\n0029 int PHI 0013 0022",
        &format!("{body}0026 > nil POLL\n0027 int PHI 0004 0019\n0028 int PHI 0008 0012\n0029 int PHI 0012 0021\n0030 int PHI 0013 0022"),
    )
}

#[test]
fn deferral_with_gc_points_verifies_and_behaves_like_the_plain_loop() {
    // Instructions after the stores that may or may not stand between a deferred store and a
    // collection; the pass must refuse every collection point, and whatever it defers must
    // verify (no collection while a store is pending) and run like the plain trace.
    let bodies = [
        ("0025 int ADD 0019 K008\n", true),
        ("0025 > tuple NEWTUPLE #2\n", false),
        ("0025 > list NEWLIST #1\n", false),
        ("0025 val CALLA 0005 call:0\n", false),
        ("0025 val CALLS 0005 call:0\n", false),
        ("0025 i64 CALLN 0013 call:0\n", true),
        ("0025 > int FLOAD 0005 rangeit.step\n", true),
    ];
    for (body, defers) in bodies {
        let text = range_loop_with(body);
        let plain = parse(&text).unwrap_or_else(|error| panic!("{body}: {error}"));
        let mut deferred = plain.clone();
        let count = defer_stores(&mut deferred);
        assert_eq!(count != 0, defers, "{body}");
        if count == 0 {
            continue;
        }
        verify(&deferred, None).unwrap_or_else(|error| panic!("{body}: {error}"));
        for (current, step, remaining) in [(0, 1, 0), (0, 1, 3), (5, 3, 17)] {
            assert_eq!(
                run(&plain, current, step, remaining),
                run(&deferred, current, step, remaining),
                "{body} {current} {step} {remaining}"
            );
        }
    }
}

#[test]
fn a_raw_i64_field_deferred_store_is_no_allocating_exit() {
    // `seqit.index` is a raw u64 field: its deferred store writes the i64 as is (no box), so a
    // snapshot carrying it is not an allocating exit (x2-w20: `invalid IR: snap 4`). A wide
    // int in a slot entry still is.
    let text = range_loop("").replace(
        "k K010 int KINT -1\n",
        "k K010 int KINT -1\nk K012 i64 KI64 7\n",
    );
    let buf = parse(&text).expect("parses");
    let wide = IrRef(REF_BIAS - 12);
    assert_eq!(buf.ty(wide), crate::ir::IrType::I64);
    let store = SnapEntry::store(
        IrRef(REF_BIAS + 5),
        StoreTarget::Field(Field::SeqItIndex as u16),
        wide,
    );
    let slot = SnapEntry::new(2, IrRef(REF_BIAS + 2), 0);
    assert!(!crate::ir::sunk::exit_allocates(&buf, &[store, slot]));
    assert!(crate::ir::sunk::exit_allocates(
        &buf,
        &[store, SnapEntry::new(2, wide, 0)]
    ));
}

#[test]
fn set_membership_tests_do_not_observe_deferred_stores() {
    // nqueens: `col not in columns` (`set_contains`, `Effects::LOAD_SET`) after the range
    // iterator's stores reads only the set and the key, so the stores still defer and the
    // trace verifies against the call table; a helper reading any memory (`dict_get`) keeps
    // them.
    for (id, defers) in [
        (crate::helpers::SET_CONTAINS.0, true),
        (crate::helpers::DICT_GET.0, false),
    ] {
        let body = format!("0025 nil CARG 0005 0012\n0026 val CALLL 0025 call:{id}\n");
        let text = range_loop(&body)
            .replace("snap 4 ins 0025 pc 9", "snap 4 ins 0027 pc 9")
            .replace(
                "0025 > nil POLL\n0026 int PHI 0004 0019\n0027 int PHI 0008 0012\n0028 int PHI 0012 0021\n0029 int PHI 0013 0022",
                "0027 > nil POLL\n0028 int PHI 0004 0019\n0029 int PHI 0008 0012\n0030 int PHI 0012 0021\n0031 int PHI 0013 0022",
            );
        let plain = parse(&text).unwrap_or_else(|error| panic!("{id}: {error}"));
        verify(&plain, Some(crate::helpers::table()))
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        let mut deferred = plain.clone();
        assert_eq!(defer_stores(&mut deferred) == 2, defers, "{id}");
        verify(&deferred, Some(crate::helpers::table()))
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        if defers {
            for (current, step, remaining) in [(0, 1, 0), (0, 1, 3), (5, 3, 17)] {
                assert_eq!(
                    run(&plain, current, step, remaining),
                    run(&deferred, current, step, remaining),
                    "{current} {step} {remaining}"
                );
            }
        }
    }
    // Without the call table the verifier cannot tell the reader and refuses the deferral.
    let body = format!(
        "0025 nil CARG 0005 0012\n0026 val CALLL 0025 call:{}\n",
        crate::helpers::SET_CONTAINS.0
    );
    let text = range_loop(&body)
        .replace("snap 4 ins 0025 pc 9", "snap 4 ins 0027 pc 9")
        .replace(
            "0025 > nil POLL\n0026 int PHI 0004 0019\n0027 int PHI 0008 0012\n0028 int PHI 0012 0021\n0029 int PHI 0013 0022",
            "0027 > nil POLL\n0028 int PHI 0004 0019\n0029 int PHI 0008 0012\n0030 int PHI 0012 0021\n0031 int PHI 0013 0022",
        );
    let mut deferred = parse(&text).expect("parses");
    assert_eq!(defer_stores(&mut deferred), 2);
    assert!(verify(&deferred, None).is_err());
}

// ── several stores per iteration, floats in inline values ──────────────────────────────────

/// An instance with two inline values.
const CELL: u64 = 0x5000;

/// `while cell.a < limit: cell.a += 1.0; (guard) cell.a += step` on a float inline value, the
/// way the recorder leaves it: two stores to one location in every iteration, a guard between
/// them. `extra` instructions (written `> tuple NEWTUPLE #1`, each under a snapshot of its
/// own) come before the loop test, whose snapshot also holds the entries `tail`.
fn twice_plain(extra: &[&str], tail: &str) -> String {
    let mut text = format!(
        "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 obj KOBJ {CELL:#x}
k K006 flt KFLT 0x3ff0000000000000
k K008 flt KFLT 0x408f400000000000
k K010 i64 KI64 7
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 ptr IREF K004 #0
0003 > flt ILOAD 0002
0004 flt ADD 0003 K006
0005 nil ISTORE 0002 0004
snap 1 ins 0006 pc 5 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0006 > flt SLOAD #0 #0x1
0007 > nil GT 0006 0004
0008 flt ADD 0004 0006
0009 nil ISTORE 0002 0008
"
    );
    let (mut snap, mut ins) = (2, 10);
    let head = |snap: i32, ins: i32, pc: i32, entries: &str| {
        format!(
            "snap {snap} ins {ins:04} pc {pc} top 2 depth 0 flags 0 count 0 mcofs 0 [ {entries}]\n"
        )
    };
    for instruction in extra {
        text += &head(snap, ins, 6, "");
        let _ = writeln!(text, "{ins:04} {instruction}");
        snap += 1;
        ins += 1;
    }
    text += &head(snap, ins, 6, tail);
    let _ = writeln!(text, "{ins:04} > nil LT 0008 K008");
    text += &head(snap + 1, ins + 1, 4, "");
    text
}

/// `text` after the loop optimisation with the recorder's optimiser.
fn looped(text: &str) -> IrBuf {
    let mut buf = parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    let mut opt = crate::opt::Opt::new();
    opt.set_mem(Box::new(crate::opt::mem::Mem::new(crate::helpers::table())));
    crate::opt::loop_::optimize(&mut buf, &mut opt).expect("loops");
    verify(&buf, None).expect("verifies");
    buf
}

/// Runs `buf` with the limit `step` in slot 0 and the cell's first value at `start`; the exit
/// and the cell's value afterwards.
fn run_cell(buf: &IrBuf, start: f64, step: f64) -> (String, u64) {
    let mut memory = Memory::default();
    memory.store(CONFIG.base, Width::W64, step.to_bits());
    let cell = CELL + u64::from(crate::ir::field::inline_value_offset(0));
    memory.store(cell, Width::W64, start.to_bits());
    let outcome = interp::run(buf, &mut memory, &CONFIG).expect("runs");
    let summary = match outcome {
        Outcome::Exit(exit) => format!("{:?} pc {} {:?}", exit.kind, exit.pc, exit.slots),
        Outcome::Limit { iterations } => format!("limit {iterations}"),
    };
    (summary, memory.load(cell, Width::W64))
}

#[test]
fn every_store_of_an_iteration_moves_to_the_exits() {
    let plain = looped(&twice_plain(&[], ""));
    let mut deferred = plain.clone();
    assert_eq!(defer_stores(&mut deferred), 1);
    verify(&deferred, None).expect("deferred verifies");
    let stores: Vec<IrRef> = deferred
        .inst_refs()
        .filter(|&r| deferred.op(r) == IrOp::ISTORE)
        .collect();
    assert_eq!(stores.len(), 4, "{}", crate::ir::dump::dump(&deferred));
    for store in stores {
        assert_eq!(deferred.ins(store).r(), RID_SINK);
    }
    // Leaving at the guard between the two stores of the pre-roll or of a later iteration,
    // at the loop test, and never (the limit): memory is what the plain loop leaves.
    for (start, step) in [
        (0.0, 0.5),
        (0.0, 3.0),
        (5.0, 7.25),
        (990.0, 4.0),
        (2.0, 2.5),
        (0.0, 1e9),
    ] {
        assert_eq!(
            run_cell(&plain, start, step),
            run_cell(&deferred, start, step),
            "{start} {step}\n{}",
            crate::ir::dump::dump(&deferred)
        );
    }
}

#[test]
fn float_inline_stores_stay_pending_across_collections() {
    // An allocation in the loop and a wide int in a snapshot (its exit boxes it): a float in
    // an inline value defers all the same, since memory keeps a value the collector can
    // trace; and the result verifies.
    let mut deferred = looped(&twice_plain(&["> tuple NEWTUPLE #1"], "1:K010 "));
    assert_eq!(defer_stores(&mut deferred), 1);
    verify(&deferred, None).expect("deferred verifies");
    // A call may read the value: nothing is deferred past one.
    let mut kept = looped(&twice_plain(&["val CALLS K004 call:0"], ""));
    assert_eq!(defer_stores(&mut kept), 0);
}

/// `while cell.a < limit: cell.a += 1.0; cell.a += other.a` with `other` in slot 1: the
/// pre-roll loads `other.a` after the first store and only then guards the two objects
/// apart.
fn other_plain() -> String {
    format!(
        "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 obj KOBJ {CELL:#x}
k K006 flt KFLT 0x3ff0000000000000
k K008 flt KFLT 0x408f400000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 ptr IREF K004 #0
0003 > flt ILOAD 0002
0004 flt ADD 0003 K006
0005 nil ISTORE 0002 0004
snap 1 ins 0006 pc 5 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0006 > obj SLOAD #1 #0x1
0007 ptr IREF 0006 #0
0008 > flt ILOAD 0007
0009 > nil NE 0006 K004
0010 flt ADD 0004 0008
0011 nil ISTORE 0002 0010
snap 2 ins 0012 pc 6 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0012 > nil LT 0010 K008
snap 3 ins 0013 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    )
}

#[test]
fn a_pre_roll_observer_leaves_the_body_stores_deferred() {
    const OTHER: u64 = 0x6000;
    let plain = looped(&other_plain());
    let mut deferred = plain.clone();
    assert_eq!(defer_stores(&mut deferred), 1);
    verify(&deferred, None).expect("deferred verifies");
    // The pre-roll's stores write memory (its load of `other.a` comes before the guard, and
    // must see them if `other` is the cell); the body's are the exits'.
    let loop_ref = deferred
        .inst_refs()
        .find(|&r| deferred.op(r) == IrOp::LOOP)
        .expect("a loop");
    let sunk = |r: IrRef| deferred.op(r) == IrOp::ISTORE && deferred.ins(r).r() == RID_SINK;
    let stores: Vec<IrRef> = deferred
        .inst_refs()
        .filter(|&r| deferred.op(r) == IrOp::ISTORE)
        .collect();
    // (The body's first store is dead: no guard stands between it and the second.)
    assert_eq!(stores.len(), 3, "{}", crate::ir::dump::dump(&deferred));
    for store in stores {
        assert_eq!(
            sunk(store),
            store > loop_ref,
            "{}",
            crate::ir::dump::dump(&deferred)
        );
    }
    let offset = u64::from(crate::ir::field::inline_value_offset(0));
    let run = |buf: &IrBuf, other: u64, start: f64, step: f64| {
        let mut memory = Memory::default();
        let boxed = crate::ir::types::box_bits(crate::ir::IrType::OBJ, other).expect("boxes");
        memory.store(CONFIG.base + 8, Width::W64, boxed);
        memory.store(CELL + offset, Width::W64, start.to_bits());
        if other != CELL {
            memory.store(other + offset, Width::W64, step.to_bits());
        }
        let outcome = interp::run(buf, &mut memory, &CONFIG).expect("runs");
        let summary = match outcome {
            Outcome::Exit(exit) => format!("{:?} pc {} {:?}", exit.kind, exit.pc, exit.slots),
            Outcome::Limit { iterations } => format!("limit {iterations}"),
        };
        (summary, memory.load(CELL + offset, Width::W64))
    };
    // Two objects (leaving at the loop test after one and after many iterations), and the
    // cell itself in slot 1 (the guard fails in the pre-roll).
    for (other, start, step) in [
        (OTHER, 0.0, 0.5),
        (OTHER, 0.0, 2000.0),
        (OTHER, 990.0, 3.25),
        (CELL, 1.0, 0.0),
        (CELL, 400.0, 0.0),
    ] {
        assert_eq!(
            run(&plain, other, start, step),
            run(&deferred, other, start, step),
            "{other:#x} {start} {step}\n{}",
            crate::ir::dump::dump(&deferred)
        );
    }
}

#[test]
fn dict_entry_stores_defer_and_respect_aliasing_and_exit_flush() {
    dict_store_exits(false);
    dict_store_exits(true);
}

fn dict_store_exits(inline: bool) {
    const DICT_A: u64 = 0x4_0000;
    const ENTRIES_A: u64 = 0x6_0000;
    const LIMIT: i64 = 12;
    let plain_ir = format!(
        "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 u32 K32 77
k K005 i64 KI64 1
k K007 i64 KI64 3
k K009 int KINT 1
k K011 int KINT {LIMIT}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > dict SLOAD #0 #0x1
0003 u32 FLOAD 0002 dict.keys_version
0004 > nil EQ 0003 K004
0005 ptr FLOAD 0002 dict.entries
0006 ptr AREF 0005 K005
0007 > int ALOAD 0006
0008 ptr AREF 0005 K007
0009 > int ALOAD 0008
0010 > int ADDOV 0007 0009
0011 nil ASTORE 0006 0010
0012 > int ADDOV 0009 K009
0013 nil ASTORE 0008 0012
0014 > nil LT 0012 K011
snap 1 ins 0015 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    );
    let layout = |ir: String| {
        if inline {
            ir.replace("FLOAD 0002 dict.entries", "FREF 0002 dict.inline_values")
                .replace("FLOAD 0003 dict.entries", "FREF 0003 dict.inline_values")
                .replace("u32 K32 77", "u16 K32 77")
                .replace("u32 FLOAD 0002 dict.keys_version", "u16 FLOAD 0002 dict.shape")
        } else {
            ir
        }
    };
    let plain_ir = layout(plain_ir);
    // All three arithmetic/limit guards share a snapshot in the sparse trace. Its
    // post-store guards cannot replay either new value from the old snapshot.
    let sparse = looped(&plain_ir);
    let mut kept = sparse.clone();
    assert_eq!(defer_stores(&mut kept), 0);
    // Bytecode with a distinct resume point after each assignment can defer both stores.
    let plain = looped(&plain_ir
        .replace("snap 1 ins 0015", "snap 3 ins 0015")
        .replace("0012 > int ADDOV", "snap 1 ins 0012 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n0012 > int ADDOV")
        .replace("0014 > nil LT", "snap 2 ins 0014 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n0014 > nil LT"));
    let mut deferred = plain.clone();
    assert_eq!(defer_stores(&mut deferred), 2);
    verify(&deferred, None).expect("deferred dict stores verify");
    let dumped = crate::ir::dump::dump(&deferred);
    let markers = if inline { ["S0002{1}=", "S0002{3}="] } else { ["S0002[1]=", "S0002[3]="] };
    for marker in markers {
        assert!(dumped.contains(marker), "missing deferred target {marker}:\n{dumped}");
    }
    let reparsed = parse(&dumped).expect("deferred dict IR parses");
    assert_eq!(crate::ir::dump::dump(&reparsed), dumped);
    let run_dict = |buf: &IrBuf, x: i64, y: i64| {
        let mut memory = Memory::default();
        let boxed = crate::ir::types::box_bits(crate::ir::IrType::DICT, DICT_A).expect("boxes");
        memory.store(CONFIG.base, Width::W64, boxed);
        let entries = if inline {
            memory.store(DICT_A + u64::from(Field::DictShape.offset()), Width::W16, 77);
            DICT_A + u64::from(Field::DictInlineValues.offset())
        } else {
            memory.store(DICT_A + u64::from(Field::DictKeysVersion.offset()), Width::W32, 77);
            memory.store(DICT_A + u64::from(Field::DictEntries.offset()), Width::W64, ENTRIES_A);
            ENTRIES_A
        };
        memory.store(entries + 8, Width::W64, int(x));
        memory.store(entries + 24, Width::W64, int(y));
        let outcome = interp::run(buf, &mut memory, &CONFIG).expect("runs");
        let summary = match outcome {
            Outcome::Exit(exit) => format!("{:?} pc {} {:?}", exit.kind, exit.pc, exit.slots),
            Outcome::Limit { iterations } => format!("limit {iterations}"),
        };
        (
            summary,
            memory.load(entries + 8, Width::W64),
            memory.load(entries + 24, Width::W64),
        )
    };
    for (x, y) in [(1, 2), (0, 0), (5, LIMIT - 1), (10, LIMIT + 5), (-1, Value::INT_MAX)] {
        assert_eq!(run_dict(&sparse, x, y), run_dict(&kept, x, y));
        assert_eq!(run_dict(&plain, x, y), run_dict(&deferred, x, y));
    }

    // Two potentially aliasing dicts writing word 1 must NOT defer stores into word 1.
    let alias_ir = format!(
        "trace 2 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 int KINT 1
k K008 int KINT {LIMIT}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > dict SLOAD #0 #0x1
0003 > dict SLOAD #1 #0x1
0004 ptr FLOAD 0002 dict.entries
0005 ptr AREF 0004 K004
0006 > int ALOAD 0005
0007 > int ADDOV 0006 K006
0008 nil ASTORE 0005 0007
0009 ptr FLOAD 0003 dict.entries
0010 ptr AREF 0009 K004
0011 > int ALOAD 0010
0012 > nil LT 0007 K008
snap 1 ins 0013 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    );
    let mut aliased = looped(&layout(alias_ir));
    assert_eq!(
        defer_stores(&mut aliased),
        0,
        "aliasing dict load must block deferral:\n{}",
        crate::ir::dump::dump(&aliased)
    );
}
