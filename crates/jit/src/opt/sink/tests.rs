//! Tests of allocation sinking: which allocations sink, and a differential test through the
//! reference interpreter (a sunk trace takes the same exits as the unsunk one and every
//! materialised object has the contents the real allocation had).

use std::collections::HashMap;

use abi::Value;

use super::*;
use crate::ir::interp::{self, Config, Env, Exit, Outcome, Width};
use crate::ir::ops::SLOAD_TYPECHECK;
use crate::ir::parse::parse;
use crate::ir::verify::verify;
use crate::ir::{ArgKind, CallId, CallInfo, Effects, IrType};

/// A store-anywhere helper (`CALLS`).
static CALLS: [CallInfo; 1] = [CallInfo {
    name: "write",
    addr: 0,
    args: &[ArgKind::Ptr, ArgKind::Val],
    ret: IrType::NIL,
    effects: Effects::STORE,
}];

/// Memory as aligned words; tuples get their length at offset 16 and items from 24; the
/// addresses of iterators (`NEWITER`) are remembered.
#[derive(Default, Clone, Debug)]
struct FakeEnv {
    words: HashMap<u64, u64>,
    next: u64,
    iterators: Vec<u64>,
}

impl Env for FakeEnv {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        let word = self.words.get(&(addr & !7)).copied().unwrap_or(0);
        let bits = width.bytes() * 8;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1 << bits) - 1
        };
        (word >> ((addr & 7) * 8)) & mask
    }

    fn store(&mut self, addr: u64, width: Width, bits: u64) {
        let key = addr & !7;
        let shift = (addr & 7) * 8;
        let size = width.bytes() * 8;
        let mask = if size == 64 {
            u64::MAX
        } else {
            ((1_u64 << size) - 1) << shift
        };
        let word = self.words.get(&key).copied().unwrap_or(0);
        self.words
            .insert(key, (word & !mask) | ((bits << shift) & mask));
    }

    fn alloc(&mut self, op: IrOp, template: u64, count: u16) -> u64 {
        self.next += 0x100 + 8 * u64::from(count);
        let addr = 0x10_0000 + self.next;
        if op == IrOp::NEWITER {
            self.iterators.push(addr);
        } else if op == IrOp::NEWCOMPACTDICT {
            use objects::dict::Dict;
            let entries = addr + Dict::INLINE_VALUES_OFFSET as u64;
            self.store(addr + Dict::LITERAL_OWNER_OFFSET as u64, Width::W64, template);
            self.store(addr + Dict::ENTRIES_OFFSET as u64, Width::W64, entries);
            for word in 0..count {
                self.store(entries + 8 * u64::from(word), Width::W64, Value::NONE.to_bits());
            }
        } else {
            self.store(addr + 16, Width::W64, u64::from(count));
        }
        addr
    }

    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        if id.0 == 0 {
            self.store(args[0], Width::W64, args[1]);
        }
        0
    }

    fn step(&mut self, _pc: u32) {}

    fn barrier(&mut self, _owner: u64) {}
}

/// A value with tuples and iterators replaced by their contents, for comparing two runs.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Deep {
    Bits(u64),
    Tuple(Vec<Self>),
    /// An iterator: its sequence and index.
    Iter(Box<Self>, u64),
}

fn deep(env: &mut FakeEnv, bits: u64) -> Deep {
    let value = Value::from_bits(bits);
    if value.is_tuple() {
        let addr = value.addr() as u64;
        let len = env.load(addr + 16, Width::W64);
        let items = (0..len)
            .map(|k| {
                let item = env.load(addr + 24 + 8 * k, Width::W64);
                deep(env, item)
            })
            .collect();
        Deep::Tuple(items)
    } else if value.is_heap() && env.iterators.contains(&(value.addr() as u64)) {
        let addr = value.addr() as u64;
        let sequence = env.load(addr + u64::from(Field::SeqItSequence.offset()), Width::W64);
        let index = env.load(addr + u64::from(Field::SeqItIndex.offset()), Width::W64);
        Deep::Iter(Box::new(deep(env, sequence)), index)
    } else {
        Deep::Bits(bits)
    }
}

fn deep_exit(env: &mut FakeEnv, exit: &Exit) -> Vec<(u32, Deep)> {
    exit.slots
        .iter()
        .map(|slot| (slot.slot, deep(env, slot.bits)))
        .collect()
}

const CONFIG: Config = Config {
    base: 0x8000,
    th: 0xf000,
    max_iterations: 100,
};

fn run(buf: &IrBuf, env: &mut FakeEnv) -> Exit {
    match interp::run(buf, env, &CONFIG).expect("runs") {
        Outcome::Exit(exit) => exit,
        Outcome::Limit { iterations } => panic!("limit after {iterations}"),
    }
}

fn int(v: i64) -> u64 {
    Value::int(v).expect("immediate").to_bits()
}

const HEAD: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 0
k K006 int KINT 7
k K008 obj KOBJ 0x1000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > tuple NEWTUPLE #1
0004 ptr FREF 0003 tuple.item0
0005 ptr AREF 0004 K004
0006 nil ASTORE 0005 0002
";

