//! Trace policy, hot counters and explicit retirement.

use vm::binding::{Fault, Gc, MethodDef, Rt, Value, native};
use vm::code::{self, Code, JitPolicy};
use vm::jit_api::JitEngine;
use vm::state::VmThread;

use super::{busy, code_arg, engine, function_arg, optional};
use crate::engine::Engine;
use crate::record::TraceRecorder;
use crate::trace::Abort;

/// Allows traces to be recorded in `function`'s code.
#[native]
fn on(rt: &mut Rt, function: Value) -> Result<(), Fault> {
    engine(rt)?;
    code_arg(rt, function)?.remove_jit_policy(JitPolicy::NO_TRACE);
    Ok(())
}

/// Disallows traces in `function`'s code and retires the traces anchored there.
#[native]
fn off(rt: &mut Rt, function: Value) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    engine.check_retirement_idle()?;
    drop(engine.code_counters.try_borrow_mut().map_err(|_| busy())?);
    engine.abort_for_introspection(rt)?;
    code.add_jit_policy(JitPolicy::NO_TRACE);
    engine.retire_code(code, Abort("off"), false)
}

/// Sets whether new traces may not inline `function` (by default, disallow inlining).
#[native]
fn no_inline(rt: &mut Rt, function: Value, args: &[Value]) -> Result<(), Fault> {
    engine(rt)?;
    let code = code_arg(rt, function)?;
    match optional(args, 0) {
        None => code.add_jit_policy(JitPolicy::NO_INLINE),
        Some(flag) if flag.is_bool() => {
            if flag.as_bool() {
                code.add_jit_policy(JitPolicy::NO_INLINE);
            } else {
                code.remove_jit_policy(JitPolicy::NO_INLINE);
            }
        }
        Some(_) => return Err(Fault::type_error("flag must be a boolean")),
    }
    Ok(())
}

/// Trips the entry hot counter on `function`'s next `ENTER`.
#[native]
fn trip(rt: &mut Rt, function: Value) -> Result<(), Fault> {
    engine(rt)?;
    let code = code_arg(rt, function)?;
    prepare(rt, code)?;
    code.trip_next_entry();
    Ok(())
}

/// Trips `function`'s loop hot counter on the next back edge to word offset `pc`.
#[native]
fn trip_loop(rt: &mut Rt, function: Value, pc: Value) -> Result<(), Fault> {
    engine(rt)?;
    let code = code_arg(rt, function)?;
    prepare(rt, code)?;
    let pc = loop_header(&code, pc)?;
    code.add_jit_policy(JitPolicy::MANAGED_LOOP_TRACES);
    // SAFETY: the prepared code owns a hot counter for this loop header; the GIL guards it.
    unsafe { *code.loop_counter(pc) = 1 };
    Ok(())
}

/// Validates a word offset against the loop-header table of the prepared `code`.
pub(super) fn loop_header(code: &Code, pc: Value) -> Result<u32, Fault> {
    let word = if pc.is_float() {
        let number = pc.as_f64();
        let word = number as u32;
        (f64::from(word) == number).then_some(word)
    } else if pc.is_bool() {
        None
    } else {
        objects::int::to_i64(pc).and_then(|word| u32::try_from(word).ok())
    };
    word.filter(|word| code.loops().binary_search(word).is_ok())
        .ok_or_else(|| Fault::value("pc is not a loop header"))
}

fn prepare(rt: &mut Rt, code: Gc<Code>) -> Result<(), Fault> {
    // SAFETY: the native is running with a live VM's runtime, and only `vm` is used here.
    let vm = unsafe { VmThread::from_rt(rt) };
    Ok(code::prepare(vm, code)?)
}

