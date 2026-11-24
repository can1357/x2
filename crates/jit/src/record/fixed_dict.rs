//! Fixed-key dictionaries. The allocation is an ordinary (sinkable) SSA object, not
//! state attached to a register: aliases and snapshots all name the same allocation.
//! Only a still-private recipe can answer a load without reading the real object.

use abi::{Op, Value};
use objects::{Gc, dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};

use super::{Abort, Insn, RecResult, Recorder, access, generic};
use crate::helpers;
use crate::ir::{Effects, Field, IrBuf, IrOp, IrRef, IrType, Operand};

type Fields = Vec<(Value, IrRef)>;

fn same_key(a: Value, b: Value) -> bool {
    a == b || Gc::<Str>::exact(a).zip(Gc::<Str>::exact(b)).is_some_and(|(a, b)| string::eq(a, b))
}

/// A compact template shares its key objects with every instance. Never intern a Python
/// key just to get a layout, or substitute the last of several equal keys for the first.
fn compact_template(rec: &Recorder, fields: &[(Value, IrRef)]) -> Option<dict::LiteralPlan> {
    if fields.is_empty()
        || fields.len() > dict::MAX_INLINE_VALUES
        || access::runtime(rec).is_pending()
    {
        return None;
    }
    for (i, &(key, value)) in fields.iter().enumerate() {
        let ty = rec.ty(value);
        if !ty.is_value()
            || matches!(ty, IrType::OBJ | IrType::VAL)
            || Gc::<Str>::exact(key).is_none()
            || fields[..i].iter().any(|&(other, _)| same_key(other, key))
        {
            return None;
        }
    }

    let rt = access::runtime_mut(rec);
    let template = dict::literal_template(rt, fields.iter().map(|&(key, _)| key))
        .inspect_err(|_| rt.clear_exception())
        .ok()?;
    // Even a well-formed layout may exceed the runtime's shape budget.
    dict::prepared_literal_plan(Gc::<dict::FrozenDict>::downcast(template)?)
}

/// Fallback recipes keep every input pair, including overwrites. The constructor and
/// the exit replay the inserts, retaining the first key object in its original slot.
pub(super) fn new(rec: &mut Recorder, fields: &[(Value, IrRef)]) -> RecResult<IrRef> {
    if access::runtime(rec).heap().alloc_observed() {
        return Err(Abort("observed dictionary allocation"));
    }
    if let Some(template) = compact_template(rec, fields) {
        return compact_dict(rec, template, fields.iter().map(|&(_, value)| value));
    }
    helpers::guard_unobserved_allocs(rec)?;
    let count = u16::try_from(fields.len()).map_err(|_| Abort("dictionary too large"))?;
    let mut args = IrRef::NONE;
    for &(name, value) in fields {
        let key = rec.kobj(name)?;
        args = rec.emit(IrOp::CARG, IrType::NIL, args.0, key.0)?;
        args = rec.emit(IrOp::CARG, IrType::NIL, args.0, value.0)?;
    }
    rec.emit(IrOp::NEWDICT, IrType::DICT.guarded(), args.0, count)
}

