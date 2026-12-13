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

/// Helpers the tests call: a store anywhere, a pure function, an allocation, Python, a store
/// that stays inside dicts, an iterator's step, a store into a JS collection's table.
static CALLS: [CallInfo; 7] = [
    CallInfo {
        name: "write",
        addr: 0,
        args: &[ArgKind::Ptr, ArgKind::Val],
        ret: IrType::NIL,
        effects: Effects::STORE,
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "pure",
        addr: 0,
        args: &[ArgKind::I64],
        ret: IrType::I64,
        effects: Effects::PURE,
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "alloc",
        addr: 0,
        args: &[ArgKind::I64],
        ret: IrType::VAL,
        effects: Effects::ALLOC,
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "python",
        addr: 0,
        args: &[ArgKind::Val],
        ret: IrType::VAL,
        effects: Effects::PYTHON,
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "dict_set",
        addr: 0,
        args: &[ArgKind::Val, ArgKind::Val, ArgKind::Val],
        ret: IrType::VAL,
        effects: Effects::ALLOC
            .with(Effects::RAISE)
            .with(Effects::STORE)
            .with(Effects::STORE_DICT),
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "dict_iter_next",
        addr: 0,
        args: &[ArgKind::Val, ArgKind::I64],
        ret: IrType::PTR,
        effects: Effects::STORE.with(Effects::STORE_ITER),
        result: crate::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "js_table_remove",
        addr: 0,
        args: &[ArgKind::Val, ArgKind::I64],
        ret: IrType::NIL,
        effects: Effects::STORE.with(Effects::STORE_TABLE),
        result: crate::ir::RetAbi::Exact,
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
fn compact_dict_shape_is_an_initializer_not_an_invariant() {
    let mut t = T::new();
    let template = t.kobj(IrType::OBJ, 0x1000);
    let dict = t.emit(IrOp::NEWCOMPACTDICT, IrType::DICT.guarded(), template, 1);
    assert_eq!(t.fload(dict, Field::DictShape, IrType::U16), None);
    t.buf.note_allocation_shape(template, 42);
    let initial = t.buf.k32(IrType::U16, 42).unwrap();
    assert_eq!(t.fload(dict, Field::DictShape, IrType::U16), Some(initial));
    let invalid = t.buf.k32(IrType::U16, 0).unwrap();
    t.fstore(dict, Field::DictShape, invalid);
    assert_eq!(t.fload(dict, Field::DictShape, IrType::U16), Some(invalid));
}

#[test]
fn realm_random_and_embedded_dict_words_forward_independently() {
    let mut t = T::new();
    let realm = t.buf.kptr(0x1000).expect("realm");
    let state = t.emit(IrOp::FREF, IrType::PTR, realm, Field::RealmRandomState as u16);
    let dict = t.emit(IrOp::SLOAD, IrType::DICT.guarded(), IrRef(0), SLOAD_TYPECHECK);
    let tail = t.emit(IrOp::FREF, IrType::PTR, dict, Field::DictLiteralOwner as u16);
    let off = t.ki64(8);
    let table = t.emit(IrOp::ADD, IrType::PTR, tail, off.0);
    let old = t.emit(IrOp::XLOAD, IrType::I64, table, 3);
    let next = t.ki64(42);
    let changed = t.ki64(7);

    t.store(IrOp::XSTORE, state, next);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, table, 3), Some(old));
    t.store(IrOp::XSTORE, table, changed);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, state, 3), Some(next));
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, table, 3), Some(changed));

    // An unclassified raw pointer may still name either word.
    let unknown = t.emit(IrOp::XLOAD, IrType::PTR, realm, 3);
    t.store(IrOp::XSTORE, unknown, changed);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, state, 3), None);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, table, 3), None);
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

/// The capture `index` of the function `func`: `ALOAD (AREF (FREF (FLOAD func func.closure)
/// tuple.item0) index)`.
fn capture(t: &mut T, func: IrRef, index: i64) -> IrRef {
    let closure = t.emit(IrOp::FLOAD, IrType::TUPLE, func, Field::FuncClosure as u16);
    let first = t.emit(IrOp::FREF, IrType::PTR, closure, Field::TupleItem0 as u16);
    let index = t.ki64(index);
    let at = t.emit(IrOp::AREF, IrType::PTR, first, index.0);
    t.emit(IrOp::ALOAD, IrType::OBJ, at, 0)
}

#[test]
fn a_store_to_an_escaped_cell_spares_the_capture_of_an_older_function() {
    let mut t = T::new();
    let older = t.slot_obj(0);
    let class = t.kobj(IrType::OBJ, 0x3000);
    let fresh = t.emit(IrOp::NEWCELL, IrType::OBJ.guarded(), class, 0);
    let younger = t.slot_obj(1);
    // The cell escapes: from here on a loaded object may be it.
    let home = t.kobj(IrType::OBJ, 0x1000);
    t.fstore(home, Field::CellContents, fresh);
    let (five, six) = (t.kint(5), t.kint(6));
    let read = capture(&mut t, older, 0);
    let unknown = capture(&mut t, younger, 0);
    assert_eq!(t.fload(read, Field::CellContents, IrType::VAL), None);
    let first = t.emit(IrOp::FLOAD, IrType::VAL, read, Field::CellContents as u16);
    t.fstore(fresh, Field::CellContents, five);
    assert_eq!(t.fload(read, Field::CellContents, IrType::VAL), Some(first));
    // A function loaded after the allocation may have been made over the cell.
    assert_eq!(t.fload(unknown, Field::CellContents, IrType::VAL), None);
    let other = t.emit(IrOp::FLOAD, IrType::VAL, unknown, Field::CellContents as u16);
    t.fstore(fresh, Field::CellContents, six);
    assert_eq!(t.fload(unknown, Field::CellContents, IrType::VAL), None);
    assert_ne!(other, first);
}

#[test]
fn a_guard_tells_an_escaped_cell_from_a_later_capture() {
    let mut t = T::new();
    let class = t.kobj(IrType::OBJ, 0x3000);
    let fresh = t.emit(IrOp::NEWCELL, IrType::OBJ.guarded(), class, 0);
    let home = t.kobj(IrType::OBJ, 0x1000);
    t.fstore(home, Field::CellContents, fresh);
    // A function loaded after the cell escaped may have been made over it.
    let younger = t.slot_obj(1);
    let read = capture(&mut t, younger, 0);
    let first = t.emit(IrOp::FLOAD, IrType::VAL, read, Field::CellContents as u16);
    let five = t.kint(5);
    t.fstore(fresh, Field::CellContents, five);
    assert_eq!(t.fload(read, Field::CellContents, IrType::VAL), None);
    t.emit(IrOp::NE, IrType::NIL.guarded(), read, fresh.0);
    assert_eq!(t.fload(read, Field::CellContents, IrType::VAL), Some(first));
    assert_eq!(t.fload(fresh, Field::CellContents, IrType::INT), Some(five));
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
fn stored_boxes_forward_the_boxed_value() {
    // A typed load of a stored box is the boxed value, and a boxed load of a stored unbox the
    // `Value` it came from (FOLD's `unbox_box`/`box_unbox`); a box carrying the `PHI` flag (in
    // the loop body the previous iteration's value) is unboxed instead.
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let x = t.emit(
        IrOp::SLOAD,
        IrType::FLT.guarded(),
        IrRef(1),
        SLOAD_TYPECHECK,
    );
    let boxed = t.emit(IrOp::BOX, IrType::VAL, x, 0);
    t.fstore(a, Field::CellContents, boxed);
    assert_eq!(
        t.fload(a, Field::CellContents, IrType::FLT.guarded()),
        Some(x)
    );
    let y = t.emit(IrOp::SLOAD, IrType::VAL, IrRef(2), 0);
    let unboxed = t.emit(IrOp::UNBOX, IrType::FLT.guarded(), y, 0);
    t.fstore(a, Field::CellContents, unboxed);
    assert_eq!(t.fload(a, Field::CellContents, IrType::VAL), Some(y));
    let carried = t.emit(IrOp::BOX, IrType::VAL.with(IrType::PHI), x, 0);
    t.fstore(a, Field::CellContents, carried);
    let typed = t
        .fload(a, Field::CellContents, IrType::FLT.guarded())
        .expect("forwarded");
    assert_eq!(t.buf.op(typed), IrOp::UNBOX);
    assert_eq!(t.buf.ins(typed).ref1(), carried);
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
fn a_may_aliasing_store_of_the_same_value_does_not_end_forwarding() {
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let (five, six) = (t.kint(5), t.kint(6));
    // Whichever of the two stores was the last to write `a`'s field, it holds 5.
    t.fstore(a, Field::CellContents, five);
    t.fstore(b, Field::CellContents, five);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), Some(five));
    // Another value through the object that may be `a`: unknown.
    t.fstore(b, Field::CellContents, six);
    assert_eq!(t.fload(a, Field::CellContents, IrType::INT), None);
    // An earlier load does not say what a later may-aliasing store left.
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let five = t.kint(5);
    t.emit(IrOp::FLOAD, IrType::VAL, a, Field::CellContents as u16);
    t.fstore(b, Field::CellContents, five);
    assert_eq!(t.fload(a, Field::CellContents, IrType::VAL), None);
    // Nor does the allocation's initial value.
    let mut t = T::new();
    let holder = t.kobj(IrType::OBJ, 0x6000);
    let list = t.emit(IrOp::NEWLIST, IrType::LIST.guarded(), IrRef(3), 0);
    t.fstore(holder, Field::CellContents, list);
    let loaded = t.emit(
        IrOp::FLOAD,
        IrType::LIST.guarded(),
        holder,
        Field::CellContents as u16,
    );
    let two = t.ki64(2);
    t.fstore(loaded, Field::ListLen, two);
    assert_eq!(t.fload(list, Field::ListLen, IrType::I64), None);
}

