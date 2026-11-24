//! Recording of `for` iteration (jit-ir.md §3.5): `ITER_NEXT_RANGE` over a range iterator
//! whose state stays immediate, `ITER_NEXT_LIST`/`ITER_NEXT_TUPLE` over exact sequence
//! iterators, `ITER_NEXT_STR` over an exact str iterator walking a one-byte str (the unit
//! indexes the shared one-character strs), `ITER_NEXT_NATIVE` of an exact
//! `enumerate`/`zip` over such leaf iterators and of an exact `list_reverseiterator` (its
//! index counting down; its end left to the interpreter), as field loads, guards and stores
//! on the iterator objects.
//!
//! Only the taken path is recorded (an item arrives and the loop body runs): a guard that
//! fails on exhaustion exits to the interpreter, which re-executes the `ITER_NEXT` and leaves
//! the loop. Every guard of an instruction comes before its first store, so an exit leaves
//! every iterator as it was (a `zip` whose second source runs dry has not advanced the
//! first). The control flow itself (the jump back to the body, which closes the loop) is the
//! recorder core's (`Pending::IterNext`).
//!
//! An `enumerate`/`zip` row goes, as the interpreter's row writer does, straight into the
//! loop body's `UNPACK` targets when the interpreter fuses the two ([`fused_row`]; the loop
//! is then anchored after its `UNPACK` header, jit.md §7); otherwise into a `NEWTUPLE` (the
//! sink pass removes it when it does not escape). Other leaf-sourced rows use the
//! `iter_next_leaf` helper. A JS `Map`/`Set` iterator steps through the
//! `js_table_iter_entry` helper and loads the entry's words ([`js_collection_next`]).
//! `GET_ITER` runs once before the loop and goes through `CALLG`; generators abort, other
//! native iterators go through `CALLG`.

use abi::{Kind, Op, Value};
use objects::dict::{self, DictIter};
use objects::range::{self, RangeIter};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, Rt, Type, TypeFlags};
use vm::generator::{AnyGen, GenKind, GenState};
use vm::js_runtime::{self, IteratorPick, JsLeaf};

use super::access::{
    aref, as_wide, byte_at, bytes_len, gen_frame_guards, guard_type_is, heap_ref, k32, ki64, kptr,
    kval, latin1_item_at, runtime, value_ref,
};
use super::{
    Abort, AboveResult, FreshKind, Insn, IterCallKind, Pending, RecResult, Recorder, generic,
};
use crate::helpers::{self, ir_ok};
use crate::helpers::natives;
use crate::ir::ops::{NEWITER_RANGE, XLOAD_VALUE, XLOAD_WIDTH};
use crate::ir::{Field, IrOp, IrRef, IrType};

/// `GET_ITER A, D`: `iter(x)` of an exact list or tuple is a fresh iterator
/// ([`new_seq_iter`]); of an exact str or dict (its kind guarded by the typed read), dict view
/// or range (its exact type guarded) the `new_iter` helper (no Python); a builtin iterator,
/// exact `enumerate`, `zip` and generators included, is itself (its exact type guarded, which
/// a fresh `enumerate` folds away); anything else through `CALLG`.
pub(super) fn get_iter(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if rec.code().has_flags(compiler::CodeFlags::JS) {
        return generic::callg(rec, insn);
    }
    let source = insn.d as usize;
    let value = rec.value(source);
    let rt = runtime(rec);
    // A builtin iterator is its own iterator (`__iter__` returns self): its exact type guarded.
    let iterator_itself = [
        BuiltinType::ListIterator,
        BuiltinType::ListReverseIterator,
        BuiltinType::TupleIterator,
        BuiltinType::RangeIterator,
        BuiltinType::StrIterator,
        BuiltinType::StrAsciiIterator,
        BuiltinType::BytesIterator,
        BuiltinType::ByteArrayIterator,
        BuiltinType::DictKeyIterator,
        BuiltinType::DictValueIterator,
        BuiltinType::DictItemIterator,
        BuiltinType::SetIterator,
        BuiltinType::Generator,
    ]
    .into_iter()
    .any(|ty| rt.is_exact(value, ty));
    // So is an exact `enumerate` or `zip` (the builtin instance types with a row writer).
    let class = rt.type_of(value);
    let row_writer = objects::family_of(value) == Some(abi::ObjKind::Instance)
        && !class.has_flags(TypeFlags::HEAP_TYPE)
        && class.iternext_into.get().is_some();
    if (iterator_itself || row_writer)
        && let Some(object) = heap_ref(rec, source)?
    {
        guard_type_is(rec, object, rt.type_of(value))?;
        rec.set(insn.a, object);
        return Ok(());
    }
    // The range the call right before made, dead after this: its iterator is made from the
    // ints without it (`range_iter`); a refusal exits before the call, which runs again.
    if rt.is_exact(value, BuiltinType::Range)
        && let Some(range) = rec.peek(source)
        && let Some(FreshKind::Range {
            callee,
            first,
            count,
        }) = rec.take_fresh(range, insn.next, Some(insn.a))
    {
        let iterator = rec.fuse_previous(|rec| range_iter(rec, callee, first, count))?;
        rec.set(insn.a, iterator);
        return Ok(());
    }
    let typed_by_class = [
        BuiltinType::DictKeys,
        BuiltinType::DictValues,
        BuiltinType::DictItems,
        BuiltinType::Range,
    ]
    .into_iter()
    .any(|ty| rt.is_exact(value, ty));
    let object = if typed_by_class || objects::bytes::exact_type(rt, value).is_some() {
        let Some(object) = heap_ref(rec, source)? else {
            return generic::callg(rec, insn);
        };
        guard_type_is(rec, object, rt.type_of(value))?;
        object
    } else if matches!(value.kind(), Kind::List | Kind::Tuple) {
        let sequence = rec.get(source)?;
        let iterator = new_seq_iter(rec, sequence, value.kind() == Kind::Tuple)?;
        rec.set(insn.a, iterator);
        return Ok(());
    } else if matches!(value.kind(), Kind::Str | Kind::Dict) {
        rec.get(source)?
    } else {
        return generic::callg(rec, insn);
    };
    let iterator = new_iter(rec, object)?;
    rec.set(insn.a, iterator);
    Ok(())
}

/// `iter(range(…))` of the immediate ints in registers `first..first + count` (inside
/// [`Recorder::fuse_previous`]): the callee in register `callee` guarded to be `range` (the
/// rollback dropped the call's own guard), then the `range_iter` helper, its refusal guarded.
fn range_iter(rec: &mut Recorder, callee: usize, first: usize, count: u8) -> RecResult<IrRef> {
    let range = runtime(rec).ty(BuiltinType::Range).value(runtime(rec));
    let callee_ref = value_ref(rec, callee)?;
    super::calls::guard_identity(rec, callee_ref, range)?;
    let mut parts = [IrRef::NONE_OPERAND; 3];
    for (part, slot) in parts.iter_mut().zip(first..first + usize::from(count)) {
        *part = rec.get(slot)?;
    }
    let zero = ir_ok(rec.ir().kint(0))?;
    let one = ir_ok(rec.ir().kint(1))?;
    let [start, stop, step] = match count {
        1 => [zero, parts[0], one],
        2 => [parts[0], parts[1], one],
        _ => parts,
    };
    if count <= 2 && rec.ty(start) == IrType::INT && rec.ty(stop) == IrType::INT {
        return virtual_range_iter(rec, start, stop);
    }
    let iterator = helpers::call(rec, helpers::RANGE_ITER, &[start, stop, step])?;
    rec.guard_accepted(iterator)?;
    Ok(iterator)
}

/// `iter(range(start, stop))` of immediate ints as a fresh `range_iterator` the sink pass can
/// remove (`NEWITER` of kind [`NEWITER_RANGE`], ADR 0161): made with step 1, its current
/// value `start` and its remaining count `max(stop - start, 0)` are stores the steps of the
/// loop over it forward from, so a loop the trace unrolls leaves no iterator behind. A
/// difference beyond the immediate range exits before the call (the interpreter makes the
/// iterator).
fn virtual_range_iter(rec: &mut Recorder, start: IrRef, stop: IrRef) -> RecResult<IrRef> {
    let int = IrType::INT.guarded();
    let span = rec.emit(IrOp::SUBOV, int, stop.0, start.0)?;
    let zero = ir_ok(rec.ir().kint(0))?;
    let remaining = rec.emit(IrOp::MAX, IrType::INT, span.0, zero.0)?;
    let rt = runtime(rec);
    let ty = rt.ty(BuiltinType::RangeIterator).value(rt);
    let ty = rec.kobj(ty)?;
    let iterator = rec.emit(IrOp::NEWITER, IrType::OBJ.guarded(), ty.0, NEWITER_RANGE)?;
    store(rec, iterator, Field::RangeItCurrent, start)?;
    store(rec, iterator, Field::RangeItRemaining, remaining)?;
    Ok(iterator)
}

/// A fresh exact iterator (`NEWITER`) over the exact list or tuple `sequence` (a typed ref)
/// at index 0, as `iter()` makes it: sunk when nothing but the loop over it sees it.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn new_seq_iter(rec: &mut Recorder, sequence: IrRef, tuple: bool) -> RecResult<IrRef> {
    // The optimiser forwards a fresh iterator's `hdr.type` to its class (`opt::mem`).
    let made = if tuple {
        BuiltinType::TupleIterator
    } else {
        BuiltinType::ListIterator
    };
    let class = runtime(rec).ty(made).header_ptr().as_ptr() as u64;
    rec.ir().note_iter_class(u16::from(tuple), class);
    rec.emit(
        IrOp::NEWITER,
        IrType::OBJ.guarded(),
        sequence.0,
        u16::from(tuple),
    )
}

