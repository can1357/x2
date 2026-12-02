//! Tests of inherited sunk objects: which exits a side trace can inherit from, and a
//! differential test through the reference interpreter (a side trace that replays the
//! parent's `yield from` tuple and iterator leaves the same state as one whose head
//! materialised them, also through snapshot 0 when its own allocation fails).

use std::collections::HashMap;

use abi::Value;

use super::*;
use crate::ir::interp::{self, Config, Env, ExitKind as Left, Outcome, Width};
use crate::ir::ops::SLOAD_TYPECHECK;
use crate::ir::types::box_bits;
use crate::ir::verify::verify;
use crate::ir::{CallId, RID_SINK};
use crate::trace::{ExitKind, StoreRecord, SunkRecord, SunkWrite};

/// The exit's top: the first inherit slot.
const TOP: u32 = 7;
/// The generator whose image slot 4 receives the iterator.
const GEN: u64 = 0x20_0000;
/// The iterator and tuple a head would have materialised (the unoptimised side trace's).
const ITER: u64 = 0x21_0000;
const TUPLE: u64 = 0x22_0000;

/// Memory as aligned words; allocations may fail (`fail` of them, first); tuples get their
/// length at offset 16 and items from 24; iterators are remembered.
#[derive(Default, Debug)]
struct Memory {
    words: HashMap<u64, u64>,
    next: u64,
    iterators: Vec<u64>,
    fail: u32,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, _width: Width) -> u64 {
        self.words.get(&addr).copied().unwrap_or(0)
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.words.insert(addr, bits);
    }

    fn alloc(&mut self, op: IrOp, _type_addr: u64, count: u16) -> u64 {
        if self.fail > 0 {
            self.fail -= 1;
            return 0;
        }
        self.next += 0x100;
        let addr = 0x10_0000 + self.next;
        if op == IrOp::NEWITER {
            self.iterators.push(addr);
        } else {
            self.words.insert(addr + 16, u64::from(count));
        }
        addr
    }

    fn call(&mut self, _id: CallId, _args: &[u64]) -> u64 {
        0
    }

    fn step(&mut self, _pc: u32) {}

    fn barrier(&mut self, _owner: u64) {}
}

/// A value with tuples and iterators replaced by their contents.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Deep {
    Bits(u64),
    Tuple(Vec<Self>),
    Iter(Box<Self>, u64),
}

fn deep(memory: &mut Memory, bits: u64) -> Deep {
    let value = Value::from_bits(bits);
    if value.is_tuple() {
        let addr = value.addr() as u64;
        let len = memory.load(addr + 16, Width::W64);
        let items = (0..len)
            .map(|k| {
                let item = memory.load(addr + 24 + 8 * k, Width::W64);
                deep(memory, item)
            })
            .collect();
        Deep::Tuple(items)
    } else if value.is_heap() && memory.iterators.contains(&(value.addr() as u64)) {
        let addr = value.addr() as u64;
        let sequence = memory.load(addr + u64::from(Field::SeqItSequence.offset()), Width::W64);
        let index = memory.load(addr + u64::from(Field::SeqItIndex.offset()), Width::W64);
        Deep::Iter(Box::new(deep(memory, sequence)), index)
    } else {
        Deep::Bits(bits)
    }
}

fn int(v: i64) -> u64 {
    Value::int(v).expect("immediate").to_bits()
}

fn boxed(t: IrType, addr: u64) -> u64 {
    box_bits(t, addr).expect("boxes")
}

/// The image slot 4 word of the generator.
fn image_slot() -> u64 {
    GEN + u64::from(Field::GenImage.offset()) + 32
}

/// The exit of trace 8 that a side trace starts from: `yield from (value, value + 1)` has
/// yielded its first item, so the delegate is a tuple iterator at index 1 over a sunk tuple
/// (items in a register and a spill slot), stored into the generator's image slot 4 by a
/// delayed store; the generator is in a register.
fn yield_from_exit() -> ExitSnapshot {
    ExitSnapshot {
        pc: 7,
        kind: ExitKind::Guard,
        dict_get_miss: false,
        speculated: false,
        declined: false,
        branch: false,
        preroll: false,
        top: TOP,
        frames: Vec::new(),
        entries: Vec::new(),
        typed: Default::default(),
        sunk: vec![
            SunkRecord {
                kind: SunkKind::Tuple(2),
                stores: vec![
                    SunkWrite {
                        target: SunkTarget::Item(0),
                        ty: Some(BoxType::Value),
                        loc: Loc::Gpr(3),
                    },
                    SunkWrite {
                        target: SunkTarget::Item(1),
                        ty: Some(BoxType::Int),
                        loc: Loc::Spill(2),
                    },
                ],
            },
            SunkRecord {
                kind: SunkKind::Iter {
                    tuple: true,
                    sequence: SunkValue {
                        ty: BoxType::Value,
                        loc: Loc::Sunk(0),
                    },
                },
                stores: vec![SunkWrite {
                    target: SunkTarget::Field(Field::SeqItIndex),
                    ty: None,
                    loc: Loc::Const(1),
                }],
            },
        ],
        generators: Vec::new(),
        stores: vec![StoreRecord {
            object: Loc::Gpr(5),
            target: SunkTarget::Item(4),
            value: Loc::Sunk(1),
            ty: Some(BoxType::Value),
        }],
        spill_top: 0,
    }
}

