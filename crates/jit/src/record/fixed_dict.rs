//! Fixed-key dictionaries. The allocation is an ordinary (sinkable) SSA object, not
//! state attached to a register: aliases and snapshots all name the same allocation.
//! Only a still-private recipe can answer a load without reading the real object.

use abi::{Op, Value};
use objects::Gc;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};

use super::{Abort, Insn, RecResult, Recorder, access, generic};
use crate::helpers;
use crate::ir::{Effects, IrBuf, IrOp, IrRef, IrType, Operand};

type Fields = Vec<(Value, IrRef)>;

fn same_key(a: Value, b: Value) -> bool {
    a == b || Gc::<Str>::exact(a).zip(Gc::<Str>::exact(b)).is_some_and(|(a, b)| string::eq(a, b))
}

/// Keep every input pair, including overwrites. The actual constructor and the exit
/// replay the runtime's inserts, retaining the first key object in its original slot.
pub(super) fn new(rec: &mut Recorder, fields: &[(Value, IrRef)]) -> RecResult<IrRef> {
    if vm::tracemalloc::is_tracing() {
        return Err(Abort("observed dictionary allocation"));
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

fn constant(rec: &Recorder, r: IrRef) -> Option<Value> {
    r.is_const().then(|| rec.ir.const_bits(r).map(Value::from_bits)).flatten()
}

/// The effective fields of an allocation whose contents are still provable. Reject its
/// *first* unknown use (including boxing, storing or passing it, even if it returned
/// unchanged while recording). CALLG publishes the frame without an explicit operand;
/// a call that can run Python can also inspect or publish locals. Rollback naturally
/// undoes these cutoffs because provenance is derived from the current IR.
pub(super) fn fields(rec: &Recorder, slot: usize) -> Option<Fields> {
    let object = rec.peek(slot)?;
    let ir = &rec.ir;
    if object.is_const() || ir.op(object) != IrOp::NEWDICT {
        return None;
    }
    let mut at = IrRef(object.0 + 1);
    while at < ir.nins() {
        let ins = ir.ins(at);
        let op = ins.op();
        let info = op.info();
        if (info.op1 == Operand::Ref && ins.ref1() == object)
            || (info.op2 == Operand::Ref && ins.ref2() == object)
            || op == IrOp::CALLG
            || (op.is_call()
                && helpers::table().get(usize::from(ins.op2))?.effects.contains(Effects::PYTHON))
        {
            return None;
        }
        at = IrRef(at.0 + 1);
    }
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
    if vm::tracemalloc::is_tracing() {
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

pub(super) fn get(rec: &Recorder, insn: &Insn, key: Value, embedded: bool) -> Option<IrRef> {
    if !embedded && constant(rec, rec.peek(insn.c)?)? != key {
        return None;
    }
    fields(rec, insn.b)?.into_iter().find_map(|(k, v)| same_key(k, key).then_some(v))
}

/// Functional replacement is only legal for the private keyword pack. A slot alias,
/// a use other than a slot rename, or an overlapping key keeps the actual VM merge
/// (including partial insertion and the VM's precise repeated-key error).
pub(super) fn merge(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(object) = rec.peek(insn.a) else { return Ok(false) };
    if rec.ir.op(object) != IrOp::NEWDICT || rec.slots.iter().filter(|&&r| r == object).count() != 1 {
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
            if vm::tracemalloc::is_tracing() { return generic::callg(rec, insn) }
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
