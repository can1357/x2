//! The Liftoff-style virtual operand stack shared by the arm64 and x86-64 backends.
//!
//! A single pass over a function body keeps every `WebAssembly` operand in a [`StackSlot`]
//! whose [`ValLoc`] says where the value currently lives: a caller-saved register, a lazily
//! materialised constant, its dedicated 8-byte spill slot, or a lazy reference to a local.
//! Local homes are fixed: frame slots, callee-saved registers, or reserved volatile
//! registers in a call-free function.
//!
//! [`VStack`] owns no code buffer. Every operation that has to move a value (evicting a register
//! to make room, spilling before a call or a control-flow join) updates the bookkeeping and
//! returns [`Move`]s the backend emits *in order*, before it uses the freed register.
//!
//! Register ownership follows one rule: a register is either free, owned by the stack slot that
//! holds it, or taken as an unowned temporary. [`VStack::pop`] turns a slot's register into a
//! temporary, which stays reserved until [`VStack::release_loc`] (or a [`VStack::push`] that
//! hands it to a new slot), so an operand register can never be handed out while the
//! instruction consuming it is still being emitted.
//!
//! Control-flow joins use canonical merge locations ([`VStack::merge_loc`]): a single value
//! travels in [`RET_GPR0`]/[`RET_FPR0`], several values in the deterministic spill slots of
//! their target stack positions, and everything below the target frame's height is kept in
//! memory (spilled at block entry), so no register reconciliation is ever needed.

use core::ops::Range;

use crate::types::{CompileError, Op, TargetArch, ValType};

/// A code position in a forward assembler (`Arm64Buf` or `X64Buf`), bound once.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Label(pub u32);

impl Label {
    /// The label's index into its assembler's label table.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Where a value on the virtual operand stack currently lives.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ValLoc {
    /// A general-purpose register (hardware register number).
    Gpr(u8),
    /// A floating-point register (hardware register number).
    Fpr(u8),
    /// An `i32` constant, materialised only when consumed.
    ConstI32(i32),
    /// An `i64` constant (also used for reference handles), materialised only when consumed.
    ConstI64(i64),
    /// An `f32` constant (bit pattern), materialised only when consumed.
    ConstF32(u32),
    /// An `f64` constant (bit pattern), materialised only when consumed.
    ConstF64(u64),
    /// A frame slot at `[fp + disp]` (the displacement is negative, see [`FrameLayout`]).
    Stack(i32),
    /// A lazy reference to a local's register or frame slot. Must be materialised before
    /// that local is overwritten by `local.set`/`local.tee`.
    Local(u32),
}

impl ValLoc {
    /// Whether the value is held in a register.
    pub const fn is_reg(self) -> bool {
        matches!(self, Self::Gpr(_) | Self::Fpr(_))
    }

    /// The local index if this value is a lazy local reference.
    pub const fn local(self) -> Option<u32> {
        match self {
            Self::Local(idx) => Some(idx),
            _ => None,
        }
    }

    /// Whether the value is a lazily materialised constant.
    pub const fn is_const(self) -> bool {
        matches!(
            self,
            Self::ConstI32(_) | Self::ConstI64(_) | Self::ConstF32(_) | Self::ConstF64(_)
        )
    }

    /// The general-purpose register holding the value, if any.
    pub const fn gpr(self) -> Option<u8> {
        match self {
            Self::Gpr(reg) => Some(reg),
            _ => None,
        }
    }

    /// The floating-point register holding the value, if any.
    pub const fn fpr(self) -> Option<u8> {
        match self {
            Self::Fpr(reg) => Some(reg),
            _ => None,
        }
    }

    /// The constant's raw 64-bit pattern (`i32`/`f32` zero-extended), if it is a constant.
    pub const fn const_bits(self) -> Option<u64> {
        match self {
            Self::ConstI32(value) => Some(value as u32 as u64),
            Self::ConstI64(value) => Some(value as u64),
            Self::ConstF32(bits) => Some(bits as u64),
            Self::ConstF64(bits) => Some(bits),
            _ => None,
        }
    }
}

/// One operand of the virtual stack.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StackSlot {
    /// The operand's type.
    pub ty: ValType,
    /// Where the operand currently lives.
    pub loc: ValLoc,
}

/// The kind of a control frame.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CtrlKind {
    /// The function body (branching to it returns).
    Function,
    /// `block`.
    Block,
    /// `loop` (branches go back to the start and carry the parameters).
    Loop,
    /// `if` (with or without `else`).
    If,
}

/// One entry of the control stack.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ControlFrame {
    /// What opened the frame.
    pub kind: CtrlKind,
    /// Virtual stack height when the frame was entered, parameters excluded.
    pub stack_height: usize,
    /// Parameter types.
    pub params: Box<[ValType]>,
    /// Result types.
    pub results: Box<[ValType]>,
    /// The frame's start (the target of `loop` back-edges).
    pub start_label: Label,
    /// The frame's end (the target of branches to non-loop frames).
    pub end_label: Label,
    /// The `else` arm of an `if` (`None` once it has been bound, or for other frames).
    pub else_label: Option<Label>,
    /// Whether the rest of the frame is dead code (after `br`, `return`, `unreachable`, ...).
    pub unreachable: bool,
}

impl ControlFrame {
    /// The types a branch to this frame carries: the parameters of a loop, else the results.
    pub fn branch_types(&self) -> &[ValType] {
        match self.kind {
            CtrlKind::Loop => &self.params,
            _ => &self.results,
        }
    }

    /// The label a branch to this frame jumps to: the start of a loop, else the end.
    pub const fn branch_label(&self) -> Label {
        match self.kind {
            CtrlKind::Loop => self.start_label,
            _ => self.end_label,
        }
    }
}

/// The register carrying a single integer or reference value across a control-flow join
/// (`x0` on arm64, `rax` on x86-64: hardware number 0 on both).
pub const RET_GPR0: u8 = 0;
/// The register carrying a single float value across a control-flow join (`d0` / `xmm0`).
pub const RET_FPR0: u8 = 0;

/// Allocatable arm64 GPRs: `x0`-`x15` (`x16`/`x17` scratch, `x18` platform, `x19`-`x21`
/// pinned, `x22`-`x28` callee-saved locals, `x29`/`x30` frame and link).
pub const ARM64_ALLOCATABLE_GPRS: u32 = 0x0000_ffff;
/// Allocatable arm64 FPRs: `d0`-`d7` and `d16`-`d29` (`d8`-`d15` callee-saved locals,
/// `d30`/`d31` scratch).
pub const ARM64_ALLOCATABLE_FPRS: u32 = 0x3fff_00ff;
/// Allocatable x86-64 GPRs: `rax`, `rcx`, `rdx`, `rsi`, `rdi`, `r8`, `r9`, `r10` (`r11`
/// scratch, `rsp`/`rbp` frame, `r12`-`r14` pinned, `rbx`/`r15` available for pinned locals).
pub const X64_ALLOCATABLE_GPRS: u32 = 0b0111_1100_0111;
/// Allocatable x86-64 FPRs: `xmm0`-`xmm14` (`xmm15` scratch).
pub const X64_ALLOCATABLE_FPRS: u32 = (1 << 15) - 1;