/// Parses `HEAD` plus `tail`, verifies it, and returns it with a sunk copy.
fn traces(tail: &str) -> (IrBuf, IrBuf, usize) {
    let plain = parse(&format!("{HEAD}{tail}")).expect("parses");
    verify(&plain, Some(&CALLS)).expect("verifies");
    let mut sunk = plain.clone();
    let count = sink(&mut sunk);
    verify(&sunk, Some(&CALLS)).expect("sunk verifies");
    (plain, sunk, count)
}

/// A guard whose snapshot restores the tuple; the trace's last snapshot does not (without a
/// `LOOP` the last snapshot's values never sink).
const SNAP_TUPLE: &str =
    "snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0002 ]
0007 > nil NE 0002 K006
snap 2 ins 0008 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";

#[test]
fn a_tuple_only_snapshots_use_sinks_and_materialises() {
    let (plain, sunk, count) = traces(SNAP_TUPLE);
    assert_eq!(count, 1);
    assert!(sunk.sink_tags);
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 3)).r(), RID_SINK);
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 6)).r(), RID_SINK);
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 2)).r(), RID_NONE);
    assert!(sunk.snap_entries(1)[0].is_sink());
    for start in [7, 8] {
        let (mut a, mut b) = (FakeEnv::default(), FakeEnv::default());
        a.store(0x8000, Width::W64, int(start));
        b.store(0x8000, Width::W64, int(start));
        let (x, y) = (run(&plain, &mut a), run(&sunk, &mut b));
        assert_eq!((x.kind, x.pc), (y.kind, y.pc));
        assert_eq!(deep_exit(&mut a, &x), deep_exit(&mut b, &y));
    }
}

#[test]
fn a_tuple_stored_into_a_sunk_tuple_sinks_too() {
    let tail = "0007 > tuple NEWTUPLE #1
0008 ptr FREF 0007 tuple.item0
0009 ptr AREF 0008 K004
0010 nil ASTORE 0009 0003
snap 1 ins 0011 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0002 ]
0011 > nil NE 0002 K006
snap 2 ins 0012 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (plain, sunk, count) = traces(tail);
    assert_eq!(count, 2, "the outer tuple and the inner one it holds");
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 10)).r(), RID_SINK);
    let objects = crate::ir::sunk::sunk_objects(&sunk, 1);
    let allocs: Vec<IrRef> = objects.iter().map(|object| object.alloc).collect();
    assert_eq!(allocs, [IrRef(REF_BIAS + 7), IrRef(REF_BIAS + 3)]);
    let (mut a, mut b) = (FakeEnv::default(), FakeEnv::default());
    a.store(0x8000, Width::W64, int(7));
    b.store(0x8000, Width::W64, int(7));
    let (x, y) = (run(&plain, &mut a), run(&sunk, &mut b));
    assert_eq!((x.kind, x.pc), (y.kind, y.pc));
    let expected = Deep::Tuple(vec![Deep::Tuple(vec![Deep::Bits(int(7))])]);
    assert_eq!(deep_exit(&mut b, &y)[0], (1, expected));
    assert_eq!(deep_exit(&mut a, &x), deep_exit(&mut b, &y));
}

#[test]
fn compact_dict_exit_reuses_the_template_and_restores_aliased_children() {
    let tail = "0007 > dict NEWCOMPACTDICT K008 #1
0008 ptr FLOAD 0007 dict.entries
0009 ptr AREF 0008 K004
0010 nil ASTORE 0009 0003
snap 1 ins 0011 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0007 3:0003 ]
0011 > nil NE 0002 K006
snap 2 ins 0012 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (plain, sunk, count) = traces(tail);
    assert_eq!(count, 2, "the compact dict and its tuple child sink");
    for ir in [&plain, &sunk] {
        let mut env = FakeEnv::default();
        env.store(CONFIG.base, Width::W64, int(7));
        let exit = run(ir, &mut env);
        let [a, alias, child] = exit.slots.as_slice() else { panic!("expected three slots") };
        assert_eq!(a.bits, alias.bits);
        let dict = Value::from_bits(a.bits).addr() as u64;
        use objects::dict::Dict;
        assert_eq!(env.load(dict + Dict::LITERAL_OWNER_OFFSET as u64, Width::W64), 0x1000);
        assert_eq!(env.load(dict + Dict::INLINE_VALUES_OFFSET as u64, Width::W64), child.bits);
        assert_eq!(deep(&mut env, child.bits), Deep::Tuple(vec![Deep::Bits(int(7))]));
    }
}

#[test]
fn an_iterator_over_a_sunk_tuple_sinks_with_it() {
    let tail = "0007 > obj NEWITER 0003 #1
0008 ptr FREF 0007 seqit.index
0009 nil FSTORE 0008 K004
snap 1 ins 0010 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0002 ]
0010 > nil NE 0002 K006
snap 2 ins 0011 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (plain, sunk, count) = traces(tail);
    assert_eq!(count, 2, "the iterator and its sequence");
    // An exit materialises the iterator over a materialised tuple at index 0.
    for (buf, mut env) in [(plain, FakeEnv::default()), (sunk, FakeEnv::default())] {
        env.store(0x8000, Width::W64, int(7));
        let exit = run(&buf, &mut env);
        let iterator = Value::from_bits(exit.slots[0].bits).addr() as u64;
        let sequence = env.load(
            iterator + u64::from(Field::SeqItSequence.offset()),
            Width::W64,
        );
        assert_eq!(
            deep(&mut env, sequence),
            Deep::Tuple(vec![Deep::Bits(int(7))])
        );
        assert_eq!(
            env.load(iterator + u64::from(Field::SeqItIndex.offset()), Width::W64),
            0
        );
    }
}

