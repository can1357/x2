//! Stdlib leaves for JS calls. The property recorder owns lookup; the call always guards
//! the value that lookup actually selected, including aliases and prototype overrides.

mod tier2;

use core::ops::Range;

use abi::Value;
use compiler::CodeFlags;
use objects::descr::{self, NativeEntry};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::Gc;
use vm::js_runtime::{JsLeaf, js_leaf_primitive};

use super::{Abort, Insn, RecResult, Recorder, as_float, guard_target, helpers, runtime, value_ref};
use crate::helpers::natives;
use crate::ir::ops::{FPM_CEIL, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, XLOAD_READONLY, conv_mode};
use crate::ir::{Field, IrOp, IrRef, IrType};
use crate::record::{access, iter_first, join, js};

/// Try an exact native leaf with the interpreter's effective positional call window.
pub(super) fn record(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    mut args: Range<usize>,
    fuse: bool,
) -> RecResult<bool> {
    if !rec.code().has_flags(CodeFlags::JS) {
        return Ok(false);
    }
    let Some(entry) = descr::native_entry(callee) else { return Ok(false) };
    // The fusions with neighbouring bytecode read the call's own window (`insn.b` the
    // receiver), which a target unpacked from `Function.prototype.call` does not have.
    let positional_next = fuse && matches!(entry, NativeEntry::Bound { def, bound }
        if bound.is_none() && def.js_receiver && def.name == "next" && !args.is_empty()
            && vm::js_runtime::collection_next_def(runtime(rec), rec.value(args.start), def));
    let leaf = if positional_next { JsLeaf::IteratorNext }
        else if let Some(leaf) = JsLeaf::of(callee) { leaf }
        else { return Ok(false) };
    let recv_slot = if positional_next || leaf.takes_positional_this() || matches!(entry, NativeEntry::Unbound { .. }) {
        let Some(slot) = args.next() else { return Ok(false) };
        Some(slot)
    } else {
        None
    };
    let receiver = if let Some(slot) = recv_slot {
        rec.value(slot)
    } else if let NativeEntry::Bound { bound, .. } = entry {
        bound
    } else {
        return Ok(false);
    };
    if let NativeEntry::Unbound { owner, .. } = entry
        && !descr::receiver_fits(runtime(rec).type_of(receiver), owner)
    {
        return Ok(false);
    }
    if matches!(leaf, JsLeaf::StringSubstring | JsLeaf::ParseInt | JsLeaf::ObjectIs
        | JsLeaf::Pow | JsLeaf::Sign | JsLeaf::Hypot | JsLeaf::Random)
    {
        let def = match entry { NativeEntry::Bound { def, .. } | NativeEntry::Unbound { def, .. } => def };
        return tier2::record(rec, insn, (callee_slot, callee, def), leaf, recv_slot, args);
    }
    if leaf == JsLeaf::ReflectGet && args.len() != 2 { return Ok(false); }
    if leaf == JsLeaf::StringLocaleCompare && args.len() != 1 {
        // Locales and options change collation and may have observable getters.
        return Ok(false);
    }
    let limit = leaf.arg_limit();
    if let Some(limit) = limit {
        args.end = args.end.min(args.start + limit);
    }
    if leaf == JsLeaf::StringSplit && args.len() == 1 && let Some(slot) = recv_slot
        && let Some((proto, dict_field, program_field, payload)) =
            vm::js_runtime::regexp_split_miss_plan(runtime(rec), rec.value(args.start), receiver)
    {
        let re = rec.get(args.start)?;
        let class = runtime(rec).type_of(rec.value(args.start));
        let class_ref = rec.kobj(class.value(runtime(rec)))?;
        // Read the literal producer's physical trailing fields, after any inline slots.
        if !re.is_const() && rec.ir().op(re) == IrOp::NEWOBJ && rec.ir().ins(re).op1 == class_ref.0
            && let Some(layout) = objects::instance::fresh_layout(class)
        {
            let def = match entry { NativeEntry::Bound { def, .. } | NativeEntry::Unbound { def, .. } => def };
            guard_target(rec, callee_slot, callee, def)?;
            let text = rec.get(slot)?;
            if rec.ty(text) != IrType::STR { return Ok(false); }
            helpers::guard_unobserved_allocs(rec)?;
            access::guard_shape(rec, re, rec.value(args.start), class.version.get())?;
            let root = rec.kobj(proto.value(runtime(rec)))?;
            access::guard_keys_version(rec, root, Some(proto), proto.keys_version.get())?;
            for (field, expected) in [(dict_field, Value::UNBOUND), (program_field, payload)] {
                let index = u16::try_from(layout.capacity + field as usize).map_err(|_| Abort("regexp field index"))?;
                let at = rec.emit(IrOp::IREF, IrType::PTR, re.0, index)?;
                let live = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
                let expected = rec.constant(expected)?;
                let expected = rec.boxed(expected)?;
                rec.guard(IrOp::EQ, live, expected)?;
            }
            let program = rec.kobj(payload)?;
            let miss = helpers::call(rec, natives::JS_REGEXP_SPLIT_MISS, &[program, text])?;
            let one = rec.ki64(1)?;
            rec.guard(IrOp::EQ, miss, one)?;
            let result = access::new_list(rec, &[text])?;
            rec.set(insn.a, result);
            return Ok(true);
        }
    }
    let value = |index| args.clone().nth(index).map_or(Value::UNDEFINED, |s| rec.value(s));
    let accepts = if leaf == JsLeaf::DeepEquals {
        args.len() >= 2 && vm::js_runtime::try_deep_equals(runtime(rec), value(0), value(1), value(2)).is_some()
    } else if leaf == JsLeaf::ReflectGet {
        value(0).is_dict() && value(1).is_str()
    } else if matches!(leaf, JsLeaf::Min | JsLeaf::Max) {
        args.clone().all(|slot| js_leaf_primitive(rec.value(slot)))
    } else {
        leaf.accepts(runtime(rec), receiver, value(0), value(1))
    };
    // A global or sticky `RegExp` step writes `lastIndex`: the call goes through the leaf's
    // storing entry, which the trace treats as a store.
    let storing = !accepts && leaf.stores(runtime(rec), receiver, value(0));
    let accepts = accepts || storing;
    if !accepts {
        return Ok(false);
    }
    // Collection leaves run on the receiver's table, an iterator step on the exact iterator;
    // a receiver that cannot be guarded that way takes the generic call.
    let on_receiver = leaf.collection() || leaf == JsLeaf::IteratorNext;
    if on_receiver && !access::js_table_fits(rec, leaf, receiver) {
        return Ok(false);
    }

    if matches!(leaf, JsLeaf::StringPadStart | JsLeaf::StringPadEnd) {
        rec.begin_run()?;
    }

    // The identity fixes any bound receiver; the definition word fixes the operation.
    let def = match entry {
        NativeEntry::Bound { def, .. } | NativeEntry::Unbound { def, .. } => def,
    };
    guard_target(rec, callee_slot, callee, def)?;
    // `map.set(k, (map.get(k) ?? 0) + 1)` and its spellings: one counter step.
    if matches!(leaf, JsLeaf::MapGet | JsLeaf::MapHas)
        && args.len() == 1
        && let Some(slot) = recv_slot
        && crate::record::js::counter::map_counter(rec, insn, leaf, (slot, receiver), args.start)?
    {
        return Ok(true);
    }
    if positional_next {
        iter_first::observe_step(rec, insn, receiver, callee, def);
    }
    if let Some(text) = recv_slot
        && ((leaf == JsLeaf::StringMatch && args.len() == 1) || (leaf == JsLeaf::StringReplace && args.len() == 2))
        && let Some(result) = fresh_regexp(rec, text, args.clone(), leaf == JsLeaf::StringReplace)?
    {
        rec.set(insn.a, result);
        return Ok(true);
    }
    if fuse && leaf == JsLeaf::StringSplit && args.len() == 1
        // A following .length or .join has its own allocation-free fusion.
        && crate::record::decode(rec.code(), insn.next).is_some_and(|next| {
            next.b != insn.a || !matches!(next.op, abi::Op::JS_GET_PROP | abi::Op::JS_LOAD_METHOD)
        })
        && let (Some(slot), Some(source), Some(separator)) = (
            recv_slot, Gc::<Str>::exact(receiver), Gc::<Str>::exact(rec.value(args.start)),
        )
        && string::len(separator) != 0 && !runtime(rec).heap().alloc_observed()
        && string::utf16_find::<false>(source, separator, 0).is_none()
        && let Some(protos) = vm::js_runtime::string_split_prototypes(runtime(rec))
    {
        let s = rec.get(slot)?;
        let needle = rec.get(args.start)?;
        let s = access::slice_typed(rec, s, IrType::STR)?;
        let needle = access::slice_typed(rec, needle, IrType::STR)?;
        // Nonempty and absent is proved by indexOf == -1 (empty always hits).
        // On a hit retry split, including captures, limits and any overrides.
        for proto in protos {
            let object = rec.kobj(proto.value(runtime(rec)))?;
            access::guard_keys_version(rec, object, Some(proto), proto.keys_version.get())?;
        }
        helpers::guard_unobserved_allocs(rec)?;
        let zero = rec.ki64(0)?;
        let at = helpers::call(rec, natives::JS_STR_INDEX_OF, &[s, needle, zero])?;
        let missing = rec.ki64(-1)?;
        rec.guard(IrOp::EQ, at, missing)?;
        let only = access::new_list(rec, &[s])?;
        rec.set(insn.a, only);
        return Ok(true);
    }
    let result = if leaf == JsLeaf::ReflectGet {
        let Some(result) = crate::record::js::reflect_get(rec, args.start, args.start + 1)? else { return Ok(false); };
        result
    } else if let Some(result) = string_range_leaf(rec, insn, leaf, recv_slot, args.clone(), fuse)? {
        result
    } else if let Some(result) = inline_math(rec, leaf, args.clone())? {
        result
    } else if let Some(result) = inline_receiver(rec, leaf, recv_slot, receiver, args.clone())? {
        result
    } else {
        let this = if let Some(slot) = recv_slot {
            value_ref(rec, slot)?
        } else {
            rec.constant(receiver)?
        };
        let selector = rec.ki64(leaf as i64)?;
        let result = if limit.is_none() {
            variadic(rec, leaf, selector, this, recv_slot, args)?
        } else if leaf == JsLeaf::DeepEquals {
            let [a, b, strict] = operands(rec, args)?;
            helpers::call(rec, natives::JS_DEEP_EQUALS, &[a, b, strict])?
        } else if leaf == JsLeaf::StringReplace {
            let [pattern, replacement] = operands(rec, args)?;
            helpers::call(rec, natives::JS_REGEXP_REPLACE, &[this, pattern, replacement])?
        } else if matches!(leaf, JsLeaf::ArrayIncludes | JsLeaf::ArrayIndexOf | JsLeaf::ArrayLastIndexOf) {
            let from_given = args.len() >= 2;
            let [needle, from] = operands(rec, args)?;
            let from = if from_given { from } else { rec.kval(Value::MISSING)? };
            helpers::call(rec, natives::JS_ARRAY_SEARCH, &[selector, this, needle, from])?
        } else if leaf == JsLeaf::ArrayShift {
            helpers::call(rec, natives::JS_ARRAY_SHIFT, &[this])?
        } else if leaf == JsLeaf::ArrayPop {
            helpers::call(rec, natives::JS_ARRAY_POP, &[this])?
        } else if on_receiver {
            on_table(rec, insn, leaf, (recv_slot, receiver), this, selector, args)?
        } else if let (JsLeaf::ArrayJoin, Some(slot)) = (leaf, recv_slot)
            && let Some(result) = join::js_record(rec, slot, args.clone())?
        {
            result
        } else {
            let can_count = leaf == JsLeaf::StringSplit && args.len() <= 1;
            let [a0, a1] = operands(rec, args)?;
            if can_count { crate::record::split_count::js_producer(rec, insn, this, a0); }
            if can_count { crate::record::split_join::js_producer(rec, insn, this, a0)?; }
            crate::record::case_eq::js_producer(rec, insn, leaf, this);
            // A candidate registered above rolls back whatever is recorded from here on.
            match join::js_case(rec, leaf, this)? {
                Some(result) => result,
                None => {
                    let id = if storing { natives::JS_LEAF_STORE } else { natives::JS_LEAF };
                    helpers::call(rec, id, &[selector, this, a0, a1])?
                }
            }
        };
        if rec.ty(result) == IrType::VAL {
            let unbound = rec.kval(Value::UNBOUND)?;
            rec.guard(IrOp::NE, result, unbound)?;
        }
        result
    };
    rec.set(insn.a, result);
    Ok(true)
}

