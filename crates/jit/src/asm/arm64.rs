//! The arm64 backend (LuaJIT `lj_asm_arm64.h`; docs/contracts/jit-ir.md §7).
//!
//! One emitter per IR instruction over the encoder [`isa::arm64`], the exit stubs,
//! guards, the loop branch and side-trace exit patching.
//!
//! **Registers** (`target::arm64`): BASE is `x19`, TH `x20`; `x16`/`x17` are the backend's
//! scratch registers (constants, tags, boxing, exit stubs, helper-call targets); values live in
//! `x0`-`x15`, `x21`-`x28` and `d0`-`d31`. Ints are held as their payload shifted left by 17,
//! so `adds`/`subs` set the overflow flag exactly when the 47-bit payload overflows.
//!
//! **Exits.** The code ends with the stub block (jit-ir.md §7.4): `common: str lr, [sp]`, a
//! call of the exit handler (`bl`, or `ldr x17, literal; blr x17` when out of range), the
//! words `trace_id` and `nexits`, then one `bl common` per exit: one per snapshot plus the
//! *step exit* (number `nsnap`), taken after `CALLG` when the interpreter step did not end at
//! an instruction boundary (the engine returns `x0` unchanged). A guard is a conditional branch
//! to its snapshot's stub. When the last instruction of the loop body is a guard, the branch is
//! inverted (LuaJIT `loopinv`): it continues the loop and falls through into `b stub`.
//!
//! **Values in memory** are boxed by their IR type (jit-ir.md §2) on store and unboxed with a
//! tag check on guarded loads: `asr x17, bits, #47` gives the tag minus `0x20000`
//! (`kind - 16`), compared with `cmn`; floats do not set carry when `cmn` adds 15 to
//! the sign-extended top 17 bits.

mod flags;
mod image;
mod vector;

use abi::{FrameInfo, FrameKind};
use objects::Gc;
use vm::code::Code;

use crate::asm::{
    Asm, AsmError, Assembled, Backend, BarrierCall, DownRecLink, InlineAlloc, Input, Reg, RegSet,
    UpRecLink, assemble, has_reg, inline_alloc_plan, inline_func_plan,
};
use isa::arm64::{
    self as enc, AddSub, Addr, BranchReg, CcmpOperand, Cond, CondSel, DataReg, EmitError, Emitter,
    ExtendOp, Fp1, Fp2, FpInt, FpMem, Fpr, Gpr, IntMem, Logic, PairAddr, PairOp, Shift, Width,
};
use crate::ir::ops::{
    DictProbeKind,
    FPM_CEIL, FPM_F32, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, SLOAD_INTS, SLOAD_TYPECHECK, UNBOX_INTS,
    XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH, conv_dst, conv_src,
};
use crate::ir::types::box_bits;
use crate::ir::{Field, FieldKind, IrBuf, IrIns, IrOp, IrRef, IrType, RetAbi};
use crate::record::FRAME_CONT;
use crate::trace::ExitSet;
use crate::target::arm64 as target;

/// The first scratch register.
const TMP: Gpr = Gpr::X16;
/// The second scratch register.
const TMP2: Gpr = Gpr::X17;
/// The loop frame's BASE.
const BASE: Gpr = Gpr::X19;
/// The thread.
const TH: Gpr = Gpr::X20;
/// The attached thread's low poll halfword, excluding weak-reference work.
const TH_POLL: i64 = Field::ThPoll.offset() as i64;
/// The attached thread's cached recursion limit.
const TH_LIMIT: i64 = Field::ThRecursionLimit.offset() as i64;

const _: () = assert!(abi::Thread::TRACE_POLL_BITS == 0xffff);
/// The payload bits of a boxed heap reference.
const PAYLOAD_MASK: u64 = 0x7fff_ffff_ffff;
/// Clears the 17 low bits of a shifted int.
const INT_HIGH_MASK: u64 = !0x1_ffff;
/// `Value::ERR`.
const VALUE_ERR: u64 = abi::Value::ERR.to_bits();
/// The `Value` an allocation helper returns when it fails (no exception pending).
const VALUE_MISSING: u64 = abi::Value::MISSING.to_bits();
/// The call-table id of the `CALLG` stepping helper (jit-ir.md §5.5).
const STEP_CALL: usize = 0;
/// The call-table id of the write barrier.
const BARRIER_CALL: usize = 1;
/// The nonnegative slot offsets `stp` reaches (signed 7-bit offsets scaled by 8).
const STP_SLOTS: u16 = 64;

/// The emitter and state of one arm64 assembly.
pub struct Arm64<'a> {
    /// The code buffer, filled backwards.
    pub e: Emitter<'a>,
    /// The trace's number (a data word of the stub block).
    trace_id: u32,
    /// The common exit handler's address.
    handler: u64,
    /// Scalar integer min/max, when the CPU supports CSSC.
    cssc: Option<enc::Cssc>,
    /// Whether atomic read-modify-write can use the LSE instructions.
    lse: bool,
    /// Buffer offset of exit stub 0.
    stubs: usize,
    referenced_exits: ExitSet,
    /// The step exit's number (the number of snapshots).
    step_exit: u32,
    /// Buffer offset of the reserved back branch of a loop.
    loop_slot: Option<usize>,
    /// Buffer offset of the inverted last guard of the loop body.
    inverted: Option<usize>,
    /// Buffer offset of the next free undo island entry (two words: undo, branch to stub).
    island: usize,
    /// Buffer offset of the end of the undo island.
    island_end: usize,
    /// Buffer offsets of the branches to the trace's own start (up-recursion links), patched
    /// once the start is known.
    self_links: Vec<usize>,
    /// Slow and sparse allocation paths emitted below the hot entry.
    cold_allocs: Vec<ColdAlloc>,
    /// `new_function` calls of inline `NEWFUNC`s emitted below the hot entry.
    cold_funcs: Vec<ColdFunc>,
    /// Conditional barrier and profile calls emitted below the hot entry.
    cold_calls: Vec<ColdCall>,
    cold_list_checks: Vec<ColdListPresent>,
    /// Scratch registers carrying unchanged values around the loop back edge.
    loop_live_scratch: RegSet,
    /// Straight-line constant initializers, consumed in reverse IR order.
    images: Vec<image::Init>,
    /// Expensive constants in the literal pool after the exit stubs, sorted by IR ref.
    const_literals: Vec<(IrRef, u64)>,
    /// Out-of-BL-range helper addresses used repeatedly, with their literal addresses.
    call_literals: Vec<(u64, u64)>,
    /// The loads of raw immediates from the pool [`Backend::finish`] places below the code:
    /// the buffer offset of each load, its register and its value.
    late_literals: Vec<(usize, Gpr, u64)>,
    /// Whether [`Self::imm`] may use that pool: from [`Backend::setup`] until it is placed.
    late_pool: bool,
    /// The two-instruction immediates [`Self::imm`] has built once, sorted: the next load of
    /// one shares a literal.
    short_immediates: Vec<u64>,
    /// An encoding error of an infallible emission (a backend bug), reported at the end.
    error: Option<AsmError>,
    /// Each compare's run of compares of its operand pair ([`flags`]), by ref.
    flag_links: Vec<flags::FlagLink>,
}

/// The assembler error for an encoder error.
const fn asm_error(error: EmitError) -> AsmError {
    match error {
        EmitError::Full => AsmError::McodeFull,
        EmitError::OutOfRange | EmitError::Misaligned => AsmError::BranchRange,
        EmitError::Register | EmitError::Immediate => {
            AsmError::BadIr("instruction without an arm64 encoding")
        }
    }
}

/// The general register numbered `reg` (0-30).
fn gpr(reg: Reg) -> Gpr {
    Gpr::x(reg).unwrap_or(Gpr::ZR)
}

/// The FP register numbered `reg` (32-63).
const fn fpr(reg: Reg) -> Fpr {
    Fpr::d(reg & 31).expect("a five-bit register number")
}

/// The word `TAG(kind)` of a boxed value of IR type `t` (`TAG_INT` for int, the heap tags).
fn tag_of(t: IrType) -> Option<u64> {
    let kind = t.kind()? as u64;
    Some(0xfff8_0000_0000_0000 | (kind << 47))
}

/// The cheapest `add`/`sub` (`flags`: `adds`/`subs`) of `rn` and the constant `k`, if one
/// immediate form encodes it.
fn addsub_imm(sub: bool, flags: bool, rd: Gpr, rn: Gpr, k: u64) -> Option<u32> {
    let op = |negate: bool| match (sub ^ negate, flags) {
        (false, false) => AddSub::Add,
        (false, true) => AddSub::Adds,
        (true, false) => AddSub::Sub,
        (true, true) => AddSub::Subs,
    };
    if let Ok(word) = enc::add_imm_any(op(false), Width::X, rd, rn, k) {
        return Some(word);
    }
    let signed = k as i64;
    if signed < 0 && signed != i64::MIN {
        return enc::add_imm_any(op(true), Width::X, rd, rn, signed.unsigned_abs()).ok();
    }
    None
}

impl<'a> Arm64<'a> {
    /// A backend writing into `buffer`, whose first byte executes at `origin`.
    pub const fn new(
        buffer: &'a mut [u8],
        origin: u64,
        trace_id: u32,
        handler: u64,
        features: enc::CpuFeatures,
    ) -> Self {
        Self {
            e: Emitter::new(buffer, origin),
            trace_id,
            handler,
            cssc: features.cssc(),
            lse: features.lse,
            stubs: 0,
            referenced_exits: ExitSet::new(),
            step_exit: 0,
            loop_slot: None,
            inverted: None,
            island: 0,
            island_end: 0,
            self_links: Vec::new(),
            cold_allocs: Vec::new(),
            cold_funcs: Vec::new(),
            cold_calls: Vec::new(),
            cold_list_checks: Vec::new(),
            loop_live_scratch: RegSet::EMPTY,
            images: Vec::new(),
            const_literals: Vec::new(),
            call_literals: Vec::new(),
            late_literals: Vec::new(),
            late_pool: false,
            short_immediates: Vec::new(),
            error: None,
            flag_links: Vec::new(),
        }
    }

    /// Buffer offset of exit stub 0.
    pub const fn stubs(&self) -> usize {
        self.stubs
    }

    /// Emits an encoded word.
    fn emit(&mut self, word: Result<u32, EmitError>) -> Result<(), AsmError> {
        self.e.emit(word).map_err(asm_error)
    }

    /// Emits an encoded word from an infallible context; an encoding error is kept for the
    /// end of the assembly.
    fn emit_quietly(&mut self, word: Result<u32, EmitError>) {
        if let Err(error) = self.e.emit(word) {
            self.record(asm_error(error));
        }
    }

    /// Keeps the first error of an infallible emission for the end of the assembly (a full
    /// buffer is reported by the emitter itself).
    fn record(&mut self, error: AsmError) {
        if error != AsmError::McodeFull && self.error.is_none() {
            self.error = Some(error);
        }
    }

    /// Calls an absolute native address.
    fn call_addr(&mut self, addr: usize) -> Result<(), AsmError> {
        let target = addr as u64;
        if target::b_reaches(self.e.addr().wrapping_sub(4), target) {
            return self.e.bl(target).map_err(asm_error);
        }
        self.emit(enc::branch_reg(BranchReg::Blr, TMP2))?;
        if let Ok(i) = self.call_literals.binary_search_by_key(&target, |&(addr, _)| addr) {
            let literal = self.call_literals[i].1;
            if target::bcond_reaches(self.e.addr().wrapping_sub(4), literal) {
                return self.e.ldr_literal(enc::Literal::X, TMP2, literal).map_err(asm_error);
            }
        }
        self.imm(TMP2, target)
    }

    fn cold_live(&self, live_at_site: RegSet, in_loop: bool) -> RegSet {
        if in_loop { live_at_site.union(self.loop_live_scratch) } else { live_at_site }
    }

    fn patch_cold(&mut self, branch: usize) -> Result<(), AsmError> {
        let word = self.word_at(branch);
        let offset = self.e.pos() as i64 - branch as i64;
        let word = enc::with_branch_offset(word, offset).map_err(|_| AsmError::BranchRange)?;
        self.patch(branch, word);
        Ok(())
    }

    /// The pool address for this constant if it can be loaded from the next instruction.
    fn literal_for(&self, k: IrRef) -> Option<u64> {
        self.const_literals.binary_search_by_key(&k, |&(r, _)| r)
            .ok().map(|i| self.const_literals[i].1)
            .filter(|&literal| target::bcond_reaches(self.e.addr().wrapping_sub(4), literal))
    }

    /// Loads `value` into `rd`: one load from the late pool where the immediate would take
    /// three instructions or more (the price of an IR constant's literal, [`Backend::setup`]:
    /// eight bytes of data plus the load), or two when an earlier load built the same value
    /// (they share the literal: four bytes less per further load). The pool lies below the
    /// code, at or above the buffer's start, so a load that reaches the start reaches its
    /// literal.
    fn imm(&mut self, rd: Gpr, value: u64) -> Result<(), AsmError> {
        if self.late_pool
            && !matches!(rd, Gpr::SP | Gpr::ZR)
            && target::bcond_reaches(self.e.addr(), self.e.addr_of(0))
        {
            let words = enc::imm_sequence(rd, value).map_err(asm_error)?.len();
            let shared = words == 2
                && match self.short_immediates.binary_search(&value) {
                    Ok(_) => true,
                    Err(at) => {
                        self.short_immediates.insert(at, value);
                        false
                    }
                };
            if words >= 3 || shared {
                // Patched with the literal's offset once the pool is placed.
                self.emit(enc::ldr_literal(enc::Literal::X, rd, 0))?;
                self.late_literals.push((self.e.pos(), rd, value));
                return Ok(());
            }
        }
        self.e.load_imm(rd, value).map_err(asm_error)
    }

    /// Places the late pool below everything emitted so far and points its loads at it.
    fn place_late_pool(&mut self) -> Result<(), AsmError> {
        self.late_pool = false;
        let sites = core::mem::take(&mut self.late_literals);
        if sites.is_empty() {
            return Ok(());
        }
        let mut values: Vec<u64> = sites.iter().map(|&(_, _, value)| value).collect();
        values.sort_unstable();
        values.dedup();
        self.e.align(8);
        let mut literals = Vec::with_capacity(values.len());
        for &value in &values {
            self.e.put_u64(value);
            literals.push(self.e.addr());
        }
        for (at, rd, value) in sites {
            let literal = values.binary_search(&value).map_or(0, |index| literals[index]);
            let offset = literal.wrapping_sub(self.e.addr_of(at)) as i64;
            let word = enc::ldr_literal(enc::Literal::X, rd, offset).map_err(asm_error)?;
            self.patch(at, word);
        }
        Ok(())
    }

    /// The address of exit stub `exitno`.
    fn stub_addr(&mut self, exitno: u32) -> u64 {
        self.referenced_exits.insert(exitno);
        self.e.addr_of(self.stubs).wrapping_add(4 * exitno as u64)
    }

    /// Overwrites the word at buffer offset `at`.
    fn patch(&mut self, at: usize, word: u32) {
        if let Some(bytes) = self.e.buf_mut().get_mut(at..at + 4) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
    }

    /// The word at buffer offset `at`.
    fn word_at(&mut self, at: usize) -> u32 {
        self.e.buf_mut().get(at..at + 4).map_or(0, |bytes| {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    }

    /// True when nothing but the reserved back branch follows: a guard here is the loop
    /// body's last instruction and gets inverted.
    fn at_loop_end(&self) -> bool {
        self.inverted.is_none() && self.loop_slot == Some(self.e.pos())
    }

    /// Turns the reserved back branch into `b exit` (the loop continues through the inverted
    /// guard emitted next, which [`Backend::loop_fixup`] points at the loop start).
    fn invert_at_loop_end(&mut self, exit: u64) -> Result<(), AsmError> {
        let slot = self.loop_slot.unwrap_or_default();
        let offset = exit.wrapping_sub(self.e.addr_of(slot)) as i64;
        let word = enc::b(offset).map_err(asm_error)?;
        self.patch(slot, word);
        Ok(())
    }

    /// Fills the next undo island entry with `undo` followed by a branch to `stub`; returns
    /// the entry's address, the exit target of the guard it undoes for.
    fn island_entry(&mut self, undo: u32, stub: u64) -> Result<u64, AsmError> {
        let at = self.island;
        if at + 8 > self.island_end {
            return Err(AsmError::BadIr("undo island overflow"));
        }
        self.island = at + 8;
        self.patch(at, undo);
        let offset = stub.wrapping_sub(self.e.addr_of(at + 4)) as i64;
        let branch = enc::b(offset).map_err(asm_error)?;
        self.patch(at + 4, branch);
        Ok(self.e.addr_of(at))
    }

    /// Records the inverted guard just emitted.
    const fn mark_inverted(&mut self) {
        self.inverted = Some(self.e.pos());
    }
}

/// The assembly state with this backend.
type Cx<'x, 'a> = Asm<'x, Arm64<'a>>;

/// Branches to the current snapshot's exit when `cond` holds (LuaJIT `asm_guardcc`).
fn guard(cx: &mut Cx<'_, '_>, cond: Cond) -> Result<(), AsmError> {
    let exit = cx.be.stub_addr(cx.snapno);
    guard_to(cx, cond, exit)
}

/// Branches to `exit` (a stub, or an undo island entry branching to one) when `cond` holds.
fn guard_to(cx: &mut Cx<'_, '_>, cond: Cond, exit: u64) -> Result<(), AsmError> {
    if cx.be.at_loop_end() {
        cx.be.invert_at_loop_end(exit)?;
        cx.be.emit(enc::b_cond(cond.invert(), 0))?;
        cx.be.mark_inverted();
        return Ok(());
    }
    cx.be.e.b_cond(cond, exit).map_err(asm_error)
}

/// Exits when `rt` is zero (`nonzero == false`) or not zero (LuaJIT `asm_guardcnb`).
fn guard_cbz(cx: &mut Cx<'_, '_>, nonzero: bool, w: Width, rt: Gpr) -> Result<(), AsmError> {
    let exit = cx.be.stub_addr(cx.snapno);
    if cx.be.at_loop_end() {
        cx.be.invert_at_loop_end(exit)?;
        cx.be.emit(enc::cbz(!nonzero, w, rt, 0))?;
        cx.be.mark_inverted();
        return Ok(());
    }
    cx.be.e.cbz(nonzero, w, rt, exit).map_err(asm_error)
}

/// Exits when bit `bit` of `rt` is zero (`nonzero == false`) or one.
fn guard_tbz(cx: &mut Cx<'_, '_>, nonzero: bool, rt: Gpr, bit: u32) -> Result<(), AsmError> {
    let exit = cx.be.stub_addr(cx.snapno);
    // The loop target is not known yet. Only invert when even the start of the buffer
    // is reachable; otherwise the ordinary back branch keeps its longer range.
    if cx.be.at_loop_end() && cx.be.e.pos() < enc::TB_RANGE.unsigned_abs() as usize {
        cx.be.invert_at_loop_end(exit)?;
        cx.be.emit(enc::tbz(!nonzero, rt, bit, 0))?;
        cx.be.mark_inverted();
        return Ok(());
    }
    let distance = exit.wrapping_sub(cx.be.e.addr()) as i64;
    if distance.unsigned_abs() + 8 >= enc::TB_RANGE.unsigned_abs() {
        // Out of `tbz` range: the inverted test skips an unconditional branch to the exit.
        let skip = cx.be.e.addr();
        cx.be.e.b(exit).map_err(asm_error)?;
        return cx.be.e.tbz(!nonzero, rt, bit, skip).map_err(asm_error);
    }
    cx.be.e.tbz(nonzero, rt, bit, exit).map_err(asm_error)
}

/// The register of `r`, allocated with `hint` as its hint unless it has one (LuaJIT
/// `ra_hintalloc`).
fn hint_alloc(cx: &mut Cx<'_, '_>, r: IrRef, hint: Reg, allow: RegSet) -> Result<Reg, AsmError> {
    // Arm64 is three-address, so propagating a PHI register hint into a non-PHI temporary
    // saves no move and risks keeping that PHI register busy across the PHI's left operand,
    // forcing a shuffle cycle at `LOOP`.
    if !has_reg(cx.reg(r))
        && cx.hint(r).is_none()
        && r >= cx.sectref
        && (!cx.phiset.contains(hint) || cx.ir.ty(r).is_phi())
    {
        cx.set_hint(r, hint);
    }
    cx.alloc1(r, allow)
}

/// The allocatable GPRs.
const GPRS: RegSet = RegSet(target::ALLOCATABLE_GPRS.0);
/// The allocatable FPRs.
const FPRS: RegSet = RegSet(target::ALLOCATABLE_FPRS.0);
/// The allocatable registers calls clobber.
const SCRATCH: RegSet = RegSet(target::SCRATCH.0);

/// The raw contents of the constant `r`, if it is one.
fn konst(ir: &IrBuf, r: IrRef) -> Option<u64> {
    if r.is_const() { ir.const_raw(r) } else { None }
}

impl Backend for Arm64<'_> {
    fn referenced_exits(&self) -> Option<ExitSet> { Some(self.referenced_exits.clone()) }

    const GPR: RegSet = GPRS;
    const FPR: RegSet = FPRS;
    const SCRATCH: RegSet = SCRATCH;
    const BASE: Reg = 19;
    const TH: Reg = 20;
    const RET: Reg = target::RET_GPR;
    const FPRET: Reg = target::RET_FPR;
    const ARG_GPR: &'static [Reg] = &target::ARG_GPRS;
    const ARG_FPR: &'static [Reg] = &target::ARG_FPRS;

    fn prepare_constants(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        image::prepare(cx)?;
        cx.hoisted = super::Hoisted::collect(
            cx.ir,
            cx.input.alloc,
            cx.loopref,
            cx.be.images.iter().map(|init| (init.object, init.last)),
            |word| word != 0 && enc::imm_sequence(TMP, word).is_ok_and(|seq| seq.len() > 1),
            |ir, ins| {
                let value = ins.ref2();
                if value.is_const() && matches!(ir.op(value), IrOp::KINT | IrOp::KOBJ)
                    && store_layout(ir, ins).ok()?.0
                {
                    ir.const_bits(value)
                } else {
                    None
                }
            },
        );
        Ok(())
    }

    fn inline_call(ins: IrIns, calls: &[crate::ir::CallInfo]) -> bool {
        let id = crate::helpers::FMA;
        // Assembly clients can supply their own table: the slot alone isn't an identity.
        ins.op() == IrOp::CALLN
            && ins.op2 == id.0
            && calls.get(usize::from(id.0)).is_some_and(|row| {
                row.addr == crate::helpers::fma as *const () as usize
            })
    }

    fn cold_preserves_scratch(op: IrOp) -> bool {
        matches!(
            op,
            IrOp::OBAR | IrOp::ABAR | IrOp::PROF | IrOp::NEWTUPLE | IrOp::NEWLIST
                | IrOp::NEWCOMPACTDICT | IrOp::NEWCELL | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN | IrOp::NEWOBJ | IrOp::NEWFUNC
        )
    }

    fn finish(&mut self, assembled: &mut Assembled) -> Result<(), AsmError> {
        for cold in core::mem::take(&mut self.cold_allocs) {
            cold.emit(self)?;
        }
        for cold in core::mem::take(&mut self.cold_funcs) {
            cold.emit(self)?;
        }
        for cold in core::mem::take(&mut self.cold_calls) {
            cold.emit(self)?;
        }
        for cold in core::mem::take(&mut self.cold_list_checks) {
            cold.emit(self)?;
        }
        self.place_late_pool()?;
        if self.e.is_full() {
            return Err(AsmError::McodeFull);
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        for at in core::mem::take(&mut self.self_links) {
            let word = enc::b(assembled.start as i64 - at as i64).map_err(asm_error)?;
            self.patch(at, word);
        }
        assembled.code_start = self.e.pos();
        if assembled.code_start != assembled.start && let Some(marks) = &mut assembled.marks {
            marks.alloc_cold = Some(assembled.code_start);
        }
        Ok(())
    }

    fn pos(&self) -> usize {
        self.e.pos()
    }

    fn near_limit(&self) -> bool {
        self.e.is_full() || self.e.pos() < 256
    }

    fn setup(cx: &mut Asm<'_, Self>, nexits: u32) -> Result<(), AsmError> {
        let stubs = nexits + 1;
        cx.be.step_exit = nexits;
        cx.be.late_pool = true;
        cx.be.flag_links = if cx.vector_plan.is_some() {
            Vec::new()
        } else {
            flags::links(cx.ir, &cx.nan)
        };
        for k in cx.ir.iter_consts() {
            let op = cx.ir.op(k);
            let raw = match op {
                IrOp::KFLT | IrOp::KI64 | IrOp::KOBJ | IrOp::KPTR | IrOp::KVAL => cx.ir.payload(k),
                _ => continue,
            };
            // Eight bytes of literal data plus the load. For non-immediate doubles
            // the alternative includes an extra fmov from a GPR.
            let min_words = if op == IrOp::KFLT {
                if raw == 0 || enc::fp_imm8(raw).is_some() {
                    continue;
                }
                2
            } else {
                3
            };
            if enc::imm_sequence(TMP, raw).map_err(asm_error)?.len() < min_words {
                continue;
            }
            cx.be.e.align(8);
            cx.be.e.put_u64(raw);
            cx.be.const_literals.push((k, cx.be.e.addr()));
        }
        cx.be.const_literals.reverse();
        // One literal serves every occurrence in a strip-unrolled loop. Keep
        // direct BL for nearby helpers; a rare distant call still builds its
        // address without paying for both a literal and a load.
        let mut far = Vec::new();
        for r in cx.ir.inst_refs() {
            let ins = cx.ir.ins(r);
            if cx.ir.sink_tags && matches!(ins.r(), crate::ir::RID_SINK | crate::ir::RID_SUNK) {
                continue;
            }
            let helper = match ins.op() {
                IrOp::CALLN if Self::inline_call(ins, cx.input.calls) => None,
                op if op.is_call() => cx.input.calls.get(usize::from(ins.op2)).map(|info| info.addr),
                IrOp::OBAR | IrOp::ABAR => cx.barrier_helper(ins).ok(),
                IrOp::PROF => {
                    let helper: crate::trace::SampleFn = crate::trace::sample;
                    Some(helper as usize)
                }
                op if op.may_collect() => allocation_info(cx, ins).ok().map(|(info, _)| info.addr),
                _ => None,
            };
            if let Some(addr) = helper
                && !target::b_reaches(cx.be.e.addr(), addr as u64)
            {
                far.push(addr as u64);
            }
        }
        far.sort_unstable();
        for group in far.chunk_by(|a, b| a == b) {
            let addr = group[0];
            if group.len() < 2 || enc::imm_sequence(TMP2, addr).map_err(asm_error)?.len() < 3 {
                continue;
            }
            cx.be.e.align(8);
            cx.be.e.put_u64(addr);
            cx.be.call_literals.push((addr, cx.be.e.addr()));
        }
        if !(cx.be.const_literals.is_empty() && cx.be.call_literals.is_empty()) {
            cx.data = Some(cx.be.e.pos());
        }
        let top = cx.be.e.pos();
        let span = 4 * stubs as usize;
        let near_call = top.checked_sub(span + 12).ok_or(AsmError::McodeFull)?;
        let near = target::b_reaches(cx.be.e.addr_of(near_call), cx.be.handler);
        let (first_stub, common) = if near {
            let first = top - span;
            (first, first.checked_sub(16).ok_or(AsmError::McodeFull)?)
        } else {
            cx.be.e.align(8);
            cx.be.e.put_u64(cx.be.handler);
            let literal = cx.be.e.pos();
            cx.data = Some(literal);
            let first = literal.checked_sub(span).ok_or(AsmError::McodeFull)?;
            let common = first.checked_sub(20).ok_or(AsmError::McodeFull)?;
            (first, common)
        };
        for k in (0..stubs as usize).rev() {
            let at = first_stub + 4 * k;
            cx.be.emit(enc::bl(common as i64 - at as i64))?;
        }
        cx.be.e.put(stubs);
        cx.be.e.put(cx.be.trace_id);
        if near {
            let handler = cx.be.handler;
            cx.be.e.bl(handler).map_err(asm_error)?;
        } else {
            let literal = cx.be.e.addr_of(first_stub + span);
            cx.be.emit(enc::branch_reg(BranchReg::Blr, TMP2))?;
            cx.be
                .e
                .ldr_literal(enc::Literal::X, TMP2, literal)
                .map_err(asm_error)?;
        }
        cx.be
            .emit(enc::ldst(IntMem::StrX, Gpr::LR, Addr::Scaled(Gpr::SP, 0)))?;
        if cx.be.e.pos() != common {
            return Err(AsmError::McodeFull);
        }
        cx.be.stubs = first_stub;
        // Two words per overflow-checked add or subtract that may undo itself on exit.
        let undoable = cx
            .ir
            .inst_refs()
            .filter(|r| {
                let ins = cx.ir.ins(*r);
                matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV) && ins.t.is_guard()
            })
            .count();
        cx.be.island_end = cx.be.e.pos();
        for _ in 0..2 * undoable {
            cx.be.e.put(enc::NOP);
        }
        cx.be.island = cx.be.e.pos();
        if cx.loopref.0 != 0 {
            cx.be.e.put(enc::NOP);
            cx.be.loop_slot = Some(cx.be.e.pos());
        }
        Ok(())
    }

    fn ins(cx: &mut Asm<'_, Self>, r: IrRef) -> Result<(), AsmError> {
        let ins = cx.ir.ins(r);
        let op = ins.op();
        if matches!(op, IrOp::ISTORE | IrOp::FSTORE)
            && cx.be.images.last().is_some_and(|init| init.object < r && r <= init.last)
        {
            return Ok(());
        }
        if matches!(&cx.vector_plan, Some(crate::opt::vector::VectorPlan::Slp(slp)) if slp.packet_at(r).is_some())
            && vector::emit_packet(cx, r)?
        {
            return Ok(());
        }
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
                guard(cx, Cond::Eq)?;
                cx.be
                    .emit(enc::cmp(Width::X, gpr(value), TMP, Shift::Lsl, 0))?;
                cx.be.imm(TMP, VALUE_ERR)
            }
            IrOp::POLL => {
                guard_cbz(cx, true, Width::W, TMP)?;
                cx.be
                    .emit(enc::ldst(IntMem::Ldrh, TMP, Addr::Scaled(TH, TH_POLL)))
            }
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV if ins.t.is_fp() => fp_arith(cx, r, ins),
            IrOp::ADD
                if !ins.t.is_guard()
                    && matches!(
                        &cx.vector_plan,
                        Some(crate::opt::vector::VectorPlan::Map(plan)) if plan.advance == r
                    ) =>
            {
                if vector::emit_map(cx, r)? {
                    return Ok(());
                }
                int_arith(cx, r, ins, false)
            }
            IrOp::ADD | IrOp::ADDOV => int_arith(cx, r, ins, false),
            IrOp::SUB | IrOp::SUBOV => int_arith(cx, r, ins, true),
            IrOp::MUL | IrOp::MULOV | IrOp::UMULH => int_mul(cx, r, ins),
            IrOp::NEG | IrOp::ABS => neg_abs(cx, r, ins),
            IrOp::MIN | IrOp::MAX => min_max(cx, r, ins),
            op if let Some(predicate) = op.predicate() => compare_value(cx, r, ins, predicate),
            IrOp::F32PACK => {
                let dst = cx.dest(r, GPRS)?;
                let src = cx.alloc1(ins.ref1(), FPRS)?;
                let tmp = cx.scratch(FPRS.without(src))?;
                if cx.boxes_payload(ins.ref1()) {
                    // A NaN becomes the binary32 of the boxed float's canonical NaN, sign kept
                    // (jit-ir.md §2). Program order: `fcvt`, `fmov`, `fcmp`, `b.vc`, `and`, `orr`.
                    let done = cx.be.e.addr();
                    cx.be.emit(enc::logical_imm(Logic::Orr, Width::W, gpr(dst), gpr(dst), 0x7fc0_0000))?;
                    cx.be.emit(enc::logical_imm(Logic::And, Width::W, gpr(dst), gpr(dst), 1 << 31))?;
                    cx.be.e.b_cond(Cond::Vc, done).map_err(asm_error)?;
                    cx.be.emit(Ok(enc::fcmp(false, fpr(src), Some(fpr(src)))))?;
                }
                cx.be.emit(enc::fmov_s_to_gpr(gpr(dst), fpr(tmp)))?;
                cx.be.emit(Ok(enc::fcvt_s_from_d(fpr(tmp), fpr(src))))
            }
            IrOp::F32UNPACK => {
                let dst = cx.dest(r, FPRS)?;
                // A NaN keeps its payload (widened); boxing canonicalizes (jit-ir.md §2).
                if let Some(load) = fusable_f32_load(cx, ins.ref1()) {
                    // `ldr s` straight from memory.
                    cx.be.emit(Ok(enc::fcvt_d_from_s(fpr(dst), fpr(dst))))?;
                    let addr = mem_operand(cx, load.ref1(), 4)?;
                    return cx.be.emit(enc::ldst_fp_s(FpMem::Ldr, fpr(dst), addr));
                }
                let src = cx.alloc1(ins.ref1(), GPRS)?;
                cx.be.emit(Ok(enc::fcvt_d_from_s(fpr(dst), fpr(dst))))?;
                cx.be.emit(enc::fmov_s_from_gpr(fpr(dst), gpr(src)))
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
            IrOp::PSHL => python_shl(cx, r, ins),
            IrOp::PSAR => python_sar(cx, r, ins),
            IrOp::FLOORDIV | IrOp::MOD if ins.t.base() == IrType::I64 => wide_divmod(cx, r, ins),
            IrOp::FLOORDIV | IrOp::MOD => floordiv_mod(cx, r, ins),
            IrOp::CONV => conv(cx, r, ins),
            IrOp::BOX => {
                let dst = cx.dest(r, GPRS)?;
                box_into(cx, gpr(dst), ins.ref1())
            }
            IrOp::UNBOX => {
                let dst = dest_if_used(cx, r)?;
                let src = cx.alloc1(ins.ref1(), GPRS)?;
                unbox(
                    cx,
                    ins.t,
                    gpr(src),
                    dst,
                    ins.t.is_guard(),
                    ins.op2 & UNBOX_INTS != 0,
                )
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
            IrOp::CALLN if Self::inline_call(ins, cx.input.calls) => fused_multiply_add(cx, r, ins),
            op if op.is_call() => {
                cx.asm_call(r, |cx| publish(cx, r))
            }
            IrOp::CALLG => step(cx, ins),
            op if op.is_sinkable() && op.may_collect() => alloc(cx, r, ins),
            other => Err(AsmError::Unsupported(other)),
        }
    }

    fn mov(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        if dst >= 32 {
            cx.be
                .emit_quietly(Ok(enc::fp1(Fp1::Fmov, fpr(dst), fpr(src))));
        } else {
            cx.be.emit_quietly(enc::mov(Width::X, gpr(dst), gpr(src)));
        }
    }

    fn remat(cx: &mut Asm<'_, Self>, dst: Reg, k: IrRef) {
        let raw = cx.ir.const_raw(k).unwrap_or(0);
        if dst < 32 {
            let result = if let Some(literal) = cx.be.literal_for(k) {
                cx.be.e.ldr_literal(enc::Literal::X, gpr(dst), literal).map_err(asm_error)
            } else {
                cx.be.imm(gpr(dst), raw)
            };
            if let Err(error) = result {
                cx.be.record(error);
            }
        } else if raw == 0 {
            cx.be.emit_quietly(enc::movi(fpr(dst), 0));
        } else if enc::fp_imm8(raw).is_some() {
            cx.be.emit_quietly(enc::fmov_imm(fpr(dst), raw));
        } else if let Some(literal) = cx.be.literal_for(k) {
            if let Err(error) = cx.be.e.ldr_literal_fp(fpr(dst), literal) {
                cx.be.record(asm_error(error));
            }
        } else {
            cx.be.emit_quietly(enc::fmov_from_gpr(fpr(dst), TMP));
            if let Err(error) = cx.be.imm(TMP, raw) {
                cx.be.record(error);
            }
        }
    }

    fn remat_cost(&self, ir: &IrBuf, k: IrRef) -> u8 {
        if self.literal_for(k).is_some() {
            return 1;
        }
        let raw = ir.const_raw(k).unwrap_or(0);
        let fp = ir.ty(k).is_fp();
        if fp && (raw == 0 || enc::fp_imm8(raw).is_some()) {
            return 1;
        }
        enc::imm_sequence(TMP, raw).map_or(1, |seq| seq.len() as u8 + u8::from(fp))
    }

    fn reload_sload(cx: &mut Asm<'_, Self>, dst: Reg, ins: IrIns) -> Result<bool, AsmError> {
        let t = ins.t.base();
        if t.is_prim() {
            return Ok(false);
        }
        let addr = slot_addr(ins.op1)?;
        if t == IrType::FLT {
            cx.be.emit(enc::ldst_fp(FpMem::Ldr, fpr(dst), addr))?;
        } else if t == IrType::VAL || t.is_raw() {
            cx.be.emit(enc::ldst(IntMem::LdrX, gpr(dst), addr))?;
        } else {
            // A restore can sit between other backwards emissions that use TMP.
            // Transform in place, without clobbering either backend scratch.
            unbox(cx, t, gpr(dst), Some(dst), false, false)?;
            cx.be.emit(enc::ldst(IntMem::LdrX, gpr(dst), addr))?;
        }
        Ok(true)
    }

    fn spill_load(cx: &mut Asm<'_, Self>, dst: Reg, slot: u16) {
        let at = Addr::Scaled(Gpr::SP, 8 * i64::from(slot));
        if dst >= 32 {
            cx.be.emit_quietly(enc::ldst_fp(FpMem::Ldr, fpr(dst), at));
        } else {
            cx.be.emit_quietly(enc::ldst(IntMem::LdrX, gpr(dst), at));
        }
    }

    fn spill_store(cx: &mut Asm<'_, Self>, src: Reg, slot: u16) {
        let at = Addr::Scaled(Gpr::SP, 8 * i64::from(slot));
        if src >= 32 {
            cx.be.emit_quietly(enc::ldst_fp(FpMem::Str, fpr(src), at));
        } else {
            cx.be.emit_quietly(enc::ldst(IntMem::StrX, gpr(src), at));
        }
    }

    fn spill_copy(cx: &mut Asm<'_, Self>, to: u16, from: u16) {
        let store = Addr::Scaled(Gpr::SP, 8 * i64::from(to));
        let load = Addr::Scaled(Gpr::SP, 8 * i64::from(from));
        cx.be.emit_quietly(enc::ldst(IntMem::StrX, TMP, store));
        cx.be.emit_quietly(enc::ldst(IntMem::LdrX, TMP, load));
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
            // A pre-roll conversion is a value from the preceding iteration.
            // Its source can be a PHI whose GPR holds a different integer now.
            || (arg < cx.loopref && cx.curins > cx.loopref)
        {
            return Ok(false);
        }
        let scale = match conv_src(ins.op2).base() {
            IrType::INT => 17,
            IrType::I64 => 0,
            _ => return Ok(false),
        };
        if !has_reg(cx.reg(ins.ref1())) { return Ok(false); }
        // The integer already lives in a GPR; SCVTF takes it directly, without
        // forcing a double to be kept (and spilled) through an intervening call.
        let src = cx.alloc1(ins.ref1(), GPRS)?;
        cx.be.emit(enc::int_to_fp(true, Width::X, fpr(dst), gpr(src), scale))?;
        Ok(true)
    }

    fn f32_arg(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        cx.be.emit_quietly(Ok(enc::fcvt_s_from_d(fpr(dst), fpr(src))));
    }

    fn c_result(cx: &mut Asm<'_, Self>, conv: RetAbi) -> Result<(), AsmError> {
        c_result(cx, conv)
    }

    fn jump(cx: &mut Asm<'_, Self>, target: usize) -> Result<(), AsmError> {
        let addr = cx.be.e.addr_of(target);
        cx.be.e.b(addr).map_err(asm_error)
    }

    fn loop_fixup(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        // A loop invariant whose last use is above a cold call in program order may
        // not yet have had a register when the backwards pass queued the call.
        // Modified invariants are restored by phi_shuffle; unchanged ones must survive.
        cx.be.loop_live_scratch = SCRATCH.minus(cx.free_set().union(cx.modset));
        let start = cx.be.e.pos();
        if let Some(at) = cx.be.inverted {
            let word = cx.be.word_at(at);
            let word = enc::with_branch_offset(word, start as i64 - at as i64)
                .map_err(|_| AsmError::BranchRange)?;
            cx.be.patch(at, word);
        } else if let Some(slot) = cx.be.loop_slot {
            let word = enc::b(start as i64 - slot as i64).map_err(asm_error)?;
            cx.be.patch(slot, word);
        }
        Ok(())
    }

    fn tail_exit(cx: &mut Asm<'_, Self>, exitno: u32) -> Result<(), AsmError> {
        let exit = cx.be.stub_addr(exitno);
        cx.be.e.b(exit).map_err(asm_error)
    }

    fn tail_link(cx: &mut Asm<'_, Self>, snapno: u32, target: u64) -> Result<(), AsmError> {
        jump_far(cx, target)?;
        if cx.input.rebase {
            // A generator call link: the target runs in the frame the last helper pushed.
            let th_base = Addr::Scaled(TH, i64::from(Field::ThBase.offset()));
            cx.be.emit(enc::ldst(IntMem::LdrX, BASE, th_base))?;
        }
        let values = cx.snapshot_stores(snapno)?;
        store_link_slots(cx, values, snapno)
    }

    fn tail_job_end(cx: &mut Asm<'_, Self>, next: IrRef) -> Result<(), AsmError> {
        // Invariants here: the job-ending helper returned a non-zero address (the guard
        // before this passed), so the trace's job is over: its root frame is uncounted and
        // its object suspended or finished, or the next job's frame is active at the same
        // BASE with its trace claimed. Nothing of this trace is live but `next`; BASE, TH
        // and sp (the spill base) are what a trace entry takes, and what
        // `entry::x2_jit_job_ended` leaves the entry frame from; `th.base`/`th.pc` are as
        // the helper left them (the claim publishes the next job's resume point).
        let next = cx.alloc1(next, RegSet::single(target::RET_GPR))?;
        cx.be.emit(enc::branch_reg(BranchReg::Br, gpr(next)))
    }

    fn tail_uprec(cx: &mut Asm<'_, Self>, snapno: u32, link: UpRecLink) -> Result<(), AsmError> {
        uprec(cx, snapno, link)
    }

    fn tail_downrec(
        cx: &mut Asm<'_, Self>,
        snapno: u32,
        link: DownRecLink,
    ) -> Result<(), AsmError> {
        downrec(cx, snapno, link)
    }

    fn clear_roots(cx: &mut Asm<'_, Self>, regs: RegSet, slots: &[u16]) {
        clear_roots(&mut cx.be, regs, slots);
    }

    fn defers_snapshot(cx: &Asm<'_, Self>, r: IrRef) -> bool {
        let ins = cx.ir.ins(r);
        // `x + x` (and `x - x`): the result cannot recompute an operand it overwrote, since
        // the other operand is that same register (the undo would be `r - r = 0`).
        matches!(ins.op(), IrOp::ADDOV | IrOp::SUBOV)
            && ins.ref1() != ins.ref2()
            && cx.snapalloc
            && cx.be.island + 8 <= cx.be.island_end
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
        // Restore step 1 only (jit-ir.md §5.9, jit.md §11 step C): inlined function frames and
        // generator chains stay virtual. Program order: the exit's sunk objects materialised
        // into their slots ([`head_unsink`]), the other value entries (inlined frames'
        // slots included), then per generator record its raised image top and image slots,
        // then the write barriers. Nothing reads the parent's registers after the stores, so
        // the barrier calls may clobber them; no frame header, generator pc/state/send slot
        // or `th` field is written. The exit's deferred stores (jit-ir.md §5.10) come right
        // after the sunk objects, and their objects' barriers run with the generators' (no
        // collection can happen in between).
        head_barriers(cx, parent)?;
        for generator in parent.generators.iter().rev() {
            head_generator(cx, generator)?;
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
        // (A store naming a sunk object is made by `x2_jit_unsink`, with its barrier, or by
        // an inheriting side trace.)
        for store in parent
            .stores
            .iter()
            .rev()
            .filter(|store| !store.names_sunk())
        {
            fast_store(&mut cx.be.e, store)?;
        }
        // The slots it writes above the loop frame lie below the high-water mark plus the
        // margin each collection clears (`trace::HEAD_MARGIN_MAX`); a head that writes further
        // raises the mark first (after the unsink call, which may collect).
        let written = parent.head_extent(inherits);
        if crate::trace::ExitSnapshot::head_raises(written) {
            link_note_top(cx, u64::from(written))?;
        }
        // (`unsinks`: sunk objects or wide ints, which `x2_jit_unsink` boxes.)
        if parent.unsinks() && !inherits {
            head_unsink(cx, ids)?;
        }
        // First of all: the room this side trace needs beyond what every way into its tree
        // guarantees (jit.md §14 "Room").
        if let Some((top, frames)) = cx.input.room_check {
            head_room(cx, ids, top, frames)?;
        }
        Ok(())
    }
}

// ── values ──────────────────────────────────────────────────────────────────────────

/// The destination register of `r` when its result is used.
fn dest_if_used(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<Option<Reg>, AsmError> {
    if cx.used(r) {
        let class = cx.class(r);
        Ok(Some(cx.dest(r, class)?))
    } else {
        Ok(None)
    }
}

/// Puts the `Value` bits of `r` into `dst` (boxing by its IR type, jit-ir.md §2).
fn box_into(cx: &mut Cx<'_, '_>, dst: Gpr, r: IrRef) -> Result<(), AsmError> {
    let t = cx.ir.ty(r).base();
    if r.is_const() {
        let bits = cx
            .ir
            .const_bits(r)
            .ok_or(AsmError::BadIr("boxing a raw constant"))?;
        let k = if konst(cx.ir, r) == Some(bits) { Some(r) } else { cx.alloc_word_ref(bits) };
        if let Some(literal) = k.and_then(|k| cx.be.literal_for(k)) {
            return cx.be.e.ldr_literal(enc::Literal::X, dst, literal).map_err(asm_error);
        }
        return cx.be.imm(dst, bits);
    }
    if t.is_prim() {
        let bits = box_bits(t, 0).ok_or(AsmError::BadIr("boxing a raw value"))?;
        return cx.be.imm(dst, bits);
    }
    if t == IrType::FLT {
        let src = fpr(cx.alloc1(r, FPRS)?);
        if cx.boxes_payload(r) {
            // `Value::from_f64`: a NaN becomes the canonical quiet NaN with its sign
            // (jit-ir.md §2). Program order: `fmov`, `fcmp`, `b.vc`, `and`, `orr`.
            let done = cx.be.e.addr();
            cx.be.emit(enc::logical_imm(Logic::Orr, Width::X, dst, dst, abi::Value::CANON_NAN))?;
            cx.be.emit(enc::logical_imm(Logic::And, Width::X, dst, dst, 1 << 63))?;
            cx.be.e.b_cond(Cond::Vc, done).map_err(asm_error)?;
            cx.be.emit(Ok(enc::fcmp(false, src, Some(src))))?;
        }
        return cx.be.emit(enc::fmov_to_gpr(dst, src));
    }
    let src = gpr(cx.alloc1(r, GPRS)?);
    match t {
        IrType::VAL => {
            if src != dst {
                cx.be.emit(enc::mov(Width::X, dst, src))?;
            }
            Ok(())
        }
        IrType::INT => {
            // `extr` joins the low 17 bits of `x17` (`TAG_INT >> 47` = `-15`) above the 47-bit
            // payload `src >> 17`.
            cx.be.emit(enc::extr(Width::X, dst, TMP2, src, 17))?;
            cx.be.imm(TMP2, !14)
        }
        _ if t == IrType::BOOL || t.is_heap() => {
            box_tag(&mut cx.be.e, dst, src, tag_of(t).unwrap_or(0))
        }
        _ => Err(AsmError::BadIr("boxing a raw value")),
    }
}

/// Tags an unshifted payload. In particular the generic object tag is a single
/// AArch64 logical immediate; uncommon discontinuous tags need a scratch register.
fn box_tag(e: &mut Emitter<'_>, dst: Gpr, src: Gpr, tag: u64) -> Result<(), AsmError> {
    if let Ok(word) = enc::logical_imm(Logic::Orr, Width::X, dst, src, tag) {
        return put(e, Ok(word));
    }
    put(e, enc::logical_reg(Logic::Orr, Width::X, dst, src, TMP2, Shift::Lsl, 47))?;
    e.load_imm(TMP2, (tag.cast_signed() >> 47).cast_unsigned()).map_err(asm_error)
}

/// Unboxes the `Value` bits in `src` to type `t` into `dst` (jit-ir.md §2), checking the tag
/// first when `checked` (`ints`: a bool is accepted as int). Uses `x17`.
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
                cx.be.emit(enc::mov(Width::X, gpr(dst), src))?;
            }
            return Ok(());
        }
        IrType::NONE | IrType::FALSE | IrType::TRUE => {
            if checked {
                guard(cx, Cond::Ne)?;
                cx.be.emit(enc::cmp(Width::X, src, TMP2, Shift::Lsl, 0))?;
                cx.be.imm(TMP2, box_bits(t, 0).unwrap_or(0))?;
            }
            return Ok(());
        }
        _ => {}
    }
    if let Some(dst) = dst {
        let word = match t {
            IrType::INT => enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), src, 17),
            IrType::BOOL => enc::logical_imm(Logic::And, Width::X, gpr(dst), src, 1),
            IrType::FLT => enc::fmov_from_gpr(fpr(dst), src),
            _ if t.is_heap() => enc::logical_imm(Logic::And, Width::X, gpr(dst), src, PAYLOAD_MASK),
            _ => return Err(AsmError::BadIr("unboxing to a raw type")),
        };
        cx.be.emit(word)?;
    }
    if !checked {
        return Ok(());
    }
    match t {
        IrType::FLT => {
            // The tagged range sign-extends to -15..=-1. Adding 15 sets carry
            // exactly there, not for negative canonical NaN (-16) or any other float.
            guard(cx, Cond::Hs)?;
            cx.be.emit(enc::cmn_imm(Width::X, TMP2, 15, false))?;
        }
        IrType::INT if ints => {
            guard(cx, Cond::Hi)?;
            cx.be.emit(enc::cmp_imm(Width::X, TMP2, 1, false))?;
            cx.be
                .emit(enc::add_imm(AddSub::Add, Width::X, TMP2, TMP2, 15, false))?;
        }
        _ => {
            let kind = t.kind().ok_or(AsmError::BadIr("unboxing to a raw type"))? as u32;
            guard(cx, Cond::Ne)?;
            cx.be.emit(enc::cmn_imm(Width::X, TMP2, 16 - kind, false))?;
        }
    }
    cx.be
        .emit(enc::shift_imm(Shift::Asr, Width::X, TMP2, src, 47))
}