/// Callee-saved GPRs available to pin hot integer/reference locals on arm64 (`x22`-`x28`).
pub const ARM64_PINNED_LOCAL_GPRS: [u8; 7] = [22, 23, 24, 25, 26, 27, 28];
/// Callee-saved GPRs available to pin hot integer/reference locals on x86-64 (`rbx`, `r15`).
pub const X64_PINNED_LOCAL_GPRS: [u8; 2] = [3, 15];
/// Callee-saved FPRs available to pin hot float locals on arm64 (`d8`-`d15`).
pub const ARM64_PINNED_LOCAL_FPRS: [u8; 8] = [8, 9, 10, 11, 12, 13, 14, 15];
/// The x86-64 calling convention used by the backend has no callee-saved FPRs.
pub const X64_PINNED_LOCAL_FPRS: [u8; 0] = [];

// Leaf-only x64 homes: keep the fixed multiply/divide/shift registers and a temp pool free.
const X64_LEAF_GPRS: &[u8] = &[7, 6, 10];
const X64_LEAF_FPRS: &[u8] = &[8, 9, 10, 11, 12, 13, 14];
const SAVED_MIN_PIN_SCORE: u64 = 2;

/// Where a function local permanently resides throughout the function body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LocalHome {
    /// Pinned in a general-purpose register (hardware register number).
    Gpr(u8),
    /// Pinned in a floating-point register (hardware register number).
    Fpr(u8),
    /// Stored in its dedicated frame slot at `[fp + disp]`.
    Stack(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PinnedLocal {
    Gpr(u8),
    Fpr(u8),
}

/// Assignment of function locals to permanent registers vs. frame slots,
/// plus the ordered lists of registers the prologue/epilogue must preserve.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct LocalPlan {
    pinned: Vec<Option<PinnedLocal>>,
    saved_gprs: Vec<u8>,
    saved_fprs: Vec<u8>,
}

impl LocalPlan {
    /// Assigns the hottest locals (weighted by loop nesting depth) to the callee-saved
    /// registers of their class for `arch`; all remaining locals live in their frame slots.
    /// `v128` locals only take the volatile registers of a call-free x64 function: callee-saved
    /// FPRs preserve 64 bits.
    pub fn build(arch: TargetArch, local_types: &[ValType], ops: &[Op]) -> Self {
        Self::assign(arch, local_types, ops, false)
    }

    /// A call-free x64 function can pin locals in volatile registers without saving them.
    pub fn build_x64(local_types: &[ValType], ops: &[Op], leaf: bool) -> Self {
        Self::assign(TargetArch::X64, local_types, ops, leaf)
    }

    fn assign(arch: TargetArch, local_types: &[ValType], ops: &[Op], leaf: bool) -> Self {
        let num_locals = local_types.len();
        if num_locals == 0 {
            return Self::default();
        }
        let (gpr_pool, fpr_pool): (&[u8], &[u8]) = match arch {
            TargetArch::Arm64 => (&ARM64_PINNED_LOCAL_GPRS, &ARM64_PINNED_LOCAL_FPRS),
            TargetArch::X64 => (&X64_PINNED_LOCAL_GPRS, &X64_PINNED_LOCAL_FPRS),
        };
        let (mut fast_gprs, mut fast_fprs) = if leaf {
            (X64_LEAF_GPRS, X64_LEAF_FPRS)
        } else {
            (&[][..], &[][..])
        };
        let min_score = if leaf { 1 } else { SAVED_MIN_PIN_SCORE };

        // Score each local by access frequency weighted by loop nesting depth.
        let mut scores = vec![0u64; num_locals];
        let mut loop_depth = 0u32;
        let mut frame_is_loop: Vec<bool> = Vec::new();
        for op in ops {
            match *op {
                Op::Loop(_) => {
                    frame_is_loop.push(true);
                    loop_depth = loop_depth.saturating_add(1);
                }
                Op::Block(_) | Op::If(_) => {
                    frame_is_loop.push(false);
                }
                Op::End => {
                    if frame_is_loop.pop() == Some(true) {
                        loop_depth = loop_depth.saturating_sub(1);
                    }
                }
                Op::LocalGet(idx) | Op::LocalSet(idx) | Op::LocalTee(idx) => {
                    if let Some(score) = scores.get_mut(idx as usize) {
                        // Weight accesses inside loops strongly so loop-carried locals win.
                        let shift = loop_depth.min(6) * 4;
                        let weight = 1u64 << shift;
                        *score = score.saturating_add(weight);
                    }
                }
                _ => {}
            }
        }

        let mut candidates: Vec<(u32, u64)> = local_types
            .iter()
            .enumerate()
            .filter_map(|(i, ty)| {
                let score = scores[i];
                let fprs_left = !fast_fprs.is_empty() || (*ty != ValType::V128 && !fpr_pool.is_empty());
                if score >= min_score && (!ty.in_fpr() || fprs_left) {
                    Some((i as u32, score))
                } else {
                    None
                }
            })
            .collect();
        // Deterministic ordering: highest score first, then lowest local index.
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut plan = Self {
            pinned: vec![None; num_locals],
            ..Self::default()
        };
        for (idx, score) in candidates {
            let idx = idx as usize;
            let fp = local_types[idx].in_fpr();
            let (fast, saved, pool) = if fp {
                let pool = if local_types[idx] == ValType::V128 { &[][..] } else { fpr_pool };
                (&mut fast_fprs, &mut plan.saved_fprs, pool)
            } else {
                (&mut fast_gprs, &mut plan.saved_gprs, gpr_pool)
            };
            let reg = if let Some((&reg, rest)) = fast.split_first() {
                *fast = rest;
                reg
            } else if score >= SAVED_MIN_PIN_SCORE && let Some(&reg) = pool.get(saved.len()) {
                saved.push(reg);
                reg
            } else {
                continue;
            };
            plan.pinned[idx] = Some(if fp { PinnedLocal::Fpr(reg) } else { PinnedLocal::Gpr(reg) });
            if fast_gprs.is_empty() && fast_fprs.is_empty()
                && plan.saved_gprs.len() == gpr_pool.len() && plan.saved_fprs.len() == fpr_pool.len()
            {
                break;
            }
        }
        plan
    }

    /// Home location of local `idx` given `layout`.
    pub fn home(&self, layout: &FrameLayout, idx: u32) -> LocalHome {
        match self.pinned.get(idx as usize).copied().flatten() {
            Some(PinnedLocal::Gpr(r)) => LocalHome::Gpr(r),
            Some(PinnedLocal::Fpr(r)) => LocalHome::Fpr(r),
            None => LocalHome::Stack(layout.local_offset(idx)),
        }
    }

    /// The pinned GPR of local `idx`, if any.
    pub fn pinned_gpr(&self, idx: u32) -> Option<u8> {
        match self.pinned.get(idx as usize).copied().flatten() {
            Some(PinnedLocal::Gpr(r)) => Some(r),
            _ => None,
        }
    }

    /// The pinned FPR of local `idx`, if any.
    pub fn pinned_fpr(&self, idx: u32) -> Option<u8> {
        match self.pinned.get(idx as usize).copied().flatten() {
            Some(PinnedLocal::Fpr(r)) => Some(r),
            _ => None,
        }
    }

    /// Callee-saved GPRs that this function uses and must preserve across calls.
    pub fn saved_gprs(&self) -> &[u8] {
        &self.saved_gprs
    }

    /// Callee-saved FPRs that this function uses, saved immediately after [`Self::saved_gprs`].
    pub fn saved_fprs(&self) -> &[u8] {
        &self.saved_fprs
    }

    /// Bytes reserved below `[fp]` for saved callee-saved registers (16-byte aligned).
    pub fn saved_area_bytes(&self) -> u32 {
        ((self.saved_gprs.len() + self.saved_fprs.len()) as u32 * 8).next_multiple_of(16)
    }
}

/// One register file's allocation state.
#[derive(Clone, PartialEq, Eq, Debug)]
struct RegBank {
    allocatable: u32,
    free: u32,
    owners: [Option<usize>; 32],
}