/// [`guard_type_is`] for an iterator `it`, which needs no guard when this trace made it with
/// `NEWITER` of type `ty` (an exact list iterator for kind 0, a tuple iterator for kind 1, a
/// range iterator for kind 2).
fn guard_iterator_type(rec: &mut Recorder, it: IrRef, ty: Gc<Type>) -> RecResult<()> {
    if !it.is_const() && rec.ir().op(it) == IrOp::NEWITER {
        let made = match rec.ir().ins(it).op2 {
            0 => BuiltinType::ListIterator,
            NEWITER_RANGE => BuiltinType::RangeIterator,
            _ => BuiltinType::TupleIterator,
        };
        if runtime(rec).ty(made) == ty {
            return Ok(());
        }
    }
    guard_type_is(rec, it, ty)
}

/// The `new_iter` helper on `object` (its kind guarded) and the guard that it did not fail:
/// a failure exits to the instruction, which the interpreter re-executes.
pub(super) fn new_iter(rec: &mut Recorder, object: IrRef) -> RecResult<IrRef> {
    let iterator = helpers::call(rec, helpers::NEW_ITER, &[object])?;
    rec.guard_accepted(iterator)?;
    Ok(iterator)
}

/// `ITER_NEXT A, B, C + J`: the item of the iterator in B to A, by the iterator found.
pub(super) fn iter_next(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let iterator = rec.value(insn.b);
    let rt = runtime(rec);
    if matches!(insn.form, Op::ITER_NEXT | Op::ITER_NEXT_NATIVE) {
        if super::js::control::iter_next(rec, insn)? || js_collection_next(rec, insn)? {
            return Ok(());
        }
        if js_runtime::for_in_key_available(rt, iterator) {
            let it = value_ref(rec, insn.b)?;
            let key = helpers::call(rec, helpers::members::JS_FOR_IN_KEY, &[it])?;
            let missing = kval(rec, Value::MISSING)?;
            rec.guard(IrOp::NE, key, missing)?;
            rec.set(insn.a, key);
            return Ok(());
        }
        if js_runtime::for_in_end(rt, iterator).is_some() {
            let it = value_ref(rec, insn.b)?;
            let end = helpers::call(rec, helpers::members::JS_FOR_IN_END, &[it])?;
            let one = ki64(rec, 1)?;
            rec.guard(IrOp::EQ, end, one)?;
            rec.pending = Pending::IterEnd;
            return Ok(());
        }
        let ty = rt.type_of(iterator);
        let source = match ty.builtin.get() {
            Some(BuiltinType::BytesIterator) => Some(BuiltinType::Bytes),
            Some(BuiltinType::ByteArrayIterator) => Some(BuiltinType::ByteArray),
            _ => None,
        };
        if let Some(source) = source {
            return bytes_next(rec, insn, ty, source);
        }
        if ty.iternext_fast.get().is_some() {
            // A side entry here may be a declined fast step (e.g. a buffer refill).
            // Run the full step instead of installing another identical refusal guard.
            if rec.side && rec.count <= 1 {
                return generic::callg(rec, insn);
            }
            let it = value_ref(rec, insn.b)?;
            let item = helpers::call(rec, helpers::NEXT_FAST, &[it])?;
            let missing = kval(rec, Value::MISSING)?;
            rec.guard(IrOp::NE, item, missing)?;
            rec.set(insn.a, item);
            return Ok(());
        }
    }
    match insn.form {
        Op::ITER_NEXT_RANGE | Op::ITER_NEXT_LIST | Op::ITER_NEXT_TUPLE => {
            if let Some(end) = exhausted_of(rt, iterator) {
                return exhausted(rec, insn, end);
            }
            match leaf_of(rt, iterator) {
                Some(leaf) => single_next(rec, insn, leaf),
                None => generic::callg(rec, insn),
            }
        }
        Op::ITER_NEXT_NATIVE => {
            if let Some(call) = vm::dunder::iter_call(super::coro::recording_vm(rec), iterator) {
                return iter_call_next(rec, insn, iterator, call);
            }
            if let Some(row) = row_of(rt, iterator) {
                match row_end(rt, iterator, &row) {
                    RowEnd::Ends(index, end) => {
                        row_exhausted(rec, insn, &row, rt.type_of(iterator), (index, end))
                    }
                    RowEnd::Continues => row_next_inline(rec, insn, &row, rt.type_of(iterator)),
                    // A strict zip's end checks the other sources (and may raise).
                    RowEnd::Other => generic::callg(rec, insn),
                }
            } else if helpers::is_leaf_row_iterator(rt, iterator) && fused_row(rec, insn).is_none()
            {
                row_next(rec, insn, iterator)
            } else if let Some(leaf) = leaf_of(rt, iterator).or_else(|| rev_leaf_of(rt, iterator)) {
                single_next(rec, insn, leaf)
            } else if is_container_iterator(rt, iterator) {
                container_next(rec, insn, iterator)
            } else {
                generic::callg(rec, insn)
            }
        }
        Op::ITER_NEXT_GEN => gen_next(rec, insn, iterator),
        Op::ITER_NEXT_STR if is_str_iterator(rt, iterator) => str_next(rec, insn, iterator),
        // An unquickened (or generic again) site: the iterator found decides, as the
        // quickened forms do; the generic handler never fuses a row, so rows go through
        // `CALLG`.
        Op::ITER_NEXT => {
            if let Some(end) = exhausted_of(rt, iterator) {
                exhausted(rec, insn, end)
            } else if let Some(leaf) = leaf_of(rt, iterator).or_else(|| rev_leaf_of(rt, iterator)) {
                single_next(rec, insn, leaf)
            } else if is_container_iterator(rt, iterator) {
                container_next(rec, insn, iterator)
            } else if is_str_iterator(rt, iterator) {
                str_next(rec, insn, iterator)
            } else {
                generic::callg(rec, insn)
            }
        }
        _ => generic::callg(rec, insn),
    }
}

/// `ITER_NEXT` over a JS `Map`/`Set` iterator whose step takes an entry now
/// ([`JsLeaf::iterator_plan`]): its exact class guarded, for `entries` the `NEWLIST` row
/// first (the allocation precedes the step's store, jit-ir.md §6.2; sunk unless it escapes),
/// then the `js_table_iter_entry` helper, its address guarded nonzero (the end, a hole, a
/// table that moved its entries or another pick exit to the re-executed instruction, nothing
/// moved), and the entry's words loaded right after it (nothing runs in between): the key,
/// the value or the `[key, value]` row to A. `Ok(false)` with nothing emitted otherwise.
fn js_collection_next(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let observed = rec.value(insn.b);
    let rt = runtime(rec);
    // A `for … of` loop steps a `Map`/`Set` iterator through a native binding state.
    let binding = js_runtime::native_binding(rt, observed);
    let iterator = binding.map_or(observed, |(_, source)| source);
    let Some((class, pick)) = JsLeaf::iterator_plan(rt, iterator) else {
        return Ok(false);
    };
    let Some(state) = heap_ref(rec, insn.b)? else {
        return Ok(false);
    };
    let it = match binding {
        Some((binding_class, _)) => binding_source(rec, state, binding_class)?,
        None => state,
    };
    guard_type_is(rec, it, class)?;
    let row = match pick {
        IteratorPick::Entries => Some(rec.emit(IrOp::NEWLIST, IrType::LIST.guarded(), 2, 0)?),
        IteratorPick::Keys | IteratorPick::Values => None,
    };
    let mode = ki64(rec, pick as i64)?;
    let entry = helpers::call(rec, natives::JS_TABLE_ITER_ENTRY, &[it, mode])?;
    let declined = kptr(rec, 0)?;
    rec.guard(IrOp::NE, entry, declined)?;
    let [_, key_offset, value_offset, _] = JsLeaf::ITERATOR_ENTRY_LAYOUT;
    let mut word = |offset| -> RecResult<IrRef> {
        let offset = ki64(rec, offset)?;
        let at = rec.emit(IrOp::ADD, IrType::PTR, entry.0, offset.0)?;
        rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)
    };
    let item = match (pick, row) {
        (IteratorPick::Keys, _) => word(key_offset)?,
        (IteratorPick::Values, _) => word(value_offset)?,
        (IteratorPick::Entries, row) => {
            let row = row.expect("an entries step allocates its row");
            let words = [word(key_offset)?, word(value_offset)?];
            let items = rec.emit(IrOp::FLOAD, IrType::PTR, row.0, Field::ListItems as u16)?;
            for (index, value) in (0_i64..).zip(words) {
                let index = ki64(rec, index)?;
                let at = aref(rec, items, index)?;
                rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
            }
            row
        }
    };
    rec.set(insn.a, item);
    Ok(true)
}

/// The iterator a native binding state `state` (of the exact class `class`, its fields
/// inline) steps: the class and the inline layout guarded, its kind guarded native, its
/// source loaded.
fn binding_source(rec: &mut Recorder, state: IrRef, class: Gc<Type>) -> RecResult<IrRef> {
    guard_type_is(rec, state, class)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, state.0, Field::HdrAux as u16)?;
    let mask = k32(rec, 0xff)?;
    let capacity = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = k32(rec, 0)?;
    rec.guard(IrOp::EQ, capacity, zero)?;
    let kind_at = rec.emit(IrOp::IREF, IrType::PTR, state.0, js_runtime::BINDING_KIND as u16)?;
    let kind = rec.emit(IrOp::ILOAD, IrType::VAL, kind_at.0, 0)?;
    let native = kval(rec, Value::int(js_runtime::BINDING_NATIVE).expect("small"))?;
    rec.guard(IrOp::EQ, kind, native)?;
    let source_at = rec.emit(IrOp::IREF, IrType::PTR, state.0, js_runtime::BINDING_SOURCE as u16)?;
    rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), source_at.0, 0)
}