// ── arithmetic ──────────────────────────────────────────────────────────────────────

/// `add`/`sub` of ints (guarded: overflow exits), i64 and pointers (LuaJIT `asm_intop`).
///
/// A guarded one whose snapshot is still unallocated ([`Backend::defers_snapshot`]) may
/// overwrite an operand the snapshot restores (a loop-carried value updated in place): its
/// exit goes through an undo island entry that recomputes the operand from the result.
fn int_arith(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns, sub: bool) -> Result<(), AsmError> {
    let checked = ins.t.is_guard();
    let deferred = checked && Arm64::defers_snapshot(cx, r);
    let dst = cx.dest(r, GPRS)?;
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if !sub && a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
    }
    let mut shift = None;
    if !checked && a != b {
        let mut mul = fusable_mul(cx, b);
        if !sub && mul.is_none() {
            mul = fusable_mul(cx, a);
            if mul.is_some() {
                core::mem::swap(&mut a, &mut b);
            }
        }
        if let Some(mul) = mul {
            return mul_add(cx, dst, a, mul, sub);
        }
        shift = fusable_arm64_shift(cx, b);
        if !sub && !b.is_const() && shift.is_none() {
            shift = fusable_arm64_shift(cx, a);
            if shift.is_some() {
                core::mem::swap(&mut a, &mut b);
            }
        }
    }
    if shift.is_none() && ins.t.base() == IrType::INT && a != b {
        shift = fusable_int_tag(cx, b, deferred);
        if !sub && !b.is_const() && shift.is_none() {
            shift = fusable_int_tag(cx, a, deferred);
            if shift.is_some() {
                core::mem::swap(&mut a, &mut b);
            }
        }
    }
    // A right operand hinted to the destination (a loop-carried value at its PHI) takes it
    // instead (LuaJIT `asm_swapops`, matching hints).
    if !sub
        && shift.is_none()
        && !b.is_const()
        && !has_reg(cx.reg(b))
        && ((cx.hint(b) == Some(dst) && cx.hint(a) != Some(dst)) || carried_right(cx, a, b))
    {
        core::mem::swap(&mut a, &mut b);
    }
    let left = hint_alloc(cx, a, dst, GPRS)?;
    let k = konst(cx.ir, b);
    let fused = k.and_then(|k| addsub_imm(sub, checked, gpr(dst), gpr(left), k));
    let (word, right) = if let Some(word) = fused {
        (word, None)
    } else {
        let (base, shift, amount) = shift.unwrap_or((b, Shift::Lsl, 0));
        // A deferred exit can undo `dst = left ± base << k` only from `left` (below).
        let avoid = if deferred && amount != 0 { GPRS.without(left).without(dst) } else { GPRS.without(left) };
        let right = cx.alloc1(base, avoid)?;
        let op = match (sub, checked) {
            (false, false) => AddSub::Add,
            (false, true) => AddSub::Adds,
            (true, false) => AddSub::Sub,
            (true, true) => AddSub::Subs,
        };
        let word = enc::add_shifted(op, Width::X, gpr(dst), gpr(left), gpr(right), shift, amount)
            .map_err(asm_error)?;
        (word, Some(right))
    };
    if checked {
        let mut exit = cx.be.stub_addr(cx.snapno);
        if deferred {
            // The snapshot's values stay out of the operands' and the result's registers.
            let keep = right.map_or(RegSet::EMPTY, RegSet::single);
            cx.excluded = keep.with(dst).with(left);
            let prepared = cx.snap_prep();
            cx.excluded = RegSet::EMPTY;
            prepared?;
            let shifted = shift.map_or((Shift::Lsl, 0), |(_, shift, amount)| (shift, amount));
            if let Some(undo) = undo_word(sub, dst, left, right.map(|r| (r, shifted)), k) {
                exit = cx.be.island_entry(undo, exit)?;
            }
        }
        guard_to(cx, Cond::Vs, exit)?;
    }
    cx.be.emit(Ok(word))
}

/// The instruction that recovers the operand `dst = left ± right` overwrote (`right` is the
/// immediate `k` when `None`, else a register with the shift applied to it), or `None` when
/// the result has a register of its own.
fn undo_word(sub: bool, dst: Reg, left: Reg, right: Option<(Reg, (Shift, u32))>, k: Option<u64>) -> Option<u32> {
    let (d, l) = (gpr(dst), gpr(left));
    let inverse = if sub { AddSub::Add } else { AddSub::Sub };
    match right {
        None if left == dst => addsub_imm(!sub, false, d, d, k?),
        Some((right, (shift, amount))) if left == dst => {
            enc::add_shifted(inverse, Width::X, d, d, gpr(right), shift, amount).ok()
        }
        // `right = dst - left` for an add, `right = left - dst` for a subtract.
        Some((right, (_, 0))) if right == dst && sub => {
            enc::add_shifted(AddSub::Sub, Width::X, d, l, d, Shift::Lsl, 0).ok()
        }
        Some((right, (_, 0))) if right == dst => {
            enc::add_shifted(AddSub::Sub, Width::X, d, d, l, Shift::Lsl, 0).ok()
        }
        _ => None,
    }
}

/// `(base, lsl, 17)` when the `int` operand `r` only tags a raw integer (an unguarded
/// `CONV` to `int` is `base << 17`) that nothing else reads, so an add or subtract takes
/// `base` as a shifted register. For an overflow check whose snapshot is allocated later
/// (`deferred`), not when that snapshot restores `r` itself, which then has no register.
fn fusable_int_tag(cx: &Cx<'_, '_>, r: IrRef, deferred: bool) -> Option<(IrRef, Shift, u32)> {
    let ins = fusable_value(cx, r)?;
    if ins.op() != IrOp::CONV || conv_dst(ins.op2).base() != IrType::INT {
        return None;
    }
    if !matches!(
        conv_src(ins.op2).base(),
        IrType::BOOL | IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8 | IrType::I64
    ) {
        return None;
    }
    let base = ins.ref1();
    if base.is_const()
        || deferred
            && (has_reg(cx.reg(base))
                || crate::ir::snap::records(cx.ir.snap_entries(cx.snapno))
                    .any(|(_, entry)| !entry.is_frame() && entry.value() == r))
    {
        return None;
    }
    Some((base, Shift::Lsl, 17))
}

/// The operands of a two-register instruction: `a` with `dst` as hint, `b` elsewhere.
fn two_regs(
    cx: &mut Cx<'_, '_>,
    ins: IrIns,
    dst: Reg,
    allow: RegSet,
) -> Result<(Reg, Reg), AsmError> {
    let (a, b) = (ins.ref1(), ins.ref2());
    // A right operand on a loop-carried chain takes the destination: every operation here
    // writes it once, after reading both, so the order of the operands stays.
    if carried_right(cx, a, b) {
        let right = hint_alloc(cx, b, dst, allow)?;
        let left = cx.alloc1(a, allow.without(right))?;
        return Ok((left, right));
    }
    let left = hint_alloc(cx, a, dst, allow)?;
    let right = cx.alloc1(b, allow.without(left))?;
    Ok((left, right))
}

/// Whether the right operand `b`, not yet in a register, is on a loop-carried chain and the
/// left `a` is not ([`Asm::carried`](crate::asm::Asm::carried)): `b` should get the
/// destination, so the chain stays in its PHI's register.
fn carried_right(cx: &Cx<'_, '_>, a: IrRef, b: IrRef) -> bool {
    a != b && !b.is_const() && !has_reg(cx.reg(b)) && cx.carried(b) && !cx.carried(a)
}

/// A wrapping, single-use product whose low half can feed a multiply-add or multiply-subtract.
fn fusable_mul(cx: &Cx<'_, '_>, r: IrRef) -> Option<IrIns> {
    let ins = fusable_value(cx, r)?;
    if ins.op() != IrOp::MUL || !matches!(ins.t.base(), IrType::I64 | IrType::INT) {
        return None;
    }
    // The allocator has only seen later uses. Check the intervening instructions too,
    // including guards that may restore the product. Avoid scanning distant producers.
    if cx.curins.0 - r.0 > 64 {
        return None;
    }
    for at in (r.0 + 1)..cx.curins.0 {
        let before = cx.ir.ins(IrRef(at));
        if before.t.is_guard() || before.ref1() == r || before.ref2() == r {
            return None;
        }
    }
    Some(ins)
}

/// `acc ± x * y`; shifted ints still require the unshifted second factor.
fn mul_add(cx: &mut Cx<'_, '_>, dst: Reg, acc: IrRef, mul: IrIns, sub: bool) -> Result<(), AsmError> {
    let acc = hint_alloc(cx, acc, dst, GPRS)?;
    let left = cx.alloc1(mul.ref1(), GPRS.without(acc))?;
    let shifted = mul.t.base() == IrType::INT;
    let k = if shifted { konst(cx.ir, mul.ref2()) } else { None };
    let right = if k.is_some() {
        TMP
    } else {
        gpr(cx.alloc1(mul.ref2(), GPRS.without(acc).without(left))?)
    };
    cx.be.emit(enc::mul3(
        if sub { enc::MulOp::Msub } else { enc::MulOp::Madd },
        Width::X,
        gpr(dst),
        gpr(left),
        if shifted { TMP } else { right },
        gpr(acc),
    ))?;
    if shifted {
        unshift_mul_factor(cx, right, k)?;
    }
    Ok(())
}

/// Load a shifted integer constant's payload directly; variable factors need `asr #17`.
fn unshift_mul_factor(cx: &mut Cx<'_, '_>, right: Gpr, k: Option<u64>) -> Result<(), AsmError> {
    if let Some(k) = k {
        cx.be.imm(TMP, crate::ir::types::int_payload(k) as u64)
    } else {
        cx.be.emit(enc::shift_imm(Shift::Asr, Width::X, TMP, right, 17))
    }
}

/// Multiply raw i64 words or `x * (y >> 17)` for shifted ints. An overflow exit is only
/// needed for `MULOV`, when the signed high half does not match the sign of the low half.
fn int_mul(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let checked = ins.op() == IrOp::MULOV;
    let high = ins.op() == IrOp::UMULH;
    let shifted = !high && ins.t.base() == IrType::INT;
    let dst = cx.dest(r, GPRS)?;
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if shifted && a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
    }
    let left = if checked {
        cx.alloc1(a, GPRS)?
    } else {
        hint_alloc(cx, a, dst, GPRS)?
    };
    let k = if shifted { konst(cx.ir, b) } else { None };
    if !checked
        && let Some(scale) = k
            .map(|k| crate::ir::types::int_payload(k) as u64)
            .and_then(|k| k.checked_sub(1))
            .filter(|scale| scale.is_power_of_two())
    {
        // x * (1 + 2**n) = x + (x << n) modulo 2**64.
        return cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            gpr(dst),
            gpr(left),
            gpr(left),
            Shift::Lsl,
            scale.trailing_zeros(),
        ));
    }
    let right = if k.is_some() {
        TMP
    } else {
        gpr(cx.alloc1(b, GPRS.without(left))?)
    };
    let (dst, left) = (gpr(dst), gpr(left));
    if high {
        return cx.be.emit(enc::mulh(false, dst, left, right));
    }
    let factor = if shifted { TMP } else { right };
    if checked {
        guard(cx, Cond::Ne)?;
        cx.be.emit(enc::cmp(Width::X, TMP2, dst, Shift::Asr, 63))?;
    }
    cx.be.emit(enc::mul(Width::X, dst, left, factor))?;
    if checked {
        cx.be.emit(enc::mulh(true, TMP2, left, factor))?;
    }
    if shifted {
        unshift_mul_factor(cx, right, k)?;
    }
    Ok(())
}

/// Floating-point `+ - * /`.
fn fp_arith(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, FPRS)?;
    if ins.op() == IrOp::MUL && ins.t.base() == IrType::FLT {
        let (value, factor) = if ins.ref1().is_const() {
            (ins.ref2(), ins.ref1())
        } else {
            (ins.ref1(), ins.ref2())
        };
        if let Some((value, fbits)) = fusable_fixed_point(cx, value, factor) {
            let src = cx.alloc1(value, GPRS)?;
            return cx.be.emit(enc::int_to_fp(true, Width::X, fpr(dst), gpr(src), fbits));
        }
    }
    let (left, right) = two_regs(cx, ins, dst, FPRS)?;
    let op = match ins.op() {
        IrOp::ADD => Fp2::Fadd,
        IrOp::SUB => Fp2::Fsub,
        IrOp::MUL => Fp2::Fmul,
        _ => Fp2::Fdiv,
    };
    let word = if ins.t.base() == IrType::F32 {
        enc::fp2_s(op, fpr(dst), fpr(left), fpr(right))
    } else {
        enc::fp2(op, fpr(dst), fpr(left), fpr(right))
    };
    cx.be.emit(Ok(word))
}

/// Fuse an `i64` conversion scaled by an exact power of two, as in `Math.random`.
/// Scaling commutes with rounding: every nonzero scaled input and intermediate is normal.
fn fusable_fixed_point(cx: &Cx<'_, '_>, value: IrRef, factor: IrRef) -> Option<(IrRef, u32)> {
    let conv = fusable_value(cx, value)?;
    if conv.op() != IrOp::CONV || conv.op2 != crate::ir::ops::conv_mode(IrType::I64, IrType::FLT) {
        return None;
    }
    let bits = konst(cx.ir, factor)?;
    let exponent = (bits >> 52) as u32;
    if !(1023 - 64..1023).contains(&exponent) || bits & ((1 << 52) - 1) != 0 {
        return None;
    }
    Some((conv.ref1(), 1023 - exponent))
}

/// Decomposes an `i64` index chain of `ADD`/`SUB` with `KI64` constants into `(root, offset)`.
fn i64_offset(ir: &IrBuf, mut r: IrRef) -> (IrRef, i64) {
    let mut off = 0_i64;
    for _ in 0..8 {
        if r < IrRef::FIRST {
            break;
        }
        let ins = ir.ins(r);
        if ins.t.base() != IrType::I64 || ins.t.is_phi() || ins.t.is_guard() {
            break;
        }
        match ins.op() {
            IrOp::ADD => {
                if let Some(k) = konst(ir, ins.ref2())
                    && let Some(next) = off.checked_add(k as i64)
                {
                    off = next;
                    r = ins.ref1();
                    continue;
                }
                if let Some(k) = konst(ir, ins.ref1())
                    && let Some(next) = off.checked_add(k as i64)
                {
                    off = next;
                    r = ins.ref2();
                    continue;
                }
            }
            IrOp::SUB => {
                if let Some(k) = konst(ir, ins.ref2())
                    && let Some(next) = off.checked_sub(k as i64)
                {
                    off = next;
                    r = ins.ref1();
                    continue;
                }
            }
            _ => {}
        }
        break;
    }
    (r, off)
}

/// Decomposes a `ptr` chain of constant-offset `ADD`/`SUB` or constant-index `AREF` into
/// `(base, byte_offset)`.
fn ptr_byte_offset(ir: &IrBuf, mut r: IrRef) -> (IrRef, i64) {
    let mut off = 0_i64;
    for _ in 0..8 {
        if r < IrRef::FIRST {
            break;
        }
        let ins = ir.ins(r);
        if ins.t.base() != IrType::PTR || ins.t.is_phi() || ins.t.is_guard() {
            break;
        }
        match ins.op() {
            IrOp::ADD => {
                if let Some(k) = konst(ir, ins.ref2())
                    && let Some(next) = off.checked_add(k as i64)
                {
                    off = next;
                    r = ins.ref1();
                    continue;
                }
            }
            IrOp::SUB => {
                if let Some(k) = konst(ir, ins.ref2())
                    && let Some(next) = off.checked_sub(k as i64)
                {
                    off = next;
                    r = ins.ref1();
                    continue;
                }
            }
            IrOp::AREF => {
                if let Some(k) = konst(ir, ins.ref2())
                    && let Some(bytes) = (k as i64).checked_mul(8)
                    && let Some(next) = off.checked_add(bytes)
                {
                    off = next;
                    r = ins.ref1();
                    continue;
                }
            }
            _ => {}
        }
        break;
    }
    (r, off)
}

/// Whether pointer `b` is statically proven to be `a + 8` bytes.
fn adjacent_f64_addrs(ir: &IrBuf, a: IrRef, b: IrRef) -> bool {
    if a == b {
        return false;
    }
    if let (Some(ka), Some(kb)) = (konst(ir, a), konst(ir, b)) {
        return kb == ka.wrapping_add(8);
    }
    let (ba, oa) = ptr_byte_offset(ir, a);
    let (bb, ob) = ptr_byte_offset(ir, b);
    if ba == bb && ob.checked_sub(oa) == Some(8) {
        return true;
    }
    if a >= IrRef::FIRST && b >= IrRef::FIRST {
        let (ia, ib) = (ir.ins(a), ir.ins(b));
        if ia.op() == IrOp::AREF && ib.op() == IrOp::AREF && ia.ref1() == ib.ref1() {
            let (ra, off_a) = i64_offset(ir, ia.ref2());
            let (rb, off_b) = i64_offset(ir, ib.ref2());
            return ra == rb && off_b.checked_sub(off_a) == Some(1);
        }
    }
    false
}