impl RegBank {
    const fn new(allocatable: u32) -> Self {
        Self {
            allocatable,
            free: allocatable,
            owners: [None; 32],
        }
    }

    const fn bit(reg: u8) -> u32 {
        1 << (reg & 31)
    }

    const fn is_allocatable(&self, reg: u8) -> bool {
        reg < 32 && self.allocatable & Self::bit(reg) != 0
    }

    const fn is_free(&self, reg: u8) -> bool {
        reg < 32 && self.free & Self::bit(reg) != 0
    }

    fn take(&mut self, owner: Option<usize>) -> Option<u8> {
        if self.free == 0 {
            return None;
        }
        let reg = self.free.trailing_zeros() as u8;
        self.free &= !Self::bit(reg);
        self.owners[usize::from(reg)] = owner;
        Some(reg)
    }

    fn take_specific(&mut self, reg: u8, owner: Option<usize>) -> bool {
        if !self.is_free(reg) {
            return false;
        }
        self.free &= !Self::bit(reg);
        self.owners[usize::from(reg)] = owner;
        true
    }

    fn release(&mut self, reg: u8) {
        debug_assert!(self.is_allocatable(reg), "releasing unallocatable register {reg}");
        debug_assert!(!self.is_free(reg), "releasing free register {reg}");
        if self.is_allocatable(reg) {
            self.free |= Self::bit(reg);
            self.owners[usize::from(reg)] = None;
        }
    }

    const fn reset(&mut self) {
        self.free = self.allocatable;
        self.owners = [None; 32];
    }

    /// The taken register owned by the lowest (oldest) stack slot.
    fn oldest(&self) -> Option<(u8, usize)> {
        let mut taken = self.allocatable & !self.free;
        let mut best: Option<(u8, usize)> = None;
        while taken != 0 {
            let reg = taken.trailing_zeros() as u8;
            taken &= taken - 1;
            if let Some(slot) = self.owners[usize::from(reg)]
                && best.is_none_or(|(_, oldest)| slot < oldest)
            {
                best = Some((reg, slot));
            }
        }
        best
    }

    fn set_owner(&mut self, reg: u8, owner: Option<usize>) {
        debug_assert!(self.is_allocatable(reg) && !self.is_free(reg));
        self.owners[usize::from(reg & 31)] = owner;
    }

    fn owner(&self, reg: u8) -> Option<usize> {
        if self.is_free(reg) {
            None
        } else {
            self.owners[usize::from(reg & 31)]
        }
    }
}

/// Bitmask register allocator over the caller-saved registers of one architecture.
///
/// Registers are hardware numbers; every taken register records the stack slot owning it, or
/// `None` for a temporary.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RegPool {
    gprs: RegBank,
    fprs: RegBank,
}

impl RegPool {
    /// A pool over the GPRs and FPRs whose bits are set in the masks.
    pub const fn new(allocatable_gprs: u32, allocatable_fprs: u32) -> Self {
        Self {
            gprs: RegBank::new(allocatable_gprs),
            fprs: RegBank::new(allocatable_fprs),
        }
    }

    /// The arm64 pool: `x0`-`x15`, `d0`-`d7`, and `d16`-`d29`.
    pub const fn arm64() -> Self {
        Self::new(ARM64_ALLOCATABLE_GPRS, ARM64_ALLOCATABLE_FPRS)
    }

    /// The x86-64 pool: `rax`, `rcx`, `rdx`, `rsi`, `rdi`, `r8`-`r10` and `xmm0`-`xmm14`.
    pub const fn x64() -> Self {
        Self::new(X64_ALLOCATABLE_GPRS, X64_ALLOCATABLE_FPRS)
    }

    /// The pool of `arch`.
    pub const fn for_arch(arch: TargetArch) -> Self {
        match arch {
            TargetArch::Arm64 => Self::arm64(),
            TargetArch::X64 => Self::x64(),
        }
    }

    /// Mask of the allocatable GPRs.
    pub const fn allocatable_gprs(&self) -> u32 {
        self.gprs.allocatable
    }

    /// Mask of the allocatable FPRs.
    pub const fn allocatable_fprs(&self) -> u32 {
        self.fprs.allocatable
    }

    /// Mask of the free GPRs.
    pub const fn free_gprs(&self) -> u32 {
        self.gprs.free
    }

    /// Mask of the free FPRs.
    pub const fn free_fprs(&self) -> u32 {
        self.fprs.free
    }

    /// Takes the lowest-numbered free GPR for `owner`, or `None` if all are taken.
    pub fn take_gpr(&mut self, owner: Option<usize>) -> Option<u8> {
        self.gprs.take(owner)
    }

    /// Takes `reg` for `owner`; `false` (nothing changes) if it is taken or not allocatable.
    pub fn take_specific_gpr(&mut self, reg: u8, owner: Option<usize>) -> bool {
        self.gprs.take_specific(reg, owner)
    }

    /// Returns a taken GPR to the pool.
    pub fn release_gpr(&mut self, reg: u8) {
        self.gprs.release(reg);
    }

    /// Takes the lowest-numbered free FPR for `owner`, or `None` if all are taken.
    pub fn take_fpr(&mut self, owner: Option<usize>) -> Option<u8> {
        self.fprs.take(owner)
    }

    /// Takes `reg` for `owner`; `false` (nothing changes) if it is taken or not allocatable.
    pub fn take_specific_fpr(&mut self, reg: u8, owner: Option<usize>) -> bool {
        self.fprs.take_specific(reg, owner)
    }

    /// Returns a taken FPR to the pool.
    pub fn release_fpr(&mut self, reg: u8) {
        self.fprs.release(reg);
    }

    /// Whether `reg` is allocatable and free.
    pub const fn is_gpr_free(&self, reg: u8) -> bool {
        self.gprs.is_free(reg)
    }

    /// Whether `reg` is allocatable and free.
    pub const fn is_fpr_free(&self, reg: u8) -> bool {
        self.fprs.is_free(reg)
    }

    /// Whether `reg` belongs to the allocatable GPRs.
    pub const fn is_gpr_allocatable(&self, reg: u8) -> bool {
        self.gprs.is_allocatable(reg)
    }

    /// Whether `reg` belongs to the allocatable FPRs.
    pub const fn is_fpr_allocatable(&self, reg: u8) -> bool {
        self.fprs.is_allocatable(reg)
    }

    /// Frees every register.
    pub const fn reset(&mut self) {
        self.gprs.reset();
        self.fprs.reset();
    }

    /// The taken GPR owned by the lowest-index stack slot, as `(register, slot)`.
    pub fn find_oldest_gpr_slot(&self) -> Option<(u8, usize)> {
        self.gprs.oldest()
    }

    /// The taken FPR owned by the lowest-index stack slot, as `(register, slot)`.
    pub fn find_oldest_fpr_slot(&self) -> Option<(u8, usize)> {
        self.fprs.oldest()
    }

    /// Records the owner of the taken GPR `reg`.
    pub fn set_gpr_owner(&mut self, reg: u8, owner: Option<usize>) {
        self.gprs.set_owner(reg, owner);
    }

    /// Records the owner of the taken FPR `reg`.
    pub fn set_fpr_owner(&mut self, reg: u8, owner: Option<usize>) {
        self.fprs.set_owner(reg, owner);
    }

    /// The stack slot owning GPR `reg` (`None` when free or a temporary).
    pub fn gpr_owner(&self, reg: u8) -> Option<usize> {
        self.gprs.owner(reg)
    }

