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
use objects::Gc;
use vm::code::Code;
use vm::jit_api::AnchorKind;

use crate::asm::{AsmError, DownRecLink, Input, UpRecLink};
use crate::engine::{Engine, MCODE_FULL, TraceStart};
use crate::helpers;
use crate::ir::{IrBuf, IrOp, IrType, SnapEntry};
use crate::listing::{Listing, TraceLayout};
use crate::mcode::{McodeArea, Reservation};
use crate::record::{self, Finished, Link};
use crate::trace::{Abort, BoxType, CodeLayout, ExitKind, ExitSet, Loc, Placed, TraceSpec};

#[cfg(target_arch = "aarch64")]
use crate::asm::arm64::{assemble_into, fast_exit, patch_fast_tail};
#[cfg(target_arch = "x86_64")]
use crate::asm::x64::{assemble_into, fast_exit, patch_fast_tail};

/// The backend of the host instruction set.
#[derive(Clone, Copy, Debug, Default)]
pub struct Compiler;

/// The innermost frame's base slot and the number of frames in the last snapshot of `ir`
/// (where an up-recursion link's new frame starts, and the frames it pushes); `None` without
/// frames.
fn link_frames(ir: &IrBuf) -> Option<(u32, u32)> {
    let last = u32::try_from(ir.snaps().len().checked_sub(1)?).ok()?;
    let (mut innermost, mut depth) = (None, 0_u32);
    for (_, entry) in crate::ir::snap::records(ir.snap_entries(last)) {
        if entry.is_frame() {
            innermost = Some(entry.slot());
            depth += 1;
        }
    }
    innermost.map(|base| (base, depth))
}

/// The trace abort for an assembler error.
const fn abort_of(error: AsmError) -> Abort {
    match error {
        AsmError::McodeFull => MCODE_FULL,
        other => Abort(other.reason()),
    }
}

impl record::Backend for Compiler {
    fn install(&self, engine: &Engine, trace: Finished) -> Result<u32, Abort> {
        if engine.capture.finish(&trace) {
            return Err(crate::introspect::inline_ir::CAPTURED);
        }
        let Finished {
            mut ir,
            mut plain,
            start,
            roots,
            max_top,
            max_frames,
            link,
            unrolled_inners,
            ..
        } = trace;
        let extent = (max_top, max_frames);
        let mut used_plain = false;
        let installed = match Self::install_ir(engine, &ir, &roots, start, extent, (link, false), false) {
            // The loop carries more values than the assembler shuffles (LuaJIT `NYIPHI`;
            // `opt::loop_` caps what forwarded loads carry, not what arithmetic does): the
            // recorded iteration is installed without `LOOP`, its tail entering it again
            // through the frame (`Engine::link_own_tail`). Giving the loop up would leave it
            // to the interpreter and to whatever traces its calls grow.
            Err(abort) if link == Link::Loop && abort == abort_of(AsmError::PhiTooComplex) => {
                used_plain = true;
                let ended = (Link::Stop, true);
                Self::install_ir(engine, &plain, &roots, start, extent, ended, false)
            }
            installed => installed,
        };
        if installed.is_err() && engine.options().dump() & vm::state::JIT_DUMP_IR != 0 {
            let text = crate::ir::dump::dump(&ir);
            crate::listing::write_stdout(&format!("[jit] uninstalled ir\n{text}"));
        }
        if installed.is_ok()
            && !unrolled_inners.is_empty()
            && start.kind == AnchorKind::Loop
            && start.parent.is_none()
            && (link == Link::Loop || used_plain)
        {
            engine.note_unrolled_inners(start.pc.addr(), &unrolled_inners);
        }
        if let Ok(id) = installed
            && engine.options().retain() & vm::state::JIT_DUMP_IR != 0
            && let Some(trace) = engine.trace(id)
        {
            ir.id = id;
            plain.id = id;
            let _ = trace.ir.set(if used_plain { plain.clone() } else { ir });
            let _ = trace.plain.set(plain);
        }
        installed
    }
}

