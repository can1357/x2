//! The x86-64 backend (LuaJIT `lj_asm_x86.h`; docs/contracts/jit-ir.md §7).
//!
//! It has one emitter per IR instruction over the encoder [`isa::x64`], the exit
//! stubs, guards, the loop branch and side-trace exit patching.
//!
//! **Registers** (`target::x64`): BASE is `rbx`, TH `r12`; `r11` is the backend's scratch
//! register (constants, tags, boxing, helper-call targets) and `xmm15` its FP scratch; values
//! live in `rax rcx rdx rbp rsi rdi r8 r9 r10 r13 r14 r15` and `xmm0`-`xmm14`. `rsp` is the spill
//! base for the whole trace (16-byte aligned, so helper calls need no adjustment). Ints are held
//! as their payload shifted left by 17, so `add`/`sub`/`imul` set the overflow flag exactly when
//! the 47-bit payload overflows.
//!
//! **Two-operand forms** (LuaJIT `ra_dest` + `ra_left`): every register is allocated before
//! the instruction is emitted (an eviction emits its reload *after* the instruction in program
//! order), then the left operand is moved into the destination above it. Loads whose only
//! remaining use is the instruction being assembled are fused as memory operands
//! (`[base + index*8 + disp]`, spill slots `[rsp + 8*s]`), constants that fit a sign-extended
//! 32-bit immediate become immediates.
//!
//! **Exits.** The code ends with the stub block (jit-ir.md §7.4): stub `k` = `push imm32 k;
//! jmp rel32 common` (10 bytes), one per snapshot plus the *step exit* (number `nsnap`, taken
//! after `CALLG` when the interpreter step did not end at an instruction boundary: the engine
//! returns `rax` unchanged), then `common: push imm32 trace_id; jmp handler` (`jmp rel32`, or
//! `jmp [rip]` and an 8-byte literal when the handler is out of range). A guard is a
//! `jcc` to its snapshot's stub. When the last instruction of the loop body is a guard,
//! the branch is inverted (LuaJIT `loopinv`): it continues the loop and falls through into
//! `jmp stub`.
//!
//! **Cold paths.** Write barriers and profiler polls fall through when no helper is needed.
//! Their calls, and the sparse and refill allocation paths, live below the trace entry. They
//! preserve live scratch registers there rather than forcing spills in the hot loop.
//!
//! **Values in memory** are boxed by their IR type (jit-ir.md §2) on store and unboxed with a
//! tag check on guarded loads. Boxing needs no 64-bit constant: an int (`payload << 17`, low
//! bits zero) gets its 17-bit tag or-ed into the low bits and rotated right by 17
//! (`or r, 0x1fff1; ror r, 17`); a bool or heap address is shifted up by 17 first. The tag check
//! compares `bits >> 47` with the 17-bit tag; floats are the words whose `bits >> 47` is below
//! `0x1fff1` (`Value::TAGGED_MIN`).
//!
//! **Floats** compare with `ucomisd` (unordered sets ZF, PF and CF): the ordered relations
//! swap their operands where needed so that the unsigned "above" conditions, false on
//! unordered input, decide; `EQ` and `NE` test the parity flag as well. `MIN`/`MAX` are
//! `minsd`/`maxsd` with the second operand as destination, which is exactly Python's
//! `b < a ? b : a` including NaNs and signed zeros. `floor`/`ceil`/`trunc` need SSE4.1
//! (`roundsd`); without it a trace using them is not assembled.

use abi::{FrameInfo, FrameKind, FrameRet};
use objects::Gc;
use vm::code::Code;

use crate::asm::{
    Asm, AsmError, Assembled, Backend, BarrierCall, DownRecLink, InlineAlloc, Input, Reg, RegSet,
    UpRecLink, assemble, has_reg, inline_alloc_plan,
};
use isa::x64::{
    Alu, Cond, EmitError, Emitter, Ext, Fixup, Gpr, Mem, PdOp, Round, Scale, Shift, ShiftX, SseOp,
    Width, Xmm,
};
use crate::ir::ops::{
    DictProbeKind,
    FPM_CEIL, FPM_F32, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, SLOAD_INTS, SLOAD_TYPECHECK, UNBOX_INTS,
    XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH, conv_dst, conv_src,
};
use crate::ir::types::box_bits;
use crate::ir::{Field, FieldKind, IrBuf, IrIns, IrOp, IrRef, IrType, RID_SINK, RID_SUNK, RetAbi};
use crate::record::FRAME_CONT;
use crate::trace::ExitSet;
use crate::target::x64 as target;
use isa::x64::{Avx, Bmi1, Bmi2, CpuFeatures, Fma, Lzcnt, Popcnt, RegMem, Sse41, forms};

mod vector;

use super::arm64::{
    fusable_f32_load, fusable_f64_pair, fusable_i32_source, fusable_rotate, fusable_u32_source,
    fusable_value, implied_by_next_abc, is_rounded,
};

/// The scratch GPR.
const TMP: Gpr = Gpr::R11;
/// The scratch XMM register.
const FTMP: Xmm = Xmm::XMM15;
/// The loop frame's BASE.
const BASE: Gpr = Gpr::RBX;
/// The thread.
const TH: Gpr = Gpr::R12;
/// The attached thread's poll word, whose trace bits exclude weak-reference work.
const TH_POLL: i32 = Field::ThPoll.offset() as i32;
/// The attached thread's cached recursion limit.
const TH_LIMIT: i32 = Field::ThRecursionLimit.offset() as i32;

const POLL_MASK: i32 = abi::Thread::TRACE_POLL_BITS as i32;
/// The stack pointer: the spill base.
const SP: Gpr = Gpr::RSP;
/// `Value::ERR`.
const VALUE_ERR: u64 = abi::Value::ERR.to_bits();
/// `Value::MISSING`: an allocation helper's failure.
const VALUE_MISSING: u64 = abi::Value::MISSING.to_bits();
/// The 17-bit tag (`bits >> 47`) of an immediate int; floats are the words below it.
const TAG17_INT: i32 = 0x1fff1;
/// `int << 17` as an `imul` immediate: the int range check of a 64-bit payload.
const INT_SCALE: i32 = 1 << 17;
/// `~INT_LOW_MASK` as a sign-extended 32-bit immediate: clears the 17 low bits.
const INT_HIGH_IMM: i32 = -(1 << 17);
/// The sign bit of an f64.
const SIGN_BIT: u64 = 1 << 63;
/// The call-table id of the `CALLG` stepping helper (jit-ir.md §5.5).
const STEP_CALL: usize = 0;
/// The call-table id of the write barrier.
const BARRIER_CALL: usize = 1;
/// The `rsp` offset of spill slot `s` is `8 * s`.
const SPILL_BYTES: i32 = 8;

/// Every XMM register by encoding.
const XMMS: [Xmm; 16] = [
    Xmm::XMM0,
    Xmm::XMM1,
    Xmm::XMM2,
    Xmm::XMM3,
    Xmm::XMM4,
    Xmm::XMM5,
    Xmm::XMM6,
    Xmm::XMM7,
    Xmm::XMM8,
    Xmm::XMM9,
    Xmm::XMM10,
    Xmm::XMM11,
    Xmm::XMM12,
    Xmm::XMM13,
    Xmm::XMM14,
    Xmm::XMM15,
];

/// The emitter and state of one x86-64 assembly.
pub struct X64<'a> {
    /// The code buffer, filled backwards.
    pub e: Emitter<'a>,
    /// The trace's number (pushed by the stub block's common part).
    trace_id: u32,
    /// The common exit handler's address.
    handler: u64,
    /// Buffer offset of exit stub 0.
    stubs: usize,
    referenced_exits: ExitSet,
    /// The step exit's number (the number of snapshots).
    step_exit: u32,
    /// The reserved back branch of a loop (`jmp rel32`) and its buffer offset.
    loop_slot: Option<(Fixup, usize)>,
    /// The inverted last guard of the loop body, pointed at the loop start by `loop_fixup`.
    inverted: Option<Fixup>,
    /// The next instruction must set ZF for an adjacent equality guard.
    reuse_zero_flags: bool,
    /// The up-recursion link's branch to the trace's own start, patched by [`assemble_into`].
    self_link: Option<Fixup>,
    /// SSE4.1, when the CPU has it.
    sse41: Option<Sse41>,
    /// AVX, when the CPU and OS support it.
    avx: Option<Avx>,
    /// FMA3, when the CPU has it.
    fma: Option<Fma>,
    /// BMI1 enables `tzcnt` with a defined zero result.
    bmi1: Option<Bmi1>,
    /// LZCNT is gated separately from BMI1.
    lzcnt: Option<Lzcnt>,
    /// POPCNT for `int.bit_count`.
    popcnt: Option<Popcnt>,
    /// BMI2 for variable raw shifts.
    bmi2: Option<Bmi2>,
    /// Buffer offset of the next free undo island entry ([`ISLAND_ENTRY`] bytes each).
    island: usize,
    /// Buffer offset of the end of the undo island.
    island_end: usize,
    /// Allocation paths emitted below the trace entry after the backward pass.
    cold_allocs: Vec<ColdAlloc>,
    /// Barrier and profiler calls emitted below the entry after the backward pass.
    cold_calls: Vec<ColdCall>,
    cold_list_checks: Vec<ColdListPresent>,
    /// Unmodified scratch registers live across the loop backedge (known at `LOOP`).
    loop_live_scratch: RegSet,
    /// RIP-relative double constants, sorted by IR ref.
    fp_literals: Vec<(IrRef, u64)>,
    /// Aligned packed masks for NEG and ABS respectively.
    fp_masks: [Option<u64>; 2],
}

/// Bytes of one undo island entry: the `add`/`sub` that recovers the operand an
/// overflow-checked add or subtract overwrote (at most 7 bytes: `REX.W 81 /n imm32`), then
/// `jmp rel32` to the exit stub.
const ISLAND_ENTRY: usize = 12;

/// The assembler error for an encoder error.
const fn asm_error(error: EmitError) -> AsmError {
    match error {
        EmitError::Full => AsmError::McodeFull,
        EmitError::OutOfRange => AsmError::BranchRange,
    }
}

/// The GPR numbered `reg` (0-15).
const fn gpr(reg: Reg) -> Gpr {
    Gpr::ALL[(reg & 15) as usize]
}

/// The XMM register numbered `reg` (32-47).
const fn xmm(reg: Reg) -> Xmm {
    XMMS[(reg & 15) as usize]
}

/// The 17-bit tag (`bits >> 47`) of a boxed value of IR type `t`.
fn tag17(t: IrType) -> Option<i32> {
    Some(0x1fff0 + t.kind()? as i32)
}

/// The value of `k` as a sign-extended 32-bit immediate.
fn imm32(k: u64) -> Option<i32> {
    i32::try_from(k as i64).ok()
}

impl<'a> X64<'a> {
    /// A backend writing into `buffer`, whose first byte executes at `origin`.
    pub const fn new(
        buffer: &'a mut [u8],
        origin: u64,
        trace_id: u32,
        handler: u64,
        features: CpuFeatures,
    ) -> Self {
        Self {
            e: Emitter::new(buffer, origin),
            trace_id,
            handler,
            stubs: 0,
            referenced_exits: ExitSet::new(),
            step_exit: 0,
            loop_slot: None,
            inverted: None,
            reuse_zero_flags: false,
            self_link: None,
            sse41: features.sse41(),
            avx: features.avx(),
            fma: features.fma3(),
            bmi1: features.bmi1(),
            lzcnt: features.lzcnt(),
            popcnt: features.popcnt(),
            bmi2: features.bmi2(),
            island: 0,
            island_end: 0,
            cold_allocs: Vec::new(),
            cold_calls: Vec::new(),
            cold_list_checks: Vec::new(),
            loop_live_scratch: RegSet::EMPTY,
            fp_literals: Vec::new(),
            fp_masks: [None; 2],
        }
    }

    /// Buffer offset of exit stub 0.
    pub const fn stubs(&self) -> usize {
        self.stubs
    }

    /// The address of exit stub `exitno`.
    fn stub_addr(&mut self, exitno: u32) -> u64 {
        self.referenced_exits.insert(exitno);
        self.e
            .addr_of(self.stubs)
            .wrapping_add(target::EXIT_STUB_BYTES as u64 * exitno as u64)
    }

    /// True when nothing but the reserved back branch follows: a guard here is the loop
    /// body's last instruction and gets inverted.
    fn at_loop_end(&self) -> bool {
        self.inverted.is_none()
            && self
                .loop_slot
                .is_some_and(|(_, offset)| offset == self.e.pos())
    }

    /// `r11 <- value` (flags preserved: guards may sit between a compare and its branch).
    const fn tmp_imm(&mut self, value: u64) {
        self.e.load_imm(TMP, value, true);
    }

    fn fp_literal(&self, r: IrRef) -> Option<u64> {
        let i = self.fp_literals.binary_search_by_key(&r, |&(k, _)| k).ok()?;
        Some(self.fp_literals[i].1)
    }

    fn int_to_float(&mut self, dst: Xmm, src: Gpr, merge: Xmm) {
        if let Some(avx) = self.avx {
            // The irrelevant upper lane comes from another register, not the old dst.
            forms::vcvtsi2sd_xmm_xmm_rm64(&mut self.e, avx, dst, merge, RegMem::Reg(src));
        } else {
            self.e.cvtsi2sd_rr(Width::W64, dst, src);
            self.e.xorps_rr(dst, dst);
        }
    }

    fn call_addr(&mut self, addr: usize) -> Result<(), AsmError> {
        let target = addr as u64;
        if target::rel32_reaches(self.e.addr(), target) {
            return self.e.call(target).map_err(asm_error);
        }
        self.e.call_r(TMP);
        self.tmp_imm(target);
        Ok(())
    }
}

/// The assembly state with this backend.
type Cx<'x, 'a> = Asm<'x, X64<'a>>;

/// Exits through the current snapshot when `cc` holds (LuaJIT `asm_guardcc`).
fn guard(cx: &mut Cx<'_, '_>, cc: Cond) -> Result<(), AsmError> {
    let exit = cx.be.stub_addr(cx.snapno);
    guard_to(cx, cc, exit)
}

/// Branches to `exit` (a stub, or an undo island entry jumping to one) when `cc` holds.
fn guard_to(cx: &mut Cx<'_, '_>, cc: Cond, exit: u64) -> Result<(), AsmError> {
    if cx.be.at_loop_end()
        && let Some((back, _)) = cx.be.loop_slot
    {
        // `jcc exit; jmp loop` becomes `j!cc loop; jmp exit`.
        cx.be.e.fix(back, exit).map_err(asm_error)?;
        cx.be.inverted = Some(cx.be.e.jcc32_fixup(cc.invert()));
        return Ok(());
    }
    cx.be.e.jcc(cc, exit).map_err(asm_error)
}

/// Exits through the current snapshot when `cc` holds, never inverted (one of several
/// branches of one test).
fn guard_plain(cx: &mut Cx<'_, '_>, cc: Cond) -> Result<(), AsmError> {
    let exit = cx.be.stub_addr(cx.snapno);
    cx.be.e.jcc(cc, exit).map_err(asm_error)
}

/// The register of `r`, allocated with `hint` as its hint unless it has one (LuaJIT
/// `ra_hintalloc`).
fn hint_alloc(cx: &mut Cx<'_, '_>, r: IrRef, hint: Reg, allow: RegSet) -> Result<Reg, AsmError> {
    if !has_reg(cx.reg(r)) && cx.hint(r).is_none() && r >= cx.sectref {
        cx.set_hint(r, hint);
    }
    cx.alloc1(r, allow)
}

/// The GPRs.
const GPRS: RegSet = X64::GPR;
/// The FPRs.
const FPRS: RegSet = X64::FPR;
/// `rax`.
const RAX: Reg = 0;
/// `rcx`.
const RCX: Reg = 1;
/// `rdx`.
const RDX: Reg = 2;

/// The raw contents of the constant `r`, if it is one.
fn konst(ir: &IrBuf, r: IrRef) -> Option<u64> {
    if r.is_const() { ir.const_raw(r) } else { None }
}

impl Backend for X64<'_> {
    fn referenced_exits(&self) -> Option<ExitSet> { Some(self.referenced_exits.clone()) }

    const GPR: RegSet = RegSet(target::ALLOCATABLE_GPRS.0);
    const FPR: RegSet = RegSet(target::ALLOCATABLE_FPRS.0);
    const SCRATCH: RegSet = RegSet(target::SCRATCH.0);
    const BASE: Reg = 3;
    const TH: Reg = 12;
    const RET: Reg = 0;
    const FPRET: Reg = 32;
    const ARG_GPR: &'static [Reg] = &[7, 6, 2, 1, 8, 9];
    // SysV arguments seven and eight go via rax/r10; r11 remains available for far calls.
    const STACK_ARG_GPR: &'static [Reg] = &[RAX, 10];
    const ARG_FPR: &'static [Reg] = &[32, 33, 34, 35, 36, 37, 38, 39];
    const HOIST_ALLOC_CONSTS: bool = true;

    fn vector_target(&self) -> super::VectorTarget {
        if self.sse41.is_some() {
            super::VectorTarget::Sse41
        } else {
            super::VectorTarget::Sse2
        }
    }

    fn pick_register(allow: RegSet) -> Option<Reg> {
        target::preferred_reg(target::RegSet(allow.0))
    }

    fn cold_preserves_scratch(op: IrOp) -> bool {
        // Only allocation kinds accepted by inline_alloc_plan can outline the helper.
        matches!(
            op,
            IrOp::OBAR | IrOp::ABAR | IrOp::PROF | IrOp::NEWTUPLE | IrOp::NEWLIST
                | IrOp::NEWCOMPACTDICT | IrOp::NEWCELL | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN | IrOp::NEWOBJ
        )
    }

    fn pos(&self) -> usize {
        self.e.pos()
    }

    fn near_limit(&self) -> bool {
        self.e.is_full() || self.e.pos() < 256
    }

    fn finish(&mut self, assembled: &mut Assembled) -> Result<(), AsmError> {
        for cold in core::mem::take(&mut self.cold_allocs) {
            cold.emit(self)?;
        }
        for cold in core::mem::take(&mut self.cold_calls) {
            cold.emit(self)?;
        }
        for cold in core::mem::take(&mut self.cold_list_checks) {
            cold.emit(self)?;
        }
        if let Some(fixup) = self.self_link.take() {
            self.e.fix(fixup, self.e.addr_of(assembled.start)).map_err(asm_error)?;
        }
        if self.e.is_full() {
            return Err(AsmError::McodeFull);
        }
        assembled.code_start = self.e.pos();
        if assembled.code_start != assembled.start && let Some(marks) = &mut assembled.marks {
            marks.alloc_cold = Some(assembled.code_start);
        }
        Ok(())
    }

    fn setup(cx: &mut Asm<'_, Self>, nexits: u32) -> Result<(), AsmError> {
        let stubs = nexits + 1;
        cx.be.step_exit = nexits;
        fp_pool(cx);
        let handler = cx.be.handler;
        // `common`: push the trace id, jump to the handler (through a literal when far).
        if target::rel32_reaches(cx.be.e.addr(), handler) {
            cx.be.e.jmp32(handler).map_err(asm_error)?;
        } else {
            cx.be.e.data(&handler.to_le_bytes());
            cx.data = Some(cx.be.e.pos());
            cx.be.e.jmp_m(Mem::rip(0));
        }
        cx.be.e.push_i32(cx.be.trace_id as i32);
        let common = cx.be.e.addr();
        for k in (0..stubs).rev() {
            cx.be.e.jmp32(common).map_err(asm_error)?;
            cx.be.e.push_i32(k as i32);
        }
        cx.be.stubs = cx.be.e.pos();
        // One entry per overflow-checked add or subtract that may undo itself on exit
        // (`int_arith`), filled with `int3` until used.
        let undoable = cx
            .ir
            .inst_refs()
            .filter(|r| {
                let ins = cx.ir.ins(*r);
                matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV) && ins.t.is_guard()
            })
            .count();
        cx.be.island_end = cx.be.e.pos();
        for _ in 0..undoable {
            cx.be.e.data(&[0xcc; ISLAND_ENTRY]);
        }
        cx.be.island = cx.be.e.pos();
        if cx.loopref.0 != 0 {
            let back = cx.be.e.jmp32_fixup();
            cx.be.loop_slot = Some((back, cx.be.e.pos()));
        }
        if cx.be.e.is_full() {
            return Err(AsmError::McodeFull);
        }
        Ok(())
    }

    fn ins(cx: &mut Asm<'_, Self>, r: IrRef) -> Result<(), AsmError> {
        if cx.vector_plan.is_some() && vector::emit(cx, r)? {
            return Ok(());
        }
        let ins = cx.ir.ins(r);
        let op = ins.op();
        match op {
            IrOp::LT
            | IrOp::GE
            | IrOp::LE
            | IrOp::GT
            | IrOp::ULT
            | IrOp::UGE
            | IrOp::ULE
            | IrOp::UGT
            | IrOp::EQ
            | IrOp::NE
            | IrOp::ABC => compare(cx, r, ins),
            IrOp::ERRCHK => {
                let value = cx.alloc1(ins.ref1(), GPRS)?;
                guard(cx, Cond::E)?;
                cx.be.e.alu_rr(Alu::Cmp, Width::W64, gpr(value), TMP);
                cx.be.tmp_imm(VALUE_ERR);
                Ok(())
            }
            IrOp::POLL => {
                guard(cx, Cond::Ne)?;
                let poll = Mem::base(TH, TH_POLL);
                cx.be.e.test_mi(Width::W32, poll, POLL_MASK);
                Ok(())
            }
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV if ins.t.is_fp() => fp_arith(cx, r, ins),
            IrOp::ADD | IrOp::SUB | IrOp::ADDOV | IrOp::SUBOV => int_arith(cx, r, ins),
            IrOp::MUL | IrOp::MULOV => int_mul(cx, r, ins),
            IrOp::UMULH => umulh(cx, r, ins),
            IrOp::NEG | IrOp::ABS => neg_abs(cx, r, ins),
            IrOp::MIN | IrOp::MAX => min_max(cx, r, ins),
            op if let Some(predicate) = op.predicate() => compare_value(cx, r, ins, predicate),
            IrOp::F32PACK => {
                let dst = cx.dest(r, GPRS)?;
                let src = cx.alloc1(ins.ref1(), FPRS)?;
                if cx.boxes_payload(ins.ref1()) {
                    // A NaN becomes the binary32 of the boxed float's canonical NaN, sign kept
                    // (jit-ir.md §2). Program order: `cvtsd2ss`, `movd`, `ucomisd`, `jnp`,
                    // `and`, `or`.
                    let e = &mut cx.be.e;
                    let done = e.addr();
                    e.alu_ri(Alu::Or, Width::W32, gpr(dst), 0x7fc0_0000);
                    e.alu_ri(Alu::And, Width::W32, gpr(dst), i32::MIN);
                    e.jcc(Cond::Np, done).map_err(asm_error)?;
                    e.ucomisd_rr(xmm(src), xmm(src));
                }
                cx.be.e.movd_rx(gpr(dst), FTMP);
                cx.be.e.cvtsd2ss_rr(FTMP, xmm(src));
                Ok(())
            }
            IrOp::F32UNPACK => {
                let dst = cx.dest(r, FPRS)?;
                // A NaN keeps its payload (widened); boxing canonicalizes (jit-ir.md §2).
                if let Some(load) = fusable_f32_load(cx, ins.ref1()) {
                    // `movss` straight from memory.
                    cx.be.e.cvtss2sd_rr(xmm(dst), xmm(dst));
                    let mem = mem_operand(cx, load.ref1(), GPRS)?;
                    cx.be.e.movss_rm(xmm(dst), mem);
                    return Ok(());
                }
                let src = cx.alloc1(ins.ref1(), GPRS)?;
                cx.be.e.cvtss2sd_rr(xmm(dst), xmm(dst));
                cx.be.e.movd_xr(xmm(dst), gpr(src));
                Ok(())
            }
            IrOp::BSWAP => byte_swap(cx, r, ins),
            IrOp::FTOI32 => float_to_uint32(cx, r, ins),
            IrOp::FPMATH => fpmath(cx, r, ins),
            IrOp::SELECT => select(cx, r, ins),
            IrOp::MULERR => mul_error(cx, r, ins),
            IrOp::FSQRT2 => sqrt_pair(cx, r, ins),
            IrOp::FDIV2 => div_pair(cx, r, ins),
            IrOp::FHI => pair_high(cx, r, ins),
            IrOp::BAND | IrOp::BOR | IrOp::BXOR => bitop(cx, r, ins),
            IrOp::BNOT => bnot(cx, r, ins),
            IrOp::CLZ | IrOp::CTZ => count_zeros(cx, r, ins),
            IrOp::POPCNT => popcount(cx, r, ins),
            IrOp::BSHL | IrOp::BSHR | IrOp::BSAR => raw_shift(cx, r, ins),
            IrOp::PSHL | IrOp::PSAR => python_shift(cx, r, ins),
            IrOp::FLOORDIV | IrOp::MOD => floordiv_mod(cx, r, ins),
            IrOp::CONV => conv(cx, r, ins),
            IrOp::BOX => {
                let dst = cx.dest(r, GPRS)?;
                box_into(cx, gpr(dst), ins.ref1())
            }
            IrOp::UNBOX => {
                let dst = dest_if_used(cx, r)?;
                let src = cx.alloc1(ins.ref1(), GPRS)?;
                let ints = ins.op2 & UNBOX_INTS != 0;
                unbox(cx, ins.t, gpr(src), dst, ins.t.is_guard(), ints)
            }
            IrOp::FREF | IrOp::IREF | IrOp::AREF => address(cx, r, ins),
            IrOp::SLOAD | IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::XLOAD => load(cx, r, ins),
            IrOp::LPRESENT => list_present(cx, ins),
            IrOp::DPROBE => dict_probe(cx, r, ins),
            IrOp::TPROBE => table_probe(cx, r, ins),
            IrOp::LREV => reverse_list(cx, ins),
            op if op.is_atomic() => atomic(cx, r, ins),
            op if op.is_memory_store() => store(cx, ins),
            IrOp::OBAR | IrOp::ABAR => barrier(cx, ins),
            IrOp::PROF => profile(cx, ins),
            op if op.is_call() => cx.asm_call(r, |cx| {
                publish(cx, r);
                Ok(())
            }),
            IrOp::CALLG => step(cx, ins),
            op if op.is_sinkable() && op.may_collect() => allocate(cx, r, ins),
            other => Err(AsmError::Unsupported(other)),
        }
    }

    fn mov(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        if dst == src {
            return;
        }
        if dst >= 32 {
            cx.be.e.movaps_rr(xmm(dst), xmm(src));
        } else {
            cx.be.e.mov_rr(Width::W64, gpr(dst), gpr(src));
        }
    }

    fn remat(cx: &mut Asm<'_, Self>, dst: Reg, k: IrRef) {
        let raw = cx.ir.const_raw(k).unwrap_or(0);
        if dst < 32 {
            // An eviction emitted after the producer can run before its zero guard.
            cx.be.e.load_imm(gpr(dst), raw, cx.be.reuse_zero_flags);
        } else if raw == 0 {
            cx.be.e.xorps_rr(xmm(dst), xmm(dst));
        } else if let Some(mem) = cx.be.fp_literal(k).and_then(|addr| cx.be.e.rip(addr)) {
            cx.be.e.movsd_rm(xmm(dst), mem);
        } else {
            cx.be.e.movq_xr(xmm(dst), TMP);
            cx.be.e.load_imm(TMP, raw, false);
        }
    }

    fn reload_sload(cx: &mut Asm<'_, Self>, dst: Reg, ins: IrIns) -> Result<bool, AsmError> {
        let t = ins.t.base();
        let at = slot_mem(ins.op1);
        if t.is_fp() {
            cx.be.e.movsd_rm(xmm(dst), at);
        } else if t == IrType::VAL || t.is_raw() {
            cx.be.e.mov_rm(Width::W64, gpr(dst), at);
        } else {
            // An allocator restore may be placed between a compare and its guard.
            return Ok(false);
        }
        Ok(true)
    }

    fn spill_load(cx: &mut Asm<'_, Self>, dst: Reg, slot: u16) {
        let at = spill_mem(slot);
        if dst >= 32 {
            cx.be.e.movsd_rm(xmm(dst), at);
        } else {
            cx.be.e.mov_rm(Width::W64, gpr(dst), at);
        }
    }

    fn spill_store(cx: &mut Asm<'_, Self>, src: Reg, slot: u16) {
        let at = spill_mem(slot);
        if src >= 32 {
            cx.be.e.movsd_mr(at, xmm(src));
        } else {
            cx.be.e.mov_mr(Width::W64, at, gpr(src));
        }
    }

    fn spill_copy(cx: &mut Asm<'_, Self>, to: u16, from: u16) {
        cx.be.e.mov_mr(Width::W64, spill_mem(to), TMP);
        cx.be.e.mov_rm(Width::W64, TMP, spill_mem(from));
    }

    fn call(cx: &mut Asm<'_, Self>, addr: usize) -> Result<(), AsmError> {
        cx.be.call_addr(addr)
    }

    fn box_to(cx: &mut Asm<'_, Self>, dst: Reg, r: IrRef) -> Result<(), AsmError> {
        box_into(cx, gpr(dst), r)
    }

    fn remat_f64_arg(cx: &mut Asm<'_, Self>, dst: Reg, arg: IrRef) -> Result<bool, AsmError> {
        let ins = cx.ir.ins(arg);
        if ins.op() != IrOp::CONV || ins.t.is_phi() || ins.t.is_guard() || cx.used(arg)
            || conv_dst(ins.op2).base() != IrType::FLT
            // The prior iteration's conversion can have a different source value.
            || (arg < cx.loopref && cx.curins > cx.loopref)
            || !has_reg(cx.reg(ins.ref1()))
        {
            return Ok(false);
        }
        let src = conv_src(ins.op2).base();
        if !matches!(src, IrType::INT | IrType::I64) {
            return Ok(false);
        }
        let reg = cx.alloc1(ins.ref1(), GPRS)?;
        int_to_fp(&mut cx.be, xmm(dst), gpr(reg), src == IrType::INT);
        Ok(true)
    }

    fn f32_arg(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        cx.be.e.cvtsd2ss_rr(xmm(dst), xmm(src));
    }

    fn c_result(cx: &mut Asm<'_, Self>, abi: RetAbi) -> Result<(), AsmError> {
        c_result(cx, abi)
    }

    fn jump(cx: &mut Asm<'_, Self>, target: usize) -> Result<(), AsmError> {
        let addr = cx.be.e.addr_of(target);
        cx.be.e.jmp(addr).map_err(asm_error)
    }

    fn loop_fixup(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        // phi_shuffle restores modified invariants. An unchanged invariant whose last
        // use precedes a cold call may not have been allocated when we recorded the site.
        cx.be.loop_live_scratch = Self::SCRATCH.minus(cx.free_set().union(cx.modset));
        let start = cx.be.e.addr();
        if let Some(inverted) = cx.be.inverted {
            cx.be.e.fix(inverted, start).map_err(asm_error)
        } else if let Some((back, _)) = cx.be.loop_slot {
            cx.be.e.fix(back, start).map_err(asm_error)
        } else {
            Ok(())
        }
    }

    fn tail_exit(cx: &mut Asm<'_, Self>, exitno: u32) -> Result<(), AsmError> {
        let exit = cx.be.stub_addr(exitno);
        cx.be.e.jmp32(exit).map_err(asm_error)
    }

    fn tail_job_end(_cx: &mut Asm<'_, Self>, _next: IrRef) -> Result<(), AsmError> {
        // The recorder ends jobs in traces on arm64 only (`record::job`).
        Err(AsmError::BadIr("job-ending tail on x86-64"))
    }

    fn tail_link(cx: &mut Asm<'_, Self>, snapno: u32, target: u64) -> Result<(), AsmError> {
        // Program order: the snapshot's values into their slots, then the jump into the
        // linked trace, which loads its slots afresh.
        if target::rel32_reaches(cx.be.e.addr(), target) {
            cx.be.e.jmp32(target).map_err(asm_error)?;
        } else {
            cx.be.e.jmp_r(TMP);
            cx.be.tmp_imm(target);
        }
        if cx.input.rebase {
            // A generator call link: the target runs in the frame the last helper pushed.
            cx.be.e.mov_rm(
                Width::W64,
                BASE,
                Mem::base(TH, Field::ThBase.offset() as i32),
            );
        }
        let values = cx.snapshot_stores(snapno)?;
        store_link_values(cx, &values, snapno)
    }

    fn tail_uprec(cx: &mut Asm<'_, Self>, snapno: u32, link: UpRecLink) -> Result<(), AsmError> {
        uprec(cx, snapno, link)
    }

    fn clear_roots(cx: &mut Asm<'_, Self>, regs: RegSet, slots: &[u16]) {
        clear_roots(&mut cx.be.e, regs, slots);
    }

    fn tail_downrec(
        cx: &mut Asm<'_, Self>,
        snapno: u32,
        link: DownRecLink,
    ) -> Result<(), AsmError> {
        downrec(cx, snapno, link)
    }

    fn defers_snapshot(cx: &Asm<'_, Self>, r: IrRef) -> bool {
        let ins = cx.ir.ins(r);
        // `x + x` (and `x - x`): the undo would be `r - r = 0`; a constant left operand of a
        // subtract is no register to undo into.
        matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV)
            && ins.ref1() != ins.ref2()
            && !(ins.op() == IrOp::SUBOV && ins.ref1().is_const())
            && cx.snapalloc
            && cx.be.island + ISLAND_ENTRY <= cx.be.island_end
    }

    fn head(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        let Some((parent, ids)) = cx.input.parent else {
            // A side trace entered after its parent exit's full restore (no head, jit.md §11
            // step B) checks its room first as well; a failure leaves through its own exit 0
            // (snapshot 0 is its start, the state is in memory).
            if let Some((top, frames)) = cx.input.room_check {
                let ids = crate::trace::ParentExit {
                    trace: cx.be.trace_id,
                    exit: 0,
                };
                head_room(cx, ids, top, frames)?;
            }
            return Ok(());
        };
        // An exit with sunk objects or wide ints first materialises and boxes them into their
        // slots (`head_unsink`, first in program order: emitted last).
        // Inlined frames stay virtual (the side trace inherits them, docs/contracts/jit.md
        // §10.5): the head writes their slots like the loop frame's, and no frame headers.
        // Inlined generator frames (a seeded side trace, §11 step C): after those, their
        // images (emitted first: the head is emitted backwards).
        if parent.stores.iter().any(|store| !store.names_sunk()) && !parent.generators.is_empty() {
            return Err(AsmError::BadIr(
                "side trace of an exit with delayed stores and generator frames",
            ));
        }
        // Program order: the unsink call (which also makes the stores naming a sunk object),
        // the other delayed stores (jit-ir.md §5.10), the slots, the generator images, and last
        // the barriers of the delayed stores' objects (their calls clobber the parent's
        // registers).
        let stores: Vec<crate::trace::StoreRecord> = parent
            .stores
            .iter()
            .filter(|store| !store.names_sunk())
            .copied()
            .collect();
        // The objects' addresses go through a register no parent location names (every
        // allocatable register may hold one of the parent's values until its last store).
        let scratch = if stores.is_empty() && parent.generators.is_empty() {
            Gpr::RBP
        } else {
            exit_scratch(parent).ok_or(AsmError::BadIr("no head scratch"))?
        };
        if !stores.is_empty() {
            store_barriers(cx, &stores, scratch)?;
        }
        if !parent.generators.is_empty() {
            generator_head(cx, &parent.generators, scratch)?;
        }
        for entry in &parent.entries {
            parent_store(cx, entry)?;
        }
        // A side trace that inherits the exit's sunk objects (jit-ir.md §5.11) loads the
        // values they are made of from the inherit slots above the exit's top and makes them
        // itself (and the stores naming them): no unsink call.
        let inherits = cx.ir.inherits;
        if inherits {
            for entry in &crate::ir::inherit::inherit_entries(parent) {
                parent_store(cx, entry)?;
            }
        }
        for store in stores.iter().rev() {
            delayed_store(cx, store, scratch)?;
        }
        // The slots it writes above the loop frame lie below the high-water mark plus the
        // margin each collection clears (`trace::HEAD_MARGIN_MAX`); a head that writes further
        // raises the mark first (after the unsink call, which may collect).
        let written = parent.head_extent(inherits);
        if crate::trace::ExitSnapshot::head_raises(written) {
            let high_water = Mem::base(TH, Field::ThHighWater.offset() as i32);
            let raised = cx.be.e.addr();
            cx.be.e.mov_mr(Width::W64, high_water, TMP);
            cx.be.e.jcc(Cond::Be, raised).map_err(asm_error)?;
            cx.be.e.alu_rm(Alu::Cmp, Width::W64, TMP, high_water);
            cx.be
                .e
                .lea(Width::W64, TMP, Mem::base(BASE, slots_disp(written)?));
        }
        if parent.unsinks() && !inherits {
            head_unsink(cx, ids)?;
        }
        if let Some((top, frames)) = cx.input.room_check {
            head_room(cx, ids, top, frames)?;
        }
        Ok(())
    }
}