/// Pass values from the current (possibly inlined) frame's slot map, never the interpreter
/// register window: recursive calls may have returned values that exist only in SSA.
pub(super) fn build_shape(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let template = *rec
        .code()
        .consts()
        .get(insn.x as usize)
        .ok_or(Abort("literal template out of range"))?;
    let rt = access::runtime(rec);
    let Some(frozen) = Gc::<dict::FrozenDict>::downcast(template)
        .filter(|_| rt.is_exact(template, objects::BuiltinType::FrozenDict))
    else {
        return generic::callg(rec, insn);
    };
    let Some(plan) = dict::prepared_literal_plan(frozen) else {
        return generic::callg(rec, insn);
    };
    if rt.heap().alloc_observed()
        || plan.count != insn.c
        || (0..insn.c).any(|i| rt.is_lazy_import(rec.value(insn.b + i)))
    {
        return generic::callg(rec, insn);
    }

    // Finish all guards and wide-int boxing before allocating, so that a side exit
    // cannot expose a partly initialized object. `get` specializes boxed values
    // (including sentinels); the generic OBJ tag also needs to exclude lazy imports.
    let mut values = Vec::with_capacity(insn.c);
    for slot in insn.b..insn.b + insn.c {
        let value = rec.get(slot)?;
        if rec.ty(value) == IrType::OBJ {
            let class = rec.emit(IrOp::FLOAD, IrType::PTR, value.0, Field::HdrType as u16)?;
            let flags = rec.emit(IrOp::FLOAD, IrType::U32, class.0, Field::TypeFlags as u16)?;
            let mask = access::k32(rec, objects::TypeFlags::LAZY_IMPORT.bits())?;
            let flag = rec.emit(IrOp::BAND, IrType::U32, flags.0, mask.0)?;
            let zero = access::k32(rec, 0)?;
            rec.guard(IrOp::EQ, flag, zero)?;
        }
        values.push(value);
    }
    let dict = compact_dict(rec, plan, values.into_iter())?;
    rec.set(insn.a, dict);
    Ok(())
}

/// `template` has exactly one slot per value and all refs are known non-lazy.
fn compact_dict(
    rec: &mut Recorder,
    plan: dict::LiteralPlan,
    values: impl ExactSizeIterator<Item = IrRef>,
) -> RecResult<IrRef> {
    helpers::guard_unobserved_allocs(rec)?;
    let template = rec.kobj(plan.template)?;
    rec.ir.note_allocation_shape(template, u32::from(plan.shape));
    let count = u16::try_from(values.len()).map_err(|_| Abort("literal too wide"))?;
    let dict = rec.emit(IrOp::NEWCOMPACTDICT, IrType::DICT.guarded(), template.0, count)?;
    if count != 0 {
        let entries = rec.emit(IrOp::FREF, IrType::PTR, dict.0, Field::DictInlineValues as u16)?;
        let mut barrier = false;
        for (index, value) in values.enumerate() {
            barrier |= !crate::opt::mem::immediate_value(rec.ir(), value);
            let index = rec.ki64(index as i64)?;
            let at = access::aref(rec, entries, index)?;
            rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        }
        // One whole-owner barrier covers the initial stores on an old/premarked
        // slow allocation. Nursery objects only test the GC byte.
        if barrier {
            rec.emit(IrOp::OBAR, IrType::NIL, dict.0, 0)?;
        }
    }
    Ok(dict)
}

fn constant(rec: &Recorder, r: IrRef) -> Option<Value> {
    r.is_const().then(|| rec.ir.const_bits(r).map(Value::from_bits)).flatten()
}

