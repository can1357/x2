//! A single-item list literal, repeated and immediately stored to a slice. Until
//! the store, every guard resumes before the literal, so neither virtual object
//! needs an exit representation. The interpreter still executes each bytecode
//! while recording; an incomplete group must never be installed.

use abi::{Op, Value};
use objects::{BuiltinType, Gc, list::List};

use super::{Abort, Insn, MAX_INSTRUCTIONS, RecResult, Recorder, access, calls, decode};
use crate::helpers;
use crate::ir::{IrOp, IrRef};

pub(super) struct Plan {
    next: u32,
    mul_pc: u32,
    slice_pc: u32,
    store: Insn,
    item: IrRef,
    repeats: IrRef,
    parts: [IrRef; 3],
    done: bool,
}

/// Each allowed intervening instruction writes only A and has no side effects
/// after its operands are checked. Return just the register reads, not constants.
fn reads(insn: &Insn) -> Option<[Option<usize>; 2]> {
    use Op::*;
    Some(match insn.op {
        LOAD_CONST | LOAD_SMALLINT | LOAD_NONE | LOAD_BOOL | LOAD_GLOBAL => [None, None],
        MOVE | LOAD_LOCAL => [Some(insn.d as usize), None],
        ADDVV | SUBVV | MULVV | FLOORDIVVV | LSHIFTVV | RSHIFTVV => [Some(insn.b), Some(insn.c)],
        ADDVK | SUBVK | MULVK | FLOORDIVVK | LSHIFTVK | RSHIFTVK
        | ADDKV | SUBKV | MULKV | FLOORDIVKV | LSHIFTKV | RSHIFTKV => [Some(insn.b), None],
        _ => return None,
    })
}

fn plan(rec: &Recorder, build: &Insn) -> Option<(Insn, Insn, Insn)> {
    let code = rec.code();
    let mut next = build.next;
    let mut mul: Option<Insn> = None;
    let budget = (MAX_INSTRUCTIONS - rec.count).min(16);
    for index in 0..budget {
        let insn = decode(code, next)?;
        next = insn.next;
        let virtual_slot = |slot| slot == build.a || mul.is_some_and(|mul| slot == mul.a);
        if mul.is_none() && matches!(insn.op, Op::MULVV | Op::MULVK) && insn.b == build.a {
            if (insn.op == Op::MULVV && insn.c == build.a) || insn.a < code.nlocals() {
                return None;
            }
            mul = Some(insn);
        } else if matches!(insn.op, Op::CALL | Op::BUILD_SLICE) {
            let mul = mul?;
            let first = if insn.op == Op::CALL {
                if insn.c != 3 {
                    return None;
                }
                insn.b.checked_sub(2)?
            } else {
                if !(2..=3).contains(&insn.c) {
                    return None;
                }
                insn.b
            };
            if insn.a < code.nlocals()
                || insn.a == mul.a
                || (first..insn.b + insn.c).any(virtual_slot)
                || index + 1 == budget
            {
                return None;
            }
            let store = decode(code, insn.next)?;
            if store.op != Op::SET_ITEM
                || store.a != mul.a
                || store.c != insn.a
                || virtual_slot(store.b)
                || store.b == insn.a
            {
                return None;
            }
            let after = rec.live.index_of(store.next)?;
            if [build.a, mul.a, insn.a]
                .into_iter()
                .any(|slot| rec.live.contains(after, slot as u32))
            {
                return None;
            }
            if insn.op == Op::CALL && !slice_callee(rec, build, &insn, first)? {
                return None;
            }
            return Some((mul, insn, store));
        } else if virtual_slot(insn.a) || reads(&insn)?.into_iter().flatten().any(virtual_slot) {
            return None;
        }
    }
    None
}

/// Check the callable without predicting register contents. The actual load and its
/// identity guard are still recorded in their original order.
fn slice_callee(rec: &Recorder, build: &Insn, call: &Insn, slot: usize) -> Option<bool> {
    let code = rec.code();
    let rt = access::runtime(rec);
    let expected = rt.ty(BuiltinType::Slice).value(rt);
    let mut next = build.next;
    let mut writer = None;
    while next < call.pc {
        let insn = decode(code, next)?;
        if insn.a == slot {
            writer = Some(insn);
        }
        next = insn.next;
    }
    let value = if let Some(load) = writer {
        if load.op != Op::LOAD_GLOBAL {
            return None;
        }
        let name = code.global_sites().get(load.d as usize)?.name;
        // SAFETY: the live Python frame has a function in its header.
        let func = unsafe { vm::function::frame_function(access::frame_function_value(rec)) };
        helpers::global_lookup_now(func.globals(), func.builtins(), name)
    } else {
        let before = rec.live.index_of(build.pc)?;
        if !rec.live.contains(before, slot as u32) {
            return None;
        }
        rec.value(slot)
    };
    Some(value == expected)
}

