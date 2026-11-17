//! Tests of the memory optimiser: one per rule, then a differential test through the reference
//! interpreter (random programs of loads, stores and calls built with and without the
//! optimiser must take the same exits with the same slots and leave the same memory).

use std::collections::HashMap;

use abi::Value;

use super::*;
use crate::ir::interp::{self, Config, Env, Outcome, Width};
use crate::ir::ops::{SLOAD_TYPECHECK, conv_mode};
use crate::ir::verify::verify;
use crate::ir::{ArgKind, CallId, SnapEntry};

/// Helpers the tests call: a store anywhere, a pure function, an allocation, Python.
static CALLS: [CallInfo; 4] = [
    CallInfo {
        name: "write",
        addr: 0,
        args: &[ArgKind::Ptr, ArgKind::Val],
        ret: IrType::NIL,
        effects: Effects::STORE,
    },
    CallInfo {
        name: "pure",
        addr: 0,
        args: &[ArgKind::I64],
        ret: IrType::I64,
        effects: Effects::PURE,
    },
    CallInfo {
        name: "alloc",
        addr: 0,
        args: &[ArgKind::I64],
        ret: IrType::VAL,
        effects: Effects::ALLOC,
    },
    CallInfo {
        name: "python",
        addr: 0,
        args: &[ArgKind::Val],
        ret: IrType::VAL,
        effects: Effects::PYTHON,
    },
];

/// A trace under construction whose loads and stores go through the optimiser.
struct T {
    buf: IrBuf,
}

impl T {
    fn new() -> Self {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        buf.snapshot(0, 8, 0, 0, &[]).expect("room");
        Self { buf }
    }

    fn emit(&mut self, op: IrOp, t: IrType, op1: IrRef, op2: u16) -> IrRef {
        self.buf.emit(op, t, op1.0, op2).expect("room")
    }

    fn kobj(&mut self, t: IrType, addr: u64) -> IrRef {
        self.buf.kobj(t, addr).expect("room")
    }

    fn kint(&mut self, v: i64) -> IrRef {
        self.buf.kint(v).expect("room")
    }

    fn ki64(&mut self, v: i64) -> IrRef {
        self.buf.ki64(v).expect("room")
    }

    fn slot_obj(&mut self, slot: u16) -> IrRef {
        self.emit(
            IrOp::SLOAD,
            IrType::OBJ.guarded(),
            IrRef(slot),
            SLOAD_TYPECHECK,
        )
    }

    fn store(&mut self, op: IrOp, address: IrRef, value: IrRef) -> StoreAction {
        let ins = IrIns::new(op, IrType::NIL, address.0, value.0);
        let action = eliminate_store(&mut self.buf, &CALLS, ins).expect("room");
        if action == StoreAction::Emit {
            self.buf
                .emit(op, IrType::NIL, address.0, value.0)
                .expect("room");
        }
        action
    }

    fn fstore(&mut self, obj: IrRef, field: Field, value: IrRef) -> StoreAction {
        let fref = self.emit(IrOp::FREF, IrType::PTR, obj, field as u16);
        self.store(IrOp::FSTORE, fref, value)
    }

    fn load(&mut self, op: IrOp, t: IrType, op1: IrRef, op2: u16) -> Option<IrRef> {
        forward_load(&mut self.buf, &CALLS, IrIns::new(op, t, op1.0, op2)).expect("room")
    }

    fn fload(&mut self, obj: IrRef, field: Field, t: IrType) -> Option<IrRef> {
        self.load(IrOp::FLOAD, t, obj, field as u16)
    }

    fn call(&mut self, op: IrOp, t: IrType, arg: IrRef, id: u16) -> IrRef {
        self.emit(op, t, arg, id)
    }
}

#[test]
fn store_forwards_to_a_load_of_the_same_field() {
    let mut t = T::new();
    let obj = t.kobj(IrType::OBJ, 0x1000);
    let five = t.kint(5);
    t.fstore(obj, Field::CellContents, five);
    assert_eq!(
        t.fload(obj, Field::CellContents, IrType::INT.guarded()),
        Some(five)
    );
}

