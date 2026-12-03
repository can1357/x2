//! The `JsControl` intrinsic's array operations (array destructuring, array spread and the
//! `for … of` iterator) over exact lists, and the step of a builtin array iterator, as IR
//! instead of a `CALLG`.
//!
//! Each lowering holds behind the guards that make the interpreter take its own native fast
//! path: the callee's identity and the operation's constant arguments; an exact list whose
//! header word is zero (no holes, no own properties, so no own `@@iterator`, not locked); and
//! `Array.prototype[Symbol.iterator]` still the builtin `values`
//! ([`js_runtime::default_array_iteration`]), which the trace fixes through
//! `Array.prototype`'s keys (the property's store changes them), and the live value of the
//! array iterator prototype's `next` data property.
//!
//! - `BindStart` of a list long enough for the pattern is the list itself, so the pattern's
//!   reads index the array (often a fresh literal the sink pass then removes) and the
//!   `JS_BR_CMP` identity check folds.
//! - `BindStart` otherwise and `LoopIter` make the builtin array value iterator as a
//!   `NEWOBJ` with its three fields stored ([`new_iterator`]); `BindNext`/`BindSkip` and
//!   `ITER_NEXT` step one ([`step`]) through its fields, so a non-escaping iterator sinks.
//! - `BindRest` slices the list (or the iterator's rest), `BindClose` of a list is nothing
//!   and of an array iterator nothing behind the guards that no `return` method exists
//!   ([`js_runtime::array_iterator_close_keys`]); `ArraySpread` of a list extends the target
//!   through `list_extend`.
//! - `LoopIter` of an exact `Map`/`Set` whose iteration runs no code makes the native binding
//!   of a fresh iterator over its table, both `NEWOBJ`s ([`crate::record::table_iter`]), so a
//!   loop that only steps them sinks them; `LoopIter` of a `Map`/`Set` iterator that answers
//!   its own builtin `@@iterator` makes its native binding.
//! - `Enum` (`for … in`) of a JS object dictionary, list or str is the `js_for_in` helper
//!   (making the key iterator runs no user code then; its steps are the iterator class's
//!   `iternext_fast`).
//!
//! - `ArrayIntact` (the frontend's check before it binds an array literal's element registers
//!   directly) is `true` behind the same keys guard.
//!
//! Everything else keeps the interpreter's `CALLG`.

use abi::Value;
use compiler::opflags::JsControlOp;
use compiler::{CodeFlags, Intrinsic};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::{Gc, Type, instance};
use vm::js_runtime::{
    self, ARRAY_ITER_INDEX, ARRAY_ITER_KIND, ARRAY_ITER_SOURCE, ARRAY_ITER_VALUES,
};

use super::{conv, list_len, vm};
use crate::helpers;
use crate::ir::field::Field;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::{Abort, Insn, Pending, RecResult, Recorder, access, calls};

