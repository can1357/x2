//! The recorder's half of side traces that inherit their parent exit's sunk objects
//! (jit-ir.md §5.11, [`crate::ir::inherit`]).

use objects::BuiltinType;
use vm::VmThread;

use super::{Abort, RecResult, Recorder, full};
use crate::engine::Engine;
use crate::ir::IrRef;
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
