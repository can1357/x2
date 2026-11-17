//! Store-deferral tests: the pass on the `for i in range(n): s += i` loop and its variants,
//! and differential runs of deferred against plain traces on the reference interpreter.

use std::collections::HashMap;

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
    let plain = parsed(&range_loop(""));
    let mut deferred = plain.clone();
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
        ("0030 u64 XLOAD 0005 #0x3\n", 0),
    ];
    for (body, deferred) in observers {
        let text = range_loop(&body.replace("0030", "0025"))
            .replace("snap 4 ins 0025 pc 9", "snap 4 ins 0026 pc 9")
            .replace("0025 > nil POLL\n0026 int PHI 0004 0019\n0027 int PHI 0008 0012\n0028 int PHI 0012 0021\n0029 int PHI 0013 0022",
                     "0026 > nil POLL\n0027 int PHI 0004 0019\n0028 int PHI 0008 0012\n0029 int PHI 0012 0021\n0030 int PHI 0013 0022");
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