/// Records a JS native leaf with operands loaded from an apply source, not a bytecode
/// window. Helpers which decline do so before any mutation or observable conversion.
pub(super) fn packed(
    rec: &mut Recorder,
    target: Value,
    mut args: &[super::apply::Argument],
) -> RecResult<Option<IrRef>> {
    use JsLeaf::*;
    let Some(leaf) = JsLeaf::of(target) else { return Ok(None) };
    if leaf.collection() || matches!(leaf, IteratorNext | DeepEquals | ReflectGet)
    {
        return Ok(None);
    }
    let receiver = if leaf.takes_positional_this() {
        let Some((this, rest)) = args.split_first() else { return Ok(None) };
        args = rest;
        Some(*this)
    } else {
        None
    };
    let seen = receiver.map_or(Value::NONE, |arg| arg.0);
    let value = |i: usize| args.get(i).map_or(Value::UNDEFINED, |arg| arg.0);
    if matches!(leaf, Min | Max) {
        if !args.iter().all(|arg| js_leaf_primitive(arg.0)) {
            return Ok(None);
        }
        if let Some(result) = inline_extrema(rec, leaf, args.len(), |_, i| value(i), |rec, i| {
            args[i].typed(rec, crate::record::value_type(value(i)))
        })? {
            return Ok(Some(result));
        }
    } else if (leaf == StringLocaleCompare && args.len() != 1)
        || !leaf.accepts(runtime(rec), seen, value(0), value(1))
    {
        return Ok(None);
    }
    if leaf == ArrayPush && !args.is_empty()
        && let Some(items) = Gc::<List>::exact(seen)
        && items.header().aux() & !list::JS_PROPERTIES == 0
        && list::len(items) + args.len() <= list::capacity(items)
        && u32::try_from(list::capacity(items)).is_ok()
    {
        // Named properties (a token list's `links`) live past the `cap` item words and do not
        // change what `push` does: only holes and write restrictions keep the native.
        let items = receiver.expect("push receiver").typed(rec, IrType::LIST)?;
        let aux = rec.emit(IrOp::FLOAD, IrType::U32, items.0, Field::HdrAux as u16)?;
        let others = access::k32(rec, !list::JS_PROPERTIES)?;
        let restricted = rec.emit(IrOp::BAND, IrType::U32, aux.0, others.0)?;
        let zero = access::k32(rec, 0)?;
        rec.guard(IrOp::EQ, restricted, zero)?;
        let capacity = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListCap as u16)?;
        let max = rec.ki64(i64::from(u32::MAX))?;
        rec.guard(IrOp::ULE, capacity, max)?;
        let mut values = [IrRef::NONE; vm::js_runtime::apply::MAX_PACKED_APPLY];
        for (r, &arg) in values.iter_mut().zip(args) {
            *r = if super::is_number(arg.0) {
                arg.typed(rec, crate::record::value_type(arg.0))?
            } else {
                arg.1
            };
        }
        access::append_many_with_room(rec, items, &values[..args.len()])?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListLen as u16)?;
        return rec.emit(IrOp::CONV, IrType::INT, len.0, conv_mode(IrType::I64, IrType::INT)).map(Some);
    }
    let selector = rec.ki64(leaf as i64)?;
    let undef = rec.kval(Value::UNDEFINED)?;
    let this = receiver.map_or(undef, |arg| arg.1);
    let operand = |i: usize| args.get(i).map_or(undef, |arg| arg.1);
    let result = if matches!(leaf, Min | Max | ArrayPush | ArrayUnshift) && args.len() <= 3 {
        let count = rec.ki64(args.len() as i64)?;
        let (a, b, c) = (operand(0), operand(1), operand(2));
        match leaf {
            ArrayPush => helpers::call(rec, natives::JS_ARRAY_PUSH, &[count, this, a, b, c])?,
            ArrayUnshift => helpers::call(rec, natives::JS_ARRAY_UNSHIFT, &[count, this, a, b, c])?,
            _ => helpers::call(rec, natives::JS_EXTREME, &[selector, count, a, b, c])?,
        }
    } else if matches!(leaf, ArrayPush | ArrayUnshift) {
        // Allocation is observable. A decline after creating the temporary tuple must
        // not retry the apply; leave the wide mutation to the interpreter.
        return Ok(None);
    } else if matches!(leaf, Min | Max) {
        let mut values = [IrRef::NONE; vm::js_runtime::apply::MAX_PACKED_APPLY];
        for (r, arg) in values.iter_mut().zip(args) { *r = arg.primitive(rec)?; }
        let mut best = rec.kflt(if leaf == Min { f64::INFINITY } else { f64::NEG_INFINITY })?;
        for &arg in &values[..args.len()] {
            let boxed = helpers::call(rec, natives::JS_PRIMITIVE_NUMBER, &[arg])?;
            let n = rec.emit(IrOp::UNBOX, IrType::FLT.guarded(), boxed.0, 0)?;
            best = helpers::call(rec, natives::JS_EXTREME_STEP, &[selector, best, n])?;
        }
        return Ok(Some(best));
    } else {
        match leaf {
            ArrayIncludes | ArrayIndexOf | ArrayLastIndexOf => {
                let from = if args.len() >= 2 { operand(1) } else { rec.kval(Value::MISSING)? };
                helpers::call(rec, natives::JS_ARRAY_SEARCH, &[selector, this, operand(0), from])?
            }
            ArrayShift => helpers::call(rec, natives::JS_ARRAY_SHIFT, &[this])?,
            ArrayPop => helpers::call(rec, natives::JS_ARRAY_POP, &[this])?,
            StringReplace => helpers::call(rec, natives::JS_REGEXP_REPLACE, &[this, operand(0), operand(1)])?,
            _ => helpers::call(rec, natives::JS_LEAF, &[selector, this, operand(0), operand(1)])?,
        }
    };
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, result, unbound)?;
    Ok(Some(result))
}