#[test]
fn raw_stores_into_a_dict_buffer_spare_other_heap_memory() {
    // The inline `del d[k]`: a tombstone into the index table (`ADD indices, bucket`) and a
    // zero hash word (`AREF entries, first`), both raw stores.
    let mut t = T::new();
    let obj = t.slot_obj(0);
    let dict = t.kobj(IrType::DICT, 0x6000);
    let list = t.kobj(IrType::LIST, 0x7000);
    let state = t.emit(IrOp::FLOAD, IrType::U8, obj, Field::GenState as u16);
    let iref = t.emit(IrOp::IREF, IrType::PTR, obj, 1);
    let inline = t.emit(IrOp::ILOAD, IrType::VAL, iref, 0);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let k0 = t.ki64(0);
    let item_at = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    let item = t.emit(IrOp::ALOAD, IrType::VAL, item_at, 0);
    let entries = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictEntries as u16);
    let indices = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictIndices as u16);
    let k1 = t.ki64(1);
    let key_at = t.emit(IrOp::AREF, IrType::PTR, entries, k1.0);
    t.emit(IrOp::ALOAD, IrType::VAL, key_at, 0);
    let slot = t.emit(
        IrOp::SLOAD,
        IrType::INT.guarded(),
        IrRef(2),
        SLOAD_TYPECHECK,
    );
    let bucket = t.emit(
        IrOp::CONV,
        IrType::I64,
        slot,
        conv_mode(IrType::INT, IrType::I64),
    );
    let bucket_at = t.emit(IrOp::ADD, IrType::PTR, indices, bucket.0);
    let dummy = t.buf.k32(IrType::U8, 0xfe).expect("room");
    assert_eq!(t.store(IrOp::XSTORE, bucket_at, dummy), StoreAction::Emit);
    let hash_at = t.emit(IrOp::AREF, IrType::PTR, entries, k0.0);
    assert_eq!(t.store(IrOp::XSTORE, hash_at, k0), StoreAction::Emit);
    // A generator's state, an instance's value and a list's item are elsewhere...
    assert_eq!(t.fload(obj, Field::GenState, IrType::U8), Some(state));
    assert_eq!(t.load(IrOp::ILOAD, IrType::VAL, iref, 0), Some(inline));
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, item_at, 0), Some(item));
    // ...a dict entry's key is in the buffer the raw stores wrote.
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, key_at, 0), None);
    // A raw store of unknown region still ends everything.
    let ptr = t.emit(IrOp::FLOAD, IrType::PTR, obj, Field::SeqItIndex as u16);
    let state = t.emit(IrOp::FLOAD, IrType::U8, obj, Field::GenState as u16);
    assert_eq!(t.store(IrOp::XSTORE, ptr, k0), StoreAction::Emit);
    assert_ne!(t.fload(obj, Field::GenState, IrType::U8), Some(state));
    // And a dict-confined helper still kills raw memory of a dict's buffer.
    let bucket_load = t.emit(IrOp::XLOAD, IrType::U8, bucket_at, 0);
    let five = t.kint(5);
    let carg = t.emit(IrOp::CARG, IrType::NIL, dict, five.0);
    let carg = t.emit(IrOp::CARG, IrType::NIL, carg, five.0);
    t.call(IrOp::CALLS, IrType::VAL, carg, 4);
    assert_ne!(
        t.load(IrOp::XLOAD, IrType::U8, bucket_at, 0),
        Some(bucket_load)
    );
}

/// The address of the 8-byte element `index` of the typed-array view `view`, as the recorder
/// builds it (record/js/typed.rs `element`): from `backing.data + jsta.byte_offset`.
fn view_element(t: &mut T, view: IrRef, index: IrRef) -> IrRef {
    let cell = t.emit(IrOp::FLOAD, IrType::PTR, view, Field::JsTaCell as u16);
    let data = t.emit(IrOp::FLOAD, IrType::PTR, cell, Field::BackingData as u16);
    let offset = t.emit(IrOp::FLOAD, IrType::I64, view, Field::JsTaByteOffset as u16);
    let first = t.emit(IrOp::ADD, IrType::PTR, data, offset.0);
    t.emit(IrOp::AREF, IrType::PTR, first, index.0)
}

/// A variable `i64` index from frame slot `slot`.
fn slot_index(t: &mut T, slot: u16) -> IrRef {
    let int = t.emit(IrOp::SLOAD, IrType::INT.guarded(), IrRef(slot), SLOAD_TYPECHECK);
    t.emit(IrOp::CONV, IrType::I64, int, conv_mode(IrType::INT, IrType::I64))
}

#[test]
fn element_stores_through_another_view_spare_loads_only_past_a_span_guard() {
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let (i, j) = (slot_index(&mut t, 2), slot_index(&mut t, 3));
    let at = view_element(&mut t, a, i);
    let loaded = t.emit(IrOp::XLOAD, IrType::I64, at, 3);
    let theirs = view_element(&mut t, b, j);
    let seven = t.ki64(7);
    let store = t.buf.nins();
    assert_eq!(t.store(IrOp::XSTORE, theirs, seven), StoreAction::Emit);
    // Views of one buffer, or two refs of one view, may overlap.
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), None);
    let (load_at, store_at) = (
        load_loc(&t.buf, t.buf.ins(loaded)).expect("raw"),
        store_loc(&t.buf, t.buf.ins(store)).expect("raw"),
    );
    // Another pair of views proves nothing about these two.
    let c = t.slot_obj(4);
    views_apart(&mut t.buf, a, c).unwrap();
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), None);
    views_apart(&mut t.buf, b, a).unwrap();
    let guard = IrRef(t.buf.nins().0 - 1);
    assert_eq!(t.buf.op(guard), IrOp::GE);
    assert_eq!(alias_at(&t.buf, load_at, store_at, Some(guard)), Alias::May);
    assert_eq!(alias_at(&t.buf, load_at, store_at, None), Alias::May);
    assert_eq!(alias_at(&t.buf, store_at, load_at, Some(t.buf.nins())), Alias::No);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), Some(loaded));
    // A store through the load's own view may still write the element.
    let mine = view_element(&mut t, a, j);
    assert_eq!(t.store(IrOp::XSTORE, mine, seven), StoreAction::Emit);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), None);
}

#[test]
fn atomic_writes_invalidate_element_reads_through_other_views() {
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let zero = t.ki64(0);
    let at = view_element(&mut t, a, zero);
    let alias = view_element(&mut t, b, zero);
    let cell = t.emit(IrOp::FLOAD, IrType::PTR, a, Field::JsTaCell as u16);
    let length = t.emit(IrOp::FLOAD, IrType::I64, cell, Field::BackingByteLen as u16);
    let unknown = t.buf.kptr(0x1000).expect("room");
    t.emit(IrOp::XLOAD, IrType::I64, at, 3);
    t.emit(IrOp::XLOAD, IrType::U8, unknown, 0);
    let value = t.buf.k32(IrType::U32, 3).expect("room");
    t.emit(IrOp::ATSTORE, IrType::NIL, alias, value.0);
    let calls = crate::helpers::table();
    let mut load = |op, ty, object: IrRef, arg| {
        forward_load(&mut t.buf, calls, IrIns::new(op, ty, object.0, arg)).expect("room")
    };
    assert_eq!(load(IrOp::FLOAD, IrType::I64, cell, Field::BackingByteLen as u16), Some(length));
    assert_eq!(load(IrOp::XLOAD, IrType::I64, at, 3), None);
    assert_eq!(load(IrOp::XLOAD, IrType::U8, unknown, 0), None);
}

#[test]
fn a_span_guard_ends_at_calls_and_needs_view_element_addresses() {
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let (i, j) = (slot_index(&mut t, 2), slot_index(&mut t, 3));
    let at = view_element(&mut t, a, i);
    let loaded = t.emit(IrOp::XLOAD, IrType::I64, at, 3);
    let theirs = view_element(&mut t, b, j);
    let seven = t.ki64(7);
    t.store(IrOp::XSTORE, theirs, seven);
    views_apart(&mut t.buf, a, b).unwrap();
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), Some(loaded));
    // A helper that writes no memory still may resize, transfer or detach a buffer.
    let k = t.ki64(1);
    t.call(IrOp::CALLS, IrType::I64, k, 1);
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), None);

    // Raw bytes off `backing.data` without the view's offset belong to no view.
    let mut t = T::new();
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    let (i, j) = (slot_index(&mut t, 2), slot_index(&mut t, 3));
    let at = view_element(&mut t, a, i);
    t.emit(IrOp::XLOAD, IrType::I64, at, 3);
    let cell = t.emit(IrOp::FLOAD, IrType::PTR, b, Field::JsTaCell as u16);
    let data = t.emit(IrOp::FLOAD, IrType::PTR, cell, Field::BackingData as u16);
    let raw = t.emit(IrOp::AREF, IrType::PTR, data, j.0);
    assert_eq!(element_view(&t.buf, raw), None);
    assert_eq!(element_view(&t.buf, at), Some(a));
    t.store(IrOp::XSTORE, raw, seven);
    views_apart(&mut t.buf, a, b).unwrap();
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, at, 3), None);
}