/// `CALL A, B, C` of the `JsControl` intrinsic (callee in `callee_slot`, the operation in
/// `R[B]`, its operands after it): its lowering when one applies; `Ok(false)` with nothing
/// emitted otherwise.
pub(in crate::record) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    if !rec.code().has_flags(CodeFlags::JS)
        || !(2..=3).contains(&insn.c)
        || callee != vm(rec).intrinsic(Intrinsic::JsControl)
    {
        return Ok(false);
    }
    let selector = rec.value(insn.b);
    let Some(op) = selector.is_int().then(|| JsControlOp::from_i64(selector.as_int())).flatten()
    else {
        return Ok(false);
    };
    if matches!(op, JsControlOp::NewTarget) {
        // The answer depends on the construct that entered the frame (`js_runtime::new_target`),
        // which an inlined frame does not have.
        return Err(Abort("new.target"));
    }
    let object = insn.b + 1;
    let operand = (insn.c == 3).then_some(insn.b + 2);
    let index = operand
        .map(|slot| rec.value(slot))
        .filter(|value| value.is_int())
        .map(Value::as_int);
    let rt = access::runtime(rec);
    let observed = rec.value(object);
    let items = Gc::<List>::exact(observed);
    let iterator = array_iterator(rt, observed);
    let plan = match (op, operand, index) {
        (JsControlOp::BindStart, Some(_), Some(count)) if plain_list(rt, items) => {
            let length = items.map_or(0, list::len);
            Plan::Start(usize::try_from(count).ok().filter(|&count| count <= length))
        }
        (JsControlOp::LoopIter, None, _) if plain_list(rt, items) => Plan::Start(None),
        (JsControlOp::LoopIter, None, _) if observed.is_str() && !rt.heap().alloc_observed() => {
            let Some((class, iter_proto, next, builtin)) = js_runtime::string_iterator_plan(rt) else { return Ok(false) };
            let Some(proto) = Gc::<Dict>::downcast(js_runtime::string_proto(vm(rec))) else { return Ok(false) };
            let Some(keys) = keys_version(rec, proto) else { return Ok(false) };
            let Some(iter_keys) = keys_version(rec, iter_proto) else { return Ok(false) };
            Plan::Text { class, proto, keys, iter_proto, iter_keys, next, builtin }
        }
        (JsControlOp::LoopIter, None, _) if let Some(plan) = js_runtime::table_loop_plan(rt, observed)
            && !rt.heap().alloc_observed() =>
        {
            let Some(iter_keys) = keys_version(rec, plan.iter_proto) else { return Ok(false) };
            Plan::Table(plan, iter_keys)
        }
        (JsControlOp::LoopIter, None, _) if !rt.heap().alloc_observed()
            && let Some(plan) = js_runtime::table_self_plan(access::runtime_mut(rec), observed) =>
        {
            Plan::TableSelf(plan)
        }
        (JsControlOp::ArrayIntact, None, _) if js_runtime::default_array_iteration(rt) => Plan::Intact,
        (JsControlOp::BindNext | JsControlOp::BindSkip, Some(_), Some(index))
            if index >= 0 && iterator.is_some_and(|it| steppable(rt, it)) =>
        {
            Plan::Next
        }
        (JsControlOp::BindRest, Some(_), Some(index)) if index >= 0 && dense(items) => {
            Plan::RestOfList
        }
        (JsControlOp::BindRest, Some(_), Some(index))
            if index >= 0 && iterator.is_some_and(|it| live_values(rt, it)
                && dense(Gc::<List>::exact(instance::field(rt, it, ARRAY_ITER_SOURCE)))) =>
        {
            Plan::RestOfIterator
        }
        (JsControlOp::BindClose, None, _) if items.is_some() => Plan::CloseList,
        (JsControlOp::BindClose, None, _) if iterator.is_some() && js_runtime::native_expando_storage(rt, observed).is_none() => {
            let Some(keys) = js_runtime::array_iterator_close_keys(rt) else {
                return Ok(false);
            };
            Plan::CloseIterator(keys)
        }
        (JsControlOp::Switch, Some(table), _) if rec.value(table).is_kind(abi::Kind::Tuple) => Plan::Switch(table),
        (JsControlOp::Enum, None, _) if js_runtime::plain_for_in_source(rt, observed) => Plan::ForIn,
        (JsControlOp::ArraySpread, Some(source), _)
            if items.is_some() && plain_list(rt, Gc::<List>::exact(rec.value(source))) =>
        {
            Plan::Spread(source)
        }
        _ => return Ok(false),
    };
    if matches!(plan, Plan::Start(_) | Plan::Spread(_) | Plan::Intact) && !array_proto_keys(rec, false)? {
        return Ok(false);
    }
    // BindStart's direct-index case and ArrayIntact skip IteratorClose entirely.
    let close_chain = match plan {
        Plan::CloseIterator(keys) => Some(keys),
        Plan::Start(Some(_)) | Plan::Intact => {
            let Some(keys) = js_runtime::array_iterator_close_keys(access::runtime(rec)) else { return Ok(false) };
            Some(keys)
        }
        _ => None,
    };
    if let Some(keys) = close_chain
        && !keys.into_iter().all(|storage| keys_version(rec, storage).is_some())
    {
        return Ok(false);
    }
    if matches!(plan, Plan::Start(Some(_)) | Plan::Intact)
        && (vm(rec).tracing_active() || vm(rec).config().step_reenter)
    {
        return Ok(false);
    }

    let target = access::value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    guard_int(rec, insn.b, selector.as_int())?;
    if let (Some(slot), Some(index)) = (operand, index) {
        guard_int(rec, slot, index)?;
    }
    if let Some(keys) = close_chain {
        for storage in keys {
            let version = keys_version(rec, storage).expect("checked keys version");
            let object = storage.value(access::runtime(rec));
            let constant = rec.kobj(object)?;
            access::guard_keys_version(rec, constant, Some(storage), version)?;
            if object.is_obj() {
                let link = rec.emit(IrOp::FLOAD, IrType::VAL, constant.0, Field::DictPrototype as u16)?;
                let expected = rec.constant(storage.fields().get(js_runtime::PROTO_FIELD as usize))?;
                super::guard_identity(rec, link, expected)?;
            }
        }
    }
    let result = match plan {
        Plan::Start(fast) => {
            let list = rec.get(object)?;
            access::guard_dense_list(rec, list)?;
            array_proto_keys(rec, true)?;
            // The direct-indexing pattern's minimum length (`-1` for none).
            let minimum = index.filter(|&n| n >= 0 && matches!(op, JsControlOp::BindStart));
            if let Some(minimum) = minimum {
                let len = list_len(rec, list)?;
                let count = rec.ki64(minimum)?;
                rec.guard(if fast.is_some() { IrOp::GE } else { IrOp::LT }, len, count)?;
            }
            if fast.is_some() { list } else { new_iterator(rec, list)? }
        }
        Plan::Text { class, proto, keys, iter_proto, iter_keys, next, builtin } => {
            helpers::guard_unobserved_allocs(rec)?;
            let text = rec.get(object)?;
            let p = rec.kobj(proto.value(access::runtime(rec)))?;
            access::guard_keys_version(rec, p, Some(proto), keys)?;
            let live = access::versioned_entry(rec, iter_proto, iter_keys, next)?;
            calls::guard_identity(rec, live, builtin)?;
            let class_ref = rec.kobj(class.value(access::runtime(rec)))?;
            let it = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
            access::note_instance_shape(rec, class, class_ref);
            let zero = rec.kint(0)?;
            let kind = rec.kint(js_runtime::BINDING_TEXT)?;
            let none = rec.kval(Value::NONE)?;
            for (field, value) in [(js_runtime::BINDING_SOURCE, text), (js_runtime::BINDING_NEXT, none),
                (js_runtime::BINDING_INDEX, zero), (js_runtime::BINDING_KIND, kind)] {
                store_field(rec, it, field, value)?;
            }
            rec.emit(IrOp::OBAR, IrType::NIL, it.0, 0)?;
            it
        }
        Plan::Table(plan, iter_keys) => {
            helpers::guard_unobserved_allocs(rec)?;
            // The exact class at its version pins its `@@iterator`; no own property (and no
            // replaced prototype) precedes it.
            let receiver = rec.get(object)?;
            access::guard_type_version(rec, receiver, plan.class.version.get())?;
            if !access::guard_pristine_native(rec, object, observed)? {
                return Ok(false);
            }
            let leaf = if plan.map { js_runtime::JsLeaf::MapEntries } else { js_runtime::JsLeaf::SetKeys };
            let table = access::js_table(rec, leaf, (Some(object), observed))?;
            let live = access::versioned_entry(rec, plan.iter_proto, iter_keys, plan.next)?;
            calls::guard_identity(rec, live, plan.builtin)?;
            let pick = if plan.map { js_runtime::IteratorPick::Entries } else { js_runtime::IteratorPick::Values };
            let it = crate::record::table_iter::make(rec, table, plan.iterator, pick)?;
            native_binding(rec, plan.binding, it)?
        }
        Plan::TableSelf(plan) => {
            helpers::guard_unobserved_allocs(rec)?;
            let it = rec.get(object)?;
            // An iterator this trace made that no code has seen has no own properties.
            if !crate::record::table_iter::unseen(rec, it, plan.iterator, plan.binding)? {
                crate::record::table_iter::guard_class(rec, it, plan.iterator)?;
                if !access::guard_pristine_native(rec, object, observed)? {
                    return Ok(false);
                }
            }
            // The family prototype's keys pin its `next` and its lack of an `@@iterator`; it
            // inherits the builtin `@@iterator` that answers the receiver.
            let live = access::versioned_entry(rec, plan.family, plan.family_keys, plan.next)?;
            calls::guard_identity(rec, live, plan.builtin)?;
            let rt = access::runtime(rec);
            let family = rec.kobj(plan.family.value(rt))?;
            let link = rec.emit(IrOp::FLOAD, IrType::VAL, family.0, Field::DictPrototype as u16)?;
            calls::guard_identity(rec, link, plan.parent.value(rt))?;
            let method = access::versioned_entry(rec, plan.parent, plan.parent_keys, plan.self_index)?;
            calls::guard_identity(rec, method, plan.self_method)?;
            native_binding(rec, plan.binding, it)?
        }
        Plan::Switch(slot) => {
            let keys = rec.get(slot)?;
            let known = if keys.is_const() && observed.is_int() {
                let table = Gc::<objects::tuple::Tuple>::exact(rec.value(slot)).expect("switch table");
                let ordinal = js_runtime::switch_lookup(observed, table).as_int();
                if ordinal >= 0 {
                    let key = rec.get(object)?;
                    (rec.ty(key).base() == IrType::INT).then_some((key, ordinal))
                } else { None }
            } else { None };
            if let Some((key, ordinal)) = known {
                // This exact Number always selects the same case in the compiler's
                // immutable table. A different Number retries the complete switch,
                // including -0/+0 equality; don't speculate on the default arm.
                let expected = rec.kint(observed.as_int())?;
                rec.guard(IrOp::EQ, key, expected)?;
                rec.kint(ordinal)?
            } else if let Some(ordinal) = string_case(rec, slot, keys, observed) {
                // The same string object always selects the same case. An equal string
                // of another identity exits here, and the side trace calls the lookup.
                let value = access::value_ref(rec, object)?;
                calls::guard_identity(rec, value, observed)?;
                rec.kint(ordinal)?
            } else {
                let value = access::value_ref(rec, object)?;
                helpers::call(rec, helpers::members::JS_SWITCH, &[value, keys])?
            }
        }
        Plan::Intact => {
            array_proto_keys(rec, true)?;
            IrBuf::kbool(true)
        }
        Plan::Next => {
            let it = rec.get(object)?;
            step(rec, it, observed)?.unwrap_or(rec.kval(Value::UNDEFINED)?)
        }
        Plan::RestOfList => {
            let list = rec.get(object)?;
            access::guard_dense_list(rec, list)?;
            let start = access::value_ref(rec, operand.expect("rest index"))?;
            slice_from(rec, list, start)?
        }
        Plan::RestOfIterator => {
            let it = rec.get(object)?;
            let (list, position) = iterator_values(rec, it, observed)?;
            access::guard_dense_list(rec, list)?;
            let start = rec.boxed(position)?;
            let rest = slice_from(rec, list, start)?;
            // The steps that collect the rest end exhausted: only the source is read again.
            let none = rec.kval(Value::NONE)?;
            store_field(rec, it, ARRAY_ITER_SOURCE, none)?;
            rest
        }
        Plan::CloseList => {
            rec.get(object)?;
            rec.kval(Value::UNDEFINED)?
        }
        Plan::CloseIterator(_) => {
            let it = rec.get(object)?;
            guard_iterator_class(rec, it)?;
            // `next` is captured at iterator acquisition, but `return` is
            // resolved anew on close. A new own getter must run on this iterator.
            if !access::guard_pristine_native(rec, object, observed)? { return Ok(false); }
            rec.kval(Value::UNDEFINED)?
        }
        Plan::ForIn => {
            let source = access::value_ref(rec, object)?;
            let boxed = rec.boxed(source)?;
            let state = helpers::call(rec, helpers::members::JS_FOR_IN, &[boxed])?;
            let missing = rec.kval(Value::MISSING)?;
            rec.guard(IrOp::NE, state, missing)?;
            state
        }
        Plan::Spread(source) => {
            let list = rec.get(object)?;
            let from = rec.get(source)?;
            // A target this trace made and nothing touched since (a spread call's argument
            // list): the result is a new array of its items and the source's, which slots
            // then hold in place of the target, so it may sink. The source's items are the
            // values it was made of when it is fresh too (a rest array or a literal, which may
            // sink as well), else those of an ordinary dense array of at most
            // `MAX_STAR_ITEMS` loaded behind its density and length guards (the length a
            // spread call's pack guards anyway).
            let head = access::fresh_list_items(rec, list);
            let fresh_tail = if head.is_some() { access::fresh_list_items(rec, from) } else { None };
            let small = Gc::<List>::exact(rec.value(source)).is_some_and(|items| list::len(items) <= calls::MAX_STAR_ITEMS);
            let tail = match (&head, fresh_tail) {
                (Some(_), Some(tail)) => Some(tail),
                (Some(_), None) if small => {
                    access::guard_dense_list(rec, from)?;
                    access::pack_items(rec, source, calls::MAX_STAR_ITEMS)?
                }
                _ => None,
            };
            if let (Some(mut items), Some(tail)) = (head, tail) {
                array_proto_keys(rec, true)?;
                items.extend(tail);
                let joined = access::new_list(rec, &items)?;
                rec.replace_held(list, joined);
                joined
            } else {
                access::guard_dense_list(rec, from)?;
                array_proto_keys(rec, true)?;
                let done = helpers::call(rec, helpers::LIST_EXTEND, &[list, from])?;
                let missing = rec.kval(Value::MISSING)?;
                rec.guard(IrOp::NE, done, missing)?;
                list
            }
        }
    };
    rec.set(insn.a, result);
    Ok(true)
}