impl Compiler {
    /// Assembles the trace `ir` recorded from `start` (its `roots` and frame `extent`, ending
    /// with `link`) and installs it: its trace id. With `own_tail`, the tail of a root trace
    /// that ends at its own anchor gets a fast exit block (for [`Engine::link_own_tail`]).
    pub(crate) fn install_ir(
        engine: &Engine,
        ir: &IrBuf,
        roots: &[Value],
        start: TraceStart,
        (max_top, max_frames): (u32, u32),
        (link, own_tail): (Link, bool),
        replacement: bool,
    ) -> Result<u32, Abort> {
        // Opt-in until the rule has no false positives (jit-ir.md §6.2).
        if cfg!(debug_assertions)
            && std::env::var_os("X2_JIT_VERIFY_SLOTS").is_some_and(|value| value == "1")
            && let Err(error) = crate::ir::verify::verify_gc_slots(ir, &|pc, slot| {
                collector_keeps(start.code, pc, slot)
            })
        {
            if replacement {
                return Err(Abort("trace IR reloads a slot the collector clears"));
            }
            // A trace that reloads a frame slot a collection may have set to `None` reads a
            // stale value only when that collection happens: debug builds fail at once.
            panic!(
                "trace IR reloads a slot the collector clears: {error}\n{}",
                crate::ir::dump::dump(ir)
            );
        }
        // Every use of a `flt` keeps or canonicalizes NaN payloads by a rule (jit-ir.md §2).
        if cfg!(debug_assertions)
            && let Err(error) = crate::ir::verify::verify_flt_uses(ir, Some(helpers::table()))
        {
            panic!("{error}\n{}", crate::ir::dump::dump(ir));
        }
        // A stitch trace whose only state is its own start recorded nothing (its first
        // instruction ended the recording): entering it would only exit where it started.
        if start.kind == AnchorKind::Stitch
            && start.parent.is_none()
            && let [only] = ir.snaps()
            && only.pc == start.anchor
        {
            return Err(Abort("trace makes no progress"));
        }
        let parent_exit = match start.parent {
            Some(parent) => Some(
                engine
                    .trace(parent.trace)
                    .and_then(|trace| trace.snapshots.get(parent.exit as usize).cloned())
                    .ok_or(Abort("parent trace flushed"))?,
            ),
            None => None,
        };
        // A root checks its own extent on entry. A side may rely only on room actually
        // guaranteed by its parent or checked in its head.
        let entry_room = if start.parent.is_none() { max_top } else { 0 };
        // A link writes its last snapshot back in machine code, which cannot allocate a big
        // int: it stores a wide int in the immediate range as an int and leaves through that
        // snapshot otherwise (the exit boxes it; `store_link_value`): a `Stop` link, a call
        // or up-recursion link (the stores come before its frames and depth are committed)
        // and a return link (after BASE and the depth moved down, as its room check's exit).
        // A generator call link is not installed: its `gen_push` committed the generator's
        // frame earlier in the trace, which the snapshot does not describe.
        let wide_tail = ir.snaps().len().checked_sub(1).is_some_and(|last| {
            ir.snap_values(last as u32)
                .any(|entry| !entry.value().is_const() && ir.ty(entry.value()).base() == IrType::I64)
        });
        // A call or up-recursion link whose last snapshot has generator markers (a call made
        // inside inlined generator bodies, ADR 0117) leaves through that snapshot: its tail
        // writes function frames only, and the exit pushes the bodies as running frames; the
        // interpreter then enters the callee, whose traces take over.
        let gen_tail = ir.snaps().len().checked_sub(1).is_some_and(|last| {
            crate::ir::snap::records(ir.snap_entries(last as u32)).any(|(_, entry)| entry.is_gen())
        });
        // A trace that stops at an instruction of its root frame (a side trace at an anchor,
        // an entry trace at a loop header) links to the trace anchored there, if any: it
        // writes its last snapshot back and jumps straight into it (docs/contracts/jit.md §14).
        // (A last snapshot inside inlined frames, `Recorder::close_inner`, names a pc of
        // another code: it leaves through its exit.)
        let target = (link == Link::Stop)
            .then(|| ir.snaps().last())
            .flatten()
            .filter(|snap| snap.depth == 0)
            .and_then(|snap| engine.stop_target(&start, snap.pc))
            .and_then(|id| engine.trace(id));
        // The jump skips the target's entry check: this trace covers the target's room as it is
        // now (jit.md §14 "Room").
        let target_room = target.as_ref().map(|target| target.link_in());
        let mut link_poll_target = target.as_ref().map(|target| target.id);
        let target = target.map(|target| target.entry.addr() as u64);
        // A generator call link (`gen_push` pushed the generator's frame and checked its room
        // from the new BASE): the last snapshot is written relative to the old BASE, BASE
        // moves to the pushed frame, and the generator body's trace runs there. The root is
        // not widened by the target's room.
        let gen_call = match link {
            Link::GenCall(_) if wide_tail => {
                return Err(Abort("wide int in a generator call link"));
            }
            Link::GenCall(id) => {
                let target = engine
                    .trace(id)
                    .ok_or(Abort("generator call target flushed"))?;
                // `gen_push` checks the room the recorder read from it (nothing was
                // installed since).
                target.link_in();
                Some(target.entry.addr() as u64)
            }
            _ => None,
        };
        let target = target.or(gen_call);
        let parent_trace = start.parent.and_then(|parent| engine.trace(parent.trace));
        let parent_plain_loop_tail = start.parent.is_some_and(|parent| {
            parent_trace
                .as_ref()
                .is_some_and(|trace| trace.is_plain_loop_tail(parent.exit))
        });
        // A side trace of an exit inside inlined generator bodies, or of a plain-loop
        // root's tail, is entered after the full restore (fast exit block), with everything
        // in memory: its head stores nothing. A seeded generator side (§11 step C) is linked
        // to the exit: its head writes the generator images too.
        let head_parent = parent_exit
            .as_ref()
            .filter(|snapshot| {
                !parent_plain_loop_tail
                    && (snapshot.generators.is_empty() || start.seed_generators)
            })
            .zip(start.parent);
        // An inheriting side trace loads the inherit slots its parent's head writes.
        if ir.inherits && head_parent.is_none() {
            return Err(Abort("inheriting side trace without a head"));
        }
        // What the trace needs at its start: its snapshots and recorded frames, and the room
        // of the trace its tail jumps into. A side trace that needs more than every way into
        // its parent guarantees (its floor) checks it in its head: an activation entered
        // before the root widened for it, or a link that baked the root's room earlier, may
        // reach it (jit.md §14 "Room").
        let linked = target_room.unwrap_or((0, 0));
        let need = (max_top.max(linked.0), max_frames.max(linked.1));
        // (A side trace entered after its parent exit's full restore, without a head, checks
        // it at its start too: a failure leaves through its own first exit.)
        let mut room_check = parent_trace
            .as_ref()
            .map(|parent| parent.floor.get())
            .filter(|floor| need.0 > floor.0 || need.1 > floor.1)
            .map(|_| need);
        // Up-recursion re-enters a root trace's own start one frame up; a side trace leaves
        // through its last snapshot instead (the exit builds the frames, the interpreter
        // enters the function, whose entry trace takes over).
        // A call link enters the callee's entry trace with its frame pushed; a return link
        // pops the frame and continues in the caller's trace (docs/contracts/jit.md §14.1).
        let mut uprec = match link {
            Link::UpRec if start.parent.is_none() && !gen_tail => Some(UpRecLink {
                extent: max_top,
                frames: max_frames,
                check: true,
                poll: false,
                target: None,
            }),
            // Without its target (flushed meanwhile) the trace leaves through the callee's
            // entry snapshot: the interpreter makes the call.
            Link::Call(callee) if !gen_tail => engine.trace(callee).map(|callee| {
                let (extent, frames) = callee.link_in();
                let poll = callee.kind == AnchorKind::Loop;
                if poll {
                    link_poll_target = Some(callee.id);
                }
                UpRecLink {
                    extent,
                    frames,
                    check: true,
                    poll,
                    target: Some(callee.entry.addr() as u64),
                }
            }),
            _ => None,
        };
        // A side trace whose head checks its room checks the call link's room for another
        // pass there too (the same BASE and depth: the new frame's base plus the target's
        // room, the frames pushed plus the target's), once per run instead of twice.
        if let (Some(check), Some(uprec)) = (&mut room_check, &mut uprec)
            && let Some((base, depth)) = link_frames(ir)
        {
            check.0 = check.0.max(base.saturating_add(uprec.extent));
            check.1 = check.1.max(depth.saturating_add(uprec.frames));
            uprec.check = false;
        }
        // The room from BASE every way into this trace guarantees at its start: a root's
        // entry checks at least its own extent; a side trace has its parent's floor and its
        // head check.
        let entry_room = parent_trace.as_ref().map_or(entry_room, |parent| {
            room_check
                .map_or(0, |check| check.0)
                .max(parent.floor.get().0)
        });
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
                extent: caller.link_in().0,
                target: caller.entry.addr() as u64,
                checked_top: entry_room,
                exit: false,
            }),
            (Link::DownRec { k, .. }, None) => Some(DownRecLink {
                k,
                extent: max_top,
                target: 0,
                checked_top: max_top,
                exit: false,
            }),
            (Link::DownExit { k, .. }, _) => Some(DownRecLink {
                k,
                extent: 0,
                target: 0,
                checked_top: max_top,
                exit: true,
            }),
            _ => None,
        };
        let tail_code = match link {
            Link::DownExit { code, .. } => Some(code),
            _ => caller.as_ref().map(|caller| caller.code),
        };
        // The inherit slots are read before the first collection point (debug builds).
        if cfg!(debug_assertions)
            && ir.inherits
            && let Some((snapshot, _)) = head_parent
            && let Some(top) = crate::ir::inherit::inherit_entries(snapshot)
                .iter()
                .map(|entry| entry.slot)
                .min()
            && let Err(error) = crate::ir::verify::verify_inherit_loads(ir, top)
        {
            panic!("{error:?}\n{}", crate::ir::dump::dump(ir));
        }
        // The slots this head writes above its loop frame lie within the margin every
        // collection clears above the mark (before the code can run).
        if let Some((snapshot, _)) = head_parent {
            let written = snapshot.head_extent(ir.inherits);
            if !crate::trace::ExitSnapshot::head_raises(written) {
                engine.note_head_extent(written);
            }
        }
        let vector_header = (cfg!(any(target_arch = "aarch64", target_arch = "x86_64"))
            && engine.options().knobs().vec
            && !replacement
            && start.kind == AnchorKind::Loop
            && start.parent.is_none()
            && link == Link::Loop)
            .then_some(start.anchor);
        let input = Input {
            calls: helpers::table(),
            code_addr: start.code.at(0).addr() as u64,
            parent: head_parent,
            link: target,
            rebase: gen_call.is_some(),
            job_end: matches!(link, Link::JobEnd(_)),
            uprec,
            downrec,
            alloc: engine.alloc_fast(),
            room_check,
            marks: engine.wants_listings(),
            samples: 0,
            vector_header,
        };
        let mut loops = false;
        // The loop's first instruction, from the entry (`None` without `LOOP`).
        let mut loop_at = None;
        let mut listing = None;
        let mut layout = crate::trace::CodeLayout::default();
        let title = |id: u32| {
            crate::listing::trace_title(id, start.code, start.kind, start.anchor, start.parent)
        };
        let id = if let Some(parent) = start.parent {
            // An exit back at the tree's root anchor takes the slow path (progress, as for
            // the root's own exits there).
            let root_anchor = engine
                .trace(parent.trace)
                .and_then(|parent| {
                    let root = parent.root();
                    (root.code == start.code).then_some((root.anchor, AnchorKind::Loop, false))
                });
            engine.install_side_trace(
                parent,
                &start,
                &mut |reservation, trace_id| {
                    let (placed, looped, listed, laid) = assemble(
                        engine,
                        ir,
                        roots,
                        input,
                        root_anchor,
                        reservation,
                        Identity {
                            trace_id,
                            code: start.code,
                            tail_code,
                            root: false,
                            title: &title,
                        },
                    )?;
                    loops = looped.is_some();
                    loop_at = looped;
                    listing = listed;
                    layout = laid;
                    Ok(placed)
                },
            )?
        } else {
            let spec = TraceSpec {
                code: start.code,
                anchor: start.anchor,
                kind: start.kind,
            };
            let anchor = Some((start.anchor, start.kind, own_tail));
            let mut emit = |reservation: &mut Reservation<'_>, trace_id: u32| {
                let (placed, looped, listed, laid) = assemble(
                    engine,
                    ir,
                    roots,
                    input,
                    anchor,
                    reservation,
                    Identity {
                        trace_id,
                        code: start.code,
                        tail_code,
                        root: true,
                        title: &title,
                    },
                )?;
                loops = looped.is_some();
                loop_at = looped;
                listing = listed;
                layout = laid;
                Ok(placed)
            };
            if replacement {
                engine.install_replacement_trace(spec, &mut emit)?
            } else {
                engine.install_trace(spec, &mut emit)?
            }
        };
        if engine.options().dump() & vm::state::JIT_DUMP_IR != 0 {
            let text = crate::ir::dump::dump_with_id(ir, id);
            crate::listing::write_stdout(&format!("[jit] ir\n{text}"));
        }
        if let Some(listing) = listing {
            engine.publish_listing(id, listing);
        }
        engine.events.installed_link(id, link, link == Link::Stop && input.link.is_some());
        if let Some(trace) = engine.trace(id) {
            let _ = trace.link.set(link);
            trace.own_tail.set(own_tail);
            trace.recorded_extent.set((max_top, max_frames));
            // The bodies of the JS async calls the trace runs inline: no call enters them
            // any more, but the jobs that resume their coroutines do.
            if let Some(tier) = engine.baseline() {
                let mut bodies: Vec<Gc<Code>> = Vec::new();
                for frame in trace.snapshots.iter().flat_map(|exit| exit.frames.iter()) {
                    if frame.eager()
                        && let Some(code) = frame.function.code()
                        && !bodies.contains(&code)
                    {
                        bodies.push(code);
                    }
                }
                for &code in &bodies {
                    tier.compile_resumed(engine, code);
                }
                // Their continuations, and the root's own, become roots in turn.
                if !bodies.contains(&trace.code) {
                    bodies.push(trace.code);
                }
                for code in bodies {
                    engine.arm_resumes(code);
                }
            }
            let _ = trace.layout.set(layout);
            trace.widen_extent(max_top, max_frames);
            // For entry/continuation trees only. A loop's header is another entry
            // into its body and its latch may invalidate a straight-line proof.
            if !loops && trace.snapshots.iter().any(|exit| !exit.frames.is_empty()) {
                let _ = trace.headers.set(crate::record::header::collect(ir, &trace.snapshots, start.code.nlocals()));
            }
            // A side trace runs after a jump from its parent's exit, and a linked trace after a
            // jump from this one: the root's later entries check their room too (so a side
            // trace's head check rarely fails). The floor is what every way in guarantees: a
            // root's own room now, a side trace's parent floor and its own need (checked in
            // its head when larger, above).
            let root = trace.root();
            root.widen_extent(need.0, need.1);
            let floor = parent_trace.as_ref().map_or_else(
                || (trace.room(), trace.max_frames.get()),
                |parent| {
                    let floor = parent.floor.get();
                    (need.0.max(floor.0), need.1.max(floor.1))
                },
            );
            trace.floor.set(floor);
            trace.link_poll_target.set(link_poll_target);
            // A trace without `LOOP` leaves through its last snapshot (or links): that exit
            // is its normal end, not a side exit.
            if !loops {
                trace
                    .tail
                    .set(trace.snapshots.len().checked_sub(1).map(|last| last as u32));
            }
            if let Link::Stitch(cont) | Link::JobEnd(Some(cont)) = link {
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
                    || input.downrec.is_some_and(|link| !link.exit),
            );
            let _ = trace.work.set(recorded_work(ir));
            if start.parent.is_none() && start.kind == AnchorKind::Loop {
                let _ = trace.int_slots.set(int_slots(ir, start.code.framesize()));
                let carried = carried_slots(ir, start.code.framesize());
                let _ = trace.item_slots.set(item_slots(ir, start.code.framesize(), &carried));
                let _ = trace.carried_slots.set(carried);
            }
            // A return link's tail snapshot lies in the caller's code.
            trace.tail_code.set(tail_code);
            // A root whose entry can be overwritten (no back edge lands in the patch) lets
            // the engine move or cut the links into it once it is retired. They guarantee its
            // floor; its own recursion link checked only what the recording reached.
            if start.parent.is_none()
                && loop_at.is_none_or(|offset| offset >= crate::engine::ENTRY_PATCH_BYTES)
            {
                let room = if recursive {
                    (floor.0.min(max_top), floor.1.min(max_frames))
                } else {
                    floor
                };
                trace.entry_link.set(Some(room));
            }
            // Links into the retired roots of this anchor continue here.
            engine.adopt_links(&trace);
            // If this looping root unrolled an already-installed inner loop whose side trace
            // bypassed this outer anchor and looped back into the inner root, unlink that
            // stale side so execution transitions into this enclosing loop.
            if !replacement && start.parent.is_none() && start.kind == AnchorKind::Loop && loops {
                engine.unlink_bypassing_sides(&trace);
            }
        }
        Ok(id)
    }
}