    /// The stack slot owning FPR `reg` (`None` when free or a temporary).
    pub fn fpr_owner(&self, reg: u8) -> Option<usize> {
        self.fprs.owner(reg)
    }
}

/// What the frame of one function must hold; [`FrameLayout::new`] arranges it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct FrameShape {
    /// Locals, parameters included.
    pub num_locals: u32,
    /// Operand-stack positions that may need a spill slot.
    pub max_stack_depth: u32,
    /// Whether the incoming return-buffer pointer is saved in the frame.
    pub has_ret_buf: bool,
    /// Words reserved at `sp` for outgoing stack arguments.
    pub max_out_stack_args: u32,
    /// Words reserved for the return buffer (and spare words) passed to callees.
    pub max_out_ret_buf: u32,
    /// Bytes directly below `[fp]` for saved callee-saved registers (a multiple of 16).
    pub saved_area_bytes: u32,
    /// Whether locals and operand slots are 16 bytes, so they can hold `v128` values
    /// ([`ValidatedFunc::uses_v128`](crate::types::ValidatedFunc::uses_v128)).
    pub wide: bool,
}

/// The fixed frame of one compiled function.
///
/// Locals and operand spill slots are [`FrameLayout::slot_size`] bytes: 8, or 16 (and 16-byte
/// aligned) in a [`FrameShape::wide`] frame. Every other slot is an 8-byte word. Offsets are
/// signed displacements from the frame pointer (`x29` / `rbp`), so a slot lives at
/// `[fp + offset]` with `offset < 0`, i.e. `[fp - |offset|]`. With `S` saved-area bytes, slot
/// size `z` and `h = S + z` when the return-buffer pointer is saved (else `h = S`):
///
/// ```text
/// [fp + 16 + 8k]     incoming stack argument word k     (in_stack_arg_offset)
/// [fp + 8]           saved lr / return address
/// [fp + 0]           saved fp
/// [fp - 8(k+1)]      saved callee-saved register k      (saved_reg_offset)
/// [fp - S - 8]       saved return-buffer pointer        (ret_buf_slot_offset, if any)
/// [fp - h - z(1+i)]  local i                            (local_offset)
/// [fp - h - z(L+1+d)] spill slot of stack position d    (stack_slot_offset)
///                    padding to 16 bytes
/// [sp + 8A + 8j]     outgoing return buffer word j      (out_ret_buf_offset + 8j)
/// [sp + 8k]          outgoing stack argument word k     (out_stack_arg_sp_offset)
/// ```
///
/// `sp = fp - total_frame_size()`, which is a multiple of 16, so `sp` stays 16-byte aligned.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FrameLayout {
    shape: FrameShape,
    /// Bytes from `fp` down to the start of the locals (`h` above).
    head: u32,
    total: u32,
}

impl FrameLayout {
    /// Bytes per word of the outgoing areas, the incoming stack arguments and the saved area.
    const WORD: i32 = 8;

    /// The layout of `shape`.
    ///
    /// Fails with [`CompileError::Unsupported`] when the frame would exceed `i32` offsets.
    pub fn new(shape: FrameShape) -> Result<Self, CompileError> {
        debug_assert!(shape.saved_area_bytes.is_multiple_of(16));
        let slot = if shape.wide { 16 } else { 8 };
        let head = u64::from(shape.saved_area_bytes) + if shape.has_ret_buf { slot } else { 0 };
        let bytes = head
            + slot * (u64::from(shape.num_locals) + u64::from(shape.max_stack_depth))
            + 8 * (u64::from(shape.max_out_stack_args) + u64::from(shape.max_out_ret_buf));
        let bytes = bytes.next_multiple_of(16);
        // Keep every offset (and `16 + 8k` above fp) comfortably inside `i32`.
        let total = u32::try_from(bytes)
            .ok()
            .filter(|&total| total <= i32::MAX as u32 / 2)
            .ok_or_else(|| CompileError::Unsupported {
                func: None,
                message: format!("stack frame of {bytes} bytes is too large").into(),
            })?;
        Ok(Self {
            shape,
            head: head as u32,
            total,
        })
    }

    /// The shape this layout arranges.
    pub const fn shape(&self) -> &FrameShape {
        &self.shape
    }

    /// Number of local slots (parameters included).
    pub const fn num_locals(&self) -> u32 {
        self.shape.num_locals
    }

    /// Number of operand-stack spill slots.
    pub const fn max_stack_depth(&self) -> u32 {
        self.shape.max_stack_depth
    }

    /// Whether the frame has a saved return-buffer pointer slot.
    pub const fn has_ret_buf(&self) -> bool {
        self.shape.has_ret_buf
    }

    /// Bytes per local and operand spill slot: 16 in a wide frame, else 8.
    pub const fn slot_size(&self) -> i32 {
        if self.shape.wide { 16 } else { 8 }
    }

    /// `fp`-relative offset of the saved return-buffer pointer.
    pub const fn ret_buf_slot_offset(&self) -> i32 {
        debug_assert!(self.shape.has_ret_buf);
        -(self.shape.saved_area_bytes as i32) - Self::WORD
    }

    /// `fp`-relative offset of local `idx`.
    pub const fn local_offset(&self, idx: u32) -> i32 {
        debug_assert!(idx < self.shape.num_locals);
        -(self.head as i32) - self.slot_size() * (idx as i32 + 1)
    }

    /// `fp`-relative offset of the spill slot of operand-stack position `depth` (0 = bottom).
    pub const fn stack_slot_offset(&self, depth: usize) -> i32 {
        debug_assert!(depth < self.shape.max_stack_depth as usize);
        -(self.head as i32) - self.slot_size() * (self.shape.num_locals as i32 + depth as i32 + 1)
    }

    /// `fp`-relative offset of the outgoing return buffer (word `j` at `+ 8j`), directly above
    /// the outgoing stack arguments.
    pub const fn out_ret_buf_offset(&self) -> i32 {
        -(self.total as i32) + Self::WORD * self.shape.max_out_stack_args as i32
    }

    /// `sp`-relative offset of outgoing stack argument word `k`.
    pub const fn out_stack_arg_sp_offset(k: u32) -> i32 {
        Self::WORD * k as i32
    }

    /// `fp`-relative offset of incoming stack argument word `k` (above the saved `fp`/`lr`
    /// pair).
    pub const fn in_stack_arg_offset(k: u32) -> i32 {
        16 + Self::WORD * k as i32
    }

    /// Bytes reserved below the saved `fp`/`lr` pair (a multiple of 16).
    pub const fn total_frame_size(&self) -> u32 {
        self.total
    }

    /// `fp`-relative offset of saved callee-saved slot `k` (`-8 * (k + 1)`).
    pub const fn saved_reg_offset(k: u32) -> i32 {
        -Self::WORD * (k as i32 + 1)
    }
}

/// A value transfer the backend must emit on behalf of stack slot `slot`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Move {
    /// The stack slot whose value moves.
    pub slot: usize,
    /// The value's type (selects the register class and width).
    pub ty: ValType,
    /// Current location. A lazy `Local` is resolved by the backend using its `LocalPlan`.
    pub from: ValLoc,
    /// New location (`Gpr`, `Fpr` or `Stack`).
    pub to: ValLoc,
}

/// The virtual operand stack, control stack, register pool and frame layout of the function
/// being compiled.
#[derive(Clone, Debug)]
pub struct VStack {
    slots: Vec<StackSlot>,
    controls: Vec<ControlFrame>,
    regs: RegPool,
    layout: FrameLayout,
    arch: TargetArch,
}