fn bytes_next(
    rec: &mut Recorder,
    insn: &Insn,
    ty: Gc<Type>,
    source_type: BuiltinType,
) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    guard_type_is(rec, it, ty)?;
    // An exact byte iterator stores its native byte source (any subtype) until exhaustion.
    let sequence = rec.emit(
        IrOp::FLOAD,
        IrType::OBJ.guarded(),
        it.0,
        Field::SeqItSequence as u16,
    )?;
    let index = rec.emit(IrOp::FLOAD, IrType::I64, it.0, Field::SeqItIndex as u16)?;
    let len = bytes_len(rec, sequence, source_type)?;
    rec.guard(IrOp::ABC, len, index)?;
    let item = byte_at(rec, sequence, source_type, index)?;
    let one = ki64(rec, 1)?;
    let next = rec.emit(IrOp::ADD, IrType::I64, index.0, one.0)?;
    store(rec, it, Field::SeqItIndex, next)?;
    rec.set(insn.a, item);
    Ok(())
}

/// The generator `value` when the instruction being recorded may inline its body: an exact
/// generator, suspended or created and not started, without a `gi_frame` object, and room
/// for a generator frame.
pub(super) fn inlinable_generator(rec: &Recorder, value: Value) -> Option<AnyGen> {
    let room = rec.can_push_gen();
    AnyGen::downcast(value).filter(|object| {
        room && matches!(object.kind(), GenKind::Generator | GenKind::Coroutine)
            && runtime(rec).is_exact(value, object.kind().builtin())
            && matches!(object.state(), GenState::Suspended | GenState::Created)
            && object.frame().is_none()
    })
}

/// `ITER_NEXT_GEN`: the body of a suspended exact generator (no `gi_frame` object) inlined
/// from its resume point (the guards of [`super::access::gen_frame_guards`], then the
/// recorder core's generator frame, whose `YIELD` writes A); anything else, or no room for a
/// generator frame, ends the recording (resuming it would be a nested activation).
fn gen_next(rec: &mut Recorder, insn: &Insn, iterator: Value) -> RecResult<()> {
    let Some(object) = inlinable_generator(rec, iterator) else {
        return Err(Abort("call into Python: generator step"));
    };
    let Some(g) = heap_ref(rec, insn.b)? else {
        return Err(Abort("call into Python: generator step"));
    };
    let (code, pc) = (object.func().code(), object.pc());
    gen_frame_guards(rec, g, code, pc, object.state())?;
    rec.push_gen_frame(g, iterator)
}

/// `SEND A, B, C + J` of `yield from` with `None` sent (guarded in C, read from the slot map).
///
/// Over an exact list or tuple iterator (the interpreter's `exact_sequence_next` step, no
/// Python): an item (the leaf step) to A, control falling through to the delegated `YIELD`;
/// exhausted (its guards and release), `None` to A and the jump (`Pending::IterNext`). Over
/// a suspended (or created) exact generator without a `gi_frame` object, when a generator
/// frame fits ([`Recorder::can_push_gen`]): its body inlined from its resume point
/// ([`super::access::gen_frame_guards`]), whose `YIELD` writes A. Any other delegate or
/// value sent is a coroutine operation the trace does not record.
pub(super) fn send(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let delegate = rec.value(insn.b);
    let rt = runtime(rec);
    let leaf = leaf_of(rt, delegate).filter(|leaf| matches!(leaf, Leaf::Seq(..)));
    let end = exhausted_of(rt, delegate).filter(|end| !matches!(end, End::Range));
    let generator = inlinable_generator(rec, delegate);
    let known = leaf.is_some() || end.is_some() || generator.is_some();
    if !rec.value(insn.c).is_none() || !known {
        return Err(Abort("coroutine operation"));
    }
    // Boxed: a sent value known to be `None` is the typed `none` constant, which the guard
    // compares as a `val` (and folds). Read from the slot map, so a generator body's send
    // slot stays the image slot it was loaded from.
    let sent = value_ref(rec, insn.c)?;
    let sent = rec.boxed(sent)?;
    let none = ir_ok(rec.ir().kval(Value::NONE.to_bits()))?;
    rec.guard(IrOp::EQ, sent, none)?;
    if let Some(object) = generator {
        // `yield from` a suspended generator: its body inlined; its `YIELD` writes A and
        // control goes on at the delegated `YIELD` after this instruction.
        let Some(g) = heap_ref(rec, insn.b)? else {
            return Err(Abort("coroutine operation"));
        };
        let (code, pc) = (object.func().code(), object.pc());
        gen_frame_guards(rec, g, code, pc, object.state())?;
        return rec.push_gen_frame(g, delegate);
    }
    if let Some(end) = end {
        let Some(it) = heap_ref(rec, insn.b)? else {
            return Err(Abort("coroutine operation"));
        };
        end_guard(rec, it, end)?;
        rec.set(insn.a, IrRef::NONE);
        rec.pending = Pending::IterNext;
        return Ok(());
    }
    let leaf = leaf.ok_or(Abort("coroutine operation"))?;
    single_next(rec, insn, leaf)
}

/// True for a builtin dict key, value or item iterator or a set iterator.
fn is_container_iterator(rt: &Rt, iterator: Value) -> bool {
    [
        BuiltinType::DictKeyIterator,
        BuiltinType::DictValueIterator,
        BuiltinType::DictItemIterator,
        BuiltinType::SetIterator,
    ]
    .into_iter()
    .any(|ty| rt.is_exact(iterator, ty))
}

/// `ITER_NEXT_NATIVE` over a builtin dict or set iterator: its exact type guarded; a dict
/// iterator steps in [`dict_next`] (or [`dict_end`] when it is exhausted; a step that raises
/// goes through `CALLG`), a set iterator through the `container_next` helper
/// (`ERRCHK`: a set that changed size raises), then an item guarded (`NE MISSING`;
/// exhaustion is sticky, so the exit's re-executed step finds it again) to A. For the dict
/// item iterator, whose step the interpreter may fuse with the loop body's two-target
/// `UNPACK` (the row goes straight into the targets, A not written), the row's items are
/// written to the targets too, a state valid for both outcomes ([`fused_row`]); with the
/// item register among the targets and the verdict undecided, through `CALLG`.
fn container_next(rec: &mut Recorder, insn: &Insn, iterator: Value) -> RecResult<()> {
    // The interpreter writes a `(key, value)` row straight into the `UNPACK` (and not A) on
    // the conditions of [`fused_row`], with a two-target `UNPACK`.
    let row_writer = runtime(rec).type_of(iterator).iternext_into.get().is_some();
    let fused = target_unpack(rec, insn).filter(|&(_, count)| {
        insn.form == Op::ITER_NEXT_NATIVE
            && row_writer
            && count == 2
            && fused_row(rec, insn).is_some()
            && Gc::<DictIter>::downcast(iterator).is_some_and(|it| it.has_exact_source())
    });
    if let Some((first, count)) = fused
        && (first..first + count).contains(&insn.a)
        && fusion_of(rec, insn) == FUSION_UNKNOWN
    {
        // The item register among the targets: no single state serves both outcomes.
        return generic::callg(rec, insn);
    }
    // A dict iterator's step: an entry, exhaustion, or (`None`) a raise the interpreter makes.
    let dict_step = dict_view(runtime(rec), iterator).map(|view| {
        let ahead = Gc::<DictIter>::downcast(iterator).and_then(dict::entry_ahead);
        (view, ahead)
    });
    if matches!(dict_step, Some((_, None))) {
        return generic::callg(rec, insn);
    }
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let ty = runtime(rec).type_of(iterator);
    guard_type_is(rec, it, ty)?;
    if let Some((view, Some(ended))) = dict_step {
        if ended {
            return dict_end(rec, it);
        }
        return dict_next(rec, insn, it, view, fused.map(|(first, _)| first));
    }
    let item = helpers::call(rec, helpers::CONTAINER_NEXT, &[it])?;
    let missing = ir_ok(rec.ir().kval(Value::MISSING.to_bits()))?;
    rec.guard(IrOp::NE, item, missing)?;
    rec.set(insn.a, item);
    Ok(())
}

/// What a forward dict iterator yields.
#[derive(Clone, Copy)]
enum DictView {
    /// Keys.
    Keys,
    /// Values.
    Values,
    /// `(key, value)` rows.
    Items,
}

/// The [`DictView`] of an exact forward dict key, value or item iterator.
fn dict_view(rt: &Rt, iterator: Value) -> Option<DictView> {
    [
        (BuiltinType::DictKeyIterator, DictView::Keys),
        (BuiltinType::DictValueIterator, DictView::Values),
        (BuiltinType::DictItemIterator, DictView::Items),
    ]
    .into_iter()
    .find(|&(ty, _)| rt.is_exact(iterator, ty))
    .map(|(_, view)| view)
}

/// The step of the exact dict iterator `it` (type guarded) that finds it exhausted: the
/// `dict_iter_next` helper in its end-only mode (it releases the dict, as the interpreter's
/// step does, and moves nothing when an entry is ahead) guarded to 0; control goes on after
/// the instruction.
fn dict_end(rec: &mut Recorder, it: IrRef) -> RecResult<()> {
    let end_only = ki64(rec, helpers::DICT_ITER_END_ONLY)?;
    let slot = helpers::call(rec, helpers::DICT_ITER_NEXT, &[it, end_only])?;
    let end = kptr(rec, 0)?;
    rec.guard(IrOp::EQ, slot, end)?;
    rec.pending = Pending::IterEnd;
    Ok(())
}

/// Word `index` (0 the key, 1 the value) of the dict entry whose key word is at `slot`.
fn entry_word(rec: &mut Recorder, slot: IrRef, index: i64) -> RecResult<IrRef> {
    let offset = ki64(rec, index)?;
    let at = aref(rec, slot, offset)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
}