#[test]
fn list_append_preserves_sequence_iterator_fields_but_kills_list_storage() {
    let mut t = T::new();
    let source = t.kobj(IrType::LIST, 0x7000);
    let dest = t.kobj(IrType::LIST, 0x8000);
    let iter = t.emit(IrOp::NEWITER, IrType::OBJ.guarded(), source, 0);
    let index = t.ki64(1);
    t.fstore(iter, Field::SeqItIndex, index);
    t.emit(IrOp::FLOAD, IrType::U32, dest, Field::HdrAux as u16);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, dest, Field::ListItems as u16);
    let item_at = t.emit(IrOp::AREF, IrType::PTR, items, index.0);
    t.emit(IrOp::ALOAD, IrType::VAL, item_at, 0);
    t.emit(IrOp::XLOAD, IrType::I64, item_at, XLOAD_WIDTH);
    let calls = crate::helpers::table();
    let append = crate::helpers::LIST_APPEND.0;
    let value = t.kint(11);
    let carg = t.emit(IrOp::CARG, IrType::NIL, dest, value.0);
    t.call(IrOp::CALLS, IrType::VAL, carg, append);

    let mut load = |op, ty, object: IrRef, arg| {
        forward_load(&mut t.buf, calls, IrIns::new(op, ty, object.0, arg)).expect("room")
    };
    assert_eq!(
        load(IrOp::FLOAD, IrType::LIST, iter, Field::SeqItSequence as u16),
        Some(source)
    );
    assert_eq!(
        load(IrOp::FLOAD, IrType::I64, iter, Field::SeqItIndex as u16),
        Some(index)
    );
    assert_eq!(
        load(IrOp::FLOAD, IrType::PTR, dest, Field::ListItems as u16),
        None
    );
    assert_eq!(load(IrOp::FLOAD, IrType::U32, dest, Field::HdrAux as u16), None);
    assert_eq!(load(IrOp::ALOAD, IrType::VAL, item_at, 0), None);
    assert_eq!(load(IrOp::XLOAD, IrType::I64, item_at, XLOAD_WIDTH), None);
}

#[test]
fn a_repeated_store_outside_dicts_is_dropped_across_a_dict_store() {
    let mut t = T::new();
    let obj = t.slot_obj(0);
    let dict = t.kobj(IrType::DICT, 0x6000);
    let pc = t.buf.k32(IrType::U32, 10).expect("room");
    let (six, used) = (t.kint(6), t.ki64(3));
    assert_eq!(t.fstore(obj, Field::GenPc, pc), StoreAction::Emit);
    assert_eq!(t.fstore(dict, Field::DictUsed, used), StoreAction::Emit);
    // A helper whose stores stay inside dicts (id 4)...
    let carg = t.emit(IrOp::CARG, IrType::NIL, dict, six.0);
    let carg = t.emit(IrOp::CARG, IrType::NIL, carg, six.0);
    t.call(IrOp::CALLS, IrType::VAL, carg, 4);
    // ...leaves the generator's field as the earlier store wrote it, not the dict's.
    assert_eq!(t.fload(obj, Field::GenPc, IrType::U32), Some(pc));
    assert_eq!(t.fstore(obj, Field::GenPc, pc), StoreAction::Drop);
    assert_eq!(t.fstore(dict, Field::DictUsed, used), StoreAction::Emit);
    // A helper that stores anywhere (id 0) ends that.
    let ptr = t.buf.kptr(0x9000).expect("room");
    let carg = t.emit(IrOp::CARG, IrType::NIL, ptr, six.0);
    t.call(IrOp::CALLS, IrType::NIL, carg, 0);
    assert_eq!(t.fstore(obj, Field::GenPc, pc), StoreAction::Emit);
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
fn identity_guards_spare_barriers_of_other_objects() {
    // Two inlined generators the recorder guarded distinct: a heap store into one needs no
    // barrier on the other from the guard on.
    let mut t = T::new();
    let (g1, g2) = (t.slot_obj(0), t.slot_obj(1));
    let heap = t.emit(
        IrOp::SLOAD,
        IrType::TUPLE.guarded(),
        IrRef(2),
        SLOAD_TYPECHECK,
    );
    t.fstore(g1, Field::CellContents, heap);
    assert!(barrier_needed(&t.buf, g2));
    t.emit(IrOp::NE, IrType::NIL.guarded(), g1, g2.0);
    assert!(!barrier_needed(&t.buf, g2));
    assert!(barrier_needed(&t.buf, g1));
}

#[test]
fn a_fresh_function_has_its_code_and_its_parents_globals() {
    // `NEWFUNC (code, spec, parent, w0, w1)`: `func.code` is the code constant's address,
    // `func.globals`/`func.builtins` the parent's; other fields are not known.
    let mut t = T::new();
    let code = t.kobj(IrType::OBJ, 0x7000);
    let spec = t.ki64(0);
    let parent = t.emit(
        IrOp::SLOAD,
        IrType::FUNC.guarded(),
        IrRef(0),
        SLOAD_TYPECHECK,
    );
    let none = t.buf.kval(Value::NONE.to_bits()).expect("room");
    let mut chain = code;
    for arg in [spec, parent, none, none] {
        chain = t.emit(IrOp::CARG, IrType::NIL, chain, arg.0);
    }
    let function = t.emit(IrOp::NEWFUNC, IrType::FUNC.guarded(), chain, 0);
    let code_word = t
        .fload(function, Field::FuncCode, IrType::PTR)
        .expect("forwarded");
    assert_eq!(t.buf.op(code_word), IrOp::KPTR);
    assert_eq!(t.buf.payload(code_word), 0x7000);
    let globals = t
        .fload(function, Field::FuncGlobals, IrType::VAL)
        .expect("forwarded");
    assert_eq!(t.buf.op(globals), IrOp::FLOAD);
    assert_eq!(t.buf.ins(globals).ref1(), parent);
    assert_eq!(t.buf.ins(globals).op2, Field::FuncGlobals as u16);
    assert_eq!(t.fload(function, Field::FuncDefaults, IrType::VAL), None);
    // A call that may store kills what the allocation knew.
    let five = t.kint(5);
    t.call(IrOp::CALLS, IrType::NIL, five, 0);
    assert_eq!(t.fload(function, Field::FuncCode, IrType::PTR), None);
}

#[test]
fn the_observer_switch_is_reused_until_guest_code_runs() {
    // `XLOAD flag #GUEST`: stores, allocations and helpers that run no Python between two
    // elision sites leave the switch alone, so the second site reuses the first load (and
    // CSE drops its guard); a helper that runs Python and `CALLG` end the reuse.
    let mut t = T::new();
    let flag = t.buf.kptr(0x9000).expect("room");
    let guest = crate::ir::ops::XLOAD_GUEST;
    let first = t.emit(IrOp::XLOAD, IrType::U8, flag, guest);
    let five = t.kint(5);
    let unknown = t.emit(IrOp::XLOAD, IrType::PTR, flag, 3);
    assert_eq!(t.store(IrOp::XSTORE, unknown, five), StoreAction::Emit);
    t.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), IrRef(2), 0);
    t.call(IrOp::CALLA, IrType::VAL, five, 2);
    t.call(IrOp::CALLS, IrType::NIL, five, 0);
    assert_eq!(t.load(IrOp::XLOAD, IrType::U8, flag, guest), Some(first));
    t.call(IrOp::CALLS, IrType::VAL, five, 3);
    assert_eq!(t.load(IrOp::XLOAD, IrType::U8, flag, guest), None);
    let second = t.emit(IrOp::XLOAD, IrType::U8, flag, guest);
    assert_eq!(t.load(IrOp::XLOAD, IrType::U8, flag, guest), Some(second));
    t.emit(IrOp::CALLG, IrType::NIL, IrRef(0), 0);
    assert_eq!(t.load(IrOp::XLOAD, IrType::U8, flag, guest), None);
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
fn identity_guards_separate_objects_after_them() {
    // Two inlined generators the recorder guarded distinct (`NE g1 g2`): a store into one
    // leaves the other's field and image slots alone from the guard on.
    let mut t = T::new();
    let (g1, g2) = (t.slot_obj(0), t.slot_obj(1));
    let (five, six) = (t.kint(5), t.kint(6));
    let field = Loc::Field {
        obj: g1,
        field: Field::GenPc,
    };
    let other = Loc::Field {
        obj: g2,
        field: Field::GenPc,
    };
    t.fstore(g1, Field::CellContents, five);
    t.fstore(g2, Field::CellContents, six);
    assert_eq!(t.fload(g1, Field::CellContents, IrType::INT), None);
    let guard = t.emit(IrOp::NE, IrType::NIL.guarded(), g2, g1.0);
    assert_eq!(alias_at(&t.buf, field, other, Some(guard)), Alias::May);
    assert_eq!(
        alias_at(&t.buf, field, other, Some(t.buf.nins())),
        Alias::No
    );
    assert_eq!(alias(&t.buf, field, other), Alias::May);
    t.fstore(g1, Field::CellContents, five);
    t.fstore(g2, Field::CellContents, six);
    assert_eq!(t.fload(g1, Field::CellContents, IrType::INT), Some(five));
    let k0 = t.ki64(0);
    let image1 = t.emit(IrOp::FREF, IrType::PTR, g1, Field::GenImage as u16);
    let image2 = t.emit(IrOp::FREF, IrType::PTR, g2, Field::GenImage as u16);
    let slot1 = t.emit(IrOp::AREF, IrType::PTR, image1, k0.0);
    let slot2 = t.emit(IrOp::AREF, IrType::PTR, image2, k0.0);
    t.store(IrOp::ASTORE, slot1, five);
    t.store(IrOp::ASTORE, slot2, six);
    assert_eq!(t.load(IrOp::ALOAD, IrType::INT, slot1, 0), Some(five));
}

