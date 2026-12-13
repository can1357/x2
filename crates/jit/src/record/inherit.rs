//! The recorder's half of side traces that inherit their parent exit's sunk objects
//! (jit-ir.md §5.11, [`crate::ir::inherit`]).

use objects::BuiltinType;
use vm::VmThread;

use super::{Abort, RecResult, Recorder, full};
use crate::engine::Engine;
use crate::ir::{IrOp, IrRef, IrType};
use crate::ir::ops::{SLOAD_I32, SLOAD_PARENT};
use crate::trace::{BoxType, ExitSnapshot, Loc};
use crate::ir::inherit::Plan;
use crate::opt::sink;

/// A replay started before snapshot 0 ([`Recorder::inherit`]).
pub(super) struct Inherited {
    /// The replay.
    plan: Plan,
    /// The inherit slots' loads.
    loaded: Vec<IrRef>,
    /// The first copy of the objects: snapshot 0's.
    first: Vec<IrRef>,
}

impl Recorder {
    /// Reuse facts proved at the *specific guard* that enters this side trace. Its head
    /// still writes the parent's boxed entries. Seeded frames read them before anything
    /// can collect, but need not rediscover an int or object tag (or load a constant).
    /// Never infer a tag from the value the interpreter happened to restore this time.
    pub(super) fn seed_parent_values(&mut self, exit: &ExitSnapshot) -> RecResult<()> {
        let Some(first) = exit.frames.first() else { return Ok(()) };
        let floor = u32::from(first.base_slot);
        let mut regs = [None; 32];
        for entry in &exit.entries {
            if entry.slot < floor || entry.ty == BoxType::Wide || matches!(entry.loc, Loc::Sunk(_)) {
                // Wide ints may have been boxed by allocation. Sunk objects are the
                // responsibility of `inherit`, including aliasing and materialization.
                continue;
            }
            let slot = entry.slot as usize;
            let r = if let Loc::Const(raw) = entry.loc {
                self.constant(crate::exit::box_value(raw, entry.ty))?
            } else {
                let (t, flags) = match entry.ty {
                    BoxType::Int => (IrType::INT, SLOAD_PARENT),
                    BoxType::I32 => (IrType::INT, SLOAD_PARENT | SLOAD_I32),
                    BoxType::Float => (IrType::FLT, SLOAD_PARENT),
                    BoxType::Ptr(kind) => (IrType::of_heap_kind(kind).unwrap_or(IrType::VAL), SLOAD_PARENT),
                    _ => (IrType::VAL, SLOAD_PARENT),
                };
                let cached = match entry.loc {
                    Loc::Gpr(reg) => regs.get_mut(usize::from(reg)),
                    _ => None,
                };
                if let Some((_, r)) = cached.as_deref().copied().flatten().filter(|(ty, _)| *ty == entry.ty) {
                    r
                } else {
                    let r = self.emit(IrOp::SLOAD, t, super::slot_literal(slot)?, flags)?;
                    if let Some(cached) = cached {
                        *cached = Some((entry.ty, r));
                    }
                    r
                }
            };
            self.put(slot, r);
        }
        Ok(())
    }

    /// For a side trace that its parent exit's head enters (compile.rs `head_parent`: no
    /// generator markers, or seeded ones): when the exit's sunk objects can be replayed
    /// ([`crate::ir::inherit::plan`]) and the sink pass runs, loads the inherit slots and
    /// makes the first copy, which the slot map names for snapshot 0; the trace's head then
    /// writes those slots instead of materialising ([`crate::ir::IrBuf::inherits`]).
    ///
    /// # Errors
    /// `parent trace flushed`, or the buffer is full.
    pub(super) fn inherit(
        &mut self,
        vm: &VmThread,
        parent: crate::trace::ParentExit,
    ) -> RecResult<Option<Inherited>> {
        if !crate::ir::inherit::ENABLED || !sink::ENABLED || self.knobs.nosink {
            return Ok(None);
        }
        // SAFETY: the recording's thread has its engine registered for its life.
        let engine = unsafe { Engine::of(vm) }.ok_or(Abort("no engine"))?;
        let trace = engine
            .trace(parent.trace)
            .ok_or(Abort("parent trace flushed"))?;
        let snapshot = trace
            .snapshots
            .get(parent.exit as usize)
            .ok_or(Abort("parent trace flushed"))?;
        if !snapshot.generators.is_empty() && !self.start.seed_generators {
            // Entered after the exit's full restore: no head.
            return Ok(None);
        }
        let Some(plan) = crate::ir::inherit::plan(snapshot) else {
            return Ok(None);
        };
        let rt = &vm.rt;
        let classes = [BuiltinType::ListIterator, BuiltinType::TupleIterator];
        for (kind, made) in (0..).zip(classes) {
            let class = rt.ty(made).header_ptr().as_ptr() as u64;
            self.ir.note_iter_class(kind, class);
        }
        for code in plan.codes() {
            self.kobj(code)?;
        }
        let loaded = full(plan.load(&mut self.opt, &mut self.ir))?;
        let first = full(plan.build(&mut self.opt, &mut self.ir, &loaded))?;
        for &(slot, object) in plan.slots() {
            self.put(slot as usize, first[usize::from(object)]);
        }
        self.max_top = self.max_top.max(plan.extent());
        self.ir.inherits = true;
        Ok(Some(Inherited {
            plan,
            loaded,
            first,
        }))
    }

    /// Seeded frames whose dynamic function the parent exit sank (a closure made in the
    /// parent's loop and called there, `items.map(item => …)`): the head writes no header
    /// word for a replayed object, so the function [`Self::seed_frames`] loaded from the
    /// frame's `FUNC_SLOT` is whatever an earlier frame left in that stack word. Each such
    /// frame runs the replayed closure the slot map now names for that slot instead, and its
    /// snapshots restore that one. Called after each copy ([`Self::inherit`],
    /// [`Self::inherited`]).
    pub(super) fn rebind_inherited_functions(&mut self) {
        for level in 0..self.frames.len() {
            let frame = &self.frames[level];
            if frame.function.is_const() {
                continue;
            }
            let Some(slot) = frame.base_slot.checked_add_signed(abi::FUNC_SLOT) else { continue };
            let Some(&r) = self.slots.get(slot) else { continue };
            if r != IrRef::NONE_OPERAND && r != frame.function && !r.is_const() && self.ir.op(r) == IrOp::NEWFUNC {
                self.frames[level].function = r;
            }
        }
    }

    /// After snapshot 0 (at `pc`): its pending image stores of the first copy, then the
    /// second copy with the parent's image stores made for real, which the slot map names
    /// from here on, and the snapshot the recording continues under (same `pc`).
    ///
    /// # Errors
    /// The buffer is full.
    pub(super) fn inherited(&mut self, inherited: &Inherited, pc: u32) -> RecResult<()> {
        let (plan, loaded) = (&inherited.plan, &inherited.loaded);
        let pending = plan.pending(loaded, &inherited.first);
        let last = self.ir.snaps().len().saturating_sub(1);
        let zero = u32::try_from(last).unwrap_or(u32::MAX);
        let extra = |n: u32| {
            if n == zero {
                pending.clone()
            } else {
                Vec::new()
            }
        };
        full(self.ir.prepend_snap_entries(extra))?;
        let second = full(plan.build(&mut self.opt, &mut self.ir, loaded))?;
        full(plan.store(&mut self.opt, &mut self.ir, loaded, &second))?;
        for &(slot, object) in plan.slots() {
            self.put(slot as usize, second[usize::from(object)]);
        }
        self.take_snapshot(pc, 0)?;
        self.needsnap = false;
        Ok(())
    }
}