/// The very start of a side trace's head that needs more value-stack room or frames than
/// every way into its parent guarantees (`Input::room_check`, jit.md §14 "Room"; emitted
/// backwards): in program order `BASE + 8*top <= th.stack_end` and `th.depth + frames <=
/// th.recursion_limit` through `r11`, else the parent exit `ids` through
/// `x2_jit_unsink_handler` with [`crate::exit::HEAD_ROOM`] set in the exit number (it
/// restores the parent's snapshot and leaves; nothing was written yet).
fn head_room(
    cx: &mut Cx<'_, '_>,
    ids: crate::trace::ParentExit,
    top: u32,
    frames: u32,
) -> Result<(), AsmError> {
    let handler = crate::entry::unsink_handler_address() as u64;
    let trace = i32::try_from(ids.trace).map_err(|_| AsmError::BadIr("trace id"))?;
    let exit = (ids.exit | crate::exit::HEAD_ROOM).cast_signed();
    let frames = i32::try_from(frames).map_err(|_| AsmError::BadIr("too many frames"))?;
    let extent = slots_disp(top)?;
    let stack_end = Mem::base(TH, Field::ThStackEnd.offset() as i32);
    let limit = Mem::base(TH, TH_LIMIT);
    let th_depth = Mem::base(TH, Field::ThDepth.offset() as i32);
    let e = &mut cx.be.e;
    let fits = e.addr();
    // The failure: the parent exit (the call does not return).
    e.call_r(TMP);
    e.load_imm(TMP, handler, true);
    e.push_i32(trace);
    e.push_i32(exit);
    let fail = e.addr();
    e.jcc(Cond::Be, fits).map_err(asm_error)?;
    e.alu_rm(Alu::Cmp, Width::W32, TMP, limit);
    e.alu_ri(Alu::Add, Width::W32, TMP, frames);
    e.mov_rm(Width::W32, TMP, th_depth);
    e.jcc(Cond::A, fail).map_err(asm_error)?;
    e.alu_rm(Alu::Cmp, Width::W64, TMP, stack_end);
    e.lea(Width::W64, TMP, Mem::base(BASE, extent));
    Ok(())
}

/// The start of a side trace's head whose parent exit `ids` has sunk objects or wide ints
/// (`ExitSnapshot::unsinks`; emitted
/// backwards; docs/contracts/jit.md §10.4): the exit number and the trace id pushed, then a
/// call of `x2_jit_unsink_handler` (through `r11`), which saves every register into an
/// `ExitState`, materialises the objects into their slots (a GC point: the parent's values
/// are in that state on the native stack, and no slot is written before the objects exist),
/// restores every register and pops the two words, or leaves the trace through the parent
/// exit when an allocation fails. Runs before the head reads any parent register but `r11`.
fn head_unsink(cx: &mut Cx<'_, '_>, ids: crate::trace::ParentExit) -> Result<(), AsmError> {
    let handler = crate::entry::unsink_handler_address() as u64;
    let trace = i32::try_from(ids.trace).map_err(|_| AsmError::BadIr("trace id"))?;
    let exit = i32::try_from(ids.exit).map_err(|_| AsmError::BadIr("exit number"))?;
    let e = &mut cx.be.e;
    e.call_r(TMP);
    e.load_imm(TMP, handler, true);
    e.push_i32(trace);
    e.push_i32(exit);
    Ok(())
}

/// The end of an up-recursion link (jit-ir.md §7.7, LuaJIT `LJ_TRLINK_UPREC`), in program
/// order: room for another pass from the innermost frame of snapshot `snapno` (else its exit),
/// its values and frame headers into memory, `th.depth` and the high-water mark, `BASE` moved
/// to that frame, then the branch to the trace's own start (patched by [`assemble_into`]).
fn uprec(cx: &mut Cx<'_, '_>, snapno: u32, link: UpRecLink) -> Result<(), AsmError> {
    let (values, frames) = cx.snapshot_frames(snapno)?;
    let innermost = *frames
        .last()
        .ok_or(AsmError::BadIr("up-recursion link without a frame"))?;
    let top = cx
        .ir
        .snaps()
        .get(snapno as usize)
        .map(|snap| u64::from(snap.topslot))
        .ok_or(AsmError::BadIr("link without its snapshot"))?;
    // The mark covers every frame the link writes up to its top, as a frame push does: the
    // linked trace writes any slot of its frame without raising it.
    let top = top.max(u64::from(crate::trace::frames_top(&frames)));
    let disp =
        |slots: u64| i32::try_from(8 * slots).map_err(|_| AsmError::BadIr("frame out of range"));
    let shift = disp(u64::from(innermost.base_slot))?;
    let depth = i32::try_from(frames.len()).map_err(|_| AsmError::BadIr("too many frames"))?;
    // BASE moves to the new frame; then the branch to the trace's start.
    match link.target {
        // A call link: the callee's entry trace (docs/contracts/jit.md §14.1).
        Some(target) => jump_to(cx, target)?,
        None => cx.be.self_link = Some(cx.be.e.jmp32_fixup()),
    }
    cx.be.e.lea(Width::W64, BASE, Mem::base(BASE, shift));
    // th.high_water = max(th.high_water, BASE + 8 * top), like `exit::restore`.
    let high_water = Mem::base(TH, Field::ThHighWater.offset() as i32);
    let raised = cx.be.e.addr();
    cx.be.e.mov_mr(Width::W64, high_water, TMP);
    cx.be.e.jcc(Cond::Be, raised).map_err(asm_error)?;
    cx.be.e.alu_rm(Alu::Cmp, Width::W64, TMP, high_water);
    cx.be.e.lea(Width::W64, TMP, Mem::base(BASE, disp(top)?));
    // th.depth += the frames.
    let th_depth = Mem::base(TH, Field::ThDepth.offset() as i32);
    cx.be.e.alu_mi(Alu::Add, Width::W32, th_depth, depth);
    // The frames' header words.
    frame_headers(&mut cx.be.e, &frames, cx.input.code_addr)?;
    // The values, before anything is committed: a wide int beyond the immediates leaves
    // through the snapshot (`store_link_values`), as the room checks do.
    store_link_values(cx, &values, snapno)?;
    let exit = cx.be.stub_addr(snapno);
    if !link.check {
        // The trace's head checked this room from the same BASE (`UpRecLink::check`).
        return Ok(());
    }
    // Room for another pass from the new frame: the recursion depth and the stack (unsigned;
    // a failure leaves through the snapshot, and the interpreter makes the call and raises).
    cx.be.e.jcc32(Cond::A, exit).map_err(asm_error)?;
    let limit = Mem::base(TH, TH_LIMIT);
    cx.be.e.alu_rm(Alu::Cmp, Width::W32, TMP, limit);
    let frames_after = i32::try_from(i64::from(depth) + i64::from(link.frames))
        .map_err(|_| AsmError::BadIr("too many frames"))?;
    cx.be.e.alu_ri(Alu::Add, Width::W32, TMP, frames_after);
    cx.be.e.mov_rm(Width::W32, TMP, th_depth);
    cx.be.e.jcc32(Cond::A, exit).map_err(asm_error)?;
    let stack_end = Mem::base(TH, Field::ThStackEnd.offset() as i32);
    cx.be.e.alu_rm(Alu::Cmp, Width::W64, TMP, stack_end);
    let extent = i64::from(shift) + 8 * i64::from(link.extent);
    let extent = i32::try_from(extent).map_err(|_| AsmError::BadIr("frame out of range"))?;
    cx.be.e.lea(Width::W64, TMP, Mem::base(BASE, extent));
    Ok(())
}

/// A jump to `target` (emitted backwards): `jmp rel32`, or `mov r11, target; jmp r11` out of
/// range.
fn jump_to(cx: &mut Cx<'_, '_>, target: u64) -> Result<(), AsmError> {
    if target::rel32_reaches(cx.be.e.addr(), target) {
        cx.be.e.jmp32(target).map_err(asm_error)
    } else {
        cx.be.e.jmp_r(TMP);
        cx.be.tmp_imm(target);
        Ok(())
    }
}

/// Pops the returning frame, then exits through the caller-relative snapshot or writes it
/// and jumps to the caller's trace (docs/contracts/jit.md §14.1).
fn downrec(cx: &mut Cx<'_, '_>, snapno: u32, link: DownRecLink) -> Result<(), AsmError> {
    if link.exit {
        let exit = cx.be.stub_addr(snapno);
        cx.be.e.jmp32(exit).map_err(asm_error)?;
    } else {
        downrec_jump(cx, snapno, link)?;
    }
    let th_depth = Mem::base(TH, Field::ThDepth.offset() as i32);
    cx.be.e.alu_mi(Alu::Sub, Width::W32, th_depth, 1);
    let down =
        i32::try_from(8 * i64::from(link.k)).map_err(|_| AsmError::BadIr("frame out of range"))?;
    cx.be.e.lea(Width::W64, BASE, Mem::base(BASE, -down));
    Ok(())
}

/// Checks room from the caller's base, writes its snapshot, and jumps to its trace.
fn downrec_jump(cx: &mut Cx<'_, '_>, snapno: u32, link: DownRecLink) -> Result<(), AsmError> {
    let top = cx
        .ir
        .snaps()
        .get(snapno as usize)
        .map(|snap| u64::from(snap.topslot))
        .ok_or(AsmError::BadIr("link without its snapshot"))?;
    let disp =
        |slots: u64| i32::try_from(8 * slots).map_err(|_| AsmError::BadIr("frame out of range"));
    if link.target == 0 {
        // Self down-recursion: the trace's own start, patched by `assemble_into`.
        cx.be.self_link = Some(cx.be.e.jmp32_fixup());
    } else {
        jump_to(cx, link.target)?;
    }
    // The high-water mark already covers the returning frame's base.
    if top > u64::from(link.k) {
        let high_water = Mem::base(TH, Field::ThHighWater.offset() as i32);
        let raised = cx.be.e.addr();
        cx.be.e.mov_mr(Width::W64, high_water, TMP);
        cx.be.e.jcc(Cond::Be, raised).map_err(asm_error)?;
        cx.be.e.alu_rm(Alu::Cmp, Width::W64, TMP, high_water);
        cx.be.e.lea(Width::W64, TMP, Mem::base(BASE, disp(top)?));
    }
    // The values (caller-relative): a wide int beyond the immediates leaves through the
    // snapshot (`store_link_values`), whose exit restores against the caller's base as the
    // room check's does.
    let values = cx.snapshot_stores(snapno)?;
    store_link_values(cx, &values, snapno)?;
    let exit = cx.be.stub_addr(snapno);
    // Room for the target from the caller's base.
    if let Some(extent) = link.unchecked_extent() {
        cx.be.e.jcc32(Cond::A, exit).map_err(asm_error)?;
        let stack_end = Mem::base(TH, Field::ThStackEnd.offset() as i32);
        cx.be.e.alu_rm(Alu::Cmp, Width::W64, TMP, stack_end);
        cx.be
            .e
            .lea(Width::W64, TMP, Mem::base(BASE, disp(u64::from(extent))?));
    }
    Ok(())
}

/// Stores the values of a link's last snapshot `snapno` into their slots (emitted backwards).
///
/// A wide (`i64`) value in the immediate range is stored as an int; beyond it the link
/// leaves through that snapshot's exit, which boxes it as a big int (jit-ir.md §2.1). In
/// program order every range check comes before the first store: the exit reads the
/// snapshot's values where the allocator has them at the snapshot, and the stores reload
/// spilled values into registers whose value was stored already.
fn store_link_values(
    cx: &mut Cx<'_, '_>,
    values: &[(u32, IrRef)],
    snapno: u32,
) -> Result<(), AsmError> {
    for &(slot, value) in values {
        let slot = u16::try_from(slot).map_err(|_| AsmError::BadIr("slot out of range"))?;
        store_link_value(cx, slot_mem(slot), value)?;
    }
    let exit = cx.be.stub_addr(snapno);
    for &(_, value) in values {
        link_wide_check(cx, value, exit)?;
    }
    Ok(())
}

/// [`store_value`] for a link's last snapshot (emitted backwards): a wide (`i64`) value is
/// stored as the int it is ([`link_wide_check`] left otherwise). Uses `r11`.
fn store_link_value(cx: &mut Cx<'_, '_>, mem: Mem, value: IrRef) -> Result<(), AsmError> {
    if cx.ir.ty(value).base() != IrType::I64 {
        return store_value(cx, mem, value);
    }
    if let Some(raw) = konst(cx.ir, value) {
        // (Beyond the immediates the check is a jump: nothing to store.)
        if let Some(boxed) = abi::Value::int(raw.cast_signed()) {
            store_const(&mut cx.be.e, mem, boxed.to_bits());
        }
        return Ok(());
    }
    let src = gpr(cx.alloc1(value, GPRS)?);
    // Program order: `r11 = v << 17` boxed as an int; the store.
    let e = &mut cx.be.e;
    e.mov_mr(Width::W64, mem, TMP);
    e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
    e.alu_ri(Alu::Add, Width::W64, TMP, TAG17_INT);
    e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
    e.mov_rr(Width::W64, TMP, src);
    Ok(())
}

/// The range check of a link's wide (`i64`) value (emitted backwards): beyond the immediate
/// ints the link leaves through `exit`. Other values need none. Uses `r11`.
fn link_wide_check(cx: &mut Cx<'_, '_>, value: IrRef, exit: u64) -> Result<(), AsmError> {
    if cx.ir.ty(value).base() != IrType::I64 {
        return Ok(());
    }
    if let Some(raw) = konst(cx.ir, value) {
        return match abi::Value::int(raw.cast_signed()) {
            Some(_) => Ok(()),
            None => cx.be.e.jmp32(exit).map_err(asm_error),
        };
    }
    let src = gpr(cx.alloc1(value, GPRS)?);
    // Program order: `r11 = (v << 17) >> 17`, exit unless it is `v`.
    let e = &mut cx.be.e;
    e.jcc32(Cond::Ne, exit).map_err(asm_error)?;
    e.alu_rr(Alu::Cmp, Width::W64, TMP, src);
    e.shift_ri(Shift::Sar, Width::W64, TMP, 17);
    e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
    e.mov_rr(Width::W64, TMP, src);
    Ok(())
}

/// Stores the 64-bit constant `bits` at `mem` (emitted backwards; uses `r11` when the
/// constant is not a sign-extended 32-bit immediate).
fn store_const(e: &mut Emitter<'_>, mem: Mem, bits: u64) {
    if let Some(k) = imm32(bits) {
        e.mov_mi(Width::W64, mem, k);
    } else {
        e.mov_mr(Width::W64, mem, TMP);
        e.load_imm(TMP, bits, true);
    }
}

/// The displacement of `slots` value slots.
fn slots_disp(slots: u32) -> Result<i32, AsmError> {
    i32::try_from(8 * u64::from(slots)).map_err(|_| AsmError::BadIr("frame out of range"))
}

/// Emits (backwards) the four header words of each inlined frame of `frames` (outermost
/// first) relative to BASE, as `exit::restore` writes them: constants but each caller's
/// base (the root frame's is BASE; `code_addr` is word 0 of its code). Uses `r11`.
fn frame_headers(
    e: &mut Emitter<'_>,
    frames: &[crate::trace::FrameRecord],
    code_addr: u64,
) -> Result<(), AsmError> {
    if frames.iter().any(crate::trace::FrameRecord::eager) {
        return Err(AsmError::BadIr("machine-code frames over an inline async body"));
    }
    let mut caller_slot = 0;
    let mut caller_code: Option<Gc<Code>> = None;
    for frame in frames {
        let ret_pc = match caller_code {
            Some(code) => code.at(frame.ret_pc),
            None => core::ptr::with_exposed_provenance(
                code_addr.wrapping_add(4 * u64::from(frame.ret_pc)) as usize,
            ),
        };
        // An inlined `__init__` returns through a continuation frame (jit-ir.md §5.7).
        let (kind, flags) = if frame.flags & FRAME_CONT != 0 {
            (FrameKind::Cont, frame.flags & !FRAME_CONT)
        } else {
            (FrameKind::Py, frame.flags)
        };
        let info = FrameInfo::new(frame.ret_dst, flags, u32::from(frame.nargs));
        let words = [
            (abi::INFO_SLOT, info.to_value().to_bits()),
            (
                abi::RET_SLOT,
                FrameRet::new(ret_pc, kind).to_value().to_bits(),
            ),
        ];
        let header = |offset: isize| {
            let slot = i64::from(frame.base_slot) + offset as i64;
            u32::try_from(slot)
                .map_err(|_| AsmError::BadIr("frame header below the trace's BASE"))
                .and_then(slots_disp)
                .map(|at| Mem::base(BASE, at))
        };
        for (offset, bits) in words {
            store_const(e, header(offset)?, bits);
        }
        if let Some(function) = frame.function.constant() {
            store_const(e, header(abi::FUNC_SLOT)?, function.to_bits());
        }
        if caller_slot == 0 {
            e.mov_mr(Width::W64, header(abi::CALLER_BASE_SLOT)?, BASE);
        } else {
            e.mov_mr(Width::W64, header(abi::CALLER_BASE_SLOT)?, TMP);
            e.lea(Width::W64, TMP, Mem::base(BASE, slots_disp(caller_slot)?));
        }
        caller_slot = frame.base_slot;
        caller_code = frame.function.code();
    }
    Ok(())
}

/// Spill slot `slot`.
fn spill_mem(slot: u16) -> Mem {
    Mem::base(SP, SPILL_BYTES * i32::from(slot))
}

// ── operands ────────────────────────────────────────────────────────────────────────

/// A source operand of a two-operand instruction.
#[derive(Clone, Copy, Debug)]
enum Src {
    /// A register.
    Reg(Reg),
    /// A fused load or a spill slot.
    Mem(Mem),
    /// A sign-extended 32-bit immediate.
    Imm(i32),
}