#[test]
fn blockers_name_the_objects_an_identity_guard_would_separate() {
    let mut t = T::new();
    let (a, b, c) = (t.slot_obj(0), t.slot_obj(1), t.slot_obj(2));
    let (five, six) = (t.kint(5), t.kint(6));
    let slot = |t: &mut T, obj: IrRef, index: u16| t.emit(IrOp::IREF, IrType::PTR, obj, index);
    let (a0, b0, c0, b1) = (
        slot(&mut t, a, 0),
        slot(&mut t, b, 0),
        slot(&mut t, c, 0),
        slot(&mut t, b, 1),
    );
    let load = IrIns::new(IrOp::ILOAD, IrType::INT.guarded(), a0.0, 0);
    // No earlier access: nothing to forward from, nothing to guard.
    assert!(alias_blockers(&t.buf, &CALLS, load).is_empty());
    t.store(IrOp::ISTORE, a0, five);
    // Forwards as it is.
    assert!(alias_blockers(&t.buf, &CALLS, load).is_empty());
    assert_eq!(
        t.load(IrOp::ILOAD, IrType::INT.guarded(), a0, 0),
        Some(five)
    );
    // Stores to the same slot of two other objects and to another slot of one of them: the
    // first two block the load, each by one pair.
    t.store(IrOp::ISTORE, b0, six);
    t.store(IrOp::ISTORE, b1, six);
    t.store(IrOp::ISTORE, c0, six);
    t.store(IrOp::ISTORE, b0, five);
    assert_eq!(t.load(IrOp::ILOAD, IrType::INT.guarded(), a0, 0), None);
    assert_eq!(alias_blockers(&t.buf, &CALLS, load), [(a, b), (a, c)]);
    // One guard is not enough; both are.
    t.emit(IrOp::NE, IrType::NIL.guarded(), a, b.0);
    assert_eq!(alias_blockers(&t.buf, &CALLS, load), [(a, c)]);
    assert_eq!(t.load(IrOp::ILOAD, IrType::INT.guarded(), a0, 0), None);
    t.emit(IrOp::NE, IrType::NIL.guarded(), c, a.0);
    assert!(alias_blockers(&t.buf, &CALLS, load).is_empty());
    assert_eq!(
        t.load(IrOp::ILOAD, IrType::INT.guarded(), a0, 0),
        Some(five)
    );
    // A call that may store ends it: no guard helps.
    let arg = t.ki64(0);
    t.call(IrOp::CALLS, IrType::NIL, arg, 0);
    t.store(IrOp::ISTORE, b0, six);
    assert!(alias_blockers(&t.buf, &CALLS, load).is_empty());
}

#[test]
fn blockers_of_list_items_are_the_lists() {
    let mut t = T::new();
    let list = |t: &mut T, slot: u16| {
        t.emit(
            IrOp::SLOAD,
            IrType::LIST.guarded(),
            IrRef(slot),
            SLOAD_TYPECHECK,
        )
    };
    let (x, y) = (list(&mut t, 0), list(&mut t, 1));
    let k0 = t.ki64(0);
    let item = |t: &mut T, owner: IrRef| {
        let items = t.emit(IrOp::FLOAD, IrType::PTR, owner, Field::ListItems as u16);
        t.emit(IrOp::AREF, IrType::PTR, items, k0.0)
    };
    let (x0, y0) = (item(&mut t, x), item(&mut t, y));
    let five = t.kint(5);
    let boxed = t.emit(IrOp::BOX, IrType::VAL, five, 0);
    t.store(IrOp::ASTORE, x0, boxed);
    t.store(IrOp::ASTORE, y0, boxed);
    let load = IrIns::new(IrOp::ALOAD, IrType::VAL, x0.0, 0);
    assert_eq!(alias_blockers(&t.buf, &CALLS, load), [(x, y)]);
    // The same value was stored, so the load forwards anyway; another value needs the guard.
    let six = t.kint(6);
    let other = t.emit(IrOp::BOX, IrType::VAL, six, 0);
    t.store(IrOp::ASTORE, y0, other);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, x0, 0), None);
    t.emit(IrOp::NE, IrType::NIL.guarded(), x, y.0);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, x0, 0), Some(boxed));
}

#[test]
fn objects_of_differently_guarded_classes_are_distinct() {
    let mut t = T::new();
    let guard_version = |t: &mut T, obj: IrRef, version: u32| {
        let ty = t.emit(IrOp::FLOAD, IrType::PTR, obj, Field::HdrType as u16);
        let tag = t.emit(IrOp::FLOAD, IrType::U32, ty, Field::TypeVersion as u16);
        let k = t.buf.k32(IrType::U32, version).expect("room");
        t.emit(IrOp::EQ, IrType::NIL.guarded(), tag, k.0);
    };
    let field = |obj: IrRef| Loc::Field {
        obj,
        field: Field::CellContents,
    };
    let (a, b) = (t.slot_obj(0), t.slot_obj(1));
    guard_version(&mut t, a, 7);
    guard_version(&mut t, b, 8);
    let now = t.buf.nins();
    assert_eq!(alias_at(&t.buf, field(a), field(b), Some(now)), Alias::No);
    assert_eq!(alias(&t.buf, field(a), field(b)), Alias::May);
    // Equal versions prove nothing (two classes may share a version tag, and one object
    // certainly does).
    let c = t.slot_obj(2);
    guard_version(&mut t, c, 7);
    let now = t.buf.nins();
    assert_eq!(alias_at(&t.buf, field(a), field(c), Some(now)), Alias::May);
    // A call between the class loads may have assigned `__class__` or changed a class.
    let d = t.slot_obj(3);
    let five = t.kint(5);
    t.call(IrOp::CALLS, IrType::NIL, five, 0);
    guard_version(&mut t, d, 9);
    let now = t.buf.nins();
    assert_eq!(alias_at(&t.buf, field(a), field(d), Some(now)), Alias::May);
    // Classes guarded as themselves.
    let (e, f) = (t.slot_obj(4), t.slot_obj(5));
    for (obj, class) in [(e, 0x4000), (f, 0x4100)] {
        let ty = t.emit(IrOp::FLOAD, IrType::PTR, obj, Field::HdrType as u16);
        let k = t.buf.kptr(class).expect("room");
        t.emit(IrOp::EQ, IrType::NIL.guarded(), ty, k.0);
    }
    let now = t.buf.nins();
    assert_eq!(alias_at(&t.buf, field(e), field(f), Some(now)), Alias::No);
    // A guard after the access proves nothing there.
    assert_eq!(alias_at(&t.buf, field(a), field(b), Some(a)), Alias::May);
}

#[test]
fn frame_slots_never_alias_heap_memory() {
    // The frame's function word (`XLOAD [BASE - 16]`, as `LOAD_GLOBAL` reads it) survives
    // stores into heap objects, but not a raw store of unknown address or to the same slot.
    let mut t = T::new();
    let minus16 = t.ki64(-16);
    let at = t.emit(IrOp::ADD, IrType::PTR, IrRef::BASE, minus16.0);
    let word = crate::ir::ops::XLOAD_VALUE | 3;
    let function = t.emit(IrOp::XLOAD, IrType::FUNC, at, word);
    let list = t.slot_obj(1);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let k0 = t.ki64(0);
    let item = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    let five = t.kint(5);
    t.store(IrOp::ASTORE, item, five);
    t.fstore(list, Field::CellContents, five);
    let inline = t.emit(IrOp::IREF, IrType::PTR, list, 0);
    t.store(IrOp::ISTORE, inline, five);
    assert_eq!(t.load(IrOp::XLOAD, IrType::FUNC, at, word), Some(function));
    // An item of an array whose owner is unknown may be on the stack.
    let raw = t.slot_obj(2);
    let unknown = t.emit(IrOp::AREF, IrType::PTR, raw, k0.0);
    t.store(IrOp::ASTORE, unknown, five);
    assert_eq!(t.load(IrOp::XLOAD, IrType::FUNC, at, word), None);
    // So may raw memory at another address.
    let again = t.emit(IrOp::XLOAD, IrType::FUNC, at, word);
    assert_eq!(t.load(IrOp::XLOAD, IrType::FUNC, at, word), Some(again));
    let elsewhere = t.buf.kptr(0x9000).expect("room");
    t.store(IrOp::XSTORE, elsewhere, five);
    assert_eq!(t.load(IrOp::XLOAD, IrType::FUNC, at, word), None);
}

