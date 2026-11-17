//! From a finished recording to an installed trace: the [`record::Backend`] the engine
//! registers with its recorder (docs/contracts/jit.md §10.5).
//!
//! The recorder hands over the loop-optimised IR ([`record::Finished`]); this backend
//! assembles it for the host instruction set (`asm::x64` or `asm::arm64`) straight into the
//! engine's machine-code reservation and installs it with its runtime snapshots and roots
//! ([`Engine::install_trace`]; a side trace with its parent exit's state stored by its head,
//! [`Engine::install_side_trace`]). An assembler error becomes the trace's abort reason, so the
//! engine penalises or blacklists the anchor; a full machine-code area makes the engine
//! flush every trace and assemble again from an untouched copy of the IR.

use abi::Value;
use vm::jit_api::AnchorKind;

use crate::asm::{AsmError, DownRecLink, Input, UpRecLink};
use crate::engine::{Engine, MCODE_FULL};
use crate::helpers;
use crate::ir::IrBuf;
use crate::mcode::Reservation;
use crate::record::{self, Finished, Link};
use crate::trace::{Abort, BoxType, ExitKind, Placed, TraceSpec};

#[cfg(target_arch = "aarch64")]
use crate::asm::arm64::{assemble_into, fast_exits};
#[cfg(target_arch = "x86_64")]
use crate::asm::x64::{assemble_into, fast_exits};

/// The backend of the host instruction set.
#[derive(Clone, Copy, Debug, Default)]
pub struct Compiler;

/// The trace abort for an assembler error.
const fn abort_of(error: AsmError) -> Abort {
    match error {
        AsmError::McodeFull => MCODE_FULL,
        other => Abort(other.reason()),
    }
}

impl record::Backend for Compiler {
    fn install(&self, engine: &Engine, trace: Finished) -> Result<u32, Abort> {
        let Finished {
            ir,
            start,
            roots,
            max_top,
            max_frames,
            link,
            ..
        } = trace;
        let parent_exit = match start.parent {
            Some(parent) => Some(
                engine
                    .trace(parent.trace)
                    .and_then(|trace| trace.snapshots.get(parent.exit as usize).cloned())
                    .ok_or(Abort("parent trace flushed"))?,
            ),
            None => None,
        };
        // A trace that stops at an instruction of its root frame (a side trace at an anchor,
        // an entry trace at a loop header) links to the trace anchored there, if any: it
        // writes its last snapshot back and jumps straight into it (docs/contracts/jit.md §14).
        let target = (link == Link::Stop)
            .then(|| ir.snaps().last())
            .flatten()
            .and_then(|snap| engine.trace_at(start.code, snap.pc))
            .and_then(|id| engine.trace(id))
            .map(|trace| trace.entry.addr() as u64);
        // Up-recursion re-enters a root trace's own start one frame up; a side trace leaves
        // through its last snapshot instead (the exit builds the frames, the interpreter
        // enters the function, whose entry trace takes over).
        // A call link enters the callee's entry trace with its frame pushed; a return link
        // pops the frame and continues in the caller's trace (docs/contracts/jit.md §14.1).
        let uprec = match link {
            Link::UpRec if start.parent.is_none() => Some(UpRecLink {
                extent: max_top,
                frames: max_frames,
                target: None,
            }),
            // Without its target (flushed meanwhile) the trace leaves through the callee's
            // entry snapshot: the interpreter makes the call.
            Link::Call(callee) => engine.trace(callee).map(|callee| UpRecLink {
                extent: callee.room(),
                frames: callee.max_frames.get(),
                target: Some(callee.entry.addr() as u64),
            }),
            _ => None,
        };
        // `target: 0` is the trace's own start (self down-recursion, LuaJIT's
        // `LJ_TRLINK_DOWNREC` to itself): its room is its own, its code the same.
        let caller = match link {
            Link::DownRec { target, .. } if target != 0 => Some(
                engine
                    .trace(target)
                    .ok_or(Abort("return link target flushed"))?,
            ),
            _ => None,
        };
        let downrec = match (link, &caller) {
            (Link::DownRec { k, .. }, Some(caller)) => Some(DownRecLink {
                k,
                extent: caller.room(),
                target: caller.entry.addr() as u64,
            }),
            (Link::DownRec { k, .. }, None) => Some(DownRecLink {
                k,
                extent: max_top,
                target: 0,
            }),
            _ => None,
        };
        let input = Input {
            calls: helpers::table(),
            code_addr: start.code.at(0).addr() as u64,
            // A side trace of an exit inside inlined generator bodies is entered after the
            // full restore, with everything in memory: its head stores nothing.
            parent: parent_exit
                .as_ref()
                .filter(|snapshot| snapshot.generators.is_empty()),
            link: target,
            uprec,
            downrec,
        };
        let mut loops = false;
        let id = if let Some(parent) = start.parent {
            engine.install_side_trace(
                parent,
                start.code,
                start.anchor,
                &mut |reservation, trace_id| {
                    let (placed, looped) =
                        assemble(engine, &ir, &roots, input, None, reservation, trace_id)?;
                    loops = looped;
                    Ok(placed)
                },
            )?
        } else {
            let spec = TraceSpec {
                code: start.code,
                anchor: start.anchor,
                kind: start.kind,
            };
            let anchor = Some((start.anchor, start.kind));
            engine.install_trace(spec, &mut |reservation, trace_id| {
                let (placed, looped) =
                    assemble(engine, &ir, &roots, input, anchor, reservation, trace_id)?;
                loops = looped;
                Ok(placed)
            })?
        };
        if let Some(trace) = engine.trace(id) {
            trace.widen_extent(max_top, max_frames);
            // A trace without `LOOP` leaves through its last snapshot (or links): that exit
            // is its normal end, not a side exit.
            if !loops {
                trace
                    .tail
                    .set(trace.snapshots.len().checked_sub(1).map(|last| last as u32));
            }
            if let Link::Stitch(cont) = link {
                trace.stitch.set(Some(cont));
            }
            trace.returns.set(link == Link::Return);
            // A tail that links (to itself or another trace) makes a run span other traces'
            // work: such traces are judged like loops.
            let recursive = matches!(link, Link::UpRec | Link::DownRec { target: 0, .. });
            trace.recursive.set(recursive);
            trace.self_link.set(
                recursive
                    || input.link.is_some()
                    || input.uprec.is_some()
                    || input.downrec.is_some(),
            );
            let _ = trace.work.set(recorded_work(&ir));
            // A return link's tail snapshot (its room guard's exit) lies in the caller's code.
            trace
                .tail_code
                .set(caller.as_ref().map(|caller| caller.code));
        }
        Ok(id)
    }
}