#[test]
fn stores_to_other_fields_and_other_constants_do_not_interfere() {
    let mut t = T::new();
    let (a, b) = (t.kobj(IrType::OBJ, 0x1000), t.kobj(IrType::OBJ, 0x2000));
    let (five, six) = (t.kint(5), t.kint(6));
    t.fstore(a, Field::CellContents, five);
    t.fstore(a, Field::RangeItRemaining, six);
    t.fstore(b, Field::CellContents, six);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), Some(five));
}

#[test]
fn a_store_through_an_unknown_object_may_alias() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let unknown = t.slot_obj(0);
    let (five, six) = (t.kint(5), t.kint(6));
    t.fstore(a, Field::CellContents, five);
    t.fstore(unknown, Field::CellContents, six);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), None);
    assert_eq!(
        t.fload(unknown, Field::CellContents, IrType::INT),
        Some(six)
    );
}

#[test]
fn different_exact_kinds_never_alias() {
    let mut t = T::new();
    let list = t.emit(
        IrOp::SLOAD,
        IrType::LIST.guarded(),
        IrRef(0),
        SLOAD_TYPECHECK,
    );
    let tuple = t.emit(
        IrOp::SLOAD,
        IrType::TUPLE.guarded(),
        IrRef(1),
        SLOAD_TYPECHECK,
    );
    let len = t.ki64(3);
    t.fstore(list, Field::ListLen, len);
    let tuple_len = t.load(IrOp::FLOAD, IrType::I64, tuple, Field::TupleLen as u16);
    assert_eq!(tuple_len, None);
    assert_eq!(t.fload(list, Field::ListLen, IrType::I64), Some(len));
}

#[test]
fn boxed_and_typed_views_convert() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let five = t.kint(5);
    t.fstore(a, Field::CellContents, five);
    let boxed = t
        .fload(a, Field::CellContents, IrType::VAL)
        .expect("forwarded");
    assert_eq!(t.buf.op(boxed), IrOp::BOX);
    assert_eq!(t.buf.ins(boxed).ref1(), five);
    let b = t.kobj(IrType::OBJ, 0x2000);
    let loaded = t.emit(IrOp::FLOAD, IrType::VAL, b, Field::CellContents as u16);
    let typed = t
        .fload(b, Field::CellContents, IrType::FLT.guarded())
        .expect("forwarded");
    assert_eq!(t.buf.op(typed), IrOp::UNBOX);
    assert_eq!(t.buf.ty(typed), IrType::FLT.guarded());
    assert_eq!(t.buf.ins(typed).ref1(), loaded);
    // A typed store and a load of another type do not forward.
    assert_eq!(t.fload(a, Field::CellContents, IrType::FLT.guarded()), None);
}

#[test]
fn calls_kill_by_their_effects() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let five = t.kint(5);
    let k = t.ki64(1);
    t.fstore(a, Field::CellContents, five);
    t.call(IrOp::CALLN, IrType::I64, k, 1);
    t.call(IrOp::CALLA, IrType::VAL, k, 2);
    t.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), IrRef(2), 0);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), Some(five));
    t.call(IrOp::CALLS, IrType::VAL, five, 3);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), None);
}

#[test]
fn version_loads_survive_stores_and_allocations_but_not_storing_helpers() {
    let mut t = T::new();
    let ty = t.kobj(IrType::OBJ, 0x5000);
    let obj = t.slot_obj(0);
    let version = t.emit(IrOp::FLOAD, IrType::U32, ty, Field::TypeVersion as u16);
    let six = t.kint(6);
    let k = t.ki64(0);
    t.fstore(obj, Field::CellContents, six);
    t.call(IrOp::CALLA, IrType::VAL, k, 2);
    t.emit(IrOp::NEWLIST, IrType::LIST.guarded(), IrRef(0), 0);
    assert_eq!(t.fload(ty, Field::TypeVersion, IrType::U32), Some(version));
    let ptr = t.buf.kptr(0x9000).expect("room");
    let carg = t.emit(IrOp::CARG, IrType::NIL, ptr, six.0);
    t.call(IrOp::CALLS, IrType::NIL, carg, 0);
    assert_eq!(t.fload(ty, Field::TypeVersion, IrType::U32), None);
}