#[test]
fn sink_state_is_its_own_region() {
    // A summing sink's state (`FEED_FLOAT_SUM`, a native-stack local) survives heap stores and
    // frame-slot stores; its two words are one base plus different offsets.
    let mut t = T::new();
    let g = t.slot_obj(0);
    let sum = t.call(
        IrOp::CALLN,
        IrType::PTR,
        g,
        crate::helpers::FEED_FLOAT_SUM.0,
    );
    let eight = t.ki64(8);
    let low = t.emit(IrOp::ADD, IrType::PTR, sum, eight.0);
    // The same base and offset through another `ADD` (made before the store, as forwarding
    // scans only from a load's address on) is the same word.
    let low_again = t.emit(IrOp::ADD, IrType::PTR, sum, eight.0);
    let word = crate::ir::ops::XLOAD_VALUE | 3;
    let total = t.emit(IrOp::XLOAD, IrType::FLT.guarded(), sum, word);
    t.store(IrOp::XSTORE, low, total);
    let list = t.slot_obj(1);
    let five = t.kint(5);
    t.fstore(list, Field::CellContents, five);
    let minus8 = t.ki64(-8);
    let frame_word = t.emit(IrOp::ADD, IrType::PTR, IrRef::BASE, minus8.0);
    t.store(IrOp::XSTORE, frame_word, five);
    assert_eq!(
        t.load(IrOp::XLOAD, IrType::FLT.guarded(), sum, word),
        Some(total)
    );
    assert!(
        t.load(IrOp::XLOAD, IrType::FLT.guarded(), low_again, word)
            .is_some()
    );
    // A raw address of unknown region may be anywhere.
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    t.store(IrOp::XSTORE, items, five);
    assert_eq!(t.load(IrOp::XLOAD, IrType::FLT.guarded(), sum, word), None);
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
    let dense = t.buf.k32(IrType::U32, 0).expect("room");
    assert_eq!(t.fload(list, Field::HdrAux, IrType::U32), Some(dense));
    // A call may append to the list or delete an index; the tuple's length stays.
    let v = t.kint(1);
    t.call(IrOp::CALLS, IrType::NIL, v, 0);
    assert_eq!(t.fload(list, Field::ListLen, IrType::I64), None);
    assert_eq!(t.fload(list, Field::HdrAux, IrType::U32), None);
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
fn items_disambiguate_after_widening_int_sums() {
    let mut t = T::new();
    let list = t.kobj(IrType::LIST, 0x4000);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let int = t.emit(IrOp::SLOAD, IrType::INT.guarded(), IrRef(3), SLOAD_TYPECHECK);
    let mode = conv_mode(IrType::INT, IrType::I64);
    let i = t.emit(IrOp::CONV, IrType::I64, int, mode);
    let ai = t.emit(IrOp::AREF, IrType::PTR, items, i.0);
    let (one, five, six) = (t.kint(1), t.kint(5), t.kint(6));
    t.store(IrOp::ASTORE, ai, five);

    for (op, ty) in [
        (IrOp::ADD, IrType::INT),
        (IrOp::ADDOV, IrType::INT.guarded()),
    ] {
        let next = t.emit(op, ty, int, one.0);
        let wide = t.emit(IrOp::CONV, IrType::I64, next, mode);
        let item = t.emit(IrOp::AREF, IrType::PTR, items, wide.0);
        t.store(IrOp::ASTORE, item, six);
        assert_eq!(t.load(IrOp::ALOAD, IrType::INT, ai, 0), Some(five));
    }

    let phi = t.emit(IrOp::ADD, IrType::INT.with(IrType::PHI), int, one.0);
    let wide = t.emit(IrOp::CONV, IrType::I64, phi, mode);
    assert_eq!(index_alias(&t.buf, i, wide), Alias::May);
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
fn write_back_requires_an_unchanged_location() {
    let mut t = T::new();
    let a = t.kobj(IrType::OBJ, 0x1000);
    let b = t.kobj(IrType::OBJ, 0x2000);
    let field = Field::CellContents;
    let read = t.emit(IrOp::FLOAD, IrType::VAL, a, field as u16);
    let five = t.kint(5);
    t.fstore(b, field, five);
    assert_eq!(t.fstore(a, field, read), StoreAction::Drop);

    let maybe_a = t.slot_obj(1);
    t.fstore(maybe_a, field, five);
    assert_eq!(t.fstore(a, field, read), StoreAction::Emit);
}

#[test]
fn write_back_does_not_cross_collection() {
    let mut t = T::new();
    let obj = t.kobj(IrType::OBJ, 0x1000);
    let field = Field::CellContents;
    let read = t.emit(IrOp::FLOAD, IrType::VAL, obj, field as u16);
    let arg = t.ki64(0);
    t.call(IrOp::CALLN, IrType::I64, arg, 1);
    assert_eq!(t.fstore(obj, field, read), StoreAction::Drop);
    t.call(IrOp::CALLA, IrType::VAL, arg, 2);
    assert_eq!(t.fstore(obj, field, read), StoreAction::Emit);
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

/// Memory as aligned words, recorded allocations, the test helpers' semantics, and the write
/// barrier rule: a heap reference stored into one of [`OBJECTS`] needs a later barrier on that
/// object before the next collection point (an allocation or a call other than the pure
/// helper); barriers follow their stores.
#[derive(Default, Clone, PartialEq, Eq, Debug)]
struct FakeEnv {
    words: HashMap<u64, u64>,
    next: u64,
    /// Objects a heap reference was stored into since their last barrier.
    stored: Vec<u64>,
    /// Collection points so far.
    epoch: u32,
    /// Objects stored into without a barrier before a collection point, with its epoch.
    misses: Vec<(u32, u64)>,
}

/// Where the summing sink's state lives in the raw differential test (`FEED_FLOAT_SUM`).
const SINK: u64 = 0x5000;

impl FakeEnv {
    /// A collection point: records the objects stored into without a barrier since.
    fn collect(&mut self) {
        for owner in self.stored.drain(..) {
            let miss = (self.epoch, owner);
            if !self.misses.contains(&miss) {
                self.misses.push(miss);
            }
        }
        self.epoch += 1;
    }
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
        let objects = OBJECTS[0]..OBJECTS[2] + 0x100;
        if size == 64 && objects.contains(&addr) && Value::from_bits(bits).is_heap() {
            self.stored.push(addr & !0xff);
        }
    }

    fn alloc(&mut self, _op: IrOp, _type_addr: u64, count: u16) -> u64 {
        self.collect();
        self.next += 0x100 + 8 * u64::from(count);
        0x10_0000 + self.next
    }

    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        match id.0 {
            0 => {
                self.collect();
                self.store(args[0], Width::W64, args[1]);
                // The helper's own barrier covers its store.
                self.stored.clear();
                0
            }
            1 => args[0].wrapping_add(1),
            id if id == crate::helpers::FEED_FLOAT_SUM.0
                || id == crate::helpers::FEED_INT_SUM.0 =>
            {
                SINK
            }
            _ => {
                self.collect();
                Value::int(42).expect("immediate").to_bits()
            }
        }
    }

    fn step(&mut self, _pc: u32) {}

    fn barrier(&mut self, owner: u64) {
        self.stored.retain(|stored| *stored != owner);
    }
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
    /// A guard that two objects are different (`NE a b`), as the recorder guards inlined
    /// generators.
    Distinct {
        a: usize,
        b: usize,
    },
    /// A store of an object (a heap reference) into a field.
    StoreObj {
        obj: usize,
        field: usize,
        other: usize,
    },
    /// A write barrier, appended only when `barrier_needed` says so in the optimised build.
    Barrier {
        obj: usize,
    },
    /// A typed (guarded) load of a `Value` field: `int` or `obj`.
    LoadTyped {
        obj: usize,
        field: usize,
        kind: usize,
    },
    /// A store of an explicit `BOX` of a typed value (a typed load reads it back unboxed).
    StoreBoxed {
        obj: usize,
        field: usize,
        value: usize,
    },
    /// A guard on an object's class version (`EQ (FLOAD (FLOAD obj hdr.type) type.version)
    /// K32`), as the recorder's attribute paths emit.
    GuardClass {
        obj: usize,
        version: u32,
    },
    /// A storing helper changing an object's class (`__class__` assignment).
    Retype {
        obj: usize,
        ty: usize,
    },
}

/// Two classes; their versions are drawn per run (equal or not) in [`memory`].
const TYPES: [u64; 2] = [0x4000, 0x4100];

fn program(rng: &mut Rng, len: usize) -> Vec<Step> {
    (0..len)
        .map(|_| {
            let obj = rng.below(6) as usize;
            let field = rng.below(2) as usize;
            let value = rng.below(1000) as usize;
            let index = rng.below(6) as usize;
            let other = rng.below(6) as usize;
            match rng.below(17) {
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
                9 => Step::Guard {
                    value,
                    k: rng.below(4) as i64,
                },
                10 => Step::Distinct { a: obj, b: other },
                11 => Step::StoreObj { obj, field, other },
                12 => Step::Barrier { obj },
                13 => Step::LoadTyped {
                    obj,
                    field,
                    kind: other % 2,
                },
                14 => Step::StoreBoxed { obj, field, value },
                15 => Step::GuardClass {
                    obj,
                    version: 7 + (other % 2) as u32,
                },
                _ => Step::Retype { obj, ty: other % 2 },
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
    // Every allocation stays (the last snapshot restores it): DCE removing an unused one would
    // remove a collection point the barrier check counts.
    let mut allocs: Vec<IrRef> = Vec::new();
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
                allocs.push(r);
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
            Step::Distinct { a, b } => {
                let entries = snapshot_entries(&vals);
                buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
                pc += 1;
                buf.emit(IrOp::NE, IrType::NIL.guarded(), objs[a].0, objs[b].0)
                    .expect("room");
            }
            Step::StoreObj { obj, field, other } => {
                let boxed = buf
                    .emit(IrOp::BOX, IrType::VAL, objs[other].0, 0)
                    .expect("room");
                let fref = buf
                    .emit(
                        IrOp::FREF,
                        IrType::PTR,
                        objs[obj].0,
                        VAL_FIELDS[field] as u16,
                    )
                    .expect("room");
                store(&mut buf, IrOp::FSTORE, fref, boxed);
                vals.push(boxed);
            }
            Step::Barrier { obj } => {
                if !optimise || barrier_needed(&buf, objs[obj]) {
                    buf.emit(IrOp::OBAR, IrType::NIL, objs[obj].0, 0)
                        .expect("room");
                }
            }
            Step::LoadTyped { obj, field, kind } => {
                let entries = snapshot_entries(&vals);
                buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
                pc += 1;
                let t = [IrType::INT, IrType::OBJ][kind];
                let r = load(
                    &mut buf,
                    IrOp::FLOAD,
                    t.guarded(),
                    objs[obj],
                    VAL_FIELDS[field] as u16,
                );
                vals.push(r);
            }
            Step::StoreBoxed { obj, field, value } => {
                let v = vals[value % vals.len()];
                let boxed = if buf.ty(v).base() == IrType::VAL {
                    v
                } else {
                    buf.emit(IrOp::BOX, IrType::VAL, v.0, 0).expect("room")
                };
                let fref = buf
                    .emit(
                        IrOp::FREF,
                        IrType::PTR,
                        objs[obj].0,
                        VAL_FIELDS[field] as u16,
                    )
                    .expect("room");
                store(&mut buf, IrOp::FSTORE, fref, boxed);
            }
            Step::GuardClass { obj, version } => {
                let entries = snapshot_entries(&vals);
                buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
                pc += 1;
                let ty = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::PTR,
                    objs[obj],
                    Field::HdrType as u16,
                );
                let tag = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::U32,
                    ty,
                    Field::TypeVersion as u16,
                );
                let k = buf.k32(IrType::U32, version).expect("room");
                buf.emit(IrOp::EQ, IrType::NIL.guarded(), tag.0, k.0)
                    .expect("room");
            }
            Step::Retype { obj, ty } => {
                let ptr = buf.kptr(OBJECTS[obj % 3]).expect("room");
                let class = buf.kptr(TYPES[ty]).expect("room");
                let carg = buf
                    .emit(IrOp::CARG, IrType::NIL, ptr.0, class.0)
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
        }
    }
    let mut entries = snapshot_entries(&vals);
    entries.extend(
        allocs
            .iter()
            .take(24)
            .enumerate()
            .map(|(index, r)| SnapEntry::new(40 + index as u32, *r, 0)),
    );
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
    for (index, ty) in TYPES.into_iter().enumerate() {
        let version = if index == 0 { 7 } else { 7 + rng.below(2) };
        env.store(
            ty + u64::from(Field::TypeVersion.offset()),
            Width::W32,
            version,
        );
    }
    for addr in OBJECTS {
        env.store(addr, Width::W64, TYPES[rng.below(2) as usize]);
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
    let count = |buf: &IrBuf, op: IrOp| buf.inst_refs().filter(|&r| buf.op(r) == op).count();
    let mut dropped_barriers = 0;
    for _ in 0..400 {
        let steps = program(&mut rng, 40);
        let plain = build(&steps, false);
        let optimised = build(&steps, true);
        dropped_barriers += count(&plain, IrOp::OBAR) - count(&optimised, IrOp::OBAR);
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
        // The exit or the trace end is a collection point; a barrier the optimiser dropped
        // must not leave a store uncovered that the plain trace covered.
        a.collect();
        b.collect();
        assert!(
            b.misses.iter().all(|miss| a.misses.contains(miss)),
            "{steps:?}"
        );
    }
    // The barrier rule fired (the comparison above checked something).
    assert!(
        dropped_barriers > 100,
        "{dropped_barriers} barriers dropped"
    );
}

// ── differential test of raw memory regions ────────────────────────────────────────────

/// One abstract operation of a random raw-memory program: frame words (`BASE` plus a
/// constant), the summing sink's words (`FEED_FLOAT_SUM` plus a constant), raw addresses of
/// unknown region (constants into the frame, the sink and an object, a loaded pointer to the
/// sink) and heap fields.
#[derive(Clone, Copy, Debug)]
enum RawStep {
    /// An 8-byte `XLOAD` of address `at`.
    Load { at: usize },
    /// A 4-byte `XLOAD` of narrow address `at` (overlapping half of a word).
    LoadNarrow { at: usize },
    /// An `XSTORE` of an 8-byte value.
    Store { at: usize, value: usize },
    /// An `XSTORE` of a 4-byte value.
    StoreNarrow { at: usize, value: usize },
    /// `FLOAD obj seqit.index`.
    LoadField { obj: usize },
    /// `FSTORE obj seqit.index`.
    StoreField { obj: usize, value: usize },
    /// A storing helper writing a word at one of the constant addresses.
    Write { at: usize, value: usize },
    /// A guard on a loaded value.
    Guard { value: usize, k: i64 },
}

/// The word holding the raw programs' pointer of unknown region (it points at [`SINK`]).
const POINTER: u64 = 0x6000;

/// Constant addresses the raw programs use: the sink's words, frame words and an object field.
const RAW_CONSTANTS: [u64; 5] = [SINK, SINK + 8, 0x8000 - 16, 0x8000, OBJECTS[0] + 24];

fn raw_program(rng: &mut Rng, len: usize) -> Vec<RawStep> {
    (0..len)
        .map(|_| {
            let at = rng.below(16) as usize;
            let value = rng.below(1000) as usize;
            let obj = rng.below(6) as usize;
            match rng.below(9) {
                0 | 1 => RawStep::Load { at },
                2 => RawStep::LoadNarrow { at },
                3 | 4 => RawStep::Store { at, value },
                5 => RawStep::StoreNarrow { at, value },
                6 => {
                    if rng.below(2) == 0 {
                        RawStep::LoadField { obj }
                    } else {
                        RawStep::StoreField { obj, value }
                    }
                }
                7 => RawStep::Write { at, value },
                _ => RawStep::Guard {
                    value,
                    k: rng.below(4) as i64,
                },
            }
        })
        .collect()
}

/// Builds `steps` into IR, through the optimiser (and DCE) when `optimise`.
fn build_raw(steps: &[RawStep], optimise: bool) -> IrBuf {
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
    // A raw pointer of unknown region (loaded from memory; it points at the sink).
    let cell = buf.kptr(POINTER).expect("room");
    let unknown = buf.emit(IrOp::XLOAD, IrType::PTR, cell.0, 3).expect("room");
    let generator = buf.emit(IrOp::SLOAD, IrType::VAL, 0, 0).expect("room");
    let sum = buf
        .emit(
            IrOp::CALLN,
            IrType::PTR,
            generator.0,
            crate::helpers::FEED_FLOAT_SUM.0,
        )
        .expect("room");
    let add = |buf: &mut IrBuf, base: IrRef, k: i64| {
        let k = buf.ki64(k).expect("room");
        buf.emit(IrOp::ADD, IrType::PTR, base.0, k.0).expect("room")
    };
    // Eight-byte addresses: sink words (one of them twice, through two `ADD`s), frame words,
    // and addresses of unknown region.
    let mut wide = vec![
        sum,
        add(&mut buf, sum, 8),
        add(&mut buf, sum, 8),
        add(&mut buf, IrRef::BASE, -16),
        add(&mut buf, IrRef::BASE, -8),
        IrRef::BASE,
        add(&mut buf, IrRef::BASE, 8),
        unknown,
        add(&mut buf, unknown, 8),
    ];
    for addr in RAW_CONSTANTS {
        wide.push(buf.kptr(addr).expect("room"));
    }
    // Four-byte addresses overlapping half of a word of each region.
    let narrow = [
        add(&mut buf, sum, 4),
        add(&mut buf, IrRef::BASE, -12),
        add(&mut buf, unknown, 4),
        buf.kptr(SINK + 12).expect("room"),
    ];
    let mut raws: Vec<IrRef> = (0..2).map(|k| buf.ki64(k + 10).expect("room")).collect();
    let mut halves: Vec<IrRef> = (0..2)
        .map(|k| buf.k32(IrType::U32, k + 20).expect("room"))
        .collect();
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
            RawStep::Load { at } => {
                let r = load(&mut buf, IrOp::XLOAD, IrType::I64, wide[at % wide.len()], 3);
                raws.push(r);
            }
            RawStep::LoadNarrow { at } => {
                let r = load(
                    &mut buf,
                    IrOp::XLOAD,
                    IrType::U32,
                    narrow[at % narrow.len()],
                    2,
                );
                halves.push(r);
            }
            RawStep::Store { at, value } => {
                store(
                    &mut buf,
                    IrOp::XSTORE,
                    wide[at % wide.len()],
                    raws[value % raws.len()],
                );
            }
            RawStep::StoreNarrow { at, value } => {
                store(
                    &mut buf,
                    IrOp::XSTORE,
                    narrow[at % narrow.len()],
                    halves[value % halves.len()],
                );
            }
            RawStep::LoadField { obj } => {
                let r = load(
                    &mut buf,
                    IrOp::FLOAD,
                    IrType::I64,
                    objs[obj],
                    Field::SeqItIndex as u16,
                );
                raws.push(r);
            }
            RawStep::StoreField { obj, value } => {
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
            RawStep::Write { at, value } => {
                let ptr = buf
                    .kptr(RAW_CONSTANTS[at % RAW_CONSTANTS.len()])
                    .expect("room");
                let carg = buf
                    .emit(IrOp::CARG, IrType::NIL, ptr.0, raws[value % raws.len()].0)
                    .expect("room");
                buf.emit(IrOp::CALLS, IrType::NIL, carg.0, 0).expect("room");
            }
            RawStep::Guard { value, k } => {
                let entries = snapshot_entries(&raws);
                buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
                pc += 1;
                let k = buf.ki64(k).expect("room");
                buf.emit(
                    IrOp::NE,
                    IrType::NIL.guarded(),
                    raws[value % raws.len()].0,
                    k.0,
                )
                .expect("room");
            }
        }
    }
    let entries = snapshot_entries(&raws);
    buf.snapshot(pc, 64, 0, 0, &entries).expect("room");
    if optimise {
        crate::opt::dce::dce(&mut buf);
    }
    buf
}

#[test]
fn optimised_raw_programs_behave_like_unoptimised_ones() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let config = Config {
        base: 0x8000,
        th: 0xf000,
        max_iterations: 1,
    };
    let loads = |buf: &IrBuf| {
        buf.inst_refs()
            .filter(|&r| matches!(buf.op(r), IrOp::XLOAD | IrOp::FLOAD))
            .count()
    };
    let mut forwarded = 0;
    for _ in 0..400 {
        let steps = raw_program(&mut rng, 40);
        let plain = build_raw(&steps, false);
        let optimised = build_raw(&steps, true);
        forwarded += loads(&plain) - loads(&optimised);
        verify(&plain, None).expect("plain verifies");
        verify(&optimised, None).expect("optimised verifies");
        let mut start = memory(&mut rng);
        start.store(POINTER, Width::W64, SINK);
        for (index, addr) in [SINK, SINK + 8, 0x8000 - 16, 0x8000 - 8, 0x8000 + 8]
            .into_iter()
            .enumerate()
        {
            start.store(addr, Width::W64, rng.below(4) + 16 * index as u64);
        }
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
    // Loads were forwarded across the stores the regions separate.
    assert!(forwarded > 1000, "{forwarded} loads forwarded");
}

#[test]
fn str_bytes_are_their_own_region() {
    // A str's inline bytes (`FREF s str.data` plus a checked byte index, json_encode's
    // character loop) are inside the str after its fixed fields: no other field, inline value,
    // known item array or frame slot; only `str.data` itself is their first byte.
    let mut t = T::new();
    let s = t.slot_obj(0);
    let list = t.slot_obj(1);
    let index = t.ki64(3);
    let data = t.emit(IrOp::FREF, IrType::PTR, s, Field::StrData as u16);
    let byte = t.emit(IrOp::ADD, IrType::PTR, data, index.0);
    let variable = t.emit(IrOp::SLOAD, IrType::I64, IrRef(2), 0);
    let at = t.emit(IrOp::ADD, IrType::PTR, data, variable.0);
    let raw = |ptr| Loc::Raw { ptr, width: 1 };
    let at_field = |obj, field| Loc::Field { obj, field };
    for ptr in [data, byte, at] {
        assert_eq!(
            alias(&t.buf, at_field(list, Field::ListLen), raw(ptr)),
            Alias::No
        );
        assert_eq!(
            alias(&t.buf, at_field(s, Field::StrLength), raw(ptr)),
            Alias::No
        );
        assert_eq!(
            alias(&t.buf, at_field(s, Field::StrData), raw(ptr)),
            Alias::May
        );
    }
    let minus8 = t.ki64(-8);
    let frame_word = t.emit(IrOp::ADD, IrType::PTR, IrRef::BASE, minus8.0);
    assert_eq!(alias(&t.buf, raw(frame_word), raw(at)), Alias::No);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    assert_eq!(alias(&t.buf, raw(items), raw(at)), Alias::May);
    // A list length survives a store into a str's bytes (a fresh string being built).
    let len = t.emit(IrOp::FLOAD, IrType::I64, list, Field::ListLen as u16);
    let zero = t.ki64(0);
    t.store(IrOp::XSTORE, at, zero);
    assert_eq!(t.fload(list, Field::ListLen, IrType::I64), Some(len));
}

#[test]
fn dict_stores_kill_only_dict_memory() {
    // A helper whose stores stay inside dicts (`dict_set`): a range iterator's fields, a list's
    // items and a str's bytes survive it; a dict's fields, a dict's entries, an array of
    // unknown owner and raw memory of unknown region do not.
    let mut t = T::new();
    let it = t.slot_obj(0);
    let list = t.slot_obj(1);
    let dict = t.slot_obj(2);
    let current = t.emit(IrOp::FLOAD, IrType::INT, it, Field::RangeItCurrent as u16);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let k0 = t.ki64(0);
    let item_at = t.emit(IrOp::AREF, IrType::PTR, items, k0.0);
    let item = t.emit(IrOp::ALOAD, IrType::VAL, item_at, 0);
    let used = t.emit(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16);
    let entries = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictEntries as u16);
    let entry_at = t.emit(IrOp::AREF, IrType::PTR, entries, k0.0);
    let entry = t.emit(IrOp::ALOAD, IrType::VAL, entry_at, 0);
    let five = t.kint(5);
    let args = t.emit(IrOp::CARG, IrType::NIL, dict, five.0);
    let args = t.emit(IrOp::CARG, IrType::NIL, args, five.0);
    t.call(IrOp::CALLS, IrType::VAL, args, 4);
    assert_eq!(
        t.load(IrOp::FLOAD, IrType::INT, it, Field::RangeItCurrent as u16),
        Some(current)
    );
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, item_at, 0), Some(item));
    assert_eq!(
        t.load(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16),
        None
    );
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, entry_at, 0), None);
    // A store anywhere kills them all.
    let again = t.emit(IrOp::FLOAD, IrType::INT, it, Field::RangeItCurrent as u16);
    let args = t.emit(IrOp::CARG, IrType::NIL, list, five.0);
    t.call(IrOp::CALLS, IrType::NIL, args, 0);
    assert_ne!(
        t.load(IrOp::FLOAD, IrType::INT, it, Field::RangeItCurrent as u16),
        Some(again)
    );
    let _ = (used, entry);
}