/// Permanently retires the given code's traces and invalidates dependent traces; without an
/// argument, flushes all traces and unpatches every anchor.
#[native]
fn flush(rt: &mut Rt, args: &[Value]) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let target = optional(args, 0)
        .map(|value| {
            let code = code_arg(rt, value)?;
            let dependency = function_arg(value).map(|f| f.header_ptr().addr().get());
            Ok::<_, Fault>((code, dependency))
        })
        .transpose()?;
    engine.check_retirement_idle()?;
    if target.is_none_or(|(_, dependency)| dependency.is_some()) {
        // Invalidating a dependent trace can fall back to releasing all traces.
        engine.check_trace_flush_idle()?;
    }
    if target.is_none() && engine.baseline().is_some_and(|tier| !tier.can_flush()) {
        return Err(busy());
    }
    engine.abort_for_introspection(rt)?;
    if let Some((code, dependency)) = target {
        engine.retire_code(code, Abort("flush"), true)?;
        if let Some(object) = dependency {
            engine.invalidate(object, objects::JitDepChange::Changed);
        }
    } else {
        // SAFETY: the native is running with a live VM's runtime, and only `vm` is used here.
        let vm = unsafe { VmThread::from_rt(rt) };
        JitEngine::flush(engine, vm);
    }
    Ok(())
}

impl Engine {
    /// Stops the recording before a native changes the engine, or reports a busy recorder.
    pub(super) fn abort_for_introspection(&self, rt: &mut Rt) -> Result<(), Fault> {
        let Some((code, pc)) = self.recording() else {
            return Ok(());
        };
        let armed = self.state.try_borrow_mut().map_err(|_| busy())?.armed.get(&pc).copied();
        drop(self.code_counters.try_borrow_mut().map_err(|_| busy())?);
        if let Some((_, promoted)) = armed {
            drop(self.anchor_cache.try_borrow_mut().map_err(|_| busy())?);
            if promoted && let Some(tier) = self.baseline() {
                drop(self.loop_slots.try_borrow_mut().map_err(|_| busy())?);
                if !tier.can_repatch(code) {
                    return Err(busy());
                }
            }
        }
        if !self.compiler.get()
            .and_then(|compiler| compiler.as_any().downcast_ref::<TraceRecorder>())
            .is_some_and(TraceRecorder::can_abort)
        {
            return Err(busy());
        }
        // SAFETY: introspection natives run with the runtime of a live VM. No engine borrow
        // survives the preflight, and aborting does not call guest code or release the GIL.
        let vm = unsafe { VmThread::from_rt(rt) };
        JitEngine::abort_recording(self, vm, "introspection");
        Ok(())
    }

    /// Checks the engine's interior borrows before unpatching anchors and retiring roots.
    pub(super) fn check_retirement_idle(&self) -> Result<(), Fault> {
        drop(self.state.try_borrow_mut().map_err(|_| busy())?);
        drop(self.anchor_cache.try_borrow_mut().map_err(|_| busy())?);
        drop(self.loop_slots.try_borrow_mut().map_err(|_| busy())?);
        drop(self.superseded.try_borrow_mut().map_err(|_| busy())?);
        Ok(())
    }

    fn check_trace_flush_idle(&self) -> Result<(), Fault> {
        drop(self.generation.try_borrow_mut().map_err(|_| busy())?);
        drop(self.retired.try_borrow_mut().map_err(|_| busy())?);
        drop(self.caller_hits.try_borrow_mut().map_err(|_| busy())?);
        drop(self.exit_links.try_borrow_mut().map_err(|_| busy())?);
        if !self.deps.can_flush() {
            return Err(busy());
        }
        Ok(())
    }

    fn retire_code(&self, code: Gc<Code>, reason: Abort, permanent: bool) -> Result<(), Fault> {
        let roots: Vec<_> = {
            let state = self.state.try_borrow().map_err(|_| busy())?;
            // Select only live anchors and retire in trace-id order, not hash order.
            state.traces.iter().filter(|trace| {
                trace.code == code && state.anchors.get(&code.at(trace.anchor).addr())
                    .is_some_and(|anchor| anchor.trace == trace.id)
            }).cloned().collect()
        };
        for trace in roots {
            self.retire(&trace, reason, permanent);
            if permanent {
                self.cut_entry(&trace);
            }
        }
        Ok(())
    }
}

pub(super) const PY: &[MethodDef] = &[on::PY, off::PY, no_inline::PY, trip::PY, trip_loop::PY, flush::PY];
pub(super) const JS: &[MethodDef] = &[on::JS, off::JS, no_inline::JS, trip::JS, trip_loop::JS, flush::JS];
