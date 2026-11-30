//! JS `Map`/`Set` iterators in IR.
//!
//! An iterator is an instance of its class without inline slots whose fields hold its table,
//! its cursor (entry position, sequence number, the table epoch the position is valid in),
//! what it yields and the items it yielded (`JsLeaf::ITERATOR_*`). A trace makes one as a
//! `NEWOBJ` with those fields stored ([`make`]) and steps it through its fields and the
//! table's published entry buffer ([`step`]), so an iterator only the loop's steps see sinks.
//!
//! A step takes the live entry at the cursor while the table's epoch is the cursor's (no
//! compaction, `clear` or dropped newest entry moved the positions since): the entry's words at
//! `entries + position * stride`, the position and sequence number advanced as the
//! interpreter's step leaves them. A hole at the cursor (an entry deleted ahead of it) or an
//! epoch change exits; the interpreter re-finds the position. Past the last entry the
//! iterator ends: its table field becomes `None`.

use abi::Value;
use objects::{Gc, Type};
use vm::js_runtime::{IteratorPick, JsLeaf, TableStep};

use super::access::{self, ki64, kval};
use super::{RecResult, Recorder};
use crate::ir::field::Field;
use crate::ir::ops::{XLOAD_VALUE, conv_mode};
use crate::ir::{IrOp, IrRef, IrType};

/// `XLOAD` width flags of a 64-bit word.
const WORD: u16 = 3;

/// The address of field `field` of the iterator `it`.
fn field(rec: &mut Recorder, it: IrRef, field: u32) -> RecResult<IrRef> {
    rec.emit(IrOp::IREF, IrType::PTR, it.0, field as u16)
}

/// Stores `value` into field `field` of the iterator `it`. Only the table needs the barrier,
/// which [`make`] emits once (`OBAR`); a step stores immediates and `None`.
fn store(rec: &mut Recorder, it: IrRef, at: u32, value: IrRef) -> RecResult<()> {
    let at = field(rec, it, at)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
    Ok(())
}

/// The `ty` word at byte `offset` of the private table object `table`.
fn table_word(rec: &mut Recorder, table: IrRef, offset: i64, ty: IrType) -> RecResult<IrRef> {
    let header = rec.emit(IrOp::FREF, IrType::PTR, table.0, Field::HdrType as u16)?;
    let offset = ki64(rec, offset)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, header.0, offset.0)?;
    rec.emit(IrOp::XLOAD, ty, at.0, WORD)
}

/// The `i64` as an `int`, guarded to fit.
fn int(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    rec.emit(IrOp::CONV, IrType::INT.guarded(), r.0, conv_mode(IrType::I64, IrType::INT))
}

/// Guards that `it` is an iterator of the exact class `class` without inline slots, its
/// fields at `IREF n` (nothing for an iterator the trace made).
pub(super) fn guard_class(rec: &mut Recorder, it: IrRef, class: Gc<Type>) -> RecResult<()> {
    if made(rec, it, class)? {
        return Ok(());
    }
    access::guard_type_is(rec, it, class)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, it.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, 0xff)?;
    let capacity = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, capacity, zero)
}

/// Whether `it` is an iterator of the class `class` this trace made ([`make`]).
fn made(rec: &mut Recorder, it: IrRef, class: Gc<Type>) -> RecResult<bool> {
    let class_ref = rec.kobj(class.value(access::runtime(rec)))?;
    Ok(!it.is_const() && rec.ir().op(it) == IrOp::NEWOBJ && rec.ir().ins(it).op1 == class_ref.0)
}