/// The destination register of `r` when its result is used.
fn dest_if_used(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<Option<Reg>, AsmError> {
    if cx.used(r) {
        let class = cx.class(r);
        Ok(Some(cx.dest(r, class)?))
    } else {
        Ok(None)
    }
}

/// The memory operand and width of an unchecked, nonvolatile load whose register contents
/// are the raw bytes, zero-extended if narrow, with no conflicting write in between.
fn fusable_load(
    cx: &mut Cx<'_, '_>,
    r: IrRef,
    fp: bool,
    allow: RegSet,
    width_ok: impl FnOnce(u32) -> bool,
) -> Result<Option<(Mem, u32)>, AsmError> {
    if r.is_const() || r <= cx.fuseref || has_reg(cx.reg(r)) || cx.spill(r) != 0 {
        return Ok(None);
    }
    let ins = cx.ir.ins(r);
    if ins.t.is_guard() || ins.t.is_phi() {
        return Ok(None);
    }
    if !fp && ins.op() == IrOp::CONV && conv_dst(ins.op2).base() == IrType::I64
        && matches!(conv_src(ins.op2).base(), IrType::U32 | IrType::U16 | IrType::U8)
    {
        return fusable_load(cx, ins.ref1(), false, allow, width_ok);
    }
    let base = ins.t.base();
    let word = if fp {
        base == IrType::FLT
    } else {
        matches!(base, IrType::VAL | IrType::I64 | IrType::PTR)
    };
    let mut field = None;
    let width = match ins.op() {
        IrOp::SLOAD if !fp || ins.op2 & SLOAD_TYPECHECK == 0 => 8,
        IrOp::FLOAD => {
            let f = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
            if matches!(f, Field::ThPoll | Field::HdrGc) {
                return Ok(None);
            }
            field = Some(f);
            match f.kind() {
                FieldKind::Val => 8,
                FieldKind::U64 | FieldKind::Ptr if !fp => 8,
                FieldKind::U32 | FieldKind::U16 | FieldKind::U8 if !fp => f.kind().width(),
                _ => return Ok(None),
            }
        }
        IrOp::ALOAD | IrOp::ILOAD => 8,
        // Raw doubles must pass NaN canonicalization, even if not guarded.
        IrOp::XLOAD if ins.op2 & XLOAD_VOLATILE == 0 && (!fp || ins.op2 & XLOAD_VALUE != 0) => {
            1_u32 << (ins.op2 & XLOAD_WIDTH)
        }
        _ => return Ok(None),
    };
    let plain = if width == 8 {
        word
    } else {
        matches!(base, IrType::I64 | IrType::U32 | IrType::U16 | IrType::U8)
    };
    if !plain || !width_ok(width) || !cx.no_conflict(r) {
        return Ok(None);
    }
    let mem = if let Some(field) = field {
        let obj = cx.alloc1(ins.ref1(), allow)?;
        Mem::base(gpr(obj), field.offset() as i32)
    } else if ins.op() == IrOp::SLOAD {
        slot_mem(ins.op1)
    } else {
        mem_operand(cx, ins.ref1(), allow)?
    };
    Ok(Some((mem, width)))
}

/// The source operand `r` of a GPR instruction: an immediate (`imm`), a spill slot or fused
/// load (its address registers also from `allow`), else a register of `allow`.
fn gpr_src(cx: &mut Cx<'_, '_>, r: IrRef, allow: RegSet, imm: bool) -> Result<Src, AsmError> {
    if imm && let Some(k) = konst(cx.ir, r).and_then(imm32) {
        return Ok(Src::Imm(k));
    }
    if !r.is_const() && !has_reg(cx.reg(r)) && cx.spill(r) != 0 {
        return Ok(Src::Mem(spill_mem(cx.spill(r))));
    }
    if let Some((mem, _)) = fusable_load(cx, r, false, allow, |width| width == 8)? {
        return Ok(Src::Mem(mem));
    }
    Ok(Src::Reg(cx.alloc1(r, allow)?))
}

enum FpSrc {
    Reg(Xmm),
    Mem(Mem),
    // Resolve the displacement only once the instruction end is known (after any guards).
    Literal(u64),
}

impl FpSrc {
    fn at(self, e: &Emitter<'_>) -> Result<RegMem<Xmm>, AsmError> {
        Ok(match self {
            Self::Reg(reg) => RegMem::Reg(reg),
            Self::Mem(mem) => RegMem::Mem(mem),
            Self::Literal(addr) => RegMem::Mem(e.rip(addr).ok_or(AsmError::BranchRange)?),
        })
    }
}

/// The source operand of a scalar FP instruction, including RIP-relative constants.
fn fpr_src(cx: &mut Cx<'_, '_>, r: IrRef, allow: RegSet) -> Result<FpSrc, AsmError> {
    if !has_reg(cx.reg(r)) {
        if let Some(addr) = cx.be.fp_literal(r) {
            return Ok(FpSrc::Literal(addr));
        }
        if !r.is_const() && cx.spill(r) != 0 {
            return Ok(FpSrc::Mem(spill_mem(cx.spill(r))));
        }
    }
    if let Some((mem, _)) = fusable_load(cx, r, true, GPRS, |width| width == 8)? {
        return Ok(FpSrc::Mem(mem));
    }
    Ok(FpSrc::Reg(xmm(cx.alloc1(r, allow)?)))
}

/// `op dst, src` for the ALU group.
const fn alu(cx: &mut Cx<'_, '_>, op: Alu, dst: Gpr, src: Src) {
    match src {
        Src::Reg(reg) => cx.be.e.alu_rr(op, Width::W64, dst, gpr(reg)),
        Src::Mem(mem) => cx.be.e.alu_rm(op, Width::W64, dst, mem),
        Src::Imm(k) => cx.be.e.alu_ri(op, Width::W64, dst, k),
    }
}

/// `opsd dst, src` for SSE arithmetic.
const fn sse(e: &mut Emitter<'_>, op: SseOp, dst: Xmm, src: RegMem<Xmm>) {
    match src {
        RegMem::Reg(reg) => e.sse_rr(op, dst, reg),
        RegMem::Mem(mem) => e.sse_rm(op, dst, mem),
    }
}

/// Append literals before emitting the handler and exit stubs, so none lies on a code path.
fn fp_pool(cx: &mut Cx<'_, '_>) {
    fn put(e: &mut Emitter<'_>, bytes: &[u8]) -> u64 {
        let padding = (e.addr().wrapping_sub(bytes.len() as u64) as usize) & (bytes.len() - 1);
        e.data(&[0; 15][..padding]);
        e.data(bytes);
        e.addr()
    }

    let mut masks = [false; 2];
    for r in cx.ir.inst_refs() {
        let ins = cx.ir.ins(r);
        if ins.t.is_fp() {
            match ins.op() {
                IrOp::NEG => masks[0] = true,
                IrOp::ABS => masks[1] = true,
                _ => {}
            }
        }
    }
    let e = &mut cx.be.e;
    let end = e.pos();
    for (i, mask) in [SIGN_BIT, !SIGN_BIT].into_iter().enumerate() {
        if masks[i] {
            // The prior MOVQ mask cleared its high lane.
            cx.be.fp_masks[i] = Some(put(e, &u128::from(mask).to_le_bytes()));
        }
    }
    for k in cx.ir.iter_consts().filter(|&k| cx.ir.op(k) == IrOp::KFLT) {
        let addr = put(e, &cx.ir.payload(k).to_le_bytes());
        cx.be.fp_literals.push((k, addr));
    }
    cx.be.fp_literals.reverse();
    if e.pos() != end {
        cx.data = Some(e.pos());
    }
}

/// Swaps the operands of a commutative instruction when that saves a move: a constant goes
/// right, and so does an operand that stays live while the other dies here (LuaJIT
/// `asm_swapops`), or one that is not on a loop-carried chain while the other is
/// ([`Asm::carried`](crate::asm::Asm::carried)): the destination then continues the chain
/// in its PHI's register instead of a move at the back edge.
fn swap_ops(cx: &Cx<'_, '_>, a: IrRef, b: IrRef) -> bool {
    if b.is_const() {
        return false;
    }
    if a.is_const() {
        return true;
    }
    let (left, right) = (has_reg(cx.reg(a)), has_reg(cx.reg(b)));
    (left && !right) || (!left && !right && a != b && cx.carried(b) && !cx.carried(a))
}

// ── values ──────────────────────────────────────────────────────────────────────────

/// What boxing `r` reads: its constant bits, or its register.
#[derive(Clone, Copy, Debug)]
enum Boxed {
    /// The `Value` bits of a constant (or a constant-only type).
    Bits(u64),
    /// The register holding `r`.
    Reg(Reg),
}

/// Allocates what boxing `r` reads (before any code that must not be separated from the
/// boxing is emitted: an allocation may emit reloads, and FP reloads use `r11`).
fn box_alloc(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<Boxed, AsmError> {
    let t = cx.ir.ty(r).base();
    if r.is_const() {
        let bits = cx
            .ir
            .const_bits(r)
            .ok_or(AsmError::BadIr("boxing a raw constant"))?;
        return Ok(Boxed::Bits(bits));
    }
    if t.is_prim() {
        let bits = box_bits(t, 0).ok_or(AsmError::BadIr("boxing a raw value"))?;
        return Ok(Boxed::Bits(bits));
    }
    let class = if t == IrType::FLT { FPRS } else { GPRS };
    Ok(Boxed::Reg(cx.alloc1(r, class)?))
}

/// Puts the `Value` bits of `r` into `dst` (boxing by its IR type, jit-ir.md §2).
fn box_into(cx: &mut Cx<'_, '_>, dst: Gpr, r: IrRef) -> Result<(), AsmError> {
    let boxed = box_alloc(cx, r)?;
    box_emit(cx, dst, r, boxed)
}

/// Emits the boxing of `r` (allocated as `boxed`) into `dst`.
fn box_emit(cx: &mut Cx<'_, '_>, dst: Gpr, r: IrRef, boxed: Boxed) -> Result<(), AsmError> {
    let t = cx.ir.ty(r).base();
    let src = match boxed {
        Boxed::Bits(bits) => {
            cx.be.e.load_imm(dst, bits, true);
            return Ok(());
        }
        Boxed::Reg(reg) if t == IrType::FLT => {
            if cx.boxes_payload(r) {
                // `Value::from_f64`: a NaN becomes the canonical quiet NaN with its sign
                // (jit-ir.md §2). Program order: `movq`, `ucomisd`, `jnp`, the fix-up.
                let e = &mut cx.be.e;
                let done = e.addr();
                canonical_nan_word(e, dst);
                e.jcc(Cond::Np, done).map_err(asm_error)?;
                e.ucomisd_rr(xmm(reg), xmm(reg));
            }
            cx.be.e.movq_rx(dst, xmm(reg));
            return Ok(());
        }
        Boxed::Reg(reg) => gpr(reg),
    };
    match t {
        IrType::VAL => {}
        IrType::INT => {
            // The low 17 bits of a shifted int are clear: `+` is `|` and `lea` needs no move.
            cx.be.e.shift_ri(Shift::Ror, Width::W64, dst, 17);
            cx.be.e.lea(Width::W64, dst, Mem::base(src, TAG17_INT));
            return Ok(());
        }
        _ if t == IrType::BOOL || t.is_heap() => {
            let tag = tag17(t).ok_or(AsmError::BadIr("boxing a raw value"))?;
            cx.be.e.shift_ri(Shift::Ror, Width::W64, dst, 17);
            cx.be.e.alu_ri(Alu::Or, Width::W64, dst, tag);
            cx.be.e.shift_ri(Shift::Shl, Width::W64, dst, 17);
        }
        _ => return Err(AsmError::BadIr("boxing a raw value")),
    }
    if src != dst {
        cx.be.e.mov_rr(Width::W64, dst, src);
    }
    Ok(())
}

/// The tag check of `Value` bits in `src` for type `t` (`ints`: a bool is accepted as int):
/// exits when it fails. Clobbers `r11` (which `src` may be).
fn tag_check(cx: &mut Cx<'_, '_>, t: IrType, src: Gpr, ints: bool) -> Result<(), AsmError> {
    match t {
        IrType::FLT => {
            guard(cx, Cond::Ae)?;
            cx.be.e.alu_ri(Alu::Cmp, Width::W64, TMP, TAG17_INT);
        }
        IrType::INT if ints => {
            guard(cx, Cond::A)?;
            cx.be.e.alu_ri(Alu::Cmp, Width::W64, TMP, 1);
            cx.be.e.alu_ri(Alu::Sub, Width::W64, TMP, TAG17_INT);
        }
        _ => {
            let tag = tag17(t).ok_or(AsmError::BadIr("unboxing to a raw type"))?;
            guard(cx, Cond::Ne)?;
            cx.be.e.alu_ri(Alu::Cmp, Width::W64, TMP, tag);
        }
    }
    cx.be.e.shift_ri(Shift::Shr, Width::W64, TMP, 47);
    if src != TMP {
        cx.be.e.mov_rr(Width::W64, TMP, src);
    }
    Ok(())
}

/// Turns the `Value` bits in `src` into the register contents of type `t` in `dst`.
fn unbox_value(cx: &mut Cx<'_, '_>, t: IrType, src: Gpr, dst: Reg) -> Result<(), AsmError> {
    if t == IrType::FLT {
        cx.be.e.movq_xr(xmm(dst), src);
        return Ok(());
    }
    let d = gpr(dst);
    match t {
        IrType::INT => cx.be.e.shift_ri(Shift::Shl, Width::W64, d, 17),
        IrType::BOOL => cx.be.e.alu_ri(Alu::And, Width::W64, d, 1),
        _ if t.is_heap() => {
            cx.be.e.shift_ri(Shift::Shr, Width::W64, d, 17);
            cx.be.e.shift_ri(Shift::Shl, Width::W64, d, 17);
        }
        _ => return Err(AsmError::BadIr("unboxing to a raw type")),
    }
    if src != d {
        cx.be.e.mov_rr(Width::W64, d, src);
    }
    Ok(())
}

/// Unboxes the `Value` bits in `src` to type `t` into `dst` (jit-ir.md §2), checking the tag
/// first when `checked`. `src` may be `r11`, `dst` or another register.
fn unbox(
    cx: &mut Cx<'_, '_>,
    t: IrType,
    src: Gpr,
    dst: Option<Reg>,
    checked: bool,
    ints: bool,
) -> Result<(), AsmError> {
    let t = t.base();
    match t {
        IrType::VAL => {
            if let Some(dst) = dst
                && gpr(dst) != src
            {
                cx.be.e.mov_rr(Width::W64, gpr(dst), src);
            }
            return Ok(());
        }
        IrType::NONE | IrType::FALSE | IrType::TRUE => {
            if checked {
                let bits = box_bits(t, 0).unwrap_or(0);
                guard(cx, Cond::Ne)?;
                if src == TMP {
                    return Err(AsmError::BadIr("constant check of a scratch value"));
                }
                cx.be.e.alu_rr(Alu::Cmp, Width::W64, src, TMP);
                cx.be.tmp_imm(bits);
            }
            return Ok(());
        }
        _ => {}
    }
    // Program order: the check reads `src` before an in-place unbox destroys it, unless the
    // bits are in r11, which the check itself destroys.
    if src == TMP {
        if checked {
            tag_check(cx, t, src, ints)?;
        }
        if let Some(dst) = dst {
            unbox_value(cx, t, src, dst)?;
        }
    } else {
        if let Some(dst) = dst {
            unbox_value(cx, t, src, dst)?;
        }
        if checked {
            tag_check(cx, t, src, ints)?;
        }
    }
    Ok(())
}

// ── arithmetic ──────────────────────────────────────────────────────────────────────

/// `add`/`sub` of ints (guarded: overflow exits), i64 and pointers (LuaJIT `asm_intarith`).
fn int_arith(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let sub = matches!(ins.op(), IrOp::SUB | IrOp::SUBOV);
    let checked = ins.t.is_guard();
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if !sub && swap_ops(cx, a, b) {
        core::mem::swap(&mut a, &mut b);
    }
    let dst = cx.dest(r, GPRS)?;
    if checked && X64::defers_snapshot(cx, r) {
        return int_arith_undoable(cx, sub, dst, a, b);
    }
    // `lea dst, [a + k]` keeps `a` without a move when no overflow check is needed.
    if !checked
        && !cx.be.reuse_zero_flags
        && let Some(k) = konst(cx.ir, b).and_then(|k| imm32(if sub { k.wrapping_neg() } else { k }))
        && has_reg(cx.reg(a))
        && cx.reg(a) != dst
    {
        let left = cx.alloc1(a, GPRS)?;
        cx.be.e.lea(Width::W64, gpr(dst), Mem::base(gpr(left), k));
        return Ok(());
    }
    // `lea dst, [a + b]` keeps both operands without a move when no overflow check is needed
    // (`mov` + `add` stays where the overflow flag is: `lea` sets no flags).
    if !checked
        && !cx.be.reuse_zero_flags
        && !sub
        && has_reg(cx.reg(a))
        && has_reg(cx.reg(b))
        && cx.reg(a) != dst
        && cx.reg(b) != dst
    {
        let left = cx.alloc1(a, GPRS)?;
        let right = cx.alloc1(b, GPRS.without(left))?;
        let sum = Mem::indexed(gpr(left), gpr(right), Scale::S1, 0)
            .ok_or(AsmError::BadIr("rsp as an index"))?;
        cx.be.e.lea(Width::W64, gpr(dst), sum);
        return Ok(());
    }
    let right = gpr_src(cx, b, GPRS.without(dst), true)?;
    if checked {
        guard(cx, Cond::O)?;
    }
    alu(cx, if sub { Alu::Sub } else { Alu::Add }, gpr(dst), right);
    cx.be.reuse_zero_flags = false;
    cx.left(dst, a)
}

/// An overflow-checked `dst = a ± b` whose snapshot is still unallocated
/// ([`Backend::defers_snapshot`]): the operands get their registers first (`a` hinted to
/// `dst`), then the snapshot, kept out of them. When `a` shares `dst` (a loop-carried value
/// updated in place, `i += 1`), the overflow exit goes through an undo island entry that
/// recovers `a` before the stub, instead of keeping a copy of `a` in another register.
fn int_arith_undoable(
    cx: &mut Cx<'_, '_>,
    sub: bool,
    dst: Reg,
    a: IrRef,
    b: IrRef,
) -> Result<(), AsmError> {
    let k = konst(cx.ir, b).and_then(imm32);
    let right = match k {
        Some(_) => None,
        None => Some(cx.alloc1(b, GPRS.without(dst))?),
    };
    let allow = right.map_or(GPRS, |right| GPRS.without(right));
    let left = hint_alloc(cx, a, dst, allow)?;
    let keep = right.map_or(RegSet::EMPTY, RegSet::single);
    cx.excluded = keep.with(dst).with(left);
    let prepared = cx.snap_prep();
    cx.excluded = RegSet::EMPTY;
    prepared?;
    let mut exit = cx.be.stub_addr(cx.snapno);
    if left == dst {
        exit = island_entry(cx, sub, dst, right, k.unwrap_or(0), exit)?;
    }
    guard_to(cx, Cond::O, exit)?;
    let op = if sub { Alu::Sub } else { Alu::Add };
    match right {
        Some(right) => cx.be.e.alu_rr(op, Width::W64, gpr(dst), gpr(right)),
        None => cx.be.e.alu_ri(op, Width::W64, gpr(dst), k.unwrap_or(0)),
    }
    cx.weak = cx.weak.without(left);
    if left != dst {
        cx.be.e.mov_rr(Width::W64, gpr(dst), gpr(left));
    }
    Ok(())
}

/// Fills the next undo island entry: in program order `dst ∓= right` (or `k`), recovering
/// the operand an overflowed `dst ±= right` overwrote, then `jmp stub`; returns the entry's
/// address, the overflow guard's target.
fn island_entry(
    cx: &mut Cx<'_, '_>,
    sub: bool,
    dst: Reg,
    right: Option<Reg>,
    k: i32,
    stub: u64,
) -> Result<u64, AsmError> {
    let start = cx.be.island;
    let end = start + ISLAND_ENTRY;
    if end > cx.be.island_end {
        return Err(AsmError::BadIr("undo island overflow"));
    }
    cx.be.island = end;
    let undo = if sub { Alu::Add } else { Alu::Sub };
    let (jumped, first) = cx
        .be
        .e
        .emit_at(start, end, |e| {
            let jumped = e.jmp32(stub);
            match right {
                Some(right) => e.alu_rr(undo, Width::W64, gpr(dst), gpr(right)),
                None => e.alu_ri(undo, Width::W64, gpr(dst), k),
            }
            jumped
        })
        .map_err(asm_error)?;
    jumped.map_err(asm_error)?;
    Ok(cx.be.e.addr_of(first))
}

/// Multiply raw i64 words or `x * (y >> 17)` for shifted ints. `MULOV` exits if the
/// signed product does not fit in the 64-bit result register.
fn int_mul(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if swap_ops(cx, a, b) {
        core::mem::swap(&mut a, &mut b);
    }
    let checked = ins.op() == IrOp::MULOV;
    let shifted = ins.t.base() == IrType::INT;
    let dst = cx.dest(r, GPRS)?;
    let k = konst(cx.ir, b).and_then(|k| {
        imm32(if shifted {
            crate::ir::types::int_payload(k) as u64
        } else {
            k
        })
    });
    if let Some(k) = k {
        let scale = match k {
            3 => Some(Scale::S2),
            5 => Some(Scale::S4),
            9 => Some(Scale::S8),
            _ => None,
        };
        let left = if shifted {
            Src::Reg(cx.alloc1(a, GPRS)?)
        } else {
            gpr_src(cx, a, GPRS, false)?
        };
        if !checked && !ins.t.is_guard() && let (Some(scale), Src::Reg(left)) = (scale, left) {
            let src = gpr(left);
            let mem = Mem::indexed(src, src, scale, 0).ok_or(AsmError::BadIr("rsp as an index"))?;
            cx.be.e.lea(Width::W64, gpr(dst), mem);
            return Ok(());
        }
        if checked {
            guard(cx, Cond::O)?;
        }
        match left {
            Src::Mem(mem) => cx.be.e.imul_rmi(Width::W64, gpr(dst), mem, k),
            Src::Reg(reg) => cx.be.e.imul_rri(Width::W64, gpr(dst), gpr(reg), k),
            Src::Imm(_) => unreachable!("register or memory source"),
        }
        return Ok(());
    }
    let allow = GPRS.without(dst);
    if shifted {
        let right = cx.alloc1(b, allow)?;
        if checked {
            guard(cx, Cond::O)?;
        }
        cx.be.e.imul_rr(Width::W64, gpr(dst), TMP);
        cx.be.e.shift_ri(Shift::Sar, Width::W64, TMP, 17);
        cx.be.e.mov_rr(Width::W64, TMP, gpr(right));
    } else {
        if checked {
            guard(cx, Cond::O)?;
        }
        match gpr_src(cx, b, allow, false)? {
            Src::Mem(mem) => cx.be.e.imul_rm(Width::W64, gpr(dst), mem),
            Src::Reg(reg) => cx.be.e.imul_rr(Width::W64, gpr(dst), gpr(reg)),
            Src::Imm(_) => {}
        }
    }
    cx.left(dst, a)
}

/// MULX only fixes its input in rdx; legacy MUL also fixes the low result in rax.
fn umulh(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    if let Some(bmi2) = cx.be.bmi2 {
        cx.scratch(RegSet::single(RDX))?;
        let right = gpr_src(cx, ins.ref2(), GPRS.without(RDX), false)?;
        let right = match right {
            Src::Reg(reg) => RegMem::Reg(gpr(reg)),
            Src::Mem(mem) => RegMem::Mem(mem),
            Src::Imm(_) => unreachable!("register or memory source"),
        };
        forms::mulx_r64_r64_rm64(&mut cx.be.e, bmi2, gpr(dst), TMP, right);
        return cx.left(RDX, ins.ref1());
    }
    cx.scratch(RegSet::single(RAX))?;
    cx.scratch(RegSet::single(RDX))?;
    let right = cx.alloc1(ins.ref2(), GPRS.without(RAX).without(RDX))?;
    if dst != RDX {
        cx.be.e.mov_rr(Width::W64, gpr(dst), gpr(RDX));
    }
    cx.be.e.mul_r(Width::W64, gpr(right));
    cx.left(RAX, ins.ref1())
}

/// Floating-point `+ - * /`.
fn fp_arith(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let op = match ins.op() {
        IrOp::ADD => SseOp::Add,
        IrOp::SUB => SseOp::Sub,
        IrOp::MUL => SseOp::Mul,
        _ => SseOp::Div,
    };
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    // Raw typed-array values can expose which of two NaNs won. Keep IR order
    // independent of register assignment, just as in the packed operation.
    if matches!(op, SseOp::Add | SseOp::Mul) && !cx.nan_payload(r) && swap_ops(cx, a, b) {
        core::mem::swap(&mut a, &mut b);
    }
    let dst = cx.dest(r, FPRS)?;
    if ins.t.base() == IrType::F32 {
        // Binary32 operands are in registers or spill slots (no constants, no fused loads).
        match fpr_src(cx, b, FPRS.without(dst))?.at(&cx.be.e)? {
            RegMem::Reg(reg) => cx.be.e.ss_rr(op, xmm(dst), reg),
            RegMem::Mem(mem) => cx.be.e.ss_rm(op, xmm(dst), mem),
        }
        return cx.left(dst, a);
    }
    fp_binary(cx, op, dst, a, b)
}

fn fp_binary(cx: &mut Cx<'_, '_>, op: SseOp, dst: Reg, a: IrRef, b: IrRef) -> Result<(), AsmError> {
    if let Some(avx) = cx.be.avx {
        let left = hint_alloc(cx, a, dst, FPRS)?;
        let right = fpr_src(cx, b, FPRS.without(dst).without(left))?.at(&cx.be.e)?;
        let (dst, left) = (xmm(dst), xmm(left));
        let e = &mut cx.be.e;
        match op {
            SseOp::Add => forms::vaddsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Sub => forms::vsubsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Mul => forms::vmulsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Div => forms::vdivsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Min => forms::vminsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Max => forms::vmaxsd_xmm_xmm_xmmm64(e, avx, dst, left, right),
            SseOp::Sqrt => unreachable!("binary floating-point operation"),
        }
        Ok(())
    } else {
        let right = fpr_src(cx, b, FPRS.without(dst))?.at(&cx.be.e)?;
        sse(&mut cx.be.e, op, xmm(dst), right);
        cx.left(dst, a)
    }
}

/// `FSQRT2 a b`: both values into the lanes of the destination, then `sqrtpd`. The low lane
/// is the result; the high lane stays in the register for the `FHI` that follows.
fn sqrt_pair(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (a, b) = (ins.ref1(), ins.ref2());
    let pair_addr = fusable_f64_pair(cx, a, b);
    let dst = cx.dest(r, FPRS)?;
    if let Some(addr) = pair_addr {
        cx.be.e.pd_rr(PdOp::Sqrt, xmm(dst), xmm(dst));
        let mem = mem_operand(cx, addr, GPRS)?;
        forms::movupd_xmm_xmmm128(&mut cx.be.e, xmm(dst), RegMem::Mem(mem));
        return Ok(());
    }
    let high = if b == a {
        None
    } else {
        Some(cx.alloc1(b, FPRS.without(dst))?)
    };
    // (Emitted backwards: the low lane is moved in first.)
    cx.be.e.pd_rr(PdOp::Sqrt, xmm(dst), xmm(dst));
    let low = cx.reg(a);
    if high.is_none() && has_reg(low) {
        cx.be.e.pshufd_rr(xmm(dst), xmm(low), 0x44);
        return Ok(());
    }
    cx.be
        .e
        .pd_rr(PdOp::Unpckl, xmm(dst), xmm(high.unwrap_or(dst)));
    cx.left(dst, a)
}

/// `FDIV2 (CARG n1 n2) (CARG d1 d2)`: the dividends into the lanes of the destination, the
/// divisors into those of the scratch register, then `divpd`. The low lane is the result; the
/// high lane stays in the register for the `FHI` that follows.
fn div_pair(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (dividends, divisors) = (cx.ir.ins(ins.ref1()), cx.ir.ins(ins.ref2()));
    let (n1, n2) = (dividends.ref1(), dividends.ref2());
    let (d1, d2) = (divisors.ref1(), divisors.ref2());
    let disjoint = n1 != d1 && n1 != d2 && n2 != d1 && n2 != d2;
    let n_addr = disjoint.then(|| fusable_f64_pair(cx, n1, n2)).flatten();
    let d_addr = disjoint.then(|| fusable_f64_pair(cx, d1, d2)).flatten();
    let dst = cx.dest(r, FPRS)?;
    // Each operand's register is kept from the allocations after it: one of those could
    // evict it (a constant first of all), and its reload would come after this code.
    let mut allow = FPRS.without(dst);
    let n2_reg = if n_addr.is_some() || n2 == n1 {
        None
    } else {
        let reg = cx.alloc1(n2, allow)?;
        allow = allow.without(reg);
        Some(reg)
    };
    let d_regs = if d_addr.is_some() {
        None
    } else {
        let r1 = cx.alloc1(d1, allow)?;
        let r2 = if d2 == d1 {
            r1
        } else {
            cx.alloc1(d2, allow.without(r1))?
        };
        Some((r1, r2))
    };
    // (Emitted backwards: the low dividend is moved in first.)
    cx.be.e.pd_rr(PdOp::Div, xmm(dst), FTMP);
    if let Some(addr) = d_addr {
        let mem = mem_operand(cx, addr, GPRS)?;
        forms::movupd_xmm_xmmm128(&mut cx.be.e, FTMP, RegMem::Mem(mem));
    } else if let Some((r1, r2)) = d_regs {
        if r1 == r2 {
            cx.be.e.pshufd_rr(FTMP, xmm(r1), 0x44);
        } else {
            cx.be.e.pd_rr(PdOp::Unpckl, FTMP, xmm(r2));
            cx.be.e.movaps_rr(FTMP, xmm(r1));
        }
    }
    if let Some(addr) = n_addr {
        let mem = mem_operand(cx, addr, GPRS)?;
        forms::movupd_xmm_xmmm128(&mut cx.be.e, xmm(dst), RegMem::Mem(mem));
        return Ok(());
    }
    let low = cx.reg(n1);
    if n2_reg.is_none() && has_reg(low) {
        cx.be.e.pshufd_rr(xmm(dst), xmm(low), 0x44);
        return Ok(());
    }
    cx.be
        .e
        .pd_rr(PdOp::Unpckl, xmm(dst), xmm(n2_reg.unwrap_or(dst)));
    cx.left(dst, n1)
}

/// `FHI p`: duplicate the high double (dwords 2, 3) without reading the old destination.
fn pair_high(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, FPRS)?;
    let pair = cx.alloc1(ins.ref1(), FPRS.without(dst))?;
    cx.be.e.pshufd_rr(xmm(dst), xmm(pair), 0xee);
    Ok(())
}

/// `MULERR a b`: the product into the destination, then `a * b` minus it in one rounding
/// (`vfmsub231sd`). Both operands stay in registers other than the destination.
fn mul_error(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let fma = cx.be.fma.ok_or(AsmError::Unsupported(IrOp::MULERR))?;
    let (a, b) = (ins.ref1(), ins.ref2());
    let dst = cx.dest(r, FPRS)?;
    let left = cx.alloc1(a, FPRS.without(dst))?;
    let right = if b == a {
        left
    } else {
        cx.alloc1(b, FPRS.without(dst).without(left))?
    };
    let avx = cx.be.avx.ok_or(AsmError::Unsupported(IrOp::MULERR))?;
    cx.be
        .e
        .vfmsub231sd_rrr(fma, xmm(dst), xmm(left), xmm(right));
    forms::vmulsd_xmm_xmm_xmmm64(&mut cx.be.e, avx, xmm(dst), xmm(left), RegMem::Reg(xmm(right)));
    Ok(())
}

/// `NEG` and `ABS`: floats flip or clear the sign; ints exit on the overflow of `-INT_MIN`.
fn neg_abs(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let abs = ins.op() == IrOp::ABS;
    if ins.t.is_fp() {
        let dst = cx.dest(r, FPRS)?;
        let mask = cx.be.fp_masks[abs as usize].ok_or(AsmError::BadIr("missing FP sign mask"))?;
        if let Some(avx) = cx.be.avx {
            let src = hint_alloc(cx, ins.ref1(), dst, FPRS)?;
            let mem = RegMem::Mem(cx.be.e.rip(mask).ok_or(AsmError::BranchRange)?);
            if abs {
                forms::vandpd_xmm_xmm_xmmm128(&mut cx.be.e, avx, xmm(dst), xmm(src), mem);
            } else {
                forms::vxorpd_xmm_xmm_xmmm128(&mut cx.be.e, avx, xmm(dst), xmm(src), mem);
            }
            return Ok(());
        }
        let mem = cx.be.e.rip(mask).ok_or(AsmError::BranchRange)?;
        cx.be.e.pd_rm(if abs { PdOp::And } else { PdOp::Xor }, xmm(dst), mem);
        return cx.left(dst, ins.ref1());
    }
    let checked = ins.t.is_guard();
    let dst = cx.dest(r, GPRS)?;
    if abs {
        cx.be.e.cmov_rr(Cond::Ns, Width::W64, gpr(dst), TMP);
        if checked {
            guard(cx, Cond::O)?;
        }
        cx.be.e.neg_r(Width::W64, TMP);
        cx.be.e.mov_rr(Width::W64, TMP, gpr(dst));
    } else {
        if checked {
            guard(cx, Cond::O)?;
        }
        cx.be.e.neg_r(Width::W64, gpr(dst));
    }
    cx.left(dst, ins.ref1())
}

/// Python `min(a, b)` / `max(a, b)`: `b < a ? b : a` / `b > a ? b : a`.
fn min_max(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let max = ins.op() == IrOp::MAX;
    if ins.t.is_fp() {
        // `minsd b, a` is `b < a ? b : a` exactly (NaN or equal: `a`).
        let dst = cx.dest(r, FPRS)?;
        let op = if max { SseOp::Max } else { SseOp::Min };
        return fp_binary(cx, op, dst, ins.ref2(), ins.ref1());
    }
    let dst = cx.dest(r, GPRS)?;
    let b = cx.alloc1(ins.ref2(), GPRS.without(dst))?;
    cx.be.e.cmov_rr(
        if max { Cond::L } else { Cond::G },
        Width::W64,
        gpr(dst),
        gpr(b),
    );
    cx.be.e.alu_rr(Alu::Cmp, Width::W64, gpr(dst), gpr(b));
    cx.left(dst, ins.ref1())
}

/// `floor`, `ceil`, `trunc` (SSE4.1 `roundsd`), `sqrt` and `f32` (`cvtsd2ss` then
/// `cvtss2sd`; a canonical NaN stays canonical, see `FPM_F32`).
fn fpmath(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, FPRS)?;
    if ins.op2 == FPM_F32 {
        let src = cx.alloc1(ins.ref1(), FPRS)?;
        cx.be.e.cvtss2sd_rr(xmm(dst), xmm(dst));
        cx.be.e.cvtsd2ss_rr(xmm(dst), xmm(src));
        return Ok(());
    }
    if ins.t.base() == IrType::F32 {
        let src = cx.alloc1(ins.ref1(), FPRS)?;
        cx.be.e.ss_rr(SseOp::Sqrt, xmm(dst), xmm(src));
        return Ok(());
    }
    let src = fpr_src(cx, ins.ref1(), FPRS)?.at(&cx.be.e)?;
    let merge = match src {
        RegMem::Reg(src) => src,
        RegMem::Mem(_) => FTMP,
    };
    if ins.op2 == FPM_SQRT {
        if let Some(avx) = cx.be.avx {
            forms::vsqrtsd_xmm_xmm_xmmm64(&mut cx.be.e, avx, xmm(dst), merge, src);
        } else {
            sse(&mut cx.be.e, SseOp::Sqrt, xmm(dst), src);
        }
        return Ok(());
    }
    let mode = match ins.op2 {
        FPM_FLOOR => Round::Floor,
        FPM_CEIL => Round::Ceil,
        FPM_TRUNC => Round::Trunc,
        _ => return Err(AsmError::BadIr("unknown FPMATH function")),
    } as u8;
    if let Some(avx) = cx.be.avx {
        forms::vroundsd_xmm_xmm_xmmm64_imm8(&mut cx.be.e, avx, xmm(dst), merge, src, mode);
    } else {
        let sse41 = cx.be.sse41.ok_or(AsmError::Unsupported(IrOp::FPMATH))?;
        forms::roundsd_xmm_xmmm64_imm8(&mut cx.be.e, sse41, xmm(dst), src, mode);
    }
    Ok(())
}

