//! Guarded probes of the `[hash, key]` buckets of exact sets and frozensets.

use abi::Value;
use objects::{BuiltinType, set};

use super::access::{aref, guard_type_is, ki64, kval, narrow, runtime, value_ref};
use super::{RecResult, Recorder};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{Field, IrOp, IrRef, IrType};

fn field(rec: &mut Recorder, object: IrRef, field: Field) -> RecResult<IrRef> {
    rec.emit(IrOp::FLOAD, field.kind().ir_type(), object.0, field as u16)
}

fn store_field(rec: &mut Recorder, object: IrRef, field: Field, value: IrRef) -> RecResult<()> {
    let at = rec.emit(IrOp::FREF, IrType::PTR, object.0, field as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, at.0, value.0)?;
    Ok(())
}

fn bin(rec: &mut Recorder, op: IrOp, x: IrRef, y: IrRef) -> RecResult<IrRef> {
    rec.emit(op, IrType::I64, x.0, y.0)
}

fn as_key(rec: &mut Recorder, input: IrRef, key: Value) -> RecResult<IrRef> {
    let ty = if key.is_int() {
        IrType::INT
    } else {
        IrType::STR
    };
    match rec.ir().ty(input).base() {
        IrType::VAL => rec.emit(IrOp::UNBOX, ty.guarded(), input.0, 0),
        IrType::I64 => narrow(rec, input),
        _ => Ok(input),
    }
}

fn hash(rec: &mut Recorder, key: IrRef, observed: Value) -> RecResult<IrRef> {
    let reserved = ki64(rec, -1)?;
    if observed.is_str() {
        let cached = field(rec, key, Field::StrHash)?;
        rec.guard(IrOp::NE, cached, reserved)?;
        return Ok(cached);
    }
    let raw = rec.emit(
        IrOp::CONV,
        IrType::I64,
        key.0,
        conv_mode(IrType::INT, IrType::I64),
    )?;
    if observed.as_int() == -1 {
        rec.guard(IrOp::EQ, raw, reserved)?;
        ki64(rec, -2)
    } else {
        rec.guard(IrOp::NE, raw, reserved)?;
        Ok(raw)
    }
}

struct Table {
    mask: IrRef,
    entries: IrRef,
}

impl Table {
    /// The exact-type guard proves `cap` is zero or a power of two and the array
    /// contains that many initialized slots.
    fn allocated(rec: &mut Recorder, set: IrRef, cap: IrRef) -> RecResult<Self> {
        let zero = ki64(rec, 0)?;
        rec.guard(IrOp::NE, cap, zero)?;
        let one = ki64(rec, 1)?;
        let mask = bin(rec, IrOp::SUB, cap, one)?;
        let entries = field(rec, set, Field::SetEntries)?;
        Ok(Self { mask, entries })
    }

    fn first(&self, rec: &mut Recorder, hash: IrRef) -> RecResult<IrRef> {
        bin(rec, IrOp::BAND, hash, self.mask)
    }

    fn at(&self, rec: &mut Recorder, slot: IrRef, key_word: bool) -> RecResult<IrRef> {
        let one = ki64(rec, 1)?;
        let index = bin(rec, IrOp::BSHL, slot, one)?;
        let index = if key_word {
            bin(rec, IrOp::ADD, index, one)?
        } else {
            index
        };
        aref(rec, self.entries, index)
    }
}

fn guard_key(rec: &mut Recorder, key_at: IrRef, key: IrRef) -> RecResult<()> {
    let present = rec.emit(IrOp::ALOAD, IrType::VAL, key_at.0, 0)?;
    let boxed = rec.boxed(key)?;
    rec.guard(IrOp::EQ, present, boxed)
}