#[test]
fn a_range_iterator_sinks_and_materialises_with_its_state() {
    // `iter(range(start, stop))` as the recorder makes it (ADR 0161): the type's constant,
    // then the current value and the remaining count stored; the step is the fresh object's.
    let tail = "0007 > obj NEWITER K008 #2
0008 ptr FREF 0007 rangeit.current
0009 nil FSTORE 0008 0002
0010 ptr FREF 0007 rangeit.remaining
0011 nil FSTORE 0010 K006
snap 1 ins 0012 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0002 ]
0012 > nil NE 0002 K006
snap 2 ins 0013 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (plain, sunk, count) = traces(tail);
    assert_eq!(count, 2, "the iterator (and the head's unused tuple)");
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 7)).r(), RID_SINK);
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 9)).r(), RID_SINK);
    assert_eq!(sunk.ins(IrRef(REF_BIAS + 11)).r(), RID_SINK);
    let objects = crate::ir::sunk::sunk_objects(&sunk, 1);
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].count, crate::ir::ops::NEWITER_RANGE);
    assert_eq!(objects[0].stores.len(), 2);
    for (buf, mut env) in [(plain, FakeEnv::default()), (sunk, FakeEnv::default())] {
        env.store(0x8000, Width::W64, int(7));
        let exit = run(&buf, &mut env);
        let iterator = Value::from_bits(exit.slots[0].bits).addr() as u64;
        let mut field = |field: Field| env.load(iterator + u64::from(field.offset()), Width::W64);
        assert_eq!(field(Field::RangeItCurrent), int(7));
        assert_eq!(field(Field::RangeItStep), int(1));
        assert_eq!(field(Field::RangeItRemaining), int(7));
    }
}

#[test]
fn a_range_iterator_takes_no_other_store() {
    // A store of the step is not part of the object the exit rebuilds: the iterator stays.
    let tail = "0007 > obj NEWITER K008 #2
0008 ptr FREF 0007 seqit.index
0009 nil FSTORE 0008 K004
snap 1 ins 0010 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 2:0002 ]
0010 > nil NE 0002 K006
snap 2 ins 0011 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (_, sunk, _) = traces(tail);
    assert_ne!(sunk.ins(IrRef(REF_BIAS + 7)).r(), RID_SINK);
}

#[test]
fn values_stored_into_an_escaping_object_escape() {
    // The outer tuple is stored into a cell: both stay.
    let tail = "0007 > tuple NEWTUPLE #1
0008 ptr FREF 0007 tuple.item0
0009 ptr AREF 0008 K004
0010 nil ASTORE 0009 0003
0011 ptr FREF K008 cell.contents
0012 nil FSTORE 0011 0007
snap 1 ins 0013 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (_, _, count) = traces(tail);
    assert_eq!(count, 0);
}

#[test]
fn escaping_tuples_stay() {
    let cases = [
        // Loaded from.
        "0007 val ALOAD 0005\nsnap 1 ins 0008 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 ]\n",
        // Stored into an object.
        "0007 ptr FREF K008 cell.contents\n0008 nil FSTORE 0007 0003\n\
snap 1 ins 0009 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]\n",
        // Kept by `USE` (the instance of a class with a finalizer, `record::calls::class_call`).
        "0007 nil USE 0003\nsnap 1 ins 0008 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]\n",
        // Passed to a call.
        "k K010 ptr KPTR 0x2000\n0007 val BOX 0003\n0008 nil CARG K010 0007\n0009 nil CALLS 0008 call:0\n\
snap 1 ins 0010 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]\n",
    ];
    for tail in cases {
        let (_, sunk, count) = traces(tail);
        assert_eq!(count, 0, "{tail}");
        assert!(!sunk.sink_tags);
    }
}

#[test]
fn values_a_callg_writes_back_never_sink() {
    let tail = "snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0002 ]
k K010 u32 K32 1
0007 nil CALLG K010
snap 2 ins 0008 pc 6 top 4 depth 0 flags 1 count 0 mcofs 0 [ ]
0008 > nil NE 0002 K006
snap 3 ins 0009 pc 7 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";
    let (_, sunk, count) = traces(tail);
    assert_eq!(count, 0);
    assert!(!sunk.sink_tags);
    // The same tuple in a guard's snapshot without the CALLG sinks.
    let (_, _, count) = traces(SNAP_TUPLE);
    assert_eq!(count, 1);
}

#[test]
fn a_variable_index_store_is_not_sinkable() {
    let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > tuple NEWTUPLE #1
0005 ptr FREF 0004 tuple.item0
0006 ptr AREF 0005 0003
0007 nil ASTORE 0006 0002
snap 1 ins 0008 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 ]
0008 > nil LT 0002 0002
snap 2 ins 0009 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
";
    let mut buf = parse(text).expect("parses");
    verify(&buf, None).expect("verifies");
    assert_eq!(sink(&mut buf), 0);
}

