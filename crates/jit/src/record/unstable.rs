//! Type-unstable root loops (ADR 0090, after ADR 0062): a loop whose recorded iteration
//! changes a loop-carried type (an `int` that became a `float`, a bool that flipped) records
//! further iterations past its header (LuaJIT's `instunroll`) until the types at the header
//! match the trace's entry again, so a loop alternating between types gets one `LOOP` over
//! the whole period instead of a one-iteration trace re-entered from the interpreter. An
//! iteration that ends with the same header types as the one before cannot converge (a type
//! that changed once and stays): the recording closes then.

use super::{RecResult, Recorder};
use crate::ir::ops::SLOAD_TYPECHECK;
use crate::ir::{IrOp, IrType};
use crate::opt::loop_::LoopError;

/// Extra iterations a root loop recording follows past its header while the loop
/// optimisation finds a type instability (LuaJIT's `instunroll`).
pub const INSTUNROLL: u32 = 4;

impl Recorder {
    /// Closes a root loop recording at its header ([`Self::close`]); `true` when closed.
    ///
    /// When the loop optimisation finds a type instability, fewer than [`INSTUNROLL`] extra
    /// iterations were recorded and the header types differ from the previous attempt's, the
    /// IR and the snapshot state go back to before the attempt and the result is `false`: the
    /// recording goes on through the header for one more iteration. Otherwise the trace stays
    /// plain (every recorded iteration, then the `POLL` exiting to the header), unless the
    /// recording entered with a slot of a constant type (a bool, `null`) its iterations
    /// changed and its anchor's last recording was not given up for that: then this one is
    /// ([`super::UNSTABLE_ENTRY`]), and a later one starts from another iteration. A bool that
    /// is true at one iteration's entry and false at every other one's (a flag a rare item
    /// sets and the next iteration clears) otherwise leaves a trace that exits to the
    /// interpreter at every iteration.
    ///
    /// # Errors
    /// As [`Self::close`]; [`super::UNSTABLE_ENTRY`] as above.
    pub(super) fn close_root(&mut self) -> RecResult<bool> {
        let saved = (self.ir.clone(), self.pc, self.needsnap);
        self.close()?;
        if self.loop_error != Some(LoopError::TypeInstability) {
            return Ok(true);
        }
        let types = self.header_types();
        if self.instunroll >= INSTUNROLL || types == self.unstable_types {
            self.unstable_entry(&types)?;
            return Ok(true);
        }
        (self.ir, self.pc, self.needsnap) = saved;
        self.unstable_types = types;
        self.loop_error = None;
        self.plain = None;
        self.instunroll += 1;
        Ok(false)
    }

    /// [`super::UNSTABLE_ENTRY`] for a root loop that entered with a constant-typed slot whose
    /// type at the header (`header`) is another, unless its anchor's last recording was given
    /// up for that already.
    fn unstable_entry(&self, header: &[(u32, IrType)]) -> RecResult<()> {
        if !self.is_loop_root() {
            return Ok(());
        }
        let kpri = |t: IrType| matches!(t.base(), IrType::NONE | IrType::FALSE | IrType::TRUE);
        let changed = self.ir.inst_refs().any(|r| {
            let ins = self.ir.ins(r);
            ins.op() == IrOp::SLOAD
                && ins.op2 & SLOAD_TYPECHECK != 0
                && kpri(ins.t)
                && header.iter().any(|&(slot, t)| slot == u32::from(ins.op1) && t.base() != ins.t.base())
        });
        if !changed {
            return Ok(());
        }
        // SAFETY: the recording's thread is the running one, with its engine registered.
        let vm = unsafe { vm::VmThread::from_thread_ref(self.st.th) };
        let retried = unsafe { crate::engine::Engine::of(vm) }
            .is_some_and(|engine| engine.last_abort(self.start.pc).is_some_and(|reason| reason.0 == super::UNSTABLE_ENTRY));
        if retried { Ok(()) } else { Err(super::Abort(super::UNSTABLE_ENTRY)) }
    }

    /// The slot types of the loop snapshot (the IR's last snapshot, which a failed loop
    /// optimisation leaves in place).
    fn header_types(&self) -> Vec<(u32, IrType)> {
        let Some(last) = self
            .ir
            .snaps()
            .len()
            .checked_sub(1)
            .and_then(|last| u32::try_from(last).ok())
        else {
            return Vec::new();
        };
        let mut types = Vec::new();
        let mut entries = self.ir.snap_entries(last).iter();
        while let Some(entry) = entries.next() {
            if entry.is_frame() {
                // The marker's second word is its `FrameData`, no value.
                entries.next();
                continue;
            }
            types.push((entry.slot(), self.ir.ty(entry.value())));
        }
        types
    }
}