/// Walk uses of a private allocation (and, for compact dicts, of its interior pointers).
/// Report every proven store in order, including later overwrites. Anything that might
/// publish the dict, resize it or write through an unknown address kills the recipe.
fn private_stores(
    rec: &Recorder,
    object: IrRef,
    mut store: impl FnMut(usize, IrRef),
) -> Option<()> {
    let ir = &rec.ir;
    let alloc = ir.ins(object);
    let compact = match alloc.op() {
        IrOp::NEWDICT => false,
        IrOp::NEWCOMPACTDICT => true,
        _ => return None,
    };
    let is_entries = |r: IrRef| {
        r > object && {
            let ins = ir.ins(r);
            ins.op() == IrOp::FREF && ins.ref1() == object && ins.op2 == Field::DictInlineValues as u16
        }
    };
    let is_slot = |r: IrRef| {
        r > object && {
            let ins = ir.ins(r);
            ins.op() == IrOp::AREF && is_entries(ins.ref1())
        }
    };
    for at in object.0 + 1..ir.nins().0 {
        let ins = ir.ins(IrRef(at));
        let op = ins.op();
        let info = op.info();
        // CALLG publishes the frame without an explicit operand. Reentrant Python can
        // likewise publish locals, even if the observed invocation returned unchanged.
        if op == IrOp::CALLG
            || (op.is_call()
                && helpers::table().get(usize::from(ins.op2))?.effects.contains(Effects::PYTHON))
        {
            return None;
        }
        let second = ins.ref2();
        if info.op2 == Operand::Ref
            && (second == object || (compact && (is_entries(second) || is_slot(second))))
        {
            return None;
        }
        if info.op1 != Operand::Ref {
            continue;
        }
        let first = ins.ref1();
        if first == object {
            if !compact {
                return None;
            }
            match op {
                IrOp::OBAR | IrOp::ABAR => {}
                IrOp::FREF if ins.op2 == Field::DictInlineValues as u16 => {}
                IrOp::FLOAD if matches!(
                    Field::from_u16(ins.op2),
                    Some(Field::DictShape | Field::DictKeysVersion)
                ) => {}
                _ => return None,
            }
        } else if compact && is_entries(first) {
            if op != IrOp::AREF || ir.op(second) != IrOp::KI64
                || ir.payload(second) >= u64::from(alloc.op2)
            {
                return None;
            }
        } else if compact && is_slot(first) {
            match op {
                IrOp::ASTORE => store(ir.payload(ir.ins(first).ref2()) as usize, second),
                IrOp::ALOAD => {}
                _ => return None,
            }
        }
    }
    Some(())
}

fn compact_keys(rec: &Recorder, object: IrRef) -> Option<Gc<dict::Dict>> {
    dict::frozen_storage(constant(rec, rec.ir.ins(object).ref1())?)
}

/// The effective fields of an allocation whose contents are still provable. Derive these
/// from current IR, never from observed interpreter values or register-local state: aliases
/// refer to the same recipe, and recorder rollback naturally discards later writes.
pub(super) fn fields(rec: &Recorder, slot: usize) -> Option<Fields> {
    let object = rec.peek(slot)?;
    let ir = &rec.ir;
    if ir.op(object) == IrOp::NEWCOMPACTDICT {
        let table = compact_keys(rec, object)?;
        let mut cursor = 0;
        let mut fields = Vec::with_capacity(usize::from(ir.ins(object).op2));
        for _ in 0..ir.ins(object).op2 {
            fields.push((dict::next_item(table, &mut cursor)?.0, IrRef::NONE));
        }
        private_stores(rec, object, |i, value| fields[i].1 = value)?;
        return Some(fields);
    }
    private_stores(rec, object, |_, _| {})?;
    let pairs = crate::ir::sunk::dict_fields(ir, ir.ins(object))?;
    let mut fields: Fields = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        let key = constant(rec, key)?;
        if let Some((_, prev)) = fields.iter_mut().find(|(k, _)| same_key(*k, key)) {
            *prev = value;
        } else {
            fields.push((key, value));
        }
    }
    Some(fields)
}

/// Only literal exact-str keys: never freeze a value merely observed in a register.
pub(super) fn build(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if access::runtime(rec).heap().alloc_observed() {
        return generic::callg(rec, insn);
    }
    let mut fields = Vec::with_capacity(insn.c);
    for index in 0..insn.c {
        let slot = insn.b + 2 * index;
        let Some(key) = rec.peek(slot).and_then(|r| constant(rec, r)).filter(|key| Gc::<Str>::exact(*key).is_some()) else {
            return generic::callg(rec, insn);
        };
        fields.push((key, access::value_ref(rec, slot + 1)?));
    }
    let mapping = new(rec, &fields)?;
    rec.set(insn.a, mapping);
    Ok(())
}