#[test]
fn a_yield_from_exit_is_inherited_through_three_slots() {
    let exit = yield_from_exit();
    assert!(inheritable(&exit));
    let entries = inherit_entries(&exit);
    let expected = [
        (TOP, BoxType::Value, Loc::Gpr(3)),
        (TOP + 1, BoxType::Int, Loc::Spill(2)),
        (TOP + 2, BoxType::Ptr(Kind::Obj), Loc::Gpr(5)),
    ];
    let got: Vec<(u32, BoxType, Loc)> = entries
        .iter()
        .map(|entry| (entry.slot, entry.ty, entry.loc))
        .collect();
    assert_eq!(got, expected);
    let plan = plan(&exit).expect("plans");
    assert_eq!(plan.extent(), TOP + 3);
    // The tuple is allocated before the iterator over it.
    assert_eq!(plan.order, [0, 1]);
}

#[test]
fn exits_with_unreplayable_objects_are_not_inherited() {
    let mut wide = yield_from_exit();
    wide.sunk[0].stores[1].ty = Some(BoxType::Wide);
    assert!(!inheritable(&wide));
    let mut object = yield_from_exit();
    object.sunk[0].kind = SunkKind::Object {
        class: Value::NONE,
        slots: 2,
    };
    assert!(!inheritable(&object));
    // A raw iterator index held in a register: no inherit slot carries raw words.
    let mut raw = yield_from_exit();
    raw.sunk[1].stores[0].loc = Loc::Gpr(1);
    assert!(!inheritable(&raw));
    // An iterator over a list whose sequence is a tuple.
    let mut mismatched = yield_from_exit();
    mismatched.sunk[1].kind = SunkKind::Iter {
        tuple: false,
        sequence: SunkValue {
            ty: BoxType::Value,
            loc: Loc::Sunk(0),
        },
    };
    assert!(!inheritable(&mismatched));
    // A tuple holding itself.
    let mut cycle = yield_from_exit();
    cycle.sunk[0].stores[0].loc = Loc::Sunk(0);
    assert!(!inheritable(&cycle));
    let mut nothing = yield_from_exit();
    nothing.sunk.clear();
    nothing.stores.clear();
    assert!(!inheritable(&nothing));
    assert!(inherit_entries(&nothing).is_empty());
}

/// Appends `op` and unwraps the ref.
fn put(buf: &mut IrBuf, op: IrOp, t: IrType, op1: u16, op2: u16) -> IrRef {
    buf.emit(op, t, op1, op2).expect("room")
}

/// The side trace's own work: it reads the delegate back through the generator in slot 0 and
/// checks its index (1), then ends at pc 8.
fn body(buf: &mut IrBuf) {
    let g = put(buf, IrOp::SLOAD, IrType::OBJ.guarded(), 0, SLOAD_TYPECHECK);
    let image = put(buf, IrOp::FREF, IrType::PTR, g.0, Field::GenImage as u16);
    let four = buf.ki64(4).expect("room");
    let at = put(buf, IrOp::AREF, IrType::PTR, image.0, four.0);
    let delegate = put(buf, IrOp::ALOAD, IrType::VAL, at.0, 0);
    let it = put(buf, IrOp::UNBOX, IrType::OBJ.guarded(), delegate.0, 0);
    let field = Field::SeqItIndex as u16;
    let index = put(buf, IrOp::FLOAD, IrType::I64, it.0, field);
    let one = buf.ki64(1).expect("room");
    put(buf, IrOp::EQ, IrType::NIL.guarded(), index.0, one.0);
    buf.snapshot(8, TOP as u16, 0, 0, &[]).expect("room");
}

/// The side trace as a head that materialises the objects leaves it: snapshot 0, the body.
fn materialised() -> IrBuf {
    let mut buf = IrBuf::new(2, 7, 1, 44);
    buf.snapshot(7, TOP as u16, 0, 0, &[]).expect("room");
    body(&mut buf);
    verify(&buf, None).expect("verifies");
    buf
}

