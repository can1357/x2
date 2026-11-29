//! One-shot recording capture and root trace replacement.

use core::cell::{Cell, RefCell};
use std::collections::HashSet;

use vm::binding::{
    Fault, Gc, IntoReturn, Language, MethodDef, Object, PyResult, Rt, Str, Value, class_payload, native,
};
use vm::code::Code;
use vm::jit_api::AnchorKind;

use crate::compile::Compiler;
use crate::engine::TraceStart;
use crate::ir::{IrBuf, IrOp, IrRef};
use crate::record::{Finished, Link};
use crate::trace::Abort;

use super::{busy, code_arg, engine, optional, trace};

/// A recording caught before assembly, not a failed trace.
pub(crate) const CAPTURED: Abort = Abort("captured");
/// A root retired explicitly in favour of edited IR, not because it failed.
pub(crate) const REPLACED: Abort = Abort("replaced by inline IR");

#[derive(Clone, Copy)]
struct Target {
    code: Gc<Code>,
    pc: u32,
    kind: AnchorKind,
    install: bool,
}

/// The pending anchor and the last unread capture. Only the pending anchor is a GC edge.
#[derive(Default)]
pub(crate) struct Capture {
    pending: Cell<Option<Target>>,
    result: RefCell<Option<CaptureReport>>,
}

impl Capture {
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn wants(&self, code: Gc<Code>) -> bool {
        self.pending.get().is_some_and(|target| target.code == code)
    }

    fn take_target(&self, start: &TraceStart) -> Option<Target> {
        let target = self.pending.get()?;
        if start.parent.is_some() || target.kind != start.kind || target.pc != start.anchor
            || target.code != start.code
        {
            return None;
        }
        self.pending.set(None);
        Some(target)
    }

    /// Keeps the requested code alive until the pending capture is attempted or replaced.
    pub(crate) fn report_roots(&self, roots: &mut gc::Roots<'_>) {
        if let Some(target) = self.pending.get() {
            roots.object(target.code.as_ptr());
        }
    }

    /// Copies the finished recording into the report. True means not to install it.
    pub(crate) fn finish(&self, recording: &Finished) -> bool {
        let Some(target) = self.take_target(&recording.start) else { return false };
        self.result.replace(Some(CaptureReport::Finished {
            ir: crate::ir::dump::dump(&recording.ir),
            plain: crate::ir::dump::dump(&recording.plain),
            link: trace::link_name(recording.link, false),
            loop_error: recording.loop_error.as_ref().map(|error| format!("{error:?}")),
            max_top: recording.max_top,
            max_frames: recording.max_frames,
        }));
        !target.install
    }

    /// Reports a recording that ended before it reached the backend.
    pub(crate) fn abort(&self, start: &TraceStart, reason: Abort) {
        if self.take_target(start).is_some() {
            self.result.replace(Some(CaptureReport::Aborted(reason.0)));
        }
    }
}

enum CaptureReport {
    Finished {
        ir: String,
        plain: String,
        link: &'static str,
        loop_error: Option<String>,
        max_top: u32,
        max_frames: u32,
    },
    Aborted(&'static str),
}

impl<L: Language> IntoReturn<L> for CaptureReport {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let record = Object::<L>::new(rt)?;
        match self {
            Self::Finished { ir, plain, link, loop_error, max_top, max_frames } => {
                record.set(rt, "ir", ir)?;
                record.set(rt, "plain", plain)?;
                record.set(rt, "link", link)?;
                record.set(rt, "loop_error", loop_error)?;
                record.set(rt, "max_top", max_top)?;
                record.set(rt, "max_frames", max_frames)?;
            }
            Self::Aborted(reason) => record.set(rt, "abort", reason)?,
        }
        Ok(record.value())
    }
}

/// Captures the next recording at the given function entry or loop header (word offset).
/// Pass a true third argument to install the recording as well.
#[native]
fn capture(rt: &mut Rt, function: Value, args: &[Value]) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let pc = optional(args, 0);
    let install = match optional(args, 1) {
        None => false,
        Some(flag) if flag.is_bool() => flag.as_bool(),
        Some(_) => return Err(Fault::type_error("install must be a boolean")),
    };
    vm::code::prepare_rt(rt, code)?;
    let (pc, kind) = match pc {
        None => (0, AnchorKind::Entry),
        Some(pc) => (super::control::loop_header(&code, pc)?, AnchorKind::Loop),
    };
    engine.abort_for_introspection(rt)?;
    if install && kind == AnchorKind::Loop {
        code.add_jit_policy(vm::code::JitPolicy::MANAGED_LOOP_TRACES);
    }
    engine.capture.pending.set(Some(Target { code, pc, kind, install }));
    engine.park(code, kind, pc, 1);
    Ok(())
}