/// The frame slots below `framesize` that `ir` loads as checked `int`s.
fn int_slots(ir: &IrBuf, framesize: usize) -> Box<[u16]> {
    let mut slots: Vec<u16> = ir
        .inst_refs()
        .map(|r| ir.ins(r))
        .filter(|ins| {
            ins.op() == IrOp::SLOAD
                && ins.t.base() == IrType::INT
                && ins.op2 & crate::ir::ops::SLOAD_TYPECHECK != 0
                && usize::from(ins.op1) < framesize
        })
        .map(|ins| ins.op1)
        .collect();
    slots.sort_unstable();
    slots.dedup();
    slots.into_boxed_slice()
}

/// The frame slots below `framesize` that the loop of `ir` carries as a recurrence on
/// themselves, each with the type its first load (a type-checked `SLOAD` of the pre-roll)
/// guards and that guard's exit: the slot's value in the loop snapshot is the left operand
/// of a `PHI` whose right operand is computed from it, directly or through other `PHI`s
/// (`s += v`; `a, b = b, a + b`). A slot the body fills from elsewhere at every pass (a
/// loop's item) is none: its type may differ from one pass to the next. Empty without
/// `LOOP`.
fn carried_slots(ir: &IrBuf, framesize: usize) -> Box<[crate::trace::CarriedSlot]> {
    use crate::ir::ops::{SLOAD_INTS, SLOAD_TYPECHECK};
    use crate::ir::{IrRef, Operand, REF_BIAS};
    let refs: Vec<IrRef> = ir.inst_refs().collect();
    let Some(loop_ref) = refs.iter().copied().find(|&r| ir.op(r) == IrOp::LOOP) else {
        return Box::default();
    };
    let Some(head) = ir.snaps().iter().rposition(|snap| snap.ins <= loop_ref) else {
        return Box::default();
    };
    let head = ir.snap_entries(head as u32);
    // (The loop closes in the loop frame, every generator suspended: no markers, whose
    // data words are no entries.)
    if head.iter().copied().any(SnapEntry::is_frame) {
        return Box::default();
    }
    let phis: Vec<(IrRef, IrRef)> = refs
        .iter()
        .map(|&r| ir.ins(r))
        .filter(|ins| ins.op() == IrOp::PHI)
        .map(|ins| (ins.ref1(), ins.ref2()))
        .collect();
    let next_of = |left: IrRef| phis.iter().find(|&&(l, _)| l == left).map(|&(_, right)| right);
    // Whether the value `left` has in the next pass is computed from `left`.
    let recurs = |left: IrRef| {
        let mut seen = vec![false; usize::from(ir.nins().0 - REF_BIAS)];
        let mut work: Vec<IrRef> = next_of(left).into_iter().collect();
        while let Some(r) = work.pop() {
            if r == left {
                return true;
            }
            if r.is_const() || std::mem::replace(&mut seen[usize::from(r.0 - REF_BIAS)], true) {
                continue;
            }
            if r < loop_ref {
                // A pre-roll value: loop invariant, or what another `PHI` carries.
                work.extend(next_of(r));
                continue;
            }
            let ins = ir.ins(r);
            let info = ins.op().info();
            if info.op1 == Operand::Ref {
                work.push(ins.ref1());
            }
            if info.op2 == Operand::Ref {
                work.push(ins.ref2());
            }
        }
        false
    };
    let mut loaded: Vec<u16> = Vec::new();
    let mut slots = Vec::new();
    for &r in refs.iter().take_while(|&&r| r < loop_ref) {
        let ins = ir.ins(r);
        if ins.op() != IrOp::SLOAD || usize::from(ins.op1) >= framesize || loaded.contains(&ins.op1) {
            continue;
        }
        loaded.push(ins.op1);
        // (An `int` load that takes a bool too has no single type to compare with.)
        if ins.op2 & (SLOAD_TYPECHECK | SLOAD_INTS) != SLOAD_TYPECHECK {
            continue;
        }
        let carried = head
            .iter()
            .find(|entry| !entry.is_store() && entry.slot() == u32::from(ins.op1))
            .is_some_and(|entry| recurs(entry.value()));
        // The guard's snapshot: the last one that starts at or before it.
        let exit = ir.snaps().iter().rposition(|snap| snap.ins <= r);
        if carried
            && let Some(exit) = exit
            && ir.snaps()[exit].depth == 0
        {
            slots.push(crate::trace::CarriedSlot {
                slot: ins.op1,
                loaded: ins.t.base(),
                exit: exit as u32,
            });
        }
    }
    slots.into_boxed_slice()
}