/// `SELECT c (CARG a b)`. The destination starts as one value and conditionally becomes the
/// other on the flags of the condition: a `CMPEQ`/`CMPNE`/`CMPLT`/`CMPLE` nothing else needs
/// is fused (its own `cmp`/`ucomisd`), any other `bool` is tested for nonzero. A float
/// equality holds only with ZF set and PF clear, so it replaces on either `ne` or `p`.
/// GPR values use `cmov`, floats a short branch around a `movaps`. The replacing value and
/// the compare operands are allocated before any code is emitted, each kept from the
/// allocations after it and from the destination (written before the compare reads them).
fn select(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let pair = cx.ir.ins(ins.ref2());
    let (a, b) = (pair.ref1(), pair.ref2());
    let fp = ins.t.is_fp();
    let class = if fp { FPRS } else { GPRS };
    let dst = cx.dest(r, class)?;
    if a == b {
        return cx.left(dst, a);
    }
    let cond = ins.ref1();
    let fused = fusable_value(cx, cond).and_then(|c| Some((c, c.op().predicate()?)));
    let float_cmp = fused.is_some_and(|(c, _)| cx.ir.ty(c.ref1()).is_fp());
    // `dst = init`, then `dst = other` when either condition holds.
    let (init, other, conds) = match fused {
        Some((_, IrOp::EQ)) if float_cmp => (a, b, [Cond::Ne, Cond::P]),
        Some((_, IrOp::NE)) if float_cmp => (b, a, [Cond::Ne, Cond::P]),
        Some((_, op)) if float_cmp => (b, a, [fp_fail(op).1.invert(); 2]),
        Some((_, op)) => (b, a, [int_fail(op, false).invert(); 2]),
        None => (b, a, [Cond::Ne; 2]),
    };
    let src = cx.alloc1(other, class.without(dst))?;
    let held = RegSet::EMPTY.with(dst).with(src);
    enum Compare {
        Fp(Xmm, FpSrc),
        Int(Gpr, Src),
        Test(Gpr),
    }
    let compare = match fused {
        Some((cmp, op)) if float_cmp => {
            let swap = fp_fail(op).0;
            let (x, y) = if swap { (cmp.ref2(), cmp.ref1()) } else { (cmp.ref1(), cmp.ref2()) };
            let left = cx.alloc1(x, FPRS.minus(held))?;
            Compare::Fp(xmm(left), fpr_src(cx, y, FPRS.minus(held).without(left))?)
        }
        Some((cmp, _)) => {
            let left = cx.alloc1(cmp.ref1(), GPRS.minus(held))?;
            Compare::Int(gpr(left), gpr_src(cx, cmp.ref2(), GPRS.minus(held).without(left), true)?)
        }
        None => Compare::Test(gpr(cx.alloc1(cond, GPRS.minus(held))?)),
    };
    let e = &mut cx.be.e;
    if fp {
        // Program order: `j<c0> take; j<!c1> skip; take: movaps dst, src; skip:` (one
        // `j<!c> skip` when both conditions are the same).
        let skip = e.addr();
        e.movaps_rr(xmm(dst), xmm(src));
        if conds[0] == conds[1] {
            e.jcc(conds[0].invert(), skip).map_err(asm_error)?;
        } else {
            let take = e.addr();
            e.jcc(conds[1].invert(), skip).map_err(asm_error)?;
            e.jcc(conds[0], take).map_err(asm_error)?;
        }
    } else {
        e.cmov_rr(conds[0], Width::W64, gpr(dst), gpr(src));
        if conds[1] != conds[0] {
            e.cmov_rr(conds[1], Width::W64, gpr(dst), gpr(src));
        }
    }
    match compare {
        Compare::Fp(left, right) => match right.at(&cx.be.e)? {
            RegMem::Reg(reg) => cx.be.e.ucomisd_rr(left, reg),
            RegMem::Mem(mem) => cx.be.e.ucomisd_rm(left, mem),
        },
        Compare::Int(left, right) => alu(cx, Alu::Cmp, left, right),
        Compare::Test(c) => cx.be.e.test_rr(Width::W32, c, c),
    }
    cx.left(dst, init)
}

/// `and`/`or`/`xor`, with an immediate or a fused load.
fn bitop(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    if !cx.be.reuse_zero_flags
        && let Some((base, narrow, amount)) = fusable_rotate(cx, ins, false)
    {
        let w = if narrow { Width::W32 } else { Width::W64 };
        return emit_rotate(cx, dst, base, w, amount);
    }
    let op = match ins.op() {
        IrOp::BAND => Alu::And,
        IrOp::BOR => Alu::Or,
        _ => Alu::Xor,
    };
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if swap_ops(cx, a, b) {
        core::mem::swap(&mut a, &mut b);
    }
    if op == Alu::And && !cx.be.reuse_zero_flags && let Some(bmi1) = cx.be.bmi1 {
        let t = ins.t.base();
        let not = |r| {
            let ins = fusable_value(cx, r)?;
            (ins.op() == IrOp::BNOT && ins.t.base() == t).then_some(ins.ref1())
        };
        if let Some((plain, not)) = not(b).map(|base| (a, base))
            .or_else(|| not(a).map(|base| (b, base)))
        {
            let first = cx.alloc1(not, GPRS)?;
            let second = match gpr_src(cx, plain, GPRS.without(first), false)? {
                Src::Reg(reg) => RegMem::Reg(gpr(reg)),
                Src::Mem(mem) => RegMem::Mem(mem),
                Src::Imm(_) => unreachable!("register or memory source"),
            };
            forms::andn_r64_r64_rm64(&mut cx.be.e, bmi1, gpr(dst), gpr(first), second);
            return Ok(());
        }
    }
    let right = gpr_src(cx, b, GPRS.without(dst), true)?;
    alu(cx, op, gpr(dst), right);
    cx.be.reuse_zero_flags = false;
    cx.left(dst, a)
}

/// `bsr`/`bsf` leave the destination undefined on zero but set ZF. In that case keep the
/// literal instead (for `bsr`, the final XOR turns `2*width-1` into `width`).
fn count_zeros(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = gpr(cx.dest(r, GPRS)?);
    let src = gpr(cx.alloc1(ins.ref1(), GPRS)?);
    let w = if ins.op2 == 32 { Width::W32 } else { Width::W64 };
    let bits = u32::from(ins.op2);
    if ins.op() == IrOp::CLZ {
        if let Some(cap) = cx.be.lzcnt {
            cx.be.e.lzcnt_rr(cap, w, dst, src);
        } else {
            cx.be.e.alu_ri(Alu::Xor, Width::W32, dst, bits as i32 - 1);
            cx.be.e.cmov_rr(Cond::Ne, Width::W32, dst, TMP);
            cx.be.e.mov_ri32(dst, 2 * bits - 1);
            cx.be.e.bsr(w, TMP, src);
        }
    } else if let Some(cap) = cx.be.bmi1 {
        cx.be.e.tzcnt_rr(cap, w, dst, src);
    } else {
        cx.be.e.cmov_rr(Cond::Ne, Width::W32, dst, TMP);
        cx.be.e.mov_ri32(dst, bits);
        cx.be.e.bsf(w, TMP, src);
    }
    Ok(())
}
/// `popcnt`: the number of set bits, from the `POPCNT` feature.
fn popcount(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let cap = cx.be.popcnt.ok_or(AsmError::Unsupported(IrOp::POPCNT))?;
    let dst = gpr(cx.dest(r, GPRS)?);
    let src = gpr(cx.alloc1(ins.ref1(), GPRS)?);
    cx.be.e.popcnt_rr(cap, Width::W64, dst, src);
    Ok(())
}

/// Byte reversal of the raw word. The 16-bit BSWAP encoding has undefined behavior.
fn byte_swap(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let t = ins.t.base();
    if t == IrType::FLT {
        let dst = xmm(cx.dest(r, FPRS)?);
        let src = xmm(cx.alloc1(ins.ref1(), FPRS)?);
        cx.be.e.movq_xr(dst, TMP);
        cx.be.e.bswap(Width::W64, TMP);
        cx.be.e.movq_rx(TMP, src);
        return Ok(());
    }
    let dst = cx.dest(r, GPRS)?;
    let reg = gpr(dst);
    match t {
        IrType::U16 => cx.be.e.bswap16(reg),
        IrType::I32 => {
            cx.be.e.movsxd_rr(reg, reg);
            cx.be.e.bswap(Width::W32, reg);
        }
        IrType::U32 => cx.be.e.bswap(Width::W32, reg),
        IrType::I64 => cx.be.e.bswap(Width::W64, reg),
        _ => unreachable!(),
    }
    cx.left(dst, ins.ref1())
}

/// `cvttsd2si` gives `i64::MIN` for overflow, NaN and precisely `-2^63`. Those values use
/// the exponent and fraction directly, as in the saturating-conversion fallback on arm64.
fn float_to_uint32(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let mut dst = cx.dest(r, GPRS.without(RCX))?;
    if dst == RCX {
        dst = cx.scratch(GPRS.without(RCX))?;
        cx.be.e.mov_rr(Width::W32, Gpr::RCX, gpr(dst));
    }
    cx.scratch(RegSet::single(RCX))?;
    let dst = gpr(dst);
    let src = xmm(cx.alloc1(ins.ref1(), FPRS)?);
    let e = &mut cx.be.e;
    let done = e.addr();
    e.mov_rr(Width::W32, dst, dst);
    let normalize = e.addr();
    e.neg_r(Width::W32, dst);
    e.jcc(Cond::Ns, normalize).map_err(asm_error)?;
    e.test_rr(Width::W64, TMP, TMP);
    e.shift_cl(Shift::Shl, Width::W32, dst);
    e.mov_rr(Width::W32, dst, TMP);
    e.jcc(Cond::Ae, done).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W32, Gpr::RCX, 32);
    e.alu_rr(Alu::Xor, Width::W32, dst, dst);
    e.alu_ri(Alu::Sub, Width::W32, Gpr::RCX, 1075);
    e.alu_ri(Alu::And, Width::W32, Gpr::RCX, 0x7ff);
    e.shift_ri(Shift::Shr, Width::W64, Gpr::RCX, 52);
    e.mov_rr(Width::W64, Gpr::RCX, TMP);
    e.movq_rx(TMP, src);
    e.jcc(Cond::No, normalize).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W64, dst, 1);
    e.cvttsd2si_rr(Width::W64, dst, src);
    Ok(())
}

/// `~a`: an int flips the payload bits only; raw values flip every bit.
fn bnot(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    if ins.t.base() == IrType::INT {
        cx.be.e.alu_ri(Alu::Xor, Width::W64, gpr(dst), INT_HIGH_IMM);
    } else {
        cx.be.e.not_r(Width::W64, gpr(dst));
    }
    cx.left(dst, ins.ref1())
}

/// The destination and count register of a variable shift: the count in `cl`, the
/// destination elsewhere (LuaJIT `asm_bitshift`). Emits nothing.
fn shift_regs(cx: &mut Cx<'_, '_>, r: IrRef, count: IrRef) -> Result<(Reg, Reg), AsmError> {
    let mut dst = cx.dest(r, GPRS.without(RCX))?;
    if dst == RCX {
        // A use put the result in rcx: shift in another register and move it there.
        let other = cx.scratch(GPRS.without(RCX))?;
        cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(other));
        dst = other;
    }
    let right = cx.reg(count);
    if !has_reg(right) {
        cx.alloc_ref(count, RegSet::single(RCX))?;
    } else if right != RCX {
        cx.scratch(RegSet::single(RCX))?;
    }
    Ok((dst, cx.reg(count)))
}

/// The registers of a Python shift, whose count is clamped in `rcx` ([`python_shift`]): the
/// result's (never `rcx`), and the count's, a register other than `rcx`, which holds a copy:
/// the clamp must not change the count for its later uses.
fn clamped_shift_regs(cx: &mut Cx<'_, '_>, r: IrRef, count: IrRef) -> Result<(Reg, Reg), AsmError> {
    let mut dst = cx.dest(r, GPRS.without(RCX))?;
    if dst == RCX {
        // A use put the result in rcx: shift in another register and move it there.
        let other = cx.scratch(GPRS.without(RCX))?;
        cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(other));
        dst = other;
    }
    cx.scratch(RegSet::single(RCX))?;
    let right = cx.alloc1(count, GPRS.without(RCX).without(dst))?;
    Ok((dst, right))
}

fn emit_rotate(
    cx: &mut Cx<'_, '_>,
    dst: Reg,
    base: IrRef,
    w: Width,
    amount: u32,
) -> Result<(), AsmError> {
    if let Some(bmi2) = cx.be.bmi2 && has_reg(cx.reg(base)) && cx.reg(base) != dst {
        let src = RegMem::Reg(gpr(cx.alloc1(base, GPRS)?));
        match w {
            Width::W32 => forms::rorx_r32_rm32_imm8(&mut cx.be.e, bmi2, gpr(dst), src, amount as u8),
            Width::W64 => forms::rorx_r64_rm64_imm8(&mut cx.be.e, bmi2, gpr(dst), src, amount as u8),
        }
        return Ok(());
    }
    cx.be.e.shift_ri(Shift::Ror, w, gpr(dst), amount as u8);
    cx.left(dst, base)
}

/// Returns `true` when `r` is provably in `0..=31` (constant `0..=31` or `BAND _, K` with `K <= 31`).
fn shift_count_under_32(ir: &IrBuf, r: IrRef) -> bool {
    if let Some(k) = konst(ir, r) {
        return (k & 63) < 32;
    }
    if r.is_const() {
        return false;
    }
    let ins = ir.ins(r);
    if ins.op() == IrOp::BAND && !ins.t.is_phi() {
        return konst(ir, ins.ref2()).is_some_and(|k| k <= 31)
            || konst(ir, ins.ref1()).is_some_and(|k| k <= 31);
    }
    false
}

/// If `r` is `BAND y, 31` (on `i64`), returns `y` for 32-bit shifts that mask count by 31 in hardware.
fn strip_mask31(ir: &IrBuf, r: IrRef) -> IrRef {
    if r.is_const() {
        return r;
    }
    let ins = ir.ins(r);
    if ins.op() == IrOp::BAND && !ins.t.is_phi() {
        if konst(ir, ins.ref2()) == Some(31) && !ins.ref1().is_const() {
            return ins.ref1();
        }
        if konst(ir, ins.ref1()) == Some(31) && !ins.ref2().is_const() {
            return ins.ref2();
        }
    }
    r
}

/// Raw shifts by `b & 63`.
fn raw_shift(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (op, opx) = match ins.op() {
        IrOp::BSHL => (Shift::Shl, ShiftX::Shl),
        IrOp::BSHR => (Shift::Shr, ShiftX::Shr),
        _ => (Shift::Sar, ShiftX::Sar),
    };
    // `BSHR (CONV u32.i64 (CONV i64.u32 x)), c` with `c in 0..32` is a native 32-bit logical
    // right shift (`shr r32, imm` / `shrx r32, r32, r32` / `shr r32, cl`), whose write to the
    // 32-bit destination register zero-extends to 64 bits automatically.
    if ins.op() == IrOp::BSHR
        && ins.t.base() == IrType::I64
        && shift_count_under_32(cx.ir, ins.ref2())
        && let Some(base) = fusable_u32_source(cx, ins.ref1())
    {
        if let Some(k) = konst(cx.ir, ins.ref2()) {
            let dst = cx.dest(r, GPRS)?;
            let count = (k & 31) as u8;
            if count != 0 {
                cx.be.e.shift_ri(Shift::Shr, Width::W32, gpr(dst), count);
                return cx.left(dst, base);
            }
            let src = cx.alloc1(base, GPRS)?;
            cx.be.e.mov_rr(Width::W32, gpr(dst), gpr(src));
            return Ok(());
        }
        let count_ref = strip_mask31(cx.ir, ins.ref2());
        if let Some(bmi2) = cx.be.bmi2 {
            let dst = cx.dest(r, GPRS)?;
            let value = hint_alloc(cx, base, dst, GPRS)?;
            let count = cx.alloc1(count_ref, GPRS.without(value))?;
            cx.be
                .e
                .shiftx_rrr(bmi2, ShiftX::Shr, Width::W32, gpr(dst), gpr(value), gpr(count));
            return Ok(());
        }
        let (dst, right) = shift_regs(cx, r, count_ref)?;
        cx.be.e.shift_cl(Shift::Shr, Width::W32, gpr(dst));
        if right != RCX {
            cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(right));
        }
        return cx.left(dst, base);
    }
    // `BSAR (CONV i32.i64 (CONV i64.i32 x)), c` with `c in 0..32`: native 32-bit `sar` +
    // `movsxd` (eliminates the input `movsxd` and any `BAND 31` mask on variable counts).
    if ins.op() == IrOp::BSAR
        && ins.t.base() == IrType::I64
        && shift_count_under_32(cx.ir, ins.ref2())
        && let Some(base) = fusable_i32_source(cx, ins.ref1())
    {
        if let Some(k) = konst(cx.ir, ins.ref2()) {
            let dst = cx.dest(r, GPRS)?;
            let count = (k & 31) as u8;
            cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
            if count != 0 {
                cx.be.e.shift_ri(Shift::Sar, Width::W32, gpr(dst), count);
            }
            return cx.left(dst, base);
        }
        let count_ref = strip_mask31(cx.ir, ins.ref2());
        if let Some(bmi2) = cx.be.bmi2 {
            let dst = cx.dest(r, GPRS)?;
            let value = hint_alloc(cx, base, dst, GPRS)?;
            let count = cx.alloc1(count_ref, GPRS.without(value))?;
            cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
            cx.be.e.shiftx_rrr(
                bmi2,
                ShiftX::Sar,
                Width::W32,
                gpr(dst),
                gpr(value),
                gpr(count),
            );
            return Ok(());
        }
        let (dst, right) = shift_regs(cx, r, count_ref)?;
        cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
        cx.be.e.shift_cl(Shift::Sar, Width::W32, gpr(dst));
        if right != RCX {
            cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(right));
        }
        return cx.left(dst, base);
    }
    if let Some(k) = konst(cx.ir, ins.ref2()) {
        let dst = cx.dest(r, GPRS)?;
        let count = (k & 63) as u8;
        if count != 0 {
            cx.be.e.shift_ri(op, Width::W64, gpr(dst), count);
        }
        return cx.left(dst, ins.ref1());
    }
    if let Some(bmi2) = cx.be.bmi2 {
        let dst = cx.dest(r, GPRS)?;
        let value = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
        let count = cx.alloc1(ins.ref2(), GPRS.without(value))?;
        cx.be
            .e
            .shiftx_rrr(bmi2, opx, Width::W64, gpr(dst), gpr(value), gpr(count));
        return Ok(());
    }
    let (dst, right) = shift_regs(cx, r, ins.ref2())?;
    cx.be.e.shift_cl(op, Width::W64, gpr(dst));
    if right != RCX {
        cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(right));
    }
    cx.left(dst, ins.ref1())
}

/// Python `a << b` and `a >> b` on shifted ints (`b`: i64): exits for a negative count;
/// counts above 63 act as 63 (a nonzero int shifted left that far loses bits and exits, a
/// right shift saturates); a left shift exits when shifting back does not give `a`, a right
/// shift clears the 17 low bits again. A wide (`i64`) left shift by more than 63 exits unless
/// the value is zero: 63 is no stand-in there (`-1 << 63` is `i64::MIN` and shifts back to
/// `-1`).
fn python_shift(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let left_shift = ins.op() == IrOp::PSHL;
    // A wide (`i64`) value has no tag bits to clear after a right shift.
    let wide = ins.t.base() == IrType::I64;
    let a = ins.ref1();
    if let Some(k) = konst(cx.ir, ins.ref2()) {
        let count = k as i64;
        let dst = cx.dest(r, GPRS)?;
        if count < 0 {
            // Always exits (`xor` clears OF); the interpreter raises.
            guard(cx, Cond::No)?;
            cx.be.e.alu_rr(Alu::Xor, Width::W32, TMP, TMP);
            return Ok(());
        }
        let width = if wide { 64 } else { 47 };
        if left_shift && count >= width {
            // Only zero fits after shifting by the entire payload width, and it stays zero.
            guard(cx, Cond::Ne)?;
            cx.be.e.test_rr(Width::W64, gpr(dst), gpr(dst));
            return cx.left(dst, a);
        }
        if left_shift && (1..=30).contains(&count) {
            // Multiplication by a positive simm32 power of two reports signed overflow
            // directly, including on a shifted int. Only a one-bit SHL defines OF.
            let src = hint_alloc(cx, a, dst, GPRS)?;
            guard(cx, Cond::O)?;
            if count == 1 && src == dst {
                cx.be.e.shift_r1(Shift::Shl, Width::W64, gpr(dst));
            } else {
                cx.be.e.imul_rri(Width::W64, gpr(dst), gpr(src), 1 << count);
            }
            return Ok(());
        }
        let count = count.min(63) as u8;
        if left_shift {
            let value = cx.alloc1(a, GPRS.without(dst))?;
            guard(cx, Cond::Ne)?;
            cx.be.e.alu_rr(Alu::Cmp, Width::W64, TMP, gpr(value));
            cx.be.e.shift_ri(Shift::Sar, Width::W64, TMP, count);
            cx.be.e.mov_rr(Width::W64, TMP, gpr(dst));
            cx.be.e.shift_ri(Shift::Shl, Width::W64, gpr(dst), count);
            cx.be.e.mov_rr(Width::W64, gpr(dst), gpr(value));
            return Ok(());
        }
        if !wide {
            cx.be.e.alu_ri(Alu::And, Width::W64, gpr(dst), INT_HIGH_IMM);
        }
        cx.be.e.shift_ri(Shift::Sar, Width::W64, gpr(dst), count);
        return cx.left(dst, a);
    }
    let (dst, right) = clamped_shift_regs(cx, r, ins.ref2())?;
    let value = if left_shift {
        Some(cx.alloc1(a, GPRS.without(dst).without(RCX).without(right))?)
    } else {
        None
    };
    // Program order: count check, rcx = min(count, 63), shift, check or mask.
    if let Some(value) = value {
        guard(cx, Cond::Ne)?;
        cx.be.e.alu_rr(Alu::Cmp, Width::W64, TMP, gpr(value));
        cx.be.e.shift_cl(Shift::Sar, Width::W64, TMP);
        cx.be.e.mov_rr(Width::W64, TMP, gpr(dst));
        cx.be.e.shift_cl(Shift::Shl, Width::W64, gpr(dst));
        cx.be.e.mov_rr(Width::W64, gpr(dst), gpr(value));
    } else {
        if !wide {
            cx.be.e.alu_ri(Alu::And, Width::W64, gpr(dst), INT_HIGH_IMM);
        }
        cx.be.e.shift_cl(Shift::Sar, Width::W64, gpr(dst));
    }
    if let Some(value) = value.filter(|_| wide) {
        // Past 63 (program order `cmp rcx, 63; jbe go; test a, a; jne exit; go:`): only a
        // zero shifts (the masked count leaves it zero and the check passes).
        let go = cx.be.e.addr();
        guard_plain(cx, Cond::Ne)?;
        cx.be.e.test_rr(Width::W64, gpr(value), gpr(value));
        cx.be.e.jcc(Cond::Be, go).map_err(asm_error)?;
    } else {
        cx.be.e.cmov_rr(Cond::A, Width::W64, gpr(RCX), TMP);
        cx.be.e.mov_ri32(TMP, 63);
    }
    cx.be.e.alu_ri(Alu::Cmp, Width::W64, gpr(RCX), 63);
    cx.be.e.mov_rr(Width::W64, gpr(RCX), gpr(right));
    guard_plain(cx, Cond::S)?;
    cx.be.e.test_rr(Width::W64, gpr(right), gpr(right));
    if value.is_none() {
        // (Not in rcx, which the clamp writes.)
        hint_alloc(cx, a, dst, GPRS.without(RCX).without(right))?;
        cx.left(dst, a)?;
    }
    Ok(())
}