/// Takes the last completed capture or recording abort, or returns None if there is none.
#[native]
fn captured(rt: &mut Rt) -> Result<Option<CaptureReport>, Fault> {
    Ok(engine(rt)?.capture.result.try_borrow_mut().map_err(|_| busy())?.take())
}

/// Replaces a root trace with edited IR. Malformed text can miscompile or crash.
#[native]
fn install_ir(rt: &mut Rt, handle: Value, text: Gc<Str>) -> Result<trace::Trace, Fault> {
    let engine = engine(rt)?;
    let handle = class_payload::<trace::Trace>(rt, &handle)
        .ok_or_else(|| Fault::type_error("expected a Trace handle"))?;
    handle.resolve(engine)?;
    let id = reinstall(rt, handle.id(), &text.to_string())?;
    Ok(trace::Trace::of(engine, id))
}

/// Installs edited text in place of a live root trace and returns the new trace ID.
/// Even text that passes validation can miscompile or crash.
pub(crate) fn reinstall(rt: &mut Rt, id: u32, text: &str) -> Result<u32, Fault> {
    let engine = engine(rt)?;
    let old = trace::resolve(engine, id)?;
    if old.parent.is_some() {
        return Err(Fault::value("cannot reinstall a side trace"));
    }
    if engine.trace_at(old.code, old.anchor) != Some(id) {
        return Err(Fault::lookup("trace is no longer live at its anchor"));
    }
    let original = old.ir.get().ok_or_else(|| Fault::runtime("trace IR was not retained"))?;
    let link = *old.link.get().ok_or_else(|| Fault::runtime("trace has no recorded link"))?;
    let mut ir = crate::ir::parse::parse(text).map_err(|error| Fault::value(error.to_string()))?;
    ir.sample_sites.clone_from(&original.sample_sites);
    validate(&ir, original, &old, link)?;
    engine.check_retirement_idle()?;
    if !engine.deps().can_flush() {
        return Err(busy());
    }
    engine.abort_for_introspection(rt)?;
    if !engine.deps().begin_replacement(id) {
        return Err(Fault::lookup("trace dependencies have changed"));
    }
    let start = TraceStart {
        code: old.code,
        kind: old.kind,
        anchor: old.anchor,
        pc: old.code.at(old.anchor),
        latch: core::ptr::null(),
        base: core::ptr::null_mut(),
        parent: None,
        seed_generators: false,
        nest: false,
        apart: false,
    };
    engine.retire(&old, REPLACED, false);
    let extent = old.recorded_extent.get();
    let new = match Compiler::install_ir(
        engine, &ir, old.roots(), start, extent, (link, old.own_tail.get()), true,
    ) {
        Ok(id) => id,
        Err(reason) => {
            engine.deps().begin(crate::deps::Entry::Patched);
            engine.cut_entry(&old);
            return Err(Fault::runtime(reason.0));
        }
    };
    if old.kind == AnchorKind::Loop {
        old.code.add_jit_policy(vm::code::JitPolicy::MANAGED_LOOP_TRACES);
    }
    if engine.options().retain() & vm::state::JIT_DUMP_IR != 0 && let Some(trace) = engine.trace(new) {
        ir.id = new;
        let mut plain = if link == Link::Loop {
            old.plain.get().unwrap_or(original).clone()
        } else {
            ir.clone()
        };
        plain.id = new;
        let _ = trace.plain.set(plain);
        let _ = trace.ir.set(ir);
    }
    Ok(new)
}