#[test]
fn immutable_and_volatile_fields() {
    let mut t = T::new();
    let tuple = t.emit(
        IrOp::SLOAD,
        IrType::TUPLE.guarded(),
        IrRef(0),
        SLOAD_TYPECHECK,
    );
    let len = t.emit(IrOp::FLOAD, IrType::I64, tuple, Field::TupleLen as u16);
    let v = t.kint(1);
    t.call(IrOp::CALLS, IrType::VAL, v, 3);
    assert_eq!(t.fload(tuple, Field::TupleLen, IrType::I64), Some(len));
    t.emit(IrOp::FLOAD, IrType::U32, IrRef::TH, Field::ThPoll as u16);
    assert_eq!(t.fload(IrRef::TH, Field::ThPoll, IrType::U32), None);
    let pc = t.emit(IrOp::FLOAD, IrType::PTR, IrRef::TH, Field::ThPc as u16);
    assert_eq!(t.fload(IrRef::TH, Field::ThPc, IrType::PTR), Some(pc));
    let k = t.ki64(0);
    t.call(IrOp::CALLN, IrType::I64, k, 1);
    assert_eq!(t.fload(IrRef::TH, Field::ThPc, IrType::PTR), None);
}

#[test]
fn barriers_after_immediate_stores_are_not_needed() {
    let mut t = T::new();
    let list = t.slot_obj(0);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let k0 = t.ki64(0);
    let at = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    // A float, an int and an immediate `Value` constant need no barrier.
    let half = t.buf.kflt(0.5).expect("room");
    t.store(IrOp::ASTORE, at, half);
    assert!(!barrier_needed(&t.buf, list));
    let five = t.kint(5);
    t.fstore(list, Field::ListLen, k0);
    let none = t.buf.kval(Value::NONE.to_bits()).expect("room");
    t.store(IrOp::ASTORE, at, none);
    assert!(!barrier_needed(&t.buf, list));
    // A heap value stored into another, provably distinct object does not count either.
    let tuple = t.emit(
        IrOp::SLOAD,
        IrType::TUPLE.guarded(),
        IrRef(1),
        SLOAD_TYPECHECK,
    );
    let cell = t.kobj(IrType::OBJ, 0x7000);
    let cell_list = t.kobj(IrType::LIST, 0x8000);
    t.fstore(cell, Field::CellContents, tuple);
    assert!(!barrier_needed(&t.buf, cell_list));
    // The same heap value into the list itself does.
    t.store(IrOp::ASTORE, at, tuple);
    assert!(barrier_needed(&t.buf, list));
    // An earlier barrier on the list covers it; a collection point starts afresh.
    t.emit(IrOp::OBAR, IrType::NIL, list, 0);
    assert!(!barrier_needed(&t.buf, list));
    t.call(IrOp::CALLS, IrType::NIL, five, 0);
    assert!(!barrier_needed(&t.buf, list));
    // A raw store of a heap value whose owner is unknown may write into anything.
    let ptr = t.buf.kptr(0x9000).expect("room");
    t.store(IrOp::XSTORE, ptr, tuple);
    assert!(barrier_needed(&t.buf, list));
}

#[test]
fn dict_entries_are_their_own_alias_class() {
    // The inline probe's shape: key at `2b + 0`, value at `2b + 1` of `dict.entries`.
    let mut t = T::new();
    let dict = t.emit(
        IrOp::SLOAD,
        IrType::DICT.guarded(),
        IrRef(0),
        SLOAD_TYPECHECK,
    );
    let list = t.emit(
        IrOp::SLOAD,
        IrType::LIST.guarded(),
        IrRef(1),
        SLOAD_TYPECHECK,
    );
    let int = t.emit(
        IrOp::SLOAD,
        IrType::INT.guarded(),
        IrRef(2),
        SLOAD_TYPECHECK,
    );
    let b = t.emit(
        IrOp::CONV,
        IrType::I64,
        int,
        conv_mode(IrType::INT, IrType::I64),
    );
    let (k1, k2) = (t.ki64(1), t.ki64(2));
    let twice = t.emit(IrOp::MUL, IrType::I64, b, k2.0);
    let value_at = t.emit(IrOp::ADD, IrType::I64, twice, k1.0);
    let entries = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictEntries as u16);
    let key_ref = t.emit(IrOp::AREF, IrType::PTR, entries, twice.0);
    let value_ref = t.emit(IrOp::AREF, IrType::PTR, entries, value_at.0);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let item_ref = t.emit(IrOp::AREF, IrType::PTR, items, twice.0);
    let key = t.emit(IrOp::ALOAD, IrType::VAL, key_ref, 0);
    let item = t.emit(IrOp::ALOAD, IrType::VAL, item_ref, 0);
    let five = t.kint(5);
    t.store(IrOp::ASTORE, value_ref, five);
    // The value store leaves the key and the list item alone and forwards to its own load.
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, key_ref, 0), Some(key));
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, item_ref, 0), Some(item));
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, value_ref, 0), Some(five));
    // A list item store at the same index does not touch the dict's entries either.
    t.store(IrOp::ASTORE, item_ref, five);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, key_ref, 0), Some(key));
}