/// An `__init__` appending two inline values to a fresh instance (capacity 2): the initial
/// counts store, then per append the value and the raised `used` count. Exits after the
/// first append (slot 0 is 7) and after the second (8) restore the instance.
const INIT_APPENDS: &str = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 7
k K006 int KINT 8
k K008 obj KOBJ 0x1000
k K010 u32 K32 131074
k K011 u32 K32 131330
k K012 u32 K32 131586
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > obj NEWOBJ K008 #0
0004 ptr FREF 0003 hdr.aux
0005 nil FSTORE 0004 K010
0006 ptr IREF 0003 #0
0007 nil ISTORE 0006 0002
0008 nil FSTORE 0004 K011
snap 1 ins 0009 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0002 ]
0009 > nil NE 0002 K004
0010 ptr IREF 0003 #1
0011 nil ISTORE 0010 0002
0012 nil FSTORE 0004 K012
snap 2 ins 0013 pc 2 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0002 ]
0013 > nil NE 0002 K006
snap 3 ins 0014 pc 3 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]
";

#[test]
fn instances_with_appended_values_sink_and_materialise_mid_init() {
    let plain = parse(INIT_APPENDS).expect("parses");
    verify(&plain, Some(&CALLS)).expect("verifies");
    let mut sunk = plain.clone();
    assert_eq!(sink(&mut sunk), 1);
    verify(&sunk, Some(&CALLS)).expect("sunk verifies");
    for r in [3, 5, 7, 8, 11, 12] {
        assert_eq!(sunk.ins(IrRef(REF_BIAS + r)).r(), RID_SINK, "{r}");
    }
    for (start, used) in [(7, 1), (8, 2)] {
        let (mut a, mut b) = (FakeEnv::default(), FakeEnv::default());
        a.store(0x8000, Width::W64, int(start));
        b.store(0x8000, Width::W64, int(start));
        let (x, y) = (run(&plain, &mut a), run(&sunk, &mut b));
        assert_eq!((x.kind, x.pc), (y.kind, y.pc));
        let object = |env: &mut FakeEnv, exit: &Exit| {
            let slot = exit
                .slots
                .iter()
                .find(|slot| slot.slot == 1)
                .expect("restored");
            let addr = Value::from_bits(slot.bits).addr() as u64;
            let aux = env.load(addr + u64::from(Field::HdrAux.offset()), Width::W32);
            let values: Vec<u64> = (0..used)
                .map(|i| env.load(addr + 16 + 8 * i, Width::W64))
                .collect();
            (aux, values)
        };
        let (expected, got) = (object(&mut a, &x), object(&mut b, &y));
        assert_eq!(expected, got);
        assert_eq!(got.0, 0x2_0002 | used << 8);
    }
}

#[test]
fn no_allocations_leave_the_trace_unchanged() {
    let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
";
    let mut buf = parse(text).expect("parses");
    let before = buf.clone();
    assert_eq!(sink(&mut buf), 0);
    assert_eq!(buf, before);
}

/// A loop allocating a tuple per iteration: `t = (x + 1,)` with `x` loop-carried; the body's
/// snapshot restores the current tuple, `x`, and the previous tuple (the `PHI`'s left side).
fn loop_trace(body_value: &str) -> String {
    format!(
        "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 0
k K006 int KINT 1
k K008 int KINT 5
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int ADDOV 0002 K006
0004 > + tuple NEWTUPLE #1
0005 ptr FREF 0004 tuple.item0
0006 ptr AREF 0005 K004
0007 nil ASTORE 0006 0003
snap 1 ins 0008 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0004 2:0003 ]
0008 > nil LT 0003 K008
0009 > nil LOOP
0010 > int ADDOV 0003 K006
0011 > tuple NEWTUPLE #1
0012 ptr FREF 0011 tuple.item0
0013 ptr AREF 0012 K004
0014 nil ASTORE 0013 {body_value}
snap 2 ins 0015 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 1:0011 2:0010 3:0004 ]
0015 > nil LT 0010 K008
0016 int PHI 0003 0010
0017 tuple PHI 0004 0011
"
    )
}

#[test]
fn loop_carried_allocations_sink_when_their_stores_correspond() {
    let plain = parse(&loop_trace("0010")).expect("parses");
    verify(&plain, None).expect("verifies");
    let mut sunk = plain.clone();
    assert_eq!(sink(&mut sunk), 2);
    verify(&sunk, None).expect("sunk verifies");
    let (mut a, mut b) = (FakeEnv::default(), FakeEnv::default());
    a.store(0x8000, Width::W64, int(0));
    b.store(0x8000, Width::W64, int(0));
    let (x, y) = (run(&plain, &mut a), run(&sunk, &mut b));
    assert_eq!((x.kind, x.pc, x.iterations), (y.kind, y.pc, y.iterations));
    let expected = vec![
        (1, Deep::Tuple(vec![Deep::Bits(int(5))])),
        (2, Deep::Bits(int(5))),
        (3, Deep::Tuple(vec![Deep::Bits(int(4))])),
    ];
    assert_eq!(deep_exit(&mut a, &x), expected);
    assert_eq!(deep_exit(&mut b, &y), expected);
}