/// One step of the exact dict iterator `it` (type guarded, view `view`) without a fresh row:
/// for items the `NEWTUPLE` row first (the allocation precedes the step's store, jit-ir.md
/// §6.2; sunk unless it escapes), then the `dict_iter_next` helper, its address guarded to an
/// entry (exhaustion, sticky, and a step that raises, which moved nothing, exit to the
/// re-executed instruction), the entry's words loaded right after it (nothing runs in
/// between), the item to A: the key, the value or the row, whose items also go to the
/// targets of an `UNPACK` the interpreter may fuse (`fused`, its first target).
fn dict_next(
    rec: &mut Recorder,
    insn: &Insn,
    it: IrRef,
    view: DictView,
    fused: Option<usize>,
) -> RecResult<()> {
    let row = match view {
        DictView::Items => Some(rec.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), 2, 0)?),
        DictView::Keys | DictView::Values => None,
    };
    let mode = if fused.is_some() {
        helpers::DICT_ITER_EXACT_SOURCE
    } else {
        0
    };
    let mode = ki64(rec, mode)?;
    let slot = helpers::call(rec, helpers::DICT_ITER_NEXT, &[it, mode])?;
    let raises = kptr(rec, helpers::DICT_ITER_RAISES)?;
    rec.guard(IrOp::UGT, slot, raises)?;
    if let Some(row) = row {
        let key = entry_word(rec, slot, 0)?;
        let value = entry_word(rec, slot, 1)?;
        let first = rec.emit(IrOp::FREF, IrType::PTR, row.0, Field::TupleItem0 as u16)?;
        for (index, word) in [(0, key), (1, value)] {
            let offset = ki64(rec, index)?;
            let at = aref(rec, first, offset)?;
            rec.emit(IrOp::ASTORE, IrType::NIL, at.0, word.0)?;
        }
        rec.set(insn.a, row);
        if let Some(targets) = fused {
            // A target can overwrite A when the site is known to fuse.
            rec.set(targets, key);
            rec.set(targets + 1, value);
        }
    } else {
        let item = entry_word(rec, slot, i64::from(matches!(view, DictView::Values)))?;
        rec.set(insn.a, item);
    }
    Ok(())
}

/// True for an exact str iterator (either kind `objects::seqiter::str_next` steps).
fn is_str_iterator(rt: &Rt, iterator: Value) -> bool {
    rt.is_exact(iterator, BuiltinType::StrAsciiIterator)
        || rt.is_exact(iterator, BuiltinType::StrIterator)
}

/// True when the str iterator `iterator` (exact, its type checked) has no item left: its
/// str released, or its index at the str's end (what the step will find).
fn str_exhausted(iterator: Value) -> bool {
    // SAFETY: an exact str iterator is a `SeqIter` (jit-ir.md §4 fields).
    let source = unsafe { read_field(iterator, Field::SeqItSequence) };
    // SAFETY: as above; `seqit.index` is a `usize`.
    let index = unsafe {
        iterator
            .as_ptr::<usize>()
            .add((Field::SeqItIndex.offset() / 8) as usize)
            .read()
    };
    source.is_none()
        || index == usize::MAX
        || Gc::<objects::string::Str>::downcast(source)
            .is_some_and(|text| index >= objects::string::len(text))
}

/// True when the exact str iterator `iterator` walks inline one-byte units.
fn narrow_source(iterator: Value) -> bool {
    // SAFETY: an exact str iterator is a `SeqIter` (jit-ir.md §4 fields).
    let source = unsafe { read_field(iterator, Field::SeqItSequence) };
    Gc::<objects::string::Str>::exact(source)
        .is_some_and(|text| text.has_inline_units() && objects::string::unit_width(text) == 1)
}

/// One inline step of the exact str iterator `it` (type `ty`, guarded) over a one-byte str:
/// the source unboxes to the str (a released iterator holds `None` and exits), the index
/// bound by `str.length` is the exhaustion exit; the state guard excludes wide units
/// and append-buffer prefixes (even an ASCII iterator can walk a prefix). The unit
/// (`XLOAD u8` at `str.data + index`) indexes the runtime's table of shared one-character
/// strs (filled by `string::init`, never changed), and the index advances. Every guard
/// precedes the store, so an exit leaves the iterator for the interpreter's step. The item
/// typed `str`.
fn str_step(rec: &mut Recorder, it: IrRef) -> RecResult<IrRef> {
    let field = Field::SeqItSequence as u16;
    let source = rec.emit(IrOp::FLOAD, IrType::STR.guarded(), it.0, field)?;
    let index = rec.emit(IrOp::FLOAD, IrType::I64, it.0, Field::SeqItIndex as u16)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    let item = latin1_item_at(rec, source, len, index)?;
    let one = ki64(rec, 1)?;
    let next = rec.emit(IrOp::ADD, IrType::I64, index.0, one.0)?;
    store(rec, it, Field::SeqItIndex, next)?;
    Ok(item)
}

/// `ITER_NEXT_STR` over an exact str iterator: its exact type guarded; with an item left in a
/// one-byte str, the inline step ([`str_step`]) to A. Otherwise the `str_next` helper (the
/// shared one-character str), then the outcome guarded: an item (`NE MISSING`, `NE
/// UNBOUND`: a wider code point takes the interpreter's general path, nothing advanced) to
/// A. Exhaustion exits through the instruction's own snapshot; the helper has then
/// released the str exactly as the interpreter's step does, which re-executed finds the
/// iterator exhausted again.
fn str_next(rec: &mut Recorder, insn: &Insn, iterator: Value) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let ty = runtime(rec).type_of(iterator);
    guard_type_is(rec, it, ty)?;
    if !str_exhausted(iterator) && narrow_source(iterator) {
        let item = str_step(rec, it)?;
        rec.set(insn.a, item);
        return Ok(());
    }
    let item = helpers::call(rec, helpers::STR_NEXT, &[it])?;
    let missing = ir_ok(rec.ir().kval(Value::MISSING.to_bits()))?;
    if str_exhausted(iterator) {
        // Found exhausted: the step released the str (or found it released) and the loop
        // ends; A is not written. A wider code point (`UNBOUND`: nothing advanced) exits to
        // the instruction; an item after all was consumed by the step, so that guard exits
        // past the instruction, into the loop body with the item in A (as the interpreter's
        // step leaves it).
        let unbound = ir_ok(rec.ir().kval(Value::UNBOUND.to_bits()))?;
        rec.guard(IrOp::NE, item, unbound)?;
        let index = rec.baseslot + insn.a;
        let previous = rec.slots.get(index).copied().unwrap_or(IrRef::NONE_OPERAND);
        rec.set(insn.a, item);
        rec.take_snapshot(insn.target(), 0)?;
        rec.needsnap = false;
        rec.guard(IrOp::EQ, item, missing)?;
        rec.put(index, previous);
        rec.pending = Pending::IterEnd;
        return Ok(());
    }
    rec.guard(IrOp::NE, item, missing)?;
    let unbound = ir_ok(rec.ir().kval(Value::UNBOUND.to_bits()))?;
    rec.guard(IrOp::NE, item, unbound)?;
    rec.set(insn.a, item);
    Ok(())
}

/// `IterCache::fusion` before the interpreter decided it.
const FUSION_UNKNOWN: u8 = 0;
/// `IterCache::fusion` once the item register is known to be read after the `UNPACK`.
const FUSION_LIVE: u8 = 2;

/// The fusion verdict of the iterator site of `insn` (`FUSION_UNKNOWN` for a bad site).
fn fusion_of(rec: &Recorder, insn: &Insn) -> u8 {
    let code = rec.code();
    code.iter_sites()
        .get(insn.c)
        .map_or(FUSION_UNKNOWN, |site| site.fusion)
}
/// `ITER_NEXT_NATIVE` fuses with an `UNPACK` of at most this many targets.
const FUSED_ROW: usize = 8;

/// The narrow `UNPACK` (first target, count) at the jump target of `insn` that unpacks its
/// item register, if there is one.
fn target_unpack(rec: &Recorder, insn: &Insn) -> Option<(usize, usize)> {
    let code = rec.code();
    let word = *code.canon().get(insn.target() as usize)?;
    (word.op() == Some(Op::UNPACK) && word.b() == insn.a).then(|| (word.a(), word.c()))
}

/// Where the interpreter continues when it may write an `ITER_NEXT_NATIVE` row straight into
/// the loop body's `UNPACK` (its fusion): the word after that `UNPACK`, for a narrow
/// instruction whose jump lands on a narrow `UNPACK` of at most [`FUSED_ROW`] targets of the
/// item register, the site's verdict not "item live". `None` when it cannot fuse. A site
/// whose verdict is still unknown decides it while the instruction runs, so `Some` means
/// "may fuse": lowerings must leave a state valid for both outcomes.
pub(super) fn fused_row(rec: &Recorder, insn: &Insn) -> Option<u32> {
    let narrow = insn.next - insn.pc == 2;
    let (_, count) = target_unpack(rec, insn)?;
    let live = fusion_of(rec, insn) == FUSION_LIVE;
    (narrow && count <= FUSED_ROW && !live).then(|| insn.target() + 1)
}

/// `ITER_NEXT_NATIVE` of an exact `enumerate`/`zip` over leaf iterators: the iterator's
/// exact type, the `iter_next_leaf` helper and its `MISSING` guard (exhaustion, or a source
/// the helper refuses, exits); the item is the row tuple.
fn row_next(rec: &mut Recorder, insn: &Insn, iterator: Value) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let ty = runtime(rec).type_of(iterator);
    guard_type_is(rec, it, ty)?;
    let item = helpers::call(rec, helpers::ITER_NEXT_LEAF, &[it])?;
    let missing = ir_ok(rec.ir().kval(Value::MISSING.to_bits()))?;
    rec.guard(IrOp::NE, item, missing)?;
    rec.set(insn.a, item);
    Ok(())
}