/// Python `a // b` and `a % b`: `idiv` of the shifted values gives the payload quotient in
/// `rax` and the shifted remainder in `rdx` (no `INT_MIN / -1` trap: the divisor is shifted);
/// exits for `b == 0` and when the floor quotient leaves the int range (`INT_MIN // -1`); the
/// quotient rounds toward minus infinity and the remainder takes the divisor's sign.
fn floordiv_mod(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let floordiv = ins.op() == IrOp::FLOORDIV;
    // Wide (`i64`) operands are raw: the quotient needs no rescaling, and `i64::MIN / -1`
    // (which traps in `idiv`) exits before the division.
    let wide = ins.t.base() == IrType::I64;
    let dst = cx.dest(r, GPRS)?;
    cx.scratch(RegSet::single(RAX))?;
    cx.scratch(RegSet::single(RDX))?;
    let divisor = gpr(cx.alloc1(ins.ref2(), GPRS.without(RAX).without(RDX))?);
    let (rax, rdx) = (gpr(RAX), gpr(RDX));
    if super::is_modular_sum(cx.ir, ins) {
        // Try one subtraction first, as on arm64. Keep the original in rax for idiv
        // when the candidate is negative or still >= the divisor.
        let e = &mut cx.be.e;
        if dst != RDX {
            e.mov_rr(Width::W64, gpr(dst), rdx);
        }
        let done = e.addr();
        e.alu_rr(Alu::Add, Width::W64, rdx, TMP);
        e.alu_rr(Alu::And, Width::W64, TMP, divisor);
        e.shift_ri(Shift::Sar, Width::W64, TMP, 63);
        e.mov_rr(Width::W64, TMP, rdx);
        e.idiv_r(Width::W64, divisor);
        e.cqo();
        e.jcc(Cond::B, done).map_err(asm_error)?;
        e.alu_rr(Alu::Cmp, Width::W64, rdx, divisor);
        e.cmov_rr(Cond::L, Width::W64, rdx, rax);
        e.alu_rr(Alu::Sub, Width::W64, rdx, divisor);
        e.mov_rr(Width::W64, rdx, rax);
        return cx.left(RAX, ins.ref1());
    }
    // Program order: rax = a, zero check, cqo, idiv, sign fix-up, result.
    if floordiv {
        if wide {
            if dst != RAX {
                cx.be.e.mov_rr(Width::W64, gpr(dst), rax);
            }
        } else {
            guard(cx, Cond::O)?;
            cx.be.e.imul_rri(Width::W64, gpr(dst), rax, INT_SCALE);
        }
        if konst(cx.ir, ins.ref2()).is_some_and(|k| k.cast_signed() > 0) {
            // A positive constant divisor: a negative remainder takes one off the quotient
            // (program order: `sar rdx, 63; add rax, rdx`).
            cx.be.e.alu_rr(Alu::Add, Width::W64, rax, rdx);
            cx.be.e.shift_ri(Shift::Sar, Width::W64, rdx, 63);
        } else {
            let done = cx.be.e.addr();
            cx.be.e.alu_ri(Alu::Sub, Width::W64, rax, 1);
            cx.be.e.jcc(Cond::Ns, done).map_err(asm_error)?;
            cx.be.e.alu_rr(Alu::Xor, Width::W64, rdx, divisor);
            cx.be.e.jcc(Cond::E, done).map_err(asm_error)?;
        }
    } else if konst(cx.ir, ins.ref2()).is_some_and(|k| k.cast_signed() > 0) {
        // A positive constant divisor: a negative remainder takes it once (program order
        // after the `test` below: `lea r11, [rdx + divisor]; cmovs rdx, r11`).
        if dst != RDX {
            cx.be.e.mov_rr(Width::W64, gpr(dst), rdx);
        }
        cx.be.e.cmov_rr(Cond::S, Width::W64, rdx, TMP);
        let sum =
            Mem::indexed(rdx, divisor, Scale::S1, 0).ok_or(AsmError::BadIr("rsp as an index"))?;
        cx.be.e.lea(Width::W64, TMP, sum);
    } else {
        if dst != RDX {
            cx.be.e.mov_rr(Width::W64, gpr(dst), rdx);
        }
        let done = cx.be.e.addr();
        cx.be.e.alu_rr(Alu::Add, Width::W64, rdx, divisor);
        cx.be.e.jcc(Cond::Ns, done).map_err(asm_error)?;
        cx.be.e.alu_rr(Alu::Xor, Width::W64, TMP, divisor);
        cx.be.e.mov_rr(Width::W64, TMP, rdx);
        cx.be.e.jcc(Cond::E, done).map_err(asm_error)?;
    }
    // (The flags of the remainder's sign: not needed by `sar`.)
    if !(floordiv && konst(cx.ir, ins.ref2()).is_some_and(|k| k.cast_signed() > 0)) {
        cx.be.e.test_rr(Width::W64, rdx, rdx);
    }
    cx.be.e.idiv_r(Width::W64, divisor);
    cx.be.e.cqo();
    // A constant divisor is neither zero nor (for a wide one) -1 unless it is that constant.
    let k = konst(cx.ir, ins.ref2());
    if wide && k.is_none_or(|k| k == u64::MAX) {
        // Program order: `cmp divisor, -1; jne skip; cmp rax, 1; jo exit; skip:` (`rax - 1`
        // overflows exactly for `i64::MIN`).
        let skip = cx.be.e.addr();
        guard_plain(cx, Cond::O)?;
        cx.be.e.alu_ri(Alu::Cmp, Width::W64, rax, 1);
        cx.be.e.jcc(Cond::Ne, skip).map_err(asm_error)?;
        cx.be.e.alu_ri(Alu::Cmp, Width::W64, divisor, -1);
    }
    if k.is_none_or(|k| k == 0) {
        guard_plain(cx, Cond::E)?;
        cx.be.e.test_rr(Width::W64, divisor, divisor);
    }
    cx.left(RAX, ins.ref1())
}

fn int_to_fp(be: &mut X64<'_>, dst: Xmm, src: Gpr, shifted: bool) {
    be.int_to_float(dst, if shifted { TMP } else { src }, FTMP);
    if shifted {
        be.e.shift_ri(Shift::Sar, Width::W64, TMP, 17);
        be.e.mov_rr(Width::W64, TMP, src);
    }
}

/// `CONV` (jit-ir.md §3.2).
fn conv(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (src_t, dst_t) = (conv_src(ins.op2).base(), conv_dst(ins.op2).base());
    let a = ins.ref1();
    match (src_t, dst_t) {
        (IrType::INT | IrType::I64, IrType::FLT) => {
            let dst = cx.dest(r, FPRS)?;
            let src = cx.alloc1(a, GPRS)?;
            int_to_fp(&mut cx.be, xmm(dst), gpr(src), src_t == IrType::INT);
            Ok(())
        }
        (IrType::FLT, IrType::F32) => {
            let dst = cx.dest(r, FPRS)?;
            let src = cx.alloc1(a, FPRS)?;
            cx.be.e.cvtsd2ss_rr(xmm(dst), xmm(src));
            Ok(())
        }
        (IrType::F32, IrType::FLT) => {
            let dst = cx.dest(r, FPRS)?;
            let src = cx.alloc1(a, FPRS)?;
            cx.be.e.cvtss2sd_rr(xmm(dst), xmm(src));
            Ok(())
        }
        (IrType::BOOL | IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8, IrType::INT) => {
            let dst = cx.dest(r, GPRS)?;
            cx.be.e.shift_ri(Shift::Shl, Width::W64, gpr(dst), 17);
            cx.left(dst, a)
        }
        (IrType::INT, IrType::I64) => {
            let dst = cx.dest(r, GPRS)?;
            cx.be.e.shift_ri(Shift::Sar, Width::W64, gpr(dst), 17);
            cx.left(dst, a)
        }
        (IrType::I64, IrType::INT) if !ins.t.is_guard() => {
            let dst = cx.dest(r, GPRS)?;
            cx.be.e.shift_ri(Shift::Shl, Width::W64, gpr(dst), 17);
            cx.left(dst, a)
        }
        (IrType::I64, IrType::INT) => {
            let dst = cx.dest(r, GPRS)?;
            let src = cx.alloc1(a, GPRS)?;
            guard(cx, Cond::O)?;
            cx.be.e.imul_rri(Width::W64, gpr(dst), gpr(src), INT_SCALE);
            Ok(())
        }
        (IrType::FLT, IrType::INT) => {
            // Exact: truncate, convert back, compare (unordered exits too), then the range.
            let dst = cx.dest(r, GPRS)?;
            let src = cx.alloc1(a, FPRS)?;
            guard(cx, Cond::O)?;
            cx.be.e.imul_rri(Width::W64, gpr(dst), TMP, INT_SCALE);
            if is_rounded(cx.ir, a) {
                // `floor`/`ceil`/`trunc` output is integral: truncation is exact. NaN and
                // out-of-range values give the indefinite integer, which fails the range.
                cx.be.e.cvttsd2si_rr(Width::W64, TMP, xmm(src));
                return Ok(());
            }
            guard_plain(cx, Cond::P)?;
            guard_plain(cx, Cond::Ne)?;
            cx.be.e.ucomisd_rr(FTMP, xmm(src));
            cx.be.int_to_float(FTMP, TMP, xmm(src));
            cx.be.e.cvttsd2si_rr(Width::W64, TMP, xmm(src));
            Ok(())
        }
        (IrType::VAL | IrType::U8 | IrType::U16 | IrType::U32 | IrType::I32, IrType::I64) => {
            let dst = cx.dest(r, GPRS)?;
            cx.left(dst, a)
        }
        (IrType::I64, IrType::I32) => {
            let dst = cx.dest(r, GPRS)?;
            if !ins.t.is_guard()
                && let Some(inner) = fusable_value(cx, a)
                && let Some((base, _, amount)) = fusable_rotate(cx, inner, true)
            {
                cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
                return emit_rotate(cx, dst, base, Width::W32, amount);
            }
            // Fuse `CONV i64.i32 (BSHL x, k)` for `1 <= k <= 31`: 32-bit `shl dst32, k` +
            // `movsxd dst64, dst32` (when `k` is small, avoids 64-bit REX.W shift if `dst == x`
            // or lets `BSHL` be skipped as dead). Even better: for variable shift `BSHL x, (y & 31)`
            // or constant shift, `movsxd` stays, while `shl r32` drops the `BAND 31` mask.
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.op(a) == IrOp::BSHL
                && shift_count_under_32(cx.ir, cx.ir.ins(a).ref2())
                && !cx.ir.ins(a).ref1().is_const()
            {
                let shl = cx.ir.ins(a);
                let base = shl.ref1();
                if let Some(k) = konst(cx.ir, shl.ref2()) {
                    let count = (k & 31) as u8;
                    cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
                    if count != 0 {
                        cx.be.e.shift_ri(Shift::Shl, Width::W32, gpr(dst), count);
                    }
                    return cx.left(dst, base);
                }
                let count_ref = strip_mask31(cx.ir, shl.ref2());
                if let Some(bmi2) = cx.be.bmi2 {
                    let value = hint_alloc(cx, base, dst, GPRS)?;
                    let count = cx.alloc1(count_ref, GPRS.without(value))?;
                    cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
                    cx.be.e.shiftx_rrr(
                        bmi2,
                        ShiftX::Shl,
                        Width::W32,
                        gpr(dst),
                        gpr(value),
                        gpr(count),
                    );
                    return Ok(());
                }
            }
            // Fuse `CONV i64.i32 (BAND/BOR/BXOR x, y)` when the bitop has no other uses:
            // emit 32-bit `and/or/xor` then `movsxd` (avoids REX.W prefix; lets single-use
            // `BSHL`/`BSHR`/`BSAR` inputs stay dead when folded).
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.ty(a).base() == IrType::I64
                && matches!(cx.ir.op(a), IrOp::BAND | IrOp::BOR | IrOp::BXOR)
            {
                let inner = cx.ir.ins(a);
                let alu_op = match inner.op() {
                    IrOp::BAND => Alu::And,
                    IrOp::BOR => Alu::Or,
                    _ => Alu::Xor,
                };
                let (mut lhs, mut rhs) = (inner.ref1(), inner.ref2());
                if swap_ops(cx, lhs, rhs) {
                    core::mem::swap(&mut lhs, &mut rhs);
                }
                let right = if let Some(k) = konst(cx.ir, rhs) {
                    Src::Imm(k as i32)
                } else {
                    gpr_src(cx, rhs, GPRS.without(dst), false)?
                };
                cx.be.e.movsxd_rr(gpr(dst), gpr(dst));
                match right {
                    Src::Reg(reg) => cx.be.e.alu_rr(alu_op, Width::W32, gpr(dst), gpr(reg)),
                    Src::Mem(mem) => cx.be.e.alu_rm(alu_op, Width::W32, gpr(dst), mem),
                    Src::Imm(k) => cx.be.e.alu_ri(alu_op, Width::W32, gpr(dst), k),
                }
                return cx.left(dst, lhs);
            }
            let src = cx.alloc1(a, GPRS)?;
            cx.be.e.movsxd_rr(gpr(dst), gpr(src));
            Ok(())
        }
        (IrType::I64, IrType::U32) => {
            let dst = cx.dest(r, GPRS)?;
            if !ins.t.is_guard()
                && let Some(inner) = fusable_value(cx, a)
                && let Some((base, _, amount)) = fusable_rotate(cx, inner, true)
            {
                return emit_rotate(cx, dst, base, Width::W32, amount);
            }
            // Fuse `CONV i64.u32 (BSHL x, c)` (`c in 0..32`) into a native 32-bit left shift
            // (`shl r32, imm` / `shlx r32, r32, r32`), which zero-extends to 64 bits.
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.op(a) == IrOp::BSHL
                && shift_count_under_32(cx.ir, cx.ir.ins(a).ref2())
                && !cx.ir.ins(a).ref1().is_const()
            {
                let shl = cx.ir.ins(a);
                let base = shl.ref1();
                if let Some(k) = konst(cx.ir, shl.ref2()) {
                    let count = (k & 31) as u8;
                    if count != 0 {
                        cx.be.e.shift_ri(Shift::Shl, Width::W32, gpr(dst), count);
                        return cx.left(dst, base);
                    }
                    let src = cx.alloc1(base, GPRS)?;
                    cx.be.e.mov_rr(Width::W32, gpr(dst), gpr(src));
                    return Ok(());
                }
                let count_ref = strip_mask31(cx.ir, shl.ref2());
                if let Some(bmi2) = cx.be.bmi2 {
                    let value = hint_alloc(cx, base, dst, GPRS)?;
                    let count = cx.alloc1(count_ref, GPRS.without(value))?;
                    cx.be.e.shiftx_rrr(
                        bmi2,
                        ShiftX::Shl,
                        Width::W32,
                        gpr(dst),
                        gpr(value),
                        gpr(count),
                    );
                    return Ok(());
                }
            }
            // Fuse `CONV i64.u32 (BAND/BOR/BXOR x, y)` into a 32-bit `and/or/xor`, whose
            // 32-bit destination write zero-extends to 64 bits automatically (saves the `mov r32`).
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.ty(a).base() == IrType::I64
                && matches!(cx.ir.op(a), IrOp::BAND | IrOp::BOR | IrOp::BXOR)
            {
                let inner = cx.ir.ins(a);
                let alu_op = match inner.op() {
                    IrOp::BAND => Alu::And,
                    IrOp::BOR => Alu::Or,
                    _ => Alu::Xor,
                };
                let (mut lhs, mut rhs) = (inner.ref1(), inner.ref2());
                if swap_ops(cx, lhs, rhs) {
                    core::mem::swap(&mut lhs, &mut rhs);
                }
                let right = if let Some(k) = konst(cx.ir, rhs) {
                    Src::Imm(k as i32)
                } else {
                    gpr_src(cx, rhs, GPRS.without(dst), false)?
                };
                match right {
                    Src::Reg(reg) => cx.be.e.alu_rr(alu_op, Width::W32, gpr(dst), gpr(reg)),
                    Src::Mem(mem) => cx.be.e.alu_rm(alu_op, Width::W32, gpr(dst), mem),
                    Src::Imm(k) => cx.be.e.alu_ri(alu_op, Width::W32, gpr(dst), k),
                }
                return cx.left(dst, lhs);
            }
            let src = cx.alloc1(a, GPRS)?;
            cx.be.e.mov_rr(Width::W32, gpr(dst), gpr(src));
            Ok(())
        }
        (IrType::I64, IrType::U8 | IrType::U16) => {
            let dst = cx.dest(r, GPRS)?;
            let mask = if dst_t == IrType::U8 { 0xff } else { 0xffff };
            cx.be.e.alu_ri(Alu::And, Width::W32, gpr(dst), mask);
            cx.left(dst, a)
        }
        _ => Err(AsmError::Unsupported(IrOp::CONV)),
    }
}

// ── compares ────────────────────────────────────────────────────────────────────────

/// The condition under which an int compare `op` fails after `cmp a, b` (`unsigned` for
/// pointers).
const fn int_fail(op: IrOp, unsigned: bool) -> Cond {
    match (op, unsigned) {
        (IrOp::LT, false) => Cond::Ge,
        (IrOp::GE, false) => Cond::L,
        (IrOp::LE, false) => Cond::G,
        (IrOp::GT, false) => Cond::Le,
        (IrOp::LT | IrOp::ULT, _) => Cond::Ae,
        (IrOp::GE | IrOp::UGE, _) => Cond::B,
        (IrOp::LE | IrOp::ULE, _) => Cond::A,
        (IrOp::GT | IrOp::UGT | IrOp::ABC, _) => Cond::Be,
        (IrOp::EQ, _) => Cond::Ne,
        _ => Cond::E,
    }
}

/// How a float compare `op` is tested: whether `ucomisd` takes `(b, a)` instead of `(a, b)`,
/// and the condition under which the compare fails (`EQ`/`NE` handle parity separately).
const fn fp_fail(op: IrOp) -> (bool, Cond) {
    match op {
        IrOp::LT => (true, Cond::Be),
        IrOp::GE => (false, Cond::B),
        IrOp::LE => (true, Cond::B),
        IrOp::GT => (false, Cond::Be),
        IrOp::ULT => (false, Cond::Ae),
        IrOp::UGE => (true, Cond::A),
        IrOp::ULE => (false, Cond::A),
        IrOp::UGT => (true, Cond::Ae),
        IrOp::EQ => (false, Cond::Ne),
        _ => (false, Cond::E),
    }
}

/// [`Backend::c_result`]: the C result in `rax`/`xmm0` read at its width and converted to the
/// call's IR result in place (jit-ir.md §6.3). `rcx`, `rdx`, `rsi`, `r11` and `xmm15` are
/// scratch (the call clobbered them). Emitted backwards: the last instruction first.
fn c_result(cx: &mut Cx<'_, '_>, abi: RetAbi) -> Result<(), AsmError> {
    let e = &mut cx.be.e;
    let (ret, fret) = (Gpr::RAX, Xmm::XMM0);
    match abi {
        RetAbi::Exact => {}
        RetAbi::Bool => e.movzx_rr(Width::W32, ret, Ext::Byte, ret),
        RetAbi::Narrow { bits, signed } => {
            e.shift_ri(Shift::Shl, Width::W64, ret, 17);
            match (bits, signed) {
                (8, true) => e.movsx_rr(Width::W64, ret, Ext::Byte, ret),
                (16, true) => e.movsx_rr(Width::W64, ret, Ext::Word, ret),
                (8, false) => e.movzx_rr(Width::W32, ret, Ext::Byte, ret),
                (16, false) => e.movzx_rr(Width::W32, ret, Ext::Word, ret),
                (_, true) => e.movsxd_rr(ret, ret),
                (_, false) => e.mov_rr(Width::W32, ret, ret),
            }
        }
        RetAbi::Wide { signed } => {
            // The nearest float's bits in r11, replaced by the immediate's (rcx) when the
            // value is in the immediate range (ZF).
            e.mov_rr(Width::W64, ret, TMP);
            e.cmov_rr(Cond::E, Width::W64, TMP, Gpr::RCX);
            if signed {
                e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDX, ret);
                e.shift_ri(Shift::Sar, Width::W64, Gpr::RDX, 17);
                e.shift_ri(Shift::Shl, Width::W64, Gpr::RDX, 17);
            } else {
                e.test_rr(Width::W64, Gpr::RDX, Gpr::RDX);
                e.shift_ri(Shift::Shr, Width::W64, Gpr::RDX, 46);
            }
            e.mov_rr(Width::W64, Gpr::RDX, ret);
            // The immediate: `payload << 17`, its tag or-ed in low and rotated to the top.
            e.shift_ri(Shift::Ror, Width::W64, Gpr::RCX, 17);
            e.alu_ri(Alu::Or, Width::W64, Gpr::RCX, 0x1fff1);
            e.shift_ri(Shift::Shl, Width::W64, Gpr::RCX, 17);
            e.mov_rr(Width::W64, Gpr::RCX, ret);
            e.movq_rx(TMP, fret);
            if signed {
                e.cvtsi2sd_rr(Width::W64, fret, ret);
            } else {
                // `cvtsi2sd` is signed: a value with the top bit set converts as the halved
                // value (its low bit kept, for rounding) doubled.
                e.sse_rr(SseOp::Add, fret, FTMP);
                e.movq_xr(FTMP, Gpr::RSI);
                e.cmov_rr(Cond::S, Width::W64, Gpr::RSI, Gpr::RDX);
                e.test_rr(Width::W64, ret, ret);
                e.alu_rr(Alu::Xor, Width::W32, Gpr::RSI, Gpr::RSI);
                e.movq_rx(Gpr::RDX, fret);
                e.cvtsi2sd_rr(Width::W64, fret, Gpr::RCX);
                e.cmov_rr(Cond::S, Width::W64, Gpr::RCX, Gpr::RDX);
                e.test_rr(Width::W64, ret, ret);
                e.mov_rr(Width::W64, Gpr::RCX, ret);
                e.alu_rr(Alu::Or, Width::W64, Gpr::RDX, Gpr::RCX);
                e.alu_ri(Alu::And, Width::W64, Gpr::RCX, 1);
                e.mov_rr(Width::W64, Gpr::RCX, ret);
                e.shift_ri(Shift::Shr, Width::W64, Gpr::RDX, 1);
                e.mov_rr(Width::W64, Gpr::RDX, ret);
            }
        }
        RetAbi::F32 | RetAbi::F64 => {
            canonicalize_double(e, fret)?;
            if abi == RetAbi::F32 {
                e.cvtss2sd_rr(fret, fret);
            }
        }
    }
    Ok(())
}

/// Replaces the NaN bits in `reg` by the canonical quiet NaN with their sign (emitted
/// backwards; program order `shr 48`, `and 0x8000`, `or 0x7ff8`, `shl 48`).
fn canonical_nan_word(e: &mut Emitter<'_>, reg: Gpr) {
    e.shift_ri(Shift::Shl, Width::W64, reg, 48);
    e.alu_ri(Alu::Or, Width::W32, reg, 0x7ff8);
    e.alu_ri(Alu::And, Width::W32, reg, 0x8000);
    e.shift_ri(Shift::Shr, Width::W64, reg, 48);
}

fn canonicalize_double(e: &mut Emitter<'_>, reg: Xmm) -> Result<(), AsmError> {
    let done = e.addr();
    // Build the canonical high word (0x7ff8 or 0xfff8) using just our reserved TMP: other
    // caller-saved registers are live after a call.
    e.movq_xr(reg, TMP);
    canonical_nan_word(e, TMP);
    e.movq_rx(TMP, reg);
    e.jcc(Cond::Np, done).map_err(asm_error)?;
    e.ucomisd_rr(reg, reg);
    Ok(())
}

/// SETcc produces a byte; equality additionally excludes unordered SSE comparisons.
fn compare_value(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns, op: IrOp) -> Result<(), AsmError> {
    let dst = gpr(cx.dest(r, GPRS)?);
    let (a, b) = (ins.ref1(), ins.ref2());
    if cx.ir.ty(a).is_fp() {
        let (swap, fail) = fp_fail(op);
        let (a, b) = if swap { (b, a) } else { (a, b) };
        let left = cx.alloc1(a, FPRS)?;
        let right = fpr_src(cx, b, FPRS.without(left))?;
        let e = &mut cx.be.e;
        e.movzx_rr(Width::W32, dst, Ext::Byte, dst);
        if matches!(op, IrOp::EQ | IrOp::NE) {
            e.alu_rr(if op == IrOp::EQ { Alu::And } else { Alu::Or }, Width::W32, dst, TMP);
            e.setcc(if op == IrOp::EQ { Cond::Np } else { Cond::P }, TMP);
        }
        e.setcc(fail.invert(), dst);
        match right.at(e)? {
            RegMem::Reg(reg) => e.ucomisd_rr(xmm(left), reg),
            RegMem::Mem(mem) => e.ucomisd_rm(xmm(left), mem),
        }
        return Ok(());
    }
    let left = cx.alloc1(a, GPRS)?;
    let right = gpr_src(cx, b, GPRS.without(left), true)?;
    cx.be.e.movzx_rr(Width::W32, dst, Ext::Byte, dst);
    cx.be.e.setcc(int_fail(op, false).invert(), dst);
    alu(cx, Alu::Cmp, gpr(left), right);
    Ok(())
}

/// The compare guards and `ABC` (LuaJIT `asm_comp`): `cmp`/`test`/`ucomisd` and a branch to
/// the exit when the compare fails.
fn compare(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    if implied_by_next_abc(cx, r, ins) {
        return Ok(());
    }
    let mut op = ins.op();
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if cx.ir.ty(a).is_fp() {
        if a.is_const() && !b.is_const() {
            core::mem::swap(&mut a, &mut b);
            op = op.swapped().unwrap_or(op);
        }
        let (swap, fail) = fp_fail(op);
        let (first, second) = if swap { (b, a) } else { (a, b) };
        let left = cx.alloc1(first, FPRS)?;
        let right = fpr_src(cx, second, FPRS.without(left))?;
        match op {
            // A value compared with itself is either equal or unordered: ZF is always set.
            IrOp::EQ if first == second => guard(cx, Cond::P)?,
            IrOp::NE if first == second => guard(cx, Cond::Np)?,
            IrOp::EQ => {
                guard_plain(cx, Cond::P)?;
                guard_plain(cx, Cond::Ne)?;
            }
            IrOp::NE => {
                let ordered = cx.be.e.addr();
                guard_plain(cx, Cond::E)?;
                cx.be.e.jcc(Cond::P, ordered).map_err(asm_error)?;
            }
            _ => guard(cx, fail)?,
        }
        match right.at(&cx.be.e)? {
            RegMem::Reg(reg) => cx.be.e.ucomisd_rr(xmm(left), reg),
            RegMem::Mem(mem) => cx.be.e.ucomisd_rm(xmm(left), mem),
        }
        return Ok(());
    }
    if op == IrOp::ABC {
        // Holds when `index <u len`: `cmp len, index` fails on `be`; a constant length
        // compares the other way round.
        if a.is_const() && !b.is_const() {
            core::mem::swap(&mut a, &mut b);
            op = IrOp::ULT;
        }
    } else if a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
        op = op.swapped().unwrap_or(op);
    }
    let unsigned = cx.ir.ty(a).base() == IrType::PTR;
    let fail = int_fail(op, unsigned);
    let k = konst(cx.ir, b);
    if let Some(k) = k
        && let Some((mem, width)) = fusable_load(cx, a, false, GPRS, |width| match width {
            1 => u8::try_from(k).is_ok(),
            2 => u16::try_from(k).is_ok(),
            4 => u32::try_from(k).is_ok(),
            _ => imm32(k).is_some(),
        })?
    {
        // Narrow loads are zero extended, so even a signed IR ordering compares the
        // unextended memory and in-range immediate as unsigned.
        guard(cx, int_fail(op, unsigned || width < 8))?;
        let e = &mut cx.be.e;
        match width {
            1 => e.alu_mi8(Alu::Cmp, mem, k as u8),
            2 => {
                if let Ok(short) = i8::try_from(k as u16 as i16) {
                    forms::cmp_rm16_imm8(e, RegMem::Mem(mem), short);
                } else {
                    forms::cmp_rm16_imm16(e, RegMem::Mem(mem), k as u16);
                }
            }
            4 => e.alu_mi(Alu::Cmp, Width::W32, mem, k as i32),
            _ => e.alu_mi(Alu::Cmp, Width::W64, mem, k as i32),
        }
        return Ok(());
    }
    if k == Some(0) {
        let producer = cx.ir.ins(a);
        // A vector packet can replace or move the scalar producer. Never
        // consume its flags or fold a test through a packet boundary.
        let adjacent_alu = cx.vector_plan.is_none()
            && !a.is_const() && !producer.t.is_phi() && !producer.t.is_guard()
            && (a.0 + 1..r.0).all(|at| {
                let at = IrRef(at);
                let ins = cx.ir.ins(at);
                matches!(ins.op(), IrOp::NOP | IrOp::CARG | IrOp::RENAME)
                    || (cx.ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK))
                    || (!cx.used(at) && !super::side_effect(ins.op(), ins.t))
            });
        if adjacent_alu && producer.op() == IrOp::BAND && !cx.used(a) {
            // TEST has the compare-to-zero flags of AND without destroying either input.
            // Keep a materialized AND if a snapshot or a later instruction reads its value.
            let left = cx.alloc1(producer.ref1(), GPRS)?;
            let right = gpr_src(cx, producer.ref2(), GPRS.without(left), true)?;
            let left = gpr(left);
            guard(cx, fail)?;
            match right {
                Src::Reg(reg) => cx.be.e.test_rr(Width::W64, left, gpr(reg)),
                Src::Mem(mem) => cx.be.e.test_mr(Width::W64, mem, left),
                Src::Imm(k) => cx.be.e.test_ri(Width::W64, left, k),
            }
            return Ok(());
        }
        if matches!(op, IrOp::EQ | IrOp::NE)
            && adjacent_alu
            && matches!(
                producer.op(),
                IrOp::ADD | IrOp::SUB | IrOp::BAND | IrOp::BOR | IrOp::BXOR
            )
            && fusable_rotate(cx, producer, false).is_none()
        {
            // The adjacent ALU instruction supplies ZF. Mark it before allocating, so an
            // eviction here or while allocating its operands cannot clobber the flags.
            cx.be.reuse_zero_flags = true;
            cx.alloc1(a, GPRS)?;
            return guard(cx, fail);
        }
        let left = cx.alloc1(a, GPRS)?;
        guard(cx, fail)?;
        cx.be.e.test_rr(Width::W64, gpr(left), gpr(left));
        return Ok(());
    }
    let left = cx.alloc1(a, GPRS)?;
    let right = gpr_src(cx, b, GPRS.without(left), true)?;
    guard(cx, fail)?;
    alu(cx, Alu::Cmp, gpr(left), right);
    Ok(())
}

// ── memory ──────────────────────────────────────────────────────────────────────────

/// The byte offset of `IREF obj, i`.
const fn iref_offset(index: u16) -> i32 {
    16 + 8 * index as i32
}

/// Slot `slot` of the loop frame.
fn slot_mem(slot: u16) -> Mem {
    Mem::base(BASE, 8 * i32::from(slot))
}