/// Fold a single known key without constructing an ordered field list.
pub(super) fn private_value(rec: &Recorder, slot: usize, key: Value) -> Option<IrRef> {
    let object = rec.peek(slot)?;
    if rec.ir.op(object) == IrOp::NEWCOMPACTDICT {
        let table = compact_keys(rec, object)?;
        let index = dict::str_entry_index(table, Gc::<Str>::exact(key)?)? as usize;
        let mut result = IrRef::NONE;
        private_stores(rec, object, |i, value| {
            if i == index {
                result = value;
            }
        })?;
        return Some(result);
    }
    let alloc = rec.ir.ins(object);
    if alloc.op() != IrOp::NEWDICT {
        return None;
    }
    private_stores(rec, object, |_, _| {})?;
    // The chain points backwards, so its first match already includes later overwrites.
    let mut chain = alloc.ref1();
    for _ in 0..alloc.op2 {
        let value = rec.ir.ins(chain);
        let name = rec.ir.ins(value.ref1());
        if same_key(key, constant(rec, name.ref2())?) {
            return Some(value.ref2());
        }
        chain = name.ref1();
    }
    None
}

pub(super) fn get(rec: &Recorder, insn: &Insn, key: Value, embedded: bool) -> Option<IrRef> {
    if !embedded && constant(rec, rec.peek(insn.c)?)? != key {
        return None;
    }
    private_value(rec, insn.b, key)
}

/// Functional replacement is only legal for the private keyword pack. A slot alias,
/// a use other than a slot rename, or an overlapping key keeps the actual VM merge
/// (including partial insertion and the VM's precise repeated-key error).
pub(super) fn merge(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(object) = rec.peek(insn.a) else { return Ok(false) };
    if rec.slots.iter().filter(|&&r| r == object).count() != 1 {
        return Ok(false);
    }
    let Some(mut dest) = fields(rec, insn.a) else { return Ok(false) };
    let Some(source) = fields(rec, insn.d as usize) else { return Ok(false) };
    if source.iter().any(|(k, _)| dest.iter().any(|(d, _)| same_key(*d, *k))) {
        return Ok(false);
    }
    if !source.is_empty() {
        dest.extend(source);
        let merged = new(rec, &dest)?;
        rec.set(insn.a, merged);
    }
    Ok(true)
}

fn pattern_keys(rec: &mut Recorder, slot: usize) -> Option<Vec<Value>> {
    let r = rec.peek(slot)?;
    let keys = if let Some(value) = constant(rec, r) {
        tuple::as_slice(&Gc::<Tuple>::exact(value)?).to_vec()
    } else {
        access::tuple_items(rec, r)?.into_iter().map(|v| constant(rec, v)).collect::<Option<Vec<_>>>()?
    };
    keys.iter().all(|&k| Gc::<Str>::exact(k).is_some()).then_some(keys)
}

/// Mapping patterns first test the mapping flag and size, then request literal keys.
/// A match result is an ordinary fresh tuple so an exit before its UNPACK is exact.
pub(super) fn pattern(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let mapping = if insn.op == Op::MATCH_KEYS { insn.b } else { insn.d as usize };
    let Some(fields) = fields(rec, mapping) else { return generic::callg(rec, insn) };
    let result = match insn.op {
        // The exact builtin dict's flag cannot be changed by ABC registration
        // (`set_collection_flag` leaves immutable types alone).
        Op::MATCH_MAPPING => IrBuf::kbool(true),
        Op::GET_LEN => rec.kint(fields.len() as i64)?,
        Op::MATCH_KEYS => {
            let Some(keys) = pattern_keys(rec, insn.c) else { return generic::callg(rec, insn) };
            if access::runtime(rec).heap().alloc_observed() { return generic::callg(rec, insn) }
            helpers::guard_unobserved_allocs(rec)?;
            let mut values = Vec::with_capacity(keys.len());
            for (i, &key) in keys.iter().enumerate() {
                if keys[..i].iter().any(|&seen| same_key(seen, key)) {
                    return generic::callg(rec, insn);
                }
                let Some(&(_, value)) = fields.iter().find(|(k, _)| same_key(*k, key)) else {
                    rec.set(insn.a, IrRef::NONE);
                    return Ok(());
                };
                values.push(value);
            }
            access::new_tuple(rec, &values)?
        }
        _ => unreachable!("mapping pattern dispatch"),
    };
    rec.set(insn.a, result);
    Ok(())
}