/// The `Value` field `field` of the heap object `object`.
///
/// # Safety
/// `object` is a live heap object whose layout has `field` as a `Value` at its offset.
const unsafe fn read_field(object: Value, field: Field) -> Value {
    // SAFETY: caller contract.
    unsafe {
        object
            .as_ptr::<Value>()
            .add((field.offset() / 8) as usize)
            .read()
    }
}

/// A sequence iterator's source family.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Seq {
    /// An exact list.
    List,
    /// An exact tuple.
    Tuple,
}

/// A builtin iterator the trace advances inline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Leaf {
    /// A range iterator whose state stays immediate.
    Range,
    /// An exact repeat with no inline slots: its type and whether its count is unbounded.
    Repeat(Gc<Type>, bool),
    /// An exact list or tuple iterator (of that exact type) over an exact list or tuple.
    Seq(BuiltinType, Seq),
}

/// The [`Leaf`] kind of `iterator`, if it is one now.
fn leaf_of(rt: &Rt, iterator: Value) -> Option<Leaf> {
    if Gc::<RangeIter>::downcast(iterator).is_some_and(range::is_small_iterator) {
        return Some(Leaf::Range);
    }
    // SAFETY: all recording and exit classification use the executing VmThread's Rt.
    if unsafe { vm::VmThread::from_rt_ref(rt) }.is_registered_exact(iterator, &vm::dunder::iter_rows::REPEAT_TYPE) {
        let count = rt.fields(iterator)?.get(1);
        if count.is_int() && (count.as_int() > 0 || count.as_int() == -1)
            // SAFETY: the exact repeat instance is a live heap object.
            && unsafe { read_field_aux(iterator) } & CAPACITY_MASK == 0
        {
            return Some(Leaf::Repeat(rt.type_of(iterator), count.as_int() == -1));
        }
        return None;
    }
    let sequences = [
        (BuiltinType::ListIterator, Kind::List, Seq::List),
        (BuiltinType::TupleIterator, Kind::Tuple, Seq::Tuple),
    ];
    let (ty, _, seq) = sequences.into_iter().find(|&(ty, kind, _)| {
        // SAFETY: an exact sequence iterator is a `SeqIter`, whose `seqit.sequence` field
        // (jit-ir.md §4, checked against the layout by `ir::field`'s tests) is a `Value`.
        rt.is_exact(iterator, ty)
            && unsafe { read_field(iterator, Field::SeqItSequence) }.is_kind(kind)
    })?;
    Some(Leaf::Seq(ty, seq))
}

/// The [`Leaf`] of an exact `list_reverseiterator` over an exact list with an item left
/// (`index < len`; it counts down and wraps past 0). Its exhaustion is not recorded: the
/// interpreter's step releases the list only when the list shrank under it, not when the
/// index wrapped, so the exit at the bound guard leaves the end to the interpreter.
fn rev_leaf_of(rt: &Rt, iterator: Value) -> Option<Leaf> {
    if !rt.is_exact(iterator, BuiltinType::ListReverseIterator) {
        return None;
    }
    // SAFETY: an exact list reverse iterator is a `SeqIter` (jit-ir.md §4 fields).
    let source = unsafe { read_field(iterator, Field::SeqItSequence) };
    let list = Gc::<objects::list::List>::exact(source)?;
    // SAFETY: as above; `seqit.index` is a `usize`.
    let index = unsafe {
        iterator
            .as_ptr::<usize>()
            .add((Field::SeqItIndex.offset() / 8) as usize)
            .read()
    };
    (index < objects::list::len(list))
        .then_some(Leaf::Seq(BuiltinType::ListReverseIterator, Seq::List))
}

/// How an exhausted leaf iterator shows it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum End {
    /// A small range iterator with `remaining == 0`.
    Range,
    /// An exact list or tuple iterator that has released its source (`None`).
    Released(BuiltinType),
    /// An exact list or tuple iterator whose index reached its source's length: the step
    /// releases the source.
    Exhausted(BuiltinType, Seq),
}

/// The items `iterator` will still yield when that is known without running Python: a
/// small range iterator's `remaining`, an exact list/tuple iterator's `len - index` (0 when
/// released), an exact `enumerate` over one of those, and an exact `zip` (the minimum over
/// its iterators); `None` otherwise.
pub fn remaining(rt: &Rt, iterator: Value) -> Option<usize> {
    let Some(row) = row_of(rt, iterator) else {
        return leaf_remaining(rt, iterator);
    };
    // `row_of` checked the layout: field 0 is the source, or zip's tuple of sources.
    let source = rt.fields(iterator)?.get(0);
    if !row.zip {
        return leaf_remaining(rt, source);
    }
    let sources = Gc::<Tuple>::exact(source)?;
    tuple::as_slice(&sources)
        .iter()
        .map(|&it| leaf_remaining(rt, it))
        .try_fold(usize::MAX, |least, left| left.map(|left| least.min(left)))
}

/// The items `iterator` has handed out so far, when its state tells: an exact list or tuple
/// iterator's index, and that of the (first) source of an exact `enumerate` or `zip` over
/// one. `None` for a range iterator, which keeps no start.
pub fn consumed(rt: &Rt, iterator: Value) -> Option<usize> {
    let leaf = match row_of(rt, iterator) {
        None => iterator,
        Some(row) => {
            let source = rt.fields(iterator)?.get(0);
            if row.zip {
                *tuple::as_slice(&Gc::<Tuple>::exact(source)?).first()?
            } else {
                source
            }
        }
    };
    let sequences = [BuiltinType::ListIterator, BuiltinType::TupleIterator];
    if !sequences.into_iter().any(|ty| rt.is_exact(leaf, ty)) {
        return None;
    }
    // SAFETY: an exact sequence iterator is a `SeqIter` (jit-ir.md §4); `seqit.index` is a
    // `usize`.
    let index = unsafe {
        leaf.as_ptr::<usize>()
            .add((Field::SeqItIndex.offset() / 8) as usize)
            .read()
    };
    Some(index)
}

/// [`remaining`] of a [`Leaf`] iterator.
fn leaf_remaining(rt: &Rt, iterator: Value) -> Option<usize> {
    if let Some(range) = Gc::<RangeIter>::downcast(iterator) {
        if !range::is_small_iterator(range) {
            return None;
        }
        // SAFETY: a range iterator's `rangeit.remaining` (jit-ir.md §4) is a `Value`.
        let left = unsafe { read_field(iterator, Field::RangeItRemaining) };
        if !left.is_int() {
            return None;
        }
        return usize::try_from(left.as_int()).ok();
    }
    let sequences = [BuiltinType::ListIterator, BuiltinType::TupleIterator];
    if !sequences.into_iter().any(|ty| rt.is_exact(iterator, ty)) {
        return None;
    }
    // SAFETY: an exact sequence iterator is a `SeqIter` (jit-ir.md §4 fields).
    let source = unsafe { read_field(iterator, Field::SeqItSequence) };
    if source.is_none() {
        return Some(0);
    }
    // SAFETY: as above; `seqit.index` is a `usize`.
    let index = unsafe {
        iterator
            .as_ptr::<usize>()
            .add((Field::SeqItIndex.offset() / 8) as usize)
            .read()
    };
    let len = Gc::<objects::list::List>::exact(source)
        .map(objects::list::len)
        .or_else(|| Gc::<Tuple>::exact(source).map(tuple::len))?;
    Some(len.saturating_sub(index))
}

/// The [`End`] of `iterator` when it is a leaf iterator the next step finds exhausted.
pub(super) fn exhausted_of(rt: &Rt, iterator: Value) -> Option<End> {
    if let Some(range) = Gc::<RangeIter>::downcast(iterator) {
        let done = range::is_small_iterator(range)
            // SAFETY: a range iterator's `rangeit.remaining` (jit-ir.md §4) is a `Value`.
            && unsafe { read_field(iterator, Field::RangeItRemaining) } == Value::int(0)?;
        return done.then_some(End::Range);
    }
    let sequences = [
        (BuiltinType::ListIterator, Seq::List),
        (BuiltinType::TupleIterator, Seq::Tuple),
    ];
    let (ty, seq) = sequences
        .into_iter()
        .find(|&(ty, _)| rt.is_exact(iterator, ty))?;
    // SAFETY: an exact sequence iterator is a `SeqIter` (jit-ir.md §4 fields).
    let source = unsafe { read_field(iterator, Field::SeqItSequence) };
    if source.is_none() {
        return Some(End::Released(ty));
    }
    // SAFETY: as above; `seqit.index` is a `usize`.
    let index = unsafe {
        iterator
            .as_ptr::<usize>()
            .add((Field::SeqItIndex.offset() / 8) as usize)
            .read()
    };
    let len = match seq {
        Seq::List => Gc::<objects::list::List>::exact(source).map(objects::list::len),
        Seq::Tuple => Gc::<Tuple>::exact(source).map(tuple::len),
    }?;
    (index >= len).then_some(End::Exhausted(ty, seq))
}

/// `ITER_NEXT` of a leaf iterator found exhausted (a side trace from the loop exit): the
/// guards that prove the exhaustion, the interpreter's release of the source, and the
/// fall-through outcome (`Pending::IterEnd`); A is not written.
fn exhausted(rec: &mut Recorder, insn: &Insn, end: End) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    end_guard(rec, it, end)?;
    rec.pending = Pending::IterEnd;
    Ok(())
}