/// When `low` and `high` are two distinct, fusable, unguarded 8-byte `flt` `XLOAD`s from
/// adjacent addresses (`addr(high) == addr(low) + 8`), returns `low`'s address ref so the
/// pair emitter can load both lanes with one 128-bit vector load.
pub(super) fn fusable_f64_pair<B: Backend>(
    cx: &Asm<'_, B>,
    low: IrRef,
    high: IrRef,
) -> Option<IrRef> {
    if low == high {
        return None;
    }
    let a = fusable_value(cx, low)?;
    let b = fusable_value(cx, high)?;
    let plain_f64 = |ins: IrIns| {
        ins.op() == IrOp::XLOAD
            && ins.t.base() == IrType::FLT
            && ins.op2 & XLOAD_VOLATILE == 0
            && ins.op2 & XLOAD_WIDTH == 3
    };
    (plain_f64(a)
        && plain_f64(b)
        && cx.no_conflict(low)
        && cx.no_conflict(high)
        && adjacent_f64_addrs(cx.ir, a.ref1(), b.ref1()))
    .then_some(a.ref1())
}

/// Loads two contiguous `f64` values from `at` into `dst` (`ldr q` / `ldur q`). For a
/// runtime-indexed `AREF` (8-byte scaled), computes `TMP = base + index * 8` first because
/// `ldr q [base, idx, lsl #4]` scales by 16.
fn emit_load_f64x2(cx: &mut Cx<'_, '_>, dst: Reg, at: IrRef) -> Result<(), AsmError> {
    let ins = cx.ir.ins(at);
    if cx.can_fold_address(at)
        && ins.op() == IrOp::AREF
        && !ins.ref2().is_const()
        && at > cx.fuseref
    {
        let base = cx.alloc1(ins.ref1(), GPRS)?;
        let index = cx.alloc1(ins.ref2(), GPRS.without(base))?;
        cx.be.emit(enc::ldst_q(FpMem::Ldr, fpr(dst), Addr::Scaled(TMP, 0)))?;
        return cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP,
            gpr(base),
            gpr(index),
            Shift::Lsl,
            3,
        ));
    }
    let addr = mem_operand(cx, at, 16)?;
    cx.be.emit(enc::ldst_q(FpMem::Ldr, fpr(dst), addr))
}

/// `FSQRT2 a b`: both values into the lanes of the destination, then the two-lane `fsqrt`.
/// The low lane is the result; the high lane stays in the register for the `FHI` that
/// follows.
fn sqrt_pair(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (a, b) = (ins.ref1(), ins.ref2());
    let pair_addr = fusable_f64_pair(cx, a, b);
    let dst = cx.dest(r, FPRS)?;
    if let Some(addr) = pair_addr {
        cx.be.emit(Ok(enc::fsqrt_2d(fpr(dst), fpr(dst))))?;
        return emit_load_f64x2(cx, dst, addr);
    }
    let high = if b == a {
        None
    } else {
        Some(cx.alloc1(b, FPRS.without(dst))?)
    };
    // (Emitted backwards: the low lane is moved in first.)
    cx.be.emit(Ok(enc::fsqrt_2d(fpr(dst), fpr(dst))))?;
    let low = cx.reg(a);
    if high.is_none() && has_reg(low) {
        return cx.be.emit(Ok(enc::dup_low_2d(fpr(dst), fpr(low))));
    }
    cx.be
        .emit(Ok(enc::ins_high(fpr(dst), fpr(high.unwrap_or(dst)))))?;
    cx.left(dst, a)
}

/// `FDIV2 (CARG n1 n2) (CARG d1 d2)`: the dividends into the lanes of the destination, the
/// divisors into those of a scratch register, then the two-lane `fdiv`. The low lane is the
/// result; the high lane stays in the register for the `FHI` that follows.
fn div_pair(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (dividends, divisors) = (cx.ir.ins(ins.ref1()), cx.ir.ins(ins.ref2()));
    let (n1, n2) = (dividends.ref1(), dividends.ref2());
    let (d1, d2) = (divisors.ref1(), divisors.ref2());
    let disjoint = n1 != d1 && n1 != d2 && n2 != d1 && n2 != d2;
    let n_addr = disjoint.then(|| fusable_f64_pair(cx, n1, n2)).flatten();
    let d_addr = disjoint.then(|| fusable_f64_pair(cx, d1, d2)).flatten();
    let dst = cx.dest(r, FPRS)?;
    let tmp = cx.scratch(FPRS.without(dst))?;
    // Each operand's register is kept from the allocations after it: one of those could
    // evict it (a constant first of all), and its reload would come after this code.
    let mut allow = FPRS.without(dst).without(tmp);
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
    cx.be.emit(Ok(enc::fdiv_2d(fpr(dst), fpr(dst), fpr(tmp))))?;
    if let Some(addr) = d_addr {
        emit_load_f64x2(cx, tmp, addr)?;
    } else if let Some((r1, r2)) = d_regs {
        if r1 == r2 {
            cx.be.emit(Ok(enc::dup_low_2d(fpr(tmp), fpr(r1))))?;
        } else {
            cx.be.emit(Ok(enc::ins_high(fpr(tmp), fpr(r2))))?;
            cx.be.emit(Ok(enc::fp1(Fp1::Fmov, fpr(tmp), fpr(r1))))?;
        }
    }
    if let Some(addr) = n_addr {
        return emit_load_f64x2(cx, dst, addr);
    }
    let low = cx.reg(n1);
    if n2_reg.is_none() && has_reg(low) {
        return cx.be.emit(Ok(enc::dup_low_2d(fpr(dst), fpr(low))));
    }
    cx.be
        .emit(Ok(enc::ins_high(fpr(dst), fpr(n2_reg.unwrap_or(dst)))))?;
    cx.left(dst, n1)
}

/// `FHI p`: the high lane of the paired operation right before it, whose register still
/// holds both lanes.
fn pair_high(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, FPRS)?;
    let pair = cx.alloc1(ins.ref1(), FPRS.without(dst))?;
    cx.be.emit(Ok(enc::mov_high(fpr(dst), fpr(pair))))
}

/// The pure libm FMA call's verified `CARG (CARG a b) c` chain, as one instruction.
fn fused_multiply_add(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let tail = cx.ir.ins(ins.ref1());
    let pair = cx.ir.ins(tail.ref1());
    let dst = cx.dest(r, FPRS)?;
    let (a, b) = two_regs(cx, pair, dst, FPRS)?;
    let c = cx.alloc1(tail.ref2(), FPRS.without(a).without(b))?;
    cx.be.emit(Ok(enc::fmadd(fpr(dst), fpr(a), fpr(b), fpr(c))))
}

/// `MULERR a b`: the product into the destination, then `a * b` minus it in one rounding
/// (`fnmsub`). Both operands stay in registers other than the destination.
fn mul_error(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (a, b) = (ins.ref1(), ins.ref2());
    let dst = cx.dest(r, FPRS)?;
    let left = cx.alloc1(a, FPRS.without(dst))?;
    let right = if b == a {
        left
    } else {
        cx.alloc1(b, FPRS.without(dst).without(left))?
    };
    // (Emitted backwards: the product runs first.)
    cx.be
        .emit(Ok(enc::fnmsub(fpr(dst), fpr(left), fpr(right), fpr(dst))))?;
    cx.be
        .emit(Ok(enc::fp2(Fp2::Fmul, fpr(dst), fpr(left), fpr(right))))
}

/// `NEG` and `ABS`: floats flip or clear the sign; ints exit on the overflow of `-INT_MIN`.
fn neg_abs(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let abs = ins.op() == IrOp::ABS;
    if ins.t.is_fp() {
        let dst = cx.dest(r, FPRS)?;
        let src = hint_alloc(cx, ins.ref1(), dst, FPRS)?;
        let op = if abs { Fp1::Fabs } else { Fp1::Fneg };
        return cx.be.emit(Ok(enc::fp1(op, fpr(dst), fpr(src))));
    }
    let checked = ins.t.is_guard();
    let dst = cx.dest(r, GPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    if abs {
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            gpr(dst),
            TMP,
            gpr(src),
            Cond::Ge,
        ))?;
        if checked {
            guard(cx, Cond::Vs)?;
        }
        return cx
            .be
            .emit(enc::neg(Width::X, true, TMP, gpr(src), Shift::Lsl, 0));
    }
    if checked {
        guard(cx, Cond::Vs)?;
    }
    cx.be.emit(enc::neg(
        Width::X,
        checked,
        gpr(dst),
        gpr(src),
        Shift::Lsl,
        0,
    ))
}

/// Python `min(a, b)` / `max(a, b)`: `b < a ? b : a` / `b > a ? b : a` (an unordered float
/// compare keeps `a`).
fn min_max(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let max = ins.op() == IrOp::MAX;
    if ins.t.is_fp() {
        let dst = cx.dest(r, FPRS)?;
        let (a, b) = two_regs(cx, ins, dst, FPRS)?;
        let cond = if max { Cond::Gt } else { Cond::Mi };
        cx.be.emit(Ok(enc::fcsel(fpr(dst), fpr(b), fpr(a), cond)))?;
        return cx.be.emit(Ok(enc::fcmp(false, fpr(b), Some(fpr(a)))));
    }
    let dst = cx.dest(r, GPRS)?;
    let (a, b) = two_regs(cx, ins, dst, GPRS)?;
    if let Some(cssc) = cx.be.cssc {
        let op = if max {
            DataReg::Smax(cssc)
        } else {
            DataReg::Smin(cssc)
        };
        return cx
            .be
            .emit(enc::data_reg(op, Width::X, gpr(dst), gpr(a), gpr(b)));
    }
    let cond = if max { Cond::Gt } else { Cond::Lt };
    cx.be.emit(enc::cond_select(
        CondSel::Csel,
        Width::X,
        gpr(dst),
        gpr(b),
        gpr(a),
        cond,
    ))?;
    cx.be
        .emit(enc::cmp(Width::X, gpr(b), gpr(a), Shift::Lsl, 0))
}

/// `floor`, `ceil`, `trunc`, `sqrt` and `f32` (two `fcvt`s through the destination's single
/// lane; a canonical NaN stays canonical, see `FPM_F32`).
fn fpmath(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, FPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, FPRS)?;
    if ins.op2 == FPM_F32 {
        cx.be.emit(Ok(enc::fcvt_d_from_s(fpr(dst), fpr(dst))))?;
        return cx.be.emit(Ok(enc::fcvt_s_from_d(fpr(dst), fpr(src))));
    }
    let op = match ins.op2 {
        FPM_FLOOR => Fp1::Frintm,
        FPM_CEIL => Fp1::Frintp,
        FPM_TRUNC => Fp1::Frintz,
        FPM_SQRT => Fp1::Fsqrt,
        _ => return Err(AsmError::BadIr("unknown FPMATH function")),
    };
    if ins.t.base() == IrType::F32 {
        return cx.be.emit(Ok(enc::fp1_s(op, fpr(dst), fpr(src))));
    }
    cx.be.emit(Ok(enc::fp1(op, fpr(dst), fpr(src))))
}

/// `SELECT c (CARG a b)`: `csel`/`fcsel` of `a` and `b` on the flags of the condition. A
/// `CMPEQ`/`CMPNE`/`CMPLT`/`CMPLE` is fused ([`flags::fused_condition`]): its own compare
/// sets them, unless an earlier compare of the pair left them ([`compare_flags`]), and the
/// select takes the condition `compare_value` would materialize (unordered floats
/// included); any other `bool` is tested against zero. Every operand is allocated before
/// the code is emitted, each register kept from the allocations after it: an eviction
/// there would reload below the select, and nothing may run between compare and select.
fn select(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let pair = cx.ir.ins(ins.ref2());
    let (a, b) = (pair.ref1(), pair.ref2());
    let fp = ins.t.is_fp();
    let class = if fp { FPRS } else { GPRS };
    let dst = cx.dest(r, class)?;
    let mut held = RegSet::EMPTY;
    // `None`: a raw zero GPR value, read as `xzr`.
    let value = |cx: &mut Cx<'_, '_>, v: IrRef, held: &mut RegSet| -> Result<Option<Reg>, AsmError> {
        if !fp && konst(cx.ir, v) == Some(0) {
            return Ok(None);
        }
        let reg = cx.alloc1(v, class.minus(*held))?;
        *held = held.with(reg);
        Ok(Some(reg))
    };
    let left = value(cx, a, &mut held)?;
    let right = if b == a { left } else { value(cx, b, &mut held)? };
    let cond = ins.ref1();
    let (holds, compare) = if let Some((cmp, op)) = flags::fused_condition(cx.ir, ins, cx.fuseref) {
        compare_flags(cx, r, cmp, op, held)?
    } else {
        let c = cx.alloc1(cond, GPRS.minus(held))?;
        (Cond::Ne, Some(enc::cmp_imm(Width::W, gpr(c), 0, false).map_err(asm_error)?))
    };
    if fp {
        let (left, right) = (left.unwrap_or_default(), right.unwrap_or_default());
        cx.be.emit(Ok(enc::fcsel(fpr(dst), fpr(left), fpr(right), holds)))?;
    } else {
        let gpr_or_zr = |reg: Option<Reg>| reg.map_or(Gpr::ZR, gpr);
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            gpr(dst),
            gpr_or_zr(left),
            gpr_or_zr(right),
            holds,
        ))?;
    }
    compare.map_or(Ok(()), |word| cx.be.emit(Ok(word)))
}

/// The plain 4-byte `XLOAD` `r` that only `F32UNPACK` reads, when nothing between them
/// writes memory: the unpack loads it straight into its FP register.
pub(super) fn fusable_f32_load<B: Backend>(cx: &Asm<'_, B>, r: IrRef) -> Option<IrIns> {
    let load = fusable_value(cx, r)?;
    (load.op() == IrOp::XLOAD
        && load.op2 & (XLOAD_VOLATILE | XLOAD_VALUE) == 0
        && load.op2 & XLOAD_WIDTH == 2
        && cx.no_conflict(r))
    .then_some(load)
}

/// Whether `r` is an `FPMATH` `floor`, `ceil` or `trunc`: an integral `flt`, NaN or an
/// infinity. `CONV flt.int` of it needs no exactness check (both backends).
pub(super) fn is_rounded(ir: &IrBuf, r: IrRef) -> bool {
    r >= IrRef::FIRST
        && ir.op(r) == IrOp::FPMATH
        && matches!(ir.ins(r).op2, FPM_FLOOR | FPM_CEIL | FPM_TRUNC)
}

/// An operand that has no allocated use or side exit and can move to its consumer.
pub(super) fn fusable_value<B: Backend>(cx: &Asm<'_, B>, r: IrRef) -> Option<IrIns> {
    if r < IrRef::FIRST || r <= cx.fuseref || cx.used(r) {
        return None;
    }
    let ins = cx.ir.ins(r);
    (!ins.t.is_phi() && !ins.t.is_guard()).then_some(ins)
}

/// Returns `(base, shift, amount)` for a constant raw `i64` shift that can be folded
/// into an AArch64 shifted-register instruction.
fn fusable_arm64_shift(cx: &Cx<'_, '_>, r: IrRef) -> Option<(IrRef, Shift, u32)> {
    let ins = fusable_value(cx, r)?;
    if ins.t.base() != IrType::I64 {
        return None;
    }
    let shift = match ins.op() {
        IrOp::BSHL => Shift::Lsl,
        IrOp::BSHR => Shift::Lsr,
        IrOp::BSAR => Shift::Asr,
        _ => return None,
    };
    let k = konst(cx.ir, ins.ref2())?;
    let amount = (k & 63) as u32;
    let base = ins.ref1();
    if base.is_const() {
        return None;
    }
    // A masked 32-bit unsigned right shift (`CONV u32.i64(CONV i64.u32(x)) >> k`) lowers to
    // a single `lsr wD, wX, #k` on its own. Fusing it as a 64-bit shifted operand forces
    // `CONV i64.u32` to emit a `mov wX, wX` zero-extension and steals the shifted-operand
    // slot from a sibling `BSHL` (`(ph << 1) | (prev_ph >>> 31)`).
    if shift == Shift::Lsr && fusable_u32_source(cx, base).is_some() {
        return None;
    }
    Some((base, shift, amount))
}

/// Checks whether a logical `i64` op `a op b` produces a 32-bit sign-extended result where
/// `b` (or `a`) is a single-use `BSHL`/`BSHR`/`BSAR` (possibly through a 32-bit `CONV` pair)
/// and the other operand is provably already sign-extended `i32` (from `CONV i32.i64` or a
/// sign-extended `i32` constant), so `op wD, wOther, wBase, shift #k; sxtw xD, wD` computes
/// the exact 64-bit sign-extended result in two instructions instead of 3-4.
fn known_i32_i64(ir: &IrBuf, r: IrRef, depth: u8) -> bool {
    if let Some(k) = konst(ir, r) {
        return k as i32 as i64 as u64 == k;
    }
    if depth == 0 || r.is_const() || r < IrRef::FIRST {
        return false;
    }
    let ins = ir.ins(r);
    if ins.t.base() != IrType::I64 {
        return false;
    }
    if ins.t.is_phi() {
        // Check if every PHI defining `r` has both operands known `i32` (never look past
        // depth 0 to avoid cycles).
        let mut found = false;
        for p in ir.inst_refs() {
            let pi = ir.ins(p);
            if pi.op() == IrOp::PHI && pi.ref1() == r {
                found = true;
                if !known_i32_i64_body(ir, pi.ref2(), depth - 1) {
                    return false;
                }
            }
        }
        return found && known_i32_i64_body(ir, r, depth - 1);
    }
    known_i32_i64_body(ir, r, depth - 1)
}

fn known_i32_i64_body(ir: &IrBuf, r: IrRef, depth: u8) -> bool {
    if let Some(k) = konst(ir, r) {
        return k as i32 as i64 as u64 == k;
    }
    if depth == 0 || r.is_const() || r < IrRef::FIRST {
        return false;
    }
    let ins = ir.ins(r);
    match ins.op() {
        IrOp::CONV => matches!(
            conv_src(ins.op2).base(),
            IrType::I32 | IrType::U16 | IrType::U8
        ),
        IrOp::BAND | IrOp::BOR | IrOp::BXOR => {
            known_i32_i64(ir, ins.ref1(), depth - 1)
                && known_i32_i64(ir, ins.ref2(), depth - 1)
        }
        IrOp::BSHR => {
            let k = konst(ir, ins.ref2()).map(|k| k & 63);
            k.is_some_and(|k| k >= 33)
                || (k.is_some_and(|k| k >= 1) && known_u32_i64(ir, ins.ref1()))
        }
        IrOp::BSAR => {
            let k = konst(ir, ins.ref2()).map(|k| k & 63);
            k.is_some_and(|k| k >= 32) || known_i32_i64(ir, ins.ref1(), depth - 1)
        }
        IrOp::CLZ | IrOp::CTZ => true,
        IrOp::BNOT => known_i32_i64(ir, ins.ref1(), depth - 1),
        _ => false,
    }
}

fn known_u32_i64(ir: &IrBuf, r: IrRef) -> bool {
    if let Some(k) = konst(ir, r) {
        return k <= u64::from(u32::MAX);
    }
    if r.is_const() || r < IrRef::FIRST {
        return false;
    }
    let ins = ir.ins(r);
    !ins.t.is_phi()
        && ins.op() == IrOp::CONV
        && matches!(
            conv_src(ins.op2).base(),
            IrType::U32 | IrType::U16 | IrType::U8
        )
}

/// Checks if `(a, b)` of a 32-bit-truncated logical op has one operand that is a single-use
/// `BSHL y, k` (with `k in 0..32`), `BSHR (u32 y), k` (`k in 0..32`), or `BSAR (i32 y), k`
/// (`k in 0..32`) — possibly wrapped in `CONV i32.i64 (CONV i64.i32 ...)`. Returns
/// `(other, base, shift, amount)` for 32-bit `and`/`orr`/`eor wD, wOther, wBase, shift #amount`.
fn fusable_arm64_shift32(
    cx: &Cx<'_, '_>,
    a: IrRef,
    b: IrRef,
) -> Option<(IrRef, IrRef, Shift, u32)> {
    let extract = |r: IrRef| -> Option<(IrRef, Shift, u32)> {
        // Peel optional single-use `CONV i32.i64 (CONV i64.i32 inner)` around a left shift.
        let inner = fusable_i32_source(cx, r).unwrap_or(r);
        if inner.is_const()
            || inner <= cx.fuseref
            || has_reg(cx.reg(inner))
            || cx.spill(inner) != 0
            || cx.ir.ty(inner).is_phi()
        {
            return None;
        }
        let ins = cx.ir.ins(inner);
        if ins.t.base() != IrType::I64 {
            return None;
        }
        let k = konst(cx.ir, ins.ref2())?;
        let amount = (k & 63) as u32;
        if amount >= 32 {
            return None;
        }
        // Note: `BSHR` is deliberately excluded here. For a zero-extended `u32`/`u16`/`u8`
        // source, 64-bit `fusable_arm64_shift` emits a single `op xD, xA, xB, lsr #k` without
        // `sxtw`; for a masked 32-bit `u32` right shift (`ph >>> 31`), `lsr wT` + `op x` is at
        // least as short as `op w + sxtw`, avoids recomputing shared/snapshot shifts, and frees
        // `base` immediately instead of extending its live range.
        match ins.op() {
            IrOp::BSHL if !ins.ref1().is_const() => Some((ins.ref1(), Shift::Lsl, amount)),
            IrOp::BSAR if !ins.ref1().is_const() => {
                let base = fusable_i32_source(cx, ins.ref1())
                    .or_else(|| known_i32_i64(cx.ir, ins.ref1(), 4).then_some(ins.ref1()))?;
                Some((base, Shift::Asr, amount))
            }
            _ => None,
        }
    };
    if let Some((base, shift, amount)) = extract(b)
        && !a.is_const()
    {
        return Some((a, base, shift, amount));
    }
    if let Some((base, shift, amount)) = extract(a)
        && !b.is_const()
    {
        return Some((b, base, shift, amount));
    }
    None
}

/// `and`/`orr`/`eor`, with a bitmask immediate or a fused shifted-register operand.
fn bitop(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    if let Some((base, narrow, amount)) = fusable_rotate(cx, ins, false) {
        let w = if narrow { Width::W } else { Width::X };
        return emit_rotate(cx, dst, base, w, amount);
    }
    let op = match ins.op() {
        IrOp::BAND => Logic::And,
        IrOp::BOR => Logic::Orr,
        _ => Logic::Eor,
    };
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
    }
    let t = ins.t.base();
    // A shifted int's AND operand already clears the tag bits; OR/XOR need a raw BNOT.
    if a != b && (t == IrType::I64 || t == IrType::INT && op == Logic::And) {
        let not = |r| {
            let ins = fusable_value(cx, r)?;
            (ins.op() == IrOp::BNOT && ins.t.base() == t).then_some(ins.ref1())
        };
        let inverted = not(b)
            .map(|base| (a, base))
            .or_else(|| not(a).map(|base| (b, base)));
        if let Some((other, base)) = inverted {
            let left = hint_alloc(cx, other, dst, GPRS)?;
            let (base, shift, amount) =
                fusable_arm64_shift(cx, base).unwrap_or((base, Shift::Lsl, 0));
            let right = cx.alloc1(base, GPRS.without(left))?;
            let op = match op {
                Logic::And => Logic::Bic,
                Logic::Orr => Logic::Orn,
                _ => Logic::Eon,
            };
            return cx.be.emit(enc::logical_reg(
                op,
                Width::X,
                gpr(dst),
                gpr(left),
                gpr(right),
                shift,
                amount,
            ));
        }
    }
    // Shifted-register operand fusion on `i64`: when one side is a single-use 32-bit shift
    // producing a sign-extended 32-bit value and the other side is provably sign-extended
    // `i32`, `op wD, wOther, wBase, shift #k; sxtw xD, wD` is bit-exact in 64 bits.
    if t == IrType::I64 {
        if let Some((other, base, shift, amount)) = fusable_arm64_shift32(cx, a, b) {
            // Exact in 64 bits when both operands' upper 32 bits match their bit 31 (sign-extended):
            // - `Shift::Lsr` with `amount >= 1` has upper 33 bits = 0 (already sign-extended `u31`),
            // - `Shift::Asr` is sign-extended `i32`,
            // - `Shift::Lsl` (came from `CONV i32.i64 (CONV i64.i32 (BSHL ...))`) is sign-extended `i32`.
            let rhs_sx = match shift {
                Shift::Lsr => amount >= 1,
                Shift::Asr => true,
                Shift::Lsl => {
                    // Only exact if the LSL operand itself was wrapped in `CONV i32.i64 (CONV i64.i32 _)`.
                    let orig = if other == a { b } else { a };
                    fusable_i32_source(cx, orig).is_some()
                }
                Shift::Ror => false,
            };
            if rhs_sx && known_i32_i64(cx.ir, other, 4) {
                let left = hint_alloc(cx, other, dst, GPRS)?;
                let right = if base == other {
                    left
                } else {
                    cx.alloc1(base, GPRS.without(left))?
                };
                cx.be
                    .emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(dst)))?;
                return cx.be.emit(enc::logical_reg(
                    op,
                    Width::W,
                    gpr(dst),
                    gpr(left),
                    gpr(right),
                    shift,
                    amount,
                ));
            }
        }
        let sa = fusable_arm64_shift(cx, a);
        let sb = fusable_arm64_shift(cx, b);
        let fused = match (sa, sb) {
            (Some(s), Some(_)) if s.1 == Shift::Lsl => Some((b, s)),
            (_, Some(s)) => Some((a, s)),
            (Some(s), None) => Some((b, s)),
            (None, None) => None,
        };
        if let Some((other, (base, shift, amount))) = fused {
            let left = hint_alloc(cx, other, dst, GPRS)?;
            let right = if base == other {
                left
            } else {
                cx.alloc1(base, GPRS.without(left))?
            };
            return cx.be.emit(enc::logical_reg(
                op,
                Width::X,
                gpr(dst),
                gpr(left),
                gpr(right),
                shift,
                amount,
            ));
        }
    }
    let left = hint_alloc(cx, a, dst, GPRS)?;
    if let Some(k) = konst(cx.ir, b)
        && let Ok(word) = enc::logical_imm(op, Width::X, gpr(dst), gpr(left), k)
    {
        return cx.be.emit(Ok(word));
    }
    let right = cx.alloc1(b, GPRS.without(left))?;
    cx.be.emit(enc::logical_reg(
        op,
        Width::X,
        gpr(dst),
        gpr(left),
        gpr(right),
        Shift::Lsl,
        0,
    ))
}

/// Byte reversal of the raw word, without operating on a binary64 as a number.
fn byte_swap(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let t = ins.t.base();
    if t == IrType::FLT {
        let dst = cx.dest(r, FPRS)?;
        let src = hint_alloc(cx, ins.ref1(), dst, FPRS)?;
        cx.be.emit(enc::fmov_from_gpr(fpr(dst), TMP))?;
        cx.be.emit(enc::data_reg1(enc::DataReg1::Rev, Width::X, TMP, TMP))?;
        return cx.be.emit(enc::fmov_to_gpr(TMP, fpr(src)));
    }
    let dst = cx.dest(r, GPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    let (dst, src) = (gpr(dst), gpr(src));
    match t {
        IrType::U16 => cx.be.emit(enc::shift_imm(Shift::Lsr, Width::W, dst, dst, 16))?,
        IrType::I32 => cx.be.emit(enc::extend(ExtendOp::Sxtw, Width::X, dst, dst))?,
        _ => {}
    }
    let width = if t == IrType::I64 { Width::X } else { Width::W };
    cx.be.emit(enc::data_reg1(enc::DataReg1::Rev, width, dst, src))
}

/// Truncate within the signed 64-bit range; for larger values only mantissa bits can
/// contribute to the result. The implicit leading bit is already above bit 31.
fn float_to_uint32(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = gpr(cx.dest(r, GPRS)?);
    let src = fpr(cx.alloc1(ins.ref1(), FPRS)?);
    let done = cx.be.e.addr();
    cx.be.emit(enc::cond_select(CondSel::Csneg, Width::W, dst, dst, dst, Cond::Pl))?;
    cx.be.emit(enc::cmp_imm(Width::X, TMP, 0, false))?;
    cx.be.emit(enc::data_reg(DataReg::Lsl, Width::W, dst, TMP, TMP2))?;
    cx.be.e.b_cond(Cond::Hs, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp_imm(Width::W, TMP2, 32, false))?;
    cx.be.emit(enc::mov(Width::W, dst, Gpr::ZR))?;
    cx.be.emit(enc::add_imm(AddSub::Sub, Width::W, TMP2, TMP2, 1075, false))?;
    let large = cx.be.e.addr();
    cx.be.e.b(done).map_err(asm_error)?;
    cx.be.emit(enc::mov(Width::W, dst, dst))?;
    cx.be.emit(enc::fp_to_int(FpInt::Fcvtzs, Width::X, dst, src))?;
    cx.be.e.b_cond(Cond::Hs, large).map_err(asm_error)?;
    cx.be.emit(enc::cmp_imm(Width::X, TMP2, 1086, false))?;
    cx.be.emit(enc::bitfield_alias(enc::BitfieldAlias::Ubfx, Width::X, TMP2, TMP, 52, 11))?;
    cx.be.emit(enc::fmov_to_gpr(TMP, src))
}

/// Leading zero bits directly, trailing zero bits as `clz(rbit(x))` at the same width.
fn count_zeros(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    let w = if ins.op2 == 32 { Width::W } else { Width::X };
    if ins.op() == IrOp::CTZ {
        cx.be.emit(enc::data_reg1(enc::DataReg1::Clz, w, gpr(dst), gpr(dst)))?;
        cx.be.emit(enc::data_reg1(enc::DataReg1::Rbit, w, gpr(dst), gpr(src)))
    } else {
        cx.be.emit(enc::data_reg1(enc::DataReg1::Clz, w, gpr(dst), gpr(src)))
    }
}
/// `popcnt`: the number of set bits, via the byte-wise `cnt`/`addv` on a scratch vector.
fn popcount(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    let tmp = fpr(cx.scratch(FPRS)?);
    // Emitted backwards (the emitter fills the buffer in reverse): `fmov_to_gpr` runs last.
    cx.be.emit(enc::fmov_to_gpr(gpr(dst), tmp))?;
    cx.be.emit(Ok(enc::addv_8b(tmp, tmp)))?;
    cx.be.emit(Ok(enc::cnt_8b(tmp, tmp)))?;
    cx.be.emit(enc::fmov_from_gpr(tmp, gpr(src)))
}

/// `~a`: an int flips the payload bits only; raw values flip every bit.
fn bnot(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    if ins.t.base() == IrType::INT {
        return cx.be.emit(enc::logical_imm(
            Logic::Eor,
            Width::X,
            gpr(dst),
            gpr(src),
            INT_HIGH_MASK,
        ));
    }
    cx.be
        .emit(enc::mvn(Width::X, gpr(dst), gpr(src), Shift::Lsl, 0))
}

/// Returns `x` for a fusable `CONV u32.i64 (CONV i64.u32 x)`.
pub(super) fn fusable_u32_source<B: Backend>(cx: &Asm<'_, B>, r: IrRef) -> Option<IrRef> {
    let ins = fusable_value(cx, r)?;
    if ins.op() != IrOp::CONV
        || ins.op2 != crate::ir::ops::conv_mode(IrType::U32, IrType::I64)
    {
        return None;
    }
    let mid = fusable_value(cx, ins.ref1())?;
    if mid.op() == IrOp::CONV
        && mid.op2 == crate::ir::ops::conv_mode(IrType::I64, IrType::U32)
        && !mid.ref1().is_const()
    {
        return Some(mid.ref1());
    }
    None
}

/// Returns `x` if `r` is a single-use `CONV i32.i64 (CONV i64.i32 x)`.
pub(super) fn fusable_i32_source<B: Backend>(cx: &Asm<'_, B>, r: IrRef) -> Option<IrRef> {
    let ins = fusable_value(cx, r)?;
    if ins.op() != IrOp::CONV
        || ins.op2 != crate::ir::ops::conv_mode(IrType::I32, IrType::I64)
    {
        return None;
    }
    let mid = fusable_value(cx, ins.ref1())?;
    if mid.op() == IrOp::CONV
        && mid.op2 == crate::ir::ops::conv_mode(IrType::I64, IrType::I32)
        && !mid.ref1().is_const()
    {
        return Some(mid.ref1());
    }
    None
}

/// Complementary left and logical right shifts have disjoint bits, so both OR and XOR
/// rotate. For 32 bits the left shift must be truncated and the right input zero-extended.
pub(super) fn fusable_rotate<B: Backend>(
    cx: &Asm<'_, B>,
    ins: IrIns,
    truncate: bool,
) -> Option<(IrRef, bool, u32)> {
    if ins.t.base() != IrType::I64 || !matches!(ins.op(), IrOp::BOR | IrOp::BXOR) {
        return None;
    }
    let pair = |l, r| {
        let narrowed = fusable_u32_source(cx, l);
        let l = narrowed
            .or_else(|| truncate.then(|| fusable_i32_source(cx, l)).flatten())
            .unwrap_or(l);
        let (left, right) = (fusable_value(cx, l)?, fusable_value(cx, r)?);
        if (left.op(), right.op()) != (IrOp::BSHL, IrOp::BSHR)
            || left.t.base() != IrType::I64
            || right.t.base() != IrType::I64
        {
            return None;
        }
        let k = (konst(cx.ir, left.ref2())? & 63) as u32;
        let n = (konst(cx.ir, right.ref2())? & 63) as u32;
        let (x, y) = (left.ref1(), right.ref1());
        if !truncate && narrowed.is_none() && k + n == 64 && x == y {
            return Some((x, false, n));
        }
        if (truncate || narrowed.is_some()) && k != 0 && n != 0 && k + n == 32 {
            let base = fusable_u32_source(cx, y)?;
            if x == base
                || x == y
                || fusable_i32_source(cx, x) == Some(base)
                || fusable_u32_source(cx, x) == Some(base)
            {
                return Some((base, true, n));
            }
        }
        None
    };
    pair(ins.ref1(), ins.ref2()).or_else(|| pair(ins.ref2(), ins.ref1()))
}

fn emit_rotate(
    cx: &mut Cx<'_, '_>,
    dst: Reg,
    base: IrRef,
    w: Width,
    amount: u32,
) -> Result<(), AsmError> {
    let src = gpr(hint_alloc(cx, base, dst, GPRS)?);
    cx.be.emit(enc::extr(w, gpr(dst), src, src, amount))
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

/// Raw shifts by `b & 63`.
fn raw_shift(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let (shift, reg_op) = match ins.op() {
        IrOp::BSHL => (Shift::Lsl, DataReg::Lsl),
        IrOp::BSHR => (Shift::Lsr, DataReg::Lsr),
        _ => (Shift::Asr, DataReg::Asr),
    };
    // `BSHR (CONV u32.i64 (CONV i64.u32 x)), c` with `c in 0..32` is a single 32-bit logical
    // right shift `lsr wD, wX, #c` / `lsrv wD, wX, wC` (writing `wD` zero-extends to 64 bits).
    if ins.op() == IrOp::BSHR
        && ins.t.base() == IrType::I64
        && shift_count_under_32(cx.ir, ins.ref2())
        && let Some(base) = fusable_u32_source(cx, ins.ref1())
    {
        let src = hint_alloc(cx, base, dst, GPRS)?;
        if let Some(k) = konst(cx.ir, ins.ref2()) {
            let amount = (k & 31) as u32;
            return if amount == 0 {
                cx.be.emit(enc::mov(Width::W, gpr(dst), gpr(src)))
            } else {
                cx.be
                    .emit(enc::shift_imm(Shift::Lsr, Width::W, gpr(dst), gpr(src), amount))
            };
        }
        let count_ref = strip_mask31(cx.ir, ins.ref2());
        let amount = cx.alloc1(count_ref, GPRS.without(src))?;
        return cx.be.emit(enc::data_reg(
            DataReg::Lsr,
            Width::W,
            gpr(dst),
            gpr(src),
            gpr(amount),
        ));
    }
    // `BSAR (CONV i32.i64 (CONV i64.i32 x)), c` with `c in 0..32`:
    // - Constant `c`: `sbfx xD, xX, #c, #(32-c)` (single instruction for 32-bit ASR + sign-extend).
    // - Variable `c` masked by `<= 31`: `asrv wD, wX, wC; sxtw xD, wD` (drops `BAND 31` + input `sxtw`).
    if ins.op() == IrOp::BSAR
        && ins.t.base() == IrType::I64
        && shift_count_under_32(cx.ir, ins.ref2())
        && let Some(base) = fusable_i32_source(cx, ins.ref1())
    {
        let src = hint_alloc(cx, base, dst, GPRS)?;
        if let Some(k) = konst(cx.ir, ins.ref2()) {
            let amount = (k & 31) as u32;
            return cx.be.emit(enc::bitfield_alias(
                enc::BitfieldAlias::Sbfx,
                Width::X,
                gpr(dst),
                gpr(src),
                amount,
                32 - amount,
            ));
        }
        let count_ref = strip_mask31(cx.ir, ins.ref2());
        let amount = cx.alloc1(count_ref, GPRS.without(src))?;
        cx.be
            .emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(dst)))?;
        return cx.be.emit(enc::data_reg(
            DataReg::Asr,
            Width::W,
            gpr(dst),
            gpr(src),
            gpr(amount),
        ));
    }
    let src = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    if let Some(k) = konst(cx.ir, ins.ref2()) {
        return cx.be.emit(enc::shift_imm(
            shift,
            Width::X,
            gpr(dst),
            gpr(src),
            (k & 63) as u32,
        ));
    }
    let amount = cx.alloc1(ins.ref2(), GPRS.without(src))?;
    cx.be.emit(enc::data_reg(
        reg_op,
        Width::X,
        gpr(dst),
        gpr(src),
        gpr(amount),
    ))
}