/// Execute a freshly initialized literal using its immutable program (a `match`, or with
/// `replace` a `replace`). An escaping wrapper still materializes; otherwise object sinking
/// removes it.
fn fresh_regexp(rec: &mut Recorder, text_slot: usize, args: Range<usize>, replace: bool) -> RecResult<Option<IrRef>> {
    use vm::js_runtime::RegExpFreshOp as FreshOp;
    let Some(object) = rec.peek(args.start) else { return Ok(None) };
    if object.is_const() || rec.ir().op(object) != IrOp::NEWOBJ { return Ok(None); }
    // A known Latin-1 replacement without `$` cannot invoke a replacer or substitute
    // captures. A different dynamic string must take its normal path.
    let mut literal = None;
    let op = if replace {
        let Some(r) = rec.peek(args.start + 1).filter(|r| r.is_const()) else { return Ok(None) };
        let Some(text) = rec.ir().const_bits(r).and_then(|bits| Gc::<Str>::exact(Value::from_bits(bits)))
        else {
            return Ok(None);
        };
        if !string::narrow_units(&text).is_some_and(|bytes| !bytes.contains(&b'$')) {
            return Ok(None);
        }
        let short = Gc::<Str>::exact(rec.value(text_slot))
            .is_some_and(|s| string::narrow_units(&s).is_some_and(|b| b.len() <= 64));
        literal = Some(text);
        // Deleting class runs from a short subject needs no span list (`fresh_delete`).
        let delete = string::len(text) == 0
            && short
            && vm::js_runtime::regexp_fresh_op_plan(runtime(rec), rec.value(args.start), FreshOp::Delete)
                .is_some();
        if delete { FreshOp::Delete } else { FreshOp::Replace }
    } else {
        FreshOp::Match
    };
    let pattern = rec.value(args.start);
    let Some((proto, fields)) = vm::js_runtime::regexp_fresh_op_plan(runtime(rec), pattern, op)
        else { return Ok(None); };
    let class = runtime(rec).type_of(pattern);
    let ty = class.value(runtime(rec));
    let ir = rec.ir();
    if ir.const_bits(ir.ins(object).ref1()) != Some(ty.to_bits()) { return Ok(None); }
    // Only the four literal initialization stores may have happened. Reject
    // all intervening calls and stores, including a later write to lastIndex.
    let mut expected = fields.iter();
    for i in (object.0 + 1)..ir.nins().0 {
        let ins = ir.ins(IrRef(i));
        let op = ins.op();
        if op == IrOp::ISTORE {
            let at = ir.ins(ins.ref1());
            let Some(&(field, value)) = expected.next() else { return Ok(None) };
            if at.op() != IrOp::IREF || at.ref1() != object || at.op2 != field
                || ir.const_bits(ins.ref2()) != Some(value.to_bits()) { return Ok(None); }
        } else if op.is_memory_store() || op.is_atomic() || op.is_call_point() || op == IrOp::POLL { return Ok(None); }
    }
    if expected.next().is_some() { return Ok(None); }
    let text = rec.get(text_slot)?;
    if rec.ty(text) != IrType::STR { return Ok(None); }
    let klass = rec.kobj(ty)?;
    let version = class.version.get();
    crate::deps::guard_version(rec, ty, klass, Field::TypeVersion, version, version)?;
    let root = rec.kobj(proto.value(runtime(rec)))?;
    access::guard_keys_version(rec, root, Some(proto), proto.keys_version.get())?;
    let [_, _, (_, payload), _] = fields; // source, flags, program, lastIndex
    let program = rec.kobj(payload)?;
    let program = rec.boxed(program)?;
    let result = match op {
        FreshOp::Match => helpers::call(rec, natives::JS_LITERAL_MATCH, &[program, text])?,
        FreshOp::Delete => helpers::call(rec, natives::JS_LITERAL_DELETE, &[program, text])?,
        FreshOp::Replace => {
            let literal = literal.ok_or(Abort("replace without its literal"))?;
            let literal = rec.kobj(literal.value(runtime(rec)))?;
            helpers::call(rec, natives::JS_LITERAL_REPLACE, &[program, text, literal])?
        }
    };
    if op != FreshOp::Match {
        let unbound = rec.kval(Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, unbound)?;
    }
    Ok(Some(result))
}

/// These string calls need neither the general JS argument window nor a replay
/// check in the helper. Guard *before* the allocation/search; object coercions
/// and noninteger positions keep the ordinary call.
fn string_range_leaf(
    rec: &mut Recorder, insn: &Insn, leaf: JsLeaf, recv_slot: Option<usize>, args: Range<usize>, fuse: bool,
) -> RecResult<Option<IrRef>> {
    if !matches!(leaf, JsLeaf::StringSlice | JsLeaf::StringIncludes) { return Ok(None); }
    let Some(slot) = recv_slot else { return Ok(None) };
    let includes = leaf == JsLeaf::StringIncludes;
    let mut bounds = args.clone();
    if includes && bounds.next().is_none_or(|slot| !rec.value(slot).is_str()) { return Ok(None); }
    if !bounds.all(|slot| rec.value(slot).is_int() || rec.value(slot).is_undefined()) {
        return Ok(None);
    }
    let source = rec.get(slot)?;
    let [first, second] = operands(rec, args.clone())?;
    if !includes && fuse {
        crate::record::slice_use::js_producer(rec, insn, leaf, source, [first, second]);
    }
    let source = access::slice_typed(rec, source, IrType::STR)?;
    let bound = |rec: &mut Recorder, index: usize, operand: IrRef, default: i64| -> RecResult<IrRef> {
        let observed = args.clone().nth(index).map_or(Value::UNDEFINED, |slot| rec.value(slot));
        crate::record::slice_use::js_bound(rec, (operand, observed), default)
    };
    if includes {
        let needle = access::slice_typed(rec, first, IrType::STR)?;
        let pos = bound(rec, 1, second, 0)?;
        helpers::call(rec, natives::JS_STR_INCLUDES, &[source, needle, pos]).map(Some)
    } else if let Some(text) = Gc::<Str>::exact(rec.value(slot)).filter(|&text| string::unit_width(text) == 1) {
        // One byte per unit: UTF-16 offsets are unit indices, so the trace clamps the bounds
        // itself (specialized on their observed signs) and only the cut is a call.
        let contents = join::contents(rec, source);
        let state = rec.emit(IrOp::FLOAD, IrType::U32, contents.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let wide = rec.ki64(6)?;
        let width = rec.emit(IrOp::BAND, IrType::I64, state.0, wide.0)?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::EQ, width, zero)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, contents.0, Field::StrLength as u16)?;
        let len_now = string::len(text);
        let mut ends = [zero, len];
        for (index, (end, operand)) in ends.iter_mut().zip([first, second]).enumerate() {
            let observed = args.clone().nth(index).map_or(Value::UNDEFINED, |slot| rec.value(slot));
            if observed.is_undefined() {
                // The default bound; a present `undefined` argument is guarded as one.
                crate::record::slice_use::js_bound(rec, (operand, observed), 0)?;
            } else {
                *end = access::unit_bound(rec, (operand, observed), len, len_now, *end)?;
            }
        }
        let [lo, hi] = ends;
        // A reversed interval selects nothing.
        let hi = rec.emit(IrOp::MAX, IrType::I64, hi.0, lo.0)?;
        helpers::call(rec, natives::JS_STR_RANGE, &[source, lo, hi]).map(Some)
    } else {
        let start = bound(rec, 0, first, 0)?;
        let end = bound(rec, 1, second, i64::MAX)?;
        helpers::call(rec, natives::JS_STR_SLICE, &[source, start, end]).map(Some)
    }
}