/// After sinking, the only kept instructions that use a sunk allocation are address
/// computations its sunk stores use (the assembler skips them unused); anything else would
/// make the register allocator give the allocation a register.
fn assert_sunk_closed(buf: &IrBuf) {
    let sunk = |r: IrRef| {
        !r.is_const() && r.0 >= REF_BIAS && buf.op(r).is_sinkable() && buf.ins(r).r() == RID_SINK
    };
    for r in buf.inst_refs() {
        let ins = buf.ins(r);
        if ins.r() == RID_SINK || matches!(ins.op(), IrOp::FREF | IrOp::AREF | IrOp::IREF) {
            continue;
        }
        if ins.op() == IrOp::FLOAD && ins.op2 == Field::ListItems as u16 {
            continue;
        }
        let info = ins.op().info();
        for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            if mode == Operand::Ref && operand >= REF_BIAS {
                assert!(
                    !sunk(IrRef(operand)),
                    "{r:?} uses the sunk allocation {operand:#x}"
                );
            }
        }
    }
    for n in 0..buf.snaps().len() as u32 {
        for entry in buf.snap_entries(n) {
            if !entry.is_frame() && entry.is_sink() {
                assert!(
                    sunk(entry.value()),
                    "snapshot {n}: SINK entry without a sunk allocation"
                );
            }
        }
    }
}

#[test]
fn phis_of_sunk_pairs_are_sunk_too() {
    let mut buf = parse(&loop_trace("0010")).expect("parses");
    assert_eq!(sink(&mut buf), 2);
    assert_eq!(buf.ins(IrRef(REF_BIAS + 17)).r(), RID_SINK, "tuple PHI");
    assert_eq!(buf.ins(IrRef(REF_BIAS + 16)).r(), RID_NONE, "int PHI");
    assert_sunk_closed(&buf);
}

/// deltablue's trace 31 (the 09:12 build aborted it with `SINK entry without a sunk
/// allocation`): a tuple per iteration joined by a `PHI`, the body's snapshots restoring the
/// previous iteration's tuple. The `PHI` was left untagged, so the assembler gave both sunk
/// operands registers.
#[test]
fn deltablue_trace_31_sinks_its_tuple_pair_closed() {
    let mut buf = parse(include_str!("deltablue_trace31.ir")).expect("parses");
    verify(&buf, Some(crate::helpers::table())).expect("verifies");
    assert_eq!(sink(&mut buf), 2);
    verify(&buf, Some(crate::helpers::table())).expect("sunk verifies");
    assert_eq!(
        buf.ins(IrRef(REF_BIAS + 126)).r(),
        RID_SINK,
        "tuple PHI 0126"
    );
    assert_sunk_closed(&buf);
}

#[test]
fn loop_carried_allocations_with_mismatched_stores_stay() {
    let plain = parse(&loop_trace("0002")).expect("parses");
    verify(&plain, None).expect("verifies");
    let mut sunk = plain;
    assert_eq!(sink(&mut sunk), 0);
}

// ── differential test ──────────────────────────────────────────────────────────────────

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const OBJECT: u64 = 0x1000;

/// Takes a snapshot at `pc` restoring the last twelve values and tuples.
fn snapshot_here(buf: &mut IrBuf, vals: &[IrRef], tuples: &[IrRef], pc: u32) {
    let mut entries: Vec<SnapEntry> = vals
        .iter()
        .chain(tuples)
        .rev()
        .take(12)
        .enumerate()
        .map(|(i, r)| SnapEntry::new(4 + i as u32, *r, 0))
        .collect();
    entries.sort_by_key(|entry| entry.slot());
    buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
}

/// The tuples and iterators a snapshot may restore.
fn held(tuples: &[IrRef], iterators: &[IrRef]) -> Vec<IrRef> {
    [tuples, iterators].concat()
}