#[test]
fn generator_image_slots_are_their_own_alias_class() {
    let mut t = T::new();
    let generator = t.slot_obj(0);
    let list = t.kobj(IrType::LIST, 0x4000);
    let image = t.emit(IrOp::FREF, IrType::PTR, generator, Field::GenImage as u16);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let k0 = t.ki64(0);
    let (five, six) = (t.kint(5), t.kint(6));
    let slot = t.emit(IrOp::AREF, IrType::PTR, image, k0.0);
    let item = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    t.store(IrOp::ASTORE, slot, five);
    t.store(IrOp::ASTORE, item, six);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, slot, 0), Some(five));
    // A call may resume the generator: its image is mutable memory.
    t.call(IrOp::CALLS, IrType::NIL, five, 0);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, slot, 0), None);
}

#[test]
fn fresh_sequences_have_their_allocated_length() {
    let mut t = T::new();
    let tuple = t.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), IrRef(2), 0);
    let len = t
        .fload(tuple, Field::TupleLen, IrType::I64)
        .expect("forwarded");
    assert_eq!(t.buf.op(len), IrOp::KI64);
    assert_eq!(t.buf.payload(len), 2);
    let list = t.emit(IrOp::NEWLIST, IrType::LIST.guarded(), IrRef(3), 0);
    let len = t
        .fload(list, Field::ListLen, IrType::I64)
        .expect("forwarded");
    assert_eq!(t.buf.payload(len), 3);
    // A call may append to the list; the tuple's length stays.
    let v = t.kint(1);
    t.call(IrOp::CALLS, IrType::NIL, v, 0);
    assert_eq!(t.fload(list, Field::ListLen, IrType::I64), None);
    assert!(t.fload(tuple, Field::TupleLen, IrType::I64).is_some());
}

#[test]
fn fresh_instances_have_their_class_and_initial_values() {
    let mut t = T::new();
    let class = t.kobj(IrType::OBJ, 0x5000);
    let obj = t.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class, 1);
    let ty = t
        .fload(obj, Field::HdrType, IrType::PTR)
        .expect("forwarded");
    assert_eq!(t.buf.op(ty), IrOp::KPTR);
    assert_eq!(t.buf.payload(ty), 0x5000);
    // The bound slot holds `None`; any other index read first is a trailing field.
    let bound = t.emit(IrOp::IREF, IrType::PTR, obj, 0);
    let value = t
        .load(IrOp::ILOAD, IrType::VAL, bound, 0)
        .expect("forwarded");
    assert_eq!(t.buf.payload(value), Value::NONE.to_bits());
    let field = t.emit(IrOp::IREF, IrType::PTR, obj, 3);
    let value = t
        .load(IrOp::ILOAD, IrType::VAL, field, 0)
        .expect("forwarded");
    assert_eq!(t.buf.payload(value), Value::UNBOUND.to_bits());
    // A store wins over the initial value; a storing call kills both.
    let one = t.kint(1);
    let boxed = t.emit(IrOp::BOX, IrType::VAL, one, 0);
    t.store(IrOp::ISTORE, field, boxed);
    assert_eq!(t.load(IrOp::ILOAD, IrType::VAL, field, 0), Some(boxed));
    t.call(IrOp::CALLS, IrType::NIL, one, 0);
    assert_eq!(t.load(IrOp::ILOAD, IrType::VAL, bound, 0), None);
    assert_eq!(t.fload(obj, Field::HdrType, IrType::PTR), None);
}