#[test]
fn iterator_steps_kill_only_unnamed_memory() {
    // dict_churn: `dict_iter_next` writes only the iterator's private state, which no field
    // names: the loop frame function's `func.globals` and a dict's fields survive it (no
    // per-iteration namespace guards); an array of unknown owner does not.
    let mut t = T::new();
    let function = t.slot_obj(0);
    let dict = t.slot_obj(1);
    let it = t.slot_obj(2);
    let set = t.slot_obj(3);
    let base = t.emit(IrOp::FLOAD, IrType::PTR, set, Field::SetEntries as u16);
    let globals = t.emit(
        IrOp::FLOAD,
        IrType::VAL,
        function,
        Field::FuncGlobals as u16,
    );
    let used = t.emit(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16);
    let k0 = t.ki64(0);
    let unknown_at = t.emit(IrOp::AREF, IrType::PTR, base, k0.0);
    let unknown = t.emit(IrOp::ALOAD, IrType::VAL, unknown_at, 0);
    let args = t.emit(IrOp::CARG, IrType::NIL, it, k0.0);
    t.call(IrOp::CALLS, IrType::PTR, args, 5);
    assert_eq!(
        t.load(
            IrOp::FLOAD,
            IrType::VAL,
            function,
            Field::FuncGlobals as u16
        ),
        Some(globals)
    );
    assert_eq!(
        t.load(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16),
        Some(used)
    );
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, unknown_at, 0), None);
    let _ = unknown;
}