/// The exhaustion guards of the leaf iterator `it` as `end` shows it, and the release the
/// interpreter's step performs (an exhausted list or tuple iterator drops its sequence).
pub(super) fn end_guard(rec: &mut Recorder, it: IrRef, end: End) -> RecResult<()> {
    match end {
        End::Range => {
            let ty = runtime(rec).ty(BuiltinType::RangeIterator);
            guard_iterator_type(rec, it, ty)?;
            let int = IrType::INT.guarded();
            let field = Field::RangeItRemaining as u16;
            let remaining = rec.emit(IrOp::FLOAD, int, it.0, field)?;
            let zero = ir_ok(rec.ir().kint(0))?;
            rec.guard(IrOp::LE, remaining, zero)?;
        }
        End::Released(ty) => {
            guard_iterator_type(rec, it, runtime(rec).ty(ty))?;
            let field = Field::SeqItSequence as u16;
            rec.emit(IrOp::FLOAD, IrType::NONE.guarded(), it.0, field)?;
        }
        End::Exhausted(ty, seq) => {
            guard_iterator_type(rec, it, runtime(rec).ty(ty))?;
            let (source_type, len_field) = match seq {
                Seq::List => (IrType::LIST, Field::ListLen),
                Seq::Tuple => (IrType::TUPLE, Field::TupleLen),
            };
            let field = Field::SeqItSequence as u16;
            let source = rec.emit(IrOp::FLOAD, source_type.guarded(), it.0, field)?;
            let index = rec.emit(IrOp::FLOAD, IrType::I64, it.0, Field::SeqItIndex as u16)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, len_field as u16)?;
            rec.guard(IrOp::UGE, index, len)?;
            store(rec, it, Field::SeqItSequence, IrRef::NONE)?;
        }
    }
    Ok(())
}

/// A store an instruction defers until all of its guards are emitted.
#[derive(Clone, Copy)]
enum Store {
    /// `FSTORE` into field `field` of `object`.
    Field {
        /// The object.
        object: IrRef,
        /// The field.
        field: Field,
        /// The stored value.
        value: IrRef,
    },
    /// `ISTORE` into trailing word `index` of `object` (an instance without inline values).
    Inline {
        /// The object.
        object: IrRef,
        /// The word index.
        index: u16,
        /// The stored value (boxed by the store).
        value: IrRef,
    },
}

/// Emits the deferred `stores` in order.
fn flush(rec: &mut Recorder, stores: &[Store]) -> RecResult<()> {
    for &deferred in stores {
        match deferred {
            Store::Field {
                object,
                field,
                value,
            } => store(rec, object, field, value)?,
            Store::Inline {
                object,
                index,
                value,
            } => {
                let at = rec.emit(IrOp::IREF, IrType::PTR, object.0, index)?;
                rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
            }
        }
    }
    Ok(())
}

/// The guards and loads of one step of the leaf iterator `it` (a heap ref) of kind `leaf`:
/// its exact type, its state, the exhaustion guard; the advanced state goes to `stores`.
/// The item's ref.
fn leaf_step(
    rec: &mut Recorder,
    it: IrRef,
    leaf: Leaf,
    stores: &mut Vec<Store>,
) -> RecResult<IrRef> {
    match leaf {
        Leaf::Repeat(ty, infinite) => {
            guard_type_is(rec, it, ty)?;
            guard_trailing_fields(rec, it)?;
            let at = rec.emit(IrOp::IREF, IrType::PTR, it.0, 1)?;
            let count = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), at.0, 0)?;
            if infinite {
                let sentinel = rec.kint(-1)?;
                rec.guard(IrOp::EQ, count, sentinel)?;
            } else {
                let zero = rec.kint(0)?;
                rec.guard(IrOp::GT, count, zero)?;
                let one = rec.kint(1)?;
                let left = rec.emit(IrOp::SUB, IrType::INT, count.0, one.0)?;
                stores.push(Store::Inline { object: it, index: 1, value: left });
            }
            let item = rec.emit(IrOp::IREF, IrType::PTR, it.0, 0)?;
            rec.emit(IrOp::ILOAD, IrType::VAL, item.0, 0)
        }
        Leaf::Range => {
            // `remaining > 0` is the exhaustion exit; `current + step` must stay immediate.
            let ty = runtime(rec).ty(BuiltinType::RangeIterator);
            guard_iterator_type(rec, it, ty)?;
            let int = IrType::INT.guarded();
            let current = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItCurrent as u16)?;
            let step = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItStep as u16)?;
            let remaining = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItRemaining as u16)?;
            let zero = ir_ok(rec.ir().kint(0))?;
            rec.guard(IrOp::GT, remaining, zero)?;
            let next = rec.emit(IrOp::ADDOV, int, current.0, step.0)?;
            let one = ir_ok(rec.ir().kint(1))?;
            let left = rec.emit(IrOp::SUB, IrType::INT, remaining.0, one.0)?;
            stores.push(Store::Field {
                object: it,
                field: Field::RangeItCurrent,
                value: next,
            });
            stores.push(Store::Field {
                object: it,
                field: Field::RangeItRemaining,
                value: left,
            });
            Ok(current)
        }
        Leaf::Seq(ty, seq) => {
            // The source unboxes to the exact sequence (an exhausted iterator holds `None`);
            // the index bound by its length is the exhaustion exit (a reverse iterator's
            // index wraps below 0 to `usize::MAX`, which the unsigned bound rejects too).
            let reverse = ty == BuiltinType::ListReverseIterator;
            let ty = runtime(rec).ty(ty);
            guard_iterator_type(rec, it, ty)?;
            let (source_type, len_field) = match seq {
                Seq::List => (IrType::LIST, Field::ListLen),
                Seq::Tuple => (IrType::TUPLE, Field::TupleLen),
            };
            let field = Field::SeqItSequence as u16;
            let source = rec.emit(IrOp::FLOAD, source_type.guarded(), it.0, field)?;
            let index = rec.emit(IrOp::FLOAD, IrType::I64, it.0, Field::SeqItIndex as u16)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, len_field as u16)?;
            rec.guard(IrOp::ABC, len, index)?;
            let first = match seq {
                Seq::List => {
                    rec.emit(IrOp::FLOAD, IrType::PTR, source.0, Field::ListItems as u16)?
                }
                Seq::Tuple => {
                    rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::TupleItem0 as u16)?
                }
            };
            let at = aref(rec, first, index)?;
            let item = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
            let one = ki64(rec, 1)?;
            let step = if reverse { IrOp::SUB } else { IrOp::ADD };
            let next = rec.emit(step, IrType::I64, index.0, one.0)?;
            stores.push(Store::Field {
                object: it,
                field: Field::SeqItIndex,
                value: next,
            });
            Ok(item)
        }
    }
}

/// `next(it)` with a leaf item or row available. All source guards precede any
/// iterator mutation, so a declined or exhausted source replays the whole call.
pub(super) fn next_leaf(
    rec: &mut Recorder,
    insn: &Insn,
    iterator: Value,
    guard_callee: impl FnOnce(&mut Recorder) -> RecResult<()>,
) -> RecResult<bool> {
    let rt = runtime(rec);
    if let Some(row) = row_of(rt, iterator) {
        if !matches!(row_end(rt, iterator, &row), RowEnd::Continues) {
            return Ok(false);
        }
        let ty = rt.type_of(iterator);
        guard_callee(rec)?;
        row_next_inline(rec, insn, &row, ty)?;
    } else if let Some(leaf) = leaf_of(rt, iterator) {
        if exhausted_of(rt, iterator).is_some() {
            return Ok(false);
        }
        guard_callee(rec)?;
        single_next(rec, insn, leaf)?;
    } else {
        return Ok(false);
    }
    Ok(true)
}

/// `ITER_NEXT_RANGE`/`_LIST`/`_TUPLE` (by the iterator found): one leaf step; the item to A.
fn single_next(rec: &mut Recorder, insn: &Insn, leaf: Leaf) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let mut stores = Vec::with_capacity(2);
    let item = leaf_step(rec, it, leaf, &mut stores)?;
    flush(rec, &stores)?;
    rec.set(insn.a, item);
    Ok(())
}

/// `ITER_NEXT_NATIVE` of an exact `map` over one iterator or an exact `filter`, whose Python
/// function the interpreter calls as a frame of the loop (`vm::dunder::iter_call`). Guards,
/// all before the source moves: the iterator's exact type and its layout (no inline values),
/// `map`'s one source (its tuple's length), the function's identity and version (the version
/// guard the frame push adds comes after the step's stores; this one makes it never fail);
/// then the source's step (a leaf iterator inline, a dict or set iterator through
/// `container_next`, its type guarded and its item guarded present) and the function inlined
/// on the item as the interpreter's `CONT_MAP`/`CONT_FILTER` frame
/// ([`AboveResult::IterCall`]). A leaf source found exhausted records the loop's end. A wide
/// instruction or another source ends the recording: a `CALLG` of the step would enter the
/// frame.
fn iter_call_next(
    rec: &mut Recorder,
    insn: &Insn,
    iterator: Value,
    call: vm::dunder::IterCall,
) -> RecResult<()> {
    let refused = Abort("call into Python: map or filter step");
    // The continuation reads the X word at the return pc minus one: narrow only.
    if insn.next != insn.pc + 2 {
        return Err(refused);
    }
    let rt = runtime(rec);
    let ty = rt.type_of(iterator);
    // SAFETY: an exact `map`/`filter` is a heap instance; `hdr.aux` is its header's word.
    let aux = unsafe { read_field_aux(iterator) };
    let source = call.source;
    let end = exhausted_of(rt, source);
    let leaf = leaf_of(rt, source);
    let container = is_container_iterator(rt, source);
    if aux & CAPACITY_MASK != 0 || (end.is_none() && leaf.is_none() && !container) {
        return Err(refused);
    }
    let Some(it) = heap_ref(rec, insn.b)? else {
        return Err(refused);
    };
    guard_type_is(rec, it, ty)?;
    guard_trailing_fields(rec, it)?;
    let source_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 0)?;
    let source_ref = if call.filter {
        rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), source_word.0, 0)?
    } else {
        let sources = rec.emit(IrOp::ILOAD, IrType::TUPLE.guarded(), source_word.0, 0)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, sources.0, Field::TupleLen as u16)?;
        let one = ki64(rec, 1)?;
        rec.guard(IrOp::EQ, len, one)?;
        let first = rec.emit(IrOp::FREF, IrType::PTR, sources.0, Field::TupleItem0 as u16)?;
        let offset = ki64(rec, 0)?;
        let at = aref(rec, first, offset)?;
        rec.emit(IrOp::ALOAD, IrType::OBJ.guarded(), at.0, 0)?
    };
    let function_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 1)?;
    let function_ref = rec.emit(IrOp::ILOAD, IrType::VAL, function_word.0, 0)?;
    let function = call.function.value(rt);
    super::calls::guard_identity(rec, function_ref, function)?;
    let constant = rec.kobj(function)?;
    let version = call.function.version();
    crate::deps::guard_version(
        rec,
        function,
        constant,
        Field::FuncVersion,
        version,
        version,
    )?;
    if let Some(end) = end {
        end_guard(rec, source_ref, end)?;
        rec.pending = Pending::IterEnd;
        return Ok(());
    }
    let item = if let Some(leaf) = leaf {
        let mut stores = Vec::with_capacity(2);
        let item = leaf_step(rec, source_ref, leaf, &mut stores)?;
        flush(rec, &stores)?;
        item
    } else {
        guard_type_is(rec, source_ref, rt.type_of(source))?;
        let item = helpers::call(rec, helpers::CONTAINER_NEXT, &[source_ref])?;
        let missing = kval(rec, Value::MISSING)?;
        rec.guard(IrOp::NE, item, missing)?;
        item
    };
    let kind = if call.filter {
        IterCallKind::Filter
    } else {
        IterCallKind::Map
    };
    rec.push_above_frame(
        function,
        &[item],
        AboveResult::IterCall { dst: insn.a, kind },
    )
}

