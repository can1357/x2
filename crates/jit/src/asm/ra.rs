//! The register allocator of the backward pass (LuaJIT `lj_asm.c` `ra_*`, 349-930).
//!
//! The assembler walks the IR from the last instruction to the first, so a value's uses are
//! seen before its definition: a use asks for a register ([`Asm::alloc1`]), which starts the
//! live range; the definition ([`Asm::dest`]) frees it. Free registers are tracked in
//! `free`, registers written inside the loop in `modset`, registers held only for snapshots
//! in `weak`, and loop-carried registers in `phiset`. Eviction prefers not to evict a PHI,
//! then the cheapest restore, then the oldest value.
//!
//! Evicting a register ([`Asm::evict`]) restores its ref: constants and eligible read-only
//! frame loads are rematerialised; other values get a spill slot and a reload where the
//! register is taken over. Their definitions store them to the slot ([`Asm::dest`]). Weak
//! (snapshot-only) refs get no reload: the exit reads the spill slot.

use crate::asm::{Asm, AsmError, Backend, UseInfo};
use crate::ir::ops::{SLOAD_INHERIT, SLOAD_PARENT, SLOAD_READONLY};
use crate::ir::{IrOp, IrRef, IrType, RID_NONE};

/// A register number in the contract numbering (jit-ir.md §7.1): 0-31 GPRs, 32-63 FPRs;
/// 0x80 and above are the `RID_*` markers.
pub type Reg = u8;

pub use crate::ir::MAX_SPILL;

/// True when `reg` names a register rather than a `RID_*` marker.
pub const fn has_reg(reg: Reg) -> bool {
    reg < 64
}

/// A set of registers: bit `n` for register `n`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct RegSet(pub u64);

impl RegSet {
    /// The empty set.
    pub const EMPTY: Self = Self(0);

    /// The set holding only `reg`.
    pub const fn single(reg: Reg) -> Self {
        Self(1 << (reg & 63))
    }

    /// Whether `reg` is in the set.
    pub const fn contains(self, reg: Reg) -> bool {
        reg < 64 && self.0 & (1 << reg) != 0
    }

    /// The set with `reg` added.
    pub const fn with(self, reg: Reg) -> Self {
        Self(self.0 | (1 << (reg & 63)))
    }

    /// The set with `reg` removed.
    pub const fn without(self, reg: Reg) -> Self {
        Self(self.0 & !(1 << (reg & 63)))
    }

    /// The union.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The registers of `self` not in `other`.
    pub const fn minus(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// The registers in both sets.
    pub const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Whether the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The number of registers.
    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }

    /// The lowest register (LuaJIT `rset_pickbot`).
    pub const fn bot(self) -> Option<Reg> {
        if self.0 == 0 {
            None
        } else {
            Some(self.0.trailing_zeros() as Reg)
        }
    }

    /// The highest register (LuaJIT `rset_picktop`).
    pub const fn top(self) -> Option<Reg> {
        if self.0 == 0 {
            None
        } else {
            Some(63 - self.0.leading_zeros() as Reg)
        }
    }

    /// The GPR half (registers 0-31).
    pub const fn gprs(self) -> Self {
        Self(self.0 & 0xffff_ffff)
    }

    /// The FPR half (registers 32-63).
    pub const fn fprs(self) -> Self {
        Self(self.0 & !0xffff_ffff)
    }

    /// The registers in ascending order.
    pub fn iter(self) -> impl Iterator<Item = Reg> {
        let mut bits = self.0;
        core::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let reg = bits.trailing_zeros() as Reg;
            bits &= bits - 1;
            Some(reg)
        })
    }
}