/// `ITER_NEXT A, B` of a builtin array value iterator over a dense list, or of an exhausted
/// one: [`step`], its element to A (exhaustion then exits, and the interpreter ends the
/// loop), or at the end the loop's exit (`Pending::IterEnd`, A not written). `Ok(false)` with
/// nothing emitted for any other iterator.
pub(in crate::record) fn iter_next(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let observed = rec.value(insn.b);
    let rt = access::runtime(rec);
    if let Some((class, step)) = js_runtime::text_binding(rt, observed) {
        let done = matches!(step, js_runtime::TextStep::Done);
        let Some(it) = access::heap_ref(rec, insn.b)? else { return Ok(false) };
        guard_binding_class(rec, it, class)?;
        let kind_at = field_ref(rec, it, js_runtime::BINDING_KIND)?;
        let kind = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), kind_at.0, 0)?;
        let expected = rec.kint(if done { js_runtime::BINDING_DONE } else { js_runtime::BINDING_TEXT })?;
        rec.guard(IrOp::EQ, kind, expected)?;
        if done {
            rec.pending = Pending::IterEnd;
        } else {
            let source = field_ref(rec, it, js_runtime::BINDING_SOURCE)?;
            let text = rec.emit(IrOp::ILOAD, IrType::STR.guarded(), source.0, 0)?;
            let pos = field_ref(rec, it, js_runtime::BINDING_INDEX)?;
            let index = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), pos.0, 0)?;
            let i = access::widen(rec, index)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
            if matches!(step, js_runtime::TextStep::End) {
                rec.guard(IrOp::GE, i, len)?;
                let done = rec.kint(js_runtime::BINDING_DONE)?;
                store_field(rec, it, js_runtime::BINDING_KIND, done)?;
                rec.pending = Pending::IterEnd;
            } else {
                let inline = matches!(step, js_runtime::TextStep::Item { inline: true });
                let item = access::latin1_item_at(rec, text, len, i, inline)?;
                let one = rec.kint(1)?;
                let next = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), index.0, one.0)?;
                store_field(rec, it, js_runtime::BINDING_INDEX, next)?;
                rec.set(insn.a, item);
            }
        }
        return Ok(true);
    }
    if !array_iterator(rt, observed).is_some_and(|it| steppable(rt, it)) {
        return Ok(false);
    }
    let Some(it) = access::heap_ref(rec, insn.b)? else {
        return Ok(false);
    };
    match step(rec, it, observed)? {
        Some(item) => rec.set(insn.a, item),
        None => rec.pending = Pending::IterEnd,
    }
    Ok(true)
}