#[test]
fn items_disambiguate_by_index_and_base() {
    let mut t = T::new();
    let list = t.kobj(IrType::LIST, 0x4000);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let (k0, k1) = (t.ki64(0), t.ki64(1));
    let (five, six) = (t.kint(5), t.kint(6));
    let a0 = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    let a1 = t.emit(IrOp::AREF, IrType::PTR, items, k1.0);
    t.store(IrOp::ASTORE, a0, five);
    t.store(IrOp::ASTORE, a1, six);
    let again = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, again, 0), Some(five));
    // Variable index: i and i + 1 differ, i and an unknown j may not.
    let int = t.emit(
        IrOp::SLOAD,
        IrType::INT.guarded(),
        IrRef(3),
        SLOAD_TYPECHECK,
    );
    let i = t.emit(
        IrOp::CONV,
        IrType::I64,
        int,
        conv_mode(IrType::INT, IrType::I64),
    );
    let next = t.emit(IrOp::ADD, IrType::I64, i, k1.0);
    let ai = t.emit(IrOp::AREF, IrType::PTR, items, i.0);
    let anext = t.emit(IrOp::AREF, IrType::PTR, items, next.0);
    t.store(IrOp::ASTORE, ai, five);
    t.store(IrOp::ASTORE, anext, six);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, ai, 0), Some(five));
    let other = t.emit(
        IrOp::SLOAD,
        IrType::INT.guarded(),
        IrRef(4),
        SLOAD_TYPECHECK,
    );
    let j = t.emit(
        IrOp::CONV,
        IrType::I64,
        other,
        conv_mode(IrType::INT, IrType::I64),
    );
    let aj = t.emit(IrOp::AREF, IrType::PTR, items, j.0);
    t.store(IrOp::ASTORE, aj, six);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, ai, 0), None);
    // A tuple's inline items never alias a list buffer.
    let tuple = t.emit(
        IrOp::SLOAD,
        IrType::TUPLE.guarded(),
        IrRef(5),
        SLOAD_TYPECHECK,
    );
    let titems = t.emit(IrOp::FREF, IrType::PTR, tuple, Field::TupleItem0 as u16);
    let t0 = t.emit(IrOp::AREF, IrType::PTR, titems, k0.0);
    let item = t.emit(IrOp::ALOAD, IrType::VAL, t0, 0);
    t.store(IrOp::ASTORE, aj, five);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, t0, 0), Some(item));
}

#[test]
fn fresh_allocations_alias_only_after_escaping() {
    let mut t = T::new();
    let before = t.slot_obj(0);
    let ty = t.kobj(IrType::OBJ, 0x5000);
    let alloc = t.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), ty, 2);
    let (five, six) = (t.kint(5), t.kint(6));
    t.fstore(alloc, Field::CellContents, five);
    t.fstore(before, Field::CellContents, six);
    assert_eq!(t.fload(alloc, Field::CellContents, IrType::INT), Some(five));
    let after = t.emit(
        IrOp::FLOAD,
        IrType::OBJ.guarded(),
        before,
        Field::RangeItCurrent as u16,
    );
    t.fstore(after, Field::CellContents, six);
    assert_eq!(t.fload(alloc, Field::CellContents, IrType::INT), Some(five));
    // Once stored somewhere, a later reference may be the allocation.
    let holder = t.kobj(IrType::OBJ, 0x6000);
    t.fstore(holder, Field::CellContents, alloc);
    let loaded = t.emit(
        IrOp::FLOAD,
        IrType::OBJ.guarded(),
        holder,
        Field::CellContents as u16,
    );
    t.fstore(loaded, Field::CellContents, six);
    assert_eq!(t.fload(alloc, Field::CellContents, IrType::INT), None);
}

#[test]
fn dead_stores() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let (five, six) = (t.kint(5), t.kint(6));
    assert_eq!(t.fstore(a, Field::CellContents, five), StoreAction::Emit);
    let first = IrRef(t.buf.nins().0 - 1);
    assert_eq!(t.fstore(a, Field::CellContents, five), StoreAction::Drop);
    assert_eq!(t.buf.op(first), IrOp::FSTORE);
    // Overwriting with nothing observing it removes the first store.
    assert_eq!(t.fstore(a, Field::CellContents, six), StoreAction::Emit);
    assert_eq!(t.buf.op(first), IrOp::NOP);
    let second = IrRef(t.buf.nins().0 - 1);
    // A guard between keeps the earlier store (an exit reads memory).
    t.slot_obj(1);
    t.fstore(a, Field::CellContents, five);
    assert_eq!(t.buf.op(second), IrOp::FSTORE);
    // A storing call between keeps the new store even with the same value.
    let third = IrRef(t.buf.nins().0 - 1);
    t.call(IrOp::CALLS, IrType::VAL, five, 3);
    assert_eq!(t.fstore(a, Field::CellContents, five), StoreAction::Emit);
    assert_eq!(t.buf.op(third), IrOp::FSTORE);
}