/// The memory operand of address `at` (LuaJIT `asm_fuseahuref`): `FREF`/`IREF`/`AREF`
/// without a register fuse into `[base + index*8 + disp]` (an `AREF` of an `FREF` fuses both
/// levels), an `ADD ptr, k` without a register into `[base + k]` (frame and heap-frame
/// slots); anything else is `[reg]`. A constant offset fuses even across the loop, as on
/// arm64: the base register replaces the address register, and one object's register
/// serves all its fields. An indexed address fuses only within the loop (it needs two
/// registers).
fn mem_operand(cx: &mut Cx<'_, '_>, at: IrRef, allow: RegSet) -> Result<Mem, AsmError> {
    let ins = cx.ir.ins(at);
    if cx.can_fold_address(at)
        && ins.op() == IrOp::ADD
        && ins.t.base() == IrType::PTR
        && !ins.ref1().is_const()
        && let Some(disp) =
            konst(cx.ir, ins.ref2()).and_then(|k| i32::try_from(k.cast_signed()).ok())
    {
        let base = cx.alloc1(ins.ref1(), allow)?;
        return Ok(Mem::base(gpr(base), disp));
    }
    if cx.can_fold_address(at) {
        match ins.op() {
            IrOp::FREF => {
                let field = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
                let base = cx.alloc1(ins.ref1(), allow)?;
                return Ok(Mem::base(gpr(base), field.offset() as i32));
            }
            IrOp::IREF => {
                let base = cx.alloc1(ins.ref1(), allow)?;
                return Ok(Mem::base(gpr(base), iref_offset(ins.op2)));
            }
            IrOp::AREF => {
                let (mut base_ref, mut disp) = (ins.ref1(), 0_i32);
                let inner = cx.ir.ins(base_ref);
                if inner.op() == IrOp::FREF
                    && cx.can_fold_address(base_ref)
                    && let Some(field) = Field::from_u16(inner.op2)
                {
                    disp = field.offset() as i32;
                    base_ref = inner.ref1();
                }
                if let Some(k) = konst(cx.ir, ins.ref2())
                    && let Some(scaled) = (k as i64)
                        .checked_mul(8)
                        .and_then(|v| v.checked_add(i64::from(disp)))
                        .and_then(|v| i32::try_from(v).ok())
                {
                    let base = cx.alloc1(base_ref, allow)?;
                    return Ok(Mem::base(gpr(base), scaled));
                }
                if !ins.ref2().is_const() && at > cx.fuseref {
                    let base = cx.alloc1(base_ref, allow)?;
                    let index = cx.alloc1(ins.ref2(), allow.without(base))?;
                    return Mem::indexed(gpr(base), gpr(index), Scale::S8, disp)
                        .ok_or(AsmError::BadIr("rsp as an index"));
                }
            }
            _ => {}
        }
    }
    let base = cx.alloc1(at, allow)?;
    Ok(Mem::base(gpr(base), 0))
}

/// `FREF`, `IREF` and `AREF` assembled as `lea`.
fn address(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let mem = match ins.op() {
        IrOp::FREF => {
            let field = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
            let base = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
            Mem::base(gpr(base), field.offset() as i32)
        }
        IrOp::IREF => {
            let base = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
            Mem::base(gpr(base), iref_offset(ins.op2))
        }
        _ => {
            if let Some(k) = konst(cx.ir, ins.ref2())
                && let Some(disp) = (k as i64)
                    .checked_mul(8)
                    .and_then(|v| i32::try_from(v).ok())
            {
                let base = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
                Mem::base(gpr(base), disp)
            } else {
                let base = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
                let index = cx.alloc1(ins.ref2(), GPRS.without(base))?;
                Mem::indexed(gpr(base), gpr(index), Scale::S8, 0)
                    .ok_or(AsmError::BadIr("rsp as an index"))?
            }
        }
    };
    cx.be.e.lea(Width::W64, gpr(dst), mem);
    Ok(())
}

/// Loads `width` raw bytes at `mem` into `dst`, extended as type `t` says.
const fn load_raw(cx: &mut Cx<'_, '_>, dst: Gpr, mem: Mem, width: u32, t: IrType) {
    match (width, t.base()) {
        (1, _) => cx.be.e.movzx_rm(Width::W32, dst, Ext::Byte, mem),
        (2, _) => cx.be.e.movzx_rm(Width::W32, dst, Ext::Word, mem),
        (4, IrType::I32) => cx.be.e.movsxd_rm(dst, mem),
        (4, _) => cx.be.e.mov_rm(Width::W32, dst, mem),
        _ => cx.be.e.mov_rm(Width::W64, dst, mem),
    }
}

/// The dict's perturb sequence. Identity and EMPTY take opposite branches for an
/// absence guard; an equal hash without identity always exits for general equality.
fn dict_probe(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let args = crate::ir::ops::DictProbeArgs::decode(cx.ir, ins.ref2())
        .ok_or(AsmError::BadIr("bad DPROBE arguments"))?;
    let layout = args.layout;
    let dst = cx.dest(r, GPRS)?;
    let allow = GPRS.without(dst);
    let entries = cx.alloc1(ins.ref1(), allow)?;
    let allow = allow.without(entries);
    let indices = cx.alloc1(args.indices, allow)?;
    let allow = allow.without(indices);
    let key = cx.alloc1(args.key, allow)?;
    let allow = allow.without(key);
    let hash = cx.alloc1(args.hash, allow)?;
    let allow = allow.without(hash);
    let mask = cx.alloc1(args.mask, allow)?;
    let allow = allow.without(mask);
    let slot = cx.scratch(allow)?;
    let allow = allow.without(slot);
    let perturb = cx.scratch(allow)?;
    let (dst, key, hash, mask) = (gpr(dst), gpr(key), gpr(hash), gpr(mask));
    let (slot, perturb, indices, entries) = (gpr(slot), gpr(perturb), gpr(indices), gpr(entries));
    let indexed = |base, index, scale, disp| {
        Mem::indexed(base, index, scale, disp).ok_or(AsmError::BadIr("rsp as an index"))
    };
    let width_scale = match layout.width_log {
        0 => Scale::S1,
        1 => Scale::S2,
        _ => Scale::S4,
    };
    let exit = cx.be.stub_addr(cx.snapno);
    let e = &mut cx.be.e;
    if layout.kind == DictProbeKind::Bucket {
        e.mov_rr(Width::W64, dst, slot);
    }
    let done = e.addr();
    let (found, empty) = if layout.kind == DictProbeKind::Absent { (exit, done) } else { (done, exit) };

    // Advance: perturb >>= 5; slot = (slot * 5 + perturb + 1) & mask.
    let back = e.jmp32_fixup();
    e.alu_rr(Alu::And, Width::W64, slot, mask);
    e.lea(Width::W64, slot, indexed(slot, perturb, Scale::S1, 1)?);
    e.lea(Width::W64, slot, indexed(slot, slot, Scale::S4, 0)?);
    e.shift_ri(Shift::Shr, Width::W64, perturb, 5);
    let advance = e.addr();

    let first = indexed(entries, TMP, Scale::S8, 0)?;
    e.jcc(Cond::E, exit).map_err(asm_error)?;
    if layout.general {
        e.alu_rm(Alu::Cmp, Width::W64, hash, first);
        e.jcc(Cond::E, found).map_err(asm_error)?;
        e.alu_rm(
            Alu::Cmp,
            Width::W64,
            key,
            indexed(entries, TMP, Scale::S8, 8)?,
        );
        e.lea(Width::W64, TMP, indexed(dst, dst, Scale::S2, 0)?);
    } else {
        e.alu_rm(
            Alu::Cmp,
            Width::W64,
            hash,
            Mem::base(TMP, Field::StrHash.offset() as i32),
        );
        e.shift_ri(Shift::Shr, Width::W64, TMP, 17);
        e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
        e.jcc(Cond::E, found).map_err(asm_error)?;
        e.alu_rr(Alu::Cmp, Width::W64, TMP, key);
        e.mov_rm(Width::W64, TMP, first);
        e.lea(Width::W64, TMP, indexed(dst, dst, Scale::S1, 0)?);
    }

    e.jcc(Cond::E, advance).map_err(asm_error)?;
    e.jcc(Cond::A, empty).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W32, dst, layout.dummy() as i32);
    let bucket = indexed(indices, slot, width_scale, 0)?;
    match layout.width_log {
        0 => e.movzx_rm(Width::W32, dst, Ext::Byte, bucket),
        1 => e.movzx_rm(Width::W32, dst, Ext::Word, bucket),
        _ => e.mov_rm(Width::W32, dst, bucket),
    }
    e.fix(back, e.addr()).map_err(asm_error)?;

    e.mov_rr(Width::W64, perturb, hash);
    e.alu_rr(Alu::And, Width::W64, slot, mask);
    e.mov_rr(Width::W64, slot, hash);
    Ok(())
}

/// Only `u32::MAX` ends a miss: other slots index live entries.
fn table_probe(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    use crate::ir::ops::TableProbeMatch;

    let args = crate::ir::ops::TableProbeArgs::decode(cx.ir, ins.ref2())
        .ok_or(AsmError::BadIr("bad TPROBE arguments"))?;
    let dst = cx.dest(r, GPRS)?;
    let allow = GPRS.without(dst);
    let entries = cx.alloc1(ins.ref1(), allow)?;
    let allow = allow.without(entries);
    let slots = cx.alloc1(args.slots, allow)?;
    let allow = allow.without(slots);
    // A hash-decided probe never reads the key.
    let key = match args.layout.matching {
        TableProbeMatch::Hash => None,
        _ => Some(cx.alloc1(args.key, allow)?),
    };
    let allow = key.map_or(allow, |key| allow.without(key));
    let hash = cx.alloc1(args.hash, allow)?;
    let allow = allow.without(hash);
    let mask = cx.alloc1(args.mask, allow)?;
    let slot = cx.scratch(allow.without(mask))?;
    let (dst, key, hash, mask) = (gpr(dst), key.map(gpr), gpr(hash), gpr(mask));
    let (slot, slots, entries) = (gpr(slot), gpr(slots), gpr(entries));
    let indexed = |base, index, scale, disp| {
        Mem::indexed(base, index, scale, disp).ok_or(AsmError::BadIr("rsp as an index"))
    };

    let exit = cx.be.stub_addr(cx.snapno);
    let e = &mut cx.be.e;
    let done = e.addr();
    if args.layout.bucket {
        e.not_r(Width::W64, dst);
        e.mov_rr(Width::W64, dst, slot);
    } else {
        e.mov_ri_sx(dst, -1);
    }
    let empty = e.addr();

    // Advance: slot = (slot + 1) & mask.
    let back = e.jmp32_fixup();
    e.alu_rr(Alu::And, Width::W64, slot, mask);
    e.alu_ri(Alu::Add, Width::W64, slot, 1);
    let advance = e.addr();

    e.jmp(done).map_err(asm_error)?;
    if args.layout.bucket {
        e.mov_rr(Width::W64, dst, slot);
    }
    if let Some(key) = key {
        let identity = args.layout.matching == TableProbeMatch::Identity;
        e.jcc(Cond::Ne, if identity { advance } else { exit }).map_err(asm_error)?;
        e.alu_rm(
            Alu::Cmp,
            Width::W64,
            key,
            indexed(entries, TMP, Scale::S1, i32::from(args.layout.key_offset))?,
        );
    }
    if args.layout.matching != TableProbeMatch::Identity {
        e.jcc(Cond::Ne, advance).map_err(asm_error)?;
        e.alu_rm(
            Alu::Cmp,
            Width::W64,
            hash,
            indexed(entries, TMP, Scale::S1, i32::from(args.layout.hash_offset))?,
        );
    }
    e.shift_ri(Shift::Shl, Width::W64, TMP, args.layout.stride_log);
    e.mov_rr(Width::W64, TMP, dst);
    e.jcc(Cond::E, empty).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W32, dst, -1);
    e.mov_rm(Width::W32, dst, indexed(slots, slot, Scale::S4, 0)?);
    e.fix(back, e.addr()).map_err(asm_error)?;

    e.alu_rr(Alu::And, Width::W64, slot, mask);
    e.mov_rr(Width::W64, slot, hash);
    Ok(())
}

/// `SLOAD`, `FLOAD`, `ALOAD`, `ILOAD`, `XLOAD`: a `Value` word typed and checked like
/// `UNBOX`, or a raw field of its width.
fn load(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let op = ins.op();
    let (value_word, width, checked, ints) = match op {
        IrOp::SLOAD => (
            true,
            8,
            ins.op2 & SLOAD_TYPECHECK != 0 && ins.t.is_guard(),
            ins.op2 & SLOAD_INTS != 0,
        ),
        IrOp::FLOAD => {
            let field = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
            let kind = field.kind();
            (
                kind == FieldKind::Val,
                kind.width(),
                ins.t.is_guard(),
                false,
            )
        }
        IrOp::XLOAD => {
            let value = ins.op2 & XLOAD_VALUE != 0;
            let width = 1 << (ins.op2 & XLOAD_WIDTH);
            (value, width, ins.t.is_guard(), false)
        }
        _ => (true, 8, ins.t.is_guard(), false),
    };
    let dst = dest_if_used(cx, r)?;
    let mem = match op {
        IrOp::SLOAD => slot_mem(ins.op1),
        IrOp::FLOAD => {
            let field = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
            let base = cx.alloc1(ins.ref1(), GPRS)?;
            Mem::base(gpr(base), field.offset() as i32)
        }
        _ => mem_operand(cx, ins.ref1(), GPRS)?,
    };
    let t = ins.t.base();
    if !value_word && t == IrType::F32 {
        if let Some(dst) = dst {
            cx.be.e.movss_rm(xmm(dst), mem);
        }
        return Ok(());
    }
    if !value_word && t == IrType::FLT {
        // The raw binary64 bits, a NaN's payload included (jit-ir.md §2).
        if let Some(dst) = dst {
            cx.be.e.movsd_rm(xmm(dst), mem);
        }
        return Ok(());
    }
    if !value_word || t.is_raw() {
        if let Some(dst) = dst {
            load_raw(cx, gpr(dst), mem, width, t);
        }
        return Ok(());
    }
    if t == IrType::VAL {
        if let Some(dst) = dst {
            cx.be.e.mov_rm(Width::W64, gpr(dst), mem);
        }
        return Ok(());
    }
    if t.is_prim() {
        if checked {
            let bits = box_bits(t, 0).unwrap_or(0);
            guard(cx, Cond::Ne)?;
            cx.be.e.alu_mr(Alu::Cmp, Width::W64, mem, TMP);
            cx.be.tmp_imm(bits);
        }
        return Ok(());
    }
    if t == IrType::FLT {
        if !checked {
            if let Some(dst) = dst {
                cx.be.e.movsd_rm(xmm(dst), mem);
            }
            return Ok(());
        }
        unbox(cx, t, TMP, dst, true, false)?;
        cx.be.e.mov_rm(Width::W64, TMP, mem);
        return Ok(());
    }
    if let Some(dst) = dst {
        unbox(cx, t, gpr(dst), Some(dst), checked, ints)?;
        cx.be.e.mov_rm(Width::W64, gpr(dst), mem);
    } else {
        unbox(cx, t, TMP, None, checked, ints)?;
        cx.be.e.mov_rm(Width::W64, TMP, mem);
    }
    Ok(())
}

/// Stores the raw bits of `value` (`width` bytes) at `mem`.
fn store_raw(cx: &mut Cx<'_, '_>, mem: Mem, value: IrRef, width: u32) -> Result<(), AsmError> {
    if let Some(raw) = konst(cx.ir, value) {
        match width {
            1 => cx.be.e.mov_mi8(mem, raw as u8),
            2 => cx.be.e.mov_mi16(mem, raw as u16),
            4 => cx.be.e.mov_mi(Width::W32, mem, raw as u32 as i32),
            _ => store_const(&mut cx.be.e, mem, raw),
        }
        return Ok(());
    }
    let src = gpr(cx.alloc1(value, GPRS)?);
    match width {
        1 => cx.be.e.mov_mr8(mem, src),
        2 => cx.be.e.mov_mr16(mem, src),
        4 => cx.be.e.mov_mr(Width::W32, mem, src),
        _ => cx.be.e.mov_mr(Width::W64, mem, src),
    }
    Ok(())
}

/// Stores the `Value` of `value` (boxed by its IR type) at `mem`.
fn store_value(cx: &mut Cx<'_, '_>, mem: Mem, value: IrRef) -> Result<(), AsmError> {
    let vt = cx.ir.ty(value).base();
    if let Some(bits) = value.is_const().then(|| cx.ir.const_bits(value)).flatten() {
        if imm32(bits).is_none() && let Some(addr) = cx.be.fp_literal(value) {
            // KFLT bits are already canonical, so the pooled word is the boxed float.
            let e = &mut cx.be.e;
            e.mov_mr(Width::W64, mem, TMP);
            let literal = e.rip(addr).ok_or(AsmError::BranchRange)?;
            e.mov_rm(Width::W64, TMP, literal);
        } else {
            store_const(&mut cx.be.e, mem, bits);
        }
        return Ok(());
    }
    // A boxed float is the `flt` itself unless it may hold a NaN payload (jit-ir.md §2).
    if vt == IrType::FLT && !cx.boxes_payload(value) {
        let src = cx.alloc1(value, FPRS)?;
        cx.be.e.movsd_mr(mem, xmm(src));
        return Ok(());
    }
    if vt == IrType::VAL {
        let src = cx.alloc1(value, GPRS)?;
        cx.be.e.mov_mr(Width::W64, mem, gpr(src));
        return Ok(());
    }
    let boxed = box_alloc(cx, value)?;
    cx.be.e.mov_mr(Width::W64, mem, TMP);
    box_emit(cx, TMP, value, boxed)
}

/// A sequentially consistent access on x86's TSO memory model.
fn atomic(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let op = ins.op();
    let ty = if op == IrOp::ATSTORE { cx.ir.ty(ins.ref2()) } else { ins.t }.base();
    let dst = dest_if_used(cx, r)?;
    if op == IrOp::ATLOAD {
        let mem = mem_operand(cx, ins.ref1(), GPRS)?;
        atomic_load(&mut cx.be.e, ty, dst.map_or(TMP, gpr), mem);
        return Ok(());
    }
    if matches!(op, IrOp::ATCAS | IrOp::ATAND | IrOp::ATOR | IrOp::ATXOR) {
        return atomic_cmpxchg(cx, ins, ty, dst);
    }
    let allow = dst.map_or(GPRS, |dst| GPRS.without(dst));
    let addr = cx.alloc1(ins.ref1(), allow)?;
    let src = gpr(cx.alloc1(ins.ref2(), allow.without(addr))?);
    let dst_reg = dst.map_or(TMP, gpr);
    let mem = Mem::base(gpr(addr), 0);
    let e = &mut cx.be.e;
    if dst.is_some() {
        atomic_result(e, ty, dst_reg, dst_reg);
    }
    let byte = isa::x64::ByteReg::low(dst_reg);
    match (op, ty.width()) {
        (IrOp::ATADD | IrOp::ATSUB, 1) => forms::lock_xadd_rm8_r8(e, mem, byte).expect("low byte register"),
        (IrOp::ATADD | IrOp::ATSUB, 2) => forms::lock_xadd_rm16_r16(e, mem, dst_reg),
        (IrOp::ATADD | IrOp::ATSUB, _) => forms::lock_xadd_rm32_r32(e, mem, dst_reg),
        (_, 1) => forms::xchg_rm8_r8(e, RegMem::Mem(mem), byte).expect("low byte register"),
        (_, 2) => forms::xchg_rm16_r16(e, RegMem::Mem(mem), dst_reg),
        _ => forms::xchg_rm32_r32(e, RegMem::Mem(mem), dst_reg),
    }
    if op == IrOp::ATSUB {
        e.neg_r(Width::W32, dst_reg);
    }
    if dst_reg != src {
        e.mov_rr(Width::W32, dst_reg, src);
    }
    Ok(())
}

/// Compare-and-exchange directly, or in a retry loop for bitwise read-modify-write.
fn atomic_cmpxchg(cx: &mut Cx<'_, '_>, ins: IrIns, ty: IrType, dst: Option<Reg>) -> Result<(), AsmError> {
    if dst != Some(RAX) {
        cx.evict_set(RegSet::single(RAX))?;
    }
    let allow = GPRS.without(RAX);
    let addr = cx.alloc1(ins.ref1(), allow)?;
    let allow = allow.without(addr);
    let op = ins.op();
    let pair = (op == IrOp::ATCAS).then(|| cx.ir.ins(ins.ref2()));
    let (rhs, replacement) = if let Some(pair) = pair {
        let rhs = cx.alloc1(pair.ref1(), allow)?;
        (gpr(rhs), gpr(cx.alloc1(pair.ref2(), allow.without(rhs))?))
    } else {
        (gpr(cx.alloc1(ins.ref2(), allow)?), TMP)
    };
    let e = &mut cx.be.e;
    let mem = Mem::base(gpr(addr), 0);
    let ax = Gpr::RAX;
    if let Some(dst) = dst {
        atomic_result(e, ty, gpr(dst), ax);
    }
    let retry = pair.is_none().then(|| e.jcc32_fixup(Cond::Ne));
    match ty.width() {
        1 => forms::lock_cmpxchg_rm8_r8(e, mem, isa::x64::ByteReg::low(replacement)).expect("low byte register"),
        2 => forms::lock_cmpxchg_rm16_r16(e, mem, replacement),
        _ => forms::lock_cmpxchg_rm32_r32(e, mem, replacement),
    }
    if let Some(retry) = retry {
        let mode = match op { IrOp::ATAND => Alu::And, IrOp::ATOR => Alu::Or, _ => Alu::Xor };
        e.alu_rr(mode, Width::W32, TMP, rhs);
        e.mov_rr(Width::W32, TMP, ax);
        e.fix(retry, e.addr()).map_err(asm_error)?;
        atomic_load(e, ty, ax, mem);
    } else {
        e.mov_rr(Width::W32, ax, rhs);
    }
    Ok(())
}

/// The result of a raw atomic load with the register representation of `ty`.
const fn atomic_load(e: &mut Emitter<'_>, ty: IrType, dst: Gpr, mem: Mem) {
    match ty {
        IrType::U8 => e.movzx_rm(Width::W32, dst, Ext::Byte, mem),
        IrType::U16 => e.movzx_rm(Width::W32, dst, Ext::Word, mem),
        IrType::I32 => e.movsxd_rm(dst, mem),
        _ => e.mov_rm(Width::W32, dst, mem),
    }
}

/// Normalize the old memory word written by an x86 RMW instruction.
fn atomic_result(e: &mut Emitter<'_>, ty: IrType, dst: Gpr, src: Gpr) {
    match ty {
        IrType::U8 => e.movzx_rr(Width::W32, dst, Ext::Byte, src),
        IrType::U16 => e.movzx_rr(Width::W32, dst, Ext::Word, src),
        IrType::I32 => e.movsxd_rr(dst, src),
        _ if dst != src => e.mov_rr(Width::W32, dst, src),
        _ => {}
    }
}

/// `FSTORE`, `ASTORE`, `ISTORE`, `XSTORE`: a boxed value into `Value` memory, raw bits of the
/// field's (or the value's) width otherwise.
fn store(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let value = ins.ref2();
    let vt = cx.ir.ty(value).base();
    let (value_word, width) = match ins.op() {
        IrOp::FSTORE => {
            let field = cx.ir.ins(ins.ref1()).op2;
            let field = Field::from_u16(field).ok_or(AsmError::BadIr("unknown field"))?;
            (field.kind() == FieldKind::Val, field.kind().width())
        }
        IrOp::XSTORE | IrOp::XASTORE => (!vt.is_raw(), vt.width()),
        _ => (true, 8),
    };
    // The value's register first, kept out of the address: allocating it after the address
    // could evict the address's base or index register, which the store still names
    // (chaos's `pixels[i] += 1` stored to the incremented int as an address).
    let needs_gpr = if value_word {
        !value.is_const() && vt != IrType::FLT && !vt.is_prim()
    } else {
        konst(cx.ir, value).is_none()
    };
    let allow = if needs_gpr {
        GPRS.without(cx.alloc1(value, GPRS)?)
    } else {
        GPRS
    };
    let mem = mem_operand(cx, ins.ref1(), allow)?;
    if ins.op() == IrOp::XSTORE && vt == IrType::FLT && !value.is_const() {
        // Raw binary64 bits, a NaN's payload included (jit-ir.md §2).
        let src = cx.alloc1(value, FPRS)?;
        cx.be.e.movsd_mr(mem, xmm(src));
        return Ok(());
    }
    if value_word {
        return store_value(cx, mem, value);
    }
    store_raw(cx, mem, value, width)
}

/// Swaps the boxed words in a half-open range, without a call or safepoint.
fn reverse_list(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let first = cx.alloc1(ins.ref1(), GPRS)?;
    let last = cx.alloc1(ins.ref2(), GPRS.without(first))?;
    let allow = GPRS.without(first).without(last);
    let lo = cx.scratch(allow)?;
    let hi = cx.scratch(allow.without(lo))?;
    let other = gpr(cx.scratch(allow.without(lo).without(hi))?);
    let (lo, hi) = (gpr(lo), gpr(hi));
    let e = &mut cx.be.e;
    let done = e.addr();
    let back = e.jcc32_fixup(Cond::B);
    e.alu_rr(Alu::Cmp, Width::W64, lo, hi);
    let check = e.addr();
    e.alu_ri(Alu::Sub, Width::W64, hi, 8);
    e.alu_ri(Alu::Add, Width::W64, lo, 8);
    e.mov_mr(Width::W64, Mem::base(hi, 0), TMP);
    e.mov_mr(Width::W64, Mem::base(lo, 0), other);
    e.mov_rm(Width::W64, other, Mem::base(hi, 0));
    e.mov_rm(Width::W64, TMP, Mem::base(lo, 0));
    e.fix(back, e.addr()).map_err(asm_error)?;
    e.jmp(check).map_err(asm_error)?;
    e.alu_ri(Alu::Sub, Width::W64, hi, 8);
    // An empty list may have null storage; don't subtract from its end pointer.
    e.jcc(Cond::Ae, done).map_err(asm_error)?;
    e.alu_rr(Alu::Cmp, Width::W64, lo, hi);
    e.mov_rr(Width::W64, hi, gpr(last));
    e.mov_rr(Width::W64, lo, gpr(first));
    Ok(())
}

/// Dense owners need only the ordinary `hdr.aux == 0` test; other layouts use a native stub.
fn list_present(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let owner = cx.alloc1(ins.ref1(), GPRS)?;
    let index = gpr(cx.alloc1(ins.ref2(), GPRS.without(owner))?);
    let owner = gpr(owner);
    let be = &mut cx.be;
    let join = be.e.addr();
    let exit = be.stub_addr(cx.snapno);
    let branch = be.e.jcc32_fixup(Cond::Ne);
    be.e.alu_mi(Alu::Cmp, Width::W32, Mem::base(owner, Field::HdrAux.offset() as i32), 0);
    be.cold_list_checks.push(ColdListPresent { owner, index, exit, join, branch });
    Ok(())
}

struct ColdListPresent {
    owner: Gpr,
    index: Gpr,
    exit: u64,
    join: u64,
    branch: Fixup,
}

impl ColdListPresent {
    fn emit(self, be: &mut X64<'_>) -> Result<(), AsmError> {
        use objects::list;
        let Self { owner, index, exit, join, branch } = self;
        let aux = Mem::base(owner, Field::HdrAux.offset() as i32);
        let cap = Mem::base(owner, Field::ListCap.offset() as i32);
        let items = Mem::base(owner, Field::ListItems.offset() as i32);
        let e = &mut be.e;
        e.jmp(join).map_err(asm_error)?;
        e.jcc(Cond::B, exit).map_err(asm_error)?;
        // Memory BT selects the word with the high bits of the bounded index and
        // tests its low six bits. The entire word is part of the sparse backing.
        forms::bt_rm64_r64(e, RegMem::Mem(Mem::base(TMP, 0)), index);
        e.alu_rm(Alu::Add, Width::W64, TMP, items);
        let bitmap = Mem::index_only(TMP, Scale::S8, (list::BITMAP_PAST_CAP * 8) as i32)
            .expect("index register");
        e.lea(Width::W64, TMP, bitmap);
        e.mov_rm(Width::W64, TMP, cap);
        e.jcc(Cond::E, join).map_err(asm_error)?;
        e.test_mi(Width::W32, aux, list::JS_HOLES as i32);
        e.jcc(Cond::Ne, exit).map_err(asm_error)?;
        e.test_mi(Width::W32, aux, list::JS_LOCKED as i32);
        e.fix(branch, e.addr()).map_err(asm_error)
    }
}

/// A watched owner needs a barrier, unless the boxed RHS of an indexed store is immediate.
fn barrier(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let call = cx.barrier_call(ins)?;
    let gc = Mem::base(gpr(call.owner), Field::HdrGc.offset() as i32);
    let cache = if let (Some(index), Some(base)) = (call.index, cx.card_cache_address()) {
        let mut allow = GPRS.without(call.owner).without(index);
        if let Some(value) = call.value {
            allow = allow.without(value);
        }
        let work = gpr(cx.scratch(allow)?);
        Some((base, work))
    } else {
        None
    };
    defer_call(cx, ColdHelper::Barrier(call, cache));
    cx.be.e.test_mi8(gc, 1);
    Ok(())
}

/// `PROF` (`--cpu-prof`): with the sampler's request pending (`POLL_CPU_PROFILE`), calls
/// [`crate::trace::sample`] for the instruction's site. As in [`barrier`], the cold call saves
/// and restores the call-clobbered registers in use, so the hot path is a `test` and a branch.
fn profile(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let site = cx.input.samples + usize::from(ins.op1) * size_of::<crate::trace::SampleSite>();
    defer_call(cx, ColdHelper::Profile(site));
    let mask = abi::Thread::POLL_CPU_PROFILE as i32;
    cx.be.e.test_mi(Width::W32, Mem::base(TH, TH_POLL), mask);
    Ok(())
}

