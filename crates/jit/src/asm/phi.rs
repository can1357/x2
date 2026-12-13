//! Loop-carried values (LuaJIT `lj_asm.c` 1455-1707).
//!
//! `PHI` register assignment, the shuffle at `LOOP` that brings each loop-carried value into
//! its PHI register, spill-slot copies, and the `RENAME`s for PHIs spilled before the loop.
//!
//! A `PHI a b` says the value of `a` (defined before `LOOP`) takes the value of `b` (defined
//! in the body) at the back edge. The PHIs sit at the end of the IR, so the backward pass
//! sees them first: `b` gets a register, which becomes the PHI register and `a`'s hint, so
//! that both usually share it and the shuffle is empty. The values between them on the
//! loop-carried chain take the same register from the operations that read them
//! (`Asm::carried`), however many unrolled copies the chain runs through.

use crate::asm::{Asm, AsmError, Backend, RegSet, has_reg};
use crate::ir::{IrOp, IrRef, IrType, RID_SINK};

impl<B: Backend> Asm<'_, B> {
    /// Assigns the register of `PHI` instruction `r` (LuaJIT `asm_phi`): a register for the
    /// right operand (copied when it already has another one), or distinct current
    /// and next-iteration spill slots when fewer than two registers are free.
    pub(crate) fn asm_phi(&mut self, r: IrRef) -> Result<(), AsmError> {
        let ins = self.ir.ins(r);
        if ins.r() == RID_SINK {
            return Ok(());
        }
        let (lref, rref) = (ins.ref1(), ins.ref2());
        let allow = self.class(lref).minus(self.phiset);
        let afree = self.free.intersect(allow);
        if self.spill(lref) != 0 || self.spill(rref) != 0 {
            return Err(AsmError::PhiTooComplex);
        }
        if afree.len() >= 2 {
            let right = self.reg(rref);
            let reg = if has_reg(right) {
                let copy = self.scratch(allow)?;
                B::mov(self, copy, right);
                copy
            } else {
                self.alloc_ref(rref, allow)?
            };
            self.set_reg(r, reg);
            self.phiset = self.phiset.with(reg);
            self.phireg[usize::from(reg)] = lref;
            self.set_mark(lref, true);
            if !has_reg(self.reg(lref)) {
                self.set_hint(lref, reg);
            }
        } else {
            // Constants have no definition that would write the next-iteration slot.
            if has_reg(self.reg(lref)) || has_reg(self.reg(rref)) || rref.is_const() {
                return Err(AsmError::PhiTooComplex);
            }
            // The loop body and its exits may still read the left value after the
            // right has been computed. Give the two separate homes now, before a
            // snapshot can pin the left in an otherwise unmodified register.
            self.spill_slot(lref)?;
            let slot = self.spill_slot(r)?;
            self.set_spill(rref, slot);
            self.first_stack_phi = r;
        }
        Ok(())
    }

    /// Sets or clears the MARK flag of `r`'s type.
    fn set_mark(&mut self, r: IrRef, on: bool) {
        if let Some(ins) = self.ir.ins_mut(r) {
            ins.t = if on {
                ins.t.with(IrType::MARK)
            } else {
                ins.t.without(IrType::MARK)
            };
        }
    }

    /// Breaks a PHI cycle by renaming one blocked PHI register to a free register (LuaJIT
    /// `asm_phi_break`).
    fn phi_break(
        &mut self,
        blocked: RegSet,
        blockedby: RegSet,
        allow: RegSet,
    ) -> Result<(), AsmError> {
        let mut candidates = blocked.intersect(allow);
        if candidates.is_empty() {
            return Ok(());
        }
        // Never displace an already aligned PHI to break somebody else's cycle.
        // asm_phi leaves at least one register outside the back-edge assignments.
        let up = self.pick(allow.minus(self.phiset))?;
        if !candidates.minus(blockedby).is_empty() {
            candidates = candidates.minus(blockedby);
        }
        let Some(down) = candidates.top() else {
            return Ok(());
        };
        self.rename(down, up)
    }

    /// Resolves PHI register mismatches at `LOOP` (LuaJIT `asm_phi_shuffle`): renames each
    /// left PHI value into its PHI register, restoring invariants in the way and breaking
    /// cycles through a free register; then restores invariants whose registers the loop
    /// modifies, and stores left PHIs that gained a spill slot.
    fn phi_shuffle(&mut self) -> Result<(), AsmError> {
        loop {
            let mut blocked = RegSet::EMPTY;
            let mut blockedby = RegSet::EMPTY;
            for reg in self.phiset.iter() {
                let lref = self.phireg[usize::from(reg)];
                let mut left = self.reg(lref);
                if left == reg {
                    continue;
                }
                if !self.is_free(reg) {
                    let occupant = self.occupant(reg);
                    if !occupant.is_const() && self.ir.ty(occupant).is_marked() {
                        blocked = blocked.with(reg);
                        if has_reg(left) {
                            blockedby = blockedby.with(left);
                        }
                        left = crate::ir::RID_NONE;
                    } else {
                        self.restore(occupant)?;
                    }
                }
                if has_reg(left) {
                    self.rename(left, reg)?;
                }
            }
            if blocked.is_empty() {
                break;
            }
            if self.free.intersect(blocked).is_empty() {
                self.phi_break(blocked, blockedby, B::GPR)?;
                self.phi_break(blocked, blockedby, B::FPR)?;
            }
        }
        let invariants = self.modset.minus(self.free.union(self.phiset));
        for reg in invariants.fprs().iter().chain(invariants.gprs().iter()) {
            if !self.is_free(reg) {
                self.restore(self.occupant(reg))?;
            }
        }
        for reg in self.phiset.iter().collect::<Vec<_>>().into_iter().rev() {
            let lref = self.phireg[usize::from(reg)];
            let slot = self.spill(lref);
            if slot != 0 {
                self.set_mark(lref, false);
                self.alloc1(lref, RegSet::single(reg))?;
                B::spill_store(self, reg, slot);
            }
        }
        Ok(())
    }

    /// Transfers stack PHIs on the back edge, before the common header shuffle.
    /// The pre-roll already established the left values in these same locations.
    fn phi_copyspill(&mut self) {
        // The backward pass recorded the earliest stack PHI. Narrowing can leave
        // NOPs between PHIs, so the first non-PHI does not end the scan.
        for r in (self.first_stack_phi.0..self.orignins.0).rev().map(IrRef) {
            let ins = self.ir.ins(r);
            let next = ins.s();
            if ins.op() != IrOp::PHI || next == 0 {
                continue;
            }
            let left = ins.ref1();
            let current = self.spill(left);
            let reg = self.reg(left);
            if has_reg(reg) {
                // The shuffle may keep this register across the header. Its
                // contents change each iteration even if the body never writes it.
                B::spill_store(self, reg, current);
                B::spill_load(self, reg, next);
            } else if current != next {
                B::spill_copy(self, current, next);
            }
        }
    }

    /// Records `RENAME`s for left PHIs spilled before the loop, and clears the marks (LuaJIT
    /// `asm_phi_fixup`).
    pub(crate) fn phi_fixup(&mut self) -> Result<(), AsmError> {
        for reg in self.phiset.iter().collect::<Vec<_>>().into_iter().rev() {
            let lref = self.phireg[usize::from(reg)];
            if self.ir.ty(lref).is_marked() {
                self.set_mark(lref, false);
                if self.spill(lref) != 0 {
                    self.add_rename(reg, lref, self.loopsnapno)?;
                }
            }
        }
        Ok(())
    }

    /// The middle of a loop trace at `LOOP` (LuaJIT `asm_loop`): shuffles PHI registers,
    /// copies PHI spill slots, points the back branch here and jumps over the copies when
    /// entering from the pre-roll.
    pub(crate) fn asm_loop(&mut self) -> Result<(), AsmError> {
        self.loopsnapno = self.snapno;
        self.sectref = IrRef(0);
        self.fuseref = IrRef(0);
        self.phi_shuffle()?;
        let spill_copies = self.be.pos();
        self.phi_copyspill();
        B::loop_fixup(self)?;
        self.mcloop = Some(self.be.pos());
        if self.be.pos() != spill_copies {
            B::jump(self, spill_copies)?;
        }
        Ok(())
    }
}
