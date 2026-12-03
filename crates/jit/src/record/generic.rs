//! The generic fallback (jit-ir.md §5.5): an instruction without a lowering runs in the
//! interpreter through `CALLG`.
//!
//! **Protocol.** Before the instruction: the instruction's snapshot (the state before it);
//! `CALLG K32(pc)`, whose code writes every value entry of that snapshot back to its frame
//! slot, publishes `th.pc`/`th.base` and calls the stepping entry ([`crate::helpers::STEP`]).
//! After it (the recorder saw where the interpreter went): a `SNAP_SYNC` snapshot at the
//! boundary the interpreter published, the guards `FLOAD th.pc == KPTR(next)` and `FLOAD
//! th.base == BASE` (another outcome, an exception included, leaves the trace with the
//! interpreter state already in memory), and a forgotten slot map: the step may have written
//! any slot, so every later read loads the slot again, with a fresh type guard when the use
//! needs a type. A call-family step first pins its callee (a class by identity, any other
//! heap callee by its exact type), so a polymorphic site that reaches a Python callee exits
//! before the call instead of stepping into a nested frame.
//!
//! **Inside inlined frames** ([`Recorder::open_frames`], [`Recorder::close_frames`]) the
//! frames exist only in the trace, so the step makes them real first, exactly as an exit
//! through the instruction's snapshot would: the snapshot's value entries of every frame, the
//! four header words of each frame marker, the recursion depth, and for an inline async body
//! its coroutine (made by the trace before the snapshot, never by the step) with its
//! handled-exception entry linked. Invariants:
//! - The memory state the interpreter steps in equals `exit::restore` of that snapshot; only
//!   frames a marker alone rebuilds qualify (function, continuation and inline async frames;
//!   no generator body, whose slots live in its object's image).
//! - The step ends at the recorded next instruction of the same frame, or the trace is
//!   left: `x2_jit_step_frames` compares the published pair itself and reports another
//!   boundary (a caught exception, a branch, an entered frame), or a frame object the step
//!   made for one of the frames (`sys._getframe`, `cr_frame`: it reads its frame on the
//!   stack), through the step exit with the frames still real. So no guard follows and no `SNAP_SYNC` snapshot names inlined frames.
//! - On the recorded outcome the frames are the trace's again (depth back, entries unlinked)
//!   before any trace code runs: `th.depth` never counts inlined frames in trace code.
//! - After the step the frame it ran in is read again: every slot of it that is live at the
//!   next instruction is loaded right after the `CALLG`, before anything can collect (an
//!   inlined frame's memory is not reported while the trace runs). The loop frame's slots are
//!   forgotten and load on demand, as at depth 0. The inlined frames between keep their refs,
//!   and so do header words, saved words and an async body's coroutine: no instruction writes
//!   a frame it does not run in but through a frame object, which ends the trace (above).

use abi::{Ins, Op, Value};

use objects::{Gc, Type};

use super::access::{self, guard_type_is, heap_ref, k32, kptr, runtime};
use super::{Abort, Insn, RecResult, Recorder, calls};
use crate::ir::{Field, IrOp, IrRef, IrType};

/// Records `insn` as `CALLG` (from `before`, or from `after` for an outcome the trace cannot
/// specialise on): the instruction's snapshot, then the step.
pub(super) fn callg(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    // The step may write any object the frame reaches, a virtual match array included.
    super::js::regexp_match::forget_all(rec);
    if rec.depth() != 0
        && let Err(abort) = rec.open_frames()
    {
        if rec.callg_ops.is_some() && matches!(insn.op, Op::CALL | Op::CALL_KW | Op::CALL_METHOD) {
            eprintln!("[jit] unsupported inline call at pc {}: {}", insn.pc, rec.describe_callee(insn));
        }
        return Err(abort);
    }
    // The step writes the frame back as `Value`s: no slot may hold a wide int (`i64`), so they
    // are boxed first, and a snapshot the instruction took with them is taken again.
    let wide = rec.wide_slots();
    for &slot in &wide {
        let r = rec.get_val(slot)?;
        let boxed = access::box_wide(rec, r)?;
        rec.set(slot, boxed);
    }
    if !wide.is_empty() {
        rec.needsnap = true;
    }
    if matches!(insn.op, Op::CALL | Op::CALL_KW | Op::CALL_METHOD) {
        guard_native_callee(rec, insn)?;
    }
    if rec.depth() != 0 {
        // (Its own snapshot, after the guards: what it marks as held in memory no exit reads.)
        rec.snap_step()?;
    } else if rec.run_start().is_some() {
        // The step writes the snapshot's slots back to the frame: a pure run's snapshot is
        // the state before the run, without what the run's instructions computed, so the
        // run ends and the step takes the state as it is now.
        rec.end_run();
        rec.snap_after(insn.pc)?;
    } else {
        rec.snap()?;
    }
    let pc = k32(rec, insn.pc)?;
    rec.emit(IrOp::CALLG, IrType::NIL, pc.0, 0)?;
    rec.note_generic();
    Ok(())
}