/// A collection leaf on the exact `Map`/`Set` `receiver` (in slot `recv_slot`, or bound), run
/// on the receiver's table: the receiver's exact class and its table's class are guarded here
/// ([`access::js_table`]), so the helper only normalizes the key and touches the table.
/// `next()` of an exact Map/Set iterator likewise guards the iterator's class. A set or add evaluates to the
/// receiver `this`; the caller guards the other results' `UNBOUND` (a declined key).
fn on_table(
    rec: &mut Recorder,
    insn: &Insn,
    leaf: JsLeaf,
    receiver: (Option<usize>, Value),
    this: IrRef,
    selector: IrRef,
    args: Range<usize>,
) -> RecResult<IrRef> {
    use JsLeaf::*;
    if leaf == IteratorNext {
        let class = JsLeaf::iterator_class(runtime(rec), receiver.1).ok_or(Abort("not a Map/Set iterator"))?;
        let iterator = access::receiver_object(rec, receiver)?;
        access::guard_type_is(rec, iterator, class)?;
        return helpers::call(rec, natives::JS_TABLE_ITER_NEXT, &[iterator]);
    }
    let id = match leaf {
        MapGet | MapHas | SetHas | WeakMapGet | WeakMapHas | WeakSetHas => natives::JS_TABLE_READ,
        MapSet | SetAdd | WeakMapSet | WeakSetAdd => natives::JS_TABLE_STORE,
        MapDelete | SetDelete | WeakMapDelete | WeakSetDelete => natives::JS_TABLE_DELETE,
        MapKeys | MapValues | MapEntries | SetKeys | SetEntries => natives::JS_TABLE_ITER,
        _ => return Err(Abort("collection leaf without a table call")),
    };
    let table = access::js_table(rec, leaf, receiver)?;
    if matches!(leaf, MapKeys | MapValues | SetKeys) {
        let empty = vm::js_runtime::collection_size(runtime(rec), receiver.1)
            .is_some_and(|size| size.is_int() && size.as_int() == 0);
        iter_first::producer(rec, insn, table, leaf == MapValues, empty);
    }
    let pick = match leaf {
        MapKeys | SetKeys => Some(vm::js_runtime::IteratorPick::Keys),
        MapValues => Some(vm::js_runtime::IteratorPick::Values),
        MapEntries | SetEntries => Some(vm::js_runtime::IteratorPick::Entries),
        _ => None,
    };
    if let Some(pick) = pick
        && let Some(class) = JsLeaf::iterator_type(runtime(rec), matches!(leaf, MapKeys | MapValues | MapEntries))
        && !runtime(rec).heap().alloc_observed()
    {
        // A fresh iterator as the interpreter makes one, which the sink pass removes when
        // only the trace's steps see it: no allocation observer may miss it.
        helpers::guard_unobserved_allocs(rec)?;
        return crate::record::table_iter::make(rec, table, class, pick);
    }
    let [a0, a1] = operands(rec, args)?;
    let result = helpers::call(rec, id, &[selector, table, a0, a1])?;
    if !matches!(leaf, MapSet | SetAdd | WeakMapSet | WeakSetAdd) {
        return Ok(result);
    }
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, result, unbound)?;
    Ok(this)
}

fn operands<const N: usize>(rec: &mut Recorder, args: Range<usize>) -> RecResult<[IrRef; N]> {
    let mut values = [rec.kval(Value::UNDEFINED)?; N];
    for (dst, slot) in values.iter_mut().zip(args) {
        *dst = value_ref(rec, slot)?;
    }
    Ok(values)
}

fn variadic(
    rec: &mut Recorder,
    leaf: JsLeaf,
    selector: IrRef,
    this: IrRef,
    recv_slot: Option<usize>,
    args: Range<usize>,
) -> RecResult<IrRef> {
    let nargs = args.len();
    if nargs <= 3 {
        let count = rec.ki64(nargs as i64)?;
        let [a0, a1, a2] = operands(rec, args)?;
        return if leaf == JsLeaf::ArrayUnshift {
            helpers::call(rec, natives::JS_ARRAY_UNSHIFT, &[count, this, a0, a1, a2])
        } else if leaf == JsLeaf::ArrayPush {
            helpers::call(rec, natives::JS_ARRAY_PUSH, &[count, this, a0, a1, a2])
        } else {
            helpers::call(rec, natives::JS_EXTREME, &[selector, count, a0, a1, a2])
        };
    }

    if matches!(leaf, JsLeaf::ArrayPush | JsLeaf::ArrayUnshift) {
        // The mutation must reserve and commit the whole range at once. Keep its wider inputs
        // in a rooted tuple; no conditional exits can repeat this observable allocation.
        let receiver = rec.get(recv_slot.expect("array method receives this"))?;
        let mut values = Vec::with_capacity(nargs);
        for slot in args {
            values.push(value_ref(rec, slot)?);
        }
        let packed = access::new_tuple(rec, &values)?;
        return helpers::call(rec, natives::JS_ARRAY_PUSH_PACKED, &[selector, receiver, packed]);
    }

    // Coercions are checked before the reduction and run in argument order. In particular
    // encountering NaN must not skip a later conversion which throws.
    let mut values = Vec::with_capacity(nargs);
    for slot in args {
        values.push(rec.get(slot)?);
    }
    let mut best = rec.kflt(if leaf == JsLeaf::Min { f64::INFINITY } else { f64::NEG_INFINITY })?;
    for arg in values {
        let candidate = match rec.ty(arg) {
            IrType::INT | IrType::FLT => as_float(rec, arg)?,
            IrType::TRUE => rec.kflt(1.0)?,
            IrType::FALSE | IrType::NONE => rec.kflt(0.0)?,
            _ => {
                let boxed = helpers::call(rec, natives::JS_PRIMITIVE_NUMBER, &[arg])?;
                rec.emit(IrOp::UNBOX, IrType::FLT.guarded(), boxed.0, 0)?
            }
        };
        best = helpers::call(rec, natives::JS_EXTREME_STEP, &[selector, best, candidate])?;
    }
    Ok(best)
}