/// The most exits a trace may have to get fast exit blocks.
pub const FAST_EXITS_MAX: usize = 64;

/// The recorded work of `ir` for the engine's profitability rule: for each resume pc of a
/// snapshot in the root frame, the IR instructions before the last such snapshot (sorted by
/// pc), and the whole trace's count.
fn recorded_work(ir: &IrBuf) -> crate::trace::Work {
    let work = |r: crate::ir::IrRef| u32::from(r.0.saturating_sub(crate::ir::REF_BIAS));
    let mut exits: Vec<(u32, u32)> = ir
        .snaps()
        .iter()
        .filter(|snap| snap.depth == 0)
        .map(|snap| (snap.pc, work(snap.ins)))
        .collect();
    // Per pc, the most work before an exit there.
    exits.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    exits.dedup_by_key(|&mut (pc, _)| pc);
    (exits.into_boxed_slice(), work(ir.nins()))
}

/// Assembles `ir` as trace `trace_id` into `reservation`, ending at its end, with fast exit
/// blocks for every exit that can restore in machine code (a guard snapshot without sunk
/// objects or a generator frame that does not resume at the root trace's own `anchor` at
/// depth 0, and not an entry trace's entry-guard exit, which the engine counts); the
/// placement with the runtime snapshots and every root (`roots` from the recording, plus the
/// code's), and whether the trace loops.
fn assemble(
    engine: &Engine,
    ir: &IrBuf,
    roots: &[Value],
    input: Input<'_>,
    anchor: Option<(u32, AnchorKind)>,
    reservation: &mut Reservation<'_>,
    trace_id: u32,
) -> Result<(Placed, bool), Abort> {
    let origin = reservation.lo().addr() as u64;
    // Assembly writes registers and RENAMEs into the IR: every attempt starts from the
    // recorded IR.
    let mut ir = ir.clone();
    let (assembled, exit_stubs) =
        assemble_into(&mut ir, reservation.buffer(), origin, trace_id, input).map_err(abort_of)?;
    let knobs = engine.options().knobs;
    // A trace with many exits gets no fast blocks: most of its exits stay cold or get side
    // traces, and the blocks only grow the code (nbody's 483-exit outer loop: 7% slower).
    let fast: Vec<u32> = if knobs.nofast
        || assembled.snapshots.len() > FAST_EXITS_MAX
        || knobs.fastmax.is_some_and(|max| u64::from(trace_id) > max)
    {
        Vec::new()
    } else {
        assembled
            .snapshots
            .iter()
            .enumerate()
            .filter(|&(exitno, snapshot)| {
                snapshot.kind == ExitKind::Guard
                    && snapshot.sunk.is_empty()
                    && snapshot
                        .entries
                        .iter()
                        .all(|entry| entry.ty != BoxType::Wide)
                    && snapshot.generators.is_empty()
                    && anchor.is_none_or(|(anchor, kind)| {
                        !(snapshot.frames.is_empty() && snapshot.pc == anchor
                            || kind == AnchorKind::Entry && exitno == 0)
                    })
            })
            .map(|(exitno, _)| exitno as u32)
            .collect()
    };
    let stubs = assembled.start + exit_stubs;
    let start = if fast.is_empty() {
        assembled.start
    } else {
        // The counters live in the engine (not the machine-code area); the engine allows this
        // call during assembly.
        let counters = engine.exit_counters(trace_id, assembled.snapshots.len());
        fast_exits(
            reservation.buffer(),
            origin,
            assembled.start,
            stubs,
            &assembled.snapshots,
            &fast,
            counters,
            input.code_addr,
        )
        .map_err(abort_of)?
    };
    let mut all_roots = roots.to_vec();
    all_roots.extend(assembled.roots);
    let placed = Placed {
        start,
        entry: assembled.start,
        exit_stubs: stubs - start,
        snapshots: assembled.snapshots,
        roots: all_roots,
    };
    Ok((placed, assembled.loop_start.is_some()))
}