#[test]
fn dead_store_elimination_does_not_cross_loop() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let (five, six) = (t.kint(5), t.kint(6));
    t.fstore(a, Field::CellContents, five);
    let pre = IrRef(t.buf.nins().0 - 1);
    t.emit(IrOp::LOOP, IrType::NIL.guarded(), IrRef(0), 0);
    t.fstore(a, Field::CellContents, six);
    assert_eq!(t.buf.op(pre), IrOp::FSTORE);
}

#[test]
fn register_mode_disables_the_optimiser() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let five = t.kint(5);
    t.fstore(a, Field::CellContents, five);
    t.buf.sink_tags = true;
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), None);
}

// ── differential test ──────────────────────────────────────────────────────────────────

/// Memory as aligned words, recorded allocations, the test helpers' semantics.
#[derive(Default, Clone, PartialEq, Eq, Debug)]
struct FakeEnv {
    words: HashMap<u64, u64>,
    next: u64,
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

    fn alloc(&mut self, _op: IrOp, _type_addr: u64, count: u16) -> u64 {
        self.next += 0x100 + 8 * u64::from(count);
        0x10_0000 + self.next
    }

    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        match id.0 {
            0 => {
                self.store(args[0], Width::W64, args[1]);
                0
            }
            1 => args[0].wrapping_add(1),
            _ => Value::int(42).expect("immediate").to_bits(),
        }
    }

    fn step(&mut self, _pc: u32) {}

    fn barrier(&mut self, _owner: u64) {}
}

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const OBJECTS: [u64; 3] = [0x1000, 0x1100, 0x1200];
const LIST: u64 = 0x2000;
const ITEMS: u64 = 0x3000;
const VAL_FIELDS: [Field; 2] = [Field::CellContents, Field::RangeItRemaining];

/// One abstract operation of a random program.
#[derive(Clone, Copy, Debug)]
enum Step {
    LoadField {
        obj: usize,
        field: usize,
    },
    StoreField {
        obj: usize,
        field: usize,
        value: usize,
    },
    LoadIndex {
        obj: usize,
    },
    StoreIndex {
        obj: usize,
        value: usize,
    },
    LoadItem {
        index: usize,
    },
    StoreItem {
        index: usize,
        value: usize,
    },
    Write {
        obj: usize,
        field: usize,
        value: usize,
    },
    Pure {
        value: usize,
    },
    Alloc {
        value: usize,
    },
    Guard {
        value: usize,
        k: i64,
    },
}

fn program(rng: &mut Rng, len: usize) -> Vec<Step> {
    (0..len)
        .map(|_| {
            let obj = rng.below(6) as usize;
            let field = rng.below(2) as usize;
            let value = rng.below(1000) as usize;
            let index = rng.below(6) as usize;
            match rng.below(10) {
                0 | 1 => Step::LoadField { obj, field },
                2 | 3 => Step::StoreField { obj, field, value },
                4 => Step::LoadIndex { obj },
                5 => Step::StoreIndex { obj, value },
                6 => Step::LoadItem { index },
                7 => {
                    if rng.below(2) == 0 {
                        Step::StoreItem { index, value }
                    } else {
                        Step::Write { obj, field, value }
                    }
                }
                8 => {
                    if rng.below(2) == 0 {
                        Step::Pure { value }
                    } else {
                        Step::Alloc { value }
                    }
                }
                _ => Step::Guard {
                    value,
                    k: rng.below(4) as i64,
                },
            }
        })
        .collect()
}

