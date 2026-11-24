//! `len(s.encode())` and `len(s.encode("utf-8"))` of an exact str: the UTF-8 length without
//! the bytes. The encode is recorded as an ordinary call first; only the consuming `len`
//! replaces its IR, after proving the bytes die there (as `split_count.rs`). Guards of the
//! replacement resume at the encode call, so a string with a surrogate raises there.

use abi::Value;
use objects::descr::{self, NativeEntry};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc};

use super::access::{runtime, value_ref};
use super::{Group, Insn, RecResult, Recorder, calls, join, split_count};
use crate::helpers;
use crate::ir::ops::conv_mode;
use crate::ir::{IrOp, IrRef, IrType};

/// A recorded UTF-8 encode whose only consumer may be builtin `len`.
pub(super) struct Candidate {
    /// The state before the encode's helper call, after its callee and operand guards.
    group: Group,
    text: IrRef,
    /// The `len` call, the recorder's instruction count there and the generic steps so far.
    at: u32,
    count: u32,
    callgs: u32,
}

/// `CALL_METHOD` of exact `str.encode` with no argument or one naming built-in UTF-8
/// ([`string::builtin_utf8`]) directly followed by `len` of its dying result: recorded as the
/// ordinary native call with a [`Candidate`]. `false`, with nothing emitted, for any other call.
pub(super) fn producer(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    receiver: Value,
) -> RecResult<bool> {
    if insn.c > 1
        || Gc::<Str>::exact(receiver).is_none()
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
    {
        return Ok(false);
    }
    let rt = runtime(rec);
    if !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner })
        if def.name == "encode" && owner == rt.ty(BuiltinType::Str))
        || rt.heap().alloc_observed()
    {
        return Ok(false);
    }
    let encoding = if insn.c == 1 { rec.value(insn.b + 1) } else { Value::MISSING };
    if !string::builtin_utf8(encoding) {
        return Ok(false);
    }
    let Some((len, distance)) = split_count::consumer(rec, insn, false) else {
        return Ok(false);
    };
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let text = rec.get(insn.b)?;
    let missing = rec.kval(Value::MISSING)?;
    let mut args = [missing; 3];
    if insn.c == 1 {
        let name = rec.get(insn.b + 1)?;
        calls::guard_identity(rec, name, encoding)?;
        args[0] = name;
    }
    rec.encode_len = Some(Candidate {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        text,
        at: len.pc,
        count: rec.count + distance,
        callgs: rec.callgs,
    });
    let callee_ref = rec.kobj(callee)?;
    let result = helpers::call(
        rec,
        helpers::NATIVE_METHOD,
        &[callee_ref, text, args[0], args[1], args[2]],
    )?;
    rec.set(insn.a, result);
    Ok(true)
}

/// Commit a complete group at its `len`; partial traces retain the ordinary encode.
pub(super) fn consume(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    let Some(plan) = rec.encode_len.take() else {
        return Ok(false);
    };
    if !rec.frames.is_empty()
        || insn.pc != plan.at
        || rec.count != plan.count
        || rec.callgs != plan.callgs
        || !split_count::builtin_len(callee)
        || !runtime(rec).is_exact(rec.value(insn.b), BuiltinType::Bytes)
    {
        return Ok(false);
    }
    rec.ir.rollback(plan.group.start);
    rec.slots.clone_from(&plan.group.slots);
    rec.insn_slots.clone_from(&plan.group.slots);
    rec.insn_start = plan.group.start;
    rec.pc = plan.group.pc;
    rec.fused = Some(plan.group);
    rec.fresh = None;
    rec.needsnap = true;
    let target = value_ref(rec, callee_slot)?;
    calls::guard_identity(rec, target, callee)?;
    let source = join::contents(rec, plan.text);
    let fixed = join::known_text(rec, plan.text)
        .map(|text| helpers::str_utf8_len(text.value(runtime(rec))))
        .filter(|&length| length >= 0)
        .and_then(Value::int);
    // The bytes are never allocated: exit at the encode while an observer is installed.
    helpers::guard_unobserved_allocs(rec)?;
    let length = if let Some(fixed) = fixed {
        rec.constant(fixed)?
    } else {
        let length = helpers::call(rec, helpers::STR_UTF8_LEN, &[source])?;
        let zero = rec.ki64(0)?;
        rec.guard(IrOp::GE, length, zero)?;
        rec.emit(
            IrOp::CONV,
            IrType::INT.guarded(),
            length.0,
            conv_mode(IrType::I64, IrType::INT),
        )?
    };
    rec.pc = insn.pc;
    rec.needsnap = true;
    rec.set(insn.a, length);
    Ok(true)
}