/// `ToUint32` followed by CLZ, without calling the runtime to coerce a double. A bounded
/// double only needs truncation. For a larger finite input, peel off its multiple of 2^32
/// with exact power-of-two scaling; the remaining integer always fits the checked `CONV`.
fn number_clz32(rec: &mut Recorder, slot: usize, value: Value) -> RecResult<IrRef> {
    let x = rec.get(slot)?;
    let integer = if value.is_float() {
        let observed = value.as_f64();
        if observed.is_nan() {
            rec.guard(IrOp::NE, x, x)?;
            return rec.kint(32);
        }
        // From 2^84 on, successive binary64 values are at least 2^32 apart. All have
        // zero low bits; either infinity converts to zero as well.
        const NO_LOW_BITS: f64 = (1_u128 << 84) as f64;
        if observed.abs() >= NO_LOW_BITS {
            let magnitude = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
            let limit = rec.kflt(NO_LOW_BITS)?;
            rec.guard(IrOp::GE, magnitude, limit)?;
            return rec.kint(32);
        }
        let truncated = rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_TRUNC)?;
        let residue = if observed.abs() >= (1_u64 << 46) as f64 {
            let inv = rec.kflt(1.0 / 4_294_967_296.0)?;
            let high = rec.emit(IrOp::MUL, IrType::FLT, truncated.0, inv.0)?;
            let high = rec.emit(IrOp::FPMATH, IrType::FLT, high.0, FPM_TRUNC)?;
            let scale = rec.kflt(4_294_967_296.0)?;
            let base = rec.emit(IrOp::MUL, IrType::FLT, high.0, scale.0)?;
            rec.emit(IrOp::SUB, IrType::FLT, truncated.0, base.0)?
        } else {
            truncated
        };
        rec.emit(IrOp::CONV, IrType::INT.guarded(), residue.0, conv_mode(IrType::FLT, IrType::INT))?
    } else {
        x
    };
    let raw = access::widen(rec, integer)?;
    let count = rec.emit(IrOp::CLZ, IrType::I64, raw.0, 32)?;
    rec.emit(IrOp::CONV, IrType::INT, count.0, conv_mode(IrType::I64, IrType::INT))
}

fn inline_extrema(
    rec: &mut Recorder,
    leaf: JsLeaf,
    count: usize,
    value: impl Fn(&Recorder, usize) -> Value,
    load: impl Fn(&mut Recorder, usize) -> RecResult<IrRef>,
) -> RecResult<Option<IrRef>> {
    let inf = if leaf == JsLeaf::Min { f64::INFINITY } else { f64::NEG_INFINITY };
    if count == 0 {
        return rec.kflt(inf).map(Some);
    }
    let op = if leaf == JsLeaf::Min { IrOp::MIN } else { IrOp::MAX };
    if (0..count).all(|i| value(rec, i).is_int()) {
        let mut best = load(rec, 0)?;
        for i in 1..count {
            let next = load(rec, i)?;
            best = rec.emit(op, IrType::INT, best.0, next.0)?;
        }
        return Ok(Some(best));
    }
    if !(0..count).all(|i| super::is_number(value(rec, i))) {
        return Ok(None);
    }
    // Python MIN/MAX IR is first-wins; JS propagates NaN and orders signed zeros.
    // The two agree if there are no NaNs and the final result is nonzero.
    let mut recorded = inf;
    for i in 0..count {
        let v = value(rec, i);
        let x = if v.is_int() { v.as_int() as f64 } else { v.as_f64() };
        recorded = leaf.extreme_step(recorded, x);
    }
    if !recorded.is_nan() && recorded != 0.0 {
        let first = load(rec, 0)?;
        let mut best = as_float(rec, first)?;
        rec.guard(IrOp::EQ, best, best)?;
        for i in 1..count {
            let x = load(rec, i)?;
            let x = as_float(rec, x)?;
            rec.guard(IrOp::EQ, x, x)?;
            best = rec.emit(op, IrType::FLT, best.0, x.0)?;
        }
        let zero = rec.kflt(0.0)?;
        rec.guard(IrOp::NE, best, zero)?;
        return Ok(Some(best));
    }

    let selector = rec.ki64(leaf as i64)?;
    let mut best = rec.kflt(inf)?;
    for i in 0..count {
        let candidate = load(rec, i)?;
        let candidate = as_float(rec, candidate)?;
        best = helpers::call(rec, natives::JS_EXTREME_STEP, &[selector, best, candidate])?;
    }
    Ok(Some(best))
}

fn inline_math(rec: &mut Recorder, leaf: JsLeaf, args: Range<usize>) -> RecResult<Option<IrRef>> {
    use JsLeaf::*;
    let is_number = |value: Value| value.is_int() || value.is_float();
    if matches!(leaf, Min | Max) {
        return inline_extrema(rec, leaf, args.len(), |rec, i| rec.value(args.start + i), |rec, i| rec.get(args.start + i));
    }
    if args.is_empty() {
        return if leaf == Clz32 { rec.kint(32).map(Some) } else { Ok(None) };
    }
    let first = args.start;
    let value = rec.value(first);
    let result = match leaf {
        Sqrt | Sin | Cos if is_number(value) => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            match leaf {
                Sqrt => rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_SQRT)?,
                Sin => helpers::call(rec, helpers::SIN, &[x])?,
                Cos => helpers::call(rec, helpers::COS, &[x])?,
                _ => unreachable!(),
            }
        }
        Floor | Ceil | Round | Trunc if value.is_int() => rec.get(first)?,
        Floor | Ceil | Trunc
            if value.is_float() && leaf.run_numeric(value.as_f64()).is_int() =>
        {
            // The interpreter's `number_value` makes an int of an integral result unless it
            // is -0 or -2^46 (the immediate range itself bounds the guarded conversion).
            let x = rec.get(first)?;
            let function = match leaf {
                Floor => FPM_FLOOR,
                Ceil => FPM_CEIL,
                _ => FPM_TRUNC,
            };
            let rounded = rec.emit(IrOp::FPMATH, IrType::FLT, x.0, function)?;
            let int = rec.emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                rounded.0,
                conv_mode(IrType::FLT, IrType::INT),
            )?;
            if leaf.run_numeric(value.as_f64()).as_int() == 0 {
                // `1 / -0` is -Infinity.
                let one = rec.kflt(1.0)?;
                let reciprocal = rec.emit(IrOp::DIV, IrType::FLT, one.0, rounded.0)?;
                let zero = rec.kflt(0.0)?;
                rec.guard(IrOp::GT, reciprocal, zero)?;
            } else {
                let zero = rec.kint(0)?;
                rec.guard(IrOp::NE, int, zero)?;
            }
            let lowest = rec.kint(-(1 << 46))?;
            rec.guard(IrOp::NE, int, lowest)?;
            int
        }
        Fround if is_number(value) => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            let bits = rec.emit(IrOp::F32PACK, IrType::U32, x.0, 0)?;
            rec.emit(IrOp::F32UNPACK, IrType::FLT, bits.0, 0)?
        }
        Floor | Ceil | Round | Trunc if is_number(value) => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            let selector = rec.ki64(leaf as i64)?;
            helpers::call(rec, natives::JS_NUMERIC_LEAF, &[selector, x])?
        }
        Abs if value.is_float() => {
            let x = rec.get(first)?;
            rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?
        }
        Abs if value.is_int() && Value::int(value.as_int().abs()).is_some() => {
            let x = rec.get(first)?;
            rec.emit(IrOp::ABS, IrType::INT.guarded(), x.0, 0)?
        }
        Imul if is_number(value) && args.len() >= 2 && is_number(rec.value(first + 1)) => {
            let lhs = rec.get(first)?;
            let rhs = rec.get(first + 1)?;
            let lhs = js::int32_input(rec, lhs)?;
            let rhs = js::int32_input(rec, rhs)?;
            let product = rec.emit(IrOp::MUL, IrType::I64, lhs.0, rhs.0)?;
            js::int32_result(rec, product)?
        }
        Clz32 if is_number(value) => number_clz32(rec, first, value)?,
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// A [`regexp_direct`] search tried at one start (`vm::js_runtime::regexp_start_reject`) that
/// the recording saw fail on a one-byte subject's first unit there: the trace decides it
/// without a call, the unit guarded outside the program's first-unit set (read from the
/// pinned payload's program), a stateful program's `lastIndex` reset to 0, and the miss
/// (`false`, or a `null` match). `None`, nothing emitted, for any other search.
fn regexp_start_miss(
    rec: &mut Recorder,
    leaf: JsLeaf,
    (receiver, text_slot, text): (Value, usize, IrRef),
    plan: &vm::js_runtime::RegExpDirectPlan,
    (start, at): (IrRef, IrRef),
) -> RecResult<Option<IrRef>> {
    let Some(reject) = vm::js_runtime::regexp_start_reject(plan.exact_fields[1].1) else { return Ok(None) };
    let Some(subject) = Gc::<Str>::exact(rec.value(text_slot)) else { return Ok(None) };
    let Some(bytes) = string::narrow_units(&subject) else { return Ok(None) };
    let observed = objects::instance::field(runtime(rec), receiver, plan.index_field);
    let from = if reject.sticky { observed.is_int().then(|| observed.as_int()) } else { Some(0) };
    let Some(from) = from.and_then(|from| usize::try_from(from).ok()) else { return Ok(None) };
    if !bytes.get(from).is_some_and(|&unit| reject.rejects(unit)) {
        return Ok(None);
    }
    let from = if reject.sticky { start } else { rec.ki64(0)? };
    let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
    let unit = access::latin1_unit_at(rec, text, len, from)?;
    // Bit `unit & 63` of mask word `unit >> 6`.
    let six = rec.ki64(6)?;
    let word = rec.emit(IrOp::BSHR, IrType::I64, unit.0, six.0)?;
    let three = rec.ki64(3)?;
    let offset = rec.emit(IrOp::BSHL, IrType::I64, word.0, three.0)?;
    let mask = access::kptr(rec, core::ptr::from_ref(reject.mask) as usize)?;
    let word_at = rec.emit(IrOp::ADD, IrType::PTR, mask.0, offset.0)?;
    let word = rec.emit(IrOp::XLOAD, IrType::I64, word_at.0, 3 | XLOAD_READONLY)?;
    let shifted = rec.emit(IrOp::BSHR, IrType::I64, word.0, unit.0)?;
    let one = rec.ki64(1)?;
    let bit = rec.emit(IrOp::BAND, IrType::I64, shifted.0, one.0)?;
    let zero = rec.ki64(0)?;
    rec.guard(IrOp::EQ, bit, zero)?;
    if plan.stateful {
        let reset = access::narrow(rec, zero)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, reset.0)?;
    }
    let miss = if leaf == JsLeaf::RegExpExec { Value::NONE } else { Value::from_bool(false) };
    rec.constant(miss).map(Some)
}