/// What [`record`] emits.
#[derive(Clone, Copy)]
enum Plan {
    /// A primitive switch and the slot holding the compiler's immutable case table.
    Switch(usize),
    /// `BindStart`/`LoopIter` of a list: the list itself for a pattern of the count it holds
    /// (`Some`), else a new array iterator.
    Start(Option<usize>),
    /// `LoopIter` of an exact `Map`/`Set`: a fresh iterator over its table in a native
    /// binding, with the iterator prototype's keys version.
    Table(js_runtime::TableLoopPlan, u32),
    /// `LoopIter` of a `Map`/`Set` iterator that iterates itself: its native binding.
    TableSelf(js_runtime::TableSelfPlan),
    /// A native string iterator with guarded acquisition.
    Text { class: Gc<Type>, proto: Gc<Dict>, keys: u32, iter_proto: Gc<Dict>, iter_keys: u32, next: u32, builtin: Value },
    /// `ArrayIntact` while the builtin array iteration holds.
    Intact,
    /// `BindNext`/`BindSkip` of an array iterator.
    Next,
    /// `BindRest` of a dense list (the direct-indexing pattern).
    RestOfList,
    /// `BindRest` of an array iterator over a dense list.
    RestOfIterator,
    /// `BindClose` of a list (the direct-indexing pattern).
    CloseList,
    /// `BindClose` of an array iterator, with the namespaces whose keys rule out `return`.
    CloseIterator([Gc<Dict>; 3]),
    /// `Enum` (`for … in`) of a source whose enumeration starts without user code.
    ForIn,
    /// `ArraySpread` of the list in this slot.
    Spread(usize),
}