/// Builds `steps` into IR, through the optimiser (and DCE) when `optimise`.
fn build(steps: &[Step], optimise: bool) -> IrBuf {
    let mut buf = IrBuf::new(1, 0, 0, 0);
    buf.snapshot(0, 64, 0, 0, &[]).expect("room");
    let mut objs: Vec<IrRef> = OBJECTS
        .iter()
        .map(|addr| buf.kobj(IrType::OBJ, *addr).expect("room"))
        .collect();
    for slot in 0..3 {
        objs.push(
            buf.emit(IrOp::SLOAD, IrType::OBJ.guarded(), slot, SLOAD_TYPECHECK)
                .expect("room"),
        );
    }
    let list = buf.kobj(IrType::LIST, LIST).expect("room");
    // As the recorder does, the item buffer is re-derived after every call that may resize the
    // list (`ir::verify` rejects a buffer pointer kept across one).
    let mut items = buf
        .emit(IrOp::FLOAD, IrType::PTR, list.0, Field::ListItems as u16)
        .expect("room");
    let int = buf
        .emit(IrOp::SLOAD, IrType::INT.guarded(), 3, SLOAD_TYPECHECK)
        .expect("room");
    let var = buf
        .emit(
            IrOp::CONV,
            IrType::I64,
            int.0,
            conv_mode(IrType::INT, IrType::I64),
        )
        .expect("room");
    let one = buf.ki64(1).expect("room");
    let var1 = buf
        .emit(IrOp::ADD, IrType::I64, var.0, one.0)
        .expect("room");
    let mut indices: Vec<IrRef> = (0..4).map(|k| buf.ki64(k).expect("room")).collect();
    indices.push(var);
    indices.push(var1);
    let mut vals: Vec<IrRef> = (0..3).map(|k| buf.kint(k).expect("room")).collect();
    let mut raws: Vec<IrRef> = (0..2).map(|k| buf.ki64(k + 10).expect("room")).collect();
    let mut pc = 1;
    let load = |buf: &mut IrBuf, op: IrOp, t: IrType, op1: IrRef, op2: u16| -> IrRef {
        if optimise
            && let Some(r) = forward_load(buf, &CALLS, IrIns::new(op, t, op1.0, op2)).expect("room")
        {
            return r;
        }
        buf.emit(op, t, op1.0, op2).expect("room")
    };
    let store = |buf: &mut IrBuf, op: IrOp, address: IrRef, value: IrRef| {
        let ins = IrIns::new(op, IrType::NIL, address.0, value.0);
        if !optimise || eliminate_store(buf, &CALLS, ins).expect("room") == StoreAction::Emit {
            buf.emit(op, IrType::NIL, address.0, value.0).expect("room");
        }
    };
    for step in steps {
        match *step {
            Step::LoadField { obj, field } => {
                let r = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::VAL,
                    objs[obj],
                    VAL_FIELDS[field] as u16,
                );
                vals.push(r);
            }
            Step::StoreField { obj, field, value } => {
                let fref = buf
                    .emit(
                        IrOp::FREF,
                        IrType::PTR,
                        objs[obj].0,
                        VAL_FIELDS[field] as u16,
                    )
                    .expect("room");
                store(&mut buf, IrOp::FSTORE, fref, vals[value % vals.len()]);
            }
            Step::LoadIndex { obj } => {
                let r = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::I64,
                    objs[obj],
                    Field::SeqItIndex as u16,
                );
                raws.push(r);
            }
            Step::StoreIndex { obj, value } => {
                let fref = buf
                    .emit(
                        IrOp::FREF,
                        IrType::PTR,
                        objs[obj].0,
                        Field::SeqItIndex as u16,
                    )
                    .expect("room");
                store(&mut buf, IrOp::FSTORE, fref, raws[value % raws.len()]);
            }
            Step::LoadItem { index } => {
                let aref = buf
                    .emit(IrOp::AREF, IrType::PTR, items.0, indices[index].0)
                    .expect("room");
                let r = load(&mut buf, IrOp::ALOAD, IrType::VAL, aref, 0);
                vals.push(r);
            }
            Step::StoreItem { index, value } => {
                let aref = buf
                    .emit(IrOp::AREF, IrType::PTR, items.0, indices[index].0)
                    .expect("room");
                store(&mut buf, IrOp::ASTORE, aref, vals[value % vals.len()]);
            }
            Step::Write { obj, field, value } => {
                let addr = OBJECTS[obj % 3] + u64::from(VAL_FIELDS[field].offset());
                let ptr = buf.kptr(addr).expect("room");
                let value = vals[value % vals.len()];
                let boxed = if buf.ty(value).base() == IrType::VAL {
                    value
                } else {
                    buf.emit(IrOp::BOX, IrType::VAL, value.0, 0).expect("room")
                };
                let carg = buf
                    .emit(IrOp::CARG, IrType::NIL, ptr.0, boxed.0)
                    .expect("room");
                buf.emit(IrOp::CALLS, IrType::NIL, carg.0, 0).expect("room");
                items = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::PTR,
                    list,
                    Field::ListItems as u16,
                );
            }
            Step::Pure { value } => {
                let r = buf
                    .emit(IrOp::CALLN, IrType::I64, raws[value % raws.len()].0, 1)
                    .expect("room");
                raws.push(r);
            }
            Step::Alloc { value } => {
                let r = buf
                    .emit(IrOp::CALLA, IrType::VAL, raws[value % raws.len()].0, 2)
                    .expect("room");
                vals.push(r);
            }
            Step::Guard { value, k } => {
                let entries = snapshot_entries(&vals);
                buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
                pc += 1;
                let v = vals[value % vals.len()];
                let boxed = if buf.ty(v).base() == IrType::VAL {
                    v
                } else {
                    buf.emit(IrOp::BOX, IrType::VAL, v.0, 0).expect("room")
                };
                let kv = buf
                    .kval(Value::int(k).expect("immediate").to_bits())
                    .expect("room");
                buf.emit(IrOp::NE, IrType::NIL.guarded(), boxed.0, kv.0)
                    .expect("room");
            }
        }
    }
    let entries = snapshot_entries(&vals);
    buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
    if optimise {
        crate::opt::dce::dce(&mut buf);
    }
    buf
}

