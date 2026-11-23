//! `sum(map(f, xs))`: keep a real producer in incomplete traces, and remove it only at
//! the adjacent, sole consumer. Its source and all identity guards precede the allocation.

use abi::{FRAME_HEADER_SLOTS, Op, Value};
use compiler::CodeFlags;
use objects::descr::{self, NativeEntry};
use objects::{Gc, Intrinsic, Type};
use vm::function::Function;

use super::access::value_ref;
use super::coro::recording_vm;
use super::{Fresh, FreshKind, Group, Insn, RecResult, Recorder, calls, decode};
use crate::helpers;
use crate::ir::{Field, IrOp, IrType};

/// A proof over the whole executed body, not a sample of the path the callback took.
/// No global, cell, descriptor, control flow, or arbitrary Python operation is admitted.
fn callback(function: Gc<Function>) -> Option<(Op, i64)> {
    let code = function.code();
    if function.entry().is_null()
        || function.fast_arity() != 1
        || function.version() == 0
        || code.param_base() != 0
        || code.is_resumable()
        || !code.has_flags(CodeFlags::OPTIMIZED)
        || code.has_flags(CodeFlags::JS)
    {
        return None;
    }
    let enter = decode(code, 0)?;
    if enter.op != Op::ENTER {
        return None;
    }
    let body = decode(code, enter.next)?;
    if body.op == Op::RETURN && body.a == 0 {
        return Some((Op::RETURN, 0));
    }
    let ret = decode(code, body.next)?;
    if ret.op != Op::RETURN || ret.a != body.a {
        return None;
    }
    match body.op {
        Op::POS | Op::NEG if body.d == 0 => {
            Some((if body.op == Op::POS { Op::RETURN } else { Op::NEG }, 0))
        }
        Op::ADDVV | Op::MULVV if body.b == 0 && body.c == 0 => Some((body.op, 0)),
        Op::ADDVK | Op::ADDKV | Op::SUBVK | Op::SUBKV | Op::MULVK | Op::MULKV if body.b == 0 => {
            let literal = *code.consts().get(body.c)?;
            let op = match body.op {
                Op::ADDKV => Op::ADDVK,
                Op::MULKV => Op::MULVK,
                op => op,
            };
            literal.is_int().then(|| (op, literal.as_int()))
        }
        _ => None,
    }
}

fn builtin_sum(value: Value) -> bool {
    matches!(descr::native_entry(value), Some(NativeEntry::Bound { def, .. })
        if def.intrinsic == Some(Intrinsic::Sum))
}

pub(super) fn record(rec: &mut Recorder, insn: &Insn, target: usize, callee: Value) -> RecResult<bool> {
    if insn.op != Op::CALL || !rec.frames.is_empty() {
        return Ok(false);
    }
    if insn.c == 1 {
        let Some(fresh) = rec.fresh.as_ref().filter(|fresh| fresh.slot == insn.b) else {
            return Ok(false);
        };
        let FreshKind::MapSum { source, body, literal, consumer } = fresh.kind else {
            return Ok(false);
        };
        if consumer != insn.pc || rec.peek(insn.b) != Some(fresh.value) || !builtin_sum(callee)
            || rec.take_fresh(fresh.value, insn.next, Some(insn.a)).is_none()
        {
            return Ok(false);
        }
        let result = rec.fuse_previous(|rec| {
            let body = rec.ki64(i64::from(body as u8))?;
            let literal = rec.ki64(literal)?;
            let sum = helpers::call(rec, helpers::MAP_SUM, &[source, body, literal])?;
            // MISSING (guard failure) resumes at map, before any cursor/callback effect.
            rec.emit(IrOp::UNBOX, IrType::INT.guarded(), sum.0, 0)
        })?;
        rec.set(insn.a, result);
        return Ok(true);
    }
    if insn.c != 2 || insn.a < rec.code().nlocals() || rec.knobs.noinline
        || rec.snap_override.is_some() || rec.elided.is_some()
        || vm::tracemalloc::is_tracing()
    {
        return Ok(false);
    }
    let Some(class) = Gc::<Type>::downcast(callee) else { return Ok(false) };
    if recording_vm(rec).registered_type(&vm::dunder::MAP_TYPE) != Some(class) {
        return Ok(false);
    }
    let Some(sum) = decode(rec.code(), insn.next)
        .filter(|sum| sum.op == Op::CALL && sum.c == 1 && sum.b == insn.a)
    else {
        return Ok(false);
    };
    let Some(sum_target) = sum.b.checked_sub(2) else { return Ok(false) };
    // Consult only a live, already staged callee; map's result must not escape the sum.
    let (Some(before), Some(after)) = (rec.live.index_of(insn.pc), rec.live.index_of(sum.next)) else {
        return Ok(false);
    };
    if !rec.live.contains(before, sum_target as u32)
        || (insn.a != sum.a && rec.live.contains(after, insn.a as u32))
        || !builtin_sum(rec.value(sum_target))
    {
        return Ok(false);
    }
    let callback_value = rec.value(insn.b);
    let Some(function) = Gc::<Function>::exact(callback_value) else { return Ok(false) };
    let Some((body, literal)) = callback(function) else { return Ok(false) };
    if helpers::map_sum::fold(rec.value(insn.b + 1), body, literal).is_none() {
        return Ok(false);
    }

    let map_ref = value_ref(rec, target)?;
    calls::guard_identity(rec, map_ref, callee)?;
    let sum_ref = value_ref(rec, sum_target)?;
    calls::guard_identity(rec, sum_ref, rec.value(sum_target))?;
    let func = value_ref(rec, insn.b)?;
    calls::guard_identity(rec, func, callback_value)?;
    let fixed = rec.kobj(callback_value)?;
    let version = function.version();
    crate::deps::guard_version(rec, callback_value, fixed, Field::FuncVersion, version, version)?;
    // A typed source guard is also needed by the *unfused* NEW_BUILTIN in a partial trace:
    // map construction over a list/tuple is callback-free; arbitrary __iter__ isn't.
    let source = rec.get(insn.b + 1)?;
    let ty = rec.kobj(callee)?;
    let count = rec.ki64(2)?;
    let group = Group { start: rec.ir.nins(), slots: rec.slots.clone(), pc: insn.pc };
    let map = helpers::call(rec, helpers::NEW_BUILTIN, &[ty, count, func, source])?;
    rec.set(insn.a, map);
    rec.fresh = Some(Fresh {
        value: map,
        slot: insn.a,
        code: rec.code(),
        baseslot: rec.baseslot,
        depth: 0,
        end: rec.ir.nins(),
        kind: FreshKind::MapSum { source, body, literal, consumer: sum.pc },
        group,
    });
    // push_entry in the unfused call would reserve the callback frame above the caller.
    let top = rec.frame_top() + 2 * FRAME_HEADER_SLOTS + function.code().framesize();
    rec.max_top = rec.max_top.max(u32::try_from(top).unwrap_or(u32::MAX));
    rec.max_frames = rec.max_frames.max(1);
    Ok(true)
}