/// If `r` is `BAND y, 31` (on `i64`), returns `y` for 32-bit shift instructions that mask the
/// shift count by 31 in hardware.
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

/// Python `a << b`: exits for `b` outside `0..=63` (conservatively also for `0 << b`, which
/// the interpreter then computes) and when bits shift out.
fn python_shl(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let value = cx.alloc1(ins.ref1(), GPRS.without(dst))?;
    if let Some(count) = konst(cx.ir, ins.ref2()).filter(|k| (1..=63).contains(k)) {
        let count = count as u32;
        guard(cx, Cond::Ne)?;
        cx.be
            .emit(enc::cmp(Width::X, gpr(value), gpr(dst), Shift::Asr, count))?;
        return cx.be.emit(enc::shift_imm(
            Shift::Lsl,
            Width::X,
            gpr(dst),
            gpr(value),
            count,
        ));
    }
    let count = cx.alloc1(ins.ref2(), GPRS.without(dst).without(value))?;
    guard(cx, Cond::Ne)?;
    cx.be
        .emit(enc::cmp(Width::X, TMP, gpr(value), Shift::Lsl, 0))?;
    cx.be.emit(enc::data_reg(
        DataReg::Asr,
        Width::X,
        TMP,
        gpr(dst),
        gpr(count),
    ))?;
    cx.be.emit(enc::data_reg(
        DataReg::Lsl,
        Width::X,
        gpr(dst),
        gpr(value),
        gpr(count),
    ))?;
    guard(cx, Cond::Hi)?;
    cx.be.emit(enc::cmp_imm(Width::X, gpr(count), 63, false))
}

/// Python `a >> b`: exits for negative `b`, saturates `b` at 63; an int clears the low 17
/// bits, a wide int (jit-ir.md §2.1) is the plain shift.
fn python_sar(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let value = cx.alloc1(ins.ref1(), GPRS)?;
    if let Some(count) = konst(cx.ir, ins.ref2())
        .map(u64::cast_signed)
        .filter(|count| *count >= 0)
    {
        // A constant count needs no check (`x // 2**n` folds to this): program order
        // `asr`, then on a shifted int `and` clears the tag bits again.
        let count = count.min(63) as u32;
        if ins.t.base() == IrType::I64 {
            return cx.be.emit(enc::shift_imm(
                Shift::Asr,
                Width::X,
                gpr(dst),
                gpr(value),
                count,
            ));
        }
        cx.be.emit(enc::logical_imm(
            Logic::And,
            Width::X,
            gpr(dst),
            TMP,
            INT_HIGH_MASK,
        ))?;
        return cx
            .be
            .emit(enc::shift_imm(Shift::Asr, Width::X, TMP, gpr(value), count));
    }
    let count = cx.alloc1(ins.ref2(), GPRS.without(value))?;
    if ins.t.base() == IrType::I64 {
        cx.be.emit(enc::data_reg(
            DataReg::Asr,
            Width::X,
            gpr(dst),
            gpr(value),
            TMP2,
        ))?;
    } else {
        cx.be.emit(enc::logical_imm(
            Logic::And,
            Width::X,
            gpr(dst),
            TMP,
            INT_HIGH_MASK,
        ))?;
        cx.be
            .emit(enc::data_reg(DataReg::Asr, Width::X, TMP, gpr(value), TMP2))?;
    }
    cx.be.emit(enc::cond_select(
        CondSel::Csel,
        Width::X,
        TMP2,
        gpr(count),
        TMP2,
        Cond::Ls,
    ))?;
    cx.be.emit(enc::cmp_imm(Width::X, gpr(count), 63, false))?;
    cx.be.imm(TMP2, 63)?;
    guard_tbz(cx, true, gpr(count), 63)
}

/// Python `a // b` and `a % b` on payloads: exit for `b == 0` (and for `INT_MIN // -1`,
/// whose quotient leaves the int range); the quotient rounds toward minus infinity and the
/// remainder takes the divisor's sign.
fn floordiv_mod(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    if super::is_modular_sum(cx.ir, ins) {
        return modular_sum(cx, r, ins);
    }
    let floordiv = ins.op() == IrOp::FLOORDIV;
    let dst = cx.dest(r, GPRS)?;
    let left = cx.alloc1(ins.ref1(), GPRS)?;
    let right = cx.alloc1(ins.ref2(), GPRS.without(left))?;
    let quotient = gpr(cx.scratch(GPRS.without(left).without(right).without(dst))?);
    let (x, y) = (gpr(left), gpr(right));
    if floordiv {
        // Program order: p, q, zero check, quo, rem, sign test, adjust, shift, range check.
        guard(cx, Cond::Ne)?;
        cx.be
            .emit(enc::cmp(Width::X, TMP, quotient, Shift::Lsl, 0))?;
        cx.be
            .emit(enc::shift_imm(Shift::Asr, Width::X, TMP, gpr(dst), 17))?;
        cx.be
            .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), quotient, 17))?;
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            quotient,
            TMP,
            quotient,
            Cond::Mi,
        ))?;
        cx.be
            .emit(enc::add_imm(AddSub::Sub, Width::X, TMP, quotient, 1, false))?;
        cx.be.emit(enc::ccmp(
            false,
            Width::X,
            TMP2,
            CcmpOperand::Imm(0),
            0,
            Cond::Ne,
        ))?;
        cx.be.emit(enc::cmp_imm(Width::X, TMP, 0, false))?;
        cx.be.emit(enc::logical_reg(
            Logic::Eor,
            Width::X,
            TMP2,
            TMP,
            TMP2,
            Shift::Lsl,
            0,
        ))?;
        cx.be.emit(enc::mul3(
            enc::MulOp::Msub,
            Width::X,
            TMP,
            quotient,
            TMP2,
            TMP,
        ))?;
    } else {
        cx.be
            .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), quotient, 17))?;
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            quotient,
            TMP2,
            quotient,
            Cond::Mi,
        ))?;
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP2,
            quotient,
            TMP2,
            Shift::Lsl,
            0,
        ))?;
        cx.be.emit(enc::ccmp(
            false,
            Width::X,
            TMP,
            CcmpOperand::Imm(0),
            0,
            Cond::Ne,
        ))?;
        cx.be.emit(enc::cmp_imm(Width::X, quotient, 0, false))?;
        cx.be.emit(enc::logical_reg(
            Logic::Eor,
            Width::X,
            TMP,
            quotient,
            TMP2,
            Shift::Lsl,
            0,
        ))?;
        cx.be.emit(enc::mul3(
            enc::MulOp::Msub,
            Width::X,
            quotient,
            quotient,
            TMP2,
            TMP,
        ))?;
    }
    cx.be
        .emit(enc::data_reg(DataReg::Sdiv, Width::X, quotient, TMP, TMP2))?;
    // A constant divisor other than zero needs no zero check.
    if konst(cx.ir, ins.ref2()).is_none_or(|k| k.cast_signed() >> 17 == 0) {
        guard_cbz(cx, false, Width::X, TMP2)?;
    }
    cx.be
        .emit(enc::shift_imm(Shift::Asr, Width::X, TMP2, y, 17))?;
    cx.be.emit(enc::shift_imm(Shift::Asr, Width::X, TMP, x, 17))
}

/// Try `x >= m ? x - m : x` (signed); an unsigned compare then recognizes exactly
/// `[0, m)`. Otherwise divide the congruent candidate. Keeping both operands shifted gives
/// an unscaled quotient and an already-shifted remainder, including for negative `x`.
fn modular_sum(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let x = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    let m = cx.alloc1(ins.ref2(), GPRS.without(x).without(dst))?;
    let (dst, x, m) = (gpr(dst), gpr(x), gpr(m));
    let done = cx.be.e.addr();
    // Slow path: rem + (m & (rem >> 63)) is Python's nonnegative remainder.
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        dst,
        TMP,
        TMP2,
        Shift::Lsl,
        0,
    ))?;
    cx.be.emit(enc::logical_reg(
        Logic::And,
        Width::X,
        TMP2,
        m,
        TMP,
        Shift::Asr,
        63,
    ))?;
    cx.be
        .emit(enc::mul3(enc::MulOp::Msub, Width::X, TMP, TMP, m, dst))?;
    cx.be
        .emit(enc::data_reg(DataReg::Sdiv, Width::X, TMP, dst, m))?;
    cx.be.e.b_cond(Cond::Lo, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, dst, m, Shift::Lsl, 0))?;
    cx.be.emit(enc::cond_select(
        CondSel::Csel,
        Width::X,
        dst,
        TMP,
        x,
        Cond::Ge,
    ))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Subs,
        Width::X,
        TMP,
        x,
        m,
        Shift::Lsl,
        0,
    ))
}

/// Python `a // b` and `a % b` on wide ints (raw 64-bit words, jit-ir.md §2.1): exit for
/// `b == 0` and for `MIN // -1` (its quotient leaves 64 bits; `MIN % -1` is 0); the quotient
/// rounds toward minus infinity and the remainder takes the divisor's sign.
fn wide_divmod(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let floordiv = ins.op() == IrOp::FLOORDIV;
    let dst = cx.dest(r, GPRS)?;
    let left = cx.alloc1(ins.ref1(), GPRS)?;
    let right = cx.alloc1(ins.ref2(), GPRS.without(left))?;
    let quotient = gpr(cx.scratch(GPRS.without(left).without(right).without(dst))?);
    let (x, y) = (gpr(left), gpr(right));
    // Program order: zero check, [MIN // -1 check], q = x / y, rem = x - q*y, the sign test
    // `rem != 0 && (rem ^ y) < 0`, then the adjusted quotient or remainder into dst.
    if floordiv {
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            gpr(dst),
            TMP,
            quotient,
            Cond::Mi,
        ))?;
        cx.be
            .emit(enc::add_imm(AddSub::Sub, Width::X, TMP, quotient, 1, false))?;
        cx.be.emit(enc::ccmp(
            false,
            Width::X,
            TMP2,
            CcmpOperand::Imm(0),
            0,
            Cond::Ne,
        ))?;
        cx.be.emit(enc::cmp_imm(Width::X, TMP, 0, false))?;
        cx.be.emit(enc::logical_reg(
            Logic::Eor,
            Width::X,
            TMP2,
            TMP,
            y,
            Shift::Lsl,
            0,
        ))?;
        cx.be
            .emit(enc::mul3(enc::MulOp::Msub, Width::X, TMP, quotient, y, x))?;
        cx.be
            .emit(enc::data_reg(DataReg::Sdiv, Width::X, quotient, x, y))?;
        guard(cx, Cond::Eq)?;
        cx.be.emit(enc::ccmp(
            false,
            Width::X,
            x,
            CcmpOperand::Reg(TMP),
            0,
            Cond::Eq,
        ))?;
        cx.be.emit(enc::cmn_imm(Width::X, y, 1, false))?;
        cx.be.imm(TMP, 1 << 63)?;
    } else {
        cx.be.emit(enc::cond_select(
            CondSel::Csel,
            Width::X,
            gpr(dst),
            TMP2,
            quotient,
            Cond::Mi,
        ))?;
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP2,
            quotient,
            y,
            Shift::Lsl,
            0,
        ))?;
        cx.be.emit(enc::ccmp(
            false,
            Width::X,
            TMP,
            CcmpOperand::Imm(0),
            0,
            Cond::Ne,
        ))?;
        cx.be.emit(enc::cmp_imm(Width::X, quotient, 0, false))?;
        cx.be.emit(enc::logical_reg(
            Logic::Eor,
            Width::X,
            TMP,
            quotient,
            y,
            Shift::Lsl,
            0,
        ))?;
        cx.be.emit(enc::mul3(
            enc::MulOp::Msub,
            Width::X,
            quotient,
            quotient,
            y,
            x,
        ))?;
        cx.be
            .emit(enc::data_reg(DataReg::Sdiv, Width::X, quotient, x, y))?;
    }
    guard_cbz(cx, false, Width::X, y)
}

/// `CONV` (jit-ir.md §3.2).
fn conv(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (src_t, dst_t) = (conv_src(ins.op2).base(), conv_dst(ins.op2).base());
    let a = ins.ref1();
    match (src_t, dst_t) {
        (IrType::INT, IrType::FLT) => {
            let dst = cx.dest(r, FPRS)?;
            let src = cx.alloc1(a, GPRS)?;
            cx.be
                .emit(enc::int_to_fp(true, Width::X, fpr(dst), gpr(src), 17))
        }
        (IrType::FLT, IrType::F32) => {
            let dst = cx.dest(r, FPRS)?;
            let src = hint_alloc(cx, a, dst, FPRS)?;
            cx.be.emit(Ok(enc::fcvt_s_from_d(fpr(dst), fpr(src))))
        }
        (IrType::F32, IrType::FLT) => {
            let dst = cx.dest(r, FPRS)?;
            let src = hint_alloc(cx, a, dst, FPRS)?;
            cx.be.emit(Ok(enc::fcvt_d_from_s(fpr(dst), fpr(src))))
        }
        (IrType::I64, IrType::FLT) => {
            let dst = cx.dest(r, FPRS)?;
            let src = cx.alloc1(a, GPRS)?;
            cx.be
                .emit(enc::int_to_fp(true, Width::X, fpr(dst), gpr(src), 0))
        }
        (IrType::BOOL | IrType::I32 | IrType::U32 | IrType::U16 | IrType::U8, IrType::INT) => {
            let dst = cx.dest(r, GPRS)?;
            let src = hint_alloc(cx, a, dst, GPRS)?;
            cx.be
                .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), gpr(src), 17))
        }
        (IrType::INT, IrType::I64) => {
            let dst = cx.dest(r, GPRS)?;
            let src = hint_alloc(cx, a, dst, GPRS)?;
            cx.be
                .emit(enc::shift_imm(Shift::Asr, Width::X, gpr(dst), gpr(src), 17))
        }
        (IrType::I64, IrType::INT) if !ins.t.is_guard() => {
            let dst = cx.dest(r, GPRS)?;
            let src = hint_alloc(cx, a, dst, GPRS)?;
            cx.be
                .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), gpr(src), 17))
        }
        (IrType::I64, IrType::INT) => {
            let dst = cx.dest(r, GPRS)?;
            let src = cx.alloc1(a, GPRS.without(dst))?;
            guard(cx, Cond::Ne)?;
            cx.be
                .emit(enc::cmp(Width::X, TMP, gpr(src), Shift::Lsl, 0))?;
            cx.be
                .emit(enc::shift_imm(Shift::Asr, Width::X, TMP, gpr(dst), 17))?;
            cx.be
                .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), gpr(src), 17))
        }
        (IrType::FLT, IrType::INT) if is_rounded(cx.ir, a) => {
            // `floor`/`ceil`/`trunc` output is integral: convert with the same rounding
            // straight from the unrounded operand when nothing else needs the rounded value
            // (one `fcvtms`/`fcvtps`/`fcvtzs`), else truncate the rounded value. Both give 0
            // for NaN, so an unordered self-compare exits; infinities saturate past the range.
            let dst = cx.dest(r, GPRS)?;
            let (op, src) = match fusable_value(cx, a) {
                Some(round) => {
                    let op = match round.op2 {
                        FPM_FLOOR => FpInt::Fcvtms,
                        FPM_CEIL => FpInt::Fcvtps,
                        _ => FpInt::Fcvtzs,
                    };
                    (op, cx.alloc1(round.ref1(), FPRS)?)
                }
                None => (FpInt::Fcvtzs, cx.alloc1(a, FPRS)?),
            };
            guard(cx, Cond::Ne)?;
            cx.be.emit(enc::cmp(Width::X, TMP2, TMP, Shift::Lsl, 0))?;
            cx.be
                .emit(enc::shift_imm(Shift::Asr, Width::X, TMP2, gpr(dst), 17))?;
            cx.be
                .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), TMP, 17))?;
            guard(cx, Cond::Vs)?;
            cx.be
                .emit(Ok(enc::fcmp(false, fpr(src), Some(fpr(src)))))?;
            cx.be.emit(enc::fp_to_int(op, Width::X, TMP, fpr(src)))
        }
        (IrType::FLT, IrType::INT) => {
            let dst = cx.dest(r, GPRS)?;
            let src = cx.alloc1(a, FPRS)?;
            let back = cx.scratch(FPRS.without(src))?;
            guard(cx, Cond::Ne)?;
            cx.be.emit(enc::cmp(Width::X, TMP2, TMP, Shift::Lsl, 0))?;
            cx.be
                .emit(enc::shift_imm(Shift::Asr, Width::X, TMP2, gpr(dst), 17))?;
            cx.be
                .emit(enc::shift_imm(Shift::Lsl, Width::X, gpr(dst), TMP, 17))?;
            guard(cx, Cond::Ne)?;
            cx.be
                .emit(Ok(enc::fcmp(false, fpr(back), Some(fpr(src)))))?;
            cx.be
                .emit(enc::int_to_fp(true, Width::X, fpr(back), TMP, 0))?;
            cx.be
                .emit(enc::fp_to_int(FpInt::Fcvtzs, Width::X, TMP, fpr(src)))
        }
        (IrType::VAL | IrType::U8 | IrType::U16 | IrType::U32 | IrType::I32, IrType::I64) => {
            let dst = cx.dest(r, GPRS)?;
            let src = hint_alloc(cx, a, dst, GPRS)?;
            if dst != src {
                cx.be.emit(enc::mov(Width::X, gpr(dst), gpr(src)))?;
            }
            Ok(())
        }
        (IrType::I64, IrType::I32) => {
            let dst = cx.dest(r, GPRS)?;
            if !ins.t.is_guard()
                && let Some(inner) = fusable_value(cx, a)
                && let Some((base, _, amount)) = fusable_rotate(cx, inner, true)
            {
                cx.be.emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(dst)))?;
                return emit_rotate(cx, dst, base, Width::W, amount);
            }
            // Fuse `CONV i64.i32 (BSHL x, k)` for `1 <= k <= 31` into a single `sbfiz xD, xX, #k, #(32-k)`,
            // or variable `BSHL x, (y & 31)` into `lslv wD, wX, wY; sxtw xD, wD`.
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.op(a) == IrOp::BSHL
                && !cx.ir.ins(a).ref1().is_const()
            {
                let shl = cx.ir.ins(a);
                if let Some(k) = konst(cx.ir, shl.ref2()) {
                    let amount = (k & 63) as u32;
                    if (1..32).contains(&amount) {
                        let src = hint_alloc(cx, shl.ref1(), dst, GPRS)?;
                        return cx.be.emit(enc::bitfield_alias(
                            enc::BitfieldAlias::Sbfiz,
                            Width::X,
                            gpr(dst),
                            gpr(src),
                            amount,
                            32 - amount,
                        ));
                    }
                } else if shift_count_under_32(cx.ir, shl.ref2()) {
                    let src = hint_alloc(cx, shl.ref1(), dst, GPRS)?;
                    let count_ref = strip_mask31(cx.ir, shl.ref2());
                    let amount = cx.alloc1(count_ref, GPRS.without(src))?;
                    cx.be
                        .emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(dst)))?;
                    return cx.be.emit(enc::data_reg(
                        DataReg::Lsl,
                        Width::W,
                        gpr(dst),
                        gpr(src),
                        gpr(amount),
                    ));
                }
            }
            // Fuse `CONV i64.i32 (BXOR/BAND/BOR x, (BSHL y, k))` or `(BXOR/BAND/BOR x, y)`
            // where the inner `bitop` has no other uses: emit `op wD, wX, wY{, shift #k}` +
            // `sxtw xD, wD` (for `BSHL` by `k in 0..32`, avoids the separate `lsl` + `sxtw` on
            // the shifted operand!).
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.ty(a).base() == IrType::I64
                && matches!(cx.ir.op(a), IrOp::BAND | IrOp::BOR | IrOp::BXOR)
            {
                let inner = cx.ir.ins(a);
                let logic = match inner.op() {
                    IrOp::BAND => Logic::And,
                    IrOp::BOR => Logic::Orr,
                    _ => Logic::Eor,
                };
                if let Some((other, base, shift, amount)) =
                    fusable_arm64_shift32(cx, inner.ref1(), inner.ref2())
                {
                    let left = hint_alloc(cx, other, dst, GPRS)?;
                    let right = if base == other {
                        left
                    } else {
                        cx.alloc1(base, GPRS.without(left))?
                    };
                    cx.be
                        .emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(dst)))?;
                    return cx.be.emit(enc::logical_reg(
                        logic,
                        Width::W,
                        gpr(dst),
                        gpr(left),
                        gpr(right),
                        shift,
                        amount,
                    ));
                }
            }
            let src = hint_alloc(cx, a, dst, GPRS)?;
            cx.be
                .emit(enc::extend(ExtendOp::Sxtw, Width::X, gpr(dst), gpr(src)))
        }
        (IrType::I64, IrType::U32) => {
            let dst = cx.dest(r, GPRS)?;
            if !ins.t.is_guard()
                && let Some(inner) = fusable_value(cx, a)
                && let Some((base, _, amount)) = fusable_rotate(cx, inner, true)
            {
                return emit_rotate(cx, dst, base, Width::W, amount);
            }
            // Fuse `CONV i64.u32 (BSHL x, k)` (`1 <= k <= 31`) into `lsl wD, wX, #k`
            // (writing `wD` zero-extends to 64 bits in one instruction).
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.op(a) == IrOp::BSHL
                && !cx.ir.ins(a).ref1().is_const()
            {
                let shl = cx.ir.ins(a);
                if let Some(k) = konst(cx.ir, shl.ref2()) {
                    let amount = (k & 63) as u32;
                    if (1..32).contains(&amount) {
                        let src = hint_alloc(cx, shl.ref1(), dst, GPRS)?;
                        return cx.be.emit(enc::shift_imm(
                            Shift::Lsl,
                            Width::W,
                            gpr(dst),
                            gpr(src),
                            amount,
                        ));
                    }
                } else if shift_count_under_32(cx.ir, shl.ref2()) {
                    let src = hint_alloc(cx, shl.ref1(), dst, GPRS)?;
                    let count_ref = strip_mask31(cx.ir, shl.ref2());
                    let amount = cx.alloc1(count_ref, GPRS.without(src))?;
                    return cx.be.emit(enc::data_reg(
                        DataReg::Lsl,
                        Width::W,
                        gpr(dst),
                        gpr(src),
                        gpr(amount),
                    ));
                }
            }
            // Fuse `CONV i64.u32 (BXOR/BAND/BOR x, (shift32 y, k))` into a single 32-bit
            // `op wD, wX, wY, shift #k` (automatically zero-extended to 64 bits!).
            if !a.is_const()
                && a > cx.fuseref
                && !has_reg(cx.reg(a))
                && cx.spill(a) == 0
                && !cx.ir.ty(a).is_phi()
                && cx.ir.ty(a).base() == IrType::I64
                && matches!(cx.ir.op(a), IrOp::BAND | IrOp::BOR | IrOp::BXOR)
            {
                let inner = cx.ir.ins(a);
                let logic = match inner.op() {
                    IrOp::BAND => Logic::And,
                    IrOp::BOR => Logic::Orr,
                    _ => Logic::Eor,
                };
                if let Some((other, base, shift, amount)) =
                    fusable_arm64_shift32(cx, inner.ref1(), inner.ref2())
                {
                    let left = hint_alloc(cx, other, dst, GPRS)?;
                    let right = if base == other {
                        left
                    } else {
                        cx.alloc1(base, GPRS.without(left))?
                    };
                    return cx.be.emit(enc::logical_reg(
                        logic,
                        Width::W,
                        gpr(dst),
                        gpr(left),
                        gpr(right),
                        shift,
                        amount,
                    ));
                }
            }
            let src = hint_alloc(cx, a, dst, GPRS)?;
            cx.be.emit(enc::mov(Width::W, gpr(dst), gpr(src)))
        }
        (IrType::I64, IrType::U8 | IrType::U16) => {
            let dst = cx.dest(r, GPRS)?;
            let src = cx.alloc1(a, GPRS)?;
            let mask = if dst_t == IrType::U8 { 0xff } else { 0xffff };
            cx.be.emit(enc::logical_imm(
                Logic::And,
                Width::W,
                gpr(dst),
                gpr(src),
                mask,
            ))
        }
        _ => Err(AsmError::Unsupported(IrOp::CONV)),
    }
}

// ── compares ────────────────────────────────────────────────────────────────────────

/// The condition under which an int compare `op` fails (`unsigned` for pointers).
const fn int_fail(op: IrOp, unsigned: bool) -> Cond {
    match (op, unsigned) {
        (IrOp::LT, false) => Cond::Ge,
        (IrOp::GE, false) => Cond::Lt,
        (IrOp::LE, false) => Cond::Gt,
        (IrOp::GT, false) => Cond::Le,
        (IrOp::LT | IrOp::ULT, _) => Cond::Hs,
        (IrOp::GE | IrOp::UGE, _) => Cond::Lo,
        (IrOp::LE | IrOp::ULE, _) => Cond::Hi,
        (IrOp::GT | IrOp::UGT | IrOp::ABC, _) => Cond::Ls,
        (IrOp::EQ, _) => Cond::Ne,
        _ => Cond::Eq,
    }
}

/// The condition under which a float compare `op` fails after `fcmp a, b` (unordered sets
/// C and V).
const fn fp_fail(op: IrOp) -> Cond {
    match op {
        IrOp::LT => Cond::Pl,
        IrOp::GE => Cond::Lt,
        IrOp::LE => Cond::Hi,
        IrOp::GT => Cond::Le,
        IrOp::ULT => Cond::Ge,
        IrOp::UGE => Cond::Mi,
        IrOp::ULE => Cond::Gt,
        IrOp::UGT => Cond::Ls,
        IrOp::EQ => Cond::Ne,
        _ => Cond::Eq,
    }
}

/// Materialize a Python numeric predicate without an exit when its truth changes.
fn compare_value(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns, op: IrOp) -> Result<(), AsmError> {
    let dst = gpr(cx.dest(r, GPRS)?);
    let (holds, compare) = compare_flags(cx, r, ins, op, RegSet::EMPTY)?;
    cx.be.emit(enc::cset(Width::W, dst, holds))?;
    compare.map_or(Ok(()), |word| cx.be.emit(Ok(word)))
}

/// The flags of compare `r` (a materialized `CMPxx` `cmp` with predicate `op`, or a
/// `SELECT` fusing it) as the condition that holds when the compare does, with the
/// `cmp`/`fcmp` to emit before their reader: none when an earlier compare of the pair is
/// sure to leave them ([`flags`]), else one the way round of its run. Operands are
/// allocated outside `held`.
fn compare_flags(
    cx: &mut Cx<'_, '_>,
    r: IrRef,
    cmp: IrIns,
    op: IrOp,
    held: RegSet,
) -> Result<(Cond, Option<u32>), AsmError> {
    let (x, y, op) = flags::fused_operands(cx.ir, cmp, op);
    let (x, y, op) = if flags::link(cx, r).swapped {
        (y, x, op.swapped().unwrap_or(op))
    } else {
        (x, y, op)
    };
    let fp = cx.ir.ty(x).is_fp();
    let holds = if fp { fp_fail(op) } else { int_fail(op, false) }.invert();
    if flags::flags_ready(cx, r) {
        return Ok((holds, None));
    }
    let word = if fp {
        let left = cx.alloc1(x, FPRS.minus(held))?;
        let right = if konst(cx.ir, y) == Some(0) {
            None
        } else {
            Some(fpr(cx.alloc1(y, FPRS.minus(held).without(left))?))
        };
        enc::fcmp(false, fpr(left), right)
    } else {
        let left = cx.alloc1(x, GPRS.minus(held))?;
        if let Some(word) = konst(cx.ir, y).and_then(|k| addsub_imm(true, true, Gpr::ZR, gpr(left), k)) {
            word
        } else {
            let right = cx.alloc1(y, GPRS.minus(held).without(left))?;
            enc::cmp(Width::X, gpr(left), gpr(right), Shift::Lsl, 0).map_err(asm_error)?
        }
    };
    Ok((holds, Some(word)))
}

/// The compare guards and `ABC` (LuaJIT `asm_comp`): `cmp`/`fcmp` and a branch to the exit
/// when the compare fails; `== 0`/`!= 0` become `cbnz`/`cbz`.
fn compare(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    if implied_by_next_abc(cx, r, ins) {
        return Ok(());
    }
    let mut op = ins.op();
    let (mut a, mut b) = (ins.ref1(), ins.ref2());
    if cx.ir.ty(a).is_fp() {
        if konst(cx.ir, b) == Some(0) {
            let left = cx.alloc1(a, FPRS)?;
            guard(cx, fp_fail(op))?;
            return cx.be.emit(Ok(enc::fcmp(false, fpr(left), None)));
        }
        let left = cx.alloc1(a, FPRS)?;
        let right = cx.alloc1(b, FPRS.without(left))?;
        guard(cx, fp_fail(op))?;
        return cx
            .be
            .emit(Ok(enc::fcmp(false, fpr(left), Some(fpr(right)))));
    }
    if op == IrOp::ABC {
        // `b <u a` holds: compare (a, b) as UGT.
    } else if a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
        op = op.swapped().unwrap_or(op);
    }
    let unsigned = cx.ir.ty(a).base() == IrType::PTR;
    if matches!(op, IrOp::EQ | IrOp::NE) && konst(cx.ir, b) == Some(0) {
        if let Some(and) = fusable_value(cx, a)
            && and.op() == IrOp::BAND
        {
            return test_mask(cx, and, op == IrOp::EQ);
        }
        let left = cx.alloc1(a, GPRS)?;
        return guard_cbz(cx, op == IrOp::EQ, Width::X, gpr(left));
    }
    if matches!(op, IrOp::LT | IrOp::GE) && !unsigned && konst(cx.ir, b) == Some(0) {
        // The sign bit decides a signed compare with zero (ints keep it at bit 63 too).
        let left = cx.alloc1(a, GPRS)?;
        return guard_tbz(cx, op == IrOp::GE, gpr(left), 63);
    }
    let mut shift = if a != b { fusable_arm64_shift(cx, b) } else { None };
    if a != b && !b.is_const() && shift.is_none()
        && let Some(swapped) = op.swapped()
        && let Some(lhs) = fusable_arm64_shift(cx, a)
    {
        core::mem::swap(&mut a, &mut b);
        op = swapped;
        shift = Some(lhs);
    }
    let left = cx.alloc1(a, GPRS)?;
    let word = if let Some(word) =
        konst(cx.ir, b).and_then(|k| addsub_imm(true, true, Gpr::ZR, gpr(left), k))
    {
        word
    } else {
        let (base, shift, amount) = shift.unwrap_or((b, Shift::Lsl, 0));
        let right = cx.alloc1(base, GPRS.without(left))?;
        enc::cmp(Width::X, gpr(left), gpr(right), shift, amount).map_err(asm_error)?
    };
    guard(cx, int_fail(op, unsigned))?;
    cx.be.emit(Ok(word))
}