impl VStack {
    /// An empty stack for a function of `arch` with `layout`.
    pub const fn new(arch: TargetArch, layout: FrameLayout) -> Self {
        Self {
            slots: Vec::new(),
            controls: Vec::new(),
            regs: RegPool::for_arch(arch),
            layout,
            arch,
        }
    }

    /// Clears everything for the next function, keeping allocations.
    pub fn reset(&mut self, layout: FrameLayout) {
        self.slots.clear();
        self.controls.clear();
        self.regs.reset();
        self.layout = layout;
    }

    /// The target architecture.
    pub const fn arch(&self) -> TargetArch {
        self.arch
    }

    /// The frame layout.
    pub const fn layout(&self) -> &FrameLayout {
        &self.layout
    }

    /// The register pool.
    pub const fn regs(&self) -> &RegPool {
        &self.regs
    }

    /// The register pool, for temporaries outside the stack's own bookkeeping.
    pub const fn regs_mut(&mut self) -> &mut RegPool {
        &mut self.regs
    }

    // ---------------------------------------------------------------------------------------
    // Operand slots.

    /// The operand stack height.
    pub const fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the operand stack is empty.
    pub const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Every operand, bottom first.
    pub fn slots(&self) -> &[StackSlot] {
        &self.slots
    }

    /// Operand `idx` (0 = bottom).
    pub fn slot(&self, idx: usize) -> StackSlot {
        self.slots[idx]
    }

    /// The operand `depth` positions below the top (0 = top).
    pub fn peek(&self, depth: usize) -> Option<StackSlot> {
        self.slots
            .len()
            .checked_sub(depth + 1)
            .map(|idx| self.slots[idx])
    }

    /// The spill-slot location of operand position `idx`.
    pub const fn stack_slot_loc(&self, idx: usize) -> ValLoc {
        ValLoc::Stack(self.layout.stack_slot_offset(idx))
    }

    fn set_reg_owner(&mut self, loc: ValLoc, owner: Option<usize>) {
        match loc {
            ValLoc::Gpr(reg) => self.regs.set_gpr_owner(reg, owner),
            ValLoc::Fpr(reg) => self.regs.set_fpr_owner(reg, owner),
            _ => {}
        }
    }

    /// Pushes an operand; a register location must be taken (typically an unowned temporary)
    /// and becomes owned by the new slot. Returns the slot index.
    pub fn push(&mut self, ty: ValType, loc: ValLoc) -> usize {
        let idx = self.slots.len();
        debug_assert!(idx < self.layout.max_stack_depth() as usize);
        self.set_reg_owner(loc, Some(idx));
        self.slots.push(StackSlot { ty, loc });
        idx
    }

    /// Pops the top operand. A register it held stays taken as an unowned temporary until
    /// [`VStack::release_loc`] or a [`VStack::push`] reuses it.
    pub fn pop(&mut self) -> Option<StackSlot> {
        let slot = self.slots.pop()?;
        self.set_reg_owner(slot.loc, None);
        Some(slot)
    }

    /// Returns the register of `loc` (if any) to the pool.
    pub fn release_loc(&mut self, loc: ValLoc) {
        match loc {
            ValLoc::Gpr(reg) => self.regs.release_gpr(reg),
            ValLoc::Fpr(reg) => self.regs.release_fpr(reg),
            _ => {}
        }
    }

    /// Pops and discards the top `count` operands, freeing their registers.
    pub fn drop_top(&mut self, count: usize) {
        let height = self.slots.len().saturating_sub(count);
        self.truncate(height);
    }

    /// Discards operands above `height`, freeing their registers.
    pub fn truncate(&mut self, height: usize) {
        while self.slots.len() > height {
            if let Some(slot) = self.slots.pop() {
                self.release_loc(slot.loc);
            }
        }
    }

    /// Changes where operand `idx` lives. A new register location must be taken (an unowned
    /// temporary) and becomes owned by the slot; a register the slot held before is freed.
    pub fn set_loc(&mut self, idx: usize, loc: ValLoc) {
        let old = self.slots[idx].loc;
        if old == loc {
            return;
        }
        self.release_loc(old);
        self.set_reg_owner(loc, Some(idx));
        self.slots[idx].loc = loc;
    }

    // ---------------------------------------------------------------------------------------
    // Register allocation with eviction.

    /// Moves operand `idx` out of its register (or lazy local reference) into its spill slot,
    /// returning the store to emit (`None` if it is already a constant or stack slot). Any
    /// register it held is freed.
    pub fn spill_slot(&mut self, idx: usize) -> Option<Move> {
        let slot = self.slots[idx];
        if !slot.loc.is_reg() && slot.loc.local().is_none() {
            return None;
        }
        let to = self.stack_slot_loc(idx);
        self.release_loc(slot.loc);
        self.slots[idx].loc = to;
        Some(Move {
            slot: idx,
            ty: slot.ty,
            from: slot.loc,
            to,
        })
    }

    /// Snapshots every lazy reference to `local_idx` before it is modified, in ascending
    /// slot order. Keep snapshots in free registers when possible; otherwise use
    /// the operand's spill slot, not the local's home.
    pub fn spill_local_refs(&mut self, local_idx: u32, out: &mut Vec<Move>) {
        let from = ValLoc::Local(local_idx);
        for idx in 0..self.slots.len() {
            let slot = self.slots[idx];
            if slot.loc != from {
                continue;
            }
            let free = if slot.ty.in_fpr() {
                self.regs.take_fpr(None).map(ValLoc::Fpr)
            } else {
                self.regs.take_gpr(None).map(ValLoc::Gpr)
            };
            if let Some(to) = free {
                self.set_loc(idx, to);
                out.push(Move { slot: idx, ty: slot.ty, from, to });
            } else if let Some(mv) = self.spill_slot(idx) {
                out.push(mv);
            }
        }
    }

    /// Spills every register-resident operand in `range` (constants and frame slots stay),
    /// appending the stores in ascending slot order.
    pub fn spill_range(&mut self, range: Range<usize>, out: &mut Vec<Move>) {
        for idx in range {
            if let Some(spill) = self.spill_slot(idx) {
                out.push(spill);
            }
        }
    }

    /// Spills every register-resident operand (before calls and control-flow joins).
    pub fn spill_all(&mut self, out: &mut Vec<Move>) {
        self.spill_range(0..self.slots.len(), out);
    }

    /// Takes a free GPR for `owner`, first spilling the oldest register-resident operand when
    /// none is free; the returned store must be emitted before the register is written.
    ///
    /// # Panics
    /// When every GPR is an unowned temporary (a backend bug).
    pub fn alloc_gpr(&mut self, owner: Option<usize>) -> (u8, Option<Move>) {
        if let Some(reg) = self.regs.take_gpr(owner) {
            return (reg, None);
        }
        let (reg, victim) = self
            .regs
            .find_oldest_gpr_slot()
            .expect("every GPR is a temporary: nothing to spill");
        let spill = self.spill_slot(victim);
        let taken = self.regs.take_specific_gpr(reg, owner);
        debug_assert!(taken);
        (reg, spill)
    }

    /// Takes a free FPR for `owner`, first spilling the oldest register-resident operand when
    /// none is free; the returned store must be emitted before the register is written.
    ///
    /// # Panics
    /// When every FPR is an unowned temporary (a backend bug).
    pub fn alloc_fpr(&mut self, owner: Option<usize>) -> (u8, Option<Move>) {
        if let Some(reg) = self.regs.take_fpr(owner) {
            return (reg, None);
        }
        let (reg, victim) = self
            .regs
            .find_oldest_fpr_slot()
            .expect("every FPR is a temporary: nothing to spill");
        let spill = self.spill_slot(victim);
        let taken = self.regs.take_specific_fpr(reg, owner);
        debug_assert!(taken);
        (reg, spill)
    }