/// Builds a random straight-line trace allocating tuples of values, letting some escape, and
/// exiting at random guards.
fn random_trace(rng: &mut Rng) -> IrBuf {
    let mut buf = IrBuf::new(1, 0, 0, 0);
    buf.snapshot(0, 64, 0, 0, &[]).expect("room");
    let obj = buf.kobj(IrType::OBJ, OBJECT).expect("room");
    let mut vals: Vec<IrRef> = (0..2)
        .map(|slot| {
            buf.emit(IrOp::SLOAD, IrType::INT.guarded(), slot, SLOAD_TYPECHECK)
                .expect("room")
        })
        .collect();
    vals.push(buf.kint(3).expect("room"));
    let mut tuples: Vec<IrRef> = Vec::new();
    let mut iterators: Vec<IrRef> = Vec::new();
    let mut pc = 1;
    for _ in 0..24 {
        match rng.below(7) {
            0 | 1 => {
                // An allocation's exit re-executes its bytecode: it starts a snapshot.
                snapshot_here(&mut buf, &vals, &held(&tuples, &iterators), pc);
                pc += 1;
                let n = 1 + rng.below(3) as u16;
                let tuple = buf
                    .emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), n, 0)
                    .expect("room");
                let base = buf
                    .emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)
                    .expect("room");
                for k in 0..n {
                    let index = buf.ki64(i64::from(k)).expect("room");
                    let aref = buf
                        .emit(IrOp::AREF, IrType::PTR, base.0, index.0)
                        .expect("room");
                    let pool = if tuples.is_empty() || rng.below(4) != 0 {
                        &vals
                    } else {
                        &tuples
                    };
                    let value = pool[rng.below(pool.len() as u64) as usize];
                    buf.emit(IrOp::ASTORE, IrType::NIL, aref.0, value.0)
                        .expect("room");
                }
                tuples.push(tuple);
            }
            2 if !tuples.is_empty() => {
                let tuple = tuples[rng.below(tuples.len() as u64) as usize];
                match rng.below(3) {
                    0 => {
                        let fref = buf
                            .emit(IrOp::FREF, IrType::PTR, obj.0, Field::CellContents as u16)
                            .expect("room");
                        buf.emit(IrOp::FSTORE, IrType::NIL, fref.0, tuple.0)
                            .expect("room");
                    }
                    1 => {
                        let base = buf
                            .emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)
                            .expect("room");
                        let index = buf.ki64(0).expect("room");
                        let aref = buf
                            .emit(IrOp::AREF, IrType::PTR, base.0, index.0)
                            .expect("room");
                        let item = buf.emit(IrOp::ALOAD, IrType::VAL, aref.0, 0).expect("room");
                        let fref = buf
                            .emit(
                                IrOp::FREF,
                                IrType::PTR,
                                obj.0,
                                Field::RangeItRemaining as u16,
                            )
                            .expect("room");
                        buf.emit(IrOp::FSTORE, IrType::NIL, fref.0, item.0)
                            .expect("room");
                    }
                    _ => {
                        let ptr = buf.kptr(OBJECT + 24).expect("room");
                        let boxed = buf.emit(IrOp::BOX, IrType::VAL, tuple.0, 0).expect("room");
                        let carg = buf
                            .emit(IrOp::CARG, IrType::NIL, ptr.0, boxed.0)
                            .expect("room");
                        buf.emit(IrOp::CALLS, IrType::NIL, carg.0, 0).expect("room");
                    }
                }
            }
            3 if !tuples.is_empty() => {
                // A tuple iterator, sometimes stepped once.
                snapshot_here(&mut buf, &vals, &held(&tuples, &iterators), pc);
                pc += 1;
                let tuple = tuples[rng.below(tuples.len() as u64) as usize];
                let iterator = buf
                    .emit(IrOp::NEWITER, IrType::OBJ.guarded(), tuple.0, 1)
                    .expect("room");
                if rng.below(2) == 0 {
                    let fref = buf
                        .emit(
                            IrOp::FREF,
                            IrType::PTR,
                            iterator.0,
                            Field::SeqItIndex as u16,
                        )
                        .expect("room");
                    let one = buf.ki64(1).expect("room");
                    buf.emit(IrOp::FSTORE, IrType::NIL, fref.0, one.0)
                        .expect("room");
                }
                iterators.push(iterator);
            }
            _ => {
                snapshot_here(&mut buf, &vals, &held(&tuples, &iterators), pc);
                pc += 1;
                let v = vals[rng.below(2) as usize];
                let k = buf.kint(rng.below(3) as i64).expect("room");
                buf.emit(IrOp::NE, IrType::NIL.guarded(), v.0, k.0)
                    .expect("room");
            }
        }
    }
    // The last snapshot's values never sink (no LOOP): it restores only the plain values.
    let entries: Vec<SnapEntry> = vals
        .iter()
        .enumerate()
        .map(|(i, r)| SnapEntry::new(4 + i as u32, *r, 0))
        .collect();
    buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
    buf
}

#[test]
fn sunk_traces_behave_like_unsunk_ones() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut sunk_total = 0;
    for _ in 0..300 {
        let plain = random_trace(&mut rng);
        verify(&plain, Some(&CALLS)).expect("verifies");
        let mut sunk = plain.clone();
        sunk_total += sink(&mut sunk);
        verify(&sunk, Some(&CALLS)).expect("sunk verifies");
        assert_sunk_closed(&sunk);
        let (s0, s1) = (rng.below(3) as i64, rng.below(3) as i64);
        let mut envs = [FakeEnv::default(), FakeEnv::default()];
        for env in &mut envs {
            env.store(0x8000, Width::W64, int(s0));
            env.store(0x8008, Width::W64, int(s1));
            env.store(OBJECT + 16, Width::W64, int(9));
        }
        let [mut a, mut b] = envs;
        let (x, y) = (run(&plain, &mut a), run(&sunk, &mut b));
        assert_eq!((x.kind, x.pc), (y.kind, y.pc));
        assert_eq!(deep_exit(&mut a, &x), deep_exit(&mut b, &y));
        for offset in [16, 24, 32] {
            let (va, vb) = (
                a.load(OBJECT + offset, Width::W64),
                b.load(OBJECT + offset, Width::W64),
            );
            assert_eq!(deep(&mut a, va), deep(&mut b, vb));
        }
    }
    assert!(
        sunk_total > 0,
        "the generator never produced a sinkable tuple"
    );
}