/// Exits on a nonzero (for EQ) or zero (for NE) intersection, without materializing the AND.
fn test_mask(cx: &mut Cx<'_, '_>, and: IrIns, nonzero: bool) -> Result<(), AsmError> {
    let (mut a, mut b) = (and.ref1(), and.ref2());
    if a.is_const() && !b.is_const() {
        core::mem::swap(&mut a, &mut b);
    }
    let left = cx.alloc1(a, GPRS)?;
    let fail = if nonzero { Cond::Ne } else { Cond::Eq };
    if let Some(mask) = konst(cx.ir, b) {
        if mask.is_power_of_two() {
            return guard_tbz(cx, nonzero, gpr(left), mask.trailing_zeros());
        }
        if let Ok(word) = enc::tst_imm(Width::X, gpr(left), mask) {
            guard(cx, fail)?;
            return cx.be.emit(Ok(word));
        }
    }
    let (base, shift, amount) = fusable_arm64_shift(cx, b).unwrap_or((b, Shift::Lsl, 0));
    let right = cx.alloc1(base, GPRS.without(left))?;
    guard(cx, fail)?;
    cx.be
        .emit(enc::tst(Width::X, gpr(left), gpr(right), shift, amount))
}

/// True for `GE i, 0` followed by `ABC len, i` in the same snapshot before any
/// load, side effect, call or loop boundary: the unsigned check exits for a negative index.
pub(super) fn implied_by_next_abc<B: Backend>(cx: &Asm<'_, B>, r: IrRef, ins: IrIns) -> bool {
    if ins.op() != IrOp::GE
        || konst(cx.ir, ins.ref2()) != Some(0)
        || cx.ir.ty(ins.ref1()).base() != IrType::I64
    {
        return false;
    }
    let Some(snap) = cx.ir.snapshot_at(r) else { return false };
    let end = cx.ir.snaps().get(snap as usize + 1).map_or(cx.orignins, |s| s.ins);
    for n in r.0 + 1..end.0 {
        let next = cx.ir.ins(IrRef(n));
        let op = next.op();
        use crate::ir::OpClass;
        let safe = matches!(op.info().class, OpClass::Pure | OpClass::Addr | OpClass::Guard)
            || op == IrOp::NOP;
        if !safe || op.is_call_point() || matches!(op, IrOp::LOOP | IrOp::POLL) {
            break;
        }
        if op == IrOp::ABC && next.t.is_guard() && next.ref2() == ins.ref1()
            && abc_length_bounded(cx.ir, next.ref1())
        {
            return true;
        }
    }
    false
}

/// Bounds reject all negative indices only if the length is at most 2**63.
fn abc_length_bounded(ir: &IrBuf, len: IrRef) -> bool {
    if let Some(k) = konst(ir, len) {
        return k <= 1 << 63;
    }
    let ins = ir.ins(len);
    if ins.t.is_phi() {
        return false;
    }
    match ins.op() {
        IrOp::CONV => matches!(conv_src(ins.op2).base(), IrType::U32 | IrType::U16 | IrType::U8),
        IrOp::FLOAD => matches!(
            Field::from_u16(ins.op2),
            Some(
                Field::ListLen
                    | Field::TupleLen
                    | Field::StrLength
                    | Field::BytesLen
                    | Field::ByteArrayLen
                    | Field::JsTaLength
                    | Field::BackingByteLen
            )
        ),
        _ => false,
    }
}

// ── memory ──────────────────────────────────────────────────────────────────────────

/// The byte offset of `IREF obj, i`.
const fn iref_offset(index: u16) -> i64 {
    16 + 8 * index as i64
}

/// Fuses a load/store address into `[base, #offset]` or `[base, index{, lsl #scale}]`
/// when its producer has no register and can be folded; otherwise uses `[reg]`.
fn mem_operand(cx: &mut Cx<'_, '_>, at: IrRef, size: u32) -> Result<Addr, AsmError> {
    mem_operand_avoiding(cx, at, size, RegSet::EMPTY)
}

/// [`mem_operand`] whose base and index never take a register of `avoid` (a store's value,
/// allocated first: allocating it after the address could evict the address's register).
fn mem_operand_avoiding(
    cx: &mut Cx<'_, '_>,
    at: IrRef,
    size: u32,
    avoid: RegSet,
) -> Result<Addr, AsmError> {
    let allow = GPRS.minus(avoid);
    let ins = cx.ir.ins(at);
    // An invariant constant offset can fuse across the loop; an indexed address needs
    // both registers and only fuses within it.
    if cx.can_fold_address(at) {
        // Fold AREF (FREF receiver first_slot) constant into a single load/store,
        // rather than allocating a register for the interior array base.
        if ins.op() == IrOp::AREF
            && let Some(k) = konst(cx.ir, ins.ref2())
            && cx.ir.op(ins.ref1()) == IrOp::FREF
            && cx.can_fold_address(ins.ref1())
        {
            let first = cx.ir.ins(ins.ref1());
            if let Some(field) = Field::from_u16(first.op2)
                && let Some(offset) = (k as i64).checked_mul(8)
                    .and_then(|n| n.checked_add(i64::from(field.offset())))
                && offset >= 0 && offset % i64::from(size) == 0
                && offset / i64::from(size) <= 4095
            {
                let base = cx.alloc1(first.ref1(), allow)?;
                return Ok(Addr::Scaled(gpr(base), offset));
            }
        }
        let offset = match ins.op() {
            IrOp::FREF => Field::from_u16(ins.op2).map(|field| i64::from(field.offset())),
            IrOp::IREF => Some(iref_offset(ins.op2)),
            IrOp::AREF => konst(cx.ir, ins.ref2()).map(|k| 8 * k as i64),
            // `XLOAD`/`XSTORE` through `ADD ptr, KI64` (frame and heap-frame slots).
            IrOp::ADD if ins.t.base() == IrType::PTR && !ins.ref1().is_const() => {
                konst(cx.ir, ins.ref2()).map(|k| k as i64)
            }
            _ => None,
        };
        if let Some(offset) = offset
            && offset >= 0
            && offset % i64::from(size) == 0
            && offset / i64::from(size) <= 4095
        {
            let base = cx.alloc1(ins.ref1(), allow)?;
            return Ok(Addr::Scaled(gpr(base), offset));
        }
        if let Some(offset) = offset
            && (-256..256).contains(&offset)
        {
            let base = cx.alloc1(ins.ref1(), allow)?;
            return Ok(Addr::Unscaled(gpr(base), offset));
        }
        if !ins.ref2().is_const() && at > cx.fuseref {
            let indexed = match ins.op() {
                IrOp::AREF if size == 8 => Some((ins.ref2(), true)),
                IrOp::ADD if ins.t.base() == IrType::PTR => {
                    let (idx, scaled) = match fusable_arm64_shift(cx, ins.ref2()) {
                        Some((idx, Shift::Lsl, scale))
                            if size > 1 && scale == size.trailing_zeros() => (idx, true),
                        _ => (ins.ref2(), false),
                    };
                    Some((idx, scaled))
                }
                _ => None,
            };
            if let Some((index, scaled)) = indexed {
                let base = cx.alloc1(ins.ref1(), allow)?;
                let index = cx.alloc1(index, allow.without(base))?;
                return Ok(Addr::Index(gpr(base), gpr(index), enc::IndexExt::Lsl, scaled));
            }
        }
    }
    let base = cx.alloc1(at, allow)?;
    Ok(Addr::Scaled(gpr(base), 0))
}

/// `FREF`, `IREF` and `AREF` assembled as address arithmetic.
fn address(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let dst = cx.dest(r, GPRS)?;
    let base = hint_alloc(cx, ins.ref1(), dst, GPRS)?;
    let offset = match ins.op() {
        IrOp::FREF => Field::from_u16(ins.op2)
            .map(|field| u64::from(field.offset()))
            .ok_or(AsmError::BadIr("unknown field"))?,
        IrOp::IREF => iref_offset(ins.op2) as u64,
        _ => {
            let Some(k) = konst(cx.ir, ins.ref2()) else {
                let index = cx.alloc1(ins.ref2(), GPRS.without(base))?;
                let (d, b, i) = (gpr(dst), gpr(base), gpr(index));
                return cx.be.emit(enc::add_shifted(
                    AddSub::Add,
                    Width::X,
                    d,
                    b,
                    i,
                    Shift::Lsl,
                    3,
                ));
            };
            k.wrapping_mul(8)
        }
    };
    if let Some(word) = addsub_imm(false, false, gpr(dst), gpr(base), offset) {
        return cx.be.emit(Ok(word));
    }
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        gpr(dst),
        gpr(base),
        TMP,
        Shift::Lsl,
        0,
    ))?;
    cx.be.imm(TMP, offset)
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

    let exit = cx.be.stub_addr(cx.snapno);
    if layout.kind == DictProbeKind::Bucket {
        cx.be.emit(enc::mov(Width::X, dst, slot))?;
    }
    let done = cx.be.e.addr();
    let (found, empty) = if layout.kind == DictProbeKind::Absent { (exit, done) } else { (done, exit) };

    // Advance: perturb >>= 5; slot = (slot * 5 + perturb + 1) & mask.
    cx.be.emit(enc::b(0))?;
    let back = cx.be.e.pos();
    cx.be.emit(enc::logical_reg(
        Logic::And,
        Width::X,
        slot,
        slot,
        mask,
        Shift::Lsl,
        0,
    ))?;
    cx.be
        .emit(enc::add_imm_any(AddSub::Add, Width::X, slot, slot, 1))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        slot,
        slot,
        perturb,
        Shift::Lsl,
        0,
    ))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        slot,
        slot,
        slot,
        Shift::Lsl,
        2,
    ))?;
    cx.be
        .emit(enc::shift_imm(Shift::Lsr, Width::X, perturb, perturb, 5))?;
    let advance = cx.be.e.addr();

    cx.be.e.b_cond(Cond::Eq, exit).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, TMP, hash, Shift::Lsl, 0))?;
    if layout.general {
        cx.be
            .emit(enc::ldst(IntMem::LdrX, TMP, Addr::Scaled(TMP2, 0)))?;
    } else {
        let off = i64::from(Field::StrHash.offset());
        cx.be
            .emit(enc::ldst(IntMem::LdrX, TMP, Addr::Scaled(TMP, off)))?;
        cx.be.emit(enc::logical_imm(
            Logic::And,
            Width::X,
            TMP,
            TMP,
            PAYLOAD_MASK,
        ))?;
    }
    cx.be.e.b_cond(Cond::Eq, found).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, TMP, key, Shift::Lsl, 0))?;
    let key_offset = if layout.general { 8 } else { 0 };
    cx.be
        .emit(enc::ldst(IntMem::LdrX, TMP, Addr::Scaled(TMP2, key_offset)))?;
    if layout.general {
        // General entry = (index * 3) Value words.
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP2,
            entries,
            TMP2,
            Shift::Lsl,
            3,
        ))?;
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP2,
            dst,
            dst,
            Shift::Lsl,
            1,
        ))?;
    } else {
        cx.be.emit(enc::add_shifted(
            AddSub::Add,
            Width::X,
            TMP2,
            entries,
            dst,
            Shift::Lsl,
            4,
        ))?;
    }

    cx.be.e.b_cond(Cond::Eq, advance).map_err(asm_error)?;
    cx.be.e.b_cond(Cond::Hi, empty).map_err(asm_error)?;
    if layout.width_log == 0 {
        cx.be
            .emit(enc::cmp_imm(Width::W, dst, layout.dummy(), false))?;
    } else {
        cx.be.emit(enc::cmp(Width::W, dst, TMP, Shift::Lsl, 0))?;
        cx.be.imm(TMP, u64::from(layout.dummy()))?;
    }
    cx.be.emit(enc::ldst(
        load_op(layout.width()),
        dst,
        Addr::Index(indices, slot, enc::IndexExt::Lsl, layout.width_log != 0),
    ))?;
    let offset = cx.be.e.addr().wrapping_sub(cx.be.e.addr_of(back)) as i64;
    cx.be.patch(back, enc::b(offset).map_err(asm_error)?);

    cx.be.emit(enc::mov(Width::X, perturb, hash))?;
    cx.be.emit(enc::logical_reg(
        Logic::And,
        Width::X,
        slot,
        hash,
        mask,
        Shift::Lsl,
        0,
    ))
}

/// The integer load of `width` bytes.
const fn load_op(width: u32) -> IntMem {
    match width {
        1 => IntMem::Ldrb,
        2 => IntMem::Ldrh,
        4 => IntMem::LdrW,
        _ => IntMem::LdrX,
    }
}

/// The integer store of `width` bytes.
const fn store_op(width: u32) -> IntMem {
    match width {
        1 => IntMem::Strb,
        2 => IntMem::Strh,
        4 => IntMem::StrW,
        _ => IntMem::StrX,
    }
}

/// The slot `slot` of the loop frame.
fn slot_addr(slot: u16) -> Result<Addr, AsmError> {
    if slot > 4095 {
        return Err(AsmError::Unsupported(IrOp::SLOAD));
    }
    Ok(Addr::Scaled(BASE, 8 * i64::from(slot)))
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

    // An ambiguous string collision exits. EMPTY is distinct from a proven hit
    // in both result modes; the recorder guards the outcome before mutation.
    let exit = cx.be.stub_addr(cx.snapno);
    let done = cx.be.e.addr();
    if args.layout.bucket {
        cx.be.emit(enc::mvn(Width::X, dst, slot, Shift::Lsl, 0))?;
    } else {
        cx.be.imm(dst, u64::MAX)?;
    }
    let empty = cx.be.e.addr();

    // Advance: slot = (slot + 1) & mask.
    cx.be.emit(enc::b(0))?;
    let back = cx.be.e.pos();
    cx.be.emit(enc::logical_reg(
        Logic::And,
        Width::X,
        slot,
        slot,
        mask,
        Shift::Lsl,
        0,
    ))?;
    cx.be
        .emit(enc::add_imm_any(AddSub::Add, Width::X, slot, slot, 1))?;
    let advance = cx.be.e.addr();

    cx.be.e.b(done).map_err(asm_error)?;
    if args.layout.bucket {
        cx.be.emit(enc::mov(Width::X, dst, slot))?;
    }
    if let Some(key) = key {
        let identity = args.layout.matching == TableProbeMatch::Identity;
        cx.be.e.b_cond(Cond::Ne, if identity { advance } else { exit }).map_err(asm_error)?;
        cx.be.emit(enc::cmp(Width::X, TMP, key, Shift::Lsl, 0))?;
        cx.be.emit(enc::ldst(
            IntMem::LdrX,
            TMP,
            Addr::Scaled(TMP2, i64::from(args.layout.key_offset)),
        ))?;
    }
    if args.layout.matching != TableProbeMatch::Identity {
        cx.be.e.b_cond(Cond::Ne, advance).map_err(asm_error)?;
        cx.be.emit(enc::cmp(Width::X, TMP, hash, Shift::Lsl, 0))?;
        cx.be.emit(enc::ldst(
            IntMem::LdrX,
            TMP,
            Addr::Scaled(TMP2, i64::from(args.layout.hash_offset)),
        ))?;
    }
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        TMP2,
        entries,
        dst,
        Shift::Lsl,
        u32::from(args.layout.stride_log),
    ))?;
    cx.be.e.b_cond(Cond::Eq, empty).map_err(asm_error)?;
    cx.be.emit(enc::cmn_imm(Width::W, dst, 1, false))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrW,
        dst,
        Addr::Index(slots, slot, enc::IndexExt::Lsl, true),
    ))?;
    let offset = cx.be.e.addr().wrapping_sub(cx.be.e.addr_of(back)) as i64;
    cx.be.patch(back, enc::b(offset).map_err(asm_error)?);

    cx.be.emit(enc::logical_reg(
        Logic::And,
        Width::X,
        slot,
        hash,
        mask,
        Shift::Lsl,
        0,
    ))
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
            let width = 1_u32 << (ins.op2 & XLOAD_WIDTH);
            (value, width, ins.t.is_guard(), false)
        }
        _ => (true, 8, ins.t.is_guard(), false),
    };
    let dst = dest_if_used(cx, r)?;
    let addr = match op {
        IrOp::SLOAD => slot_addr(ins.op1)?,
        IrOp::FLOAD => {
            let field = Field::from_u16(ins.op2).ok_or(AsmError::BadIr("unknown field"))?;
            let base = cx.alloc1(ins.ref1(), GPRS)?;
            Addr::Scaled(gpr(base), i64::from(field.offset()))
        }
        IrOp::XLOAD => mem_operand(cx, ins.ref1(), width)?,
        _ => mem_operand(cx, ins.ref1(), 8)?,
    };
    let t = ins.t.base();
    if !value_word && t == IrType::F32 {
        return match dst {
            Some(dst) => cx.be.emit(enc::ldst_fp_s(FpMem::Ldr, fpr(dst), addr)),
            None => Ok(()),
        };
    }
    if !value_word && t == IrType::FLT {
        // The raw binary64 bits, a NaN's payload included (jit-ir.md §2).
        if let Some(dst) = dst {
            cx.be.emit(enc::ldst_fp(FpMem::Ldr, fpr(dst), addr))?;
        }
        return Ok(());
    }
    if !value_word || t.is_raw() {
        let Some(dst) = dst else {
            return Ok(());
        };
        // A 4-byte `i32` sign-extends (the `CONV i32.i64` that may follow is a move).
        let op = if width == 4 && t == IrType::I32 {
            IntMem::Ldrsw
        } else {
            load_op(width)
        };
        return cx.be.emit(enc::ldst(op, gpr(dst), addr));
    }
    if t == IrType::VAL {
        let Some(dst) = dst else {
            return Ok(());
        };
        return cx.be.emit(enc::ldst(IntMem::LdrX, gpr(dst), addr));
    }
    if t == IrType::FLT && !checked {
        let Some(dst) = dst else {
            return Ok(());
        };
        return cx.be.emit(enc::ldst_fp(FpMem::Ldr, fpr(dst), addr));
    }
    unbox(cx, t, TMP, dst, checked, ints)?;
    cx.be.emit(enc::ldst(IntMem::LdrX, TMP, addr))
}

/// One aligned sequentially consistent access; use exclusives without LSE.
fn atomic(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let op = ins.op();
    let ty = if op == IrOp::ATSTORE { cx.ir.ty(ins.ref2()) } else { ins.t }.base();
    let shift = ty.width().trailing_zeros();
    let dst = dest_if_used(cx, r)?;
    // Exclusive loops and CAS may write the result register before consuming all the inputs.
    let allow = dst.map_or(GPRS, |dst| GPRS.without(dst));
    let addr = cx.alloc1(ins.ref1(), allow)?;
    let allow = allow.without(addr);
    let at = gpr(addr);
    if op == IrOp::ATSTORE {
        let source = if konst(cx.ir, ins.ref2()) == Some(0) { Gpr::ZR } else { gpr(cx.alloc1(ins.ref2(), allow)?) };
        return cx.be.emit(enc::release_store(shift, source, at));
    }
    let old = dst.map_or(TMP, gpr);
    if op == IrOp::ATLOAD {
        if ty == IrType::I32 && dst.is_some() {
            cx.be.emit(enc::extend(ExtendOp::Sxtw, Width::X, old, old))?;
        }
        return cx.be.emit(enc::acquire_load(shift, old, at));
    }
    let (rhs, replacement) = if op == IrOp::ATCAS {
        let pair = cx.ir.ins(ins.ref2());
        let rhs = cx.alloc1(pair.ref1(), allow)?;
        let replacement = cx.alloc1(pair.ref2(), allow.without(rhs))?;
        (rhs, Some(replacement))
    } else {
        (cx.alloc1(ins.ref2(), allow)?, None)
    };
    let status = if !cx.be.lse && dst.is_none() {
        let saved = allow.without(rhs);
        gpr(cx.scratch(replacement.map_or(saved, |reg| saved.without(reg)))?)
    } else {
        TMP
    };
    let rhs = gpr(rhs);
    let replacement = replacement.map(gpr);
    if ty == IrType::I32 && dst.is_some() {
        cx.be.emit(enc::extend(ExtendOp::Sxtw, Width::X, old, old))?;
    }
    if cx.be.lse {
        if let Some(replacement) = replacement {
            cx.be.emit(enc::lse_cas(shift, old, replacement, at))?;
            return cx.be.emit(enc::mov(Width::W, old, rhs));
        }
        let (mode, source) = match op {
            IrOp::ATADD => (enc::LseOp::Add, rhs),
            IrOp::ATSUB => (enc::LseOp::Add, TMP2),
            IrOp::ATAND => (enc::LseOp::Clear, TMP2),
            IrOp::ATOR => (enc::LseOp::Set, rhs),
            IrOp::ATXOR => (enc::LseOp::Xor, rhs),
            IrOp::ATXCHG => (enc::LseOp::Swap, rhs),
            _ => unreachable!("atomic RMW"),
        };
        cx.be.emit(enc::lse_rmw(mode, shift, old, source, at))?;
        return match op {
            IrOp::ATSUB => cx.be.emit(enc::neg(Width::W, false, TMP2, rhs, Shift::Lsl, 0)),
            IrOp::ATAND => cx.be.emit(enc::mvn(Width::W, TMP2, rhs, Shift::Lsl, 0)),
            _ => Ok(()),
        };
    }
    let mismatch = if replacement.is_some() {
        let done = cx.be.e.addr();
        cx.be.emit(Ok(enc::clear_exclusive()))?;
        let clear = cx.be.e.addr();
        cx.be.e.b(done).map_err(asm_error)?;
        Some(clear)
    } else {
        None
    };
    cx.be.emit(enc::cbz(true, Width::W, status, 0))?;
    let retry = cx.be.e.pos();
    let operand = match op {
        IrOp::ATCAS => replacement.expect("CAS pair"),
        IrOp::ATXCHG => rhs,
        _ => TMP2,
    };
    cx.be.emit(enc::release_exclusive(shift, status, operand, at))?;
    match op {
        IrOp::ATADD | IrOp::ATSUB => {
            let mode = if op == IrOp::ATADD { AddSub::Add } else { AddSub::Sub };
            cx.be.emit(enc::add_shifted(mode, Width::W, TMP2, old, rhs, Shift::Lsl, 0))?;
        }
        IrOp::ATAND | IrOp::ATOR | IrOp::ATXOR => {
            let mode = match op { IrOp::ATAND => Logic::And, IrOp::ATOR => Logic::Orr, _ => Logic::Eor };
            cx.be.emit(enc::logical_reg(mode, Width::W, TMP2, old, rhs, Shift::Lsl, 0))?;
        }
        IrOp::ATCAS => {
            cx.be.e.b_cond(Cond::Ne, mismatch.expect("CAS mismatch")).map_err(asm_error)?;
            cx.be.emit(enc::cmp(Width::W, old, rhs, Shift::Lsl, 0))?;
        }
        _ => {}
    }
    cx.be.emit(enc::acquire_exclusive(shift, old, at))?;
    let offset = cx.be.e.addr().wrapping_sub(cx.be.e.addr_of(retry)) as i64;
    cx.be.patch(retry, enc::cbz(true, Width::W, status, offset).map_err(asm_error)?);
    Ok(())
}

/// `FSTORE`, `ASTORE`, `ISTORE`, `XSTORE`: a boxed value into `Value` memory, raw bits of the
/// field's (or the value's) width otherwise.
fn store(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let value = ins.ref2();
    let vt = cx.ir.ty(value).base();
    let (value_word, width) = store_layout(cx.ir, ins)?;
    let size = if value_word { 8 } else { width };
    // The bits being stored, not necessarily the operand's register format (e.g.
    // KINT is shifted). Use existing primitive refs and the canonical KFLT itself.
    let k = if !value_word || vt == IrType::VAL {
        value.is_const().then_some(value)
    } else if vt.is_prim() {
        Some(IrBuf::kpri(vt))
    } else if value.is_const() {
        let bits = cx.ir.const_bits(value);
        if vt == IrType::FLT && bits == konst(cx.ir, value) {
            Some(value)
        } else {
            bits.and_then(|bits| cx.alloc_word_ref(bits))
        }
    } else {
        None
    };
    if let Some(k) = k {
        if konst(cx.ir, k) == Some(0) {
            let addr = mem_operand(cx, ins.ref1(), size)?;
            return cx.be.emit(enc::ldst(store_op(size), Gpr::ZR, addr));
        }
        let class = cx.class(k);
        if value_word && vt != IrType::VAL && !has_reg(cx.reg(k))
            && cx.free_set().intersect(class).is_empty()
        {
            let addr = mem_operand(cx, ins.ref1(), size)?;
            cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
            return box_into(cx, TMP, value);
        }
        let src = cx.alloc1(k, class)?;
        let addr = mem_operand_avoiding(cx, ins.ref1(), size, RegSet::single(src))?;
        if src >= 32 {
            if size == 8 {
                return cx.be.emit(enc::ldst_fp(FpMem::Str, fpr(src), addr));
            }
            cx.be.emit(enc::ldst(store_op(size), TMP, addr))?;
            return cx.be.emit(enc::fmov_to_gpr(TMP, fpr(src)));
        }
        return cx.be.emit(enc::ldst(store_op(size), gpr(src), addr));
    }
    // A narrowing raw-integer `CONV` (e.g. `i64 -> u32`) leaves the low `width` bytes
    // unchanged, which `strb`/`strh`/`str w` stores directly without an extra truncation move.
    let mut store_val = value;
    if !value_word && !value.is_const() && value > cx.fuseref {
        let vins = cx.ir.ins(value);
        if vins.op() == IrOp::CONV
            && !vins.t.is_guard()
            && !vins.t.is_phi()
            && !has_reg(cx.reg(value))
            && cx.spill(value) == 0
            && conv_src(vins.op2).base().is_raw_int()
            && conv_dst(vins.op2).base().is_raw_int()
            && conv_src(vins.op2).base().width() >= width
            && !vins.ref1().is_const()
        {
            store_val = vins.ref1();
        }
    }
    // Allocate the source before the address; neither may evict the other.
    let src = if store_val.is_const() || vt.is_prim() {
        None
    } else {
        Some(cx.alloc1(store_val, cx.class(store_val))?)
    };
    let avoid = src.map_or(RegSet::EMPTY, RegSet::single);
    let addr = mem_operand_avoiding(cx, ins.ref1(), size, avoid)?;
    // An `XSTORE` of a `flt` writes raw binary64 bits; `Value` memory gets the boxed float,
    // which canonicalizes a NaN that may carry a payload (jit-ir.md §2).
    if let (true, IrType::FLT, Some(src)) = (value_word, vt, src)
        && (ins.op() == IrOp::XSTORE || !cx.boxes_payload(value))
    {
        return cx.be.emit(enc::ldst_fp(FpMem::Str, fpr(src), addr));
    }
    if !value_word || vt == IrType::VAL {
        let src = src.ok_or(AsmError::BadIr("store of a value without a register"))?;
        return cx.be.emit(enc::ldst(store_op(width), gpr(src), addr));
    }
    cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
    box_into(cx, TMP, value)
}

/// Whether the target holds a `Value`, and its scalar width otherwise.
fn store_layout(ir: &IrBuf, ins: IrIns) -> Result<(bool, u32), AsmError> {
    Ok(match ins.op() {
        IrOp::FSTORE => {
            let field = Field::from_u16(ir.ins(ins.ref1()).op2).ok_or(AsmError::BadIr("unknown field"))?;
            (field.kind() == FieldKind::Val, field.kind().width())
        }
        IrOp::XSTORE | IrOp::XASTORE => {
            let vt = ir.ty(ins.ref2()).base();
            (!vt.is_raw(), vt.width())
        }
        _ => (true, 8),
    })
}

/// Swaps the boxed words in a half-open range, without a call or safepoint.
fn reverse_list(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let first = cx.alloc1(ins.ref1(), GPRS)?;
    let last = cx.alloc1(ins.ref2(), GPRS.without(first))?;
    let allow = GPRS.without(first).without(last);
    let lo = cx.scratch(allow)?;
    let hi = cx.scratch(allow.without(lo))?;
    let (lo, hi) = (gpr(lo), gpr(hi));
    let done = cx.be.e.addr();
    cx.be.emit(enc::b_cond(Cond::Lo, 0))?;
    let back = cx.be.e.pos();
    cx.be.emit(enc::cmp(Width::X, lo, hi, Shift::Lsl, 0))?;
    let check = cx.be.e.addr();
    cx.be
        .emit(enc::ldst(IntMem::StrX, TMP, Addr::Post(hi, -8)))?;
    cx.be
        .emit(enc::ldst(IntMem::StrX, TMP2, Addr::Post(lo, 8)))?;
    cx.be
        .emit(enc::ldst(IntMem::LdrX, TMP2, Addr::Scaled(hi, 0)))?;
    cx.be
        .emit(enc::ldst(IntMem::LdrX, TMP, Addr::Scaled(lo, 0)))?;
    let offset = cx.be.e.addr().wrapping_sub(cx.be.e.addr_of(back)) as i64;
    cx.be
        .patch(back, enc::b_cond(Cond::Lo, offset).map_err(asm_error)?);
    cx.be.e.b(check).map_err(asm_error)?;
    cx.be
        .emit(enc::add_imm(AddSub::Sub, Width::X, hi, hi, 8, false))?;
    cx.be.e.b_cond(Cond::Hs, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, lo, hi, Shift::Lsl, 0))?;
    cx.be.emit(enc::mov(Width::X, hi, gpr(last)))?;
    cx.be.emit(enc::mov(Width::X, lo, gpr(first)))
}

/// Dense owners need only the ordinary `hdr.aux == 0` test. The sparse continuation
/// checks the bitmap and either rejoins after the guard or takes its snapshot's exit.
fn list_present(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let owner = cx.alloc1(ins.ref1(), GPRS)?;
    let index = gpr(cx.alloc1(ins.ref2(), GPRS.without(owner))?);
    let owner = gpr(owner);
    let be = &mut cx.be;
    let join = be.e.addr();
    let exit = be.stub_addr(cx.snapno);
    be.emit(enc::cbz(true, Width::W, TMP, 0))?;
    let branch = be.e.pos();
    be.emit(enc::ldst(
        IntMem::LdrW,
        TMP,
        Addr::Scaled(owner, i64::from(Field::HdrAux.offset())),
    ))?;
    be.cold_list_checks.push(ColdListPresent { owner, index, exit, join, branch });
    Ok(())
}

struct ColdListPresent {
    owner: Gpr,
    index: Gpr,
    exit: u64,
    join: u64,
    branch: usize,
}

impl ColdListPresent {
    fn emit(self, be: &mut Arm64<'_>) -> Result<(), AsmError> {
        use objects::list;
        let Self { owner, index, exit, join, branch } = self;
        be.e.b(join).map_err(asm_error)?;
        be.e.b_cond(Cond::Ne, exit).map_err(asm_error)?;
        be.emit(enc::tst_imm(Width::W, TMP, 1))?;
        be.emit(enc::data_reg(DataReg::Lsr, Width::X, TMP, TMP, index))?;
        be.emit(enc::ldst(IntMem::LdrX, TMP, Addr::Index(TMP2, TMP, enc::IndexExt::Lsl, true)))?;
        be.emit(enc::ldst(
            IntMem::LdrX, TMP2, Addr::Scaled(owner, i64::from(Field::ListItems.offset())),
        ))?;
        be.emit(enc::add_shifted(AddSub::Add, Width::X, TMP, TMP, index, Shift::Lsr, 6))?;
        be.emit(enc::add_imm(AddSub::Add, Width::X, TMP, TMP, list::BITMAP_PAST_CAP as u32, false))?;
        be.emit(enc::ldst(
            IntMem::LdrX, TMP, Addr::Scaled(owner, i64::from(Field::ListCap.offset())),
        ))?;
        branch_to_join(be, Cond::Eq, Cond::Ne, join)?;
        be.emit(enc::tst_imm(Width::W, TMP, u64::from(list::JS_HOLES)))?;
        be.e.b_cond(Cond::Ne, exit).map_err(asm_error)?;
        be.emit(enc::tst_imm(Width::W, TMP, u64::from(list::JS_LOCKED)))?;
        be.patch_cold(branch)
    }
}

/// A watched owner needs a barrier, unless the boxed RHS of an indexed store is immediate.
/// The hot path tests the watch bit; the conditional call is emitted below the entry.
fn barrier(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let call = cx.barrier_call(ins)?;
    let cache = call.index.and_then(|_| cx.card_cache_address());
    let end = cx.be.e.addr();
    let branch = cold_test(&mut cx.be, 0)?;
    cx.be.emit(enc::ldst(
        IntMem::Ldrb,
        TMP,
        Addr::Scaled(gpr(call.owner), i64::from(Field::HdrGc.offset())),
    ))?;
    defer_call(cx, ColdHelper::Barrier(call, cache), branch, end);
    Ok(())
}


/// `PROF` (`--cpu-prof`): with the sampler's request pending (`POLL_CPU_PROFILE`), calls
/// [`crate::trace::sample`] for the instruction's site in an out-of-line stub.
fn profile(cx: &mut Cx<'_, '_>, ins: IrIns) -> Result<(), AsmError> {
    let site = cx.input.samples + usize::from(ins.op1) * size_of::<crate::trace::SampleSite>();
    let end = cx.be.e.addr();
    let branch = cold_test(&mut cx.be, abi::Thread::POLL_CPU_PROFILE.trailing_zeros())?;
    cx.be
        .emit(enc::ldst(IntMem::Ldrh, TMP, Addr::Scaled(TH, TH_POLL)))?;
    defer_call(cx, ColdHelper::Profile(site), branch, end);
    Ok(())
}

/// Tests a bit and branches to a deferred call. Use a long branch when the
/// buffer prefix available to the cold region could put the stub out of TB range.
fn cold_test(be: &mut Arm64<'_>, bit: u32) -> Result<usize, AsmError> {
    if be.e.pos() <= enc::TB_RANGE as usize {
        be.emit(enc::tbz(true, TMP, bit, 0))?;
        return Ok(be.e.pos());
    }
    let next = be.e.addr();
    be.emit(enc::b(0))?;
    let branch = be.e.pos();
    be.e.tbz(false, TMP, bit, next).map_err(asm_error)?;
    Ok(branch)
}

enum ColdHelper {
    Barrier(BarrierCall, Option<usize>),
    Profile(usize),
}

struct ColdCall {
    helper: ColdHelper,
    live_at_site: RegSet,
    in_loop: bool,
    branch: usize,
    join: u64,
}