/// `value` when it is a builtin array iterator whose fields the trace may address: an
/// instance of the class without inline slots, so field `n` is `IREF n`.
/// The case of a constant `switch` table that the interned string `observed` selects, for
/// a guard of its identity (a string built at run time rarely comes back as the same
/// object). `None` for the default arm, and in a side trace starting at the switch, whose
/// parent's identity guard just failed there: that one calls the lookup.
fn string_case(rec: &Recorder, slot: usize, keys: IrRef, observed: Value) -> Option<i64> {
    if !keys.is_const()
        || !Gc::<objects::string::Str>::exact(observed).is_some_and(objects::string::is_interned)
        || (rec.side && rec.start.pc == rec.code.at(rec.pc))
    {
        return None;
    }
    let table = Gc::<objects::tuple::Tuple>::exact(rec.value(slot))?;
    let ordinal = js_runtime::switch_lookup(observed, table).as_int();
    (ordinal >= 0).then_some(ordinal)
}

fn array_iterator(rt: &objects::Rt, value: Value) -> Option<Value> {
    let class = js_runtime::array_iterator_type(rt)?;
    let layout = instance::fresh_layout(class)?;
    let plain = value.is_obj()
        && rt.type_of(value) == class
        && layout.capacity == 0
        && layout.fields_offset == abi::GcHeader::SIZE;
    plain.then_some(value)
}