/// The type checks of the pre-roll of `ir` (a type-checked `SLOAD`, a guarded `UNBOX` of any
/// value) whose checked value a frame slot below `framesize` holds when the check fails, each
/// as that slot, the checked type and the check's exit in the loop frame: a loop's item (an
/// array item, an untyped slot) or invariant whose type is the same at every pass of one run
/// of the loop but may differ from the run the trace recorded. Not the slots of `carried`
/// (recurrences, which retrain on their own: an int sum that is a float from each run's
/// second pass must not use up the items' retraining). Empty without `LOOP`.
fn item_slots(
    ir: &IrBuf,
    framesize: usize,
    carried: &[crate::trace::CarriedSlot],
) -> Box<[crate::trace::CarriedSlot]> {
    use crate::ir::ops::{SLOAD_INTS, SLOAD_TYPECHECK, UNBOX_INTS};
    use crate::ir::IrRef;
    let refs: Vec<IrRef> = ir.inst_refs().collect();
    let Some(loop_ref) = refs.iter().copied().find(|&r| ir.op(r) == IrOp::LOOP) else {
        return Box::default();
    };
    let mut slots: Vec<crate::trace::CarriedSlot> = Vec::new();
    for &guard in refs.iter().take_while(|&&r| r < loop_ref) {
        let ins = ir.ins(guard);
        // The checked value and its type: a type-checked load of a slot, or a guarded unbox
        // of any value (an untyped slot load, an array item).
        // (An `int` check that takes a bool too has no single type to compare with.)
        let (value, checked) = match ins.op() {
            IrOp::SLOAD if ins.op2 & (SLOAD_TYPECHECK | SLOAD_INTS) == SLOAD_TYPECHECK => {
                (guard, ins.t.base())
            }
            IrOp::UNBOX if ins.t.is_guard() && ins.op2 & UNBOX_INTS == 0 => {
                (ins.ref1(), ins.t.base())
            }
            _ => continue,
        };
        // The guard's snapshot: the last one that starts at or before it.
        let Some(exit) = ir.snaps().iter().rposition(|snap| snap.ins <= guard) else {
            continue;
        };
        if ir.snaps()[exit].depth != 0 {
            continue;
        }
        // Generator image slots are not slots in the root frame.
        let data = || {
            crate::ir::snap::records(ir.snap_entries(exit as u32))
                .take_while(|(_, entry)| !entry.is_frame())
                .map(|(_, entry)| entry)
                .filter(|entry| !entry.is_store() && !entry.is_norestore())
        };
        // A frame slot that holds the value when the guard fails: one the snapshot writes it
        // to, else the slot it was loaded from while the snapshot leaves that slot alone.
        let slot = data().find(|entry| entry.value() == value).map(|entry| entry.slot()).or_else(|| {
            let load = ir.ins(value);
            (!value.is_const()
                && load.op() == IrOp::SLOAD
                && data().all(|entry| entry.slot() != u32::from(load.op1)))
            .then_some(u32::from(load.op1))
        });
        let Some(slot) = slot.and_then(|slot| u16::try_from(slot).ok()) else {
            continue;
        };
        if usize::from(slot) < framesize
            && !carried.iter().any(|recurrence| recurrence.slot == slot)
            && !slots.iter().any(|known| known.exit == exit as u32 && known.slot == slot)
        {
            slots.push(crate::trace::CarriedSlot {
                slot,
                loaded: checked,
                exit: exit as u32,
            });
        }
    }
    slots.into_boxed_slice()
}