fn defer_call(cx: &mut Cx<'_, '_>, helper: ColdHelper, branch: usize, join: u64) {
    cx.be.cold_calls.push(ColdCall {
        helper,
        live_at_site: SCRATCH.minus(cx.free_set()),
        in_loop: cx.loopref.0 != 0 && cx.curins > cx.loopref,
        branch,
        join,
    });
}

impl ColdCall {
    fn emit(self, be: &mut Arm64<'_>) -> Result<(), AsmError> {
        let live = be.cold_live(self.live_at_site, self.in_loop);
        let bytes = (8 * live.len()).next_multiple_of(16);
        be.e.b(self.join).map_err(asm_error)?;
        cold_frame(be, live, bytes, false)?;
        let (value, cache) = match self.helper {
            ColdHelper::Barrier(call, cache) => {
                be.call_addr(call.addr)?;
                call.arguments::<Arm64<'_>>(TMP.code() as Reg, |dst, src| {
                    be.emit_quietly(enc::mov(Width::X, gpr(dst), gpr(src)));
                });
                (call.value, cache.zip(call.index).map(|(base, index)| (base, call.owner, index)))
            }
            ColdHelper::Profile(site) => {
                let helper: crate::trace::SampleFn = crate::trace::sample;
                be.call_addr(helper as usize)?;
                let args = target::ARG_GPRS;
                be.imm(gpr(args[2]), site as u64)?;
                be.emit(enc::mov(Width::X, gpr(args[1]), BASE))?;
                be.emit(enc::mov(Width::X, gpr(args[0]), TH))?;
                (None, None)
            }
        };
        cold_frame(be, live, bytes, true)?;
        if let Some((base, owner, index)) = cache {
            dirty_card_test(be, base, gpr(owner), gpr(index), self.join)?;
        }
        if let Some(value) = value {
            // The watched owner still needs no barrier for an immediate RHS.
            // Return without opening the temporary stack window.
            branch_to_join(be, Cond::Lo, Cond::Hs, self.join)?;
            be.emit(enc::cmp(Width::X, gpr(value), TMP, Shift::Lsl, 0))?;
            be.imm(TMP, abi::Value::HEAP_MIN)?;
        }
        be.patch_cold(self.branch)
    }
}

/// Only watched owners reach this native test; a tag hit skips the call frame altogether.
fn dirty_card_test(
    be: &mut Arm64<'_>,
    base: usize,
    owner: Gpr,
    index: Gpr,
    join: u64,
) -> Result<(), AsmError> {
    use gc::Heap;

    let miss = be.e.addr();
    let shift = Heap::CARD_SHIFT as u32;
    branch_to_join(be, Cond::Eq, Cond::Ne, join)?;
    be.emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
    be.emit(enc::logical_reg(Logic::Orr, Width::X, TMP2, TMP2, index, Shift::Lsr, shift))?;
    be.emit(enc::shift_imm(Shift::Lsl, Width::X, TMP2, owner, Heap::CARD_OWNER_SHIFT))?;
    be.emit(enc::ldst(IntMem::LdrX, TMP, Addr::Index(TMP2, TMP, enc::IndexExt::Lsl, true)))?;
    be.emit(enc::logical_imm(Logic::And, Width::X, TMP, TMP, Heap::CARD_CACHE_MASK as u64))?;
    be.emit(enc::add_shifted(AddSub::Add, Width::X, TMP, TMP, index, Shift::Lsr, shift))?;
    be.emit(enc::shift_imm(Shift::Lsr, Width::X, TMP, owner, 4))?;
    be.e.cbz(false, Width::X, TMP2, miss).map_err(asm_error)?;
    be.emit(enc::ldst(IntMem::LdrX, TMP2, Addr::Scaled(TMP2, 0)))?;
    be.imm(TMP2, base as u64)?;
    be.e.cbz(true, Width::X, TMP, miss).map_err(asm_error)?;
    be.emit(enc::shift_imm(Shift::Lsr, Width::X, TMP, index, Heap::CARD_INDEX_LIMIT.trailing_zeros()))
}

fn branch_to_join(
    be: &mut Arm64<'_>,
    hit: Cond,
    miss: Cond,
    join: u64,
) -> Result<(), AsmError> {
    let next = be.e.addr();
    if target::bcond_reaches(next.wrapping_sub(4), join) {
        be.e.b_cond(hit, join).map_err(asm_error)
    } else {
        be.e.b(join).map_err(asm_error)?;
        be.e.b_cond(miss, next).map_err(asm_error)
    }
}

fn canonicalize_double(cx: &mut Cx<'_, '_>, reg: Fpr) -> Result<(), AsmError> {
    // Ordered inputs keep their FP register (including -0 and infinities). Only a NaN
    // needs the integer round trip to discard its payload while preserving its sign.
    let done = cx.be.e.addr();
    cx.be.emit(enc::fmov_from_gpr(reg, TMP))?;
    cx.be.emit(enc::logical_imm(Logic::Orr, Width::X, TMP, TMP, abi::Value::CANON_NAN))?;
    cx.be.emit(enc::logical_imm(Logic::And, Width::X, TMP, TMP, 1 << 63))?;
    cx.be.emit(enc::fmov_to_gpr(TMP, reg))?;
    cx.be.e.b_cond(Cond::Vc, done).map_err(asm_error)?;
    cx.be.emit(Ok(enc::fcmp(false, reg, Some(reg))))
}

/// [`Backend::c_result`]: the C result in `x0`/`d0` read at its width and converted to the
/// call's IR result in place (jit-ir.md §6.3), with `x16`/`x17` (and `d0` for a 64-bit
/// integer) as scratch. Emitted backwards: the last instruction first.
fn c_result(cx: &mut Cx<'_, '_>, conv: RetAbi) -> Result<(), AsmError> {
    let (ret, fret) = (gpr(target::RET_GPR), fpr(target::RET_FPR));
    match conv {
        RetAbi::Exact => Ok(()),
        RetAbi::Bool => cx
            .be
            .emit(enc::logical_imm(Logic::And, Width::W, ret, ret, 0xff)),
        RetAbi::Narrow { bits, signed } => {
            // `sbfiz`/`ubfiz x0, x0, #17, #bits`: extended and shifted to an `int` at once.
            let op = if signed {
                enc::BitfieldAlias::Sbfiz
            } else {
                enc::BitfieldAlias::Ubfiz
            };
            cx.be
                .emit(enc::bitfield_alias(op, Width::X, ret, ret, 17, u32::from(bits)))
        }
        RetAbi::Wide { signed } => {
            // The immediate's `Value` bits in x16, the nearest float's in x17, picked by
            // whether the value is in the immediate range (`eq`).
            cx.be.emit(enc::cond_select(CondSel::Csel, Width::X, ret, TMP, TMP2, Cond::Eq))?;
            cx.be
                .emit(enc::logical_imm(Logic::Orr, Width::X, TMP, TMP, 1 << 47))?;
            cx.be
                .emit(enc::logical_imm(Logic::Orr, Width::X, TMP, TMP, 0xfff8 << 48))?;
            cx.be.emit(enc::logical_imm(
                Logic::And,
                Width::X,
                TMP,
                ret,
                abi::Value::PAYLOAD_MASK,
            ))?;
            cx.be.emit(enc::fmov_to_gpr(TMP2, fret))?;
            if signed {
                cx.be.emit(enc::cmp(Width::X, TMP2, ret, Shift::Lsl, 0))?;
                cx.be.emit(enc::bitfield_alias(
                    enc::BitfieldAlias::Sbfx,
                    Width::X,
                    TMP2,
                    ret,
                    0,
                    47,
                ))?;
            } else {
                cx.be.emit(enc::tst_imm(Width::X, ret, !((1 << 46) - 1)))?;
            }
            cx.be.emit(enc::int_to_fp(signed, Width::X, fret, ret, 0))
        }
        RetAbi::F32 | RetAbi::F64 => {
            canonicalize_double(cx, fret)?;
            if conv == RetAbi::F32 {
                cx.be.emit(Ok(enc::fcvt_d_from_s(fret, fret)))?;
            }
            Ok(())
        }
    }
}

/// Clears dead registers and native stack roots before a collecting call.
fn clear_roots(be: &mut Arm64<'_>, regs: RegSet, slots: &[u16]) {
    for reg in regs.iter() {
        be.emit_quietly(enc::mov(Width::X, gpr(reg), Gpr::ZR));
    }
    let mut rest = slots;
    while let Some((&slot, tail)) = rest.split_first() {
        // Adjacent slots pair up in one `stp xzr, xzr` while its offset reaches them.
        if let Some((&next, after)) = tail.split_first()
            && next == slot + 1
            && slot < STP_SLOTS
        {
            let pair = PairAddr::Offset(Gpr::SP, 8 * i64::from(slot));
            be.emit_quietly(enc::ldst_pair(PairOp::StpX, Gpr::ZR, Gpr::ZR, pair));
            rest = after;
            continue;
        }
        let addr = Addr::Scaled(Gpr::SP, 8 * i64::from(slot));
        be.emit_quietly(enc::ldst(IntMem::StrX, Gpr::ZR, addr));
        rest = tail;
    }
}

/// Stores (`save`) or loads `live` at `[sp, #8 * i]`, pairing adjacent slots of each class.
fn save_restore(e: &mut Emitter<'_>, live: RegSet, save: bool) -> Result<(), AsmError> {
    let mut regs = live.iter().peekable();
    let mut offset = 0;
    while let Some(reg) = regs.next() {
        let fp = reg >= 32;
        if let Some(next) = regs.next_if(|&next| (next >= 32) == fp) {
            let addr = PairAddr::Offset(Gpr::SP, offset);
            let word = if fp {
                let op = if save { FpMem::Str } else { FpMem::Ldr };
                enc::ldst_pair_fp(op, fpr(reg), fpr(next), addr)
            } else {
                let op = if save { PairOp::StpX } else { PairOp::LdpX };
                enc::ldst_pair(op, gpr(reg), gpr(next), addr)
            };
            put(e, word)?;
            offset += 16;
            continue;
        }
        let addr = Addr::Scaled(Gpr::SP, offset);
        let word = match (fp, save) {
            (true, true) => enc::ldst_fp(FpMem::Str, fpr(reg), addr),
            (true, false) => enc::ldst_fp(FpMem::Ldr, fpr(reg), addr),
            (false, true) => enc::ldst(IntMem::StrX, gpr(reg), addr),
            (false, false) => enc::ldst(IntMem::LdrX, gpr(reg), addr),
        };
        put(e, word)?;
        offset += 8;
    }
    Ok(())
}

/// Opens or closes the cold call's temporary stack window (emitted backwards).
fn cold_frame(be: &mut Arm64<'_>, live: RegSet, bytes: u32, save: bool) -> Result<(), AsmError> {
    if bytes == 0 {
        return Ok(());
    }
    if !save {
        be.emit(enc::add_imm(AddSub::Add, Width::X, Gpr::SP, Gpr::SP, bytes, false))?;
    }
    save_restore(&mut be.e, live, save)?;
    if save {
        be.emit(enc::add_imm(AddSub::Sub, Width::X, Gpr::SP, Gpr::SP, bytes, false))?;
    }
    Ok(())
}

fn allocation_info(cx: &Cx<'_, '_>, ins: IrIns) -> Result<(crate::ir::CallInfo, u16), AsmError> {
    let (name, count) = match ins.op() {
        IrOp::NEWTUPLE => ("alloc_tuple", ins.op1),
        IrOp::NEWLIST => ("alloc_list", ins.op1),
        IrOp::NEWDICT => ("alloc_dict_fields", ins.op2),
        IrOp::NEWCOMPACTDICT => ("alloc_compact_dict", ins.op2),
        // A fresh list or tuple iterator over op1 (`container::iter`).
        IrOp::NEWITER => ("new_iter", 0),
        IrOp::NEWSTR => ("str_copy", 0),
        IrOp::NEWMETHOD => ("new_method", 0),
        IrOp::NEWFUNC => ("new_function", 0),
        IrOp::NEWMATCH => ("new_match", 0),
        IrOp::NEWOBJ => ("alloc_object", ins.op2),
        IrOp::NEWBIGINT => ("alloc_bigint", 0),
        IrOp::NEWCELL => ("alloc_cell", 0),
        IrOp::NEWTYPED => (
            crate::helpers::info(crate::helpers::constructors::JS_ALLOC_INLINE_TYPED_ARRAY).name,
            ins.op2,
        ),
        IrOp::NEWSTRJOIN => (
            crate::helpers::info(crate::helpers::constructors::JS_ALLOC_INLINE_JOIN).name,
            ins.op2,
        ),
        op => return Err(AsmError::Unsupported(op)),
    };
    let info = *cx
        .input
        .calls
        .iter()
        .find(|info| info.name == name)
        .ok_or(AsmError::BadIr("no allocation helper in the call table"))?;
    Ok((info, count))
}

/// An allocation the sink pass kept (guarded, jit-ir.md §5.6): a call of its allocation
/// helper, which returns `MISSING` on failure (the exit lets the interpreter re-execute the
/// instruction and raise), and the object's address as the result. The refill stub roots
/// live caller-saved registers on the native stack across the collecting helper call.
fn alloc(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns) -> Result<(), AsmError> {
    let (info, count) = allocation_info(cx, ins)?;
    let image = cx.be.images.pop_if(|init| init.object == r).map(|init| init.image);
    if ins.op() == IrOp::NEWFUNC && let Some(image) = image {
        return newfunc(cx, r, ins, info.addr, image);
    }
    let dst = if image.is_some() { Some(cx.dest(r, GPRS)?) } else { dest_if_used(cx, r)? };
    // The inline fast path of a small tuple or instance (jit-ir.md §3.6), joining after the
    // helper call; it needs the result's register (an unused allocation keeps the helper).
    let fast = inline_alloc_plan(cx.input.alloc, cx.ir, r).filter(|_| dst.is_some());
    if let Some(plan) = fast {
        let object_reg = dst.ok_or(AsmError::BadIr("inline allocation without a result"))?;
        // Allocate before taking the cold-live set. An optional constant shouldn't
        // evict a live value just to replace an immediate; scratch registers remain
        // available on the hot path even with every allocatable register occupied.
        let mut allow = GPRS.without(object_reg);
        let class = matches!(ins.op(), IrOp::NEWOBJ | IrOp::NEWCELL | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN)
            .then(|| ins.ref1());
        let mut take = |r: Option<IrRef>, cx: &mut Cx<'_, '_>| -> Result<Option<Gpr>, AsmError> {
            let Some(r) = r else { return Ok(None) };
            if !has_reg(cx.reg(r)) && cx.free_set().intersect(allow).is_empty() {
                return Ok(None);
            }
            let reg = cx.alloc1(r, allow)?;
            allow = allow.without(reg);
            Ok(Some(gpr(reg)))
        };
        let cursor = take(cx.alloc_cursor_ref(plan.cursor), cx)?;
        let mut regs = InitRegs::default();
        if image.is_none() {
            regs.header[0] = take(class.or_else(|| cx.alloc_word_ref(plan.header[0])), cx)?;
            regs.header[1] = take(cx.alloc_word_ref(plan.header[1]), cx)?;
            for (run, reg) in plan.payload.iter().zip(&mut regs.payload) {
                if run.count != 0 && !run.relative && run.word != 0 {
                    *reg = take(cx.alloc_word_ref(run.word), cx)?;
                }
            }
        }
        // Preserve caller-saved values only on refill. Include snapshot pins and record
        // the dead-root clears now, so earlier instructions cannot reuse those spills.
        let live_at_site = SCRATCH.minus(cx.free_set());
        let in_loop = cx.loopref.0 != 0 && r > cx.loopref;
        let (mut clear_regs, clear_slots) = cx.dead_roots();
        // A failed bump leaves the exclusive top (possibly the next object's
        // address) in the not-yet-defined destination. Don't make it a false
        // conservative root in a callee-saved register during the refill.
        if !SCRATCH.contains(object_reg) && !super::no_clear() {
            clear_regs = clear_regs.with(object_reg);
        }
        let pc = cx.input.code_addr.wrapping_add(4 * u64::from(cx.publish_pc(r)));
        let object = gpr(object_reg);
        let join = cx.be.e.addr();
        let exit = ins.t.is_guard().then(|| cx.be.stub_addr(cx.snapno));
        let (branch, init) = inline_alloc(cx, &plan, object, &regs, cursor, image)?;
        cx.be.cold_allocs.push(ColdAlloc {
            plan,
            image,
            object,
            cursor: cursor.unwrap_or(Gpr::LR),
            live_at_site,
            in_loop,
            clear_regs,
            clear_slots,
            pc,
            helper: info.addr,
            args: allocation_immediates(cx.ir, ins, count)?,
            branch,
            init,
            join,
            exit,
        });
        return Ok(());
    }

    cx.evict_set(SCRATCH)?;
    let result = gpr(target::RET_GPR);
    if let Some(dst) = dst {
        cx.be.emit(enc::logical_imm(Logic::And, Width::X, gpr(dst), result, PAYLOAD_MASK))?;
    }
    if ins.t.is_guard() {
        guard(cx, Cond::Eq)?;
        cx.be.emit(enc::cmp(Width::X, result, TMP, Shift::Lsl, 0))?;
        cx.be.imm(TMP, VALUE_MISSING)?;
    }
    alloc_slow_call(cx, r, ins, &info, count)
}

/// An inline `NEWFUNC` ([`crate::asm::InlineFunc`]) whose image [`image::prepare`] placed.
/// The checks come first and the tuple, fully written, before the function, so every failure
/// takes the `new_function` call with at most a dead tuple made ([`ColdFunc`]). Each object
/// comes from its size class's contiguous grant here or a sparse one below the hot entry.
/// Program order in the comments; emitted backwards.
fn newfunc(cx: &mut Cx<'_, '_>, r: IrRef, ins: IrIns, helper: usize, image: image::Image) -> Result<(), AsmError> {
    use crate::ir::Field;
    use vm::function::Function;

    let plan = crate::asm::inline_func_plan(cx.input.alloc, cx.ir, r)
        .ok_or(AsmError::BadIr("NEWFUNC image without an inline plan"))?;
    let object_reg = cx.dest(r, GPRS)?;
    let object = gpr(object_reg);
    // Hoisted constants and the window take registers first (no eviction just to replace an
    // immediate); the window avoids the argument registers the cold call fills.
    let mut allow = GPRS.without(object_reg);
    let mut take = |bits: u64, cursor: bool, cx: &mut Cx<'_, '_>| -> Result<Option<Gpr>, AsmError> {
        let k = if cursor { cx.alloc_cursor_ref(bits) } else { cx.alloc_word_ref(bits) };
        let Some(k) = k else { return Ok(None) };
        if !has_reg(cx.reg(k)) && cx.free_set().intersect(allow).is_empty() {
            return Ok(None);
        }
        let reg = cx.alloc1(k, allow)?;
        allow = allow.without(reg);
        Ok(Some(gpr(reg)))
    };
    let watch = take(plan.watch, false, cx)?;
    let names = match plan.module {
        Some(module) => take(module.dict, false, cx)?,
        None => None,
    };
    let version = take(plan.version, false, cx)?;
    let fcur = take(plan.function.cursor, true, cx)?;
    let (tcur, header) = match plan.tuple {
        Some(tuple) => (
            take(tuple.cursor, true, cx)?,
            [take(tuple.header[0], false, cx)?, take(tuple.header[1], false, cx)?],
        ),
        None => (None, [None; 2]),
    };
    let module_slot = plan.module.and_then(|module| module.slot);
    let slot = match module_slot {
        Some(slot) => take(slot, false, cx)?,
        None => None,
    };
    // A witnessed parent stays in its register for the namespace checks.
    let parent_reg = match plan.witness {
        Some(_) => {
            let reg = cx.alloc1(plan.args[2], allow)?;
            allow = allow.without(reg);
            Some(gpr(reg))
        }
        None => None,
    };
    let window = &plan.args[3..3 + plan.cells];
    for &value in window {
        if !value.is_const() {
            let reg = cx.alloc1(value, allow)?;
            allow = allow.without(reg);
        }
    }
    let mut no_args = allow;
    for &reg in &target::ARG_GPRS {
        no_args = no_args.without(reg);
    }
    let mut boxed = [Gpr::ZR; 2];
    let mut boxed_regs = RegSet::EMPTY;
    for slot in &mut boxed[..plan.cells] {
        let reg = cx.scratch(no_args)?;
        no_args = no_args.without(reg);
        allow = allow.without(reg);
        boxed_regs = boxed_regs.with(reg);
        *slot = gpr(reg);
    }
    let tuple_reg = if plan.tuple.is_none() { None } else { Some(cx.scratch(allow)?) };
    if let Some(reg) = tuple_reg {
        allow = allow.without(reg);
    }
    let fresh = gpr(cx.scratch(allow)?);
    let live_at_site = SCRATCH.minus(cx.free_set());
    let (mut clear_regs, clear_slots) = cx.dead_roots();
    // The call passes the boxed window: free here for the allocator, but not dead. A failed
    // grant leaves an exclusive top, and a dead tuple may precede the call: no false
    // conservative roots in callee-saved registers.
    clear_regs = clear_regs.minus(boxed_regs);
    for reg in [Some(object_reg), tuple_reg].into_iter().flatten() {
        if !SCRATCH.contains(reg) && !super::no_clear() {
            clear_regs = clear_regs.with(reg);
        }
    }
    let join = cx.be.e.addr();
    let exit = ins.t.is_guard().then(|| cx.be.stub_addr(cx.snapno));
    let pc = cx.input.code_addr.wrapping_add(4 * u64::from(cx.publish_pc(r)));
    let at = |base: Gpr, offset: usize| Addr::Scaled(base, offset as i64);
    let top = gc::Cursor::TOP_OFFSET;
    // The module: `globals['__name__']` at the entry the keys check below proved.
    if let Some(entry) = module_slot {
        cx.be.emit(enc::ldst(IntMem::StrX, TMP, at(object, Function::MODULE_OFFSET)))?;
        cx.be.emit(enc::ldst(IntMem::LdrX, TMP, at(slot.unwrap_or(TMP), 0)))?;
        if slot.is_none() {
            cx.be.imm(TMP, entry)?;
        }
    }
    if let Some(reg) = tuple_reg {
        cx.be.emit(enc::ldst(IntMem::StrX, TMP, at(object, Function::CLOSURE_OFFSET)))?;
        box_tag(&mut cx.be.e, TMP, gpr(reg), tag_of(IrType::TUPLE).unwrap_or(0))?;
    } else if plan.shared {
        // The boxed window value is the closure: the frame's shared environment.
        cx.be.emit(enc::ldst(IntMem::StrX, boxed[0], at(object, Function::CLOSURE_OFFSET)))?;
    }
    cx.be.emit(enc::ldst(IntMem::StrW, fresh, at(object, Function::VERSION_OFFSET)))?;
    image.copy(&mut cx.be, object, true)?;
    // The function exists: take its version.
    let version_at = version.unwrap_or(Gpr::LR);
    cx.be.emit(enc::ldst(IntMem::StrW, TMP, at(version_at, 0)))?;
    if version.is_none() {
        cx.be.imm(Gpr::LR, plan.version)?;
    }
    cx.be.emit(enc::add_imm(AddSub::Add, Width::W, TMP, fresh, 1, false))?;
    let mut sparse = Vec::with_capacity(2);
    let mut grant = |cx: &mut Cx<'_, '_>, bump: crate::asm::Bump, object: Gpr, cursor: Option<Gpr>| {
        // `Cursor::take`'s contiguous case; its sparse case below the hot entry.
        let init = cx.be.e.addr();
        let cursor_at = cursor.unwrap_or(Gpr::LR);
        cx.be.emit(enc::ldst(IntMem::StrX, TMP2, at(cursor_at, top)))?;
        add_const(cx, TMP2, object, bump.bytes)?;
        cx.be.emit(enc::b_cond(Cond::Hs, 0))?;
        let branch = cx.be.e.pos();
        cx.be.emit(enc::cmp(Width::X, object, TMP2, Shift::Lsl, 0))?;
        cx.be.emit(enc::ldst_pair(PairOp::LdpX, object, TMP2, PairAddr::Offset(cursor_at, top as i64)))?;
        if cursor.is_none() {
            cx.be.imm(Gpr::LR, bump.cursor)?;
        }
        sparse.push(SparseGrant { bump, object, cursor: cursor_at, branch, init });
        Ok::<(), AsmError>(())
    };
    grant(cx, plan.function, object, fcur)?;
    // The closure tuple, complete before the function's grant: header, length, captures.
    if let (Some(tuple), Some(reg)) = (plan.tuple, tuple_reg) {
        let t = gpr(reg);
        const { assert!(size_of::<objects::tuple::Tuple>() == abi::GcHeader::SIZE + 8) };
        if plan.cells == 2 {
            cx.be.emit(enc::ldst(IntMem::StrX, boxed[1], at(t, abi::GcHeader::SIZE + 16)))?;
        }
        let pair = PairAddr::Offset(t, abi::GcHeader::SIZE as i64);
        cx.be.emit(enc::ldst_pair(PairOp::StpX, TMP, boxed[0], pair))?;
        cx.be.imm(TMP, plan.cells as u64)?;
        let [h0, h1] = header;
        cx.be.emit(enc::ldst_pair(PairOp::StpX, h0.unwrap_or(TMP), h1.unwrap_or(TMP2), PairAddr::Offset(t, 0)))?;
        if h1.is_none() {
            cx.be.imm(TMP2, tuple.header[1])?;
        }
        if h0.is_none() {
            cx.be.imm(TMP, tuple.header[0])?;
        }
        grant(cx, tuple, t, tcur)?;
    }
    let mut checks = Vec::with_capacity(5);
    let mut check = |cx: &mut Cx<'_, '_>, word: Result<u32, EmitError>| -> Result<(), AsmError> {
        cx.be.emit(word)?;
        checks.push(cx.be.e.pos());
        Ok(())
    };
    // `VmThread::new_function_version` without its exhausted cases: 0 and `u32::MAX - 1`.
    check(cx, enc::b_cond(Cond::Eq, 0))?;
    cx.be.emit(enc::cmn_imm(Width::W, fresh, 2, false))?;
    check(cx, enc::cbz(false, Width::W, fresh, 0))?;
    cx.be.emit(enc::ldst(IntMem::LdrW, fresh, at(version_at, 0)))?;
    if version.is_none() {
        cx.be.imm(Gpr::LR, plan.version)?;
    }
    // The globals' keys version the module entry was found under.
    if let Some(module) = plan.module {
        check(cx, enc::b_cond(Cond::Ne, 0))?;
        let keys = u64::from(module.version);
        if keys < 4096 {
            cx.be.emit(enc::cmp_imm(Width::W, TMP, keys as u32, false))?;
        } else {
            cx.be.emit(enc::cmp(Width::W, TMP, TMP2, Shift::Lsl, 0))?;
            cx.be.imm(TMP2, keys)?;
        }
        cx.be.emit(enc::ldst(IntMem::LdrW, TMP, at(names.unwrap_or(TMP2), Field::DictKeysVersion.offset() as usize)))?;
        if names.is_none() {
            cx.be.imm(TMP2, module.dict)?;
        }
    }
    // No function watcher (`try_new` declines while one is registered).
    check(cx, enc::cbz(true, Width::X, TMP, 0))?;
    cx.be.emit(enc::ldst(IntMem::LdrX, TMP, at(watch.unwrap_or(TMP2), 0)))?;
    if watch.is_none() {
        cx.be.imm(TMP2, plan.watch)?;
    }
    for (&value, &reg) in window.iter().zip(&boxed).rev() {
        box_into(cx, reg, value)?;
    }
    // First of all: a parent with other namespaces than the witness's leaves the trace, and
    // the interpreter makes the function.
    if let (Some([globals, builtins]), Some(parent)) = (plan.witness, parent_reg) {
        for (bits, offset) in [(builtins, Function::BUILTINS_OFFSET), (globals, Function::GLOBALS_OFFSET)] {
            guard(cx, Cond::Ne)?;
            cx.be.emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
            cx.be.imm(TMP2, bits)?;
            cx.be.emit(enc::ldst(IntMem::LdrX, TMP, at(parent, offset)))?;
        }
    }
    // `(VL, I64, VL)`: the code and parent (or its witness) boxed, the spec raw.
    let [code, spec, ..] = plan.args;
    let parent = plan.origin;
    let missing = AsmError::BadIr("NEWFUNC constant");
    let constants = [
        cx.ir.const_bits(code).ok_or(missing)?,
        cx.ir.const_raw(spec).ok_or(missing)?,
        cx.ir.const_bits(parent).ok_or(missing)?,
    ];
    cx.be.cold_funcs.push(ColdFunc {
        object,
        boxed: [boxed[0], boxed[1]],
        cells: plan.cells,
        constants,
        live_at_site,
        in_loop: cx.loopref.0 != 0 && r > cx.loopref,
        clear_regs,
        clear_slots,
        pc,
        helper,
        checks,
        sparse,
        join,
        exit,
    });
    Ok(())
}

/// One object of an inline `NEWFUNC` whose contiguous grant was empty: a sparse slot, back
/// to `init`, or the `new_function` call.
struct SparseGrant {
    bump: crate::asm::Bump,
    object: Gpr,
    cursor: Gpr,
    /// The fast path's branch here.
    branch: usize,
    init: u64,
}

/// The cold paths of an inline `NEWFUNC` below the hot entry: its sparse grants and the
/// `new_function` call the helper-only lowering makes, then the join.
struct ColdFunc {
    object: Gpr,
    /// The boxed window values (the first `cells`), outside the argument registers.
    boxed: [Gpr; 2],
    cells: usize,
    /// The code, spec and parent arguments.
    constants: [u64; 3],
    live_at_site: RegSet,
    in_loop: bool,
    clear_regs: RegSet,
    clear_slots: Vec<u16>,
    pc: u64,
    helper: usize,
    /// The fast path's branches straight to the call.
    checks: Vec<usize>,
    sparse: Vec<SparseGrant>,
    join: u64,
    exit: Option<u64>,
}

impl ColdFunc {
    /// Emits the call and the sparse grants, and patches the fast path's branches to them
    /// (backwards, as [`ColdAlloc`]).
    fn emit(self, be: &mut Arm64<'_>) -> Result<(), AsmError> {
        let ret = gpr(target::RET_GPR);
        let live = be.cold_live(self.live_at_site, self.in_loop);
        let result = if live.is_empty() { ret } else { TMP2 };
        be.e.b(self.join).map_err(asm_error)?;
        be.emit(enc::logical_imm(Logic::And, Width::X, self.object, result, PAYLOAD_MASK))?;
        if let Some(exit) = self.exit {
            be.e.b_cond(Cond::Eq, exit).map_err(asm_error)?;
            be.emit(enc::cmp(Width::X, result, TMP, Shift::Lsl, 0))?;
            be.imm(TMP, VALUE_MISSING)?;
        }
        let save_bytes = (8 * live.len()).next_multiple_of(16);
        cold_frame(be, live, save_bytes, false)?;
        if !live.is_empty() {
            be.emit(enc::mov(Width::X, TMP2, ret))?;
        }
        be.call_addr(self.helper)?;
        // `new_function(th, code, spec, parent, w0, w1)`; an absent window value is any value.
        let args = target::ARG_GPRS;
        for (index, &value) in self.boxed[..self.cells].iter().enumerate() {
            be.emit(enc::mov(Width::X, gpr(args[4 + index]), value))?;
        }
        for (index, &constant) in self.constants.iter().enumerate() {
            be.imm(gpr(args[1 + index]), constant)?;
        }
        be.emit(enc::mov(Width::X, gpr(args[0]), TH))?;
        if live.len() % 2 != 0 {
            be.emit(enc::ldst(IntMem::StrX, Gpr::ZR, Addr::Scaled(Gpr::SP, i64::from(save_bytes - 8))))?;
        }
        cold_frame(be, live, save_bytes, true)?;
        clear_roots(be, self.clear_regs, &self.clear_slots);
        be.emit(store_pc_base(TMP, BASE))?;
        be.imm(TMP, self.pc)?;
        for branch in self.checks {
            be.patch_cold(branch)?;
        }
        let slow = be.e.addr();
        for grant in self.sparse {
            let bump = grant.bump;
            inline_alloc_sparse(be, bump.bytes, bump.release, grant.object, grant.cursor, grant.init, slow)?;
            be.patch_cold(grant.branch)?;
        }
        Ok(())
    }
}

/// The helper-only allocation (backwards: call, arguments, then the state publication).
fn alloc_slow_call(
    cx: &mut Cx<'_, '_>,
    r: IrRef,
    ins: IrIns,
    info: &crate::ir::CallInfo,
    count: u16,
) -> Result<(), AsmError> {
    if ins.op() == IrOp::NEWDICT {
        let pairs = crate::ir::sunk::dict_fields(cx.ir, ins)
            .ok_or(AsmError::BadIr("invalid dictionary recipe"))?;
        let args = target::ARG_GPRS;
        // Backwards: clear staged roots after the call, set its arguments, then fill its
        // private stack window. SP never moves, including around spill loads and GC.
        for slot in 1..=2 * i64::from(count) {
            cx.be.emit(enc::ldst(IntMem::StrX, Gpr::ZR, Addr::Scaled(Gpr::SP, slot * 8)))?;
        }
        Arm64::call(cx, info.addr)?;
        cx.be.imm(gpr(args[2]), u64::from(count))?;
        add_const(cx, gpr(args[1]), Gpr::SP, 8)?;
        cx.be.emit(enc::mov(Width::X, gpr(args[0]), TH))?;
        for (index, src) in pairs.into_iter().flat_map(|(key, value)| [key, value]).enumerate() {
            cx.be.emit(enc::ldst(IntMem::StrX, TMP, Addr::Scaled(Gpr::SP, 8 * (index as i64 + 1))))?;
            box_into(cx, TMP, src)?;
        }
        cx.clear_dead_roots();
        return publish(cx, r);
    }
    Arm64::call(cx, info.addr)?;
    cx.clear_dead_roots();
    if matches!(ins.op(), IrOp::NEWITER | IrOp::NEWSTR) {
        // `(th, source)` placed by the core: the source's register is kept out of the
        // argument registers written before it (`mov x0, TH` must not clobber it).
        cx.call_arguments(&[ins.ref1()], info.args)?;
        return publish(cx, r);
    } else if ins.op() == IrOp::NEWMETHOD {
        cx.call_arguments(&[ins.ref1(), ins.ref2()], info.args)?;
        return publish(cx, r);
    } else if ins.op() == IrOp::NEWFUNC {
        // `new_function(th, code, spec, parent, w0, w1)` from the argument chain.
        let args = crate::ir::sunk::format_args(cx.ir, ins.ref1())
            .ok_or(AsmError::BadIr("bad NEWFUNC arguments"))?;
        cx.call_arguments(&args, info.args)?;
        return publish(cx, r);
    } else if ins.op() == IrOp::NEWMATCH {
        // `new_match(th, payload, subject, last_index)` from the argument chain.
        let args = crate::ir::sunk::match_args(cx.ir, ins.ref1())
            .ok_or(AsmError::BadIr("bad NEWMATCH arguments"))?;
        cx.call_arguments(&args, info.args)?;
        return publish(cx, r);
    }
    emit_allocation_immediates(&mut cx.be, allocation_immediates(cx.ir, ins, count)?)?;
    publish(cx, r)
}