/// Whether `it` is an iterator of the class `class` this trace made ([`make`]) that no code
/// has seen since, so it has no own properties: the trace only reads and writes its fields
/// and stores it into fresh bindings of the class `binding`.
pub(super) fn unseen(rec: &mut Recorder, it: IrRef, class: Gc<Type>, binding: Gc<Type>) -> RecResult<bool> {
    if !made(rec, it, class)? {
        return Ok(false);
    }
    let binding = rec.kobj(binding.value(access::runtime(rec)))?;
    let ir = rec.ir();
    let fields = u16::try_from(ITER_FIELDS).expect("few fields");
    Ok((it.0 + 1..ir.nins().0).map(IrRef).all(|r| {
        let ins = ir.ins(r);
        if ins.op1 != it.0 && ins.op2 != it.0 {
            return true;
        }
        match ir.op(r) {
            IrOp::IREF => ins.op1 == it.0 && ins.op2 < fields,
            IrOp::OBAR => true,
            // Its binding's source field.
            IrOp::ISTORE => {
                let base = ir.ins(IrRef(ins.op1)).op1;
                ins.op1 != it.0 && ir.op(IrRef(ins.op1)) == IrOp::IREF && ir.op(IrRef(base)) == IrOp::NEWOBJ
                    && ir.ins(IrRef(base)).op1 == binding.0
            }
            _ => false,
        }
    }))
}

/// The number of fields of an iterator.
const ITER_FIELDS: u32 = JsLeaf::ITERATOR_STEPS + 1;

/// A fresh iterator of the class `class` over the guarded private table `table` yielding
/// `pick`, as the interpreter makes one: its cursor at the table's head in its current epoch,
/// no item yielded. The sink pass removes it when only the trace's steps see it.
pub(super) fn make(rec: &mut Recorder, table: IrRef, class: Gc<Type>, pick: IteratorPick) -> RecResult<IrRef> {
    let head = table_word(rec, table, JsLeaf::TABLE_HEAD_OFFSET, IrType::I64)?;
    let head = int(rec, head)?;
    let epoch = table_word(rec, table, JsLeaf::TABLE_EPOCH_OFFSET, IrType::I64)?;
    let epoch = int(rec, epoch)?;
    let class_ref = rec.kobj(class.value(access::runtime(rec)))?;
    let it = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    access::note_instance_shape(rec, class, class_ref);
    let zero = rec.kint(0)?;
    let pick = rec.kint(pick as i64)?;
    for (at, value) in [
        (JsLeaf::ITERATOR_TABLE, table),
        (JsLeaf::ITERATOR_POS, head),
        (JsLeaf::ITERATOR_SEQ, zero),
        (JsLeaf::ITERATOR_EPOCH, epoch),
        (JsLeaf::ITERATOR_PICK, pick),
        (JsLeaf::ITERATOR_STEPS, zero),
    ] {
        store(rec, it, at, value)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, it.0, 0)?;
    Ok(it)
}

/// The words an item step of an iterator loaded, all its guards emitted, before
/// [`Taken::commit`] stores its advanced cursor.
pub(super) struct Taken {
    /// The entry's key.
    pub key: IrRef,
    /// The entry's value, when the step loads it.
    pub value: Option<IrRef>,
    it: IrRef,
    next_pos: IrRef,
    next_seq: IrRef,
    next_steps: IrRef,
}

impl Taken {
    /// Stores the cursor and count the step leaves: past the entry, as the interpreter's step.
    pub(super) fn commit(self, rec: &mut Recorder) -> RecResult<()> {
        store(rec, self.it, JsLeaf::ITERATOR_POS, self.next_pos)?;
        store(rec, self.it, JsLeaf::ITERATOR_SEQ, self.next_seq)?;
        store(rec, self.it, JsLeaf::ITERATOR_STEPS, self.next_steps)
    }
}

/// One step of the iterator `it` (its class guarded by [`guard_class`]) that the recording saw
/// do `step` yielding `pick` (`JsLeaf::iterator_step`), all guards before its stores: the
/// key, the value, or a fresh `[key, value]` row; `None` when it is done or ends now.
pub(super) fn step(rec: &mut Recorder, it: IrRef, pick: IteratorPick, step: TableStep) -> RecResult<Option<IrRef>> {
    let Some(taken) = take(rec, it, step, pick != IteratorPick::Keys)? else {
        return Ok(None);
    };
    let item = match (pick, taken.value) {
        (IteratorPick::Values, Some(value)) => value,
        (IteratorPick::Entries, Some(value)) => {
            // The row's allocation precedes the step's stores (jit-ir.md §6.2).
            let row = rec.emit(IrOp::NEWLIST, IrType::LIST.guarded(), 2, 0)?;
            let items = rec.emit(IrOp::FLOAD, IrType::PTR, row.0, Field::ListItems as u16)?;
            for (index, word) in (0_i64..).zip([taken.key, value]) {
                let index = ki64(rec, index)?;
                let at = access::aref(rec, items, index)?;
                rec.emit(IrOp::ASTORE, IrType::NIL, at.0, word.0)?;
            }
            row
        }
        _ => taken.key,
    };
    taken.commit(rec)?;
    Ok(Some(item))
}