    /// Takes a register of the class of `ty` (FPR for floats and vectors, GPR otherwise) for
    /// `owner`.
    pub fn alloc_reg(&mut self, ty: ValType, owner: Option<usize>) -> (ValLoc, Option<Move>) {
        if ty.in_fpr() {
            let (reg, spill) = self.alloc_fpr(owner);
            (ValLoc::Fpr(reg), spill)
        } else {
            let (reg, spill) = self.alloc_gpr(owner);
            (ValLoc::Gpr(reg), spill)
        }
    }

    /// Frees GPR `reg` (needed for a fixed-register instruction or an argument): an operand
    /// holding it moves to another free GPR, or to its spill slot when none is free. Returns
    /// the move to emit, `None` when `reg` was already free.
    ///
    /// # Panics
    /// When `reg` is held as an unowned temporary (a backend bug).
    pub fn evict_gpr(&mut self, reg: u8) -> Option<Move> {
        if self.regs.is_gpr_free(reg) {
            return None;
        }
        let idx = self
            .regs
            .gpr_owner(reg)
            .expect("cannot evict a temporary register");
        if let Some(other) = self.regs.take_gpr(Some(idx)) {
            let slot = self.slots[idx];
            self.regs.release_gpr(reg);
            self.slots[idx].loc = ValLoc::Gpr(other);
            return Some(Move {
                slot: idx,
                ty: slot.ty,
                from: slot.loc,
                to: ValLoc::Gpr(other),
            });
        }
        self.spill_slot(idx)
    }

    /// Frees FPR `reg`; see [`VStack::evict_gpr`].
    ///
    /// # Panics
    /// When `reg` is held as an unowned temporary (a backend bug).
    pub fn evict_fpr(&mut self, reg: u8) -> Option<Move> {
        if self.regs.is_fpr_free(reg) {
            return None;
        }
        let idx = self
            .regs
            .fpr_owner(reg)
            .expect("cannot evict a temporary register");
        if let Some(other) = self.regs.take_fpr(Some(idx)) {
            let slot = self.slots[idx];
            self.regs.release_fpr(reg);
            self.slots[idx].loc = ValLoc::Fpr(other);
            return Some(Move {
                slot: idx,
                ty: slot.ty,
                from: slot.loc,
                to: ValLoc::Fpr(other),
            });
        }
        self.spill_slot(idx)
    }

    /// Evicts GPR `reg` if needed and takes it for `owner`.
    pub fn take_specific_gpr(&mut self, reg: u8, owner: Option<usize>) -> Option<Move> {
        let relocation = self.evict_gpr(reg);
        let taken = self.regs.take_specific_gpr(reg, owner);
        debug_assert!(taken, "GPR {reg} is not allocatable");
        relocation
    }

    /// Evicts FPR `reg` if needed and takes it for `owner`.
    pub fn take_specific_fpr(&mut self, reg: u8, owner: Option<usize>) -> Option<Move> {
        let relocation = self.evict_fpr(reg);
        let taken = self.regs.take_specific_fpr(reg, owner);
        debug_assert!(taken, "FPR {reg} is not allocatable");
        relocation
    }

    // ---------------------------------------------------------------------------------------
    // Control frames.

    /// Enters a control frame.
    pub fn push_control(&mut self, frame: ControlFrame) {
        self.controls.push(frame);
    }

    /// Leaves the innermost control frame.
    pub fn pop_control(&mut self) -> Option<ControlFrame> {
        self.controls.pop()
    }

    /// Number of open control frames (the function frame included).
    pub const fn control_depth(&self) -> usize {
        self.controls.len()
    }

    /// The frame a branch with label index `depth` targets (0 = innermost).
    pub fn frame_at_depth(&self, depth: u32) -> Option<&ControlFrame> {
        let idx = self.controls.len().checked_sub(depth as usize + 1)?;
        self.controls.get(idx)
    }

    /// Mutable access to the frame at label index `depth` (0 = innermost).
    pub fn frame_at_depth_mut(&mut self, depth: u32) -> Option<&mut ControlFrame> {
        let idx = self.controls.len().checked_sub(depth as usize + 1)?;
        self.controls.get_mut(idx)
    }

    /// The innermost control frame.
    pub fn current_control(&self) -> Option<&ControlFrame> {
        self.controls.last()
    }

    /// Mutable access to the innermost control frame.
    pub fn current_control_mut(&mut self) -> Option<&mut ControlFrame> {
        self.controls.last_mut()
    }

    /// Whether the code being compiled is dead (the innermost frame is unreachable).
    pub fn is_unreachable(&self) -> bool {
        self.controls.last().is_some_and(|frame| frame.unreachable)
    }