/// Scratch registers to preserve on a cold edge. Loop invariants not yet allocated at
/// this site are known once the backward pass reaches the loop header.
struct ColdLive {
    at_site: RegSet,
    in_loop: bool,
}

impl ColdLive {
    fn capture(cx: &Cx<'_, '_>) -> Self {
        Self {
            at_site: X64::SCRATCH.minus(cx.free_set()),
            in_loop: cx.loopref.0 != 0 && cx.curins > cx.loopref,
        }
    }

    fn resolve(&self, be: &X64<'_>) -> RegSet {
        if self.in_loop { self.at_site.union(be.loop_live_scratch) } else { self.at_site }
    }
}

enum ColdHelper {
    Barrier(BarrierCall, Option<(usize, Gpr)>),
    Profile(usize),
}

struct ColdCall {
    helper: ColdHelper,
    live: ColdLive,
    branch: Fixup,
    join: u64,
}

/// The hot test falls through to the join; only its taken edge opens a call frame.
fn defer_call(cx: &mut Cx<'_, '_>, helper: ColdHelper) {
    let live = ColdLive::capture(cx);
    let join = cx.be.e.addr();
    let branch = cx.be.e.jcc32_fixup(Cond::Ne);
    cx.be.cold_calls.push(ColdCall { helper, live, branch, join });
}

impl ColdCall {
    fn emit(self, be: &mut X64<'_>) -> Result<(), AsmError> {
        let live = self.live.resolve(be);
        let bytes = (8 * live.len()).next_multiple_of(16) as i32;
        be.e.jmp(self.join).map_err(asm_error)?;
        if bytes != 0 {
            be.e.alu_ri(Alu::Add, Width::W64, SP, bytes);
            save_restore(&mut be.e, live, false);
        }
        let (value, cache) = match self.helper {
            ColdHelper::Barrier(call, cache) => {
                be.call_addr(call.addr)?;
                call.arguments::<X64<'_>>(TMP.code(), |dst, src| {
                    be.e.mov_rr(Width::W64, gpr(dst), gpr(src));
                });
                (call.value, cache.zip(call.index).map(|(cache, index)| (cache, call.owner, index)))
            }
            ColdHelper::Profile(site) => {
                let helper: crate::trace::SampleFn = crate::trace::sample;
                be.call_addr(helper as usize)?;
                let args = X64::ARG_GPR;
                be.e.load_imm(gpr(args[2]), site as u64, false);
                be.e.mov_rr(Width::W64, gpr(args[1]), BASE);
                be.e.mov_rr(Width::W64, gpr(args[0]), TH);
                (None, None)
            }
        };
        if bytes != 0 {
            save_restore(&mut be.e, live, true);
            be.e.alu_ri(Alu::Sub, Width::W64, SP, bytes);
        }
        if let Some(((base, work), owner, index)) = cache {
            dirty_card_test(&mut be.e, base, gpr(owner), gpr(index), work, self.join)?;
        }
        if let Some(value) = value {
            // Even a watched owner needs no indexed barrier for an immediate RHS.
            // Test before touching rsp or the argument registers.
            be.e.jcc(Cond::B, self.join).map_err(asm_error)?;
            be.e.alu_rr(Alu::Cmp, Width::W64, gpr(value), TMP);
            be.tmp_imm(abi::Value::HEAP_MIN);
        }
        be.e.fix(self.branch, be.e.addr()).map_err(asm_error)
    }
}

/// Test the exact packed card tag on the watched path, before saving call registers.
fn dirty_card_test(
    e: &mut Emitter<'_>,
    base: usize,
    owner: Gpr,
    index: Gpr,
    work: Gpr,
    join: u64,
) -> Result<(), AsmError> {
    use gc::Heap;

    let miss = e.addr();
    let shift = Heap::CARD_SHIFT as u8;
    e.jcc(Cond::E, join).map_err(asm_error)?;
    e.alu_rr(Alu::Cmp, Width::W64, TMP, owner);
    e.shift_ri(Shift::Ror, Width::W64, TMP, Heap::CARD_OWNER_SHIFT as u8);
    e.alu_rr(Alu::Xor, Width::W64, TMP, work);
    e.shift_ri(Shift::Shr, Width::W64, work, shift);
    e.mov_rr(Width::W64, work, index);
    e.mov_rm(Width::W64, TMP, Mem::indexed(TMP, work, Scale::S8, 0).expect("GPR index"));
    e.alu_ri(Alu::And, Width::W32, work, Heap::CARD_CACHE_MASK as i32);
    e.shift_ri(Shift::Shr, Width::W64, work, shift);
    e.lea(Width::W64, work, Mem::indexed(index, owner, Scale::S8, 0).expect("GPR index"));
    e.jcc(Cond::E, miss).map_err(asm_error)?;
    e.test_rr(Width::W64, TMP, TMP);
    e.mov_rm(Width::W64, TMP, Mem::base(TMP, 0));
    e.load_imm(TMP, base as u64, false);
    e.jcc(Cond::Ae, miss).map_err(asm_error)?;
    e.alu_ri(Alu::Cmp, Width::W64, index, Heap::CARD_INDEX_LIMIT as i32);
    Ok(())
}

/// Stores (`save`) or loads the registers `live` at `[rsp + 8 * i]`.
fn save_restore(e: &mut Emitter<'_>, live: RegSet, save: bool) {
    for (index, reg) in live.iter().enumerate() {
        let at = Mem::base(SP, 8 * index as i32);
        match (reg >= 32, save) {
            (true, true) => e.movsd_mr(at, xmm(reg)),
            (true, false) => e.movsd_rm(xmm(reg), at),
            (false, true) => e.mov_mr(Width::W64, at, gpr(reg)),
            (false, false) => e.mov_rm(Width::W64, gpr(reg), at),
        }
    }
}

fn clear_roots(e: &mut Emitter<'_>, regs: RegSet, slots: &[u16]) {
    // The conservative collector need not keep the dead objects in these locations.
    for reg in regs.gprs().iter() {
        let r = gpr(reg);
        e.alu_rr(Alu::Xor, Width::W32, r, r);
    }
    for &slot in slots {
        e.mov_mi(Width::W64, spill_mem(slot), 0);
    }
}

/// An allocation the sink pass did not sink (`NEWTUPLE n`, `NEWLIST n`, `NEWOBJ class n`,
/// `NEWITER seq`): a call of the matching helper (`alloc_tuple`, `alloc_list`,
/// `alloc_object`, `new_iter` with the boxed sequence, found by name in the call table) with
/// the pc published. A failure returns `MISSING` with no exception
/// pending: the guarded allocation exits through its snapshot, and the interpreter
/// re-executes the instruction and raises. The result is the object's address. The call is a
/// GC point: live native registers are either preserved by the ABI or saved on the stack
/// where the conservative collector can see them. The heap does not move.
fn allocate(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    if !ins.t.is_guard() {
        return Err(AsmError::BadIr(
            "an allocation the sink pass left needs a guard",
        ));
    }
    let name = match ins.op() {
        IrOp::NEWTUPLE => "alloc_tuple",
        IrOp::NEWLIST => "alloc_list",
        IrOp::NEWDICT => "alloc_dict_fields",
        IrOp::NEWCOMPACTDICT => "alloc_compact_dict",
        IrOp::NEWITER => "new_iter",
        IrOp::NEWSTR => "str_copy",
        IrOp::NEWMETHOD => "new_method",
        IrOp::NEWFUNC => "new_function",
        IrOp::NEWMATCH => "new_match",
        IrOp::NEWOBJ => "alloc_object",
        IrOp::NEWBIGINT => "alloc_bigint",
        IrOp::NEWCELL => "alloc_cell",
        IrOp::NEWTYPED => crate::helpers::info(crate::helpers::constructors::JS_ALLOC_INLINE_TYPED_ARRAY).name,
        IrOp::NEWSTRJOIN => crate::helpers::info(crate::helpers::constructors::JS_ALLOC_INLINE_JOIN).name,
        op => return Err(AsmError::Unsupported(op)),
    };
    let info = *cx
        .input
        .calls
        .iter()
        .find(|info| info.name == name)
        .ok_or_else(|| AsmError::Unsupported(ins.op()))?;
    let dst = dest_if_used(cx, r)?;
    if let Some(dst) = dst && let Some(plan) = inline_alloc_plan(cx.input.alloc, cx.ir, r) {
        return defer_alloc(cx, r, ins, dst, plan, info.addr);
    }
    cx.evict_set(X64::SCRATCH)?;
    // Program order: publish, arguments, call, failure check, the object's address.
    if let Some(dst) = dst {
        let d = gpr(dst);
        cx.be.e.shift_ri(Shift::Shr, Width::W64, d, 17);
        cx.be.e.shift_ri(Shift::Shl, Width::W64, d, 17);
        X64::mov(cx, dst, RAX);
    }
    guard(cx, Cond::E)?;
    cx.be.e.alu_rr(Alu::Cmp, Width::W64, gpr(RAX), TMP);
    cx.be.tmp_imm(VALUE_MISSING);
    if ins.op() == IrOp::NEWDICT {
        let pairs = crate::ir::sunk::dict_fields(cx.ir, ins)
            .ok_or(AsmError::BadIr("invalid dictionary recipe"))?;
        for slot in 1..=2 * ins.op2 {
            cx.be.e.mov_mi(Width::W64, spill_mem(slot), 0);
        }
        X64::call(cx, info.addr)?;
        cx.be.e.mov_ri32(Gpr::RDX, u32::from(ins.op2));
        cx.be.e.lea(Width::W64, Gpr::RSI, spill_mem(1));
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
        for (index, src) in pairs.into_iter().flat_map(|(key, value)| [key, value]).enumerate() {
            cx.be.e.mov_mr(Width::W64, spill_mem((index + 1) as u16), TMP);
            box_into(cx, TMP, src)?;
        }
        cx.clear_dead_roots();
        publish(cx, r);
        return Ok(());
    }
    X64::call(cx, info.addr)?;
    if ins.op() == IrOp::NEWCOMPACTDICT {
        let template = cx.ir.const_bits(ins.ref1()).ok_or(AsmError::BadIr("missing JS template"))?;
        cx.be.e.load_imm(Gpr::RSI, template, true);
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
    } else if ins.op() == IrOp::NEWCELL {
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
    } else if matches!(ins.op(), IrOp::NEWITER | IrOp::NEWSTR) {
        // `new_iter`/`str_copy(th, source)`: the source boxed, TH from its register.
        cx.call_arguments(&[ins.ref1()], info.args)?;
    } else if ins.op() == IrOp::NEWMETHOD {
        cx.call_arguments(&[ins.ref1(), ins.ref2()], info.args)?;
    } else if ins.op() == IrOp::NEWFUNC {
        // `new_function(th, code, spec, parent, w0, w1)` from the argument chain.
        let args = crate::ir::sunk::format_args(cx.ir, ins.ref1())
            .ok_or(AsmError::BadIr("bad NEWFUNC arguments"))?;
        cx.call_arguments(&args, info.args)?;
    } else if ins.op() == IrOp::NEWMATCH {
        // `new_match(th, payload, subject, last_index)` from the argument chain.
        let args = crate::ir::sunk::match_args(cx.ir, ins.ref1())
            .ok_or(AsmError::BadIr("bad NEWMATCH arguments"))?;
        cx.call_arguments(&args, info.args)?;
    } else {
        let (count, class) = match ins.op() {
            IrOp::NEWOBJ | IrOp::NEWTYPED | IrOp::NEWSTRJOIN => (ins.op2, Some(ins.ref1())),
            IrOp::NEWBIGINT => (0, Some(ins.ref1())),
            _ => (ins.op1, None),
        };
        match class {
            // `alloc_bigint(th, class)` ignores the count register.
            Some(class) => {
                cx.be.e.mov_ri32(Gpr::RDX, u32::from(count));
                cx.left(6, class)?;
            }
            None => cx.be.e.mov_ri32(Gpr::RSI, u32::from(count)),
        }
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
    }
    publish(cx, r);
    Ok(())
}

/// State for the sparse-slot pop and helper refill, emitted below the trace entry.
struct ColdAlloc {
    plan: InlineAlloc,
    object: Gpr,
    cursor: Option<Gpr>,
    live: ColdLive,
    clear_regs: RegSet,
    clear_slots: Vec<u16>,
    pc: u64,
    helper: usize,
    args: (Option<u64>, Option<u64>),
    branch: Fixup,
    init: u64,
    join: u64,
    exit: u64,
}

fn defer_alloc(
    cx: &mut Cx<'_, '_>,
    r: IrRef,
    ins: IrIns,
    dst: Reg,
    plan: InlineAlloc,
    helper: usize,
) -> Result<(), AsmError> {
    let class_ref = matches!(ins.op(), IrOp::NEWOBJ | IrOp::NEWTYPED | IrOp::NEWSTRJOIN).then(|| ins.ref1());
    let header_ref = cx.alloc_word_ref(plan.header[1]);
    let cursor_ref = cx.alloc_cursor_ref(plan.cursor);
    let mut allow = GPRS.without(dst);
    let mut hoist = |r| -> Result<Gpr, AsmError> {
        let reg = cx.alloc1(r, allow)?;
        allow = allow.without(reg);
        Ok(gpr(reg))
    };
    let class = class_ref.map(&mut hoist).transpose()?;
    let hdr1 = header_ref.map(&mut hoist).transpose()?;
    let cursor = cursor_ref.map(hoist).transpose()?;

    let live = ColdLive::capture(cx);
    let (clear_regs, clear_slots) = cx.dead_roots();
    let pc = cx.input.code_addr.wrapping_add(4 * u64::from(cx.publish_pc(r)));
    let args = match ins.op() {
        IrOp::NEWCELL => (None, None),
        IrOp::NEWCOMPACTDICT => (Some(cx.ir.const_bits(ins.ref1())
            .ok_or(AsmError::BadIr("missing JS template"))?), None),
        IrOp::NEWOBJ | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN => {
            let class = konst(cx.ir, ins.ref1()).ok_or(AsmError::BadIr("missing allocation class"))?;
            (Some(class), (ins.op() != IrOp::NEWBIGINT).then_some(u64::from(ins.op2)))
        }
        _ => (Some(u64::from(ins.op1)), None),
    };
    let object = gpr(dst);
    let e = &mut cx.be.e;
    let join = e.addr();
    init_alloc(e, &plan, object, class, hdr1)?;
    let init = e.addr();
    let bytes = i32::try_from(plan.bytes).map_err(|_| AsmError::BadIr("slot size"))?;
    let at = cursor.unwrap_or(TMP);
    let top = Mem::base(at, gc::Cursor::TOP_OFFSET as i32);
    if cursor.is_some() {
        e.mov_mr(Width::W64, top, TMP);
        e.lea(Width::W64, TMP, Mem::base(object, bytes));
    } else {
        e.alu_mi(Alu::Add, Width::W64, top, bytes);
    }
    let branch = e.jcc32_fixup(Cond::Ae);
    e.alu_rm(Alu::Cmp, Width::W64, object, Mem::base(at, gc::Cursor::LIMIT_OFFSET as i32));
    e.mov_rm(Width::W64, object, top);
    if cursor.is_none() {
        e.load_imm(TMP, plan.cursor, true);
    }
    let exit = cx.be.stub_addr(cx.snapno);
    cx.be.cold_allocs.push(ColdAlloc {
        plan, object, cursor, live, clear_regs, clear_slots, pc, helper, args,
        branch, init, join, exit,
    });
    Ok(())
}

fn init_alloc(
    e: &mut Emitter<'_>,
    plan: &InlineAlloc,
    object: Gpr,
    class: Option<Gpr>,
    hdr1: Option<Gpr>,
) -> Result<(), AsmError> {
    // The payload (a tuple's length and `None` items; an instance's `None` slots and
    // `UNBOUND` fields).
    for run in plan.payload.iter().rev().filter(|run| run.count != 0) {
        let imm = imm32(run.word).filter(|_| !run.relative);
        for index in (0..u32::from(run.count)).rev() {
            let offset = i32::try_from(run.offset + 8 * index)
                .map_err(|_| AsmError::BadIr("payload offset"))?;
            let mem = Mem::base(object, offset);
            if let Some(k) = imm {
                e.mov_mi(Width::W64, mem, k);
            } else {
                e.mov_mr(Width::W64, mem, TMP);
            }
        }
        // Set up the source once for the whole run (e.g. None in every tuple item).
        if run.relative {
            let delta = i32::try_from(run.word).map_err(|_| AsmError::BadIr("payload offset"))?;
            e.lea(Width::W64, TMP, Mem::base(object, delta));
        } else if imm.is_none() {
            e.load_imm(TMP, run.word, true);
        }
    }
    // The header.
    for (index, reg) in [(1, hdr1), (0, class)] {
        let at = Mem::base(object, 8 * index);
        if let Some(reg) = reg {
            e.mov_mr(Width::W64, at, reg);
        } else {
            store_const(e, at, plan.header[index as usize]);
        }
    }
    Ok(())
}

impl ColdAlloc {
    /// Restores the trace stack and live registers before joining or exiting on failure.
    fn emit(self, be: &mut X64<'_>) -> Result<(), AsmError> {
        let ret = gpr(RAX);
        let saved = self.live.resolve(be);
        let result = if saved.contains(RAX) { TMP } else { ret };
        let bytes = (8 * saved.len()).next_multiple_of(16) as i32;
        let e = &mut be.e;
        e.jmp(self.join).map_err(asm_error)?;
        e.shift_ri(Shift::Shr, Width::W64, self.object, 17);
        e.shift_ri(Shift::Shl, Width::W64, self.object, 17);
        if self.object != result {
            e.mov_rr(Width::W64, self.object, result);
        }
        e.jcc(Cond::E, self.exit).map_err(asm_error)?;
        if bytes != 0 {
            // LEA keeps the flags from the allocation failure check intact.
            e.lea(Width::W64, SP, Mem::base(SP, bytes));
            save_restore(e, saved, false);
        }
        if result != ret {
            e.mov_rr(Width::W64, result, ret);
        }
        e.alu_rr(Alu::Cmp, Width::W64, ret, TMP);
        e.load_imm(TMP, VALUE_MISSING, true);
        be.call_addr(self.helper)?;

        let e = &mut be.e;
        if let Some(second) = self.args.1 {
            e.load_imm(Gpr::RDX, second, true);
        }
        if let Some(first) = self.args.0 {
            e.load_imm(Gpr::RSI, first, true);
        }
        e.mov_rr(Width::W64, Gpr::RDI, TH);
        if bytes != 0 {
            if saved.len() % 2 != 0 {
                e.mov_mi(Width::W64, Mem::base(SP, bytes - 8), 0);
            }
            save_restore(e, saved, true);
            e.alu_ri(Alu::Sub, Width::W64, SP, bytes);
        }
        clear_roots(e, self.clear_regs, &self.clear_slots);
        publish_state(e, self.pc);
        let refill = e.addr();
        self.sparse(e, be.bmi1, refill, saved)?;
        e.fix(self.branch, e.addr()).map_err(asm_error)
    }

    fn sparse(
        &self, e: &mut Emitter<'_>, bmi1: Option<Bmi1>, refill: u64, saved: RegSet,
    ) -> Result<(), AsmError> {
        let mut scratch = [Gpr::RAX, Gpr::RDX, Gpr::RSI]
            .into_iter()
            .filter(|&reg| reg != self.object && Some(reg) != self.cursor);
        let cursor = self.cursor.or_else(|| scratch.next())
            .ok_or(AsmError::BadIr("no sparse cursor register"))?;
        let word = scratch.next().ok_or(AsmError::BadIr("no sparse bitmap register"))?;
        let temps = [word, cursor];
        let live = temps.into_iter().filter(|&reg| {
            Some(reg) != self.cursor && saved.contains(reg.code())
        });
        let free = Mem::base(cursor, gc::Cursor::FREE_OFFSET as i32);
        let bytes = i32::try_from(self.plan.bytes).map_err(|_| AsmError::BadIr("slot size"))?;
        e.jmp(self.init).map_err(asm_error)?;
        for reg in live.clone() {
            e.pop_r(reg);
        }
        e.alu_rm(Alu::Add, Width::W64, self.object, Mem::base(cursor, gc::Cursor::WORD_BASE_OFFSET as i32));
        e.imul_rri(Width::W64, self.object, self.object, bytes);
        for offset in [gc::Cursor::RELEASE_WORD_OFFSET, gc::Cursor::ALLOC_WORD_OFFSET] {
            if offset == gc::Cursor::ALLOC_WORD_OFFSET || self.plan.release {
                // The index is in 0..64: BTS updates only the selected bitmap word.
                forms::bts_rm64_r64(e, RegMem::Mem(Mem::base(word, 0)), self.object);
                e.mov_rm(Width::W64, word, Mem::base(cursor, offset as i32));
            }
        }
        e.mov_mr(Width::W64, free, TMP);
        if let Some(bmi1) = bmi1 {
            e.blsr(bmi1, Width::W64, TMP, TMP);
            e.tzcnt_rr(bmi1, Width::W64, self.object, TMP);
        } else {
            e.alu_rr(Alu::And, Width::W64, TMP, word);
            e.lea(Width::W64, word, Mem::base(TMP, -1));
            e.bsf(Width::W64, self.object, TMP);
        }
        e.mov_rm(Width::W64, TMP, free);
        if self.cursor.is_none() {
            e.mov_rr(Width::W64, cursor, TMP);
        }
        for reg in live.rev() {
            e.push_r(reg);
        }
        let source = self.cursor.unwrap_or(TMP);
        e.jcc(Cond::E, refill).map_err(asm_error)?;
        e.alu_mi(Alu::Cmp, Width::W64, Mem::base(source, gc::Cursor::FREE_OFFSET as i32), 0);
        Ok(())
    }
}

/// Publishes `th.pc` (`Asm::publish_pc`: the pc of the snapshot in effect at `r`, or the loop
/// frame's call instruction inside inlined frames) and `th.base` (the loop BASE) before a
/// helper that may allocate or raise (jit-ir.md §6).
fn publish(cx: &mut Cx<'_, '_>, r: IrRef) {
    let pc = cx.publish_pc(r);
    let pc_addr = cx.input.code_addr.wrapping_add(4 * u64::from(pc));
    publish_state(&mut cx.be.e, pc_addr);
}

fn publish_state(e: &mut Emitter<'_>, pc_addr: u64) {
    let base_at = Mem::base(TH, Field::ThBase.offset() as i32);
    let pc_at = Mem::base(TH, Field::ThPc.offset() as i32);
    e.mov_mr(Width::W64, base_at, BASE);
    e.mov_mr(Width::W64, pc_at, TMP);
    e.load_imm(TMP, pc_addr, true);
}

/// The displacement of slot `slot` from BASE.
fn slot_disp(slot: u32) -> Result<i32, AsmError> {
    u16::try_from(slot)
        .map(|slot| 8 * i32::from(slot))
        .map_err(|_| AsmError::Unsupported(IrOp::CALLG))
}

/// `CALLG k` (jit-ir.md §5.5): writes the snapshot back (the headers of its inlined frames
/// too), publishes the pc, steps one instruction in the interpreter and leaves through the
/// step exit unless the step ended at the next instruction boundary.
fn step(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let info = *cx
        .input
        .calls
        .get(STEP_CALL)
        .filter(|info| info.name == "step")
        .ok_or(AsmError::BadIr("no step helper in the call table"))?;
    let pc = konst(cx.ir, ins.ref1()).ok_or(AsmError::BadIr("CALLG without a pc"))?;
    let pc_addr = cx.input.code_addr.wrapping_add(4 * pc);
    cx.evict_set(X64::SCRATCH)?;
    let step_exit = cx.be.stub_addr(cx.be.step_exit);
    cx.be.e.jcc32(Cond::Ne, step_exit).map_err(asm_error)?;
    // `STEP_EXIT` is `u64::MAX`: `cmp rax, -1`.
    cx.be.e.alu_ri(
        Alu::Cmp,
        Width::W64,
        gpr(RAX),
        vm::jit_api::STEP_EXIT as i64 as i32,
    );
    let snapno = cx.snapno;
    if let Some(frames) = cx.step_frames(snapno)? {
        // The step runs in the innermost inlined frame: `x2_jit_step_frames(th, pc, base,
        // next, frames, top)` after the frames' header words are written (it publishes the
        // pair).
        let pc_addr = frames.code_addr.wrapping_add(4 * pc);
        let next = pc_addr.wrapping_add(4 * u64::from(ins.op2));
        X64::call(cx, crate::exit::x2_jit_step_frames as *const () as usize)?;
        cx.be
            .e
            .lea(Width::W64, Gpr::R9, Mem::base(BASE, slot_disp(frames.top)?));
        cx.be.e.load_imm(Gpr::R8, frames.frames, true);
        cx.be.e.load_imm(Gpr::RCX, next, true);
        cx.be
            .e
            .lea(Width::W64, Gpr::RDX, Mem::base(BASE, slot_disp(frames.base_slot)?));
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
        cx.be.e.load_imm(Gpr::RSI, pc_addr, true);
        for &(slot, caller) in &frames.links {
            cx.be
                .e
                .mov_mr(Width::W64, Mem::base(BASE, slot_disp(slot)?), TMP);
            cx.be
                .e
                .lea(Width::W64, TMP, Mem::base(BASE, slot_disp(caller)?));
        }
        for &(slot, bits) in &frames.words {
            cx.be
                .e
                .mov_mr(Width::W64, Mem::base(BASE, slot_disp(slot)?), TMP);
            cx.be.e.load_imm(TMP, bits, true);
        }
    } else {
        X64::call(cx, info.addr)?;
        let (rdi, rsi, rdx) = (Gpr::RDI, Gpr::RSI, Gpr::RDX);
        cx.be.e.mov_rr(Width::W64, rdx, BASE);
        cx.be.e.mov_rr(Width::W64, rdi, TH);
        cx.be.e.mov_mr(
            Width::W64,
            Mem::base(TH, Field::ThBase.offset() as i32),
            BASE,
        );
        cx.be
            .e
            .mov_mr(Width::W64, Mem::base(TH, Field::ThPc.offset() as i32), rsi);
        cx.be.e.load_imm(rsi, pc_addr, true);
    }
    for (slot, value) in cx.snapshot_stores(snapno)? {
        let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
        store_value(cx, slot_mem(slot), value)?;
    }
    Ok(())
}

/// A general-purpose register a fast exit block or a side trace's head may load an object's
/// address into, beside `r11`: one no location of `snapshot` names (rbp when free); `None`
/// when the snapshot names every allocatable one.
fn exit_scratch(snapshot: &crate::trace::ExitSnapshot) -> Option<Gpr> {
    use crate::trace::Loc;
    let mut taken = RegSet::EMPTY;
    let mut note = |loc: Loc| {
        if let Loc::Gpr(reg) = loc {
            taken = taken.with(reg);
        }
    };
    for entry in &snapshot.entries {
        note(entry.loc);
    }
    for store in &snapshot.stores {
        note(store.object);
        note(store.value);
    }
    for generator in &snapshot.generators {
        note(generator.object.loc);
        for slot in &generator.slots {
            note(slot.loc);
        }
    }
    if !taken.contains(Gpr::RBP.code()) {
        return Some(Gpr::RBP);
    }
    RegSet(target::ALLOCATABLE_GPRS.0)
        .minus(taken)
        .top()
        .map(gpr)
}

/// The inlined generator frames of a seeded side trace's parent exit at the trace head
/// (docs/contracts/jit.md §11 step C), emitted backwards; in program order, after the frame
/// slots: each generator's image slots and image top (no pc, state or sent-value slot: the
/// generators stay virtual in the side trace), then the write barrier of each generator whose
/// `WATCH` bit is set. The barrier calls come after every store, so no parent register is
/// needed across them (the side trace loads everything from memory); the objects are saved in
/// a 16-byte-aligned area below the stack pointer first, as the calls clobber `TMP` and the
/// argument registers.
fn generator_head(
    cx: &mut Cx<'_, '_>,
    generators: &[crate::trace::GenRecord],
    scratch: Gpr,
) -> Result<(), AsmError> {
    let barrier = cx
        .input
        .calls
        .get(BARRIER_CALL)
        .filter(|info| info.name == "barrier")
        .ok_or(AsmError::BadIr("no barrier helper in the call table"))?
        .addr;
    let reserve = i32::try_from(8 * generators.len().next_multiple_of(2))
        .map_err(|_| AsmError::BadIr("too many generator frames"))?;
    cx.be.e.alu_ri(Alu::Add, Width::W64, SP, reserve);
    for index in (0..generators.len()).rev() {
        let saved = Mem::base(SP, 8 * index as i32);
        let next = cx.be.e.addr();
        X64::call(cx, barrier)?;
        // `barrier(th, owner)`: the thread first, the object second (program order).
        cx.be.e.mov_rr(Width::W64, Gpr::RSI, scratch);
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
        cx.be.e.jcc(Cond::E, next).map_err(asm_error)?;
        cx.be
            .e
            .test_mi8(Mem::base(scratch, Field::HdrGc.offset() as i32), 1);
        cx.be.e.mov_rm(Width::W64, scratch, saved);
    }
    for (index, generator) in generators.iter().enumerate().rev() {
        cx.be
            .e
            .mov_mr(Width::W64, Mem::base(SP, 8 * index as i32), TMP);
        object_to_reg_shifted(&mut cx.be.e, TMP, &generator.object, reserve)?;
    }
    cx.be.e.alu_ri(Alu::Sub, Width::W64, SP, reserve);
    for generator in generators.iter().rev() {
        // (Its wide slots are written by the unsink call, which may make a big int.)
        generator_image(&mut cx.be.e, generator, true, scratch)?;
    }
    Ok(())
}