/// Pins the callee of a call-family `CALLG` (in `R[B-2]`) to what it was at recording, a
/// callee that ran no Python frame: a class by identity (every class has a metaclass, so its
/// type says nothing), any other heap callee by its exact type (a Python function, bound
/// method or callable instance has another one). A polymorphic site that reaches a Python
/// callee then exits before the call, where a side trace can inline it, instead of stepping
/// into a nested frame.
fn guard_native_callee(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(slot) = insn.b.checked_sub(2) else {
        return Ok(());
    };
    let callee = rec.value(slot);
    let Some(r) = heap_ref(rec, slot)? else {
        return Ok(());
    };
    if Gc::<Type>::downcast(callee).is_some() {
        calls::guard_identity(rec, r, callee)?;
        return Ok(());
    }
    guard_type_is(rec, r, runtime(rec).type_of(callee))
}

/// The abort reason of a `CALLG` step of `op` that left Python running in another frame.
pub(super) const fn entered_python(op: Op) -> &'static str {
    match op {
        Op::CALL => "call into Python: CALLG of CALL",
        Op::CALL_METHOD => "call into Python: CALLG of CALL_METHOD",
        Op::CALL_KW => "call into Python: CALLG of CALL_KW",
        Op::CALL_EX => "call into Python: CALLG of CALL_EX",
        Op::ITER_NEXT => "call into Python: CALLG of ITER_NEXT",
        Op::GET_ITER => "call into Python: CALLG of GET_ITER",
        Op::LOAD_ATTR | Op::LOAD_METHOD => "call into Python: CALLG of an attribute load",
        Op::STORE_ATTR => "call into Python: CALLG of STORE_ATTR",
        Op::GET_ITEM | Op::GET_ITEM_K => "call into Python: CALLG of GET_ITEM",
        Op::SET_ITEM | Op::SET_ITEM_K => "call into Python: CALLG of SET_ITEM",
        _ => "call into Python: CALLG of an operator or other instruction",
    }
}

/// Records the boundary after a `CALLG` step (of the instruction `_insn`): the interpreter
/// published `th_pc` (an instruction start of the loop frame's code) and `th_base`.
pub(super) fn after(
    rec: &mut Recorder,
    insn: &Insn,
    th_pc: *const Ins,
    th_base: *mut Value,
) -> RecResult<()> {
    if th_base != rec.st().base {
        return Err(Abort(entered_python(insn.op)));
    }
    let code = rec.code();
    // SAFETY: the recorder core checked that control is in the frame being recorded, so
    // `th_pc` is an instruction start of its code's execution copy.
    let next = unsafe { code.pc_of(th_pc) };
    if rec.depth() != 0 {
        return rec.close_frames(insn.pc, next);
    }
    rec.sync_snap(next)?;
    let pc = rec.emit(IrOp::FLOAD, IrType::PTR, IrRef::TH.0, Field::ThPc as u16)?;
    let expected = kptr(rec, th_pc as usize)?;
    rec.guard(IrOp::EQ, pc, expected)?;
    let base = rec.emit(IrOp::FLOAD, IrType::PTR, IrRef::TH.0, Field::ThBase as u16)?;
    rec.guard(IrOp::EQ, base, IrRef::BASE)?;
    rec.forget_slots();
    Ok(())
}