/// Conclude `in` by identity or an empty bucket, after a bounded probe prefix. The
/// existing lookup handles cases that would need equality or a longer prefix.
pub(super) fn membership(
    rec: &mut Recorder,
    receiver: IrRef,
    target: Value,
    input: IrRef,
    key: Value,
    found: bool,
) -> RecResult<bool> {
    let Some(probe) = set::membership_probe(target, key, found) else {
        return Ok(false);
    };
    let key_ref = as_key(rec, input, key)?;
    let cap = field(rec, receiver, Field::SetCap)?;
    let set::MembershipProbe::Buckets(steps) = probe else {
        // Hashing an exact str is pure, but the interpreter also fills its hash cache.
        if key.is_str() {
            hash(rec, key_ref, key)?;
        }
        let zero = ki64(rec, 0)?;
        rec.guard(IrOp::EQ, cap, zero)?;
        return Ok(true);
    };

    let hash = hash(rec, key_ref, key)?;
    let table = Table::allocated(rec, receiver, cap)?;
    let mut slot = table.first(rec, hash)?;
    let mut base = slot;
    let mut perturb = hash;
    for step in steps.into_iter().flatten() {
        let at = table.at(rec, slot, step.dummy)?;
        if step.dummy {
            let dummy = kval(rec, Value::MISSING)?;
            guard_key(rec, at, dummy)?;
        } else {
            // A different hash rules out a match (including identity). If the skipped
            // bucket is now empty, absence is already correct; a later identical key
            // cannot lie past an empty bucket on its own probe path.
            let stored = rec.emit(IrOp::XLOAD, IrType::I64, at.0, 3)?;
            rec.guard(IrOp::NE, stored, hash)?;
        }
        let one = ki64(rec, 1)?;
        let linear = ki64(rec, set::PROBE_LINEAR as i64)?;
        let end = bin(rec, IrOp::ADD, base, linear)?;
        if step.linear {
            rec.guard(IrOp::ULE, end, table.mask)?;
            slot = bin(rec, IrOp::ADD, slot, one)?;
        } else {
            rec.guard(IrOp::UGT, end, table.mask)?;
            let shift = ki64(rec, set::PROBE_SHIFT as i64)?;
            perturb = bin(rec, IrOp::BSHR, perturb, shift)?;
            let multiplier = ki64(rec, set::PROBE_MULTIPLIER as i64)?;
            let times = bin(rec, IrOp::MUL, base, multiplier)?;
            let next = bin(rec, IrOp::ADD, times, one)?;
            let next = bin(rec, IrOp::ADD, next, perturb)?;
            slot = bin(rec, IrOp::BAND, next, table.mask)?;
            base = slot;
        }
    }
    let expected = if found {
        key_ref
    } else {
        kval(rec, Value::UNBOUND)?
    };
    let at = table.at(rec, slot, true)?;
    guard_key(rec, at, expected)?;
    Ok(true)
}

/// Record set.add on an exact receiver, or its helper when it cannot insert inline.
pub(super) fn add(rec: &mut Recorder, receiver_slot: usize, key_slot: usize) -> RecResult<()> {
    let key = rec.value(key_slot);
    if key.is_int()
        && set::first_probe_layout(rec.value(receiver_slot), key)
            .is_some_and(|probe| probe.can_insert)
    {
        let receiver = rec.get(receiver_slot)?;
        guard_type_is(rec, receiver, runtime(rec).ty(BuiltinType::Set))?;
        let key_ref = rec.get(key_slot)?;
        let hash = hash(rec, key_ref, key)?;
        let cap = field(rec, receiver, Field::SetCap)?;
        let table = Table::allocated(rec, receiver, cap)?;
        let slot = table.first(rec, hash)?;
        let key_at = table.at(rec, slot, true)?;
        let empty = kval(rec, Value::UNBOUND)?;
        guard_key(rec, key_at, empty)?;
        let one = ki64(rec, 1)?;
        let filled = field(rec, receiver, Field::SetFilled)?;
        let more = bin(rec, IrOp::ADD, filled, one)?;
        let filled_factor = ki64(rec, set::FILLED_FACTOR as i64)?;
        let cap_factor = ki64(rec, set::CAP_FACTOR as i64)?;
        let numerator = bin(rec, IrOp::MUL, more, filled_factor)?;
        let limit = bin(rec, IrOp::MUL, table.mask, cap_factor)?;
        rec.guard(IrOp::ULT, numerator, limit)?;
        let hash_at = table.at(rec, slot, false)?;
        store_field(rec, receiver, Field::SetFilled, more)?;
        return change(rec, receiver, (hash_at, key_at), hash, key_ref, IrOp::ADD);
    }
    let receiver = value_ref(rec, receiver_slot)?;
    let key = value_ref(rec, key_slot)?;
    let done = helpers::call(rec, helpers::SET_ADD, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, done, missing)
}