/// An intrinsic `test` or `exec` of a plain `RegExp` on a string, run by the trace itself under
/// a `vm::js_runtime::regexp_direct_plan`: the class and its version (the `exec` a `test`
/// looks up), no instance dict, the compiled payload by identity (the program and flags), and
/// `lastIndex` an immediate integer read in place. A `test` is the payload's match end
/// (`js_regexp_match_end`, which allocates nothing) and, for a global or sticky program, the
/// trace's own store of the new `lastIndex` (the end, or 0); an `exec` builds its match array
/// in `js_regexp_exec`, which writes a stateful program's `lastIndex` itself.
fn regexp_direct(
    rec: &mut Recorder,
    leaf: JsLeaf,
    receiver: (Option<usize>, Value),
    text_slot: usize,
    plan: &vm::js_runtime::RegExpDirectPlan,
    capacity: u32,
) -> RecResult<IrRef> {
    let object = access::receiver_object(rec, receiver)?;
    let version = runtime(rec).type_of(receiver.1).version.get();
    access::guard_shape(rec, object, receiver.1, version)?;
    for (field, expected) in plan.exact_fields {
        let at = access::field_ref(rec, object, capacity, field)?;
        let live = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
        let expected = rec.constant(expected)?;
        let expected = rec.boxed(expected)?;
        rec.guard(IrOp::EQ, live, expected)?;
    }
    // ToLength(Get(re, "lastIndex")) calls nothing for an immediate integer; any other value
    // (a `valueOf` hook) exits.
    let at = access::field_ref(rec, object, capacity, plan.index_field)?;
    let index = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let index = rec.emit(IrOp::UNBOX, IrType::INT.guarded(), index.0, 0)?;
    let start = access::widen(rec, index)?;
    let text = rec.get(text_slot)?;
    let text = access::slice_typed(rec, text, IrType::STR)?;
    if let Some(miss) = regexp_start_miss(rec, leaf, (receiver.1, text_slot, text), plan, (start, at))? {
        return Ok(miss);
    }
    if leaf == JsLeaf::RegExpExec {
        // The match array kept virtual, when the program's groups fit the positions buffer.
        let observed = objects::instance::field(runtime(rec), receiver.1, plan.index_field);
        if let Some(subject) = Gc::<Str>::exact(rec.value(text_slot))
            && observed.is_int()
            && let Some(result) = crate::record::js::regexp_match::exec(
                rec,
                plan.exact_fields[1].1,
                (text, subject),
                (index, observed.as_int()),
                start,
                at,
                plan.stateful,
            )?
        {
            return Ok(result);
        }
        let id = if plan.stateful { natives::JS_REGEXP_EXEC_STORE } else { natives::JS_REGEXP_EXEC };
        return helpers::call(rec, id, &[object, text, start]);
    }
    let payload = rec.constant(plan.exact_fields[1].1)?;
    let payload = rec.boxed(payload)?;
    let end = helpers::call(rec, natives::JS_REGEXP_MATCH_END, &[payload, text, start])?;
    let zero = rec.ki64(0)?;
    let matched = rec.emit(IrOp::CMPLE, IrType::BOOL, zero.0, end.0)?;
    if plan.stateful {
        let pair = rec.emit(IrOp::CARG, IrType::NIL, end.0, zero.0)?;
        let next = rec.emit(IrOp::SELECT, IrType::I64, matched.0, pair.0)?;
        let next = access::narrow(rec, next)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, next.0)?;
    }
    Ok(matched)
}