/// `yield from (x, x + 1)` in a generator inlined into a loop (bench/generators.py `expand`,
/// jit-ir.md §11.4), as the recorder leaves one iteration: r0 the generator `g`, r1 `x`;
/// image slot 4 of `g` holds the delegate iterator. The iteration finds the previous delegate
/// exhausted (and drops its sequence), makes the next tuple and its iterator, advances it
/// past both items and stores it into the image; `x < 50` guards the loop. `extra` goes after
/// the image store.
fn yield_from_trace(extra: &str) -> String {
    format!(
        "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 4
k K006 ptr KPTR {YF_ITER_TYPE:#x}
k K008 int KINT 1
k K010 i64 KI64 0
k K012 i64 KI64 1
k K014 i64 KI64 2
k K016 int KINT 50
k K018 u32 K32 6
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 ptr FREF 0002 gen.image
0005 ptr AREF 0004 K004
0006 val ALOAD 0005
snap 1 ins 0007 pc 5 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0007 > obj UNBOX 0006 #0
0008 ptr FLOAD 0007 hdr.type
0009 > nil EQ 0008 K006
0010 > tuple FLOAD 0007 seqit.sequence
0011 i64 FLOAD 0007 seqit.index
0012 i64 FLOAD 0010 tuple.len
0013 > nil ULE 0012 0011
0014 ptr FREF 0007 seqit.sequence
0015 nil FSTORE 0014 K001
snap 2 ins 0016 pc 6 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0016 > nil LT 0003 K016
0017 > int ADDOV 0003 K008
snap 3 ins 0018 pc 7 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0017 ]
0018 > tuple NEWTUPLE #2
0019 ptr FREF 0018 tuple.item0
0020 ptr AREF 0019 K010
0021 val BOX 0003
0022 nil ASTORE 0020 0021
0023 ptr AREF 0019 K012
0024 val BOX 0017
0025 nil ASTORE 0023 0024
snap 4 ins 0026 pc 8 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0017 ]
0026 > obj NEWITER 0018 #1
0027 ptr FREF 0026 seqit.index
0028 nil FSTORE 0027 K014
0029 val BOX 0026
0030 nil ASTORE 0005 0029
0031 ptr FREF 0002 gen.image_top
0032 nil FSTORE 0031 K018
0033 nil OBAR 0002
{extra}snap {last} ins {end} pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0017 ]
",
        end = if extra.is_empty() { "0034" } else { "0035" },
        last = 5 + extra.matches("snap ").count(),
    )
}

/// The generator of [`yield_from_trace`], its delegate iterator, that iterator's tuple, and
/// the tuple iterator class.
const YF_GEN: u64 = 0x20_0000;
const YF_ITER: u64 = 0x21_0000;
const YF_TUPLE: u64 = 0x22_0000;
const YF_ITER_TYPE: u64 = 0x9000;

/// The image slot 4 word of the generator.
fn yf_slot() -> u64 {
    YF_GEN + u64::from(Field::GenImage.offset()) + 32
}

/// `text` after loop optimisation (with the memory optimiser), and with sinking and store
/// deferral too; both verified. The recorder notes the tuple iterator class.
fn yield_from_traces(text: &str) -> (IrBuf, IrBuf) {
    let mut plain = parse(text).expect("parses");
    verify(&plain, None).expect("verifies");
    plain.note_iter_class(1, YF_ITER_TYPE);
    let mut opt = crate::opt::Opt::new();
    opt.set_mem(Box::new(crate::opt::mem::Mem::new(crate::helpers::table())));
    crate::opt::loop_::optimize(&mut plain, &mut opt).expect("loops");
    verify(&plain, None).expect("looped verifies");
    let mut sunk = plain.clone();
    sink(&mut sunk);
    crate::opt::defer::defer_stores(&mut sunk);
    verify(&sunk, None)
        .unwrap_or_else(|error| panic!("{error:?}\n{}", crate::ir::dump::dump(&sunk)));
    (plain, sunk)
}

/// Runs a [`yield_from_trace`] from `x`; returns the exit and the delegate in slot 4 then.
fn yf_run(buf: &IrBuf, x: i64) -> (Exit, Deep) {
    let mut env = FakeEnv::default();
    let boxed = |t: IrType, addr: u64| crate::ir::types::box_bits(t, addr).expect("boxes");
    env.store(CONFIG.base, Width::W64, boxed(IrType::OBJ, YF_GEN));
    env.store(CONFIG.base + 8, Width::W64, int(x));
    env.store(yf_slot(), Width::W64, boxed(IrType::OBJ, YF_ITER));
    env.store(YF_ITER, Width::W64, YF_ITER_TYPE);
    let at = |base: u64, field: Field| base + u64::from(field.offset());
    env.store(
        at(YF_ITER, Field::SeqItSequence),
        Width::W64,
        boxed(IrType::TUPLE, YF_TUPLE),
    );
    env.store(at(YF_ITER, Field::SeqItIndex), Width::W64, 2);
    env.store(YF_TUPLE + 16, Width::W64, 2);
    env.store(YF_TUPLE + 24, Width::W64, int(7));
    env.store(YF_TUPLE + 32, Width::W64, int(8));
    env.iterators.push(YF_ITER);
    let exit = run(buf, &mut env);
    let delegate = env.load(yf_slot(), Width::W64);
    let delegate = deep(&mut env, delegate);
    (exit, delegate)
}