/// An exact `enumerate` (one source, an immediate count) or `zip` (up to [`FUSED_ROW`]
/// sources) over leaf iterators.
#[derive(Debug)]
struct Row {
    /// True for `zip`.
    zip: bool,
    /// The sources in item order.
    sources: Vec<Leaf>,
}

impl Row {
    /// Items per row.
    fn width(&self) -> usize {
        self.sources.len() + usize::from(!self.zip)
    }
}

/// The `hdr.aux` capacity byte of an instance: its inline values.
const CAPACITY_MASK: u32 = 0xff;

/// # Safety
/// `object` is a live heap object.
unsafe fn read_field_aux(object: Value) -> u32 {
    // SAFETY: HdrAux is the u32 auxiliary word of every object header.
    unsafe { object.as_ptr::<u32>().add((Field::HdrAux.offset() / 4) as usize).read() }
}

/// With no inline slots, the trailing instance fields start at IREF 0.
fn guard_trailing_fields(rec: &mut Recorder, object: IrRef) -> RecResult<()> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
    let mask = k32(rec, CAPACITY_MASK)?;
    let capacity = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = k32(rec, 0)?;
    rec.guard(IrOp::EQ, capacity, zero)
}

/// The [`Row`] plan of `iterator` now: an exact builtin with a row writer (`enumerate`,
/// `zip`), no inline values (so its trailing words 0 and 1 are `IREF` 0 and 1: the source,
/// or zip's tuple of sources, and enumerate's count), every source a [`Leaf`].
fn row_of(rt: &Rt, iterator: Value) -> Option<Row> {
    // Only an instance (`enumerate`, `zip`) has the source in field 0 (jit.md §11).
    if objects::family_of(iterator) != Some(abi::ObjKind::Instance) {
        return None;
    }
    rt.type_of(iterator).iternext_into.get()?;
    // SAFETY: a value with a row writer is a heap object; `hdr.aux` is its header's word.
    let aux = unsafe { read_field_aux(iterator) };
    if aux & CAPACITY_MASK != 0 {
        return None;
    }
    let fields = rt.fields(iterator)?;
    let source = fields.get(0);
    if let Some(sources) = Gc::<Tuple>::exact(source) {
        let items = tuple::as_slice(&sources);
        if items.is_empty() || items.len() > FUSED_ROW {
            return None;
        }
        // `zip(it, it)`: one iterator stepped twice per row. Each source's step reads its
        // state before any is stored (all guards, then all stores), so aliased sources
        // would read the same item: the interpreter's step takes them.
        if items
            .iter()
            .enumerate()
            .any(|(index, it)| items[..index].contains(it))
        {
            return None;
        }
        let sources = items
            .iter()
            .map(|&it| leaf_of(rt, it))
            .collect::<Option<Vec<_>>>()?;
        return Some(Row { zip: true, sources });
    }
    let leaf = leaf_of(rt, source)?;
    fields.get(1).is_int().then(|| Row {
        zip: false,
        sources: vec![leaf],
    })
}

/// The source iterators of the row iterator `it` (exact type `ty`, plan `row`): its type and
/// the absence of inline values guarded, then zip's tuple of sources (its length guarded)
/// or enumerate's source, each typed `obj`.
fn row_sources(rec: &mut Recorder, it: IrRef, row: &Row, ty: Gc<Type>) -> RecResult<Vec<IrRef>> {
    guard_type_is(rec, it, ty)?;
    guard_trailing_fields(rec, it)?;
    let source_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 0)?;
    if !row.zip {
        let source = rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), source_word.0, 0)?;
        return Ok(vec![source]);
    }
    let tuple = rec.emit(IrOp::ILOAD, IrType::TUPLE.guarded(), source_word.0, 0)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, tuple.0, Field::TupleLen as u16)?;
    let width = i64::try_from(row.sources.len()).map_err(|_| Abort("row too wide"))?;
    let expected = ki64(rec, width)?;
    rec.guard(IrOp::EQ, len, expected)?;
    let first = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
    let sources = (0..width)
        .map(|index| {
            let offset = ki64(rec, index)?;
            let at = aref(rec, first, offset)?;
            rec.emit(IrOp::ALOAD, IrType::OBJ.guarded(), at.0, 0)
        })
        .collect::<RecResult<Vec<_>>>()?;
    // The sources were distinct objects at recording ([`row_of`]); a later `zip(it, it)`
    // exits here (the steps read every source's state before storing any).
    for (index, &source) in sources.iter().enumerate() {
        for &earlier in &sources[..index] {
            rec.guard(IrOp::NE, source, earlier)?;
        }
    }
    Ok(sources)
}

/// What the next step of a row iterator finds ([`row_end`]).
#[derive(Clone, Copy, Debug)]
enum RowEnd {
    /// Every source has an item: the row is made.
    Continues,
    /// Source `.0` is exhausted, as `.1` shows: the row ends there.
    Ends(usize, End),
    /// Something else (an ending `zip(..., strict=True)` checks the other sources; a layout
    /// the plan does not know).
    Other,
}

/// What the next step of the row iterator `iterator` (plan `row`) finds.
fn row_end(rt: &Rt, iterator: Value, row: &Row) -> RowEnd {
    let Some(fields) = rt.fields(iterator) else {
        return RowEnd::Other;
    };
    let source = fields.get(0);
    let end = if row.zip {
        let Some(sources) = Gc::<Tuple>::exact(source) else {
            return RowEnd::Other;
        };
        tuple::as_slice(&sources)
            .iter()
            .enumerate()
            .find_map(|(index, &it)| exhausted_of(rt, it).map(|end| (index, end)))
    } else {
        exhausted_of(rt, source).map(|end| (0, end))
    };
    match end {
        None => RowEnd::Continues,
        Some(_) if row.zip && fields.get(1) != Value::FALSE => RowEnd::Other,
        Some((index, end)) => RowEnd::Ends(index, end),
    }
}

/// `ITER_NEXT_NATIVE` of a row whose source `end_at` is exhausted ([`row_end`]).
///
/// The row's guards (a zip's `strict` flag `False`), the sources before it stepped as the
/// interpreter steps them (zip advances them and drops their items), the exhaustion guard
/// and release of source `end_at` ([`end_guard`]), then the fall-through outcome
/// (`Pending::IterEnd`); A is not written.
fn row_exhausted(
    rec: &mut Recorder,
    insn: &Insn,
    row: &Row,
    ty: Gc<Type>,
    (end_at, end): (usize, End),
) -> RecResult<()> {
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let sources = row_sources(rec, it, row, ty)?;
    if row.zip {
        // Not strict: an ending strict zip checks the other sources.
        let strict_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 1)?;
        let strict = rec.emit(IrOp::ILOAD, IrType::VAL, strict_word.0, 0)?;
        let no = ir_ok(rec.ir().kval(Value::FALSE.to_bits()))?;
        rec.guard(IrOp::EQ, strict, no)?;
    }
    let mut stores = Vec::with_capacity(2 * end_at);
    for (&source, &leaf) in sources.iter().zip(&row.sources).take(end_at) {
        leaf_step(rec, source, leaf, &mut stores)?;
    }
    end_guard(rec, sources[end_at], end)?;
    flush(rec, &stores)?;
    rec.pending = Pending::IterEnd;
    Ok(())
}