/// Receiver leaves with an inline lowering: exact Map/Set probes, dense array push/pop and
/// `charCodeAt`/`codePointAt`/`charAt`/`at` of an int index into eligible inline string storage.
fn inline_receiver(
    rec: &mut Recorder,
    leaf: JsLeaf,
    recv_slot: Option<usize>,
    receiver: Value,
    args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    if leaf == JsLeaf::RegExpTest && args.len() == 1
        && let Some(plan) = vm::js_runtime::regexp_test_plan(runtime(rec), receiver)
        && let Some(capacity) = access::instance_fields(runtime(rec), receiver, plan.index_field)
    {
        let object = access::receiver_object(rec, (recv_slot, receiver))?;
        let version = runtime(rec).type_of(receiver).version.get();
        helpers::guard_unobserved_allocs(rec)?;
        // The class/version fixes the intrinsic `exec` lookup. Unlike split or
        // replace, `test` need not prove the absence of any symbol protocols.
        access::guard_shape(rec, object, receiver, version)?;
        for (field, expected) in plan.exact_fields {
            let at = access::field_ref(rec, object, capacity, field)?;
            let live = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
            let expected = rec.constant(expected)?;
            let expected = rec.boxed(expected)?;
            rec.guard(IrOp::EQ, live, expected)?;
        }
        // ToLength(Get(re, "lastIndex")) is observable even for /x/. Allow
        // changes between integers, never a valueOf hook or a materialized dict.
        let at = access::field_ref(rec, object, capacity, plan.index_field)?;
        let index = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
        rec.emit(IrOp::UNBOX, IrType::INT.guarded(), index.0, 0)?;
        let text = rec.get(args.start)?;
        let text = access::slice_typed(rec, text, IrType::STR)?;
        let lo = rec.ki64(i64::from(plan.predicate.lo))?;
        let hi = rec.ki64(i64::from(plan.predicate.hi))?;
        return if let Some((min, max)) = plan.predicate.repeat {
            let min = rec.ki64(i64::from(min))?;
            let max = rec.ki64(i64::from(max))?;
            helpers::call(rec, natives::JS_REGEXP_RANGE_WHOLE, &[text, lo, hi, min, max]).map(Some)
        } else {
            helpers::call(rec, natives::JS_REGEXP_RANGE_SEARCH, &[text, lo, hi]).map(Some)
        };
    }
    if matches!(leaf, JsLeaf::RegExpTest | JsLeaf::RegExpExec) && args.len() == 1
        && Gc::<Str>::exact(rec.value(args.start)).is_some()
        && let Some(plan) = vm::js_runtime::regexp_direct_plan(runtime(rec), receiver, leaf == JsLeaf::RegExpTest)
        && let Some(capacity) = access::instance_fields(runtime(rec), receiver, plan.index_field)
    {
        return regexp_direct(rec, leaf, (recv_slot, receiver), args.start, &plan, capacity).map(Some);
    }
    if matches!(leaf, JsLeaf::MapGet | JsLeaf::MapHas | JsLeaf::MapSet | JsLeaf::SetHas
        | JsLeaf::SetAdd | JsLeaf::MapDelete | JsLeaf::SetDelete) {
        let mut args = args;
        let key = args.next();
        let value = args.next();
        return access::js_collection_probe(rec, leaf, (recv_slot, receiver), key, value);
    }
    let Some(slot) = recv_slot else {
        return Ok(None);
    };
    if matches!(leaf, JsLeaf::ArrayIncludes | JsLeaf::ArrayIndexOf | JsLeaf::ArrayLastIndexOf)
        && args.len() == 1
    {
        if rec.value(args.start).is_int()
            && let Some(found) = integer_search_table(rec, leaf, slot, receiver, args.start)?
        {
            return Ok(Some(found));
        }
        if let Some(found) = number_search(rec, leaf, slot, receiver, args.start)? {
            return Ok(Some(found));
        }
    }
    match leaf {
        JsLeaf::ArrayShift if Gc::<List>::exact(receiver).is_some_and(|l| list::len(l) <= 8) => {
            let n = list::len(Gc::<List>::exact(receiver).expect("observed array"));
            let items = rec.get(slot)?;
            access::guard_dense_list(rec, items)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListLen as u16)?;
            let size = rec.ki64(n as i64)?;
            rec.guard(IrOp::EQ, len, size)?;
            if n == 0 { return rec.kval(Value::UNDEFINED).map(Some); }
            let storage = rec.emit(IrOp::FLOAD, IrType::PTR, items.0, Field::ListItems as u16)?;
            let zero = rec.ki64(0)?;
            let mut to = access::aref(rec, storage, zero)?;
            let first = rec.emit(IrOp::ALOAD, IrType::VAL, to.0, 0)?;
            // Forward memmove, no guards or safepoints after the first store. Mutations
            // remain visible even if an exit follows shift but precedes a subsequent push.
            for i in 1..n {
                let index = rec.ki64(i as i64)?;
                let from = access::aref(rec, storage, index)?;
                let live = rec.emit(IrOp::ALOAD, IrType::VAL, from.0, 0)?;
                rec.emit(IrOp::ASTORE, IrType::NIL, to.0, live.0)?;
                to = from;
            }
            let shorter = rec.ki64(n as i64 - 1)?;
            let at = rec.emit(IrOp::FREF, IrType::PTR, items.0, Field::ListLen as u16)?;
            rec.emit(IrOp::FSTORE, IrType::NIL, at.0, shorter.0)?;
            if n > 1 { rec.emit(IrOp::OBAR, IrType::NIL, items.0, 0)?; }
            Ok(Some(first))
        }
        JsLeaf::ArrayIncludes if args.len() == 1 => {
            let Some(list) = Gc::<List>::exact(receiver) else { return Ok(None) };
            // Short observer/dependency lists repeatedly ask about the same
            // object. One matching slot proves membership, irrespective of the
            // other slots. Guard the slot, not the identity seen at recording.
            let target = rec.value(args.start);
            let n = list::len(list);
            if list.header().aux() != 0 || n > 8 || !target.is_heap() || target.is_str() {
                return Ok(None);
            }
            let index = (0..n).find(|&i| list::item_at(list, i) == Some(target));
            if n != 0 && index.is_none() { return Ok(None); }
            let items = rec.get(slot)?;
            access::guard_dense_list(rec, items)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListLen as u16)?;
            let Some(index) = index else {
                let zero = rec.ki64(0)?;
                rec.guard(IrOp::EQ, len, zero)?;
                return Ok(Some(crate::ir::IrBuf::kbool(false)));
            };
            let index = rec.ki64(index as i64)?;
            rec.guard(IrOp::ULT, index, len)?;
            let storage = rec.emit(IrOp::FLOAD, IrType::PTR, items.0, Field::ListItems as u16)?;
            let at = access::aref(rec, storage, index)?;
            let value = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
            let needle = rec.get_val(args.start)?;
            let needle = rec.boxed(needle)?;
            rec.guard(IrOp::EQ, value, needle)?;
            Ok(Some(crate::ir::IrBuf::kbool(true)))
        }
        JsLeaf::ArrayPush if args.len() == 1 && Gc::<List>::exact(receiver)
            .is_some_and(|items| list::len(items) < list::capacity(items)
                && list::capacity(items) <= u32::MAX as usize) => {
            let items = rec.get(slot)?;
            access::guard_dense_list(rec, items)?;
            // One loop-invariant guard: length < capacity (append) proves that
            // the new JS length fits both uint32 and an immediate. Never guard
            // the result after the observable append.
            let cap = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListCap as u16)?;
            let max = rec.ki64(i64::from(u32::MAX))?;
            rec.guard(IrOp::ULE, cap, max)?;
            let item = value_ref(rec, args.start)?;
            access::append(rec, receiver, items, item)?;
            let len = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListLen as u16)?;
            rec.emit(IrOp::CONV, IrType::INT, len.0, conv_mode(IrType::I64, IrType::INT)).map(Some)
        }
        JsLeaf::ArrayPop if Gc::<List>::exact(receiver).is_some_and(|items| list::len(items) > 0) => {
            let items = rec.get(slot)?;
            access::guard_dense_list(rec, items)?;
            access::pop_last(rec, items).map(Some)
        }
        JsLeaf::StringCharCodeAt | JsLeaf::StringCodePointAt => char_code_at(rec, leaf, slot, receiver, args),
        JsLeaf::StringCharAt | JsLeaf::StringAt => char_at(rec, leaf, slot, receiver, args),
        _ => Ok(None),
    }
}

/// A small stable dense integer array is its own lookup table. Guard its length and
/// every live word; LICM hoists the proof only if no potentially aliasing store runs.
/// An index table uses one nibble per candidate, 0 on misses and index+1 on hits. The
/// first and last nibble stay zero: clamping also handles out-of-domain needles.
fn integer_search_table(
    rec: &mut Recorder, leaf: JsLeaf, slot: usize, receiver: Value, needle_slot: usize,
) -> RecResult<Option<IrRef>> {
    let Some(items) = Gc::<List>::exact(receiver) else { return Ok(None) };
    let n = list::len(items);
    if items.header().aux() != 0 || !(1..=8).contains(&n) { return Ok(None); }
    let mut words = [0_i64; 8];
    for (i, word) in words[..n].iter_mut().enumerate() {
        let v = list::item_at(items, i).expect("observed index");
        if !v.is_int() { return Ok(None); }
        *word = v.as_int();
    }
    let words = &words[..n];
    let base = words.iter().min().copied().unwrap() - 1;
    if words.iter().any(|&v| v - base >= 15) { return Ok(None); }

    let array = rec.get(slot)?;
    access::guard_dense_list(rec, array)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, array.0, Field::ListLen as u16)?;
    let size = rec.ki64(n as i64)?;
    rec.guard(IrOp::EQ, len, size)?;
    let storage = rec.emit(IrOp::FLOAD, IrType::PTR, array.0, Field::ListItems as u16)?;
    let includes = leaf == JsLeaf::ArrayIncludes;
    let mut table = 0_i64;
    for (i, &value) in words.iter().enumerate() {
        let index = rec.ki64(i as i64)?;
        let at = access::aref(rec, storage, index)?;
        let live = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
        let expected = rec.kval(Value::int(value).expect("observed immediate"))?;
        rec.guard(IrOp::EQ, live, expected)?;
        let key = value - base;
        if includes {
            table |= 1 << key;
        } else {
            let shift = 4 * key;
            let mask = 15 << shift;
            if leaf == JsLeaf::ArrayLastIndexOf || table & mask == 0 {
                table = (table & !mask) | ((i as i64 + 1) << shift);
            }
        }
    }
    let needle = rec.get(needle_slot)?;
    let raw = access::widen(rec, needle)?;
    let base = rec.ki64(base)?;
    let offset = rec.emit(IrOp::SUB, IrType::I64, raw.0, base.0)?;
    let zero = rec.ki64(0)?;
    let limit = rec.ki64(15)?;
    let key = rec.emit(IrOp::MAX, IrType::I64, offset.0, zero.0)?;
    let key = rec.emit(IrOp::MIN, IrType::I64, key.0, limit.0)?;
    let table = rec.ki64(table)?;
    let one = rec.ki64(1)?;
    if includes {
        let bits = rec.emit(IrOp::BSHR, IrType::I64, table.0, key.0)?;
        let bit = rec.emit(IrOp::BAND, IrType::I64, bits.0, one.0)?;
        static BOOLS: [Value; 2] = [Value::FALSE, Value::TRUE];
        let values = access::kptr(rec, BOOLS.as_ptr().addr())?;
        let at = access::aref(rec, values, bit)?;
        return rec.emit(IrOp::ALOAD, IrType::BOOL, at.0, 0).map(Some);
    }
    let two = rec.ki64(2)?;
    let shift = rec.emit(IrOp::BSHL, IrType::I64, key.0, two.0)?;
    let bits = rec.emit(IrOp::BSHR, IrType::I64, table.0, shift.0)?;
    let code = rec.emit(IrOp::BAND, IrType::I64, bits.0, limit.0)?;
    let index = rec.emit(IrOp::SUB, IrType::I64, code.0, one.0)?;
    rec.emit(IrOp::CONV, IrType::INT, index.0, conv_mode(IrType::I64, IrType::INT)).map(Some)
}