#[test]
fn a_generator_image_carries_the_yield_from_iterator_sunk() {
    let (plain, sunk) = yield_from_traces(&yield_from_trace(""));
    let text = crate::ir::dump::dump(&sunk);
    // The body reads the previous delegate through the carried allocation: its class, index
    // and length forward to constants and the exhaustion guards fold away.
    let looped = plain
        .inst_refs()
        .find(|r| plain.op(*r) == IrOp::LOOP)
        .expect("loops");
    for r in plain.inst_refs().filter(|r| *r > looped) {
        let op = plain.op(r);
        assert!(
            !matches!(op, IrOp::UNBOX | IrOp::ULE | IrOp::EQ | IrOp::FLOAD),
            "body {r:?} {op:?}\n{}",
            crate::ir::dump::dump(&plain)
        );
    }
    let refs: Vec<IrRef> = plain.inst_refs().collect();
    let found = carriers(&plain, &refs, looped);
    assert_eq!(found.len(), 1, "{}", crate::ir::dump::dump(&plain));
    let phis: Vec<(IrRef, IrRef)> = refs
        .iter()
        .filter(|r| plain.op(**r) == IrOp::PHI)
        .map(|r| (plain.ins(*r).ref1(), plain.ins(*r).ref2()))
        .collect();
    let (left, right) = (found[0].left, found[0].right);
    assert!(same_shape(&plain, left, right, &phis), "shape");
    assert!(
        stores_correspond(&plain, left, right, looped, &phis),
        "stores"
    );
    // Both tuples and both iterators sink; the image stores become deferred stores.
    let sunk_allocs = sunk
        .inst_refs()
        .filter(|r| sunk.op(*r).is_sinkable() && sunk.ins(*r).r() == RID_SINK)
        .count();
    assert_eq!(sunk_allocs, 4, "{text}");
    let image_stores: Vec<IrRef> = sunk
        .inst_refs()
        .filter(|r| crate::ir::sunk::image_slot(&sunk, sunk.ins(*r)).is_some())
        .collect();
    assert_eq!(image_stores.len(), 2, "{text}");
    assert!(
        image_stores.iter().all(|r| sunk.ins(*r).r() == RID_SINK),
        "{text}"
    );
    assert!(text.contains("@4="), "{text}");
    assert_sunk_closed(&sunk);
    // Every start leaves where the allocating trace leaves, with the same delegate in the
    // image: the previous iteration's (exhausted, sequence dropped) at `x < 50`.
    for x in [0, 30, 48, 49] {
        let (a, da) = yf_run(&plain, x);
        let (b, db) = yf_run(&sunk, x);
        assert_eq!(
            (a.kind, a.pc, a.iterations),
            (b.kind, b.pc, b.iterations),
            "x = {x}"
        );
        assert_eq!(da, db, "x = {x}");
        assert_eq!(
            da,
            Deep::Iter(Box::new(Deep::Bits(Value::NONE.to_bits())), 2)
        );
    }
}

#[test]
fn a_reader_of_the_image_slot_keeps_the_yield_from_stores() {
    // A load of the slot after the image store reads memory: the store must happen.
    let (_, sunk) = yield_from_traces(&yield_from_trace("0034 val ALOAD 0005\n"));
    let text = crate::ir::dump::dump(&sunk);
    for r in sunk.inst_refs() {
        if crate::ir::sunk::image_slot(&sunk, sunk.ins(r)).is_some() {
            assert_ne!(sunk.ins(r).r(), RID_SINK, "{text}");
        }
    }
    assert!(!text.contains("@4="), "{text}");
}

#[test]
fn generator_exits_take_the_yield_from_stores_as_deferred_entries() {
    // A guard after the image store whose snapshot restores the generator's frame: its side
    // trace inherits the carried object (jit-ir.md §5.11), so the carrier stays whether the
    // slot is live and unlisted, dead at that pc (image top 4) or listed by the marker.
    let guard = |marker: &str| {
        format!(
            "snap 5 ins 0034 pc 9 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0017 {marker} ]\n\
             0034 > nil LT 0017 K016\n"
        )
    };
    for (marker, carried) in [
        ("G:0002/9/6", true),
        ("G:0002/9/4", true),
        ("G:0002/9/6 4:0017", true),
    ] {
        let (_, sunk) = yield_from_traces(&yield_from_trace(&guard(marker)));
        let text = crate::ir::dump::dump(&sunk);
        assert_eq!(text.contains("@4="), carried, "{marker}\n{text}");
        for r in sunk.inst_refs() {
            if crate::ir::sunk::image_slot(&sunk, sunk.ins(r)).is_some() {
                assert_eq!(sunk.ins(r).r() == RID_SINK, carried, "{marker}\n{text}");
            }
        }
    }
}