/// Whether the array iterator `it` steps without user code now: a value iterator that is
/// exhausted, or whose list has no holes.
fn steppable(rt: &objects::Rt, it: Value) -> bool {
    instance::field(rt, it, ARRAY_ITER_SOURCE).is_none() && is_values(rt, it) || live_values(rt, it)
}

/// Whether `it` is a value iterator still holding a dense list.
fn live_values(rt: &objects::Rt, it: Value) -> bool {
    let source = instance::field(rt, it, ARRAY_ITER_SOURCE);
    let index = instance::field(rt, it, ARRAY_ITER_INDEX);
    is_values(rt, it) && Gc::<List>::exact(source).is_some_and(|list| !list::has_holes(list))
        && index.is_int() && index.as_int() >= 0
}

/// The items the plain array value iterator `it` will still yield without running user code:
/// its dense list's length past its index, 0 once exhausted; `None` for any other value. The
/// engine's loop-end check reads it (`Engine::ends_soon`).
pub(crate) fn array_items_left(rt: &objects::Rt, it: Value) -> Option<usize> {
    let it = array_iterator(rt, it)?;
    if !steppable(rt, it) {
        return None;
    }
    let Some(items) = Gc::<List>::exact(instance::field(rt, it, ARRAY_ITER_SOURCE)) else {
        return Some(0);
    };
    let index = instance::field(rt, it, ARRAY_ITER_INDEX).as_int() as usize;
    Some(list::len(items).saturating_sub(index))
}

/// Whether the [`live_values`] iterator `it` has no element left: its next step ends it.
fn at_end(rt: &objects::Rt, it: Value) -> bool {
    let items = Gc::<List>::exact(instance::field(rt, it, ARRAY_ITER_SOURCE)).expect("live");
    instance::field(rt, it, ARRAY_ITER_INDEX).as_int() as usize >= list::len(items)
}

/// Whether `it` iterates values (not keys or entries).
fn is_values(rt: &objects::Rt, it: Value) -> bool {
    instance::field(rt, it, ARRAY_ITER_KIND) == Value::int(ARRAY_ITER_VALUES).expect("small")
}

/// Whether `items` is a list whose header word is zero ([`access::guard_dense_list`]).
fn dense(items: Option<Gc<List>>) -> bool {
    items.is_some_and(|items| items.header().aux() == 0)
}