impl<B: Backend> Asm<'_, B> {
    /// A carried address names this iteration's pointer, not its preheader expression.
    pub(super) fn can_fold_address(&self, r: IrRef) -> bool {
        !r.is_const() && !has_reg(self.reg(r)) && !self.ir.ty(r).is_phi()
    }

    // ── register and spill fields of the IR ─────────────────────────────────────────

    /// The register of `r` (`RID_NONE` when it has none); `BASE` and `TH` answer their
    /// pinned registers.
    pub fn reg(&self, r: IrRef) -> Reg {
        if r == IrRef::BASE {
            B::BASE
        } else if r == IrRef::TH {
            B::TH
        } else {
            self.ir.ins(r).r()
        }
    }

    /// The spill slot of `r` (0 when it has none).
    pub fn spill(&self, r: IrRef) -> u16 {
        self.ir.ins(r).s()
    }

    /// Notes the instruction being assembled as the last use of `r`, unless a later one is
    /// known (the backward pass meets a value's last use first).
    fn note_use(&mut self, r: IrRef) {
        let index = self.ref_index(r);
        if let Some(last) = self.last_use.get_mut(index)
            && *last == 0
        {
            *last = self.curins.0;
        }
    }

    /// The last use of `r` noted so far (0: not met yet).
    pub(crate) fn last_use(&self, r: IrRef) -> u16 {
        self.last_use.get(self.ref_index(r)).copied().unwrap_or(0)
    }

    /// Sets the register of `r`.
    pub(crate) fn set_reg(&mut self, r: IrRef, reg: Reg) {
        if has_reg(reg) {
            self.note_use(r);
        }
        if let Some(ins) = self.ir.ins_mut(r) {
            ins.set_r(reg);
        }
    }

    /// Sets the spill slot of `r`.
    pub(crate) fn set_spill(&mut self, r: IrRef, slot: u16) {
        if slot != 0 {
            self.note_use(r);
        }
        if let Some(ins) = self.ir.ins_mut(r) {
            ins.set_s(slot);
        }
    }

    /// True when `r` has a register or a spill slot (LuaJIT `ra_used`).
    pub fn used(&self, r: IrRef) -> bool {
        has_reg(self.reg(r)) || self.spill(r) != 0
    }

    /// The register class of `r`: the allocatable FPRs for `flt`, else the GPRs.
    pub fn class(&self, r: IrRef) -> RegSet {
        if self.ir.ty(r).is_fp() {
            B::FPR
        } else {
            B::GPR
        }
    }

    /// The register hint of `r`, if any.
    pub(crate) fn hint(&self, r: IrRef) -> Option<Reg> {
        let hint = self.hints.get(self.ref_index(r)).copied().unwrap_or(RID_NONE);
        has_reg(hint).then_some(hint)
    }

    /// Sets the register hint of `r`.
    pub fn set_hint(&mut self, r: IrRef, reg: Reg) {
        let index = self.ref_index(r);
        if let Some(hint) = self.hints.get_mut(index) {
            *hint = reg;
        }
    }

    /// The ref occupying `reg` (meaningful when `reg` is not free).
    pub fn occupant(&self, reg: Reg) -> IrRef {
        IrRef(self.occupants[usize::from(reg & 63)])
    }

    /// True when `reg` is free.
    pub const fn is_free(&self, reg: Reg) -> bool {
        self.free.contains(reg)
    }

    /// The free registers.
    pub const fn free_set(&self) -> RegSet {
        self.free
    }

    /// Marks `reg` free.
    pub(crate) const fn release(&mut self, reg: Reg) {
        self.free = self.free.with(reg);
    }

    /// Marks `reg` as written inside the loop.
    pub const fn modified(&mut self, reg: Reg) {
        self.modset = self.modset.with(reg);
    }

    // ── spills and restores ─────────────────────────────────────────────────────────

    /// Rematerialises the constant `k` held in a register: emits its load at the current
    /// position and frees the register (LuaJIT `ra_rematk`).
    pub(crate) fn rematk(&mut self, k: IrRef) -> Reg {
        let reg = self.reg(k);
        self.release(reg);
        self.modified(reg);
        self.set_reg(k, RID_NONE);
        B::remat(self, reg, k);
        reg
    }

    /// The spill slot of `r`, allocating one if it has none (LuaJIT `ra_spill`).
    pub fn spill_slot(&mut self, r: IrRef) -> Result<u16, AsmError> {
        let slot = self.spill(r);
        if slot != 0 {
            return Ok(slot);
        }
        self.note_use(r);
        if let Some(slot) = self.recycled_spill(r) {
            self.set_spill(r, slot);
            return Ok(slot);
        }
        let slot = self.next_spill;
        if slot > MAX_SPILL {
            return Err(AsmError::SpillOverflow);
        }
        self.next_spill += 1;
        self.set_spill(r, slot);
        Ok(slot)
    }

    /// A free spill slot `r` may live in, taken off the free list: one whose floor is above
    /// `r`'s last use, so everything that was or will be written to it at or after the floor
    /// comes after `r` is dead (the tightest such floor, which leaves the others for values
    /// that live longer).
    ///
    /// A value's slot is valid from its definition to its last use (exits read it there at
    /// any point of that life, `asm::snap`), so two values may share a slot exactly when
    /// their lives are disjoint. A loop invariant used in the body lives around the whole
    /// loop, whatever its last use in the listing: it never takes a recycled slot; nor does a
    /// `PHI`, whose operands are met at the loop's end.
    fn recycled_spill(&mut self, r: IrRef) -> Option<u16> {
        if self.free_spills.is_empty() || r.is_const() || self.ir.op(r) == IrOp::PHI {
            return None;
        }
        let last = self.last_use(r);
        if self.loopref.0 != 0 && r < self.loopref && last > self.loopref.0 {
            return None;
        }
        let (index, _) = self
            .free_spills
            .iter()
            .enumerate()
            .filter(|(_, (_, floor))| *floor > last)
            .min_by_key(|(_, (_, floor))| *floor)?;
        Some(self.free_spills.swap_remove(index).0)
    }

    /// Frees the spill slot of `r`, whose definition the backward pass has just assembled:
    /// nothing before it reads the slot for `r`. Not a `PHI`'s (its right operand's
    /// definition frees the slot they share) nor a value the trace head fills in.
    pub(crate) fn release_spill(&mut self, r: IrRef) {
        let ins = self.ir.ins(r);
        let slot = ins.s();
        if slot == 0 || matches!(ins.op(), IrOp::PHI | IrOp::LOOP | IrOp::RENAME) {
            return;
        }
        if ins.op() == IrOp::SLOAD && ins.op2 & (SLOAD_PARENT | SLOAD_INHERIT) != 0 {
            return;
        }
        // A call left the clearing of its own result's slot to the first clearing call:
        // nothing may take the slot before that one frees it again (`Asm::defer_clears`).
        if self.deferred(slot) || self.free_spills.iter().any(|(free, _)| *free == slot) {
            return;
        }
        self.free_spills.push((slot, r.0));
    }

    /// Frees the register of `r`: rematerialises it if safe, otherwise assigns it a spill
    /// slot and (unless only a snapshot holds it) reloads it here (LuaJIT `ra_restore`).
    pub(crate) fn restore(&mut self, r: IrRef) -> Result<Reg, AsmError> {
        if r.is_const() {
            return Ok(self.rematk(r));
        }
        let reg = self.reg(r);
        let ins = self.ir.ins(r);
        let remat = ins.op() == IrOp::SLOAD
            && ins.op2 & (SLOAD_READONLY | SLOAD_PARENT | SLOAD_INHERIT) == SLOAD_READONLY
            && !ins.t.is_phi() && !self.phiset.contains(reg)
            && ins.s() == 0 && self.use_info(r).flags & UseInfo::SNAPSHOT == 0
            && self.frame_slot_stable(r)
            && B::reload_sload(self, reg, ins)?;
        let slot = if remat { 0 } else { self.spill_slot(r)? };
        self.set_hint(r, reg);
        self.release(reg);
        self.set_reg(r, RID_NONE);
        if !self.weak.contains(reg) {
            self.modified(reg);
            if !remat {
                B::spill_load(self, reg, slot);
            }
        }
        Ok(reg)
    }

    /// A collecting call can clear dead VM slots. For an invariant, include points
    /// after the restore too: the loop may have run them on previous iterations.
    fn frame_slot_stable(&self, r: IrRef) -> bool {
        let end = if r < self.loopref && self.curins >= self.loopref {
            self.orignins
        } else {
            self.curins
        };
        let calls = self.runtime_calls.partition_point(|&call| call <= end);
        calls == 0 || self.runtime_calls[calls - 1] <= r
    }

    fn protected(&self, reg: Reg) -> bool {
        self.phiset.contains(reg) || self.ir.ty(self.occupant(reg)).is_phi()
    }

    /// Evicts from `allow` when a register is required and none is free. Prefer any
    /// non-PHI over a PHI, then the value needed again furthest back (Belady: its previous
    /// use in program order is the earliest, [`Asm::previous_use`]), then the cheapest
    /// restore, then the lowest ref (LuaJIT `ra_evict`). In a saturated loop even a
    /// multi-register request may have only PHIs to choose from. `restore` preserves their
    /// values in spill slots without changing the back-edge register assignment.
    ///
    /// One eviction costs one restore however often the value is used: a constant's
    /// rematerialisation, or a reload (none for a weak ref) plus, for a value defined in the
    /// loop and not spilled yet, the store at its definition. A store before the loop runs
    /// once. Scaling by use counts instead spilled PLB nbody's loop temporaries to keep its
    /// invariants (45 more spill stores per iteration; 17.3 ms against 16.1); keeping the
    /// values used soonest instead reloads each spilled value once per stretch without use.
    pub fn evict(&mut self, allow: RegSet) -> Result<Reg, AsmError> {
        let taken = allow.minus(self.free);
        let reg = taken.iter().min_by_key(|&reg| {
            let r = self.occupant(reg);
            let units = if r.is_const() {
                self.use_info(r).remat_cost.max(1)
            } else {
                u8::from(!self.weak.contains(reg)) + u8::from(self.spill(r) == 0 && r > self.loopref)
            };
            // Belady among float values only: a general register's lowest ref (mostly an
            // object a whole loop reads, through addresses and snapshots too) is the better
            // guess (PLB nbody 1.py: 50 more general spill loads per iteration with it).
            let next = if B::FPR.contains(reg) { self.previous_use(r, self.curins) } else { 0 };
            (self.protected(reg), units, next, r.0)
        }).ok_or(AsmError::BadAllocation)?;
        self.restore(self.occupant(reg))
    }

    /// A free register of `allow`, evicting one if none is free (LuaJIT `ra_pick`).
    pub fn pick(&mut self, allow: RegSet) -> Result<Reg, AsmError> {
        let allowed = allow.minus(self.excluded);
        match B::pick_register(self.free.intersect(allowed)) {
            Some(reg) => Ok(reg),
            None => self.evict(allowed),
        }
    }

    /// A scratch register of `allow` for the current instruction: free above it, so the
    /// caller excludes it from the instruction's other allocations (LuaJIT `ra_scratch`).
    pub fn scratch(&mut self, allow: RegSet) -> Result<Reg, AsmError> {
        let reg = self.pick(allow)?;
        self.modified(reg);
        Ok(reg)
    }

    /// Evicts every taken register of `drop` (calls clobber them; LuaJIT `ra_evictset`).
    pub fn evict_set(&mut self, drop: RegSet) -> Result<(), AsmError> {
        self.modset = self.modset.union(drop);
        let taken = drop.minus(self.free);
        for reg in taken.fprs().iter().chain(taken.gprs().iter()) {
            if !self.is_free(reg) {
                self.restore(self.occupant(reg))?;
            }
        }
        Ok(())
    }

    /// Rematerialises every constant still held in a register (at the trace head; LuaJIT
    /// `ra_evictk`).
    pub(crate) fn evict_consts(&mut self) {
        let taken = B::GPR.union(B::FPR).minus(self.free);
        for reg in taken.iter() {
            let k = self.occupant(reg);
            if k.is_const() {
                self.rematk(k);
            }
        }
    }

    // ── allocation ──────────────────────────────────────────────────────────────────

    /// Gives `r`, which has no register, one of `allow` (LuaJIT `ra_allocref`): its hint when
    /// free (or held by a one-instruction constant), an unmodified register for loop
    /// invariants, or a register suited to the value's call lifetime. Evicts a register when
    /// none are free.
    pub fn alloc_ref(&mut self, r: IrRef, allow: RegSet) -> Result<Reg, AsmError> {
        let allowed = allow.minus(self.excluded);
        let pick = self.free.intersect(allowed);
        let crosses_call = self.use_info(r).flags & UseInfo::CROSSES_CALL != 0;
        let reg = if pick.is_empty() {
            self.evict(allowed)?
        } else {
            let hinted = match self.hint(r).filter(|&hint| !crosses_call || !B::SCRATCH.contains(hint)) {
                Some(hint) if pick.contains(hint) => Some(hint),
                Some(hint)
                    if allowed.contains(hint)
                        && !self.is_free(hint)
                        && !self.protected(hint)
                        && self.occupant(hint).is_const()
                        && self.use_info(self.occupant(hint)).remat_cost <= 1 =>
                {
                    Some(self.rematk(self.occupant(hint)))
                }
                _ => None,
            };
            match hinted {
                Some(hint) => hint,
                None if r < self.loopref && !self.ir.ty(r).is_phi() => {
                    let unmodified = pick.minus(self.modset);
                    let pick = if unmodified.is_empty() {
                        pick
                    } else {
                        unmodified
                    };
                    pick.bot().unwrap_or_default()
                }
                None => {
                    let prefer = if crosses_call { pick.minus(B::SCRATCH) } else { pick.intersect(B::SCRATCH) };
                    let avoid_prefer = prefer.minus(self.phiset);
                    let avoid_all = pick.minus(self.phiset);
                    let chosen = if !avoid_prefer.is_empty() {
                        avoid_prefer
                    } else if !avoid_all.is_empty() {
                        avoid_all
                    } else if !prefer.is_empty() {
                        prefer
                    } else {
                        pick
                    };
                    B::pick_register(chosen).ok_or(AsmError::BadAllocation)?
                }
            }
        };
        self.set_reg(r, reg);
        self.free = self.free.without(reg);
        self.weak = self.weak.without(reg);
        self.occupants[usize::from(reg)] = r.0;
        Ok(reg)
    }

    /// The register of operand `r`, allocating one of `allow` if it has none (LuaJIT
    /// `ra_alloc1`; `allow` is ignored when it already has one). `BASE` and `TH` are pinned.
    pub fn alloc1(&mut self, r: IrRef, allow: RegSet) -> Result<Reg, AsmError> {
        if r == IrRef::BASE || r == IrRef::TH {
            return Ok(self.reg(r));
        }
        let mut reg = self.reg(r);
        if !has_reg(reg) {
            reg = self.alloc_ref(r, allow)?;
        }
        self.weak = self.weak.without(reg);
        Ok(reg)
    }

    /// Records in the IR that from snapshot `snapno` on `r` lives in `down` (LuaJIT
    /// `ra_addrename`).
    pub(crate) fn add_rename(&mut self, down: Reg, r: IrRef, snapno: u32) -> Result<(), AsmError> {
        let snap = u16::try_from(snapno).map_err(|_| AsmError::BadIr("too many snapshots"))?;
        let rename = self
            .ir
            .emit(IrOp::RENAME, IrType::NIL, r.0, snap)
            .map_err(|_| AsmError::BadIr("no room for a RENAME"))?;
        if let Some(ins) = self.ir.ins_mut(rename) {
            ins.set_regsp(down, 0);
        }
        Ok(())
    }

    /// Moves the ref in `down` to the free register `up` for the code above, emitting the
    /// move `down <- up` here and recording a `RENAME` for the exits below (LuaJIT
    /// `ra_rename`).
    pub(crate) fn rename(&mut self, down: Reg, up: Reg) -> Result<(), AsmError> {
        let r = self.occupant(down);
        self.occupants[usize::from(up)] = r.0;
        self.occupants[usize::from(down)] = 0;
        self.set_reg(r, up);
        self.release(down);
        self.modified(down);
        self.free = self.free.without(up);
        self.weak = self.weak.without(up);
        B::mov(self, down, up);
        if self.spill(r) == 0 {
            self.add_rename(down, r, self.snapno + u32::from(self.snapalloc))?;
        }
        Ok(())
    }

    /// The destination register of instruction `r`, freed for the code above: its register
    /// if a use allocated one, else its hint if free, else a scratch register of `allow`; a
    /// spilled value is stored to its slot right after the definition (LuaJIT `ra_dest`).
    pub fn dest(&mut self, r: IrRef, allow: RegSet) -> Result<Reg, AsmError> {
        let mut dest = self.reg(r);
        if has_reg(dest) {
            self.release(dest);
            self.modified(dest);
        } else {
            match self.hint(r) {
                Some(hint) if self.free.intersect(allow).contains(hint) => {
                    dest = hint;
                    self.modified(dest);
                }
                _ => dest = self.scratch(allow)?,
            }
            self.set_reg(r, dest);
        }
        let slot = self.spill(r);
        if slot != 0 {
            B::spill_store(self, dest, slot);
        }
        Ok(dest)
    }

    /// Makes `reg` the destination of `r`, moving from the register it got if different
    /// (LuaJIT `ra_destreg`). A ref occupying `reg` is evicted first.
    pub fn dest_reg(&mut self, r: IrRef, reg: Reg) -> Result<(), AsmError> {
        let dest = self.dest(r, RegSet::single(reg))?;
        if dest != reg {
            if !self.is_free(reg) {
                self.restore(self.occupant(reg))?;
            }
            self.modified(reg);
            B::mov(self, dest, reg);
        }
        Ok(())
    }

    /// Puts the value of `lref` into `dest` for the instruction being emitted (LuaJIT
    /// `ra_leftov`): a constant is loaded straight into `dest`; another value gets `dest`
    /// as hint unless this would put it in a caller-saved register across an earlier call.
    /// A move is emitted when it ends up elsewhere (a rename into a PHI register).
    pub fn left(&mut self, dest: Reg, lref: IrRef) -> Result<(), AsmError> {
        if lref.is_const() && !has_reg(self.reg(lref)) {
            B::remat(self, dest, lref);
            return Ok(());
        }
        let mut left = self.reg(lref);
        if !has_reg(left) {
            if !(B::SCRATCH.contains(dest) && self.use_info(lref).flags & UseInfo::CROSSES_CALL != 0) {
                self.set_hint(lref, dest);
            }
            left = self.alloc_ref(lref, self.class(lref))?;
        }
        self.weak = self.weak.without(left);
        if dest != left {
            if self.ir.ty(lref).is_phi() && self.phireg[usize::from(dest & 63)] == lref {
                self.modified(left);
                self.rename(left, dest)?;
            } else {
                B::mov(self, dest, left);
            }
        }
        Ok(())
    }
}