fn start(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    if insn.op != Op::BUILD_LIST
        || insn.c != 1
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        // A side trace of the group's guard must be able to run the ordinary bytecodes.
        || (rec.side && rec.count == 1)
        || insn.a < rec.code().nlocals()
        || rec.value(insn.b).is_heap()
        || access::runtime(rec).heap().alloc_observed()
    {
        return Ok(false);
    }
    let Some((mul, slice, store)) = plan(rec, insn) else {
        return Ok(false);
    };
    let item = access::value_ref(rec, insn.b)?;
    rec.snap_override = Some(rec.snapshot_parts(insn.pc)?);
    rec.fill_slice = Some(Plan {
        next: insn.next,
        mul_pc: mul.pc,
        slice_pc: slice.pc,
        store,
        item,
        repeats: IrRef::NONE,
        parts: [IrRef::NONE; 3],
        done: false,
    });
    rec.set(insn.a, IrRef::NONE);
    Ok(true)
}

/// Returns whether this opcode was consumed by the group instead of its normal lowering.
pub(super) fn record(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let Some(mut plan) = rec.fill_slice.take() else {
        return start(rec, insn);
    };
    let result = advance(rec, insn, &mut plan);
    rec.fill_slice = Some(plan);
    result
}

fn advance(rec: &mut Recorder, insn: &Insn, plan: &mut Plan) -> RecResult<bool> {
    if insn.pc != plan.next {
        return Err(Abort("slice fill left its straight-line group"));
    }
    plan.next = insn.next;
    if insn.pc == plan.mul_pc {
        plan.repeats = if insn.op == Op::MULVV {
            if !rec.value(insn.c).is_int() {
                return Err(Abort("slice fill repeat count is not a small int"));
            }
            access::value_ref(rec, insn.c)?
        } else {
            let count = rec
                .code()
                .consts()
                .get(insn.c)
                .copied()
                .filter(|value| value.is_int())
                .ok_or(Abort("slice fill repeat constant is not a small int"))?;
            rec.constant(count)?
        };
        rec.set(insn.a, IrRef::NONE);
        return Ok(true);
    }
    if insn.pc == plan.slice_pc {
        if insn.op == Op::CALL {
            let callee = insn.b - 2;
            let rt = access::runtime(rec);
            let slice = rt.ty(BuiltinType::Slice).value(rt);
            if rec.value(callee) != slice {
                return Err(Abort("slice fill constructor is not builtin slice"));
            }
            let target = access::value_ref(rec, callee)?;
            calls::guard_identity(rec, target, slice)?;
        }
        for index in 0..insn.c {
            let slot = insn.b + index;
            let bound = rec.value(slot);
            if !bound.is_int() && !bound.is_none() {
                return Err(Abort("slice fill bound is not a small int or None"));
            }
            plan.parts[index] = access::value_ref(rec, slot)?;
        }
        rec.set(insn.a, IrRef::NONE);
        if insn.op == Op::BUILD_SLICE {
            rec.slice_next = access::fused_slice(rec, insn).unwrap_or(insn.next);
            // The interpreter may execute the store as part of this instruction.
            if rec.slice_next == plan.store.next {
                emit(rec, plan)?;
                plan.next = rec.slice_next;
            }
        }
        return Ok(true);
    }
    if insn.pc == plan.store.pc {
        emit(rec, plan)?;
        return Ok(true);
    }

    if !matches!(
        insn.op,
        Op::MOVE
            | Op::LOAD_LOCAL
            | Op::LOAD_CONST
            | Op::LOAD_SMALLINT
            | Op::LOAD_NONE
            | Op::LOAD_BOOL
            | Op::LOAD_GLOBAL
    ) {
        let args = reads(insn).ok_or(Abort("unsupported slice fill operand"))?;
        if !args.into_iter().flatten().all(|slot| rec.value(slot).is_int()) {
            return Err(Abort("slice fill arithmetic is not on small ints"));
        }
        if args[1].is_none()
            && !rec.code().consts().get(insn.c).is_some_and(|value| value.is_int())
        {
            return Err(Abort("slice fill arithmetic constant is not a small int"));
        }
    }
    Ok(false)
}

fn emit(rec: &mut Recorder, plan: &mut Plan) -> RecResult<()> {
    if Gc::<List>::exact(rec.value(plan.store.b)).is_none() {
        return Err(Abort("slice fill receiver is not an exact list"));
    }
    let target = access::value_ref(rec, plan.store.b)?;
    let [start, stop, step] = plan.parts;
    helpers::guard_unobserved_allocs(rec)?;
    let result = helpers::call(
        rec,
        helpers::LIST_FILL_SLICE,
        &[target, start, stop, step, plan.item, plan.repeats],
    )?;
    let missing = rec.kval(Value::MISSING)?;
    // MISSING can only be returned before the first write.
    rec.guard(IrOp::NE, result, missing)?;
    plan.done = true;
    Ok(())
}

pub(super) fn finish(rec: &mut Recorder, next: u32) -> RecResult<()> {
    let Some(plan) = &rec.fill_slice else {
        return Ok(());
    };
    if next != plan.next || rec.generic || !rec.frames.is_empty() {
        return Err(Abort("slice fill did not stay in its straight-line group"));
    }
    if plan.done {
        rec.fill_slice = None;
        rec.snap_override = None;
        rec.needsnap = true;
    }
    Ok(())
}