/// The guards and loads of one step of the iterator `it` (its class guarded) that the
/// recording saw do `step`, with the entry's value when `values`: the loaded entry, its
/// cursor not yet stored; `None` when it is done or ends now (an end stores `None` to its
/// table field, as the interpreter's).
pub(super) fn take(rec: &mut Recorder, it: IrRef, step: TableStep, values: bool) -> RecResult<Option<Taken>> {
    let table_at = field(rec, it, JsLeaf::ITERATOR_TABLE)?;
    if step == TableStep::Done {
        let table = rec.emit(IrOp::ILOAD, IrType::VAL, table_at.0, 0)?;
        let none = kval(rec, Value::NONE)?;
        rec.guard(IrOp::EQ, table, none)?;
        return Ok(None);
    }
    // Only an iterator's own steps and allocation write its table field: a table, or `None`.
    let table = rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), table_at.0, 0)?;
    let epoch_at = field(rec, it, JsLeaf::ITERATOR_EPOCH)?;
    let epoch = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), epoch_at.0, 0)?;
    let epoch = access::widen(rec, epoch)?;
    let live = table_word(rec, table, JsLeaf::TABLE_EPOCH_OFFSET, IrType::I64)?;
    rec.guard(IrOp::EQ, epoch, live)?;
    let pos_at = field(rec, it, JsLeaf::ITERATOR_POS)?;
    let position = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), pos_at.0, 0)?;
    let pos = access::widen(rec, position)?;
    let count = table_word(rec, table, JsLeaf::TABLE_COUNT_OFFSET, IrType::I64)?;
    if step == TableStep::End {
        rec.guard(IrOp::ULE, count, pos)?;
        let none = kval(rec, Value::NONE)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, table_at.0, none.0)?;
        return Ok(None);
    }
    rec.guard(IrOp::ABC, count, pos)?;
    let [stride, key_offset, value_offset, _] = JsLeaf::ITERATOR_ENTRY_LAYOUT;
    let entries = table_word(rec, table, JsLeaf::TABLE_ENTRIES_OFFSET, IrType::PTR)?;
    let stride = ki64(rec, stride)?;
    let offset = rec.emit(IrOp::MUL, IrType::I64, pos.0, stride.0)?;
    let entry = rec.emit(IrOp::ADD, IrType::PTR, entries.0, offset.0)?;
    let word = |rec: &mut Recorder, offset: i64, ty: IrType, flags: u16| -> RecResult<IrRef> {
        let offset = ki64(rec, offset)?;
        let at = rec.emit(IrOp::ADD, IrType::PTR, entry.0, offset.0)?;
        rec.emit(IrOp::XLOAD, ty, at.0, flags)
    };
    // A deleted entry ahead of the cursor is a hole: the interpreter's step finds the next one.
    let key = word(rec, key_offset, IrType::VAL, XLOAD_VALUE | WORD)?;
    let hole = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, key, hole)?;
    let value = if values { Some(word(rec, value_offset, IrType::VAL, XLOAD_VALUE | WORD)?) } else { None };
    let seq = word(rec, JsLeaf::ITERATOR_ENTRY_SEQ, IrType::I64, WORD)?;
    let one = ki64(rec, 1)?;
    let next_seq = rec.emit(IrOp::ADD, IrType::I64, seq.0, one.0)?;
    let next_seq = int(rec, next_seq)?;
    let one = rec.kint(1)?;
    let next_pos = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), position.0, one.0)?;
    let steps_at = field(rec, it, JsLeaf::ITERATOR_STEPS)?;
    let steps = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), steps_at.0, 0)?;
    let next_steps = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), steps.0, one.0)?;
    Ok(Some(Taken { key, value, it, next_pos, next_seq, next_steps }))
}