fn allocation_immediates(
    ir: &IrBuf,
    ins: IrIns,
    count: u16,
) -> Result<(Option<u64>, Option<u64>), AsmError> {
    let count = u64::from(count);
    match ins.op() {
        IrOp::NEWCELL => Ok((None, None)),
        IrOp::NEWCOMPACTDICT => {
            let template = ir.const_bits(ins.ref1()).ok_or(AsmError::BadIr("missing JS template"))?;
            Ok((Some(template), Some(count)))
        }
        IrOp::NEWOBJ | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN => {
            let class = konst(ir, ins.ref1()).ok_or(AsmError::BadIr("missing allocation class"))?;
            Ok((Some(class), (ins.op() != IrOp::NEWBIGINT).then_some(count)))
        }
        _ => Ok((Some(count), None)),
    }
}

fn emit_allocation_immediates(
    be: &mut Arm64<'_>,
    (first, second): (Option<u64>, Option<u64>),
) -> Result<(), AsmError> {
    let args = target::ARG_GPRS;
    if let Some(second) = second {
        be.imm(gpr(args[2]), second)?;
    }
    if let Some(first) = first {
        be.imm(gpr(args[1]), first)?;
    }
    be.emit(enc::mov(Width::X, gpr(args[0]), TH))
}

/// Registers already holding exact initializer words; absent words use the backend scratches.
#[derive(Default)]
struct InitRegs {
    header: [Option<Gpr>; 2],
    payload: [Option<Gpr>; super::PAYLOAD_RUNS],
}

/// The bump path falls through to header initialization. Returns the offset of the
/// sparse branch to patch, and the initialization address sparse allocations join at.
fn inline_alloc(
    cx: &mut Cx<'_, '_>,
    plan: &InlineAlloc,
    object: Gpr,
    regs: &InitRegs,
    cursor_reg: Option<Gpr>,
    image: Option<image::Image>,
) -> Result<(usize, u64), AsmError> {
    let cursor = cursor_reg.unwrap_or(Gpr::LR);
    let at = |base: Gpr, offset: usize| Addr::Scaled(base, offset as i64);
    if let Some(image) = image {
        image.copy(&mut cx.be, object, true)?;
    } else {
        inline_alloc_init(cx, plan, object, regs)?;
    }
    let init = cx.be.e.addr();
    let top = at(cursor, gc::Cursor::TOP_OFFSET);
    cx.be.emit(enc::ldst(IntMem::StrX, TMP2, top))?;
    add_const(cx, TMP2, object, plan.bytes)?;
    cx.be.emit(enc::b_cond(Cond::Hs, 0))?;
    let branch = cx.be.e.pos();
    cx.be.emit(enc::cmp(Width::X, object, TMP2, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst_pair(
        PairOp::LdpX,
        object,
        TMP2,
        PairAddr::Offset(cursor, gc::Cursor::TOP_OFFSET as i64),
    ))?;
    if cursor_reg.is_none() {
        cx.be.imm(Gpr::LR, plan.cursor)?;
    }
    Ok((branch, init))
}

fn inline_alloc_init(
    cx: &mut Cx<'_, '_>,
    plan: &InlineAlloc,
    object: Gpr,
    regs: &InitRegs,
) -> Result<(), AsmError> {
    let at = |base: Gpr, offset: usize| Addr::Scaled(base, offset as i64);
    // The payload (a tuple's length and `None` items; an instance's `None` slots and
    // `UNBOUND` fields), pairing adjacent constant stores with `stp`.
    for (run, reg) in plan.payload.iter().zip(&regs.payload).rev().filter(|(run, _)| run.count != 0) {
        let src = reg.unwrap_or(if !run.relative && run.word == 0 { Gpr::ZR } else { TMP });
        let mut index = usize::from(run.count);
        while index > 0 {
            if !run.relative && index >= 2 {
                let offset = run.offset as usize + 8 * (index - 2);
                if offset <= 504 {
                    cx.be.emit(enc::ldst_pair(
                        PairOp::StpX,
                        src,
                        src,
                        PairAddr::Offset(object, offset as i64),
                    ))?;
                    index -= 2;
                    continue;
                }
            }
            index -= 1;
            let offset = run.offset as usize + 8 * index;
            cx.be
                .emit(enc::ldst(IntMem::StrX, src, at(object, offset)))?;
        }
        if run.relative {
            add_const(cx, TMP, object, run.word)?;
        } else if src == TMP {
            cx.be.imm(TMP, run.word)?;
        }
    }
    let [class, hdr1] = regs.header;
    cx.be.emit(enc::ldst_pair(
        PairOp::StpX,
        class.unwrap_or(TMP2),
        hdr1.unwrap_or(TMP),
        PairAddr::Offset(object, 0),
    ))?;
    if hdr1.is_none() {
        cx.be.imm(TMP, plan.header[1])?;
    }
    if class.is_none() {
        cx.be.imm(TMP2, plan.header[0])?;
    }
    Ok(())
}

/// State needed to emit an allocation's cold paths after the entry address is known.
struct ColdAlloc {
    plan: InlineAlloc,
    image: Option<image::Image>,
    object: Gpr,
    cursor: Gpr,
    live_at_site: RegSet,
    in_loop: bool,
    clear_regs: RegSet,
    clear_slots: Vec<u16>,
    pc: u64,
    helper: usize,
    args: (Option<u64>, Option<u64>),
    branch: usize,
    init: u64,
    join: u64,
    exit: Option<u64>,
}

impl ColdAlloc {
    /// Emits the refill call and sparse pop below the entry, and patches the bump branch.
    fn emit(self, be: &mut Arm64<'_>) -> Result<(), AsmError> {
        let ret = gpr(target::RET_GPR);
        let live = be.cold_live(self.live_at_site, self.in_loop);
        let result = if live.is_empty() { ret } else { TMP2 };
        be.e.b(self.join).map_err(asm_error)?;
        if let Some(image) = self.image {
            image.copy(be, self.object, false)?;
        }
        be.emit(enc::logical_imm(Logic::And, Width::X, self.object, result, PAYLOAD_MASK))?;
        if let Some(exit) = self.exit {
            be.e.b_cond(Cond::Eq, exit).map_err(asm_error)?;
            be.emit(enc::cmp(Width::X, result, TMP, Shift::Lsl, 0))?;
            be.imm(TMP, VALUE_MISSING)?;
        }

        // The temporary stack window roots live registers during the collecting call,
        // and is removed before either the result or the allocation-failure exit.
        let save_bytes = (8 * live.len()).next_multiple_of(16);
        cold_frame(be, live, save_bytes, false)?;
        if !live.is_empty() {
            be.emit(enc::mov(Width::X, TMP2, ret))?;
        }
        be.call_addr(self.helper)?;
        emit_allocation_immediates(be, self.args)?;
        if live.len() % 2 != 0 {
            be.emit(enc::ldst(IntMem::StrX, Gpr::ZR, Addr::Scaled(Gpr::SP, i64::from(save_bytes - 8))))?;
        }
        cold_frame(be, live, save_bytes, true)?;
        clear_roots(be, self.clear_regs, &self.clear_slots);
        be.emit(store_pc_base(TMP, BASE))?;
        be.imm(TMP, self.pc)?;

        let slow = be.e.addr();
        inline_alloc_sparse(be, self.plan.bytes, self.plan.release, self.object, self.cursor, self.init, slow)?;
        be.patch_cold(self.branch)
    }
}

/// Pops a sparse slot or takes the refill call when no free bit remains.
fn inline_alloc_sparse(
    be: &mut Arm64<'_>,
    bytes: u64,
    release: bool,
    object: Gpr,
    cursor_reg: Gpr,
    init: u64,
    slow: u64,
) -> Result<(), AsmError> {
    let at = |base: Gpr, offset: usize| Addr::Scaled(base, offset as i64);
    // Keep the one-hot bit in TMP and the cursor (even LR) intact throughout.
    // Once both maps are updated, ctz(bit) is the slot index in the sparse word.
    be.e.b(init).map_err(asm_error)?;
    if bytes.is_power_of_two() {
        be.emit(enc::add_shifted(
            AddSub::Add, Width::X, object, TMP2, object, Shift::Lsl, bytes.trailing_zeros(),
        ))?;
    } else {
        be.emit(enc::mul3(enc::MulOp::Madd, Width::X, object, object, TMP, TMP2))?;
        be.imm(TMP, bytes)?;
    }
    be.emit(enc::data_reg1(enc::DataReg1::Clz, Width::X, object, object))?;
    be.emit(enc::data_reg1(enc::DataReg1::Rbit, Width::X, object, TMP))?;
    be.emit(enc::ldst(IntMem::LdrX, TMP2, at(cursor_reg, gc::Cursor::WORD_BASE_OFFSET)))?;
    for offset in [gc::Cursor::RELEASE_WORD_OFFSET, gc::Cursor::ALLOC_WORD_OFFSET] {
        if offset == gc::Cursor::ALLOC_WORD_OFFSET || release {
            be.emit(enc::ldst(IntMem::StrX, object, at(TMP2, 0)))?;
            be.emit(enc::logical_reg(Logic::Orr, Width::X, object, object, TMP, Shift::Lsl, 0))?;
            be.emit(enc::ldst(IntMem::LdrX, object, at(TMP2, 0)))?;
            be.emit(enc::ldst(IntMem::LdrX, TMP2, at(cursor_reg, offset)))?;
        }
    }
    // (free & (free - 1)) ^ free isolates the consumed bit.
    be.emit(enc::logical_reg(Logic::Eor, Width::X, TMP, TMP, TMP2, Shift::Lsl, 0))?;
    let free = at(cursor_reg, gc::Cursor::FREE_OFFSET);
    be.emit(enc::ldst(IntMem::StrX, TMP, free))?;
    be.emit(enc::logical_reg(Logic::And, Width::X, TMP, TMP, TMP2, Shift::Lsl, 0))?;
    be.emit(enc::add_imm(AddSub::Sub, Width::X, TMP, TMP2, 1, false))?;
    be.e.cbz(false, Width::X, TMP2, slow).map_err(asm_error)?;
    be.emit(enc::ldst(IntMem::LdrX, TMP2, free))
}

/// `rd = rn + k`.
fn add_const(cx: &mut Cx<'_, '_>, rd: Gpr, rn: Gpr, k: u64) -> Result<(), AsmError> {
    add_const_e(&mut cx.be.e, rd, rn, k)
}

/// `rd = rn + k` on a bare emitter (uses `x17` for a large `k`).
fn add_const_e(e: &mut Emitter<'_>, rd: Gpr, rn: Gpr, k: u64) -> Result<(), AsmError> {
    if let Some(word) = addsub_imm(false, false, rd, rn, k) {
        return put(e, Ok(word));
    }
    put(
        e,
        enc::add_shifted(AddSub::Add, Width::X, rd, rn, TMP2, Shift::Lsl, 0),
    )?;
    e.load_imm(TMP2, k).map_err(asm_error)
}

/// Stores two adjacent header words. Large call windows exceed STP's offset range.
fn header_pair(e: &mut Emitter<'_>, slot: u16, lo: Gpr, hi: Gpr) -> Result<(), AsmError> {
    if slot < u16::from(STP_SLOTS) {
        let at = PairAddr::Offset(BASE, 8 * i64::from(slot));
        put(e, enc::ldst_pair(PairOp::StpX, lo, hi, at))
    } else {
        let at = slot_addr(slot)?;
        put(e, enc::ldst(IntMem::StrX, hi, slot_addr(slot + 1)?))?;
        put(e, enc::ldst(IntMem::StrX, lo, at))
    }
}

/// Writes the four header words of each inlined frame of `frames` (emitted backwards) as
/// `exit::restore` does: `caller_base` (the raw address of the caller's base, the root's is
/// BASE), `ret` (the code address of `ret_pc` in the caller's code | the frame kind), `func`
/// and `info`; `code_addr` is the root frame's code. Returns the innermost frame's code.
fn frame_headers(
    e: &mut Emitter<'_>,
    frames: &[crate::trace::FrameRecord],
    code_addr: u64,
) -> Result<Option<Gc<Code>>, AsmError> {
    if frames.iter().any(crate::trace::FrameRecord::eager) {
        return Err(AsmError::BadIr("machine-code frames over an inline async body"));
    }
    let header = |frame: &crate::trace::FrameRecord, offset: isize| {
        let slot = i64::from(frame.base_slot) + offset as i64;
        u16::try_from(slot).map_err(|_| AsmError::BadIr("frame header below the trace's BASE"))
    };
    let info = |frame: &crate::trace::FrameRecord| {
        FrameInfo::new(frame.ret_dst, frame.flags & !FRAME_CONT, u32::from(frame.nargs))
            .to_value().to_bits()
    };
    let ret = |frame: &crate::trace::FrameRecord, code: Option<Gc<Code>>| {
        let pc = code.map_or_else(
            || code_addr.wrapping_add(4 * u64::from(frame.ret_pc)),
            |code| code.at(frame.ret_pc).addr() as u64,
        );
        let kind = if frame.flags & FRAME_CONT != 0 { FrameKind::Cont } else { FrameKind::Py };
        pc | kind as u64
    };

    // The two pairs occupy disjoint VM stack words; no call, poll or exit intervenes.
    // Write each column together. In a recursive link the same function, frame info
    // and return address need not be synthesized once per virtual frame.
    for (index, frame) in frames.iter().enumerate() {
        let next = frames.get(index + 1);
        if let Some(function) = frame.function.constant() {
            header_pair(e, header(frame, abi::FUNC_SLOT)?, TMP, TMP2)?;
            if next.and_then(|f| f.function.constant()) != Some(function) {
                e.load_imm(TMP, function.to_bits()).map_err(asm_error)?;
            }
        } else {
            put(e, enc::ldst(IntMem::StrX, TMP2, slot_addr(header(frame, abi::INFO_SLOT)?)?))?;
        }
        let word = info(frame);
        if next.map(info) != Some(word) {
            e.load_imm(TMP2, word).map_err(asm_error)?;
        }
    }

    let mut caller_slot = 0;
    let mut caller_code = None;
    for (index, frame) in frames.iter().enumerate() {
        let caller = if caller_slot == 0 { BASE } else { TMP };
        header_pair(e, header(frame, abi::CALLER_BASE_SLOT)?, caller, TMP2)?;
        let word = ret(frame, caller_code);
        caller_code = frame.function.code();
        let offset = 8 * u64::from(caller_slot);
        // A large caller offset also needs TMP2 for its address calculation.
        if frames.get(index + 1).map(|next| ret(next, caller_code)) != Some(word)
            || (caller_slot != 0 && addsub_imm(false, false, TMP, BASE, offset).is_none())
        {
            e.load_imm(TMP2, word).map_err(asm_error)?;
        }
        if caller_slot != 0 {
            add_const_e(e, TMP, BASE, offset)?;
        }
        caller_slot = frame.base_slot;
    }
    Ok(caller_code)
}

/// A branch to the absolute address `target` (`ldr x17, literal; br x17` out of `b` range).
fn jump_far(cx: &mut Cx<'_, '_>, target: u64) -> Result<(), AsmError> {
    if target::b_reaches(cx.be.e.addr().wrapping_sub(4), target) {
        return cx.be.e.b(target).map_err(asm_error);
    }
    cx.be.e.align(8);
    cx.be.e.put_u64(target);
    let literal = cx.be.e.addr_of(cx.be.e.pos());
    cx.be.emit(enc::branch_reg(BranchReg::Br, TMP2))?;
    cx.be
        .e
        .ldr_literal(enc::Literal::X, TMP2, literal)
        .map_err(asm_error)
}

/// Raise the high-water mark only on a new maximum. Most native calls on a
/// returning-and-recursing path reuse stack slots; don't rewrite the same mark.
fn link_note_top(cx: &mut Cx<'_, '_>, top: u64) -> Result<(), AsmError> {
    let high_water = Addr::Scaled(TH, i64::from(Field::ThHighWater.offset()));
    let done = cx.be.e.addr();
    cx.be.emit(enc::ldst(IntMem::StrX, TMP2, high_water))?;
    cx.be.e.b_cond(Cond::Ls, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, TMP2, TMP, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(IntMem::LdrX, TMP, high_water))?;
    add_const(cx, TMP2, BASE, 8 * top)
}

/// Pops the returning frame, then exits through the caller-relative snapshot or writes it
/// and jumps to the caller's trace (docs/contracts/jit.md §14.1).
fn downrec(cx: &mut Cx<'_, '_>, snapno: u32, link: DownRecLink) -> Result<(), AsmError> {
    if link.exit {
        let exit = cx.be.stub_addr(snapno);
        cx.be.e.b(exit).map_err(asm_error)?;
    } else {
        downrec_jump(cx, snapno, link)?;
    }
    // Pop the returning frame: th.depth -= 1, BASE = the caller's base.
    let th_depth = Addr::Scaled(TH, i64::from(Field::ThDepth.offset()));
    cx.be.emit(enc::ldst(IntMem::StrW, TMP, th_depth))?;
    cx.be
        .emit(enc::add_imm(AddSub::Sub, Width::W, TMP, TMP, 1, false))?;
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP, th_depth))?;
    let shift = 8 * u64::from(link.k);
    if let Some(word) = addsub_imm(true, false, BASE, BASE, shift) {
        cx.be.emit(Ok(word))
    } else {
        cx.be.emit(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            BASE,
            BASE,
            TMP2,
            Shift::Lsl,
            0,
        ))?;
        cx.be.imm(TMP2, shift)
    }
}

/// Checks room from the caller's base, writes its snapshot, and jumps to its trace.
fn downrec_jump(cx: &mut Cx<'_, '_>, snapno: u32, link: DownRecLink) -> Result<(), AsmError> {
    let top = cx
        .ir
        .snaps()
        .get(snapno as usize)
        .map(|snap| u64::from(snap.topslot))
        .ok_or(AsmError::BadIr("link without its snapshot"))?;
    if link.target == 0 {
        // The trace's own start, patched in `assemble_into`.
        cx.be.emit(Ok(enc::NOP))?;
        let branch = cx.be.e.pos();
        cx.be.self_links.push(branch);
    } else {
        jump_far(cx, link.target)?;
    }
    // The high-water mark already covers the returning frame's base.
    if top > u64::from(link.k) {
        link_note_top(cx, top)?;
    }
    // The values (caller-relative): a wide int beyond the immediates leaves through the
    // snapshot (`store_link_slots`), whose exit restores against the caller's base as the
    // room check's does.
    let values = cx.snapshot_stores(snapno)?;
    store_link_slots(cx, values, snapno)?;
    // Room for the caller's trace from the caller's base.
    if let Some(extent) = link.unchecked_extent() {
        let stack_end = Addr::Scaled(TH, i64::from(Field::ThStackEnd.offset()));
        guard(cx, Cond::Hi)?;
        cx.be.emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
        cx.be.emit(enc::ldst(IntMem::LdrX, TMP2, stack_end))?;
        add_const(cx, TMP, BASE, 8 * u64::from(extent))?;
    }
    Ok(())
}

/// The up-recursion link (jit-ir.md §7.7, LuaJIT `LJ_TRLINK_UPREC`) of a trace whose last
/// snapshot `snapno` is the root function's entry inside an inlined self-call: room guards
/// (exits through the snapshot), its values and frame headers written as `exit::restore`
/// writes them, `th.depth` and the high-water mark raised, BASE moved to the innermost frame
/// and a branch to the trace's own start.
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
    let shift = 8 * u64::from(innermost.base_slot);
    let depth = frames.len() as u64;
    // BASE moves to the new frame; then the branch to the callee's trace, or to this trace's
    // start (patched later).
    if let Some(target) = link.target {
        jump_far(cx, target)?;
    } else {
        cx.be.emit(Ok(enc::NOP))?;
        let branch = cx.be.e.pos();
        cx.be.self_links.push(branch);
    }
    add_const(cx, BASE, BASE, shift)?;
    link_note_top(cx, top)?;
    // The frames' header words (constants but the caller's base).
    frame_headers(&mut cx.be.e, &frames, cx.input.code_addr)?;
    let limit = Addr::Scaled(TH, TH_LIMIT);
    let th_depth = Addr::Scaled(TH, i64::from(Field::ThDepth.offset()));
    // A wide int beyond the immediates leaves through the snapshot (`store_link_slots`), so
    // with one among the values the frames' depth is committed after the stores (reloaded),
    // not from the room check's sum before them.
    let wide = values
        .iter()
        .any(|&(_, value)| cx.ir.ty(value).base() == IrType::I64);
    if wide {
        cx.be.emit(enc::ldst(IntMem::StrW, TMP, th_depth))?;
        cx.be
            .emit(enc::add_imm_any(AddSub::Add, Width::W, TMP, TMP, depth))?;
        cx.be.emit(enc::ldst(IntMem::LdrW, TMP, th_depth))?;
    }
    store_link_slots(cx, values, snapno)?;
    // Room for another pass from the new frame: the stack and the recursion depth.
    if !link.check && wide {
        return Ok(());
    }
    if !link.check {
        // The trace's head checked this room from the same BASE (`UpRecLink::check`): only
        // the frames of this link are committed.
        cx.be.emit(enc::ldst(IntMem::StrW, TMP, th_depth))?;
        cx.be
            .emit(enc::add_imm_any(AddSub::Add, Width::W, TMP, TMP, depth))?;
        return cx.be.emit(enc::ldst(IntMem::LdrW, TMP, th_depth));
    }
    // Commit depth only after both room checks. Reuse the guarded sum rather than
    // loading th.depth again: only the frames of this link have actually been pushed.
    if !wide {
        cx.be.emit(enc::ldst(IntMem::StrW, TMP, th_depth))?;
        if link.frames != 0 {
            cx.be.emit(enc::add_imm_any(
                AddSub::Sub,
                Width::W,
                TMP,
                TMP,
                u64::from(link.frames),
            ))?;
        }
    }
    guard(cx, Cond::Hi)?;
    cx.be.emit(enc::cmp(Width::W, TMP, TMP2, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP2, limit))?;
    let frames_after = depth + u64::from(link.frames);
    cx.be.emit(enc::add_imm_any(
        AddSub::Add,
        Width::W,
        TMP,
        TMP,
        frames_after,
    ))?;
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP, th_depth))?;
    let stack_end = Addr::Scaled(TH, i64::from(Field::ThStackEnd.offset()));
    guard(cx, Cond::Hi)?;
    cx.be.emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(IntMem::LdrX, TMP2, stack_end))?;
    add_const(cx, TMP, BASE, shift + 8 * u64::from(link.extent))
}

/// Stores the PC and base of the same interpreter frame before runtime re-entry.
fn store_pc_base(pc: Gpr, base: Gpr) -> Result<u32, EmitError> {
    const { assert!(Field::ThBase.offset() == Field::ThPc.offset() + 8) };
    let addr = PairAddr::Offset(TH, i64::from(Field::ThPc.offset()));
    enc::ldst_pair(PairOp::StpX, pc, base, addr)
}

/// Publishes `th.pc` ([`Asm::publish_pc`]) and `th.base` (the loop BASE, also inside inlined
/// frames) before a helper that may allocate or raise (jit-ir.md §6, §5.7).
fn publish(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<(), AsmError> {
    let pc = cx.publish_pc(r);
    let pc_addr = cx.input.code_addr.wrapping_add(4 * u64::from(pc));
    cx.be.emit(store_pc_base(TMP, BASE))?;
    cx.be.imm(TMP, pc_addr)
}

/// Stores the `Value` of `r` into slot `slot` of the loop frame.
fn store_slot(cx: &mut Cx<'_, '_>, slot: u32, r: IrRef) -> Result<(), AsmError> {
    let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
    let addr = slot_addr(slot)?;
    if !r.is_const() {
        let ty = cx.ir.ty(r);
        if ty.is_fp() && !cx.boxes_payload(r) {
            let src = cx.alloc1(r, FPRS)?;
            return cx.be.emit(enc::ldst_fp(FpMem::Str, fpr(src), addr));
        }
        if ty.base() == IrType::VAL {
            let src = cx.alloc1(r, GPRS)?;
            return cx.be.emit(enc::ldst(IntMem::StrX, gpr(src), addr));
        }
    }
    cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
    box_into(cx, TMP, r)
}

/// Stores the values of a link's last snapshot `snapno` into their slots (emitted backwards).
///
/// A wide (`i64`) value in the immediate range is stored as an int; beyond it the link
/// leaves through that snapshot's exit, which boxes it as a big int (jit-ir.md §2.1). In
/// program order every range check comes before the first store: the exit reads the
/// snapshot's values where the allocator has them at the snapshot, and the stores reload
/// spilled values into registers whose value was stored already.
fn store_link_slots(
    cx: &mut Cx<'_, '_>,
    mut values: Vec<(u32, IrRef)>,
    snapno: u32,
) -> Result<(), AsmError> {
    // A recursive link often writes the same argument or callable to several
    // disjoint frames. Box it once. All SSA sources are in registers or native
    // spills, not the destination VM stack, so the slots may be reordered.
    values.sort_unstable_by_key(|&(slot, r)| (r, slot));
    let exit = cx.be.stub_addr(snapno);
    for group in values.chunk_by(|a, b| a.1 == b.1) {
        let (first, rest) = group.split_first().expect("nonempty slot group");
        let (slot, value) = *first;
        let ty = cx.ir.ty(value);
        let raw = ty.base() == IrType::VAL || (ty.is_fp() && !cx.nan_payload(value));
        if value.is_const() || !raw {
            // In execution order store_link_slot boxes into TMP before all of
            // these copies. An unboxable wide constant exits before any stores.
            for &(slot, _) in rest {
                let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
                cx.be.emit(enc::ldst(IntMem::StrX, TMP, slot_addr(slot)?))?;
            }
        } else {
            // VAL and floating-point registers store their representation directly.
            for &(slot, _) in rest {
                store_link_slot(cx, slot, value)?;
            }
        }
        store_link_slot(cx, slot, value)?;
    }
    for group in values.chunk_by(|a, b| a.1 == b.1) {
        link_wide_check(cx, group[0].1, exit)?;
    }
    Ok(())
}

/// [`store_slot`] for a link's last snapshot (emitted backwards): a wide (`i64`) value is
/// stored as the int it is ([`link_wide_check`] left otherwise). Uses `x16` and `x17`.
fn store_link_slot(cx: &mut Cx<'_, '_>, slot: u32, r: IrRef) -> Result<(), AsmError> {
    if cx.ir.ty(r).base() != IrType::I64 {
        return store_slot(cx, slot, r);
    }
    let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
    let addr = slot_addr(slot)?;
    if let Some(raw) = konst(cx.ir, r) {
        // (Beyond the immediates the check is a branch: nothing to store.)
        if let Some(boxed) = abi::Value::int(raw.cast_signed()) {
            cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
            cx.be.imm(TMP, boxed.to_bits())?;
        }
        return Ok(());
    }
    let src = gpr(cx.alloc1(r, GPRS)?);
    // Program order: `x16 = v << 17` boxed as an int (`extr` with `x17` = `TAG_INT >> 47`,
    // as `box_into`); the store.
    cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
    cx.be.emit(enc::extr(Width::X, TMP, TMP2, TMP, 17))?;
    cx.be.imm(TMP2, !14)?;
    cx.be
        .emit(enc::shift_imm(Shift::Lsl, Width::X, TMP, src, 17))
}

/// The range check of a link's wide (`i64`) value (emitted backwards): beyond the immediate
/// ints the link leaves through `exit`. Other values need none. Uses `x16`.
fn link_wide_check(cx: &mut Cx<'_, '_>, r: IrRef, exit: u64) -> Result<(), AsmError> {
    if cx.ir.ty(r).base() != IrType::I64 {
        return Ok(());
    }
    if let Some(raw) = konst(cx.ir, r) {
        return match abi::Value::int(raw.cast_signed()) {
            Some(_) => Ok(()),
            None => cx.be.e.b(exit).map_err(asm_error),
        };
    }
    let src = gpr(cx.alloc1(r, GPRS)?);
    // Program order: `x16 = v << 17`, exit unless `x16 >> 17` is `v`.
    cx.be.e.b_cond(Cond::Ne, exit).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, src, TMP, Shift::Asr, 17))?;
    cx.be
        .emit(enc::shift_imm(Shift::Lsl, Width::X, TMP, src, 17))
}

/// `rd = BASE + 8 * slot` (emitted backwards).
fn slot_ptr(cx: &mut Cx<'_, '_>, rd: Gpr, slot: u32) -> Result<(), AsmError> {
    let offset = 8 * u64::from(slot);
    if offset > 0xfff {
        cx.be.emit(enc::add_imm_any(AddSub::Add, Width::X, rd, rd, offset & !0xfff))?;
    }
    cx.be.emit(enc::add_imm_any(AddSub::Add, Width::X, rd, BASE, offset & 0xfff))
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
    cx.evict_set(SCRATCH)?;
    let step_exit = cx.be.stub_addr(cx.be.step_exit);
    cx.be.e.b_cond(Cond::Ne, step_exit).map_err(asm_error)?;
    cx.be.emit(enc::cmp(
        Width::X,
        Gpr::x(0).unwrap_or(Gpr::ZR),
        TMP,
        Shift::Lsl,
        0,
    ))?;
    cx.be.imm(TMP, vm::jit_api::STEP_EXIT)?;
    let snapno = cx.snapno;
    let (x0, x1, x2) = (gpr(0), gpr(1), gpr(2));
    if let Some(frames) = cx.step_frames(snapno)? {
        // The step runs in the innermost inlined frame: `x2_jit_step_frames(th, pc, base,
        // next, frames, top)` after the frames' header words are written (it publishes the
        // pair).
        let pc_addr = frames.code_addr.wrapping_add(4 * pc);
        let next = pc_addr.wrapping_add(4 * u64::from(ins.op2));
        Arm64::call(cx, crate::exit::x2_jit_step_frames as *const () as usize)?;
        cx.clear_dead_roots();
        slot_ptr(cx, gpr(5), frames.top)?;
        cx.be.imm(gpr(4), frames.frames)?;
        cx.be.imm(gpr(3), next)?;
        slot_ptr(cx, x2, frames.base_slot)?;
        cx.be.emit(enc::mov(Width::X, x0, TH))?;
        cx.be.imm(x1, pc_addr)?;
        for &(slot, caller) in &frames.links {
            let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
            cx.be.emit(enc::ldst(IntMem::StrX, TMP, slot_addr(slot)?))?;
            slot_ptr(cx, TMP, caller)?;
        }
        for &(slot, bits) in &frames.words {
            let slot = u16::try_from(slot).map_err(|_| AsmError::Unsupported(IrOp::CALLG))?;
            cx.be.emit(enc::ldst(IntMem::StrX, TMP, slot_addr(slot)?))?;
            cx.be.imm(TMP, bits)?;
        }
    } else {
        Arm64::call(cx, info.addr)?;
        cx.clear_dead_roots();
        cx.be.emit(enc::mov(Width::X, x2, BASE))?;
        cx.be.emit(enc::mov(Width::X, x0, TH))?;
        cx.be.emit(store_pc_base(x1, BASE))?;
        cx.be.imm(x1, pc_addr)?;
    }
    for (slot, value) in cx.snapshot_stores(snapno)? {
        store_slot(cx, slot, value)?;
    }
    Ok(())
}

/// One value of a side trace's parent exit, stored into its slot at the trace head.
fn parent_store(cx: &mut Cx<'_, '_>, entry: &crate::trace::RestoreEntry) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    let slot = u16::try_from(entry.slot).map_err(|_| AsmError::BadIr("slot out of range"))?;
    let addr = slot_addr(slot)?;
    if let Loc::Sunk(_) = entry.loc {
        // Materialised and stored by `head_unsink`, before every other store.
        return Ok(());
    }
    if entry.ty == BoxType::Wide {
        // Boxed (an immediate or a new big int, jit-ir.md §2.1) and stored by `head_unsink`.
        return Ok(());
    }
    if let Loc::Const(bits) = entry.loc {
        cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
        return cx
            .be
            .imm(TMP, crate::exit::box_value(bits, entry.ty).to_bits());
    }
    if entry.ty == BoxType::Float {
        // The parent's `flt` may hold a NaN payload: boxed like an exit's (jit-ir.md §2).
        return fast_restore(&mut cx.be.e, entry, addr);
    }
    cx.be.emit(enc::ldst(IntMem::StrX, TMP, addr))?;
    let src = match entry.loc {
        Loc::Gpr(index) => gpr(index),
        _ => TMP,
    };
    match entry.ty {
        BoxType::Int => {
            cx.be.emit(enc::extr(Width::X, TMP, TMP2, src, 17))?;
            cx.be.imm(TMP2, !14)?;
        }
        BoxType::I32 => {
            cx.be.emit(enc::extr(Width::X, TMP, TMP2, TMP, 17))?;
            cx.be.imm(TMP2, !14)?;
            cx.be.emit(enc::bitfield_alias(
                enc::BitfieldAlias::Sbfiz,
                Width::X,
                TMP,
                src,
                17,
                32,
            ))?;
        }
        BoxType::Bool => box_tag(&mut cx.be.e, TMP, src, tag_of(IrType::BOOL).unwrap_or(0))?,
        BoxType::Ptr(kind) => {
            let tag = IrType::of_heap_kind(kind).and_then(tag_of).unwrap_or(0);
            box_tag(&mut cx.be.e, TMP, src, tag)?;
        }
        _ if src != TMP => cx.be.emit(enc::mov(Width::X, TMP, src))?,
        _ => {}
    }
    match entry.loc {
        Loc::Spill(slot) => cx.be.emit(enc::ldst(
            IntMem::LdrX,
            TMP,
            Addr::Scaled(Gpr::SP, 8 * i64::from(slot)),
        )),
        Loc::Fpr(index) => cx.be.emit(enc::fmov_to_gpr(TMP, fpr(index))),
        _ => Ok(()),
    }
}