/// `includes`/`indexOf`/`lastIndexOf` of a number on a dense exact array (no holes, no
/// indexed accessors: the guarded `hdr.aux` word is zero): one read-only scan of the item
/// words ([`natives::JS_DENSE_INCLUDES`], [`natives::JS_DENSE_INDEX`]) with the boxed needle.
/// Numbers compare numerically whatever their representation (an int item, an integral
/// float item); `includes` finds `NaN` (`SameValueZero`), the index searches never do; `-0`
/// equals `0`. Other items never equal a number. `None` for other receivers or needles.
fn number_search(
    rec: &mut Recorder,
    leaf: JsLeaf,
    slot: usize,
    receiver: Value,
    needle_slot: usize,
) -> RecResult<Option<IrRef>> {
    let dense = Gc::<List>::exact(receiver).is_some_and(|items| items.header().aux() == 0);
    let target = rec.value(needle_slot);
    if !dense || !(target.is_int() || target.is_float()) {
        return Ok(None);
    }
    let needle = rec.get(needle_slot)?;
    if !matches!(rec.ty(needle), IrType::INT | IrType::FLT) {
        return Ok(None);
    }
    let array = rec.get(slot)?;
    access::guard_dense_list(rec, array)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, array.0, Field::ListLen as u16)?;
    let storage = rec.emit(IrOp::FLOAD, IrType::PTR, array.0, Field::ListItems as u16)?;
    let needle = rec.boxed(needle)?;
    if leaf == JsLeaf::ArrayIncludes {
        return helpers::call(rec, natives::JS_DENSE_INCLUDES, &[storage, len, needle]).map(Some);
    }
    let last = rec.ki64(i64::from(leaf == JsLeaf::ArrayLastIndexOf))?;
    let index = helpers::call(rec, natives::JS_DENSE_INDEX, &[storage, len, needle, last])?;
    rec.emit(IrOp::CONV, IrType::INT, index.0, conv_mode(IrType::I64, IrType::INT)).map(Some)
}

/// `charAt`/`at` of an int index (`at` counts a negative one from the end). In range of an
/// inline Latin-1 string: the cached one-character string behind the proof `s[i]` uses. Out
/// of range of a string whose code points are its UTF-16 units (width at most 2): `""` or
/// `undefined` behind the range guard. Other cases keep the helper.
fn char_at(
    rec: &mut Recorder,
    leaf: JsLeaf,
    slot: usize,
    receiver: Value,
    args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(text) = Gc::<Str>::exact(receiver) else {
        return Ok(None);
    };
    let Some(arg) = args.clone().next() else {
        return Ok(None);
    };
    let at = rec.value(arg);
    let width = string::unit_width(text);
    if width > 2 || !at.is_int() {
        return Ok(None);
    }
    let len = string::len(text);
    let relative = leaf == JsLeaf::StringAt;
    let negative = relative && at.as_int() < 0;
    let hit = if relative {
        access::position(at.as_int(), len).is_some()
    } else {
        usize::try_from(at.as_int()).is_ok_and(|index| index < len)
    };
    if hit && width != 1 {
        return Ok(None);
    }
    let source = rec.get(slot)?;
    let index = rec.get(arg)?;
    if rec.ty(source) != IrType::STR || rec.ty(index) != IrType::INT {
        return Ok(None);
    }
    let source = join::contents(rec, source);
    if hit {
        let key = access::Key::Slot { key: index, negative };
        return access::latin1_str_item(rec, source, key).map(Some);
    }
    let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    let mask = rec.ki64(7)?;
    let bits = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let two = rec.ki64(2)?;
    rec.guard(IrOp::LE, bits, two)?;
    let length = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    let raw = rec.emit(IrOp::CONV, IrType::I64, index.0, conv_mode(IrType::INT, IrType::I64))?;
    // An unsigned compare also sends a negative `charAt` index (or `at` index past the
    // start) to the miss.
    let position = if relative {
        let zero = rec.ki64(0)?;
        rec.guard(if negative { IrOp::LT } else { IrOp::GE }, raw, zero)?;
        if negative {
            rec.emit(IrOp::ADD, IrType::I64, length.0, raw.0)?
        } else {
            raw
        }
    } else {
        raw
    };
    rec.guard(IrOp::ULE, length, position)?;
    if relative {
        rec.kval(Value::UNDEFINED).map(Some)
    } else {
        let empty = runtime(rec).shared().consts.empty_str;
        rec.kobj(empty).map(Some)
    }
}

/// Integer `charCodeAt` uses a layout-polymorphic unit load or the pure UTF-16
/// lookup. `codePointAt` shares only the Latin-1 load: adjacent surrogates there
/// cannot form a pair.
fn char_code_at(
    rec: &mut Recorder,
    leaf: JsLeaf,
    slot: usize,
    receiver: Value,
    args: Range<usize>,
) -> RecResult<Option<IrRef>> {
    let Some(text) = Gc::<Str>::exact(receiver) else {
        return Ok(None);
    };
    let Some(arg) = args.clone().next() else {
        return Ok(None);
    };
    let width = string::unit_width(text);
    let at = rec.value(arg);
    if !at.is_int() {
        return Ok(None);
    }
    let position = usize::try_from(at.as_int()).ok();
    let inline = width <= 2 && text.has_inline_units() && position.is_some_and(|i| i < string::len(text));
    if leaf == JsLeaf::StringCodePointAt && !(inline && width == 1) {
        return Ok(None);
    }
    let source = rec.get(slot)?;
    let index = rec.get(arg)?;
    if rec.ty(source) != IrType::STR || rec.ty(index) != IrType::INT {
        return Ok(None);
    }
    let source = join::contents(rec, source);
    if leaf == JsLeaf::StringCharCodeAt && !(source.is_const() && inline)
        && let Some(unit) = js::utf16::unit(rec, source, index, text, position)?
    {
        return Ok(Some(unit));
    }
    if !inline {
        let index = access::widen(rec, index)?;
        let unit = helpers::call(rec, helpers::members::JS_UTF16_UNIT, &[source, index])?;
        let missing = rec.ki64(-1)?;
        if position.and_then(|i| string::utf16_unit_at(text, i)).is_none() {
            rec.guard(IrOp::EQ, unit, missing)?;
            return rec.kflt(f64::NAN).map(Some);
        }
        rec.guard(IrOp::NE, unit, missing)?;
        // All hits fit in an immediate, even a lone surrogate.
        return rec.emit(IrOp::CONV, IrType::INT, unit.0, conv_mode(IrType::I64, IrType::INT)).map(Some);
    }
    let state = rec.emit(IrOp::FLOAD, IrType::U32, source.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    // Width bits 0 read as 1; the prefix flag would move the units out of line.
    let (mask, expected) = if width == 1 { (6, 0) } else { (7, 2) };
    let mask = rec.ki64(i64::from(mask | Str::PREFIX_FLAG))?;
    let kind = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let expected = rec.ki64(expected)?;
    rec.guard(IrOp::EQ, kind, expected)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
    let index = rec.emit(IrOp::CONV, IrType::I64, index.0, conv_mode(IrType::INT, IrType::I64))?;
    rec.guard(IrOp::ABC, len, index)?;
    let data = rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::StrData as u16)?;
    let (offset, ty, code) = if width == 1 {
        (index, IrType::U8, 0)
    } else {
        let one = rec.ki64(1)?;
        (rec.emit(IrOp::BSHL, IrType::I64, index.0, one.0)?, IrType::U16, 1)
    };
    let at = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    let unit = rec.emit(IrOp::XLOAD, ty, at.0, code | XLOAD_READONLY)?;
    rec.emit(IrOp::CONV, IrType::INT, unit.0, conv_mode(ty, IrType::INT)).map(Some)
}