/// The last values as snapshot entries in slots 8 and up.
fn snapshot_entries(vals: &[IrRef]) -> Vec<SnapEntry> {
    vals.iter()
        .rev()
        .take(16)
        .enumerate()
        .map(|(index, r)| SnapEntry::new(8 + index as u32, *r, 0))
        .collect()
}

/// The initial memory of a run.
fn memory(rng: &mut Rng) -> FakeEnv {
    let mut env = FakeEnv::default();
    let int = |v: u64| Value::int(v as i64).expect("immediate").to_bits();
    for addr in OBJECTS {
        env.store(addr + 16, Width::W64, int(rng.below(4)));
        env.store(addr + 24, Width::W64, rng.below(4));
        env.store(addr + 32, Width::W64, int(rng.below(4)));
    }
    env.store(
        LIST + u64::from(Field::ListItems.offset()),
        Width::W64,
        ITEMS,
    );
    for k in 0..6 {
        env.store(ITEMS + 8 * k, Width::W64, int(rng.below(4)));
    }
    for slot in 0..3 {
        let obj = OBJECTS[rng.below(3) as usize];
        let boxed = crate::ir::types::box_bits(IrType::OBJ, obj).expect("box");
        env.store(0x8000 + 8 * slot, Width::W64, boxed);
    }
    env.store(0x8000 + 24, Width::W64, int(rng.below(3)));
    env
}

#[test]
fn optimised_programs_behave_like_unoptimised_ones() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let config = Config {
        base: 0x8000,
        th: 0xf000,
        max_iterations: 1,
    };
    for _ in 0..400 {
        let steps = program(&mut rng, 40);
        let plain = build(&steps, false);
        let optimised = build(&steps, true);
        verify(&plain, Some(&CALLS)).expect("plain verifies");
        verify(&optimised, Some(&CALLS)).expect("optimised verifies");
        let start = memory(&mut rng);
        let (mut a, mut b) = (start.clone(), start);
        let ra = interp::run(&plain, &mut a, &config).expect("plain runs");
        let rb = interp::run(&optimised, &mut b, &config).expect("optimised runs");
        match (ra, rb) {
            (Outcome::Exit(x), Outcome::Exit(y)) => {
                assert_eq!(
                    (x.kind, x.pc, &x.slots),
                    (y.kind, y.pc, &y.slots),
                    "{steps:?}"
                );
            }
            (x, y) => panic!("different outcomes {x:?} {y:?}"),
        }
        assert_eq!(a.words, b.words, "{steps:?}");
    }
}