/// The very start of a side trace's head that needs more room than every way into its parent
/// guarantees (`Input::room_check`, jit.md §14 "Room"; emitted backwards): `BASE + 8 * top`
/// must not pass `th.stack_end` and `th.depth + frames` must not pass `th.recursion_limit`
/// (unsigned); otherwise `x2_jit_unsink_handler` is called with the parent exit marked
/// `exit::HEAD_ROOM`, which leaves the trace through that exit (the call does not return).
/// Uses `x16` and `x17` only.
fn head_room(
    cx: &mut Cx<'_, '_>,
    ids: crate::trace::ParentExit,
    top: u32,
    frames: u32,
) -> Result<(), AsmError> {
    let handler = crate::entry::unsink_handler_address() as u64;
    let fits = cx.be.e.addr();
    cx.be.emit(enc::branch_reg(BranchReg::Blr, TMP))?;
    cx.be.imm(TMP, handler)?;
    let exit = ids.exit | crate::exit::HEAD_ROOM;
    cx.be
        .imm(TMP2, u64::from(ids.trace) << 32 | u64::from(exit))?;
    let fail = cx.be.e.addr();
    cx.be.e.b_cond(Cond::Ls, fits).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::W, TMP, TMP2, Shift::Lsl, 0))?;
    let limit = Addr::Scaled(TH, TH_LIMIT);
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP2, limit))?;
    cx.be.emit(enc::add_imm_any(
        AddSub::Add,
        Width::W,
        TMP,
        TMP,
        u64::from(frames),
    ))?;
    let th_depth = Addr::Scaled(TH, i64::from(Field::ThDepth.offset()));
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP, th_depth))?;
    cx.be.e.b_cond(Cond::Hi, fail).map_err(asm_error)?;
    cx.be.emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
    let stack_end = Addr::Scaled(TH, i64::from(Field::ThStackEnd.offset()));
    cx.be.emit(enc::ldst(IntMem::LdrX, TMP2, stack_end))?;
    add_const(cx, TMP, BASE, 8 * u64::from(top))
}

/// The start of a side trace's head whose parent exit `ids` has sunk objects (emitted
/// backwards; docs/contracts/jit.md §10.4): `x17` = `trace << 32 | exit`, then a call of
/// `x2_jit_unsink_handler`, which saves every register into an `ExitState`, materialises
/// the objects into their slots (a GC point: the parent's values are in that state on the
/// native stack, and no slot is written before the objects exist) and restores every
/// register but `x16`, `x17` and `x30`, or leaves the trace through the parent exit when an
/// allocation fails. Runs before the head reads any parent register.
fn head_unsink(cx: &mut Cx<'_, '_>, ids: crate::trace::ParentExit) -> Result<(), AsmError> {
    let handler = crate::entry::unsink_handler_address() as u64;
    cx.be.emit(enc::branch_reg(BranchReg::Blr, TMP))?;
    cx.be.imm(TMP, handler)?;
    cx.be
        .imm(TMP2, u64::from(ids.trace) << 32 | u64::from(ids.exit))
}

// ── entry points ────────────────────────────────────────────────────────────────────

/// Assembles `ir` into `buffer`, whose byte 0 executes at `origin`, for trace `trace_id`.
///
/// The code ends at the buffer's end; returns the result and the offset of exit stub 0 from
/// `Assembled::code_start`.
pub fn assemble_into(
    ir: &mut IrBuf,
    buffer: &mut [u8],
    origin: u64,
    trace_id: u32,
    input: Input<'_>,
) -> Result<(Assembled, usize), AsmError> {
    let handler = crate::entry::exit_handler_address() as u64;
    let backend = Arm64::new(
        buffer,
        origin,
        trace_id,
        handler,
        enc::CpuFeatures::detect(),
    );
    let (assembled, backend) = assemble(ir, backend, input)?;
    let stubs = backend.stubs;
    let start = backend.e.finish().map_err(asm_error)?;
    let stubs = stubs
        .checked_sub(start)
        .ok_or(AsmError::BadIr("exit stubs before the code"))?;
    Ok((assembled, stubs))
}

/// The words that send exit `exitno` of a trace to `target` instead of its stub.
///
/// LuaJIT `lj_asm_patchexit`: every branch in `code` (the trace, executing at `origin`) whose
/// target is stub `exitno` and that reaches `target`, plus the stub itself as `b target`.
/// Returns `(offset in code, new word)` pairs for the engine to write.
pub fn patch_exit(
    code: &[u8],
    origin: u64,
    stubs: usize,
    exitno: u32,
    target: u64,
) -> Result<Vec<(usize, u32)>, AsmError> {
    let stub = stubs + 4 * exitno as usize;
    let stub_addr = origin.wrapping_add(stub as u64);
    let mut out = Vec::new();
    let mut at = 0;
    while at + 4 <= stubs.min(code.len()) {
        let word = u32::from_le_bytes([code[at], code[at + 1], code[at + 2], code[at + 3]]);
        let here = origin.wrapping_add(at as u64);
        if let Some(offset) = enc::branch_offset(word)
            && here.wrapping_add(offset as u64) == stub_addr
            && let Ok(patched) = enc::with_branch_offset(word, target.wrapping_sub(here) as i64)
        {
            out.push((at, patched));
        }
        at += 4;
    }
    let word = enc::b(target.wrapping_sub(stub_addr) as i64).map_err(asm_error)?;
    out.push((stub, word));
    Ok(out)
}

// ── fast exits ──────────────────────────────────────────────────────────────────────

/// Emits `word` below the cursor of `e`.
fn put(e: &mut Emitter<'_>, word: Result<u32, EmitError>) -> Result<(), AsmError> {
    e.emit(word).map_err(asm_error)
}

/// Emit one detached restore block. Its slow edge reproduces the original stub's BL,
/// including the LR value from which the common handler decodes the exit number.
/// Returns the block's offset and its patchable tail address.
pub fn fast_exit(
    buffer: &mut [u8], origin: u64, input: super::FastExit<'_>,
) -> Result<(usize, u64), AsmError> {
    let word = input.stub.first_chunk().ok_or(AsmError::BadIr("short exit stub"))?;
    let offset = enc::branch_offset(u32::from_le_bytes(*word))
        .ok_or(AsmError::BadIr("exit stub is not a branch"))?;
    let stub = input.stub.as_ptr().addr() as u64;
    let common = stub.wrapping_add_signed(offset);
    let mut e = Emitter::new(buffer, origin);
    fast_epilogue(&mut e)?;
    let epilogue = e.addr();
    let unsink = (!input.snapshot.sunk.is_empty()).then_some(
        u64::from(input.id.trace) << 32 | u64::from(input.id.exit)
    );
    let tail = fast_block(&mut e, input.snapshot, (stub, common, epilogue), input.counter,
        input.code_addr, (unsink, input.barrier))?;
    Ok((e.finish().map_err(asm_error)?, tail))
}

/// Returns `EXIT_CONTINUE` from the `x2_jit_enter` frame (entry/arm64.rs).
fn fast_epilogue(e: &mut Emitter<'_>) -> Result<(), AsmError> {
    put(e, enc::branch_reg(BranchReg::Ret, Gpr::LR))?;
    e.load_imm(gpr(0), vm::jit_api::EXIT_CONTINUE)
        .map_err(asm_error)?;
    let sp = Gpr::SP;
    put(
        e,
        enc::ldst_pair(PairOp::LdpX, Gpr::FP, Gpr::LR, PairAddr::Post(sp, 96)),
    )?;
    for (n, offset) in [(27, 80), (25, 64), (23, 48), (21, 32), (19, 16)] {
        let pair = PairAddr::Offset(sp, offset);
        put(e, enc::ldst_pair(PairOp::LdpX, gpr(n), gpr(n + 1), pair))?;
    }
    put(
        e,
        enc::ldst_pair_fp(FpMem::Ldr, fpr(8), fpr(9), PairAddr::Post(sp, 64)),
    )?;
    for (n, offset) in [(14, 48), (12, 32), (10, 16)] {
        let pair = PairAddr::Offset(sp, offset);
        put(e, enc::ldst_pair_fp(FpMem::Ldr, fpr(n), fpr(n + 1), pair))?;
    }
    put(e, enc::add_imm_any(AddSub::Add, Width::X, sp, sp, crate::entry::SPILL_BYTES as u64))
}

/// One fast exit block (emitted backwards): see [`fast_exit`]. `stub` is the exit's stub,
/// `common` the stub block's common entry, `epilogue` the shared return sequence,
/// `counter` the address of the exit's count,
/// `unsink` the unsink handler's `trace << 32 | exit` word for a snapshot with sunk objects,
/// `barrier` the address of the `barrier` helper.
fn fast_block(
    e: &mut Emitter<'_>,
    snapshot: &crate::trace::ExitSnapshot,
    (stub, common, epilogue): (u64, u64, u64),
    counter: u64,
    code_addr: u64,
    (unsink, barrier): (Option<u64>, u64),
) -> Result<u64, AsmError> {
    // Slow path: exactly what `bl common` at the stub did.
    e.b(common).map_err(asm_error)?;
    // Detached blocks may be outside ADR's ±1 MiB reach.
    let ret = stub.wrapping_add(4);
    if e.adr(Gpr::LR, ret).is_err() {
        e.load_imm(Gpr::LR, ret).map_err(asm_error)?;
    }
    let slow = e.addr_of(e.pos());
    // One patchable branch: BASE, TH, `sp` and the spill frame still match the exit
    // stub here, so `patch_fast_tail` can send this exit to a side trace instead.
    e.b(epilogue).map_err(asm_error)?;
    let tail = e.addr();
    // th.pc and th.base: the innermost frame's (jit-ir.md §5.3).
    let innermost = snapshot.frames.last().map_or(0, |frame| frame.base_slot);
    put(
        e,
        store_pc_base(TMP, if innermost == 0 { BASE } else { TMP2 }),
    )?;
    let mut innermost_code = None;
    if let Some(last) = snapshot.frames.last() {
        innermost_code = last.function.code();
        if innermost_code.is_none() {
            return Err(AsmError::BadIr("inlined frame of a non-function"));
        }
    }
    let pc = match (innermost_code, snapshot.generators.first()) {
        (Some(code), _) => code.at(snapshot.pc).addr() as u64,
        // Inside inlined generator bodies: the loop frame's `ITER_NEXT` resumes the chain.
        (None, Some(generator)) => code_addr.wrapping_add(4 * u64::from(generator.resume)),
        (None, None) => code_addr.wrapping_add(4 * u64::from(snapshot.pc)),
    };
    e.load_imm(TMP, pc).map_err(asm_error)?;
    if innermost != 0 {
        add_const_e(e, TMP2, BASE, 8 * u64::from(innermost))?;
    }
    // Inlined frames: their header words, and th.depth counts them.
    if !snapshot.frames.is_empty() {
        let th_depth = Addr::Scaled(TH, i64::from(Field::ThDepth.offset()));
        put(e, enc::ldst(IntMem::StrW, TMP, th_depth))?;
        let depth = snapshot.frames.len() as u32;
        put(
            e,
            enc::add_imm(AddSub::Add, Width::W, TMP, TMP, depth, false),
        )?;
        put(e, enc::ldst(IntMem::LdrW, TMP, th_depth))?;
        frame_headers(e, &snapshot.frames, code_addr)?;
    }
    // th.high_water = max(th.high_water, BASE + 8 * top).
    let high_water = Addr::Scaled(TH, i64::from(Field::ThHighWater.offset()));
    put(e, enc::ldst(IntMem::StrX, TMP, high_water))?;
    put(
        e,
        enc::cond_select(CondSel::Csel, Width::X, TMP, TMP2, TMP, Cond::Hi),
    )?;
    put(e, enc::cmp(Width::X, TMP2, TMP, Shift::Lsl, 0))?;
    let extent = 8 * u64::from(snapshot.top);
    add_const_e(e, TMP2, BASE, extent)?;
    put(e, enc::ldst(IntMem::LdrX, TMP, high_water))?;
    // Inlined generator frames, outermost first (as `exit::restore_generator`).
    for generator in snapshot.generators.iter().rev() {
        fast_generator(e, generator)?;
    }
    // The snapshot's values (the unsink call wrote the sunk objects').
    for entry in snapshot.entries.iter().rev() {
        if matches!(entry.loc, crate::trace::Loc::Sunk(_)) {
            continue;
        }
        let slot = u16::try_from(entry.slot).map_err(|_| AsmError::BadIr("slot out of range"))?;
        fast_restore(e, entry, slot_addr(slot)?)?;
    }
    // The deferred stores (jit-ir.md §5.10), in snapshot order, before the slots (the unsink
    // call made those naming a sunk object).
    for store in snapshot
        .stores
        .iter()
        .rev()
        .filter(|store| !store.names_sunk())
    {
        fast_store(e, store)?;
    }
    // A generator or deferred-store object whose write barrier is armed (`WATCH`) gets the
    // barrier call, before anything is written (after the unsink call, which may collect):
    // whether a collection armed it is the allocator's schedule, so diverting to the handler
    // would make the exit counts depend on it (§10.5 "Determinism").
    let watched = snapshot
        .generators
        .iter()
        .map(|generator| generator.object)
        .chain(
            snapshot
                .stores
                .iter()
                .filter(|store| store.needs_barrier() && !store.names_sunk())
                .map(|store| store_object(store.object)),
        );
    let live = exit_live_scratch(snapshot);
    for object in watched {
        fast_barrier(e, &object, live, barrier)?;
    }
    // The sunk objects: materialised by the unsink handler, which restores every register
    // and returns (or leaves through the exit when an allocation fails).
    if let Some(ids) = unsink {
        put(e, enc::branch_reg(BranchReg::Blr, TMP))?;
        e.load_imm(TMP, crate::entry::unsink_handler_address() as u64)
            .map_err(asm_error)?;
        e.load_imm(TMP2, ids).map_err(asm_error)?;
    }
    // A wide int beyond the immediate ints takes the slow path (the handler boxes a big int),
    // before anything is written. Constants come only as immediates (compile.rs).
    let wide = snapshot
        .entries
        .iter()
        .chain(
            snapshot
                .generators
                .iter()
                .flat_map(|generator| generator.slots.iter()),
        )
        .filter(|entry| entry.ty == crate::trace::BoxType::Wide);
    for entry in wide {
        fast_wide_check(e, entry, slow)?;
    }
    // A pending poll takes the slow path: the poll word's low halfword (`Thread::TRACE_POLL_BITS`,
    // collector work waits for the interpreter).
    e.cbz(true, Width::W, TMP2, slow).map_err(asm_error)?;
    put(e, enc::ldst(IntMem::Ldrh, TMP2, Addr::Scaled(TH, TH_POLL)))?;
    // counters[k] -= 1; zero takes the slow path.
    e.b_cond(Cond::Eq, slow).map_err(asm_error)?;
    put(e, enc::ldst(IntMem::StrW, TMP2, Addr::Scaled(TMP, 0)))?;
    put(
        e,
        enc::add_imm(AddSub::Subs, Width::W, TMP2, TMP2, 1, false),
    )?;
    put(e, enc::ldst(IntMem::LdrW, TMP2, Addr::Scaled(TMP, 0)))?;
    e.load_imm(TMP, counter).map_err(asm_error)?;
    Ok(tail)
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
/// its address into `x30` and its `WATCH` bit tested; when set, the registers `live` saved
/// below `sp` (16-byte aligned), `barrier(th, object)` called through `x16` and the registers
/// restored.
fn fast_barrier(
    e: &mut Emitter<'_>,
    object: &crate::trace::RestoreEntry,
    live: RegSet,
    barrier: u64,
) -> Result<(), AsmError> {
    let bytes = u64::from((8 * live.len()).next_multiple_of(16));
    let sp = Gpr::SP;
    let next = e.addr();
    if bytes != 0 {
        put(e, enc::add_imm_any(AddSub::Add, Width::X, sp, sp, bytes))?;
    }
    save_restore(e, live, false)?;
    put(e, enc::branch_reg(BranchReg::Blr, TMP))?;
    e.load_imm(TMP, barrier).map_err(asm_error)?;
    // `barrier(th, owner)`: the object first (it may live in `x0`), then the thread.
    put(e, enc::mov(Width::X, gpr(0), TH))?;
    object_to(e, object, gpr(1), bytes as i64)?;
    save_restore(e, live, true)?;
    if bytes != 0 {
        put(e, enc::add_imm_any(AddSub::Sub, Width::X, sp, sp, bytes))?;
    }
    e.tbz(false, TMP, 0, next).map_err(asm_error)?;
    let watch = Addr::Scaled(Gpr::LR, i64::from(Field::HdrGc.offset()));
    put(e, enc::ldst(IntMem::Ldrb, TMP, watch))?;
    object_to(e, object, Gpr::LR, 0)
}

/// The word that replaces the branch to the shared return at `tail` with `b target`
/// (returned by `fast_exit`), linking the fast exit to a side trace.
pub fn patch_fast_tail(tail: u64, target: u64) -> Result<u32, AsmError> {
    enc::b(target.wrapping_sub(tail) as i64).map_err(|_| AsmError::BranchRange)
}

/// Loads the raw address of the generator `object` (its exit location and boxing) into
/// `x30`, the fast block's free register (the epilogue reloads it).
fn object_to_lr(e: &mut Emitter<'_>, object: &crate::trace::RestoreEntry) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    let lr = Gpr::LR;
    if object.ty == BoxType::Value {
        put(
            e,
            enc::logical_imm(Logic::And, Width::X, lr, lr, PAYLOAD_MASK),
        )?;
    }
    match object.loc {
        Loc::Gpr(index) => put(e, enc::mov(Width::X, lr, gpr(index))),
        Loc::Spill(slot) => put(
            e,
            enc::ldst(IntMem::LdrX, lr, Addr::Scaled(Gpr::SP, 8 * i64::from(slot))),
        ),
        Loc::Const(bits) => e.load_imm(lr, bits).map_err(asm_error),
        Loc::Fpr(_) | Loc::Sunk(_) => Err(AsmError::BadIr("generator object location")),
    }
}

/// Loads the raw address of the generator `object` (its exit location and boxing) into `dst`;
/// a spill slot is read `sp_bias` bytes above its place (`sp` moved down by that much).
fn object_to(
    e: &mut Emitter<'_>,
    object: &crate::trace::RestoreEntry,
    dst: Gpr,
    sp_bias: i64,
) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    if object.ty == BoxType::Value {
        put(
            e,
            enc::logical_imm(Logic::And, Width::X, dst, dst, PAYLOAD_MASK),
        )?;
    }
    match object.loc {
        Loc::Gpr(index) => put(e, enc::mov(Width::X, dst, gpr(index))),
        Loc::Spill(slot) => {
            let addr = Addr::Scaled(Gpr::SP, 8 * i64::from(slot) + sp_bias);
            put(e, enc::ldst(IntMem::LdrX, dst, addr))
        }
        Loc::Const(bits) => e.load_imm(dst, bits).map_err(asm_error),
        Loc::Fpr(_) | Loc::Sunk(_) => Err(AsmError::BadIr("generator object location")),
    }
}

/// One generator record of a side trace's parent exit, written at the head (emitted
/// backwards; jit.md §11 step C): the object's address into `x30`, its image top raised to
/// the record's, then its image slots boxed. Uses `x16`, `x17`, `x30`.
fn head_generator(
    cx: &mut Cx<'_, '_>,
    generator: &crate::trace::GenRecord,
) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    use vm::generator::GenCore;
    let lr = Gpr::LR;
    for entry in generator.slots.iter().rev() {
        if matches!(entry.loc, Loc::Sunk(_)) {
            return Err(AsmError::BadIr("side trace of an exit with a sunk value"));
        }
        if entry.ty == BoxType::Wide {
            // Written by the unsink call (`exit::x2_jit_unsink`), which may make a big int.
            continue;
        }
        let offset = GenCore::IMAGE_OFFSET + 8 * entry.slot as usize;
        fast_restore(&mut cx.be.e, entry, Addr::Scaled(lr, offset as i64))?;
    }
    // image_top = max(image_top, record.image_top), before anything can allocate.
    let top = Addr::Scaled(lr, GenCore::IMAGE_TOP_OFFSET as i64);
    cx.be.emit(enc::ldst(IntMem::StrW, TMP, top))?;
    cx.be.emit(enc::cond_select(
        CondSel::Csel,
        Width::W,
        TMP,
        TMP,
        TMP2,
        Cond::Hi,
    ))?;
    cx.be.emit(enc::cmp(Width::W, TMP, TMP2, Shift::Lsl, 0))?;
    cx.be.imm(TMP2, u64::from(generator.image_top))?;
    cx.be.emit(enc::ldst(IntMem::LdrW, TMP, top))?;
    object_to(&mut cx.be.e, &generator.object, lr, 0)
}

/// The write barriers of a side-trace head on its parent exit's generators (emitted
/// backwards; jit.md §11 step C). Program order: every object's address is pushed while the
/// parent's registers and spill slots are intact; then each is popped and passed to the
/// barrier helper when its `WATCH` bit is set (the call clobbers the call-clobbered
/// registers: nothing of the parent is read after it).
fn head_barriers(cx: &mut Cx<'_, '_>, parent: &crate::trace::ExitSnapshot) -> Result<(), AsmError> {
    let objects: Vec<crate::trace::RestoreEntry> = parent
        .generators
        .iter()
        .map(|generator| generator.object)
        .chain(
            parent
                .stores
                .iter()
                .filter(|store| store.needs_barrier() && !store.names_sunk())
                .map(|store| store_object(store.object)),
        )
        .collect();
    if objects.is_empty() {
        return Ok(());
    }
    let info = *cx
        .input
        .calls
        .get(BARRIER_CALL)
        .filter(|info| info.name == "barrier")
        .ok_or(AsmError::BadIr("no barrier helper in the call table"))?;
    let owner = gpr(target::ARG_GPRS[1]);
    for _ in &objects {
        let skip = cx.be.e.addr();
        Arm64::call(cx, info.addr)?;
        cx.be
            .emit(enc::mov(Width::X, gpr(target::ARG_GPRS[0]), TH))?;
        cx.be.e.tbz(false, TMP, 0, skip).map_err(asm_error)?;
        let watch = Addr::Scaled(owner, i64::from(Field::HdrGc.offset()));
        cx.be.emit(enc::ldst(IntMem::Ldrb, TMP, watch))?;
        cx.be
            .emit(enc::ldst(IntMem::LdrX, owner, Addr::Post(Gpr::SP, 16)))?;
    }
    for (pushed, object) in objects.iter().enumerate().rev() {
        cx.be
            .emit(enc::ldst(IntMem::StrX, TMP, Addr::Pre(Gpr::SP, -16)))?;
        object_to(&mut cx.be.e, object, TMP, 16 * pushed as i64)?;
    }
    Ok(())
}

/// The object of a deferred store as a restore entry whose address [`object_to`] masks out
/// (a raw address or a boxed value; jit-ir.md §5.10).
const fn store_object(loc: crate::trace::Loc) -> crate::trace::RestoreEntry {
    crate::trace::RestoreEntry {
        slot: 0,
        ty: crate::trace::BoxType::Value,
        loc,
    }
}

/// Performs one deferred store of an exit (emitted backwards; jit-ir.md §5.10) as
/// `exit::restore` does: the object's address into `x30`, then the value boxed by its type into
/// a `Value` field or inline value, or the raw word of the field's width into a raw field.
/// The caller deals with the barrier; uses `x16`, `x17` and `x30`.
fn fast_store(e: &mut Emitter<'_>, store: &crate::trace::StoreRecord) -> Result<(), AsmError> {
    use crate::ir::sunk::SunkTarget;
    use crate::trace::Loc;
    if matches!(store.object, Loc::Sunk(_)) || matches!(store.value, Loc::Sunk(_)) {
        return Err(AsmError::BadIr(
            "deferred store of or into a sunk allocation",
        ));
    }
    if store.ty == Some(crate::trace::BoxType::Wide) {
        // Boxing may allocate a big int: only the exit handler stores it (jit-ir.md §2.1).
        return Err(AsmError::BadIr("deferred store of a wide int"));
    }
    let lr = Gpr::LR;
    let (offset, width, indirect) = match store.target {
        SunkTarget::Field(field) => (i64::from(field.offset()), field.kind().width(), false),
        SunkTarget::Inline(index) => (iref_offset(index), 8, false),
        SunkTarget::DictInline(slot) => (
            i64::from(Field::DictInlineValues.offset()) + 8 * i64::from(slot), 8, false,
        ),
        SunkTarget::DictWord(word) if word <= 4095 => (8 * i64::from(word), 8, true),
        SunkTarget::DictWord(_) => return Err(AsmError::BadIr("deferred dict word out of range")),
        SunkTarget::Item(_) | SunkTarget::DictKey(_) => {
            return Err(AsmError::BadIr("deferred store into an item"));
        }
    };
    let addr = Addr::Scaled(lr, offset);
    if let Some(ty) = store.ty {
        let value = crate::trace::RestoreEntry {
            slot: 0,
            ty,
            loc: store.value,
        };
        fast_restore(e, &value, addr)?;
    } else {
        let src = match store.value {
            Loc::Gpr(index) => gpr(index),
            _ => TMP,
        };
        put(e, enc::ldst(store_op(width), src, addr))?;
        match store.value {
            Loc::Spill(slot) => put(
                e,
                enc::ldst(
                    IntMem::LdrX,
                    TMP,
                    Addr::Scaled(Gpr::SP, 8 * i64::from(slot)),
                ),
            )?,
            Loc::Fpr(index) => put(e, enc::fmov_to_gpr(TMP, fpr(index)))?,
            Loc::Const(bits) => e.load_imm(TMP, bits).map_err(asm_error)?,
            Loc::Gpr(_) | Loc::Sunk(_) => {}
        }
    }
    if indirect {
        put(
            e,
            enc::ldst(
                IntMem::LdrX,
                lr,
                Addr::Scaled(lr, i64::from(Field::DictEntries.offset())),
            ),
        )?;
    }
    object_to(e, &store_object(store.object), lr, 0)
}

/// Writes one inlined generator frame back into its object (emitted backwards), as
/// `exit::restore_generator` does: the image slots, then a suspension at `suspend`
/// (`pc = yield_pc = suspend`, no sent value, `Suspended`) with the image top raised. The
/// caller has checked the object's barrier; uses `x16`, `x17` and `x30`.
fn fast_generator(
    e: &mut Emitter<'_>,
    generator: &crate::trace::GenRecord,
) -> Result<(), AsmError> {
    use vm::generator::{GenCore, GenState, NO_SEND_SLOT};
    let lr = Gpr::LR;
    let at = |offset: usize| Addr::Scaled(lr, offset as i64);
    // The image top: max(current, image_top).
    put(
        e,
        enc::ldst(IntMem::StrW, TMP, at(GenCore::IMAGE_TOP_OFFSET)),
    )?;
    put(
        e,
        enc::cond_select(CondSel::Csel, Width::W, TMP, TMP, TMP2, Cond::Hi),
    )?;
    put(e, enc::cmp(Width::W, TMP, TMP2, Shift::Lsl, 0))?;
    e.load_imm(TMP2, u64::from(generator.image_top))
        .map_err(asm_error)?;
    put(
        e,
        enc::ldst(IntMem::LdrW, TMP, at(GenCore::IMAGE_TOP_OFFSET)),
    )?;
    // Suspended at `suspend`, no sent value.
    put(e, enc::ldst(IntMem::Strb, TMP, at(GenCore::STATE_OFFSET)))?;
    e.load_imm(TMP, GenState::Suspended as u64)
        .map_err(asm_error)?;
    put(
        e,
        enc::ldst(IntMem::StrW, TMP, at(GenCore::SEND_SLOT_OFFSET)),
    )?;
    e.load_imm(TMP, u64::from(NO_SEND_SLOT))
        .map_err(asm_error)?;
    put(
        e,
        enc::ldst(IntMem::StrW, TMP, at(GenCore::YIELD_PC_OFFSET)),
    )?;
    put(e, enc::ldst(IntMem::StrW, TMP, at(GenCore::PC_OFFSET)))?;
    e.load_imm(TMP, u64::from(generator.suspend))
        .map_err(asm_error)?;
    // The image slots.
    for entry in generator.slots.iter().rev() {
        let offset = GenCore::IMAGE_OFFSET + 8 * entry.slot as usize;
        fast_restore(e, entry, at(offset))?;
    }
    object_to_lr(e, &generator.object)
}

/// Branches to `slow` unless the raw word of the wide int `entry` (jit-ir.md §2.1) fits an
/// immediate int: `(raw << 17) >> 17 == raw` (emitted backwards; uses `x16`, `x17`). A
/// constant needs no check (only immediates get a fast block).
fn fast_wide_check(
    e: &mut Emitter<'_>,
    entry: &crate::trace::RestoreEntry,
    slow: u64,
) -> Result<(), AsmError> {
    use crate::trace::Loc;
    let src = match entry.loc {
        Loc::Const(_) => return Ok(()),
        Loc::Gpr(index) => gpr(index),
        Loc::Spill(_) => TMP,
        Loc::Fpr(_) | Loc::Sunk(_) => return Err(AsmError::BadIr("wide int location")),
    };
    e.b_cond(Cond::Ne, slow).map_err(asm_error)?;
    put(e, enc::cmp(Width::X, src, TMP2, Shift::Asr, 17))?;
    put(e, enc::shift_imm(Shift::Lsl, Width::X, TMP2, src, 17))?;
    if let Loc::Spill(slot) = entry.loc {
        put(
            e,
            enc::ldst(
                IntMem::LdrX,
                TMP,
                Addr::Scaled(Gpr::SP, 8 * i64::from(slot)),
            ),
        )?;
    }
    Ok(())
}

/// Writes one restored value to `addr` (emitted backwards), boxed like
/// [`crate::exit::box_value`] (a wide int as an immediate int); uses `x16` and `x17`.
fn fast_restore(
    e: &mut Emitter<'_>,
    entry: &crate::trace::RestoreEntry,
    addr: Addr,
) -> Result<(), AsmError> {
    use crate::trace::{BoxType, Loc};
    if let Loc::Const(bits) = entry.loc {
        put(e, enc::ldst(IntMem::StrX, TMP, addr))?;
        let boxed = crate::exit::box_value(bits, entry.ty).to_bits();
        return e.load_imm(TMP, boxed).map_err(asm_error);
    }
    if let (Loc::Gpr(index), BoxType::Value) = (entry.loc, entry.ty) {
        return put(e, enc::ldst(IntMem::StrX, gpr(index), addr));
    }
    put(e, enc::ldst(IntMem::StrX, TMP, addr))?;
    // The raw word: in a general register, else in x16.
    let src = match entry.loc {
        Loc::Gpr(index) => gpr(index),
        _ => TMP,
    };
    match entry.ty {
        BoxType::Value => {}
        BoxType::Int => {
            put(e, enc::extr(Width::X, TMP, TMP2, src, 17))?;
            e.load_imm(TMP2, !14).map_err(asm_error)?;
        }
        BoxType::I32 => {
            put(e, enc::extr(Width::X, TMP, TMP2, TMP, 17))?;
            e.load_imm(TMP2, !14).map_err(asm_error)?;
            put(
                e,
                enc::bitfield_alias(enc::BitfieldAlias::Sbfiz, Width::X, TMP, src, 17, 32),
            )?;
        }
        BoxType::Wide => {
            // An immediate int (the caller's `fast_wide_check` passed): the int boxing of
            // `raw << 17`.
            put(e, enc::extr(Width::X, TMP, TMP2, TMP, 17))?;
            e.load_imm(TMP2, !14).map_err(asm_error)?;
            put(e, enc::shift_imm(Shift::Lsl, Width::X, TMP, src, 17))?;
        }
        BoxType::Float => {
            // NaNs become the canonical quiet NaN with their sign (`Value::from_f64`).
            let store = e.addr();
            let canonical = abi::Value::CANON_NAN;
            put(
                e,
                enc::logical_imm(Logic::Orr, Width::X, TMP, TMP, canonical),
            )?;
            put(e, enc::logical_imm(Logic::And, Width::X, TMP, TMP, 1 << 63))?;
            e.b_cond(Cond::Hs, store).map_err(asm_error)?;
            put(e, enc::cmp(Width::X, TMP2, TMP, Shift::Lsl, 1))?;
            e.load_imm(TMP2, 0xffe0_0000_0000_0000).map_err(asm_error)?;
            if src != TMP {
                put(e, enc::mov(Width::X, TMP, src))?;
            }
        }
        BoxType::Bool => {
            // `box_value` tests the raw word for non-zero (`Value::from_bool`).
            let tag = tag_of(IrType::BOOL).ok_or(AsmError::BadIr("unboxable restore"))?;
            box_tag(e, TMP, TMP, tag)?;
            put(
                e,
                enc::cond_select(CondSel::Csinc, Width::X, TMP, Gpr::ZR, Gpr::ZR, Cond::Eq),
            )?;
            put(e, enc::cmp_imm(Width::X, src, 0, false))?;
        }
        BoxType::Ptr(kind) => {
            let tag = IrType::of_heap_kind(kind)
                .and_then(tag_of)
                .ok_or(AsmError::BadIr("unboxable restore"))?;
            box_tag(e, TMP, src, tag)?;
        }
    }
    match entry.loc {
        Loc::Spill(slot) => put(
            e,
            enc::ldst(
                IntMem::LdrX,
                TMP,
                Addr::Scaled(Gpr::SP, 8 * i64::from(slot)),
            ),
        ),
        Loc::Fpr(index) => put(e, enc::fmov_to_gpr(TMP, fpr(index))),
        _ => Ok(()),
    }
}