/// `ITER_NEXT_NATIVE` of the [`Row`] `row` (iterator type `ty`): all guards (type, no inline
/// values, the sources, each leaf's exhaustion, the count staying immediate), then all
/// stores (each leaf's state, then the count); the row is a `NEWTUPLE` (sunk when it does
/// not escape) written to A and, when the interpreter may fuse the row into the body's
/// `UNPACK`, also written to that `UNPACK`'s targets.
fn row_next_inline(rec: &mut Recorder, insn: &Insn, row: &Row, ty: Gc<Type>) -> RecResult<()> {
    // The interpreter writes the row into the `UNPACK` only when the widths agree.
    let fused = (insn.op == Op::ITER_NEXT).then(|| target_unpack(rec, insn)).flatten()
        .filter(|&(_, count)| count == row.width() && fused_row(rec, insn).is_some())
        .map(|(first, _)| first);
    // An item register among the targets holds the tuple unfused and an item fused: no
    // single state serves both, so an undecided site runs through `CALLG`, whose boundary
    // guard follows the interpreter's choice.
    let overwritten = fused.is_some_and(|first| (first..first + row.width()).contains(&insn.a));
    if overwritten && fusion_of(rec, insn) == FUSION_UNKNOWN {
        return generic::callg(rec, insn);
    }
    let Some(it) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let sources = row_sources(rec, it, row, ty)?;
    let mut items = Vec::with_capacity(row.width());
    let mut stores = Vec::with_capacity(2 * row.sources.len() + 1);
    if row.zip {
        for (&source, &leaf) in sources.iter().zip(&row.sources) {
            items.push(leaf_step(rec, source, leaf, &mut stores)?);
        }
    } else {
        let count_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 1)?;
        let int = IrType::INT.guarded();
        let count = rec.emit(IrOp::ILOAD, int, count_word.0, 0)?;
        let item = leaf_step(rec, sources[0], row.sources[0], &mut stores)?;
        let one = ir_ok(rec.ir().kint(1))?;
        let next = rec.emit(IrOp::ADDOV, int, count.0, one.0)?;
        stores.push(Store::Inline {
            object: it,
            index: 1,
            value: next,
        });
        items.extend([count, item]);
    }
    // The row as the item: a tuple in A (sunk unless it escapes). When the interpreter may
    // write the row straight into the body's `UNPACK` instead (its fusion, which it decides
    // while running this instruction, [`fused_row`]), the targets get the items too: either
    // way the state after the instruction is consistent (unfused, the `UNPACK` at the jump
    // target overwrites the same targets with the same items; fused, control continues
    // after it with them in place).
    let width = u16::try_from(items.len()).map_err(|_| Abort("row too wide"))?;
    let tuple = rec.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), width, 0)?;
    flush(rec, &stores)?;
    let first = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
    for (index, &item) in (0_i64..).zip(&items) {
        let offset = ki64(rec, index)?;
        let at = aref(rec, first, offset)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, item.0)?;
    }
    rec.set(insn.a, tuple);
    if let Some(targets) = fused {
        for (index, item) in items.into_iter().enumerate() {
            rec.set(targets + index, item);
        }
    }
    Ok(())
}

/// `FSTORE` of `value` into field `field` of `object`.
fn store(rec: &mut Recorder, object: IrRef, field: Field, value: IrRef) -> RecResult<()> {
    let at = rec.emit(IrOp::FREF, IrType::PTR, object.0, field as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, at.0, value.0)?;
    Ok(())
}

// ── generators fed to native consumers (jit.md §11 "Native consumers") ─────────────────

/// `XLOAD` width code of an 8-byte word.
const XLOAD_WORD: u16 = 3;
/// Byte offset of the frame header's `FrameInfo` word from `BASE`.
const INFO_OFFSET: i64 = abi::INFO_SLOT as i64 * 8;
/// `FrameInfo` flag bits start at bit 16 of the raw word.
const INFO_FLAGS_SHIFT: u32 = 16;

/// The entry guard of a generator's loop trace recorded while a native consumer feeds it: the
/// loop frame's `FrameInfo` word (`XLOAD [BASE - 8]`, raw) has the feed-resumer flag
/// (`vm::generator::INFO_FEED_RESUMER`), so its `YIELD`s offer items to the sink and continue
/// in this frame. Called before the first instruction (snapshot 0 covers it).
pub(super) fn guard_fed(rec: &mut Recorder) -> RecResult<()> {
    let offset = ki64(rec, INFO_OFFSET)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, IrRef::BASE.0, offset.0)?;
    let info = rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD)?;
    let flag = i64::from(vm::generator::INFO_FEED_RESUMER) << INFO_FLAGS_SHIFT;
    let mask = ki64(rec, flag)?;
    let fed = rec.emit(IrOp::BAND, IrType::I64, info.0, mask.0)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::NE, fed, zero)
}

/// `YIELD A, B, C` (not delegated) in a fed loop frame: add `R[A]` into a matching
/// sum or offer it through `feed` and guard `True`. A failed guard re-executes this
/// `YIELD`; success leaves `None` in send slot B for the resume.
pub(super) fn feed_yield(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let g = rec.get(0)?;
    let generator = AnyGen::downcast(rec.value(0));
    let value = rec.value(insn.a);
    if value.is_float() && generator.is_some_and(|g| vm::generator::feed_float_sum(g).is_some()) {
        let item = rec.get(insn.a)?;
        float_sum_add(rec, g, item)?;
    } else if (value.is_int() || value.is_bigint())
        && let Some(i) = objects::int::to_i64(value)
        && (i != i64::MIN || rec.holds_wide(insn.a))
        && generator.is_some_and(|g| {
            vm::generator::with_feed_int_sum(g, |s| s.active && s.total.checked_add(i).is_some())
                == Some(true)
        })
    {
        let item = if value.is_int() && !rec.holds_wide(insn.a) {
            rec.get(insn.a)?
        } else {
            rec.get_val(insn.a)?
        };
        let item = as_wide(rec, item)?;
        int_sum_add(rec, g, item)?;
    } else {
        let value = value_ref(rec, insn.a)?;
        let item = rec.boxed(value)?;
        let result = helpers::call(rec, helpers::FEED, &[g, item])?;
        let taken = ir_ok(rec.ir().kval(Value::TRUE.to_bits()))?;
        rec.guard(IrOp::EQ, result, taken)?;
    }
    rec.set(insn.b, IrRef::NONE);
    Ok(())
}

/// Adds the exact integer `item` in place. Only the *address* is invariant: a
/// generic offer in this trace can switch to the wide accumulator. All guards,
/// including signed overflow, exit at the original `YIELD`, before the sole store.
fn int_sum_add(rec: &mut Recorder, g: IrRef, item: IrRef) -> RecResult<()> {
    use objects::container::IntSum;

    let sum = helpers::call(rec, helpers::FEED_INT_SUM, &[g])?;
    let null = kptr(rec, 0)?;
    rec.guard(IrOp::NE, sum, null)?;
    let flag = ki64(rec, offset(core::mem::offset_of!(IntSum, active))?)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, sum.0, flag.0)?;
    let active = rec.emit(IrOp::XLOAD, IrType::U8, at.0, 0)?;
    let yes = ir_ok(rec.ir().k32(IrType::U8, 1))?;
    rec.guard(IrOp::EQ, active, yes)?;
    let field = ki64(rec, offset(core::mem::offset_of!(IntSum, total))?)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, sum.0, field.0)?;
    let total = rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD)?;
    let next = rec.emit(IrOp::ADDOV, IrType::I64.guarded(), total.0, item.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, at.0, next.0)?;
    Ok(())
}

/// The fed `YIELD` of the float `item` (a `flt` ref) when the sink is a float sum: the
/// sink's `objects::FloatSum` address (`feed_float_sum`, pure, so it is derived once per
/// trace entry in the pre-roll) guarded nonzero on the `YIELD`'s own snapshot, then the
/// sink's add done in place. Knuth's two-sum recovers the same rounding error as the
/// builtin's Neumaier step unless an intermediate overflows. An unordered error exits
/// before either store so the builtin handles this item. Only floats are written to the
/// consuming native frame's stack, so no barrier is needed.
///
/// # Errors
/// As [`Recorder::emit`].
fn float_sum_add(rec: &mut Recorder, g: IrRef, item: IrRef) -> RecResult<()> {
    let sum = helpers::call(rec, helpers::FEED_FLOAT_SUM, &[g])?;
    let null = ir_ok(rec.ir().kptr(0))?;
    rec.guard(IrOp::NE, sum, null)?;
    let flt = IrType::FLT;
    let word = XLOAD_VALUE | XLOAD_WIDTH;
    let low_offset = core::mem::offset_of!(objects::FloatSum, low);
    let total_offset = core::mem::offset_of!(objects::FloatSum, total);
    let total_offset = ki64(rec, offset(total_offset)?)?;
    let low_offset = ki64(rec, offset(low_offset)?)?;
    let total_at = rec.emit(IrOp::ADD, IrType::PTR, sum.0, total_offset.0)?;
    let low_at = rec.emit(IrOp::ADD, IrType::PTR, sum.0, low_offset.0)?;
    let total = rec.emit(IrOp::XLOAD, flt.guarded(), total_at.0, word)?;
    let low = rec.emit(IrOp::XLOAD, flt.guarded(), low_at.0, word)?;
    let next = rec.emit(IrOp::ADD, flt, total.0, item.0)?;
    let item_part = rec.emit(IrOp::SUB, flt, next.0, total.0)?;
    let total_part = rec.emit(IrOp::SUB, flt, next.0, item_part.0)?;
    let total_error = rec.emit(IrOp::SUB, flt, total.0, total_part.0)?;
    let item_error = rec.emit(IrOp::SUB, flt, item.0, item_part.0)?;
    let error = rec.emit(IrOp::ADD, flt, total_error.0, item_error.0)?;
    // Even for finite `next`, `next - total` can overflow near f64::MAX. The two
    // partial errors are then opposite infinities, not a usable correction.
    rec.guard(IrOp::EQ, error, error)?;
    let low = rec.emit(IrOp::ADD, flt, low.0, error.0)?;
    let next = rec.boxed(next)?;
    let low = rec.boxed(low)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, total_at.0, next.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, low_at.0, low.0)?;
    Ok(())
}

/// A field offset as an `i64` constant's value.
fn offset(bytes: usize) -> RecResult<i64> {
    i64::try_from(bytes).map_err(|_| Abort("field offset out of range"))
}