/// The object of a delayed store as a restore entry (its location; masked as a `Value`).
const fn store_object(store: &crate::trace::StoreRecord) -> crate::trace::RestoreEntry {
    crate::trace::RestoreEntry {
        slot: 0,
        ty: crate::trace::BoxType::Value,
        loc: store.object,
    }
}

/// The value of a delayed store as a restore entry and the target's byte offset in its
/// object, for machine code that writes it: a `Field` of a 64-bit kind or an `Inline` value,
/// neither a sunk object nor a wide int (`compile.rs` gives other stores no fast block, and a
/// head refuses them).
fn store_parts(
    store: &crate::trace::StoreRecord,
) -> Result<(crate::trace::RestoreEntry, i32, bool), AsmError> {
    use crate::ir::sunk::SunkTarget;
    use crate::trace::{BoxType, Loc, RestoreEntry};
    if matches!(store.value, Loc::Sunk(_)) || matches!(store.object, Loc::Sunk(_)) {
        return Err(AsmError::BadIr("delayed store of a sunk object"));
    }
    if store.ty == Some(BoxType::Wide) {
        return Err(AsmError::BadIr("delayed store of a wide int"));
    }
    let (offset, indirect) = match store.target {
        SunkTarget::Field(field)
            if matches!(
                field.kind(),
                FieldKind::Val | FieldKind::U64 | FieldKind::Ptr
            ) =>
        {
            (field.offset(), false)
        }
        SunkTarget::Inline(index) => (crate::ir::field::inline_value_offset(index), false),
        SunkTarget::DictInline(slot) => (Field::DictInlineValues.offset() + 8 * u32::from(slot), false),
        SunkTarget::DictWord(word) => (8 * u32::from(word), true),
        _ => return Err(AsmError::BadIr("delayed store target")),
    };
    let offset = i32::try_from(offset).map_err(|_| AsmError::BadIr("store offset"))?;
    let value = RestoreEntry {
        slot: 0,
        ty: store.ty.unwrap_or(BoxType::Value),
        loc: store.value,
    };
    Ok((value, offset, indirect))
}

/// One store a side trace's parent exit delayed (jit-ir.md §5.10), at the trace head (emitted
/// backwards): in program order the object's address into `scratch` ([`exit_scratch`]), the
/// value boxed through `r11` into the target. The barrier follows later ([`store_barriers`]).
fn delayed_store(
    cx: &mut Cx<'_, '_>,
    store: &crate::trace::StoreRecord,
    scratch: Gpr,
) -> Result<(), AsmError> {
    let (value, offset, indirect) = store_parts(store)?;
    fast_restore_at(&mut cx.be.e, &value, Mem::base(scratch, offset))?;
    if indirect {
        cx.be.e.mov_rm(
            Width::W64,
            scratch,
            Mem::base(scratch, Field::DictEntries.offset() as i32),
        );
    }
    object_to_reg(&mut cx.be.e, scratch, &store_object(store))
}

/// The write barriers of the objects the delayed stores of a side trace's parent exit wrote
/// (emitted backwards), the last thing a head does: each object's address is saved in a
/// 16-byte-aligned area below the stack pointer first (its location may be a register the
/// barrier calls clobber), then each whose `WATCH` bit is set gets the barrier helper.
fn store_barriers(
    cx: &mut Cx<'_, '_>,
    stores: &[crate::trace::StoreRecord],
    scratch: Gpr,
) -> Result<(), AsmError> {
    let barrier = cx
        .input
        .calls
        .get(BARRIER_CALL)
        .filter(|info| info.name == "barrier")
        .ok_or(AsmError::BadIr("no barrier helper in the call table"))?
        .addr;
    let count = stores.iter().filter(|store| store.needs_barrier()).count();
    if count == 0 {
        return Ok(());
    }
    let reserve = i32::try_from(8 * count.next_multiple_of(2))
        .map_err(|_| AsmError::BadIr("too many delayed stores"))?;
    cx.be.e.alu_ri(Alu::Add, Width::W64, SP, reserve);
    for index in (0..count).rev() {
        let saved = Mem::base(SP, 8 * index as i32);
        let next = cx.be.e.addr();
        X64::call(cx, barrier)?;
        // `barrier(th, owner)`: the thread first, the object second (program order).
        cx.be.e.mov_rr(Width::W64, Gpr::RSI, scratch);
        cx.be.e.mov_rr(Width::W64, Gpr::RDI, TH);
        cx.be.e.jcc(Cond::E, next).map_err(asm_error)?;
        cx.be
            .e
            .test_mi8(Mem::base(scratch, Field::HdrGc.offset() as i32), 1);
        cx.be.e.mov_rm(Width::W64, scratch, saved);
    }
    for (index, store) in stores
        .iter()
        .filter(|store| store.needs_barrier())
        .enumerate()
    {
        cx.be
            .e
            .mov_mr(Width::W64, Mem::base(SP, 8 * index as i32), TMP);
        object_to_reg_shifted(&mut cx.be.e, TMP, &store_object(store), reserve)?;
    }
    cx.be.e.alu_ri(Alu::Sub, Width::W64, SP, reserve);
    Ok(())
}

/// One value of a side trace's parent exit, stored into its slot at the trace head.
fn parent_store(cx: &mut Cx<'_, '_>, entry: &crate::trace::RestoreEntry) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    if matches!(entry.loc, Loc::Sunk(_)) {
        // Materialised and stored by `head_unsink`, before every other store.
        return Ok(());
    }
    if entry.ty == BoxType::Wide {
        // Boxed (an immediate or a new big int) and stored by `head_unsink`.
        return Ok(());
    }
    let slot = u16::try_from(entry.slot).map_err(|_| AsmError::BadIr("slot out of range"))?;
    let mem = slot_mem(slot);
    if let Loc::Const(bits) = entry.loc {
        store_const(&mut cx.be.e, mem, crate::exit::box_value(bits, entry.ty).to_bits());
        return Ok(());
    }
    if entry.ty == BoxType::Float {
        // The parent's `flt` may hold a NaN payload: boxed like an exit's (jit-ir.md §2).
        return fast_restore_at(&mut cx.be.e, entry, mem);
    }
    cx.be.e.mov_mr(Width::W64, mem, TMP);
    match entry.ty {
        BoxType::Int => {
            cx.be.e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            cx.be.e.alu_ri(Alu::Or, Width::W64, TMP, TAG17_INT);
        }
        BoxType::I32 => {
            cx.be.e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            cx.be.e.alu_ri(Alu::Or, Width::W64, TMP, TAG17_INT);
            cx.be.e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
            cx.be.e.movsxd_rr(TMP, TMP);
        }
        BoxType::Bool => {
            cx.be.e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            cx.be
                .e
                .alu_ri(Alu::Or, Width::W64, TMP, tag17(IrType::BOOL).unwrap_or(0));
            cx.be.e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
        }
        BoxType::Ptr(kind) => {
            let tag = IrType::of_heap_kind(kind)
                .and_then(tag17)
                .ok_or(AsmError::BadIr("unboxable parent value"))?;
            cx.be.e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            cx.be.e.alu_ri(Alu::Or, Width::W64, TMP, tag);
            cx.be.e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
        }
        BoxType::Value | BoxType::Float | BoxType::Wide => {}
    }
    match entry.loc {
        Loc::Gpr(index) => cx.be.e.mov_rr(Width::W64, TMP, gpr(index)),
        Loc::Fpr(index) => cx.be.e.movq_rx(TMP, xmm(index)),
        Loc::Spill(slot) => cx.be.e.mov_rm(
            Width::W64,
            TMP,
            Mem::base(SP, SPILL_BYTES * i32::from(slot)),
        ),
        Loc::Const(_) | Loc::Sunk(_) => {}
    }
    Ok(())
}

// ── entry points ────────────────────────────────────────────────────────────────────

/// Assembles `ir` into `buffer` for trace `trace_id`.
///
/// Byte 0 of `buffer` executes at `origin` and the code ends at the buffer's end. Returns the
/// result (its `start` is the entry) and the offset of exit stub 0 from the trace's first
/// byte.
///
/// # Errors
/// The assembler's reason for giving the trace up.
pub fn assemble_into(
    ir: &mut IrBuf,
    buffer: &mut [u8],
    origin: u64,
    trace_id: u32,
    input: Input<'_>,
) -> Result<(Assembled, usize), AsmError> {
    let handler = crate::entry::exit_handler_address() as u64;
    let backend = X64::new(buffer, origin, trace_id, handler, CpuFeatures::detect());
    let (assembled, backend) = assemble(ir, backend, input)?;
    let stubs = backend.stubs().checked_sub(assembled.code_start)
        .ok_or(AsmError::BadIr("exit stubs before the code"))?;
    Ok((assembled, stubs))
}

/// The bytes that send exit `exitno` of a trace to `target` instead of the exit handler
/// (LuaJIT `lj_asm_patchexit`).
///
/// Exit stub `exitno` (at `stubs + 10 * exitno` in `code`, which executes at `origin`) becomes
/// `jmp rel32 target`; every guard of that exit branches to the stub, so all of them reach
/// `target`. Returns `(offset in code, bytes)` for the engine to write through its patch
/// guard.
///
/// # Errors
/// [`AsmError::BranchRange`] when `target` is beyond ±2 GiB of the stub.
pub fn patch_exit(
    origin: u64,
    stubs: usize,
    exitno: u32,
    target: u64,
) -> Result<Vec<(usize, [u8; 5])>, AsmError> {
    let stub = stubs + target::EXIT_STUB_BYTES * exitno as usize;
    Ok(vec![(stub, patch_fast_tail(origin.wrapping_add(stub as u64), target)?)])
}

/// Retargets a fast exit block's `jmp rel32` tail to `target`.
///
/// # Errors
/// [`AsmError::BranchRange`] when `target` is out of `rel32` range.
pub fn patch_fast_tail(tail: u64, target: u64) -> Result<[u8; 5], AsmError> {
    let mut bytes = [0; 5];
    Emitter::new(&mut bytes, tail).jmp32(target).map_err(asm_error)?;
    Ok(bytes)
}

/// Bytes the entry trampoline reserves below its saved registers: the spill area and the
/// alignment word.
const ENTRY_FRAME_RESERVE: i32 = crate::entry::SPILL_BYTES as i32 + 8;

/// Emit one detached restore block and return its offset and patchable tail address.
pub fn fast_exit(
    buffer: &mut [u8], origin: u64, input: super::FastExit<'_>,
) -> Result<(usize, u64), AsmError> {
    let super::FastExit { snapshot, id, stub, counter, code_addr, barrier } = input;
    let trace = i32::try_from(id.trace).map_err(|_| AsmError::BadIr("trace id"))?;
    let exitno = id.exit;
    // The patch replaces only `push imm32`; the following jump to the common handler stays.
    let common = stub.as_ptr().addr() as u64 + 5;
    let mut e = Emitter::new(buffer, origin);
    // Objects' addresses go through a register no restored location names; an exit
    // whose snapshot names every one keeps the handler (no block, no tail).
    let scratch = if snapshot.stores.is_empty() && snapshot.generators.is_empty() {
        Gpr::RBP
    } else {
        match exit_scratch(snapshot) {
            Some(scratch) => scratch,
            None => return Err(AsmError::BadIr("no fast exit scratch register")),
        }
    };
    // Return EXIT_CONTINUE from the trampoline frame.
    e.ret();
    for reg in [Gpr::RBP, Gpr::RBX, Gpr::R12, Gpr::R13, Gpr::R14, Gpr::R15] {
        e.pop_r(reg);
    }
    e.alu_ri(Alu::Add, Width::W64, SP, ENTRY_FRAME_RESERVE);
    e.mov_ri_sx(Gpr::RAX, vm::jit_api::EXIT_CONTINUE as i64 as i32);
    let epilogue = e.addr();
    // The slow path: the stub's original code.
    e.jmp(common).map_err(asm_error)?;
    e.push_i32(exitno as i32);
    let slow = e.addr();
    e.jmp32(epilogue).map_err(asm_error)?;
    let tail = e.addr();
    // Publish the resume point: the innermost frame's base and pc.
    let th_base = Mem::base(TH, Field::ThBase.offset() as i32);
    let pc_addr = match snapshot.frames.last() {
        None => {
            e.mov_mr(Width::W64, th_base, BASE);
            // Inside inlined generator bodies: the loop frame's `ITER_NEXT` resumes the
            // chain.
            let resume = snapshot
                .generators
                .first()
                .map_or(snapshot.pc, |generator| generator.resume);
            code_addr.wrapping_add(4 * u64::from(resume))
        }
        Some(frame) => {
            e.mov_mr(Width::W64, th_base, TMP);
            e.lea(
                Width::W64,
                TMP,
                Mem::base(BASE, slots_disp(frame.base_slot)?),
            );
            frame.function.code()
                .ok_or(AsmError::BadIr("frame of a non-function"))?
                .at(snapshot.pc)
                .addr() as u64
        }
    };
    e.mov_mr(Width::W64, Mem::base(TH, Field::ThPc.offset() as i32), TMP);
    e.load_imm(TMP, pc_addr, true);
    // Raise the high-water mark to the snapshot's top.
    let high_water = Mem::base(TH, Field::ThHighWater.offset() as i32);
    let raised = e.addr();
    e.mov_mr(Width::W64, high_water, TMP);
    e.jcc(Cond::Be, raised).map_err(asm_error)?;
    e.alu_rm(Alu::Cmp, Width::W64, TMP, high_water);
    let top = i32::try_from(8 * u64::from(snapshot.top))
        .map_err(|_| AsmError::BadIr("snapshot top out of range"))?;
    e.lea(Width::W64, TMP, Mem::base(BASE, top));
    // The inlined frames: their headers and the depth.
    if !snapshot.frames.is_empty() {
        let depth = i32::try_from(snapshot.frames.len())
            .map_err(|_| AsmError::BadIr("too many frames"))?;
        let th_depth = Mem::base(TH, Field::ThDepth.offset() as i32);
        e.alu_mi(Alu::Add, Width::W32, th_depth, depth);
        frame_headers(&mut e, &snapshot.frames, code_addr)?;
    }
    // Inlined generator frames (as `exit::restore_generator`), after the slots.
    for generator in snapshot.generators.iter().rev() {
        fast_generator(&mut e, generator, scratch)?;
    }
    // The restored slots (the unsink call wrote the sunk objects').
    for entry in &snapshot.entries {
        if !matches!(entry.loc, crate::trace::Loc::Sunk(_)) {
            fast_restore(&mut e, entry)?;
        }
    }
    // The delayed stores (jit-ir.md §5.10), before the slots: their objects are not
    // watched (checked below), so they need no barrier. (The unsink call made those
    // naming a sunk object.)
    for store in snapshot
        .stores
        .iter()
        .rev()
        .filter(|store| !store.names_sunk())
    {
        let (value, offset, indirect) = store_parts(store)?;
        fast_restore_at(&mut e, &value, Mem::base(scratch, offset))?;
        if indirect {
            e.mov_rm(
                Width::W64,
                scratch,
                Mem::base(scratch, Field::DictEntries.offset() as i32),
            );
        }
        object_to_reg(&mut e, scratch, &store_object(store))?;
    }
    // A generator or a delayed store's object whose write barrier is armed (`WATCH`)
    // gets the barrier call, before anything is written (whether a collection armed it
    // is the allocator's schedule: diverting to the handler would make the exit counts
    // depend on it, §10.5 "Determinism").
    let live = exit_live_scratch(snapshot);
    for generator in &snapshot.generators {
        fast_barrier(&mut e, &generator.object, live, barrier)?;
    }
    for store in snapshot
        .stores
        .iter()
        .filter(|store| store.needs_barrier() && !store.names_sunk())
    {
        fast_barrier(&mut e, &store_object(store), live, barrier)?;
    }
    // The sunk objects: materialised by the unsink handler, which restores every register
    // and returns (or leaves through the exit when an allocation fails).
    if !snapshot.sunk.is_empty() {
        e.call_r(TMP);
        e.load_imm(TMP, crate::entry::unsink_handler_address() as u64, true);
        e.push_i32(trace);
        e.push_i32(exitno as i32);
    }
    // A wide int beyond the immediate range needs a big int (jit-ir.md §2.1): the slow
    // path, before anything is written.
    let wides = snapshot.entries.iter().chain(
        snapshot
            .generators
            .iter()
            .flat_map(|generator| generator.slots.iter()),
    );
    for entry in wides.filter(|entry| entry.ty == crate::trace::BoxType::Wide) {
        fast_wide_check(&mut e, entry, slow)?;
    }
    // The hot count and pending polls: the poll word's low halfword
    // (`Thread::TRACE_POLL_BITS`, collector work waits for the interpreter).
    e.jcc(Cond::Ne, slow).map_err(asm_error)?;
    e.test_mi(Width::W32, Mem::base(TH, TH_POLL), POLL_MASK);
    e.jcc(Cond::E, slow).map_err(asm_error)?;
    e.alu_mi(Alu::Sub, Width::W32, Mem::base(TMP, 0), 1);
    e.load_imm(TMP, counter, true);
    Ok((e.finish().map_err(asm_error)?, tail))
}

/// Emits the program-order store of one restore entry into its slot (boxing through `r11`).
fn fast_restore(e: &mut Emitter<'_>, entry: &crate::trace::RestoreEntry) -> Result<(), AsmError> {
    let slot = i32::try_from(8 * u64::from(entry.slot))
        .map_err(|_| AsmError::BadIr("slot out of range"))?;
    fast_restore_at(e, entry, Mem::base(BASE, slot))
}

/// The call-clobbered registers some location of `snapshot` names (saved around a fast exit
/// block's barrier calls).
fn exit_live_scratch(snapshot: &crate::trace::ExitSnapshot) -> RegSet {
    use crate::trace::Loc;
    let mut live = RegSet::EMPTY;
    let mut note = |loc: Loc| match loc {
        Loc::Gpr(reg) => live = live.with(reg),
        Loc::Fpr(index) => live = live.with(32 + index),
        Loc::Spill(_) | Loc::Const(_) | Loc::Sunk(_) => {}
    };
    for entry in &snapshot.entries {
        note(entry.loc);
    }
    for store in &snapshot.stores {
        note(store.object);
        note(store.value);
    }
    for generator in &snapshot.generators {
        note(generator.object.loc);
        for slot in &generator.slots {
            note(slot.loc);
        }
    }
    live.intersect(RegSet(target::CALLER_SAVED.0))
}

/// The write barrier of `object` in a fast exit block (emitted backwards): in program order
/// its address into `r11`; unless its `WATCH` bit is set, nothing more; else the registers
/// `live` saved below the stack pointer (16-byte aligned), `barrier(th, object)` called at
/// `barrier`, and the registers restored.
fn fast_barrier(
    e: &mut Emitter<'_>,
    object: &crate::trace::RestoreEntry,
    live: RegSet,
    barrier: u64,
) -> Result<(), AsmError> {
    let regs: Vec<Reg> = live.iter().collect();
    let bytes = i32::try_from((8 * regs.len()).next_multiple_of(16))
        .map_err(|_| AsmError::BadIr("barrier save area"))?;
    let next = e.addr();
    if bytes != 0 {
        e.alu_ri(Alu::Add, Width::W64, SP, bytes);
    }
    for (index, &reg) in regs.iter().enumerate() {
        let at = Mem::base(SP, 8 * index as i32);
        if reg >= 32 {
            e.movsd_rm(xmm(reg), at);
        } else {
            e.mov_rm(Width::W64, gpr(reg), at);
        }
    }
    e.call_r(TMP);
    e.load_imm(TMP, barrier, true);
    // `barrier(th, owner)`: the object first (it may live in `rdi`), then the thread.
    e.mov_rr(Width::W64, Gpr::RDI, TH);
    object_to_reg_shifted(e, Gpr::RSI, object, bytes)?;
    for (index, &reg) in regs.iter().enumerate() {
        let at = Mem::base(SP, 8 * index as i32);
        if reg >= 32 {
            e.movsd_mr(at, xmm(reg));
        } else {
            e.mov_mr(Width::W64, at, gpr(reg));
        }
    }
    if bytes != 0 {
        e.alu_ri(Alu::Sub, Width::W64, SP, bytes);
    }
    e.jcc(Cond::E, next).map_err(asm_error)?;
    e.test_mi8(Mem::base(TMP, Field::HdrGc.offset() as i32), 1);
    object_to_reg(e, TMP, object)
}

/// Loads the raw address of the generator `object` (its exit location and boxing) into `reg`.
fn object_to_reg(
    e: &mut Emitter<'_>,
    reg: Gpr,
    object: &crate::trace::RestoreEntry,
) -> Result<(), AsmError> {
    object_to_reg_shifted(e, reg, object, 0)
}

/// As [`object_to_reg`] with the stack pointer `sp_shift` bytes below the trace's (a spilled
/// object is that much further up).
fn object_to_reg_shifted(
    e: &mut Emitter<'_>,
    reg: Gpr,
    object: &crate::trace::RestoreEntry,
    sp_shift: i32,
) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    if object.ty == BoxType::Value {
        e.shift_ri(Shift::Shr, Width::W64, reg, 17);
        e.shift_ri(Shift::Shl, Width::W64, reg, 17);
    }
    match object.loc {
        Loc::Gpr(index) => e.mov_rr(Width::W64, reg, gpr(index)),
        Loc::Spill(slot) => e.mov_rm(
            Width::W64,
            reg,
            Mem::base(SP, SPILL_BYTES * i32::from(slot) + sp_shift),
        ),
        Loc::Const(bits) => e.load_imm(reg, bits, true),
        Loc::Fpr(_) | Loc::Sunk(_) => {
            return Err(AsmError::BadIr("generator object location"));
        }
    }
    Ok(())
}

/// Writes one inlined generator frame back into its object (emitted backwards), as
/// `exit::restore_generator` does: the image slots, then a suspension at `suspend`
/// (`pc = yield_pc = suspend`, no sent value, `Suspended`) with the image top raised. The
/// caller has checked the object's barrier. The object goes into `object` ([`exit_scratch`]:
/// the block's slow-path branches are behind it, the epilogue pops the trampoline's
/// callee-saved registers); boxing uses `r11`.
fn fast_generator(
    e: &mut Emitter<'_>,
    generator: &crate::trace::GenRecord,
    object: Gpr,
) -> Result<(), AsmError> {
    use vm::generator::{GenCore, GenState, NO_SEND_SLOT};
    let at = |offset: usize| Mem::base(object, offset as i32);
    // Suspended at `suspend`, no sent value.
    e.mov_mi8(at(GenCore::STATE_OFFSET), GenState::Suspended as u8);
    e.mov_mi(
        Width::W32,
        at(GenCore::SEND_SLOT_OFFSET),
        NO_SEND_SLOT as i32,
    );
    let suspend = generator.suspend as i32;
    e.mov_mi(Width::W32, at(GenCore::YIELD_PC_OFFSET), suspend);
    e.mov_mi(Width::W32, at(GenCore::PC_OFFSET), suspend);
    generator_image(e, generator, false, object)
}

/// Writes one inlined generator frame's image into its object (emitted backwards): in program
/// order the object into `object` (a register no restored location names), the image top
/// raised to the record's, the image slots (boxing through `r11`). Nothing else of the
/// generator: a fast exit block suspends it after this, a seeded side trace's head leaves it
/// running virtually.
fn generator_image(
    e: &mut Emitter<'_>,
    generator: &crate::trace::GenRecord,
    skip_wide: bool,
    object: Gpr,
) -> Result<(), AsmError> {
    use vm::generator::GenCore;
    let at = |offset: usize| Mem::base(object, offset as i32);
    let top =
        i32::try_from(generator.image_top).map_err(|_| AsmError::BadIr("generator image top"))?;
    // The image slots (`skip_wide`: but its wide ints).
    for entry in generator.slots.iter().rev() {
        if skip_wide && entry.ty == crate::trace::BoxType::Wide {
            continue;
        }
        let offset = GenCore::IMAGE_OFFSET + 8 * entry.slot as usize;
        fast_restore_at(e, entry, at(offset))?;
    }
    // The image top first: max(current, image_top).
    let raised = e.addr();
    e.mov_mi(Width::W32, at(GenCore::IMAGE_TOP_OFFSET), top);
    e.jcc(Cond::Ae, raised).map_err(asm_error)?;
    e.alu_mi(Alu::Cmp, Width::W32, at(GenCore::IMAGE_TOP_OFFSET), top);
    object_to_reg(e, object, &generator.object)
}

/// Emits the program-order store of one restore entry at `mem` (boxing through `r11`).
fn fast_restore_at(
    e: &mut Emitter<'_>,
    entry: &crate::trace::RestoreEntry,
    mem: Mem,
) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    match (entry.loc, entry.ty) {
        (Loc::Const(bits), BoxType::Wide) if abi::Value::int(bits as i64).is_none() => {
            // `compile` gives no fast block to an exit restoring such a constant.
            return Err(AsmError::BadIr(
                "fast exit of a wide constant beyond the immediates",
            ));
        }
        (Loc::Const(bits), ty) => {
            let boxed = crate::exit::box_value(bits, ty).to_bits();
            store_const(e, mem, boxed);
            return Ok(());
        }
        (Loc::Sunk(_), _) => return Err(AsmError::BadIr("fast exit of a sunk object")),
        _ => {}
    }
    e.mov_mr(Width::W64, mem, TMP);
    if entry.ty == BoxType::Float {
        // `Value::from_f64`: a NaN becomes the canonical quiet NaN with its sign (a `flt`
        // may hold any NaN, jit-ir.md §2). Program order: the bits into `r11` (and the
        // value into `xmm15` unless it is in an FPR), `ucomisd`, `jnp`, the fix-up.
        let done = e.addr();
        canonical_nan_word(e, TMP);
        e.jcc(Cond::Np, done).map_err(asm_error)?;
        let reg = match entry.loc {
            Loc::Fpr(index) => xmm(index),
            _ => FTMP,
        };
        e.ucomisd_rr(reg, reg);
        if reg == FTMP {
            e.movq_xr(FTMP, TMP);
        }
    }
    match entry.ty {
        BoxType::Int => {
            e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            e.alu_ri(Alu::Or, Width::W64, TMP, TAG17_INT);
        }
        BoxType::Bool | BoxType::Ptr(_) => {
            let tag = match entry.ty {
                BoxType::Ptr(kind) => IrType::of_heap_kind(kind).and_then(tag17),
                _ => tag17(IrType::BOOL),
            }
            .ok_or(AsmError::BadIr("unboxable restore entry"))?;
            e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            e.alu_ri(Alu::Or, Width::W64, TMP, tag);
            e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
        }
        BoxType::I32 => {
            e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            e.alu_ri(Alu::Or, Width::W64, TMP, TAG17_INT);
            e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
            e.movsxd_rr(TMP, TMP);
        }
        BoxType::Wide => {
            // In the immediate range (`fast_wide_check`): shifted to an int's raw word, then
            // boxed as one.
            e.shift_ri(Shift::Ror, Width::W64, TMP, 17);
            e.alu_ri(Alu::Or, Width::W64, TMP, TAG17_INT);
            e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
        }
        BoxType::Value | BoxType::Float => {}
    }
    match entry.loc {
        Loc::Gpr(index) => e.mov_rr(Width::W64, TMP, gpr(index)),
        Loc::Fpr(index) => e.movq_rx(TMP, xmm(index)),
        Loc::Spill(slot) => e.mov_rm(Width::W64, TMP, spill_mem_wide(slot)),
        Loc::Const(_) | Loc::Sunk(_) => {}
    }
    Ok(())
}

/// The range check of a fast exit block's wide int `entry` (emitted backwards): in program
/// order `r11 := raw`, shifted left and arithmetically right by 17, compared with the raw
/// word: a value beyond the immediate range (jit-ir.md §2.1) jumps to `slow`, which boxes it
/// as a big int. A constant was checked by `compile`.
fn fast_wide_check(
    e: &mut Emitter<'_>,
    entry: &crate::trace::RestoreEntry,
    slow: u64,
) -> Result<(), AsmError> {
    use crate::trace::Loc;
    let compare = match entry.loc {
        Loc::Const(_) => return Ok(()),
        Loc::Sunk(_) => return Err(AsmError::BadIr("fast exit of a sunk object")),
        loc => loc,
    };
    e.jcc(Cond::Ne, slow).map_err(asm_error)?;
    match compare {
        Loc::Gpr(index) => e.alu_rr(Alu::Cmp, Width::W64, TMP, gpr(index)),
        // (The allocator keeps `i64` refs in general registers or spill slots.)
        Loc::Fpr(_) => return Err(AsmError::BadIr("wide int in a float register")),
        Loc::Spill(slot) => e.alu_rm(Alu::Cmp, Width::W64, TMP, spill_mem_wide(slot)),
        Loc::Const(_) | Loc::Sunk(_) => {}
    }
    e.shift_ri(Shift::Sar, Width::W64, TMP, 17);
    e.shift_ri(Shift::Shl, Width::W64, TMP, 17);
    match compare {
        Loc::Gpr(index) => e.mov_rr(Width::W64, TMP, gpr(index)),
        Loc::Spill(slot) => e.mov_rm(Width::W64, TMP, spill_mem_wide(slot)),
        _ => {}
    }
    Ok(())
}

/// Spill slot `slot` of a restore entry (`u16`; the IR uses 1..=255).
fn spill_mem_wide(slot: u16) -> Mem {
    Mem::base(SP, SPILL_BYTES * i32::from(slot))
}