/// The weight of a helper call in [`recorded_work`], in IR instructions beyond its own: the
/// helper's typical cost, which the interpreter pays as much as the trace.
pub const CALL_WORK: u32 = 40;

/// The recorded work of `ir` for the engine's profitability rule: for each resume pc of a
/// snapshot in the root frame, the IR instructions before the last such snapshot (sorted by
/// pc), and the whole trace's count.
fn recorded_work(ir: &IrBuf) -> crate::trace::Work {
    // Cumulative weighted work before each instruction: a helper call does work the IR count
    // does not show, in the interpreter as in the trace (exception construction, raises). A
    // `CALLG` step is the interpreter's own handler run from the trace: it saves nothing (it
    // costs the trace more than the interpreter), so only its instruction counts; a fragment
    // of steps between calls (a stitch) then models as the short run it is.
    let count = usize::from(ir.nins().0.saturating_sub(crate::ir::REF_BIAS));
    let mut before = Vec::with_capacity(count + 1);
    let mut total = 0_u32;
    for r in ir.inst_refs() {
        before.push(total);
        let op = ir.op(r);
        let weight = if op.is_call() {
            1 + CALL_WORK
        } else {
            1
        };
        total = total.saturating_add(weight);
    }
    before.push(total);
    let work = |r: crate::ir::IrRef| {
        let index = usize::from(r.0.saturating_sub(crate::ir::REF_BIAS));
        before.get(index).copied().unwrap_or(total)
    };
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

/// Whether the collector keeps loop-frame slot `slot` of a frame of `code` published at word
/// offset `pc` (as `vm::frame::report_stack` scans it): below the live top at `pc`, and for a
/// temporary, in the collector set of the instruction at (or containing) `pc`.
fn collector_keeps(code: Gc<Code>, pc: u32, slot: u32) -> bool {
    let slot = slot as usize;
    if slot >= code.live_top(pc) {
        return false;
    }
    let Some(temporary) = slot.checked_sub(code.nlocals()) else {
        return true;
    };
    let at = code.at(pc);
    code.collector_temporaries_at(at)
        .or_else(|| code.collector_temporaries_within(at))
        .is_none_or(|words| {
            words
                .get(temporary / 64)
                .is_some_and(|word| (word >> (temporary % 64)) & 1 != 0)
        })
}

/// Whether a fast exit block can restore `entry`: anything but a wide-int constant beyond
/// the immediate range (a wide int in a register is range-checked by the block, which leaves
/// the big ones to the exit handler, jit-ir.md §2.1).
const fn fast_wide(entry: &crate::trace::RestoreEntry) -> bool {
    match (entry.ty, entry.loc) {
        (BoxType::Wide, Loc::Const(bits)) => Value::int(bits as i64).is_some(),
        _ => true,
    }
}

/// Whether a fast exit block can restore `snapshot` in machine code, wherever it resumes: a
/// guard exit whose sunk objects (materialised by the block's unsink call, as a side trace's
/// head does) lie outside inlined frames and generator records, whose delayed stores the
/// block can write, whose wide ints it can box (a constant beyond the immediate range never
/// fits), and whose generator records lie outside inlined frames and belong to no asyncio
/// task step (ADR 0121: its exits undo the step). [`assemble`] adds where the exit resumes;
/// the engine asks again for exits back at an anchor its tree no longer holds.
pub(crate) fn fast_eligible(snapshot: &crate::trace::ExitSnapshot, kind: ExitKind) -> bool {
    kind == ExitKind::Guard
        && (snapshot.sunk.is_empty()
            || (snapshot.frames.is_empty()
                && snapshot.generators.iter().all(|generator| {
                    !matches!(generator.object.loc, Loc::Sunk(_))
                        && generator
                            .slots
                            .iter()
                            .all(|entry| !matches!(entry.loc, Loc::Sunk(_)))
                })))
        && snapshot
            .stores
            .iter()
            .all(|store| store.names_sunk() || fast_store(store))
        && snapshot.entries.iter().all(fast_wide)
        // (An inline async body's frame is linked by the handler only.)
        && snapshot.frames.iter().all(|frame| !frame.eager())
        && (snapshot.generators.is_empty() || snapshot.frames.is_empty())
        && snapshot.generators.first().is_none_or(|generator| {
            generator.flags & vm::generator::INFO_TASK_RESUMER == 0
        })
        && snapshot
            .generators
            .iter()
            .all(|generator| generator.slots.iter().all(fast_wide))
}

/// Whether a fast exit block can write the delayed store `store` (jit-ir.md §5.10): into a
/// 64-bit field or an inline value of an object that is not sunk, a value neither sunk nor a
/// wide int.
fn fast_store(store: &crate::trace::StoreRecord) -> bool {
    use crate::ir::FieldKind;
    use crate::ir::sunk::SunkTarget;
    !store.names_sunk()
        && store.ty != Some(BoxType::Wide)
        && match store.target {
            SunkTarget::Field(field) => {
                matches!(
                    field.kind(),
                    FieldKind::Val | FieldKind::U64 | FieldKind::Ptr
                )
            }
            SunkTarget::Inline(_) => true,
            SunkTarget::DictInline(slot) => crate::ir::Field::DictInlineValues.offset() / 8 + u32::from(slot) <= 4095,
            SunkTarget::DictWord(word) => u32::from(word) <= 4095,
            SunkTarget::Item(_) | SunkTarget::DictKey(_) => false,
        }
}

/// What [`assemble`] names and links the trace by: its id, its root frame's code, the
/// caller's code for a non-self return link, and the listing title of an id.
struct Identity<'a> {
    trace_id: u32,
    code: Gc<Code>,
    tail_code: Option<Gc<Code>>,
    root: bool,
    title: &'a dyn Fn(u32) -> String,
}