/// Record set.remove/discard on an exact receiver when the identical key is in the first
/// bucket and removing it needs no compaction. The slow path distinguishes absent keys.
pub(super) fn remove(
    rec: &mut Recorder,
    receiver_slot: usize,
    key_slot: usize,
    missing_ok: bool,
) -> RecResult<()> {
    let key = rec.value(key_slot);
    if let Some(probe) =
        set::first_probe_layout(rec.value(receiver_slot), key).filter(|probe| probe.can_remove)
    {
        let receiver = rec.get(receiver_slot)?;
        guard_type_is(rec, receiver, runtime(rec).ty(BuiltinType::Set))?;
        let key_ref = rec.get(key_slot)?;
        let hash = hash(rec, key_ref, key)?;
        let cap = field(rec, receiver, Field::SetCap)?;
        let table = Table::allocated(rec, receiver, cap)?;
        let slot = table.first(rec, hash)?;
        let key_at = table.at(rec, slot, true)?;
        guard_key(rec, key_at, key_ref)?;
        let limit = ki64(rec, set::COMPACT_MAX as i64)?;
        if probe.cap > set::COMPACT_MAX {
            rec.guard(IrOp::UGT, cap, limit)?;
        } else {
            let used = field(rec, receiver, Field::SetUsed)?;
            let filled = field(rec, receiver, Field::SetFilled)?;
            let one = ki64(rec, 1)?;
            let deleted = bin(rec, IrOp::SUB, filled, used)?;
            let more = bin(rec, IrOp::ADD, deleted, one)?;
            let factor = ki64(rec, set::COMPACT_FACTOR as i64)?;
            let scaled = bin(rec, IrOp::MUL, more, factor)?;
            // Satisfying the threshold suffices at any capacity.
            rec.guard(IrOp::ULE, scaled, cap)?;
        }
        let zero = ki64(rec, 0)?;
        let dummy = kval(rec, Value::MISSING)?;
        let hash_at = table.at(rec, slot, false)?;
        return change(rec, receiver, (hash_at, key_at), zero, dummy, IrOp::SUB);
    }
    let receiver = value_ref(rec, receiver_slot)?;
    let key = value_ref(rec, key_slot)?;
    let flag = ki64(rec, i64::from(missing_ok))?;
    let done = helpers::call(rec, helpers::SET_REMOVE, &[receiver, key, flag])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, done, unbound)
}

fn change(
    rec: &mut Recorder,
    receiver: IrRef,
    (hash_at, key_at): (IrRef, IrRef),
    hash: IrRef,
    key: IrRef,
    adjust: IrOp,
) -> RecResult<()> {
    let one = ki64(rec, 1)?;
    let used = field(rec, receiver, Field::SetUsed)?;
    let used = bin(rec, adjust, used, one)?;
    let mutations = field(rec, receiver, Field::SetMutations)?;
    let mutations = bin(rec, IrOp::ADD, mutations, one)?;
    // No guard or safepoint between stores. Immediate ints and dummies introduce no
    // heap edge; neither operation replaces the table or moves an existing key.
    rec.emit(IrOp::XSTORE, IrType::NIL, hash_at.0, hash.0)?;
    rec.emit(IrOp::ASTORE, IrType::NIL, key_at.0, key.0)?;
    store_field(rec, receiver, Field::SetUsed, used)?;
    store_field(rec, receiver, Field::SetMutations, mutations)
}