#[test]
fn table_updates_kill_only_raw_collection_memory() {
    // lru: a Map deletion writes only its table's native payload: a dict's fields and a
    // dict entry survive it (the `next` slot an iterator prototype's lookup reads); the
    // table's live count, read raw off its header, and an array of unknown owner do not.
    let mut t = T::new();
    let dict = t.slot_obj(0);
    let table = t.slot_obj(1);
    let set = t.slot_obj(2);
    let used = t.emit(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16);
    let entries = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictEntries as u16);
    let k1 = t.ki64(1);
    let entry_at = t.emit(IrOp::AREF, IrType::PTR, entries, k1.0);
    let entry = t.emit(IrOp::ALOAD, IrType::VAL, entry_at, 0);
    let header = t.emit(IrOp::FREF, IrType::PTR, table, Field::HdrType as u16);
    let k40 = t.ki64(40);
    let live_at = t.emit(IrOp::ADD, IrType::PTR, header, k40.0);
    let live = t.emit(IrOp::XLOAD, IrType::I64, live_at, 3);
    let base = t.emit(IrOp::FLOAD, IrType::PTR, set, Field::SetEntries as u16);
    let k0 = t.ki64(0);
    let unknown_at = t.emit(IrOp::AREF, IrType::PTR, base, k0.0);
    let _ = t.emit(IrOp::ALOAD, IrType::VAL, unknown_at, 0);
    let args = t.emit(IrOp::CARG, IrType::NIL, table, k0.0);
    t.call(IrOp::CALLS, IrType::NIL, args, 6);
    assert_eq!(t.load(IrOp::FLOAD, IrType::I64, dict, Field::DictUsed as u16), Some(used));
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, entry_at, 0), Some(entry));
    assert_eq!(t.load(IrOp::XLOAD, IrType::I64, live_at, 3), None);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, unknown_at, 0), None);
    let _ = live;
}

/// The table pointer of the detached dict `dict` and the address of entry word `word` of
/// its table, as a global load through a detached holder reads them.
fn detached_entry(t: &mut T, dict: IrRef, word: i64) -> (IrRef, IrRef) {
    let table = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictTable as u16);
    let entries = (objects::dict::Dict::DETACHED_ENTRIES_OFFSET / size_of::<Value>()) as i64;
    let word = t.ki64(entries + word);
    (table, t.emit(IrOp::AREF, IrType::PTR, table, word.0))
}

#[test]
fn a_detached_table_entry_is_dict_memory_of_its_own_kind() {
    // fib exec'd into a dict literal: its globals' entry is read through `dict.table`. Stores
    // into lists, into another dict's embedded entries and into collection tables leave
    // the load; a helper that stores into dicts ends it and the table pointer (a growth
    // replaces the buffer).
    let mut t = T::new();
    let dict = t.slot_obj(0);
    let other = t.slot_obj(1);
    let list = t.slot_obj(2);
    let (table, at) = detached_entry(&mut t, dict, 3);
    let value = t.emit(IrOp::ALOAD, IrType::VAL, at, 0);
    let five = t.kint(5);
    let k3 = t.ki64(3);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let item_at = t.emit(IrOp::AREF, IrType::PTR, items, k3.0);
    t.store(IrOp::ASTORE, item_at, five);
    let embedded = t.emit(IrOp::FLOAD, IrType::PTR, other, Field::DictEntries as u16);
    let embedded_at = t.emit(IrOp::AREF, IrType::PTR, embedded, k3.0);
    t.store(IrOp::ASTORE, embedded_at, five);
    let args = t.emit(IrOp::CARG, IrType::NIL, list, k3.0);
    t.call(IrOp::CALLS, IrType::NIL, args, 6);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), Some(value));
    assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), Some(table));
    let args = t.emit(IrOp::CARG, IrType::NIL, other, five.0);
    let args = t.emit(IrOp::CARG, IrType::NIL, args, five.0);
    t.call(IrOp::CALLS, IrType::VAL, args, 4);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), None);
    assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), None);
}