/// The side trace that inherits the objects, as the recorder builds it: the inherit loads and
/// the first copy, snapshot 0 with the pending image store, the second copy and its image
/// store, snapshot 1, the body; then sunk.
fn inheriting(exit: &ExitSnapshot) -> IrBuf {
    let plan = plan(exit).expect("plans");
    let mut buf = IrBuf::new(2, 7, 1, 44);
    let mut opt = Opt::new();
    let loaded = plan.load(&mut opt, &mut buf).expect("room");
    let first = plan.build(&mut opt, &mut buf, &loaded).expect("room");
    let zero = buf.snapshot(7, TOP as u16, 0, 0, &[]).expect("room");
    let pending = plan.pending(&loaded, &first);
    let extra = |n: u32| {
        if n == zero {
            pending.clone()
        } else {
            Vec::new()
        }
    };
    buf.prepend_snap_entries(extra).expect("room");
    let second = plan.build(&mut opt, &mut buf, &loaded).expect("room");
    let stored = plan.store(&mut opt, &mut buf, &loaded, &second);
    stored.expect("room");
    buf.snapshot(7, TOP as u16, 0, 0, &[]).expect("room");
    body(&mut buf);
    crate::opt::sink::sink(&mut buf);
    verify(&buf, None).unwrap_or_else(|error| panic!("{error:?}\n{}", crate::ir::dump::dump(&buf)));
    for r in first {
        assert_eq!(buf.ins(r).r(), RID_SINK, "{}", crate::ir::dump::dump(&buf));
    }
    for r in second {
        assert_ne!(buf.ins(r).r(), RID_SINK, "{}", crate::ir::dump::dump(&buf));
    }
    buf
}

/// The inherit loads come before the first allocation; an `SLOAD` of an inherit slot after it
/// would read what a collection cleared (heads leave the slots above the high-water mark).
#[test]
fn inherit_slots_are_loaded_before_any_collection_point() {
    let mut buf = inheriting(&yield_from_exit());
    crate::ir::verify::verify_inherit_loads(&buf, TOP).expect("loads first");
    put(&mut buf, IrOp::SLOAD, IrType::VAL, TOP as u16, SLOAD_PARENT);
    assert!(crate::ir::verify::verify_inherit_loads(&buf, TOP).is_err());
}

const CONFIG: Config = Config {
    base: 0x8000,
    th: 0xf000,
    max_iterations: 10,
};

/// Memory at the parent's exit: the generator in slot 0, an older delegate in its image slot 4
/// (`stale`), and the inherit slots as a head writes them.
fn parent_memory(stale: u64) -> Memory {
    let mut memory = Memory::default();
    memory.store(CONFIG.base, Width::W64, boxed(IrType::OBJ, GEN));
    memory.store(image_slot(), Width::W64, stale);
    let slot = |k: u32| CONFIG.base + 8 * u64::from(k);
    memory.store(slot(TOP), Width::W64, int(7));
    memory.store(slot(TOP + 1), Width::W64, int(8));
    memory.store(slot(TOP + 2), Width::W64, boxed(IrType::OBJ, GEN));
    memory
}

/// Runs `buf` from `memory`; the exit's kind, snapshot and pc, and the delegate then.
fn run(buf: &IrBuf, mut memory: Memory) -> ((Left, u32, u32), Deep) {
    let exit = match interp::run(buf, &mut memory, &CONFIG).expect("runs") {
        Outcome::Exit(exit) => exit,
        Outcome::Limit { iterations } => panic!("limit after {iterations}"),
    };
    let delegate = memory.load(image_slot(), Width::W64);
    (
        (exit.kind, exit.snapno, exit.pc),
        deep(&mut memory, delegate),
    )
}

#[test]
fn an_inheriting_side_trace_leaves_what_a_materialising_one_leaves() {
    let delegate = Deep::Iter(
        Box::new(Deep::Tuple(vec![Deep::Bits(int(7)), Deep::Bits(int(8))])),
        1,
    );
    // The materialising head wrote the real objects into the image.
    let mut real = parent_memory(boxed(IrType::OBJ, ITER));
    real.iterators.push(ITER);
    let at = |base: u64, field: Field| base + u64::from(field.offset());
    let sequence = boxed(IrType::TUPLE, TUPLE);
    real.store(at(ITER, Field::SeqItSequence), Width::W64, sequence);
    real.store(at(ITER, Field::SeqItIndex), Width::W64, 1);
    real.store(TUPLE + 16, Width::W64, 2);
    real.store(TUPLE + 24, Width::W64, int(7));
    real.store(TUPLE + 32, Width::W64, int(8));
    let (left, seen) = run(&materialised(), real);
    assert_eq!(left, (Left::End, 1, 8));
    assert_eq!(seen, delegate);
    // Inherited: the image still holds an older delegate (`None`) when the side trace starts.
    let buf = inheriting(&yield_from_exit());
    let (left, seen) = run(&buf, parent_memory(Value::NONE.to_bits()));
    assert_eq!(left, (Left::End, 2, 8));
    assert_eq!(seen, delegate);
    // The second copy's first allocation fails: snapshot 0 materialises the first copy.
    let mut failing = parent_memory(Value::NONE.to_bits());
    failing.fail = 1;
    let (left, seen) = run(&buf, failing);
    assert_eq!(left, (Left::Guard, 0, 7));
    assert_eq!(seen, delegate);
}