    /// Marks the rest of the innermost frame dead and drops its operands down to the frame's
    /// height (validation already proved the dead code type-correct).
    pub fn set_unreachable(&mut self) {
        if let Some(frame) = self.controls.last_mut() {
            frame.unreachable = true;
            let height = frame.stack_height;
            self.truncate(height);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Merge locations.

    /// The canonical location of value `i` of the `arity` values transferred to a frame whose
    /// operands start at `frame_height`: [`RET_GPR0`] / [`RET_FPR0`] for a single value,
    /// otherwise the spill slot of stack position `frame_height + i`.
    ///
    /// Moving the top `arity` operands to these locations in ascending `i` order is always
    /// safe: a source never sits below its destination, so no source is overwritten before it
    /// is read.
    pub const fn merge_loc(
        &self,
        frame_height: usize,
        arity: usize,
        i: usize,
        ty: ValType,
    ) -> ValLoc {
        debug_assert!(i < arity);
        if arity == 1 {
            if ty.in_fpr() {
                ValLoc::Fpr(RET_FPR0)
            } else {
                ValLoc::Gpr(RET_GPR0)
            }
        } else {
            self.stack_slot_loc(frame_height + i)
        }
    }

    /// Appends the moves that put the top `types.len()` operands into the merge locations of
    /// a frame starting at `frame_height` (ascending order; operands already there are
    /// skipped). The stack itself is unchanged: on an unconditional branch the backend drops
    /// the operands afterwards, on a conditional one it emits the moves only on the taken path.
    pub fn merge_moves(&self, frame_height: usize, types: &[ValType], out: &mut Vec<Move>) {
        let arity = types.len();
        let base = self.slots.len() - arity;
        for (i, &ty) in types.iter().enumerate() {
            let idx = base + i;
            let to = self.merge_loc(frame_height, arity, i, ty);
            let from = self.slots[idx].loc;
            if from != to {
                out.push(Move {
                    slot: idx,
                    ty,
                    from,
                    to,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(locals: u32, depth: u32, ret_buf: bool) -> FrameLayout {
        FrameLayout::new(FrameShape {
            num_locals: locals,
            max_stack_depth: depth,
            has_ret_buf: ret_buf,
            max_out_stack_args: 2,
            max_out_ret_buf: 3,
            ..FrameShape::default()
        })
        .unwrap()
    }

    fn frame(kind: CtrlKind, height: usize, label: u32) -> ControlFrame {
        ControlFrame {
            kind,
            stack_height: height,
            params: Box::new([ValType::I32]),
            results: Box::new([ValType::I64, ValType::F64]),
            start_label: Label(label),
            end_label: Label(label + 1),
            else_label: None,
            unreachable: false,
        }
    }

    #[test]
    fn pools_reserve_scratch_pinned_and_platform_registers() {
        let arm = RegPool::arm64();
        for reg in 0..16 {
            assert!(arm.is_gpr_free(reg));
        }
        for reg in 16..32 {
            assert!(!arm.is_gpr_allocatable(reg), "x{reg}");
        }
        assert!(arm.is_fpr_free(29));
        assert!(!arm.is_fpr_allocatable(30) && !arm.is_fpr_allocatable(31));

        let x64 = RegPool::x64();
        for reg in [0, 1, 2, 6, 7, 8, 9, 10] {
            assert!(x64.is_gpr_free(reg));
        }
        for reg in [3, 4, 5, 11, 12, 13, 14, 15] {
            assert!(!x64.is_gpr_allocatable(reg), "gpr {reg}");
        }
        assert!(x64.is_fpr_free(14));
        assert!(!x64.is_fpr_allocatable(15));
    }

    #[test]
    fn pool_takes_lowest_and_tracks_owners() {
        let mut pool = RegPool::x64();
        assert_eq!(pool.take_gpr(Some(4)), Some(0));
        assert_eq!(pool.take_gpr(Some(2)), Some(1));
        assert!(pool.take_specific_gpr(7, Some(9)));
        assert!(!pool.take_specific_gpr(7, None));
        assert!(!pool.take_specific_gpr(11, None));
        assert_eq!(pool.take_gpr(None), Some(2));
        assert_eq!(pool.gpr_owner(1), Some(2));
        assert_eq!(pool.gpr_owner(2), None);
        assert_eq!(pool.find_oldest_gpr_slot(), Some((1, 2)));
        pool.set_gpr_owner(7, Some(0));
        assert_eq!(pool.find_oldest_gpr_slot(), Some((7, 0)));
        pool.release_gpr(1);
        assert!(pool.is_gpr_free(1));
        assert_eq!(pool.gpr_owner(1), None);
        pool.reset();
        assert_eq!(pool.free_gprs(), X64_ALLOCATABLE_GPRS);
        assert_eq!(pool.find_oldest_gpr_slot(), None);

        let mut fprs = RegPool::arm64();
        for expected in (0..8).chain(16..30) {
            assert_eq!(fprs.take_fpr(None), Some(expected));
        }
        assert_eq!(fprs.take_fpr(None), None);
    }

    #[test]
    fn frame_layout_offsets() {
        let with = layout(3, 4, true);
        assert_eq!(with.ret_buf_slot_offset(), -8);
        assert_eq!(with.local_offset(0), -16);
        assert_eq!(with.local_offset(2), -32);
        assert_eq!(with.stack_slot_offset(0), -40);
        assert_eq!(with.stack_slot_offset(3), -64);
        // 1 + 3 + 4 + 2 + 3 = 13 slots = 104 bytes, aligned to 112.
        assert_eq!(with.total_frame_size(), 112);
        assert_eq!(with.out_ret_buf_offset(), -112 + 16);
        assert_eq!(FrameLayout::out_stack_arg_sp_offset(1), 8);
        assert_eq!(FrameLayout::in_stack_arg_offset(0), 16);

        let without = layout(1, 1, false);
        assert_eq!(without.local_offset(0), -8);
        assert_eq!(without.stack_slot_offset(0), -16);
        assert_eq!(without.total_frame_size(), 64);

        let empty = FrameLayout::new(FrameShape::default()).unwrap();
        assert_eq!(empty.total_frame_size(), 0);
        let huge = FrameShape {
            num_locals: u32::MAX,
            max_stack_depth: u32::MAX,
            has_ret_buf: true,
            ..FrameShape::default()
        };
        assert!(FrameLayout::new(huge).is_err());

        // Wide slots stay 16-byte aligned below the saved area and the padded ret-buf pointer.
        let wide = FrameLayout::new(FrameShape {
            num_locals: 2,
            max_stack_depth: 3,
            has_ret_buf: true,
            max_out_stack_args: 1,
            max_out_ret_buf: 2,
            saved_area_bytes: 16,
            wide: true,
        })
        .unwrap();
        assert_eq!(wide.ret_buf_slot_offset(), -24);
        assert_eq!(wide.local_offset(0), -48);
        assert_eq!(wide.local_offset(1), -64);
        assert_eq!(wide.stack_slot_offset(0), -80);
        assert_eq!(wide.stack_slot_offset(2), -112);
        // 16 + 16 + 16 * 5 + 8 * 3 = 136 bytes, aligned to 144.
        assert_eq!(wide.total_frame_size(), 144);
        assert_eq!(wide.out_ret_buf_offset(), -144 + 8);
    }

    #[test]
    fn push_pop_transfers_register_ownership() {
        let mut vs = VStack::new(TargetArch::X64, layout(0, 8, false));
        let (reg, spill) = vs.alloc_gpr(None);
        assert_eq!((reg, spill), (0, None));
        let idx = vs.push(ValType::I32, ValLoc::Gpr(reg));
        assert_eq!(vs.regs().gpr_owner(reg), Some(idx));
        vs.push(ValType::I64, ValLoc::ConstI64(-1));
        assert_eq!(vs.peek(0).unwrap().loc, ValLoc::ConstI64(-1));
        assert_eq!(vs.peek(1).unwrap().loc, ValLoc::Gpr(0));
        assert_eq!(vs.peek(2), None);

        vs.drop_top(1);
        let popped = vs.pop().unwrap();
        assert_eq!(popped.loc, ValLoc::Gpr(0));
        // Still reserved as a temporary until released.
        assert!(!vs.regs().is_gpr_free(0));
        assert_eq!(vs.regs().gpr_owner(0), None);
        vs.release_loc(popped.loc);
        assert!(vs.regs().is_gpr_free(0));
    }

    #[test]
    fn alloc_spills_oldest_when_exhausted() {
        let mut vs = VStack::new(TargetArch::X64, layout(2, 16, false));
        for _ in 0..8 {
            let (reg, spill) = vs.alloc_gpr(None);
            assert!(spill.is_none());
            vs.push(ValType::I32, ValLoc::Gpr(reg));
        }
        let (reg, spill) = vs.alloc_gpr(None);
        assert_eq!(reg, 0);
        assert_eq!(
            spill,
            Some(Move {
                slot: 0,
                ty: ValType::I32,
                from: ValLoc::Gpr(0),
                to: ValLoc::Stack(vs.layout().stack_slot_offset(0)),
            })
        );
        assert_eq!(vs.slot(0).loc, ValLoc::Stack(-24));
        let idx = vs.push(ValType::I32, ValLoc::Gpr(reg));
        assert_eq!(vs.regs().gpr_owner(0), Some(idx));
        // The next victim is the oldest remaining register operand (slot 1, `rcx`).
        let (reg, spill) = vs.alloc_fpr(None);
        assert_eq!((reg, spill), (0, None));
        vs.regs_mut().release_fpr(reg);
        let (reg, spill) = vs.alloc_gpr(None);
        assert_eq!(reg, 1);
        assert_eq!(spill.unwrap().slot, 1);
    }

    #[test]
    fn evict_prefers_free_register_then_spills() {
        let mut vs = VStack::new(TargetArch::X64, layout(0, 16, false));
        let (rax, _) = vs.alloc_gpr(None);
        vs.push(ValType::I64, ValLoc::Gpr(rax));
        let relocation = vs.take_specific_gpr(0, None);
        assert_eq!(
            relocation,
            Some(Move {
                slot: 0,
                ty: ValType::I64,
                from: ValLoc::Gpr(0),
                to: ValLoc::Gpr(1),
            })
        );
        assert_eq!(vs.slot(0).loc, ValLoc::Gpr(1));
        assert_eq!(vs.regs().gpr_owner(1), Some(0));
        assert_eq!(vs.regs().gpr_owner(0), None);
        assert!(!vs.regs().is_gpr_free(0));
        vs.regs_mut().release_gpr(0);

        // Fill every other register, then evicting rcx must spill.
        while let Some(reg) = vs.regs_mut().take_gpr(None) {
            vs.push(ValType::I32, ValLoc::Gpr(reg));
        }
        let spill = vs.evict_gpr(1).unwrap();
        assert_eq!(spill.to, ValLoc::Stack(vs.layout().stack_slot_offset(0)));
        assert!(vs.regs().is_gpr_free(1));
        assert_eq!(vs.evict_gpr(1), None);
    }

    #[test]
    fn spill_all_keeps_constants() {
        let mut vs = VStack::new(TargetArch::Arm64, layout(0, 8, false));
        let (x0, _) = vs.alloc_gpr(None);
        vs.push(ValType::I32, ValLoc::Gpr(x0));
        vs.push(ValType::F32, ValLoc::ConstF32(0x3f80_0000));
        let (d0, _) = vs.alloc_fpr(None);
        vs.push(ValType::F64, ValLoc::Fpr(d0));
        let mut moves = Vec::new();
        vs.spill_all(&mut moves);
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0].to, ValLoc::Stack(-8));
        assert_eq!(moves[1].from, ValLoc::Fpr(0));
        assert_eq!(moves[1].to, ValLoc::Stack(-24));
        assert_eq!(vs.slot(1).loc, ValLoc::ConstF32(0x3f80_0000));
        assert_eq!(vs.regs().free_gprs(), ARM64_ALLOCATABLE_GPRS);
        assert_eq!(vs.regs().free_fprs(), ARM64_ALLOCATABLE_FPRS);
    }

    #[test]
    fn control_frames_by_depth() {
        let mut vs = VStack::new(TargetArch::Arm64, layout(0, 8, false));
        vs.push_control(frame(CtrlKind::Function, 0, 0));
        vs.push_control(frame(CtrlKind::Loop, 1, 2));
        vs.push_control(frame(CtrlKind::Block, 2, 4));
        assert_eq!(vs.control_depth(), 3);
        assert_eq!(vs.frame_at_depth(0).unwrap().kind, CtrlKind::Block);
        assert_eq!(vs.frame_at_depth(2).unwrap().kind, CtrlKind::Function);
        assert!(vs.frame_at_depth(3).is_none());

        let looped = vs.frame_at_depth(1).unwrap();
        assert_eq!(looped.branch_label(), Label(2));
        assert_eq!(looped.branch_types(), &[ValType::I32]);
        let block = vs.frame_at_depth(0).unwrap();
        assert_eq!(block.branch_label(), Label(5));
        assert_eq!(block.branch_types(), &[ValType::I64, ValType::F64]);

        vs.push(ValType::I32, ValLoc::ConstI32(1));
        vs.push(ValType::I32, ValLoc::ConstI32(2));
        vs.push(ValType::I32, ValLoc::ConstI32(3));
        vs.set_unreachable();
        assert!(vs.is_unreachable());
        assert_eq!(vs.len(), 2);
        assert_eq!(vs.pop_control().unwrap().kind, CtrlKind::Block);
        assert!(!vs.is_unreachable());
    }

    #[test]
    fn local_plan_prioritizes_loop_locals_in_each_supported_register_class() {
        let ops = [
            Op::LocalGet(0),
            Op::Drop,
            Op::LocalGet(0),
            Op::Drop,
            Op::Loop(crate::types::BlockType::Empty),
            Op::LocalGet(1),
            Op::LocalGet(2),
            Op::Drop,
            Op::Drop,
            Op::LocalGet(3),
            Op::Drop,
            Op::End,
        ];
        let types = [ValType::I32, ValType::F64, ValType::I32, ValType::I64];
        let x64_plan = LocalPlan::build(TargetArch::X64, &types, &ops);
        // Loop locals 2 and 3 beat non-loop local 0; float local 1 stays on stack.
        assert_eq!(x64_plan.pinned_gpr(1), None);
        assert_eq!(x64_plan.pinned_gpr(2), Some(X64_PINNED_LOCAL_GPRS[0]));
        assert_eq!(x64_plan.pinned_gpr(3), Some(X64_PINNED_LOCAL_GPRS[1]));
        assert_eq!(x64_plan.pinned_gpr(0), None);
        assert_eq!(x64_plan.saved_area_bytes(), 16);

        let arm_plan = LocalPlan::build(TargetArch::Arm64, &types, &ops);
        assert_eq!(arm_plan.pinned_gpr(2), Some(ARM64_PINNED_LOCAL_GPRS[0]));
        assert_eq!(arm_plan.pinned_gpr(3), Some(ARM64_PINNED_LOCAL_GPRS[1]));
        assert_eq!(arm_plan.pinned_gpr(0), Some(ARM64_PINNED_LOCAL_GPRS[2]));
        assert_eq!(
            (arm_plan.pinned_gpr(1), arm_plan.pinned_fpr(1)),
            (None, Some(ARM64_PINNED_LOCAL_FPRS[0])),
        );
        assert_eq!(arm_plan.saved_area_bytes(), 32);
    }

    #[test]
    fn spill_local_refs_only_spills_matching_local() {
        let mut vs = VStack::new(TargetArch::Arm64, layout(3, 8, false));
        vs.push(ValType::I32, ValLoc::Local(0));
        vs.push(ValType::I32, ValLoc::Local(1));
        vs.push(ValType::I32, ValLoc::Local(0));
        let mut moves = Vec::new();
        vs.spill_local_refs(0, &mut moves);
        assert_eq!(moves.len(), 2);
        assert_eq!(moves[0].slot, 0);
        assert_eq!(moves[0].from, ValLoc::Local(0));
        assert_eq!(moves[1].slot, 2);
        assert_eq!(vs.slot(0).loc, ValLoc::Gpr(0));
        assert_eq!(vs.slot(1).loc, ValLoc::Local(1));
        assert_eq!(vs.slot(2).loc, ValLoc::Gpr(1));
    }

    #[test]
    fn merge_locations() {
        let mut vs = VStack::new(TargetArch::X64, layout(1, 8, false));
        assert_eq!(vs.merge_loc(3, 1, 0, ValType::I32), ValLoc::Gpr(RET_GPR0));
        assert_eq!(vs.merge_loc(3, 1, 0, ValType::ExternRef), ValLoc::Gpr(RET_GPR0));
        assert_eq!(vs.merge_loc(3, 1, 0, ValType::F32), ValLoc::Fpr(RET_FPR0));
        assert_eq!(vs.merge_loc(3, 2, 1, ValType::F64), ValLoc::Stack(-8 * 6));

        vs.push(ValType::I32, ValLoc::ConstI32(7));
        let (reg, _) = vs.alloc_gpr(None);
        vs.push(ValType::I64, ValLoc::Gpr(reg));
        let (reg, _) = vs.alloc_fpr(None);
        vs.push(ValType::F64, ValLoc::Fpr(reg));
        let mut moves = Vec::new();
        vs.merge_moves(0, &[ValType::I64, ValType::F64], &mut moves);
        assert_eq!(moves.len(), 2);
        assert_eq!((moves[0].slot, moves[0].to), (1, ValLoc::Stack(-16)));
        assert_eq!((moves[1].slot, moves[1].to), (2, ValLoc::Stack(-24)));

        moves.clear();
        vs.merge_moves(0, &[ValType::F64], &mut moves);
        assert!(moves.is_empty(), "already in xmm0");
    }
}