/// Assembles `ir` as trace `trace_id` into `reservation`, ending at its end, marking every exit that can restore in machine code (a guard snapshot without sunk
/// objects or a generator frame that does not resume at the tree root's `anchor` at depth 0,
/// whose exits the engine sees so the interpreter runs that instruction before the tree is
/// entered there again, and not an entry trace's entry-guard exit, which the engine counts;
/// a side trace passes its root's anchor as `AnchorKind::Loop`: its exit 0 is no entry guard;
/// the flag beside the anchor allows a block for the tail of a root without `LOOP` even at the
/// anchor: it ran the whole trace, and [`Engine::link_own_tail`] enters the trace from it);
/// the placement with the runtime snapshots and every root (`roots` from the recording, plus
/// the code's), the offset of the loop's first instruction from the entry when the trace
/// loops, with [`Input::marks`] its listing (titled per [`Identity::title`]), and where its
/// loop and data lie from its first byte.
fn assemble(
    engine: &Engine,
    ir: &IrBuf,
    roots: &[Value],
    input: Input<'_>,
    anchor: Option<(u32, AnchorKind, bool)>,
    reservation: &mut Reservation<'_>,
    Identity {
        trace_id,
        code,
        tail_code,
        root,
        title,
    }: Identity<'_>,
) -> Result<(Placed, Option<usize>, Option<Listing>, CodeLayout), Abort> {
    let origin = reservation.lo().addr() as u64;
    // Assembly writes registers and RENAMEs into the IR: every attempt starts from the
    // recorded IR.
    let mut ir = ir.clone();
    // The code holds the sites' addresses: the trace keeps this very allocation.
    let samples: Box<[_]> = ir.sample_sites.clone().into_boxed_slice();
    let input = Input {
        samples: samples.as_ptr().addr(),
        ..input
    };
    let (assembled, exit_stubs) =
        assemble_into(&mut ir, reservation.buffer(), origin, trace_id, input).map_err(abort_of)?;
    let knobs = engine.options().knobs();
    let tail_addr = tail_code
        .filter(|&tail| tail != code)
        .map(|tail| tail.at(0).addr() as u64);
    // Blocks are made only for exits that turn warm (`Engine::promote_exit`), so a trace
    // with many exits pays only for those.
    let fast_exits = if knobs.nofast
        || knobs.fastmax.is_some_and(|max| u64::from(trace_id) > max)
    {
        ExitSet::default()
    } else {
        assembled
            .snapshots
            .iter()
            .enumerate()
            .filter(|&(exitno, snapshot)| {
                // A removed or fused guard can leave a snapshot with no incoming branch.
                // Keep its numbered stub, not an entire unreachable restore block.
                assembled.referenced_exits.as_ref().is_none_or(|exits| exits.contains(exitno as u32))
                    && fast_eligible(snapshot, snapshot.kind)
                    && anchor.is_none_or(|(anchor, kind, own_tail)| {
                        // The loop frame's resume pc: inside generator bodies, the outermost
                        // generator's consumer.
                        let resume = snapshot
                            .generators
                            .first()
                            .map_or(snapshot.pc, |generator| generator.resume);
                        // A tail that returns to different code cannot be at this anchor.
                        // An `own_tail` or a plain-loop root's tail has made progress by
                        // running the entire trace; the latter's fast exit checks polls
                        // before jumping into a side trace grown at its tail.
                        let plain_loop_tail = root
                            && assembled.loop_start.is_none()
                            && input.link.is_none()
                            && input.uprec.is_none()
                            && input.downrec.is_none()
                            && !input.job_end
                            && kind == AnchorKind::Loop
                            && !own_tail
                            && snapshot.sunk.is_empty()
                            && snapshot.frames.is_empty()
                            && snapshot.generators.is_empty();
                        let tail = (own_tail || plain_loop_tail || tail_addr.is_some())
                            && exitno + 1 == assembled.snapshots.len();
                        tail || !(snapshot.frames.is_empty() && resume == anchor
                            || kind == AnchorKind::Entry && exitno == 0)
                    })
            })
            .map(|(exitno, _)| exitno as u32)
            .collect()
    };
    let stubs = assembled.code_start + exit_stubs;
    let start = assembled.code_start;
    let listing = assembled.marks.as_ref().map(|marks| {
        let layout = TraceLayout {
            start,
            entry: assembled.start,
            stubs,
            loop_start: assembled.loop_start,
            data: assembled.data,
        };
        Listing::trace(
            title(trace_id),
            code,
            &ir,
            marks,
            layout,
            &assembled.snapshots,
        )
    });
    let mut all_roots = roots.to_vec();
    all_roots.extend(assembled.roots);
    let placed = Placed {
        start,
        entry: assembled.start,
        exit_stubs: stubs - start,
        fast_exits,
        snapshots: assembled.snapshots,
        roots: all_roots,
        samples,
        fused: ir.fused_sites.clone().into_boxed_slice(),
    };
    let layout = CodeLayout {
        loop_start: assembled.loop_start.map(|at| at.saturating_sub(start)),
        stop_link_poll: assembled.stop_link_poll.map(|at| at - start),
        data: assembled.data.map(|at| at.saturating_sub(start)),
    };
    let loop_at = assembled.loop_start.map(|at| at - assembled.start);
    Ok((placed, loop_at, listing, layout))
}