fn validate(ir: &IrBuf, original: &IrBuf, old: &crate::trace::Trace, link: Link) -> Result<(), Fault> {
    if ir.assembled || ir.start_pc != original.start_pc {
        return Err(Fault::value("expected pre-assembly IR at the original anchor"));
    }
    let pointer_const = |op| matches!(op, IrOp::KOBJ | IrOp::KPTR | IrOp::KVAL);
    let allowed: HashSet<_> = original.iter_consts().filter_map(|r| {
        let ins = original.ins(r);
        pointer_const(ins.op()).then(|| (ins.op() as u8, ins.t.base().0, original.payload(r)))
    }).collect();
    let roots: HashSet<_> = old.roots().iter().map(|value| value.to_bits()).collect();
    for r in ir.iter_consts().filter(|&r| pointer_const(ir.op(r))) {
        let ins = ir.ins(r);
        let original = allowed.contains(&(ins.op() as u8, ins.t.base().0, ir.payload(r)));
        let rooted = matches!(ins.op(), IrOp::KOBJ | IrOp::KVAL)
            && ir.const_bits(r).is_some_and(|bits| roots.contains(&bits));
        if !original && !rooted {
            return Err(Fault::value(format!("K{:03}: constant is not from the original trace", r.const_number())));
        }
    }
    crate::ir::verify::verify(ir, Some(crate::helpers::table())).map_err(|error| Fault::value(error.to_string()))?;
    if original.snaps().first().is_some_and(|snap| snap.ins == IrRef::FIRST && snap.nent == 0 && snap.depth == 0)
        && !ir.snaps().first().is_some_and(|snap| {
            snap.ins == IrRef::FIRST && snap.nent == 0 && snap.depth == 0
                && snap.pc == original.snaps()[0].pc && snap.flags == original.snaps()[0].flags
        })
    {
        return Err(Fault::value("trace entry exit must preserve its original empty snapshot"));
    }
    let (top, depth) = old.recorded_extent.get();
    let (top, depth) = original.snaps().iter().fold((top, depth), |(top, depth), snap| {
        (top.max(u32::from(snap.topslot)), depth.max(u32::from(snap.depth)))
    });
    for (n, snap) in ir.snaps().iter().enumerate() {
        if u32::from(snap.topslot) > top || u32::from(snap.depth) > depth {
            return Err(Fault::value(format!("snap {n}: exceeds original frame extent")));
        }
        for (marker, _) in markers(ir.snap_entries(n as u32)) {
            if marker.flags() & crate::ir::SnapEntry::GEN == 0
                && (marker.slot() < abi::FRAME_HEADER_SLOTS as u32 || marker.slot() > u32::from(snap.topslot))
            {
                return Err(Fault::value(format!("snap {n}: frame marker outside snapshot extent")));
            }
        }
    }
    if ir.inst_refs().any(|r| ir.op(r) == IrOp::LOOP) != (link == Link::Loop) {
        return Err(Fault::value("LOOP does not match the original link"));
    }
    let (Some(last), Some(original_last)) = (ir.snaps().last(), original.snaps().last()) else {
        return Err(Fault::value("trace needs a final snapshot"));
    };
    if link != Link::Loop {
        let tail = ir.snap_entries((ir.snaps().len() - 1) as u32);
        let old_tail = original.snap_entries((original.snaps().len() - 1) as u32);
        let shapes_match = markers(tail).map(|(word, data)| {
            (word.slot(), word.flags(), word.aux(), data, ir.const_bits(word.value()))
        }).eq(markers(old_tail).map(|(word, data)| {
            (word.slot(), word.flags(), word.aux(), data, original.const_bits(word.value()))
        }));
        if last.pc != original_last.pc || last.depth != original_last.depth
            || last.is_sync() != original_last.is_sync() || !shapes_match
        {
            return Err(Fault::value("final snapshot does not match the original link"));
        }
    }
    Ok(())
}

fn markers(entries: &[crate::ir::SnapEntry]) -> impl Iterator<Item = (crate::ir::SnapEntry, crate::ir::SnapEntry)> + '_ {
    let mut entries = entries.iter().copied();
    core::iter::from_fn(move || {
        let marker = entries.find(|entry| entry.is_frame())?;
        Some((marker, entries.next()?))
    })
}

/// Python natives exported by this module.
pub(super) const PY: &[MethodDef] = &[capture::PY, captured::PY, install_ir::PY];
/// JavaScript natives exported by this module.
pub(super) const JS: &[MethodDef] = &[capture::JS, captured::JS, install_ir::JS];