#[test]
fn stores_through_the_other_names_of_its_word_end_a_table_pointer() {
    // `dict.table` is the word an embedded table keeps `dict.used` in and a compact dict its
    // key owner: a store through either name into a dict that may be the same one must not
    // leave an earlier table pointer in use. A store to another field of that dict does.
    for field in [Field::DictUsed, Field::DictLiteralOwner] {
        let mut t = T::new();
        let dict = t.slot_obj(0);
        let other = t.slot_obj(1);
        let table = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictTable as u16);
        let epoch = t.ki64(7);
        assert_eq!(t.fstore(other, Field::DictMutations, epoch), StoreAction::Emit);
        assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), Some(table));
        let stored = if field == Field::DictUsed { t.ki64(2) } else { t.slot_obj(2) };
        assert_eq!(t.fstore(other, field, stored), StoreAction::Emit);
        assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), None, "{field:?}");
        // The same dict: the stored word is no table pointer to forward either.
        let table = t.emit(IrOp::FLOAD, IrType::PTR, dict, Field::DictTable as u16);
        assert_eq!(t.fstore(dict, field, stored), StoreAction::Emit);
        assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), None, "{field:?}");
        let _ = table;
    }
}

#[test]
fn raw_and_unowned_stores_into_a_table_end_its_entry_loads() {
    // A JavaScript named access follows a detached table by raw loads from the dict's tail
    // word, so its entry stores have no known owner and count words from the first entry,
    // where `dict.table` counts from the table pointer. Such a store into a dict that may
    // be the same ends a load through `dict.table` whatever the two indices are: here the
    // same entry word has different indices, and equal indices name different words. A raw
    // store into the table ends it too, and one to the tail word ends the table pointer.
    let mut t = T::new();
    let dict = t.slot_obj(0);
    let other = t.slot_obj(1);
    let (table, at) = detached_entry(&mut t, dict, 3);
    let value = t.emit(IrOp::ALOAD, IrType::VAL, at, 0);
    let tail = t.emit(IrOp::FREF, IrType::PTR, other, Field::DictLiteralOwner as u16);
    let k0 = t.ki64(0);
    let tail_at = t.emit(IrOp::ADD, IrType::PTR, tail, k0.0);
    let raw_table = t.emit(IrOp::XLOAD, IrType::PTR, tail_at, 3);
    let entries_offset = t.ki64((objects::dict::Dict::ENTRIES_OFFSET - size_of::<objects::dict::Dict>()) as i64);
    let entries_at = t.emit(IrOp::ADD, IrType::PTR, raw_table, entries_offset.0);
    let raw_entries = t.emit(IrOp::XLOAD, IrType::PTR, entries_at, 3);
    let five = t.kint(5);
    let k3 = t.ki64(3);
    let same_word = t.emit(IrOp::AREF, IrType::PTR, raw_entries, k3.0);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), Some(value));
    t.store(IrOp::ASTORE, same_word, five);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), None);
    let value = t.emit(IrOp::ALOAD, IrType::VAL, at, 0);
    let table_index = t.buf.ins(at).op2;
    let same_index = t.emit(IrOp::AREF, IrType::PTR, raw_entries, table_index);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), Some(value));
    t.store(IrOp::ASTORE, same_index, five);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), None);

    assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), Some(table));
    let bits = t.ki64(9);
    t.store(IrOp::XSTORE, tail_at, bits);
    assert_eq!(t.fload(dict, Field::DictTable, IrType::PTR), None);

    let value = t.emit(IrOp::ALOAD, IrType::VAL, at, 0);
    let k96 = t.ki64(96);
    let raw_at = t.emit(IrOp::ADD, IrType::PTR, raw_table, k96.0);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), Some(value));
    t.store(IrOp::XSTORE, raw_at, bits);
    assert_eq!(t.load(IrOp::ALOAD, IrType::VAL, at, 0), None);
}

#[test]
fn latin1_table_strs_have_known_length_unit_and_width() {
    // json_encode: a character of a str iterated one byte at a time is the shared one-unit str
    // of the runtime's Latin-1 table at that byte; its length is 1, its unit the byte, and its
    // width and prefix bits 0 (its ASCII and interned bits vary, so the state is no constant).
    let mut t = T::new();
    let table = 0x7000;
    t.buf.note_char_table(table);
    let s = t.slot_obj(0);
    let data = t.emit(IrOp::FREF, IrType::PTR, s, Field::StrData as u16);
    let k3 = t.ki64(3);
    let at = t.emit(IrOp::ADD, IrType::PTR, data, k3.0);
    let unit = t.emit(IrOp::XLOAD, IrType::U8, at, crate::ir::ops::XLOAD_READONLY);
    let index = t.emit(
        IrOp::CONV,
        IrType::I64,
        unit,
        conv_mode(IrType::U8, IrType::I64),
    );
    let base = t.buf.kptr(table).expect("room");
    let slot = t.emit(IrOp::AREF, IrType::PTR, base, index.0);
    let char_ = t.emit(IrOp::ALOAD, IrType::STR, slot, 0);
    let one = t.ki64(1);
    assert_eq!(t.fload(char_, Field::StrLength, IrType::I64), Some(one));
    assert_eq!(t.fload(char_, Field::StrData, IrType::U8), Some(unit));
    assert_eq!(t.fload(char_, Field::StrState, IrType::U32), None);
    let state = t.emit(IrOp::FLOAD, IrType::U32, char_, Field::StrState as u16);
    let wide = t.emit(
        IrOp::CONV,
        IrType::I64,
        state,
        conv_mode(IrType::U32, IrType::I64),
    );
    let mut opt = crate::opt::Opt::new();
    let mask = t.ki64(6 | 64);
    let zero = t.ki64(0);
    assert_eq!(
        opt.emit(&mut t.buf, IrOp::BAND, IrType::I64, wide.0, mask.0),
        Ok(crate::opt::Folded::Ref(zero))
    );
    // The ASCII bit is not known.
    let ascii = t.ki64(8);
    assert!(!matches!(
        opt.emit(&mut t.buf, IrOp::BAND, IrType::I64, wide.0, ascii.0),
        Ok(crate::opt::Folded::Ref(r)) if r.is_const()
    ));
    // Another table is not this one.
    let other = t.buf.kptr(0x8000).expect("room");
    let slot = t.emit(IrOp::AREF, IrType::PTR, other, index.0);
    let stranger = t.emit(IrOp::ALOAD, IrType::STR, slot, 0);
    assert_eq!(t.fload(stranger, Field::StrLength, IrType::I64), None);
}

#[test]
fn set_tables_are_their_own_region() {
    // nqueens' inline `in` probe reads a set's table raw (`XLOAD (AREF (FLOAD s set.entries)
    // i)`, the stored hash): that is the set's own buffer, no field (a range iterator's
    // `current`, a list's `len`) and no item of a known array; an item through the same
    // table may overlap it.
    let mut t = T::new();
    let set = t.slot_obj(0);
    let it = t.slot_obj(1);
    let list = t.slot_obj(2);
    let entries = t.emit(IrOp::FLOAD, IrType::PTR, set, Field::SetEntries as u16);
    let i = t.emit(IrOp::SLOAD, IrType::I64, IrRef(3), 0);
    let hash_at = t.emit(IrOp::AREF, IrType::PTR, entries, i.0);
    let raw = Loc::Raw {
        ptr: hash_at,
        width: 8,
    };
    let current = Loc::Field {
        obj: it,
        field: Field::RangeItCurrent,
    };
    assert_eq!(alias(&t.buf, current, raw), Alias::No);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let item_at = t.emit(IrOp::AREF, IrType::PTR, items, i.0);
    let item = Loc::Item {
        aref: item_at,
        base: items,
        index: i,
    };
    assert_eq!(alias(&t.buf, item, raw), Alias::No);
    let k1 = t.ki64(1);
    let key_at = t.emit(IrOp::AREF, IrType::PTR, entries, k1.0);
    let key = Loc::Item {
        aref: key_at,
        base: entries,
        index: k1,
    };
    assert_eq!(alias(&t.buf, key, raw), Alias::May);
    // A range iterator's field survives the probe's raw load and its stores defer past it.
    let before = t.emit(IrOp::FLOAD, IrType::INT, it, Field::RangeItCurrent as u16);
    let _ = t.emit(IrOp::XLOAD, IrType::I64, hash_at, 3);
    assert_eq!(
        t.fload(it, Field::RangeItCurrent, IrType::INT),
        Some(before)
    );
}

#[test]
fn readonly_xload_survives_item_and_field_stores() {
    let mut t = T::new();
    let list = t.slot_obj(0);
    let idx = t.ki64(0);
    let items = t.emit(IrOp::FLOAD, IrType::PTR, list, Field::ListItems as u16);
    let slot = t.emit(IrOp::AREF, IrType::PTR, items, idx.0);
    let ptr_addr = t.slot_obj(1);
    let mode = 3 | crate::ir::ops::XLOAD_READONLY;
    let first = t.emit(IrOp::XLOAD, IrType::PTR, ptr_addr, mode);
    let val = t.kint(7);
    t.store(IrOp::ASTORE, slot, val);
    assert_eq!(t.load(IrOp::XLOAD, IrType::PTR, ptr_addr, mode), Some(first));
}