/// Publish the block with a patch to only the original stub (leaving guard branches
/// aimed there so a subsequent side link and unlink can replace and restore it normally).
/// Failure leaves the original slow path; an optional block never forces a trace flush.
pub(crate) fn install_fast(
    area: &mut McodeArea, trace: &crate::trace::Trace, exitno: u32, counter: &core::cell::Cell<u32>,
) -> Result<(*const u8, usize, u64), Abort> {
    let width = crate::target::EXIT_STUB_BYTES;
    let at = trace.exit_stubs + exitno as usize * width;
    if at + width > trace.len {
        return Err(Abort("exit stub outside trace"));
    }
    // SAFETY: this committed stub remains valid while we assemble in disjoint free space.
    let stub = unsafe { core::slice::from_raw_parts(trace.start.add(at), width) };
    let code = if trace.tail.get() == Some(exitno) { trace.tail_code.get().unwrap_or(trace.code) } else { trace.code };
    let input = crate::asm::FastExit {
        snapshot: &trace.snapshots[exitno as usize],
        id: crate::trace::ParentExit { trace: trace.id, exit: exitno },
        stub, counter: counter.as_ptr().addr() as u64, code_addr: code.at(0).addr() as u64,
        barrier: helpers::table()[usize::from(helpers::BARRIER.0)].addr as u64,
    };
    loop {
        let mut reservation = area.reserve().map_err(|_| MCODE_FULL)?;
        let origin = reservation.lo().addr() as u64;
        let (start, tail) = match fast_exit(reservation.buffer(), origin, input) {
            Err(AsmError::McodeFull) => {
                reservation.abort();
                if area.grow() { continue; }
                return Err(MCODE_FULL);
            }
            result => result.map_err(abort_of)?,
        };
        let target = origin + start as u64;
        let stub_addr = stub.as_ptr();
        let patch = patch_fast_tail(stub_addr.addr() as u64, target).map_err(abort_of)?;
        #[cfg(target_arch = "aarch64")]
        let patch = patch.to_le_bytes();
        let len = reservation.buffer().len() - start;
        let block = reservation.commit_patched(start, stub_addr.cast_mut(), &patch)
            .map_err(|_| Abort("fast exit stub patch failed"))?;
        return Ok((block, len, tail));
    }
}