/// Whether `items` is a dense list iterated by the builtin array iterator.
fn plain_list(rt: &objects::Rt, items: Option<Gc<List>>) -> bool {
    dense(items) && js_runtime::default_array_iteration(rt)
}

/// The keys version a guard of `storage` compares, `None` when its keys are uncacheable.
fn keys_version(rec: &mut Recorder, storage: Gc<Dict>) -> Option<u32> {
    let version = dict::keys_version(access::runtime_mut(rec), storage);
    (version != 0).then_some(version)
}

/// `Array.prototype`'s keys fixed (its `@@iterator` among them): with `emit`, the guard or
/// the dependency; without, only whether one is possible.
fn array_proto_keys(rec: &mut Recorder, emit: bool) -> RecResult<bool> {
    let proto = js_runtime::array_proto(vm(rec));
    let Some(storage) = Gc::<Dict>::downcast(proto) else {
        return Ok(false);
    };
    let Some(version) = keys_version(rec, storage) else {
        return Ok(false);
    };
    let Some((iterator_storage, index, original)) = js_runtime::array_iterator_next_plan(access::runtime(rec))
        else { return Ok(false) };
    let Some(iterator_version) = keys_version(rec, iterator_storage) else { return Ok(false) };
    if emit {
        let constant = rec.kobj(proto)?;
        access::guard_keys_version(rec, constant, Some(storage), version)?;
        let live = access::versioned_entry(rec, iterator_storage, iterator_version, index)?;
        calls::guard_identity(rec, live, original)?;
    }
    Ok(true)
}

/// Guards that slot `slot` holds the int `value` (folds for the constant operands).
fn guard_int(rec: &mut Recorder, slot: usize, value: i64) -> RecResult<()> {
    let r = rec.get(slot)?;
    let expected = rec.kint(value)?;
    rec.guard(IrOp::EQ, r, expected)
}

/// `list[start:]` (`start` a boxed int) through `slice_get`.
fn slice_from(rec: &mut Recorder, list: IrRef, start: IrRef) -> RecResult<IrRef> {
    let none = rec.kval(Value::NONE)?;
    let rest = helpers::call(rec, helpers::SLICE_GET, &[list, start, none, none])?;
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, rest, unbound)?;
    Ok(rest)
}

/// The array iterator class.
fn iterator_class(rec: &Recorder) -> Gc<Type> {
    js_runtime::array_iterator_type(access::runtime(rec)).expect("installed array iterator")
}

/// Guards that `it` is a builtin array iterator without inline slots (both fold for one
/// [`new_iterator`] made).
fn guard_iterator_class(rec: &mut Recorder, it: IrRef) -> RecResult<()> {
    let class = iterator_class(rec);
    guard_binding_class(rec, it, class)
}

fn guard_binding_class(rec: &mut Recorder, it: IrRef, class: Gc<Type>) -> RecResult<()> {
    let class_ref = rec.kobj(class.value(access::runtime(rec)))?;
    if !it.is_const() && rec.ir().op(it) == IrOp::NEWOBJ && rec.ir().ins(it).op1 == class_ref.0 {
        return Ok(());
    }
    access::guard_type_is(rec, it, class)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, it.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, 0xff)?;
    let capacity = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, capacity, zero)
}

/// The address of field `field` of the array iterator `it`.
fn field_ref(rec: &mut Recorder, it: IrRef, field: u32) -> RecResult<IrRef> {
    rec.emit(IrOp::IREF, IrType::PTR, it.0, field as u16)
}

/// Stores the immediate `value` (an index or `None`: no write barrier) into field `field` of
/// the array iterator `it`.
/// A fresh native binding (`BINDING_NATIVE`) of the class `class` stepping the iterator
/// `source`, as `LoopIter` makes it; the sink pass removes it when only the trace sees it.
fn native_binding(rec: &mut Recorder, class: Gc<Type>, source: IrRef) -> RecResult<IrRef> {
    let class_ref = rec.kobj(class.value(access::runtime(rec)))?;
    let binding = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    access::note_instance_shape(rec, class, class_ref);
    let none = rec.kval(Value::NONE)?;
    let kind = rec.kint(js_runtime::BINDING_NATIVE)?;
    let zero = rec.kint(0)?;
    for (field, value) in [(js_runtime::BINDING_SOURCE, source), (js_runtime::BINDING_NEXT, none),
        (js_runtime::BINDING_KIND, kind), (js_runtime::BINDING_INDEX, zero)] {
        store_field(rec, binding, field, value)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, binding.0, 0)?;
    Ok(binding)
}

fn store_field(rec: &mut Recorder, it: IrRef, field: u32, value: IrRef) -> RecResult<()> {
    let at = field_ref(rec, it, field)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
    Ok(())
}

/// A new builtin array value iterator over `list`, as `Array.prototype.values` makes it:
/// the instance (`NEWOBJ`, its inline capacity known to the recorder), the
/// list, index 0 and the value kind in its fields. The sink pass removes it when only the
/// trace's steps see it.
fn new_iterator(rec: &mut Recorder, list: IrRef) -> RecResult<IrRef> {
    let class = iterator_class(rec);
    let rt = access::runtime(rec);
    let class_ref = rec.kobj(class.value(rt))?;
    let it = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    access::note_instance_shape(rec, class, class_ref);
    let zero = rec.kint(0)?;
    let kind = rec.kint(ARRAY_ITER_VALUES)?;
    for (field, value) in [(ARRAY_ITER_SOURCE, list), (ARRAY_ITER_INDEX, zero), (ARRAY_ITER_KIND, kind)] {
        let at = field_ref(rec, it, field)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, it.0, 0)?;
    Ok(it)
}

/// The list and the next index (an `int`) of the value iterator `it` (observed as
/// `observed`, with its list), behind the class, kind and list guards.
fn iterator_values(rec: &mut Recorder, it: IrRef, observed: Value) -> RecResult<(IrRef, IrRef)> {
    debug_assert!(live_values(access::runtime(rec), observed));
    guard_iterator_class(rec, it)?;
    let kind_at = field_ref(rec, it, ARRAY_ITER_KIND)?;
    let kind = rec.emit(IrOp::ILOAD, IrType::VAL, kind_at.0, 0)?;
    let values = rec.kval(Value::int(ARRAY_ITER_VALUES).expect("small"))?;
    rec.guard(IrOp::EQ, kind, values)?;
    let source_at = field_ref(rec, it, ARRAY_ITER_SOURCE)?;
    let list = rec.emit(IrOp::ILOAD, IrType::LIST.guarded(), source_at.0, 0)?;
    let index_at = field_ref(rec, it, ARRAY_ITER_INDEX)?;
    let index = rec.emit(IrOp::ILOAD, IrType::INT.guarded(), index_at.0, 0)?;
    Ok((list, index))
}

/// One step of the array value iterator `it` (observed as `observed`), all guards before its
/// stores: the element at the index of the dense list (the index advanced), or `None` when
/// the iterator is exhausted (it holds `None`, or the index reached the length: it then
/// drops its list).
fn step(rec: &mut Recorder, it: IrRef, observed: Value) -> RecResult<Option<IrRef>> {
    let rt = access::runtime(rec);
    if !live_values(rt, observed) {
        guard_iterator_class(rec, it)?;
        let source_at = field_ref(rec, it, ARRAY_ITER_SOURCE)?;
        let source = rec.emit(IrOp::ILOAD, IrType::VAL, source_at.0, 0)?;
        let none = rec.kval(Value::NONE)?;
        rec.guard(IrOp::EQ, source, none)?;
        return Ok(None);
    }
    let at_end = at_end(rt, observed);
    let (list, index) = iterator_values(rec, it, observed)?;
    let position = conv(rec, index, IrType::INT, IrType::I64)?;
    let len = list_len(rec, list)?;
    if at_end {
        rec.guard(IrOp::ULE, len, position)?;
        let none = rec.kval(Value::NONE)?;
        store_field(rec, it, ARRAY_ITER_SOURCE, none)?;
        return Ok(None);
    }
    rec.guard(IrOp::ABC, len, position)?;
    // Acquisition already captured the values iterator. A frozen list or one with
    // named properties still reads its own elements, even with a custom prototype.
    // Only a hole sends lookup_array_index through descriptors or the prototype.
    access::guard_dense_elements(rec, list)?;
    let one = rec.kint(1)?;
    let next = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), index.0, one.0)?;
    let items_ref = rec.emit(IrOp::FLOAD, IrType::PTR, list.0, Field::ListItems as u16)?;
    let at = access::aref(rec, items_ref, position)?;
    let item = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
    store_field(rec, it, ARRAY_ITER_INDEX, next)?;
    Ok(Some(item))
}
