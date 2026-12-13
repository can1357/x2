//! The trace assembler (LuaJIT `lj_asm.c`; docs/contracts/jit-ir.md §7).
//!
//! One backward pass over the IR allocates registers ([`ra`]), prepares snapshots for guards
//! ([`snap`]), shuffles loop-carried registers ([`phi`]) and drives an instruction-set
//! [`Backend`].
//!
//! **Order** (LuaJIT `lj_asm_trace`): the backend emits the code that follows the trace's
//! last instruction ([`Backend::setup`]: exit stubs, the loop branch slot); a trace without
//! `LOOP` ends in an exit through its last snapshot ([`Backend::tail_exit`]); then every
//! instruction from the last to the first: crossing a snapshot boundary moves to the previous
//! snapshot, an unused instruction without side effects is skipped (dead-code elimination for
//! free), a guard first gets the registers or spill slots its snapshot needs, then the backend
//! (or the core for `LOOP`, `PHI`, `USE`, `NOP`, `CARG`) emits it. At the head, constants still
//! in registers are loaded, the backend emits the trace head ([`Backend::head`]: a side trace
//! stores its parent's exit state into the frame), and PHIs spilled before the loop get their
//! `RENAME`s.
//!
//! **Registers and slots** live in each instruction's `prev` while assembling
//! (`IrBuf::assembled` is set first): `r` (low byte) is the register or `RID_NONE`, `s` (high
//! bits) the spill slot (1..=511, 8 bytes each at `sp + 8*s`). Hints live beside the IR.
//! `RENAME`s emitted during assembly are appended after the trace's instructions.
//!
//! **Exits.** The exit number of a guard is the number of the snapshot in effect at it; the
//! result of assembly carries the runtime form of every snapshot ([`snap::exit_snapshots`]),
//! which [`crate::Engine::install_trace`] takes as [`crate::trace::Placed::snapshots`].

pub mod arm64;
pub mod phi;
pub mod ra;
pub mod snap;
pub mod x64;

use core::fmt;
use std::collections::BTreeMap;

use abi::Value;

use crate::ir::{
    CallInfo, Effects, IrBuf, IrIns, IrOp, IrRef, IrType, RID_NONE, RID_SINK, RID_SUNK,
};
use crate::trace::{ExitKind, ExitSet, ExitSnapshot};

pub use ra::{MAX_SPILL, Reg, RegSet, has_reg};
pub use crate::opt::vector::{Reject as VectorReject, VectorStatus, VectorTarget};

/// An immediate-int sum with a term reduced by the same positive modulus. One subtraction
/// often suffices, especially when a loop carries residues. This is a profitability hint,
/// not a range proof: a PHI can change either operand and the entry values are arbitrary.
fn is_modular_sum(ir: &IrBuf, ins: IrIns) -> bool {
    let m = ins.ref2();
    if ins.op() != IrOp::MOD || ir.op(m) != IrOp::KINT || ir.payload(m) as i64 <= 0 {
        return false;
    }
    let sum = ir.ins(ins.ref1());
    matches!(sum.op(), IrOp::ADD | IrOp::ADDOV)
        && [sum.ref1(), sum.ref2()].into_iter().any(|term| {
            let term = ir.ins(term);
            term.op() == IrOp::MOD && term.ref2() == m
        })
}

/// Registers used by a conditional, noncollecting write barrier call.
struct BarrierCall {
    addr: usize,
    owner: Reg,
    index: Option<Reg>,
    /// The boxed RHS, only when the barrier depends on its runtime tag.
    value: Option<Reg>,
}

impl BarrierCall {
    /// Emits the backwards parallel move for `(thread, owner[, entry])`.
    fn arguments<B: Backend>(&self, tmp: Reg, mut mov: impl FnMut(Reg, Reg)) {
        let (owner, index) = (B::ARG_GPR[1], B::ARG_GPR[2]);
        mov(B::ARG_GPR[0], B::TH);
        if let Some(src) = self.index
            && src != index
        {
            mov(index, if src == owner { tmp } else { src });
        }
        if self.owner != owner {
            mov(owner, self.owner);
        }
        if self.index == Some(owner) {
            mov(tmp, owner);
        }
    }
}

/// Why a trace could not be assembled (LuaJIT `LJ_TRERR_*` of the assembler).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum AsmError {
    /// The machine-code buffer is full (`MCODEOV`/`MCODEAL`): flush the area and retry, or
    /// abort.
    McodeFull,
    /// More spill slots than the spill area holds (`SPILLOV`).
    SpillOverflow,
    /// Two live values in one spill slot: the allocator's own check failed.
    SpillOverlap,
    /// A branch inside the trace or to its exit stubs is out of range.
    BranchRange,
    /// An instruction the backend does not assemble (`NYIIR`).
    Unsupported(IrOp),
    /// PHI register shuffling the allocator does not handle (`NYIPHI`).
    PhiTooComplex,
    /// The IR breaks an assumption of the assembler.
    BadIr(&'static str),
    /// Registers left allocated at the trace head (`BADRA`), or a snapshot value without a
    /// location.
    BadAllocation,
}

impl AsmError {
    /// A short reason for trace aborts and dumps.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::McodeFull => "machine-code area full",
            Self::SpillOverflow => "too many spill slots",
            Self::SpillOverlap => "spill slots overlap",
            Self::BranchRange => "branch out of range",
            Self::Unsupported(_) => "instruction not assembled yet",
            Self::PhiTooComplex => "PHI shuffling too complex",
            Self::BadIr(reason) => reason,
            Self::BadAllocation => "register allocation failed",
        }
    }
}

impl fmt::Display for AsmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(op) => write!(f, "instruction {} not assembled yet", op.name()),
            other => f.write_str(other.reason()),
        }
    }
}

impl std::error::Error for AsmError {}

/// What an instruction-set backend provides to the core (docs/contracts/jit-ir.md §7.6).
///
/// Every method emits backwards: code emitted later lies *before* code emitted earlier.
pub trait Backend: Sized {
    /// Allocatable general registers.
    const GPR: RegSet;
    /// Allocatable floating-point registers.
    const FPR: RegSet;
    /// Allocatable registers a helper call clobbers.
    const SCRATCH: RegSet;
    /// The pinned register holding the loop frame's BASE.
    const BASE: Reg;
    /// The pinned register holding the thread (TH).
    const TH: Reg;
    /// The integer result register of calls.
    const RET: Reg;
    /// The floating-point result register of calls.
    const FPRET: Reg;
    /// Integer argument registers, in order.
    const ARG_GPR: &'static [Reg];
    /// Additional caller-saved registers for staging integer arguments passed on the
    /// stack, starting at spill slot zero. Disjoint from the ABI argument registers.
    const STACK_ARG_GPR: &'static [Reg] = &[];
    /// Floating-point argument registers, in order.
    const ARG_FPR: &'static [Reg];

    /// Cost and feature profile for explicitly enabled vector planning.
    fn vector_target(&self) -> VectorTarget { VectorTarget::Neon }

    /// The exit stubs the emitted code references (`None`: any may be).
    fn referenced_exits(&self) -> Option<ExitSet> { None }

    /// The current position: the buffer offset of the most recently emitted code.
    fn pos(&self) -> usize;
    /// True once the code is within the red zone of the buffer's start, or the buffer has
    /// overflowed.
    fn near_limit(&self) -> bool;
    /// Emits what follows the trace's last instruction: the exit stubs of `nexits` exits and,
    /// for a loop, room for the back branch.
    fn setup(cx: &mut Asm<'_, Self>, nexits: u32) -> Result<(), AsmError>;
    /// Emits instruction `r` (anything but `LOOP`, `PHI`, `USE`, `NOP`, `CARG`, `RENAME`
    /// and constants, which the core handles). Guards exit through exit `cx.snapno`.
    fn ins(cx: &mut Asm<'_, Self>, r: IrRef) -> Result<(), AsmError>;
    /// `dst <- src` within one register class.
    fn mov(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg);
    /// Loads the constant `k` (its register contents, `IrBuf::const_raw`) into `dst`.
    fn remat(cx: &mut Asm<'_, Self>, dst: Reg, k: IrRef);
    /// Loads spill slot `slot` into `dst`.
    fn spill_load(cx: &mut Asm<'_, Self>, dst: Reg, slot: u16);
    /// Stores `src` into spill slot `slot`.
    fn spill_store(cx: &mut Asm<'_, Self>, src: Reg, slot: u16);
    /// Copies spill slot `from` to spill slot `to` (raw 64 bits).
    fn spill_copy(cx: &mut Asm<'_, Self>, to: u16, from: u16);
    /// Calls the C function at `addr` (arguments are set up above the call by the core).
    fn call(cx: &mut Asm<'_, Self>, addr: usize) -> Result<(), AsmError>;
    /// Puts the `Value` bits of `r` (boxed by its IR type, jit-ir.md §2) into the general
    /// register `dst`: a `Val` argument of a helper call.
    fn box_to(cx: &mut Asm<'_, Self>, dst: Reg, r: IrRef) -> Result<(), AsmError>;
    /// Rematerializes an otherwise unassigned F64 argument directly into its ABI
    /// register. Used only when no other argument uses a GPR.
    fn remat_f64_arg(_cx: &mut Asm<'_, Self>, _dst: Reg, _arg: IrRef) -> Result<bool, AsmError> {
        Ok(false)
    }
    /// Emits the rounding of the double in FPR `src` to a C `float` in FPR `dst` (an `F32`
    /// argument).
    fn f32_arg(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg);
    /// Emits, right after a call, the conversion of the C result in `RET`/`FPRET` to the IR
    /// result `abi` describes (jit-ir.md §6.3), in the same register. Registers the call
    /// clobbers are free here (the result moves to its own register after this).
    fn c_result(cx: &mut Asm<'_, Self>, abi: crate::ir::RetAbi) -> Result<(), AsmError>;
    /// An unconditional branch to buffer offset `target`.
    fn jump(cx: &mut Asm<'_, Self>, target: usize) -> Result<(), AsmError>;
    /// At `LOOP`: the loop starts at the current position; points the back branch at it.
    fn loop_fixup(cx: &mut Asm<'_, Self>) -> Result<(), AsmError>;
    /// The end of a trace without `LOOP`: leave through exit `exitno` (its snapshot's refs
    /// are allocated).
    fn tail_exit(cx: &mut Asm<'_, Self>, exitno: u32) -> Result<(), AsmError>;
    /// The end of a trace without `LOOP` linked to the trace at `target`
    /// ([`Input::link`]): writes the values of snapshot `snapno`
    /// ([`Asm::snapshot_stores`]) into their frame slots, then branches to `target`.
    fn tail_link(cx: &mut Asm<'_, Self>, snapno: u32, target: u64) -> Result<(), AsmError>;
    /// The end of a trace without `LOOP` whose last helper call ended its root frame's job
    /// ([`Input::job_end`]): branches to the address in `next`, the helper's result. No
    /// snapshot is written: the frame is dead, or already the next job's.
    fn tail_job_end(cx: &mut Asm<'_, Self>, next: IrRef) -> Result<(), AsmError>;
    /// The end of a trace without `LOOP` that recurses up ([`Input::uprec`], jit-ir.md §7.7):
    /// guards the room for another pass from the innermost frame of snapshot `snapno`
    /// (failure exits through it), writes its values and frame headers into memory, moves
    /// BASE to that frame and branches to the trace's own start.
    fn tail_uprec(cx: &mut Asm<'_, Self>, snapno: u32, link: UpRecLink) -> Result<(), AsmError>;
    /// The end of a trace without `LOOP` that returns to its caller ([`Input::downrec`],
    /// jit.md §14.1): pops the returning frame and exits through snapshot `snapno`, or
    /// guards the target trace's room, writes the snapshot and branches to the target.
    fn tail_downrec(cx: &mut Asm<'_, Self>, snapno: u32, link: DownRecLink)
    -> Result<(), AsmError>;
    /// Sets the registers `regs` and the spill slots `slots` to zero (dead roots before a
    /// call that may collect, [`Asm::clear_dead_roots`]).
    fn clear_roots(cx: &mut Asm<'_, Self>, regs: RegSet, slots: &[u16]);
    /// The trace head, executed first: a side trace (`cx.parent`) stores the parent exit's
    /// values into the frame.
    fn head(cx: &mut Asm<'_, Self>) -> Result<(), AsmError>;
    /// True when [`Backend::ins`] prepares the snapshot of guard `r` itself
    /// ([`Asm::snap_prep`] after allocating the operands), e.g. to let an overflow-checked
    /// add overwrite an operand the snapshot still needs and undo it on the exit path.
    fn defers_snapshot(_cx: &Asm<'_, Self>, _r: IrRef) -> bool {
        false
    }
    /// A helper lowered by this backend to register instructions, without ABI clobbers.
    fn inline_call(_ins: IrIns, _calls: &[CallInfo]) -> bool {
        false
    }
    /// True when the backend's deferred cold path for `op` saves and restores its
    /// caller-saved registers, so `setup_regsp` must not poison `Self::SCRATCH` for it.
    fn cold_preserves_scratch(_op: IrOp) -> bool {
        false
    }
    /// Finalizes backend state before assembled code is returned: deferred cold paths,
    /// self-links, and cold-region marks. Called by [`assemble`] after the body.
    fn finish(&mut self, _assembled: &mut Assembled) -> Result<(), AsmError> {
        Ok(())
    }
    /// The preferred free register in a class.
    fn pick_register(allow: RegSet) -> Option<Reg> {
        allow.top()
    }
    /// Estimated cost of materializing a constant, in instructions.
    fn remat_cost(&self, _ir: &IrBuf, _r: IrRef) -> u8 {
        1
    }
    /// Rematerialises an evicted read-only `SLOAD` into `dst`; `Ok(false)` means the
    /// allocator must spill normally.
    fn reload_sload(_cx: &mut Asm<'_, Self>, _dst: Reg, _ins: IrIns) -> Result<bool, AsmError> {
        Ok(false)
    }
    /// True when the backend benefits from pre-interning repeated inline-allocation cursor
    /// and header constants so the register allocator keeps them across allocations.
    const HOIST_ALLOC_CONSTS: bool = false;

    /// Intern backend-only operands before sizing the register allocator's per-ref tables.
    fn prepare_constants(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        if Self::HOIST_ALLOC_CONSTS && cx.input.alloc.is_some() {
            cx.hoisted = Hoisted::collect(
                cx.ir, cx.input.alloc, cx.loopref, core::iter::empty(), |_| false, |_, _| None,
            );
        }
        Ok(())
    }
}

/// Inputs for one detached restore block. The numbered stub still contains its original
/// slow path when this block is assembled; the engine publishes the block before redirecting it.
#[derive(Clone, Copy)]
pub struct FastExit<'a> {
    /// State to restore, after the compiler's fast-exit eligibility checks.
    pub snapshot: &'a ExitSnapshot,
    /// Trace and numbered exit for the slow path and unsinking.
    pub id: crate::trace::ParentExit,
    /// The unpatched numbered stub at its executable address.
    pub stub: &'a [u8],
    /// Address of the exit's writable `u32` countdown.
    pub counter: u64,
    /// Address of word zero of the frame's code (the caller's for a cross-code return).
    pub code_addr: u64,
    /// Address of the GC write-barrier helper.
    pub barrier: u64,
}

/// What the assembler needs besides the IR.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    /// Helper descriptors by call id.
    pub calls: &'a [CallInfo],
    /// The address of word 0 of the loop frame's code (published as `th.pc` before helper
    /// calls that may allocate or raise, and by `CALLG`).
    pub code_addr: u64,
    /// The parent exit of a side trace, with its trace and exit numbers (a head that
    /// materialises the exit's sunk objects names them to `exit::x2_jit_unsink`).
    pub parent: Option<(&'a ExitSnapshot, crate::trace::ParentExit)>,
    /// The entry address of the trace a trace without `LOOP` continues in: its end writes
    /// the last snapshot's values into the frame and branches there instead of exiting.
    pub link: Option<u64>,
    /// With [`Input::link`]: BASE moves to `th.base` (the frame the trace's last helper call
    /// pushed, e.g. `gen_push`) right before the branch, after the last snapshot's values are
    /// written relative to the old BASE (a generator call link).
    pub rebase: bool,
    /// The trace's last helper call ended the job of its root frame (a job-ending tail,
    /// jit.md §15.1) and its last instruction is the guard `NE result 0` on that call's
    /// decline, with the last snapshot: its end writes nothing back and branches to the
    /// result (the next job's trace, or `entry::x2_jit_job_ended`).
    pub job_end: bool,
    /// The up-recursion link of a trace without `LOOP` whose last snapshot is a self-call's
    /// entry (jit-ir.md §7.7): its end enters the trace's own start again one frame up.
    pub uprec: Option<UpRecLink>,
    /// The return link of a trace without `LOOP` (jit.md §14.1): its end continues one
    /// frame down, in a trace or at an instruction without an anchor.
    pub downrec: Option<DownRecLink>,
    /// The runtime's allocation fast path (jit-ir.md §3.6); `None`: allocations always call
    /// their helper.
    pub alloc: Option<AllocFast>,
    /// For a side trace with a head (`parent`): the value-stack room (slots from BASE) and
    /// inlined frames to check first, when it needs more than every way into its parent
    /// guarantees (jit.md §14 "Room"); a failure takes the parent exit through the unsink
    /// handler (`exit::HEAD_ROOM`).
    pub room_check: Option<(u32, u32)>,
    /// Record where each instruction's code starts ([`Assembled::marks`]) for listings
    /// (`--jit-dump=asm`, `--jit-perf`).
    pub marks: bool,
    /// The address of the trace's [`crate::trace::SampleSite`]s, which `PROF` op1 indexes;
    /// 0 when the IR has none.
    pub samples: usize,
    /// When set on a root loop trace on AArch64 (`X2_JIT_VEC`), the loop header bytecode PC
    /// for read-only late vectorization planning.
    pub vector_header: Option<u32>,
}

/// What the inline allocation fast path of `NEWTUPLE`, `NEWLIST`, `NEWOBJ` and `NEWFUNC` needs
/// from the runtime (jit-ir.md §3.6): constants for the runtime's lifetime.
#[derive(Clone, Copy, Debug)]
pub struct AllocFast {
    /// The runtime's heap (its size-class cursors and statistics; it never moves).
    pub heap: *const gc::Heap,
    /// The exact `tuple` type's raw address.
    pub tuple_type: u64,
    /// The exact `list` type's raw address.
    pub list_type: u64,
    /// The exact `dict` type's raw address.
    pub dict_type: u64,
    /// The `function` type's raw address.
    pub function_type: u64,
    /// The interned `'__name__'` (`Value` bits) a new function's `__module__` is read under.
    pub dunder_name: u64,
    /// The next function version's address (a `u32`, `VmThread::function_creation_words`).
    pub function_version: u64,
    /// The function-watcher hook's address (a nullable pointer).
    pub function_watch: u64,
}

/// The extents an up-recursion link guards before it enters the trace again from the new
/// frame (the recording's `Finished` extents).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UpRecLink {
    /// The trace's highest slot extent, in slots from its BASE.
    pub extent: u32,
    /// The most frames the trace pushes, inlined frames included.
    pub frames: u32,
    /// Whether the link checks that room and the recursion depth itself; `false` when the
    /// trace's head already checked at least as much from the same BASE
    /// ([`Input::room_check`]).
    pub check: bool,
    /// A link into a callee's loop polls before materialising any frame: the
    /// target can take a match or loop-end exit before reaching its own latch.
    pub poll: bool,
    /// The entry of the callee's trace, or `None` for the trace's own start.
    pub target: Option<u64>,
}

/// A return link (jit.md §14.1) continues in the caller after popping the returning frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DownRecLink {
    /// The caller's call window: the caller's base is `BASE - 8*k`.
    pub k: u32,
    /// The target trace's highest slot extent, in slots from the caller's base.
    pub extent: u32,
    /// The slots already checked from the returning frame's base.
    pub checked_top: u32,
    /// The entry of the caller's trace; 0: the trace's own start (self down-recursion).
    pub target: u64,
    /// Leave through the final snapshot after the pop; there is no target trace.
    pub exit: bool,
}

impl DownRecLink {
    /// Check only room beyond the returning frame's entry check: popping moves BASE down by `k`.
    fn unchecked_extent(self) -> Option<u32> {
        (self.extent.saturating_sub(self.k) > self.checked_top).then_some(self.extent)
    }
}

/// The result of assembling a trace.
#[derive(Clone, Debug)]
pub struct Assembled {
    /// Buffer offset of the trace's entry.
    pub start: usize,
    /// First byte of the code, including any out-of-line blocks below the entry.
    pub code_start: usize,
    /// Buffer offset of the loop's first instruction (`None` without `LOOP`).
    pub loop_start: Option<usize>,
    /// Buffer offset of a same-frame tail link's patchable poll.
    pub stop_link_poll: Option<usize>,
    /// The runtime snapshot of every exit, by exit number.
    pub snapshots: Vec<ExitSnapshot>,
    /// The stubs that may be reached (`None`: any), for fast exit block generation.
    pub referenced_exits: Option<ExitSet>,
    /// Every heap object the code or the snapshots embed (the trace roots them).
    pub roots: Vec<Value>,
    /// Where the code of each part starts, with [`Input::marks`].
    pub marks: Option<Marks>,
    /// Buffer offset of the first literal after the exit stubs (a constant pool or the far
    /// exit-handler literal), if any: the code from there on is data.
    pub data: Option<usize>,
}

/// Where the parts of a trace's code start (buffer offsets), for listings that annotate the
/// machine code with the IR it came from ([`Input::marks`]).
#[derive(Clone, Debug, Default)]
pub struct Marks {
    /// Buffer offset of the out-of-line cold paths, if any.
    pub alloc_cold: Option<usize>,
    /// The code after the last instruction: the loop's back branch or the tail exit or link,
    /// then the exit handler call (up to the exit stubs).
    pub tail: usize,
    /// The first byte of the code of each instruction that has some, in assembly order (the
    /// last instruction first). An instruction's code runs up to the next start above it; the
    /// code below the first instruction's is the trace head.
    pub ins: Vec<(IrRef, usize)>,
    /// Optional vectorization diagnostic when `X2_JIT_VEC` attempted planning: anchor ref and
    /// outcome.
    pub vector: Option<(IrRef, crate::opt::vector::VectorStatus)>,
}

/// Per-ref data for the spill heuristic.
#[derive(Clone, Copy, Default)]
struct UseInfo {
    weight: u16,
    remat_cost: u8,
    flags: u8,
}

impl UseInfo {
    const CROSSES_CALL: u8 = 1;
    const SNAPSHOT: u8 = 2;
    /// On a loop-carried chain ([`Asm::carried`]).
    const CARRIED: u8 = 4;
}

/// The state of one assembly.
pub struct Asm<'a, B: Backend> {
    /// The trace (registers and spill slots are written into its `prev` fields).
    pub ir: &'a mut IrBuf,
    /// The instruction-set backend.
    pub be: B,
    /// Helper descriptors, code address and parent exit.
    pub input: Input<'a>,
    /// Free registers.
    pub(crate) free: RegSet,
    /// Registers written inside the loop.
    pub(crate) modset: RegSet,
    /// Registers held only for snapshots.
    pub(crate) weak: RegSet,
    /// Registers of loop-carried values.
    pub(crate) phiset: RegSet,
    /// The ref occupying each register.
    pub(crate) occupants: [u16; 64],
    /// Use weights and allocation flags indexed by ref minus `first_ref`.
    uses: Vec<UseInfo>,
    /// The instructions using each ref, ascending, at `use_at[use_start[i]..use_start[i + 1]]`
    /// for the ref at index `i` (as `uses`): where the backward pass next needs it.
    use_at: Vec<u16>,
    use_start: Vec<u32>,
    /// The lowest ref of the trace (its last constant) once constants are prepared: the
    /// origin of the per-ref tables `uses`, `hints` and `last_use`, which cover the refs up
    /// to `orignins` (each assembly sizes them to its trace, not to the whole ref space).
    first_ref: u16,
    /// Original IR positions of unconditional clobbers, in forward order.
    clobbers: Vec<IrRef>,
    /// Runtime boundaries that may invalidate frame-slot rematerialization.
    runtime_calls: Vec<IrRef>,
    /// The left (pre-roll) PHI operand of each PHI register.
    pub(crate) phireg: [IrRef; 64],
    /// First PHI assigned to the stack in IR order, or `orignins` if none.
    first_stack_phi: IrRef,
    /// Register hints by ref minus `first_ref`.
    pub(crate) hints: Vec<Reg>,
    /// The next unused spill slot.
    pub(crate) next_spill: u16,
    /// By ref minus `first_ref`: the last instruction that uses its value, which is where the
    /// backward pass first gave it a register or a spill slot (0: not met yet).
    pub(crate) last_use: Vec<u16>,
    /// Spill slots whose value's definition the pass has gone past, each with its floor: the
    /// lowest instruction at or after which the slot is known to hold nothing live (the
    /// definition, lowered by every clearing before a call since). A value whose last use is
    /// below the floor may take the slot ([`Self::spill_slot`]).
    pub(crate) free_spills: Vec<(u16, u16)>,
    /// Every clearing of a spill slot before a call: the slot and the call's instruction
    /// ([`Self::check_spills`]).
    pub(crate) cleared_spills: Vec<(u16, u16)>,
    /// The spill slots a call found dead and left to the trace's first clearing call (bit
    /// `slot`): no value takes one of them any more, so nothing writes it between that call
    /// and the ones that deferred ([`Self::defer_clears`]).
    deferred_clears: [u64; (MAX_SPILL as usize + 1).div_ceil(64)],
    /// Whether calls still defer: until the pass has assembled [`Self::first_clear`].
    deferring: bool,
    /// The first call outside the loop body that clears dead roots (0 when none): every
    /// other one runs after it.
    first_clear: IrRef,
    /// Slots `1..=staged` reserved for dictionary fields and outgoing stack arguments.
    staged: u16,
    /// Registers allocations must not take (argument registers of a call still to be set).
    pub(crate) excluded: RegSet,
    /// Read-only vectorization plan computed before register allocation, when eligible.
    pub(crate) vector_plan: Option<crate::opt::vector::VectorPlan>,
    /// Outcome of vectorization planning/emission for optional listing diagnostics.
    pub(crate) vector_status: Option<crate::opt::vector::VectorStatus>,
    /// The instruction being assembled.
    pub curins: IrRef,
    /// The first ref past the trace's own instructions.
    pub(crate) orignins: IrRef,
    /// The `LOOP` instruction (`IrRef(0)` without one).
    pub loopref: IrRef,
    /// Refs below this one are loop invariants seen from the current section.
    pub sectref: IrRef,
    /// Operand fusion of loads is allowed from refs above this one.
    pub fuseref: IrRef,
    /// The snapshot in effect (the exit number of guards).
    pub snapno: u32,
    /// The current snapshot covers instructions from this ref on.
    pub(crate) snapref: IrRef,
    /// The current snapshot's refs are not allocated yet.
    pub(crate) snapalloc: bool,
    /// `RENAME`s from this ref on are checked against the current snapshot.
    pub(crate) snaprename: IrRef,
    /// Refs allocated for the current snapshot.
    pub(crate) snaprefs: Vec<IrRef>,
    /// The snapshot of the `LOOP` instruction.
    pub(crate) loopsnapno: u32,
    /// Position of the loop's first instruction.
    pub(crate) mcloop: Option<usize>,
    /// Position where each snapshot's code starts (by snapshot number).
    pub(crate) snappos: Vec<usize>,
    /// What [`Assembled::marks`] reports, with [`Input::marks`].
    pub(crate) marks: Option<Marks>,
    /// What [`Assembled::data`] reports.
    pub(crate) data: Option<usize>,
    /// Backend-only constant operands for stores and inline allocations.
    hoisted: Hoisted,
    /// The `flt` refs that may hold a NaN payload ([`Self::boxes_payload`]).
    nan: crate::ir::nan::Payloads,
    /// Debug builds: the `flt` refs the instruction being assembled boxed with a NaN check.
    nan_boxed: Vec<IrRef>,
}

impl<B: Backend> Asm<'_, B> {
    /// Pre-interned `KPTR` ref for an inline-allocation cursor, if hoisted.
    #[inline]
    pub(crate) fn alloc_cursor_ref(&self, cursor: u64) -> Option<IrRef> {
        let i = self.hoisted.cursors.binary_search_by_key(&cursor, |&(addr, _)| addr).ok()?;
        Some(self.hoisted.cursors[i].1)
    }

    /// Pre-interned ref with these exact machine bits, if hoisted.
    #[inline]
    pub(crate) fn alloc_word_ref(&self, word: u64) -> Option<IrRef> {
        let i = self.hoisted.words.binary_search_by_key(&word, |&(bits, _)| bits).ok()?;
        Some(self.hoisted.words[i].1)
    }

    /// Whether boxing the `flt` `r` must canonicalize a NaN: `r` may hold a NaN payload
    /// (jit-ir.md §2). Every backend site that turns a `flt` into a `Value` asks; debug builds
    /// note the answer for [`Self::check_flt_boxing`].
    pub(crate) fn boxes_payload(&mut self, r: IrRef) -> bool {
        let may = self.nan.may(r);
        if may && cfg!(debug_assertions) {
            self.nan_boxed.push(r);
        }
        may
    }

    /// Whether the `flt` `r` may hold a NaN payload (a query that boxes nothing).
    pub(crate) fn nan_payload(&self, r: IrRef) -> bool {
        self.nan.may(r)
    }

    /// Debug check that the instruction `r` just assembled canonicalized every `flt` it boxes
    /// that may hold a NaN payload: each `Canonical` use ([`crate::ir::nan::uses`]), and for
    /// `CALLG` each value of the snapshot it writes back, asked [`Self::boxes_payload`].
    fn check_flt_boxing(&self, r: IrRef) {
        let mut missing = None;
        let mut expect = |v: IrRef| {
            if self.nan.may(v) && !self.nan_boxed.contains(&v) {
                missing.get_or_insert(v);
            }
        };
        let classified = crate::ir::nan::uses(
            self.ir,
            r,
            Some(self.input.calls),
            &mut |v, kind| {
                if kind == crate::ir::nan::FltUse::Canonical {
                    expect(v);
                }
            },
            &mut |_| {},
        );
        if self.ir.op(r) == IrOp::CALLG
            && let Some(snapno) = self.ir.snapshot_at(r)
            && let Ok(stores) = self.snapshot_stores(snapno)
        {
            for (_, v) in stores {
                expect(v);
            }
        }
        if let Err(error) = classified {
            panic!("{:04}: {error}\n{}", r.ins_number(), crate::ir::dump::dump(self.ir));
        }
        if let Some(v) = missing {
            panic!(
                "{:04}: boxes the flt {:04} without a NaN check\n{}",
                r.ins_number(),
                v.ins_number(),
                crate::ir::dump::dump(self.ir)
            );
        }
    }

    /// True when nothing between `load` and the instruction being assembled may write the
    /// memory it reads (LuaJIT `noconflict`): no store, call, allocation or interpreter
    /// step, within [`FUSE_WINDOW`] instructions. A fused load then reads the same value.
    pub(crate) fn no_conflict(&self, load: IrRef) -> bool {
        if self.curins.0.saturating_sub(load.0) > FUSE_WINDOW {
            return false;
        }
        (load.0 + 1..self.curins.0).all(|at| {
            let op = self.ir.op(IrRef(at));
            !op.info().side_effect() && !op.is_call_point()
        })
    }
}

/// Instructions scanned between a load and its fused use for memory conflicts.
const FUSE_WINDOW: u16 = 64;

/// True when `ins` must be assembled even if nothing uses its result.
const fn side_effect(op: IrOp, t: IrType) -> bool {
    t.is_guard() || op.info().side_effect() || matches!(op, IrOp::LOOP | IrOp::PHI)
}

/// The spill slots a trace keeps free of deferred clears ([`Asm::defer_clears`]): a deferred
/// slot is not recycled, so a trace this close to [`MAX_SPILL`] clears before each call
/// instead.
const DEFER_ROOM: u16 = 128;

/// True when `X2_JIT_NOCLEAR` turns off clearing dead roots before collecting calls (a
/// triage knob, read once).
fn no_clear() -> bool {
    static NO_CLEAR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NO_CLEAR.get_or_init(|| {
        std::env::var_os("X2_JIT_NOCLEAR").is_some_and(|value| !value.is_empty() && value != "0")
    })
}

/// `count` copies of the payload word `word` from byte `offset` of a new object; a
/// `relative` word (count 1) is added to the object's address first.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PayloadRun {
    /// Byte offset of the first word.
    pub(crate) offset: u32,
    /// How many words.
    pub(crate) count: u16,
    /// The word.
    pub(crate) word: u64,
    /// Whether the word is an offset from the object's address (a list's inline items).
    pub(crate) relative: bool,
}

impl PayloadRun {
    /// No words.
    const EMPTY: Self = Self::words(0, 0, 0);

    /// `count` copies of `word` from byte `offset`.
    const fn words(offset: usize, count: u16, word: u64) -> Self {
        Self {
            offset: offset as u32,
            count,
            word,
            relative: false,
        }
    }
}

/// Space for either constructor's fixed words and one trailing item run.
const JS_DICT_WORDS: usize =
    (objects::dict::Dict::INLINE_VALUES_OFFSET - abi::GcHeader::SIZE) / size_of::<u64>();
const PAYLOAD_RUNS: usize = {
    let list_or_dict = if JS_DICT_WORDS > objects::list::LIST_WORDS { JS_DICT_WORDS } else { objects::list::LIST_WORDS };
    let typed = vm::js_runtime::buffers::INLINE_TYPED_ARRAY_WORDS;
    if typed > list_or_dict + 1 { typed } else { list_or_dict + 1 }
};

fn laid_out_words(payload: &mut [PayloadRun], words: &[u64], relative: impl Fn(usize) -> bool) -> usize {
    let mut runs = 0;
    for (index, &word) in words.iter().enumerate() {
        let relative = relative(index);
        if runs != 0 && !relative && !payload[runs - 1].relative && payload[runs - 1].word == word {
            payload[runs - 1].count += 1;
        } else {
            payload[runs] = PayloadRun {
                relative,
                ..PayloadRun::words(abi::GcHeader::SIZE + 8 * index, 1, word)
            };
            runs += 1;
        }
    }
    runs
}

/// The constants of an object allocated inline from a size-class grant
/// (jit-ir.md §3.6).
pub(crate) struct InlineAlloc {
    /// The size class's cursor.
    pub(crate) cursor: u64,
    /// The slot size.
    pub(crate) bytes: u64,
    /// The two header words (including `aux`, the compact dict's backing capacity).
    pub(crate) header: [u64; 2],
    /// Whether a sparse allocation also sets the release bit.
    pub(crate) release: bool,
    /// The payload words after the header, every word the constructor writes (runs with
    /// `count` 0 are unused).
    pub(crate) payload: [PayloadRun; PAYLOAD_RUNS],
}

/// Calls `f` with each operand instruction `r` needs in a register: its ref operands, and
/// through an address it folds into its access (`AREF`, `FREF`, `IREF`, which the backends
/// fuse rather than compute) that address's operands, which the access reads where it is.
/// Nothing for an instruction sinking removed.
fn each_use(
    ir: &IrBuf,
    r: IrRef,
    sink: bool,
    plan: Option<&crate::opt::vector::VectorPlan>,
    f: &mut impl FnMut(IrRef),
) {
    fn operands(ir: &IrBuf, r: IrRef, depth: u8, f: &mut impl FnMut(IrRef)) {
        let ins = ir.ins(r);
        let info = ins.op().info();
        for (mode, arg) in [(info.op1, ins.ref1()), (info.op2, ins.ref2())] {
            if mode != crate::ir::Operand::Ref {
                continue;
            }
            f(arg);
            if depth > 0 && !arg.is_const() && matches!(ir.op(arg), IrOp::AREF | IrOp::FREF | IrOp::IREF) {
                operands(ir, arg, depth - 1, f);
            }
        }
    }
    let ins = ir.ins(r);
    if !(sink && matches!(ins.r(), RID_SINK | RID_SUNK)) {
        operands(ir, r, 2, f);
        if let Some(plan) = plan {
            plan.extra_uses(r, f);
        }
    }
}

/// Count the initial slots guaranteed to be stored before the allocation could be
/// observed, escape, or exit. Inspect final optimized IR, not the recorder's recipe:
/// DSE or store deferral may have removed one of the original stores. The collector
/// only runs at mutator safepoints, not between these straight-line machine stores.
fn initialized_item_prefix(ir: &IrBuf, object: IrRef, count: u16) -> u16 {
    use crate::ir::Field;
    use crate::ir::sunk::{SunkTarget, store_target};

    let (base_op, field) = match ir.op(object) {
        IrOp::NEWTUPLE => (IrOp::FREF, Field::TupleItem0),
        IrOp::NEWLIST => (IrOp::FLOAD, Field::ListItems),
        IrOp::NEWCOMPACTDICT => (IrOp::FREF, Field::DictInlineValues),
        _ => unreachable!(),
    };
    let mut prefix = 0;
    for at in object.0 + 1..ir.nins().0 {
        if prefix == count {
            break;
        }
        let ins = ir.ins(IrRef(at));
        if ins.t.is_guard() {
            break;
        }
        match ins.op() {
            IrOp::NOP | IrOp::AREF => {}
            op if op == base_op && ins.ref1() == object && ins.op2 == field as u16 => {}
            IrOp::ASTORE if !(ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK)) => {
                let Some((owner, target)) = store_target(ir, ins) else { break };
                let index = match target {
                    SunkTarget::Item(i) => i,
                    SunkTarget::DictInline(i) => i64::from(i),
                    _ => break,
                };
                if owner != object || index != i64::from(prefix) {
                    break;
                }
                prefix += 1;
            }
            _ => break,
        }
    }
    prefix
}

#[test]
fn sequence_prefill_only_skips_stores_before_a_safepoint_that_survive_sinking() {
    use crate::ir::Field;

    for (op, ty, base_op, field) in [
        (IrOp::NEWTUPLE, IrType::TUPLE, IrOp::FREF, Field::TupleItem0),
        (IrOp::NEWLIST, IrType::LIST, IrOp::FLOAD, Field::ListItems),
    ] {
        let mut ir = IrBuf::new(1, 0, 0, 0);
        let object = ir.emit(op, ty.guarded(), 3, 0).expect("room");
        let base = ir.emit(base_op, IrType::PTR, object.0, field as u16).expect("room");
        let store = |ir: &mut IrBuf, i| {
            let k = ir.ki64(i).expect("room");
            let at = ir.emit(IrOp::AREF, IrType::PTR, base.0, k.0).expect("room");
            ir.emit(IrOp::ASTORE, IrType::NIL, at.0, IrRef::TRUE.0).expect("room")
        };
        store(&mut ir, 0);
        let deferred = store(&mut ir, 1);
        ir.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0).expect("room");
        store(&mut ir, 2);
        assert_eq!(initialized_item_prefix(&ir, object, 3), 2);
        ir.sink_tags = true;
        for r in ir.inst_refs() {
            ir.ins_mut(r).expect("ins").set_regsp(if r == deferred { RID_SUNK } else { RID_NONE }, 0);
        }
        assert_eq!(initialized_item_prefix(&ir, object, 3), 1);
    }
}

/// Count the initial inline slots of a `NEWOBJ` guaranteed to be overwritten by straight-line
/// `ISTORE`s before any guard, safepoint, escape, or load of `object`. The collector only
/// runs at safepoints, so the inline fast path can skip pre-filling those slots with `None`
/// while the slow refill helper still receives the full `bound` count.
fn initialized_obj_prefix(ir: &IrBuf, object: IrRef, bound: u16) -> u16 {
    if bound == 0 || bound > 64 {
        return 0;
    }
    let mut written: u64 = 0;
    let target_mask = if bound == 64 {
        u64::MAX
    } else {
        (1_u64 << bound) - 1
    };
    for at in object.0 + 1..ir.nins().0 {
        let ins = ir.ins(IrRef(at));
        let op = ins.op();
        if ins.t.is_guard()
            || op.may_collect()
            || op.is_call_point()
            || matches!(op, IrOp::LOOP | IrOp::POLL | IrOp::LREV)
        {
            break;
        }
        match op {
            IrOp::ISTORE
                if !(ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK))
                    && ir.op(ins.ref1()) == IrOp::IREF =>
            {
                let iref = ir.ins(ins.ref1());
                if iref.ref1() == object && iref.op2 < bound {
                    written |= 1_u64 << iref.op2;
                    if written == target_mask {
                        break;
                    }
                    continue;
                }
                if ins.ref2() == object
                    || (ir.op(ins.ref2()) == IrOp::BOX && ir.ins(ins.ref2()).ref1() == object)
                {
                    break;
                }
            }
            op if op.is_memory_store() => {
                if ins.ref2() == object
                    || (ir.op(ins.ref2()) == IrOp::BOX && ir.ins(ins.ref2()).ref1() == object)
                {
                    break;
                }
            }
            IrOp::ILOAD if ir.op(ins.ref1()) == IrOp::IREF && ir.ins(ins.ref1()).ref1() == object => {
                break;
            }
            IrOp::FLOAD if ins.ref1() == object => break,
            IrOp::XLOAD => break,
            _ => {}
        }
    }
    (!written).trailing_zeros().min(u32::from(bound)) as u16
}

/// Both BigInt payload words are written before anything can observe the object.
fn initializes_bigint_payload(ir: &IrBuf, object: IrRef) -> bool {
    use crate::ir::{Field, OpClass};

    let mut written = 0;
    for at in object.0 + 1..ir.nins().0 {
        let ins = ir.ins(IrRef(at));
        let op = ins.op();
        if ins.t.is_guard() || op.is_call_point() {
            break;
        }
        match op {
            IrOp::NOP => {}
            IrOp::FREF if ins.ref1() == object
                && matches!(Field::from_u16(ins.op2), Some(Field::IntLow | Field::IntHigh)) => {}
            IrOp::FSTORE if !(ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK)) => {
                let field = ir.ins(ins.ref1());
                if field.op() != IrOp::FREF || field.ref1() != object {
                    break;
                }
                written |= match Field::from_u16(field.op2) {
                    Some(Field::IntLow) => 1,
                    Some(Field::IntHigh) => 2,
                    _ => break,
                };
                if written == 3 {
                    return true;
                }
            }
            op if op.info().class == OpClass::Pure => {}
            _ => break,
        }
    }
    false
}

/// All payload words are written before the first escape, guard or collection point.
fn initializes_str_join(ir: &IrBuf, alloc: IrRef, words: u16, variable: bool) -> bool {
    let mut pending = (1_u16 << words) - 1;
    if variable {
        pending |= 0x60; // The length and state follow the five possible payload bits.
    }
    for r in (alloc.0 + 1..ir.nins().0).map(IrRef) {
        let ins = ir.ins(r);
        match ins.op() {
            IrOp::FSTORE => {
                let addr = ir.ins(ins.ref1());
                if addr.op() != IrOp::FREF || addr.ref1() != alloc
                    || (ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK))
                {
                    return false;
                }
                let word = match crate::ir::Field::from_u16(addr.op2) {
                    Some(crate::ir::Field::StrLength) if variable => 5,
                    Some(crate::ir::Field::StrState) if variable => 6,
                    Some(field) => {
                        let Some(word) = field.str_join_word() else { return false };
                        word
                    }
                    None => return false,
                };
                pending &= !(1 << word);
                if pending == 0 { return true; }
            }
            IrOp::FREF => {}
            _ => return false,
        }
    }
    false
}

/// The inline plan of `ins` (jit-ir.md §3.6) when the runtime's allocation data `alloc` is
/// known and the object fits a small size class: a `NEWTUPLE` of 1 or more items (length,
/// `None` items), a `NEWCOMPACTDICT` with a prepared literal template and inline values,
/// a `NEWLIST` of at most `INLINE_MAX` items (the struct `list::fresh_layout`
/// describes, inline `None` items), or a `NEWOBJ` of an `Instance`-family class without a
/// finalizer (the header's inline counts, `None` in the bound slots, `UNBOUND` trailing
/// fields, as `alloc_object` makes it). `NEWBIGINT`, `NEWTYPED` and `NEWSTRJOIN` use the unreleased cursor.
/// `None`: the helper only.
/// A tuple, list or compact dict skips `None` fills only for the contiguous prefix
/// definitely initialized before any observation; the refill helper still constructs
/// the whole object before returning.
///
/// A class's finalizer flag can only appear with a namespace change, which bumps the
/// `type.version` the recorder guards before every `NEWOBJ` (`record::calls::class_call`).
pub(crate) fn inline_alloc_plan(
    alloc: Option<AllocFast>,
    ir: &IrBuf,
    r: IrRef,
) -> Option<InlineAlloc> {
    let alloc = alloc?;
    let ins = ir.ins(r);
    if alloc.heap.is_null() {
        return None;
    }
    let none = abi::Value::NONE.to_bits();
    let mut payload = [PayloadRun::EMPTY; PAYLOAD_RUNS];
    let (kind, ty, size, aux) = match ins.op() {
        IrOp::NEWTUPLE if ins.op1 != 0 => {
            let count = ins.op1;
            let items = size_of::<objects::tuple::Tuple>();
            payload[0] = PayloadRun::words(abi::GcHeader::SIZE, 1, u64::from(count));
            let prefix = initialized_item_prefix(ir, r, count);
            payload[1] = PayloadRun::words(items + 8 * usize::from(prefix), count - prefix, none);
            let size = items + 8 * usize::from(count);
            (abi::ObjKind::Tuple, alloc.tuple_type, size, 0)
        }
        IrOp::NEWLIST => {
            let count = ins.op1;
            let fresh = objects::list::fresh_layout(usize::from(count))?;
            let runs = laid_out_words(&mut payload, &fresh.words, |index| fresh.items_word == Some(index));
            let prefix = initialized_item_prefix(ir, r, count);
            payload[runs] = PayloadRun::words(
                fresh.items_offset + 8 * usize::from(prefix), count - prefix, none,
            );
            (abi::ObjKind::List, alloc.list_type, fresh.size, 0)
        }
        IrOp::NEWCOMPACTDICT => {
            use objects::dict::{self, Dict, FrozenDict};

            let template = Value::from_bits(ir.const_bits(ins.ref1())?);
            let plan = dict::prepared_literal_plan(objects::Gc::<FrozenDict>::downcast(template)?)?;
            let count = ins.op2;
            if usize::from(count) != plan.count {
                return None;
            }
            // Compact headers contain only the common flags/version word and the
            // traced template. The values follow directly; no self pointer to install.
            const _: () = assert!(Dict::MODE_OFFSET == abi::GcHeader::SIZE
                && Dict::LITERAL_OWNER_OFFSET == Dict::MODE_OFFSET + 8 && JS_DICT_WORDS == 2);
            let flags = u64::from(plan.mode)
                | (u64::from(plan.shape) << (8 * (Dict::SHAPE_OFFSET - Dict::MODE_OFFSET)));
            payload[0] = PayloadRun::words(Dict::MODE_OFFSET, 1, flags);
            payload[1] = PayloadRun::words(Dict::LITERAL_OWNER_OFFSET, 1, plan.template.to_bits());
            let prefix = initialized_item_prefix(ir, r, count);
            payload[JS_DICT_WORDS] = PayloadRun::words(
                Dict::INLINE_VALUES_OFFSET + 8 * usize::from(prefix),
                count - prefix,
                none,
            );
            (abi::ObjKind::Dict, alloc.dict_type, plan.bytes, u32::try_from(plan.capacity).ok()?)
        }
        IrOp::NEWCELL if ir.op(ins.ref1()) == IrOp::KOBJ => {
            use crate::ir::Field;
            // A KEEP initializer normally follows immediately. Skip the empty word
            // only when that store executes before any guard, escape or GC point.
            let initialized = r.0.checked_add(2).and_then(|at| ir.get(IrRef(at))).is_some_and(|store| {
                let field = ir.ins(IrRef(r.0 + 1));
                field.op() == IrOp::FREF && field.ref1() == r && field.op2 == Field::CellContents as u16
                    && store.op() == IrOp::FSTORE && store.op1 == r.0 + 1
                    && !(ir.sink_tags && matches!(store.r(), RID_SINK | RID_SUNK))
            });
            if !initialized {
                payload[0] = PayloadRun::words(Field::CellContents.offset() as usize, 1, Value::UNBOUND.to_bits());
            }
            (abi::ObjKind::Cell, ir.payload(ins.ref1()), size_of::<vm::cell::ClosureCell>(), 0)
        }
        // A heap integer holding 0 inline (`aux` 0), as `int::Output::word` makes it; the
        // payload stores follow.
        IrOp::NEWBIGINT if ir.op(ins.ref1()) == IrOp::KOBJ => {
            if !initializes_bigint_payload(ir, r) {
                payload[0] = PayloadRun::words(objects::int::INLINE_PAYLOAD_OFFSET, 2, 0);
            }
            (abi::ObjKind::BigInt, ir.payload(ins.ref1()), objects::int::INLINE_SIZE, 0)
        }
        IrOp::NEWSTRJOIN if ir.op(ins.ref1()) == IrOp::KOBJ => {
            use objects::string::{self, Str};
            let class = objects::Gc::<objects::Type>::downcast(Value::from_bits(ir.const_bits(ins.ref1())?))?;
            if class.layout().kind != Some(abi::ObjKind::Str) || class.has_flags(objects::TypeFlags::HAS_FINALIZER)
                || !class.has_flags(objects::TypeFlags::IMMUTABLE)
                || objects::instance::trailing_fields(class.layout()) != 0
            {
                return None;
            }
            let (size, state, words) = string::inline_join_layout(ins.op2)?;
            payload[0] = PayloadRun::words(Str::HASH_OFFSET, 1, u64::MAX);
            let variable = string::inline_join_variable(ins.op2);
            let fills = initializes_str_join(ir, r, words, variable);
            // The state store initializes only its low 32 bits; the adjacent UTF-16
            // layout word must still be zero even when the recorder fills the payload.
            if !variable || !fills {
                payload[1] = PayloadRun::words(Str::LENGTH_OFFSET, 1, u64::from(ins.op2 & 0xFF));
                payload[2] = PayloadRun::words(Str::STATE_OFFSET, 1, state);
            } else {
                payload[1] = PayloadRun::words(Str::STATE_OFFSET, 1, 0);
            }
            if !fills {
                payload[3] = PayloadRun::words(Str::DATA_OFFSET, words, 0);
            }
            (abi::ObjKind::Str, ir.payload(ins.ref1()), size, 0)
        }

        IrOp::NEWTYPED if ir.op(ins.ref1()) == IrOp::KOBJ => {
            let address = ir.payload(ins.ref1());
            let header = core::ptr::NonNull::new(core::ptr::with_exposed_provenance_mut::<abi::GcHeader>(address as usize))?;
            // SAFETY: the recorder supplies the live native class, rooted with the trace.
            let class = unsafe { objects::Gc::<objects::Type>::from_header(header) };
            if class.layout().kind != Some(abi::ObjKind::Native) || class.has_flags(objects::TypeFlags::HAS_FINALIZER)
                || objects::instance::trailing_fields(class.layout()) != 0
            {
                return None;
            }
            let layout = vm::js_runtime::buffers::inline_typed_array_layout(ins.op2)?;
            laid_out_words(&mut payload, &layout.words, |index| index == layout.cell || index == layout.data);
            (abi::ObjKind::Native, address, abi::GcHeader::SIZE + size_of_val(&layout.words), 0)
        }
        IrOp::NEWOBJ if ir.op(ins.ref1()) == IrOp::KOBJ => {
            let address = ir.payload(ins.ref1());
            let header = core::ptr::NonNull::new(core::ptr::with_exposed_provenance_mut::<
                abi::GcHeader,
            >(address as usize))?;
            // SAFETY: a `NEWOBJ`'s class constant is a live type object, kept alive by the
            // trace's constants; assembly runs on the mutator thread, so nothing changes it.
            let class = unsafe { objects::Gc::<objects::Type>::from_header(header) };
            if class.layout().kind != Some(abi::ObjKind::Instance)
                || class.has_flags(objects::TypeFlags::HAS_FINALIZER)
            {
                return None;
            }
            let layout = objects::instance::fresh_layout(class)?;
            let bound = ins.op2;
            if usize::from(bound) > layout.capacity {
                return None;
            }
            let prefix = initialized_obj_prefix(ir, r, bound);
            payload[0] = PayloadRun::words(
                abi::GcHeader::SIZE + 8 * usize::from(prefix),
                bound - prefix,
                none,
            );
            payload[1] = PayloadRun::words(
                layout.fields_offset,
                u16::try_from(layout.fields).ok()?,
                abi::Value::UNBOUND.to_bits(),
            );
            let aux = layout.aux(u32::from(bound));
            (abi::ObjKind::Instance, address, layout.size, aux)
        }
        _ => return None,
    };
    let class = gc::SizeClass::for_size(size)?;
    // SAFETY: the runtime's heap, which lives as long as the runtime and never moves
    // (`AllocFast`); only its cursor address and kind table are read.
    let heap = unsafe { &*alloc.heap };
    let mut header = gc::Heap::header_words(
        core::ptr::with_exposed_provenance_mut::<abi::OpaqueType>(ty as usize),
        kind,
        class.layout(),
    );
    header[1] |= u64::from(aux) << (8 * (abi::GcHeader::AUX_OFFSET - 8));
    if ins.op() == IrOp::NEWSTRJOIN {
        header[1] |= u64::from(abi::GcFlags::NO_FIELDS.bits()) << (8 * (abi::GcHeader::GC_OFFSET - 8));
    }

    // Inline integers, strings and privately backed views own nothing outside the heap.
    // Exact builtin `str` joins (`NEWSTRJOIN` with `BuiltinType::Str`) also have zero GC
    // pointers, so small classes allocate directly from `Space::Noscan`.
    let (cursor, release) = if ins.op() == IrOp::NEWSTRJOIN
        && class.is_green_tea()
        && ir.const_bits(ins.ref1()).and_then(|bits| {
            objects::Gc::<objects::Type>::downcast(Value::from_bits(bits))
        }).is_some_and(|c| c.builtin.get() == Some(objects::BuiltinType::Str))
    {
        (heap.noscan_cursor_addr(class), false)
    } else if matches!(ins.op(), IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN) {
        (heap.unreleased_cursor_addr(class), false)
    } else {
        (heap.cursor_addr(class, kind), heap.needs_release(kind))
    };
    Some(InlineAlloc {
        cursor: cursor.addr() as u64,
        bytes: class.bytes() as u64,
        header,
        release,
        payload,
    })
}

/// One object of an inline `NEWFUNC` taken from its size class's contiguous grant.
#[derive(Clone, Copy)]
pub(crate) struct Bump {
    /// The size class's cursor.
    pub(crate) cursor: u64,
    /// The slot size.
    pub(crate) bytes: u64,
    /// The two header words.
    pub(crate) header: [u64; 2],
    /// Whether a sparse slot also sets the release bit.
    pub(crate) release: bool,
}

impl Bump {
    /// The grant for objects of `kind` and type `ty` of `size` bytes.
    fn new(heap: &gc::Heap, ty: u64, kind: abi::ObjKind, size: usize) -> Option<Self> {
        let class = gc::SizeClass::for_size(size)?;
        let ty = core::ptr::with_exposed_provenance_mut::<abi::OpaqueType>(ty as usize);
        // The function helpers refill the function space's cursor (`vm::function::new`).
        let cursor = if kind == abi::ObjKind::Function {
            heap.function_cursor_addr(class)
        } else {
            heap.cursor_addr(class, kind)
        };
        Some(Self {
            cursor: cursor.addr() as u64,
            bytes: class.bytes() as u64,
            header: gc::Heap::header_words(ty, kind, class.layout()),
            release: heap.needs_release(kind),
        })
    }
}

/// The `__module__` of a function made inline: `globals['__name__']` read as
/// `vm::function::try_new` reads it, at an entry found while the globals had keys version
/// `version` (a different version takes the helper).
#[derive(Clone, Copy)]
pub(crate) struct ModuleRead {
    /// The globals dict's address.
    pub(crate) dict: u64,
    /// Its keys version.
    pub(crate) version: u32,
    /// The entry value's address; `None` without `__name__`, which leaves `None`.
    pub(crate) slot: Option<u64>,
}

/// A `NEWFUNC` built inline on arm64 (jit-ir.md §3.6): the function from a literal image of
/// what `vm::function::try_new` writes and its closure tuple from the contiguous grants of
/// their size classes, then the version, closure and module stored over the image. Anything
/// `try_new` declines or this plan does not cover at run time (a function watcher, an
/// exhausted version counter, changed globals keys, a sparse or exhausted grant) calls the
/// `new_function` helper with the same arguments instead.
pub(crate) struct InlineFunc {
    /// The function's allocation.
    pub(crate) function: Bump,
    /// The function's words after its header (`vm::function::image`).
    pub(crate) image: Vec<u64>,
    /// The closure tuple's allocation; `None` without captures.
    pub(crate) tuple: Option<Bump>,
    /// The captures: the window's first `cells` values.
    pub(crate) cells: usize,
    /// The one window value is the closure tuple itself (`vm::code::CLOSURE_SPEC`), stored
    /// as it is: no tuple is made.
    pub(crate) shared: bool,
    /// Where the module comes from; `None` for a compact function, which stores none.
    pub(crate) module: Option<ModuleRead>,
    /// The next function version's address.
    pub(crate) version: u64,
    /// The function-watcher hook's address.
    pub(crate) watch: u64,
    /// `new_function`'s arguments after the thread: code, spec and parent, then the window.
    pub(crate) args: [IrRef; 5],
    /// The constant function whose namespaces the image holds: the parent, or the witness.
    pub(crate) origin: IrRef,
    /// With a parent that is not a constant, the boxed globals and builtins of the witness
    /// (the second window word) the parent must hold; the guard exits otherwise.
    pub(crate) witness: Option<[u64; 2]>,
}

/// The inline plan of the `NEWFUNC` at `r` when the runtime's allocation data `alloc` is
/// known and the function is a closure of at most two captures without optional inputs
/// (defaults, annotations) or a docstring, made by a constant parent whose globals, unless
/// the function is compact (`vm::function::is_compact`: no `__module__` word), are an exact
/// dict with a cacheable keys version and `__name__`, if any, in an embedded table.
/// A guarded `NEWFUNC` of fewer than two captures takes any parent when the recorder left a
/// constant function in the second window word (`record::access::make_function`): the
/// machine code checks that the parent shares that witness's globals and builtins.
/// `None`: the helper only.
pub(crate) fn inline_func_plan(alloc: Option<AllocFast>, ir: &IrBuf, r: IrRef) -> Option<InlineFunc> {
    use objects::dict::{self, Dict};
    use objects::{Gc, string::Str, tuple::Tuple};
    use vm::function::Function;

    let alloc = alloc?;
    let ins = ir.ins(r);
    if alloc.heap.is_null() || alloc.function_type == 0 || ins.op() != IrOp::NEWFUNC {
        return None;
    }
    let args = crate::ir::sunk::format_args(ir, ins.ref1())?;
    let [code, spec, parent, _, w1] = args;
    let code = Gc::<vm::code::Code>::downcast(Value::from_bits(ir.const_bits(code)?))?;
    let spec = ir.const_raw(spec)?.cast_signed();
    let shared = spec == vm::code::CLOSURE_SPEC;
    let cells = if shared {
        1
    } else {
        let spec = vm::code::function_spec(Value::int(spec)?);
        if !spec.inputs.is_empty() || spec.cells > 2 {
            return None;
        }
        spec.cells as usize
    };
    let origin = if ir.op(parent) == IrOp::KOBJ {
        parent
    } else if cells < 2 && ins.t.is_guard() && ir.ty(parent).base() == IrType::FUNC && ir.op(w1) == IrOp::KOBJ {
        w1
    } else {
        return None;
    };
    let function = Gc::<Function>::exact(Value::from_bits(ir.const_bits(origin)?))?;
    let (globals, builtins) = (function.globals(), function.builtins());
    let witness = (origin != parent).then(|| [globals.to_bits(), builtins.to_bits()]);
    let image = vm::function::image(code, globals, builtins)?;
    let module = if vm::function::is_compact(&code) {
        None
    } else {
        let names = Gc::<Dict>::exact(globals)?;
        let version = names.keys_version.get();
        if version == 0 || version == u32::MAX {
            return None;
        }
        let key = Gc::<Str>::exact(Value::from_bits(alloc.dunder_name))?;
        let slot = match dict::str_entry_index(names, key) {
            Some(index) => Some(dict::embedded_value_slot(names, index)?.addr() as u64),
            None => None,
        };
        Some(ModuleRead { dict: names.as_ptr().addr() as u64, version, slot })
    };
    // SAFETY: the runtime's heap, which lives as long as the runtime and never moves
    // (`AllocFast`); only its cursor addresses are read.
    let heap = unsafe { &*alloc.heap };
    let function = Bump::new(heap, alloc.function_type, abi::ObjKind::Function, 8 * (2 + image.len()))?;
    let tuple = if cells == 0 || shared {
        None
    } else {
        let size = size_of::<Tuple>() + 8 * cells;
        Some(Bump::new(heap, alloc.tuple_type, abi::ObjKind::Tuple, size)?)
    };
    Some(InlineFunc {
        function,
        image,
        tuple,
        cells,
        shared,
        module,
        version: alloc.function_version,
        watch: alloc.function_watch,
        args,
        origin,
        witness,
    })
}

/// Sorted fast-path operands. `KI64` is the exact machine word; any object it
/// contains is rooted independently by an original IR constant or the runtime.
#[derive(Default)]
struct Hoisted {
    cursors: Vec<(u64, IrRef)>,
    words: Vec<(u64, IrRef)>,
}

impl Hoisted {
    /// A second static use, or an expensive use in a rolled loop, amortizes the
    /// register. In a fused constructor image only the cursor is used.
    fn collect(
        ir: &mut IrBuf,
        alloc: Option<AllocFast>,
        loopref: IrRef,
        images: impl Iterator<Item = (IrRef, IrRef)>,
        costly: impl Fn(u64) -> bool,
        boxed_store: impl Fn(&IrBuf, IrIns) -> Option<u64>,
    ) -> Self {
        let mut images = images.peekable();
        let mut cursors = BTreeMap::new();
        let mut words = BTreeMap::new();
        let note = |uses: &mut BTreeMap<u64, bool>, bits, repeated| {
            uses.entry(bits).and_modify(|again| *again = true).or_insert(repeated);
        };
        for r in ir.inst_refs() {
            while images.next_if(|&(_, end)| end < r).is_some() {}
            let image = images.peek().is_some_and(|&(start, _)| start <= r);
            let ins = ir.ins(r);
            if ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK) {
                continue;
            }
            let in_loop = loopref.0 != 0 && r > loopref;
            if ins.op().is_memory_store() {
                if !image && let Some(bits) = boxed_store(ir, ins) {
                    note(&mut words, bits, in_loop);
                }
            } else if ins.op() == IrOp::NEWFUNC && let Some(plan) = inline_func_plan(alloc, ir, r) {
                let bumps = [Some(plan.function), plan.tuple];
                for bump in bumps.iter().flatten() {
                    note(&mut cursors, bump.cursor, in_loop && costly(bump.cursor));
                }
                let module = plan.module.map_or([0; 2], |module| [module.dict, module.slot.unwrap_or(0)]);
                let headers = plan.tuple.map_or([0; 2], |tuple| tuple.header);
                for word in [plan.watch, plan.version].into_iter().chain(module).chain(headers) {
                    if word != 0 && costly(word) {
                        note(&mut words, word, in_loop);
                    }
                }
            } else if ins.op().is_sinkable() && let Some(plan) = inline_alloc_plan(alloc, ir, r) {
                note(&mut cursors, plan.cursor, in_loop && costly(plan.cursor));
                if image {
                    continue;
                }
                note(&mut words, plan.header[1], in_loop && costly(plan.header[1]));
                if !matches!(ins.op(), IrOp::NEWOBJ | IrOp::NEWCELL | IrOp::NEWBIGINT | IrOp::NEWTYPED | IrOp::NEWSTRJOIN)
                    && costly(plan.header[0])
                {
                    note(&mut words, plan.header[0], in_loop);
                }
                for run in &plan.payload {
                    if run.count != 0 && !run.relative && costly(run.word) {
                        note(&mut words, run.word, in_loop);
                    }
                }
            }
        }
        // After sinking the constant chains are gone. Intern in bulk: one walk of
        // existing constants, rather than a temporary list and linear scan per word.
        let repeated = |uses: BTreeMap<u64, bool>| {
            uses.into_iter().filter_map(|(bits, keep)| keep.then_some((bits, IrRef(0)))).collect()
        };
        let mut result = Self { cursors: repeated(cursors), words: repeated(words) };
        if result.cursors.is_empty() && result.words.is_empty() {
            return result;
        }
        for k in ir.iter_consts() {
            let table = match ir.op(k) {
                IrOp::KPTR => &mut result.cursors,
                IrOp::KI64 => &mut result.words,
                _ => continue,
            };
            if let Ok(i) = table.binary_search_by_key(&ir.payload(k), |&(bits, _)| bits) {
                table[i].1 = k;
            }
        }
        for (table, op, ty) in [
            (&mut result.cursors, IrOp::KPTR, IrType::PTR),
            (&mut result.words, IrOp::KI64, IrType::I64),
        ] {
            table.retain_mut(|(bits, r)| {
                if r.0 == 0 {
                    let Ok(k) = ir.push_const_raw(IrIns::new(op, ty, 0, 0), Some(*bits)) else {
                        return false; // No constant slots left: emit the ordinary immediate.
                    };
                    *r = k;
                }
                true
            });
        }
        result
    }
}

/// The per-ref and per-snapshot tables of an assembly, parked emptied per thread for the next
/// one: a later trace's assembly fills memory an earlier one grew and touched instead of
/// allocating its own.
#[derive(Default)]
struct Tables {
    uses: Vec<UseInfo>,
    use_at: Vec<u16>,
    use_start: Vec<u32>,
    hints: Vec<Reg>,
    last_use: Vec<u16>,
    snappos: Vec<usize>,
    snaprefs: Vec<IrRef>,
    clobbers: Vec<IrRef>,
    runtime_calls: Vec<IrRef>,
    free_spills: Vec<(u16, u16)>,
    cleared_spills: Vec<(u16, u16)>,
    nan_boxed: Vec<IrRef>,
}

thread_local! {
    static TABLES: core::cell::Cell<Option<Tables>> = const { core::cell::Cell::new(None) };
}

impl Tables {
    /// The most refs (or snapshots) of parked tables: a larger trace's go back to the
    /// allocator.
    const MAX_KEPT: usize = 1 << 12;

    /// Parked tables, or empty ones.
    fn take() -> Self {
        TABLES
            .try_with(core::cell::Cell::take)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Empties the tables of `cx` and parks them for the next assembly.
    fn park<B: Backend>(cx: &mut Asm<'_, B>) {
        if cx.uses.capacity() > Self::MAX_KEPT || cx.snappos.capacity() > Self::MAX_KEPT {
            return;
        }
        let mut tables = Self {
            uses: core::mem::take(&mut cx.uses),
            use_at: core::mem::take(&mut cx.use_at),
            use_start: core::mem::take(&mut cx.use_start),
            hints: core::mem::take(&mut cx.hints),
            last_use: core::mem::take(&mut cx.last_use),
            snappos: core::mem::take(&mut cx.snappos),
            snaprefs: core::mem::take(&mut cx.snaprefs),
            clobbers: core::mem::take(&mut cx.clobbers),
            runtime_calls: core::mem::take(&mut cx.runtime_calls),
            free_spills: core::mem::take(&mut cx.free_spills),
            cleared_spills: core::mem::take(&mut cx.cleared_spills),
            nan_boxed: core::mem::take(&mut cx.nan_boxed),
        };
        tables.uses.clear();
        tables.use_at.clear();
        tables.use_start.clear();
        tables.hints.clear();
        tables.last_use.clear();
        tables.snappos.clear();
        tables.snaprefs.clear();
        tables.clobbers.clear();
        tables.runtime_calls.clear();
        tables.free_spills.clear();
        tables.cleared_spills.clear();
        tables.nan_boxed.clear();
        let _ = TABLES.try_with(|slot| slot.set(Some(tables)));
    }
}

/// The integer arguments beyond the ABI registers. Float arguments have their own
/// register sequence; the pinned thread counts as an integer argument.
fn stack_args<B: Backend>(kinds: &[crate::ir::ArgKind]) -> usize {
    if B::STACK_ARG_GPR.is_empty() || kinds.len() <= B::ARG_GPR.len() {
        return 0;
    }
    let ints = kinds.iter().filter(|kind| !kind.is_fp()).count();
    ints.saturating_sub(B::ARG_GPR.len())
}

/// Assembles `ir` with backend `be`; returns the result and the backend (its emitter holds
/// the code).
pub fn assemble<B: Backend>(
    ir: &mut IrBuf,
    be: B,
    input: Input<'_>,
) -> Result<(Assembled, B), AsmError> {
    let loopref = ir
        .inst_refs()
        .find(|r| ir.op(*r) == IrOp::LOOP)
        .unwrap_or(IrRef(0));
    // Linked paths can cycle without reaching a rolled latch. Poll at same-frame
    // links and at links into a callee's loop, before writing the destination state.
    let link_poll = loopref == IrRef(0)
        && (input.uprec.is_some_and(|link| link.poll)
            || (input.uprec.is_none()
                && input.downrec.is_none()
                && input.link.is_some()
                && !input.rebase));
    if link_poll {
        ir.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0)
            .map_err(|_| AsmError::BadIr("trace too long"))?;
    }
    let orignins = ir.nins();
    let nsnap = ir.snaps().len();
    // Constructors stage pairs from slot 1; outgoing stack arguments start at the
    // otherwise unused slot 0. Neither needs its window across another call.
    let mut window = 0;
    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        let slots = match ins.op() {
            IrOp::NEWDICT if !crate::ir::sunk::is_sunk(ir, r) => 2 * usize::from(ins.op2),
            IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS if !B::STACK_ARG_GPR.is_empty() => {
                let info = input.calls.get(usize::from(ins.op2)).ok_or(AsmError::BadIr("unknown call id"))?;
                stack_args::<B>(info.args).saturating_sub(1)
            }
            _ => continue,
        };
        window = window.max(slots);
    }
    if window > usize::from(MAX_SPILL) {
        return Err(AsmError::SpillOverflow);
    }
    let window = window as u16;
    // Calls outside the loop body leave their dead-root clears to the first of them.
    let first_clear = ir
        .inst_refs()
        .take_while(|r| loopref.0 == 0 || *r < loopref)
        .find(|&r| {
            let ins = ir.ins(r);
            match ins.op() {
                IrOp::CALLG => true,
                IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => {
                    input.calls.get(usize::from(ins.op2)).is_some_and(|info| {
                        info.effects.contains(Effects::ALLOC) || info.effects.contains(Effects::PYTHON)
                    })
                }
                _ => false,
            }
        })
        .unwrap_or(IrRef(0));
    let (vector_plan, vector_status) = if let Some(header) = input.vector_header
        && loopref.0 != 0
    {
        let target = be.vector_target();
        match crate::opt::vector::plan_map(ir, loopref, header, target) {
            Ok(plan) => (Some(crate::opt::vector::VectorPlan::Map(plan)), None),
            Err(map_reject) => match crate::opt::vector::slp::plan_slp(ir, loopref, target) {
                Ok(slp) => (Some(crate::opt::vector::VectorPlan::Slp(slp)), None),
                Err(slp_reject) => {
                    let reason = if slp_reject != crate::opt::vector::Reject::Shape {
                        slp_reject
                    } else {
                        map_reject
                    };
                    (None, Some(crate::opt::vector::VectorStatus::Rejected(reason)))
                }
            },
        }
    } else {
        (None, None)
    };
    let first_ref = ir.nk().0;
    let nan = crate::ir::nan::Payloads::new(ir, Some(input.calls));
    let tables = Tables::take();
    let mut snappos = tables.snappos;
    snappos.resize(nsnap, 0);
    let mut cx = Asm {
        ir,
        be,
        input,
        free: B::GPR.union(B::FPR),
        modset: RegSet::EMPTY,
        weak: RegSet::EMPTY,
        phiset: RegSet::EMPTY,
        occupants: [0; 64],
        uses: tables.uses,
        use_at: tables.use_at,
        use_start: tables.use_start,
        first_ref,
        clobbers: tables.clobbers,
        runtime_calls: tables.runtime_calls,
        phireg: [IrRef(0); 64],
        first_stack_phi: orignins,
        hints: tables.hints,
        next_spill: 1 + window,
        last_use: tables.last_use,
        free_spills: tables.free_spills,
        cleared_spills: tables.cleared_spills,
        deferred_clears: [0; (MAX_SPILL as usize + 1).div_ceil(64)],
        deferring: true,
        first_clear,
        staged: window,
        excluded: RegSet::EMPTY,
        vector_plan,
        vector_status,
        curins: orignins,
        orignins,
        loopref,
        sectref: loopref,
        fuseref: loopref,
        snapno: nsnap as u32,
        snapref: orignins,
        snapalloc: false,
        snaprename: orignins,
        snaprefs: tables.snaprefs,
        loopsnapno: 0,
        mcloop: None,
        snappos,
        marks: input.marks.then(Marks::default),
        data: None,
        hoisted: Hoisted::default(),
        nan,
        nan_boxed: tables.nan_boxed,
    };
    let stop_link_poll = cx.run(nsnap as u32, link_poll && input.link.is_some())?;
    let start = cx.be.pos();
    let loop_start = cx.mcloop;
    for (n, pos) in cx.snappos.iter().enumerate() {
        if let Some(snap) = cx.ir.snap_mut(n as u32) {
            snap.mcofs = pos.saturating_sub(start) as u32;
        }
    }
    let mut snapshots = snap::exit_snapshots(cx.ir)?;
    if link_poll && let Some(tail) = snapshots.last_mut() {
        tail.kind = ExitKind::LinkPoll;
    }
    // The spill slots this trace's tree may have written, for its side traces' heads.
    let parent_top = cx.input.parent.map_or(0, |(parent, _)| parent.spill_top);
    let spill_top = cx.next_spill.max(parent_top);
    for snapshot in &mut snapshots {
        snapshot.spill_top = spill_top;
    }
    Tables::park(&mut cx);
    let roots = snap::roots(cx.ir);
    let mut marks = cx.marks.take();
    if let (Some(marks), Some(status)) = (&mut marks, cx.vector_status) {
        let anchor = cx
            .vector_plan
            .as_ref()
            .map_or(cx.loopref, |plan| plan.diagnostic_anchor(cx.loopref));
        marks.vector = Some((anchor, status));
    }
    let mut assembled = Assembled {
        start,
        code_start: start,
        loop_start,
        stop_link_poll,
        snapshots,
        referenced_exits: None,
        roots,
        marks,
        data: cx.data,
    };
    cx.be.finish(&mut assembled)?;
    assembled.referenced_exits = cx.be.referenced_exits();
    Ok((assembled, cx.be))
}

impl<B: Backend> Asm<'_, B> {
    /// The backward pass, returning the offset of a same-frame tail link's poll.
    fn run(&mut self, nsnap: u32, stop_link: bool) -> Result<Option<usize>, AsmError> {
        let mut stop_link_poll = None;
        B::prepare_constants(self)?;
        self.first_ref = self.ir.nk().0;
        let refs = usize::from(self.orignins.0 - self.first_ref);
        self.uses.resize(refs, UseInfo::default());
        self.hints.resize(refs, RID_NONE);
        self.last_use.resize(refs, 0);
        self.ir.assembled = true;
        B::setup(self, nsnap)?;
        self.setup_regsp();
        if self.loopref == IrRef(0) {
            let Some(last) = nsnap.checked_sub(1) else {
                return Err(AsmError::BadIr("trace without LOOP or snapshot"));
            };
            if self.input.job_end {
                // The last snapshot is a guard's, not the tail's: allocated with its guard,
                // the trace's last instruction, whose operand is the address to go on at.
                let guard = self.ir.ins(IrRef(self.orignins.0 - 1));
                if guard.op() != IrOp::NE || guard.ref1().is_const() {
                    return Err(AsmError::BadIr("job-ending tail without its guard"));
                }
                B::tail_job_end(self, guard.ref1())?;
            } else {
                self.snapno = last;
                self.mark_tail_snapshot(last);
                if let Some(link) = self.input.downrec {
                    if link.exit {
                        self.snap_alloc(last)?;
                    }
                    B::tail_downrec(self, last, link)?;
                } else if let Some(link) = self.input.uprec {
                    B::tail_uprec(self, last, link)?;
                } else if let Some(target) = self.input.link {
                    B::tail_link(self, last, target)?;
                } else {
                    self.snap_alloc(last)?;
                    B::tail_exit(self, last)?;
                }
            }
            self.snapno = nsnap;
        }
        if let Some(marks) = &mut self.marks {
            marks.tail = self.be.pos();
        }
        let mut r = self.orignins;
        while r.0 > IrRef::TH.0 + 1 {
            r = IrRef(r.0 - 1);
            self.curins = r;
            self.snap_prev();
            if let Some(crate::opt::vector::VectorPlan::Slp(slp)) = &self.vector_plan
                && slp.is_suppressed(r)
            {
                if slp.is_scalar_out_suppressed(r) {
                    self.release_spill(r);
                }
                continue;
            }
            let ins = self.ir.ins(r);
            let op = ins.op();
            if !self.used(r) && !side_effect(op, ins.t) {
                continue;
            }
            // A sunk allocation, its sunk stores and barriers emit no code (jit-ir.md §5.6).
            if self.ir.sink_tags && (ins.r() == RID_SINK || ins.r() == RID_SUNK) {
                continue;
            }
            if self.be.near_limit() {
                return Err(AsmError::McodeFull);
            }
            if ins.t.is_guard() && !B::defers_snapshot(self, r) {
                self.snap_prep()?;
            }
            self.nan_boxed.clear();
            match op {
                IrOp::LOOP => self.asm_loop()?,
                IrOp::PHI => self.asm_phi(r)?,
                IrOp::USE => {
                    self.alloc1(ins.ref1(), self.class(ins.ref1()))?;
                }
                IrOp::NOP | IrOp::CARG | IrOp::RENAME => {}
                _ => B::ins(self, r)?,
            }
            if stop_link && r.0 + 1 == self.orignins.0 {
                // The appended POLL checks the tail snapshot before any link stores.
                stop_link_poll = Some(self.be.pos());
            }
            if cfg!(debug_assertions) {
                self.check_flt_boxing(r);
            }
            self.release_spill(r);
            if let Some(marks) = &mut self.marks {
                let pos = self.be.pos();
                if marks.ins.last().map_or(marks.tail, |&(_, last)| last) != pos {
                    marks.ins.push((r, pos));
                }
            }
        }
        self.snap_finish();
        if self.be.near_limit() {
            return Err(AsmError::McodeFull);
        }
        self.evict_consts();
        self.clear_parent_spills();
        self.clear_head_spills();
        B::head(self)?;
        self.phi_fixup()?;
        self.check_spills()?;
        if self.free != B::GPR.union(B::FPR) {
            return Err(AsmError::BadAllocation);
        }
        if self.be.near_limit() {
            return Err(AsmError::McodeFull);
        }
        Ok(stop_link_poll)
    }

    /// Refuses the allocation unless every spill slot holds one live value at a time: no two
    /// values that share a slot are alive together (from a definition to the value's last
    /// use, `last_use`), and no slot was cleared before a call inside its value's life. What
    /// recycling slots must keep true ([`Self::spill_slot`]); a trace that broke it would
    /// restore wrong values at its exits, so it is not installed.
    fn check_spills(&self) -> Result<(), AsmError> {
        // `(slot, definition, last use)` of every spilled value. A `PHI` shares its slot
        // with its right operand, which stands for both.
        let mut lives: Vec<(u16, u16, u16)> = self
            .ir
            .inst_refs()
            .filter(|r| *r < self.orignins)
            .filter_map(|r| {
                let ins = self.ir.ins(r);
                let slot = ins.s();
                (slot != 0 && !matches!(ins.op(), IrOp::PHI | IrOp::RENAME)).then(|| {
                    let last = self.last_use(r).max(r.0);
                    (slot, r.0, last)
                })
            })
            .collect();
        lives.sort_unstable();
        let overlap = lives
            .windows(2)
            .any(|pair| pair[0].0 == pair[1].0 && pair[1].1 <= pair[0].2);
        let cleared = self.cleared_spills.iter().any(|&(slot, at)| {
            lives
                .iter()
                .any(|&(owned, def, last)| owned == slot && def < at && at <= last)
        });
        if overlap || cleared {
            debug_assert!(false, "spill slots overlap: {lives:?}");
            return Err(AsmError::SpillOverlap);
        }
        Ok(())
    }

    /// The index of `r` in the per-ref tables (out of range for refs outside them).
    fn ref_index(&self, r: IrRef) -> usize {
        usize::from(r.0.wrapping_sub(self.first_ref))
    }

    fn use_info(&self, r: IrRef) -> UseInfo {
        self.uses[usize::from(r.0 - self.first_ref)]
    }

    fn use_info_mut(&mut self, r: IrRef) -> &mut UseInfo {
        &mut self.uses[usize::from(r.0 - self.first_ref)]
    }

    /// The last instruction before `before` that uses `r` as an operand, directly or through
    /// an address folded into it ([`each_use`]), 0 when none: the next point at which the
    /// backward pass needs `r` in a register.
    pub(crate) fn previous_use(&self, r: IrRef, before: IrRef) -> u16 {
        let index = usize::from(r.0 - self.first_ref);
        let (Some(&start), Some(&end)) = (self.use_start.get(index), self.use_start.get(index + 1)) else {
            return 0;
        };
        let at = &self.use_at[start as usize..end as usize];
        let below = at.partition_point(|&pos| pos < before.0);
        if below == 0 { 0 } else { at[below - 1] }
    }

    /// Fills `use_at`/`use_start`: each ref's using instructions in ascending order.
    fn index_uses(&mut self, sink: bool) {
        let refs = self.uses.len();
        let (first_ref, orignins) = (self.first_ref, self.orignins);
        // Counts per ref, shifted one up, then their prefix sums: each ref's first position.
        let mut start = core::mem::take(&mut self.use_start);
        start.clear();
        start.resize(refs + 1, 0);
        let plan = self.vector_plan.take();
        for r in IrRef::FIRST.0..orignins.0 {
            each_use(self.ir, IrRef(r), sink, plan.as_ref(), &mut |arg| {
                if arg.0 >= first_ref && arg < orignins {
                    start[usize::from(arg.0 - first_ref) + 1] += 1;
                }
            });
        }
        for i in 0..refs {
            start[i + 1] += start[i];
        }
        let mut at = core::mem::take(&mut self.use_at);
        at.clear();
        at.resize(start[refs] as usize, 0);
        // Fill from each ref's end down, walking the instructions backwards: ascending order.
        for r in (IrRef::FIRST.0..orignins.0).rev() {
            each_use(self.ir, IrRef(r), sink, plan.as_ref(), &mut |arg| {
                if arg.0 >= first_ref && arg < orignins {
                    let index = usize::from(arg.0 - first_ref) + 1;
                    start[index] -= 1;
                    at[start[index] as usize] = r;
                }
            });
        }
        self.vector_plan = plan;
        // `start[i + 1]` now holds ref `i`'s first position; shift back down.
        start.remove(0);
        start.push(at.len() as u32);
        self.use_at = at;
        self.use_start = start;
    }

    /// Clears registers and spill slots, and computes hints and weighted use counts
    /// (LuaJIT `asm_setup_regsp`).
    fn setup_regsp(&mut self) {
        let sink = self.ir.sink_tags;
        for k in self.ir.const_refs() {
            let cost = self.be.remat_cost(self.ir, k);
            self.use_info_mut(k).remat_cost = cost;
            if let Some(ins) = self.ir.ins_mut(k) {
                ins.set_regsp(RID_NONE, 0);
            }
        }
        for fixed in [IrRef::BASE, IrRef::TH] {
            if let Some(ins) = self.ir.ins_mut(fixed) {
                ins.set_regsp(RID_NONE, 0);
            }
        }
        // Count uses before classifying calls: an allocation without a result register goes
        // straight to its helper, even if the object has an inline layout.
        let mut frame_readonly = true;
        for r in IrRef::FIRST.0..self.orignins.0 {
            let r = IrRef(r);
            let ins = self.ir.ins(r);
            if sink && matches!(ins.r(), RID_SINK | RID_SUNK) {
                continue;
            }
            let op = ins.op();
            // Raw writes may alias BASE, and interpreter steps or effectful helpers
            // can write frame slots without an explicit store in this IR. Heap-field
            // stores and direct TH fields cannot address the interpreter frame.
            frame_readonly = frame_readonly && match op {
                IrOp::ASTORE | IrOp::XSTORE | IrOp::LREV | IrOp::CALLG | IrOp::CALLS => false,
                IrOp::FSTORE | IrOp::ISTORE => {
                    let base = self.ir.ins(ins.ref1()).ref1();
                    self.ir.ty(base).is_heap() || base == IrRef::TH
                }
                _ => true,
            };
            let weight = if self.loopref.0 != 0 && r > self.loopref { 4 } else { 1 };
            let info = op.info();
            for (mode, arg) in [(info.op1, ins.ref1()), (info.op2, ins.ref2())] {
                if mode == crate::ir::Operand::Ref && arg.0 >= self.first_ref && arg < self.orignins {
                    let uses = self.use_info_mut(arg);
                    uses.weight = uses.weight.saturating_add(weight);
                }
            }
            if let Some(plan) = self.vector_plan.take() {
                plan.extra_uses(r, |arg| {
                    if arg.0 >= self.first_ref && arg < self.orignins {
                        let uses = self.use_info_mut(arg);
                        uses.weight = uses.weight.saturating_add(weight);
                    }
                });
                self.vector_plan = Some(plan);
            }
        }
        self.index_uses(sink);
        let mut inloop = false;
        let mut last_clobber = IrRef(0);
        let mut r = IrRef::FIRST;
        while r < self.orignins {
            let ins = self.ir.ins(r);
            if sink && (ins.r() == RID_SINK || ins.r() == RID_SUNK) {
                if let Some(slot) = self.ir.ins_mut(r) {
                    slot.set_regsp(RID_SINK, 0);
                }
                r = IrRef(r.0 + 1);
                continue;
            }
            let op = ins.op();
            if let Some(slot) = self.ir.ins_mut(r) {
                slot.set_regsp(RID_NONE, 0);
                if frame_readonly && op == IrOp::SLOAD {
                    slot.op2 |= crate::ir::ops::SLOAD_READONLY;
                }
            }
            let info = op.info();
            for (mode, arg) in [(info.op1, ins.ref1()), (info.op2, ins.ref2())] {
                if mode == crate::ir::Operand::Ref && arg >= IrRef::FIRST && arg < last_clobber {
                    self.use_info_mut(arg).flags |= UseInfo::CROSSES_CALL;
                }
            }
            if let Some(plan) = self.vector_plan.take() {
                plan.extra_uses(r, |arg| {
                    if arg >= IrRef::FIRST && arg < last_clobber {
                        self.use_info_mut(arg).flags |= UseInfo::CROSSES_CALL;
                    }
                });
                self.vector_plan = Some(plan);
            }
            if op.may_collect() {
                self.runtime_calls.push(r);
            }
            let preserving = B::cold_preserves_scratch(op)
                && (!op.may_collect()
                    || (op.is_sinkable() && self.use_info(r).weight != 0
                        && if op == IrOp::NEWFUNC {
                            inline_func_plan(self.input.alloc, self.ir, r).is_some()
                        } else {
                            inline_alloc_plan(self.input.alloc, self.ir, r).is_some()
                        }));
            let abi_call = op.is_call() && !B::inline_call(ins, self.input.calls);
            let clobbers = abi_call || (op.may_collect() && !preserving);
            if clobbers {
                self.clobbers.push(r);
                last_clobber = r;
            }
            match op {
                IrOp::LOOP => inloop = true,
                _ if abi_call => {
                    self.set_hint(r, if ins.t.is_fp() { B::FPRET } else { B::RET });
                    if inloop {
                        self.modset = self.modset.union(B::SCRATCH);
                    }
                }
                op if op.may_collect() || matches!(op, IrOp::OBAR | IrOp::ABAR | IrOp::PROF) => {
                    if inloop && !preserving {
                        self.modset = self.modset.union(B::SCRATCH);
                    }
                }
                _ => {
                    // Propagate hints across likely `op reg, imm`.
                    if matches!(info.class, crate::ir::OpClass::Pure)
                        && matches!(info.op2, crate::ir::Operand::Ref)
                        && ins.ref2().is_const()
                        && !ins.ref1().is_const()
                        && let Some(hint) = self.hint(ins.ref1())
                    {
                        self.set_hint(r, hint);
                    }
                }
            }
            r = IrRef(r.0 + 1);
        }
        self.mark_carried();
    }

    /// Flags the values on a loop-carried chain: computed in the loop body from some `PHI`'s
    /// left value and feeding that same `PHI`'s right value (`t1 = q1 + t0`, `t2 = q2 + t1`
    /// of a strip-unrolled sum), and the left value itself. An operation with such an operand
    /// gives it the destination register ([`Asm::carried`]), so the chain stays in the PHI's
    /// register and the back edge needs no move.
    fn mark_carried(&mut self) {
        if self.loopref.0 == 0 {
            return;
        }
        let (first, end) = (IrRef::FIRST.0, self.orignins.0);
        let inside = move |r: IrRef| r.0 >= first && r.0 < end;
        let index = move |r: IrRef| usize::from(r.0 - first);
        // Per instruction, a bit for each PHI (the first 64) whose left value it is computed
        // from, and one for each whose right value it feeds.
        let mut from = vec![0_u64; usize::from(end - first)];
        let mut feeds = from.clone();
        let start = self.loopref.0 + 1;
        let body = move || (start..end).map(IrRef);
        let mut bit = 1_u64;
        for r in body() {
            let ins = self.ir.ins(r);
            if ins.op() != IrOp::PHI || bit == 0 {
                continue;
            }
            if inside(ins.ref1()) && inside(ins.ref2()) {
                from[index(ins.ref1())] |= bit;
                feeds[index(ins.ref2())] |= bit;
            }
            bit <<= 1;
        }
        if bit == 1 {
            return;
        }
        let operands = move |ins: IrIns| {
            let info = ins.op().info();
            [(info.op1, ins.ref1()), (info.op2, ins.ref2())]
                .into_iter()
                .filter(move |&(mode, r)| mode == crate::ir::Operand::Ref && inside(r))
                .map(|(_, r)| r)
        };
        for r in body() {
            let ins = self.ir.ins(r);
            if ins.op() != IrOp::PHI {
                let bits = operands(ins).fold(0, |bits, x| bits | from[index(x)]);
                from[index(r)] |= bits;
            }
        }
        for r in body().rev() {
            let ins = self.ir.ins(r);
            let bits = feeds[index(r)];
            if ins.op() != IrOp::PHI && bits != 0 {
                for x in operands(ins) {
                    feeds[index(x)] |= bits;
                }
            }
        }
        for (i, (from, feeds)) in from.into_iter().zip(feeds).enumerate() {
            if from & feeds != 0 {
                self.use_info_mut(IrRef(first + i as u16)).flags |= UseInfo::CARRIED;
            }
        }
    }

    /// Whether `r` is on a loop-carried chain (`mark_carried`): an operation should give it
    /// its destination register when its other operand is not.
    pub(crate) fn carried(&self, r: IrRef) -> bool {
        r >= IrRef::FIRST && r < self.orignins && self.use_info(r).flags & UseInfo::CARRIED != 0
    }

    // ── calls ───────────────────────────────────────────────────────────────────────

    /// Allocate all inputs before branching around the call: spill reloads emitted here
    /// must run even on the no-barrier path.
    fn barrier_call(&mut self, ins: IrIns) -> Result<BarrierCall, AsmError> {
        let owner = self.alloc1(ins.ref1(), B::GPR)?;
        let mut index = None;
        let mut value = None;
        if ins.op() == IrOp::ABAR {
            let slot = ins.ref2();
            let mut allow = B::GPR.without(owner);
            let entry = if self.ir.op(slot) == IrOp::CARG {
                let pair = self.ir.ins(slot);
                let reg = self.alloc1(pair.ref2(), allow)?;
                value = Some(reg);
                allow = allow.without(reg);
                pair.ref1()
            } else {
                slot
            };
            index = Some(self.alloc1(entry, allow)?);
        }
        let addr = self.barrier_helper(ins)?;
        Ok(BarrierCall {
            addr,
            owner,
            index,
            value,
        })
    }

    /// Address of the cache base pointer, on a trace tied to an installed runtime heap.
    fn card_cache_address(&self) -> Option<usize> {
        let heap = self.input.alloc?.heap;
        (!heap.is_null()).then(|| heap.addr() + gc::Heap::CARD_CACHE_OFFSET)
    }

    /// The noncollecting helper used by this barrier, without allocating its operands.
    fn barrier_helper(&self, ins: IrIns) -> Result<usize, AsmError> {
        let (id, name) = if ins.op() == IrOp::ABAR {
            match self.ir.ty(ins.ref1()).base() {
                IrType::LIST => (crate::helpers::LIST_BARRIER, "list_barrier"),
                IrType::DICT => (crate::helpers::DICT_BARRIER, "dict_barrier"),
                _ => return Err(AsmError::BadIr("ABAR owner is not a list or dict")),
            }
        } else {
            (crate::helpers::BARRIER, "barrier")
        };
        self.input
            .calls
            .get(usize::from(id.0))
            .filter(|info| info.name == name)
            .map(|info| info.addr)
            .ok_or(AsmError::BadIr("no barrier helper in the call table"))
    }

    /// The IR arguments of the call at `r` in order: op1 is no argument (`0`), one ref, or a
    /// chain of `CARG (previous, next)` cells (LuaJIT `asm_collectargs`).
    pub fn call_args(&self, r: IrRef) -> Vec<IrRef> {
        let mut args = Vec::new();
        let mut at = self.ir.ins(r).ref1();
        while at.0 != 0 && self.ir.op(at) == IrOp::CARG && !at.is_const() {
            let cell = self.ir.ins(at);
            args.push(cell.ref2());
            at = cell.ref1();
        }
        if at.0 != 0 {
            args.push(at);
        }
        args.reverse();
        args
    }

    /// Assembles the helper call at `r` (`CALLN`/`CALLL`/`CALLA`/`CALLS`): evicts the
    /// clobbered registers, places the result, emits the call, then the arguments above it
    /// (LuaJIT `asm_setupresult` + `asm_gencall`). `publish` emits the `th.pc`/`th.base`
    /// stores helpers that may allocate or raise need (jit-ir.md §6), called last so they
    /// execute first.
    pub fn asm_call(
        &mut self,
        r: IrRef,
        publish: impl FnOnce(&mut Self) -> Result<(), AsmError>,
    ) -> Result<(), AsmError> {
        let id = usize::from(self.ir.ins(r).op2);
        let Some(info) = self.input.calls.get(id).copied() else {
            return Err(AsmError::BadIr("unknown call id"));
        };
        let args = self.call_args(r);
        self.call_result(r)?;
        if info.result != crate::ir::RetAbi::Exact && self.used(r) {
            // Emitted after the call, so it runs before the result moves to its register.
            B::c_result(self, info.result)?;
        }
        let stack = B::STACK_ARG_GPR.get(..stack_args::<B>(info.args))
            .ok_or(AsmError::BadIr("too many arguments"))?;
        // Backwards: don't retain boxed arguments after the call. Store them just
        // before it, after any dead-root clears of the shared staging window.
        for slot in 0..stack.len() {
            B::clear_roots(self, RegSet::EMPTY, &[slot as u16]);
        }
        B::call(self, info.addr)?;
        for (slot, &reg) in stack.iter().enumerate() {
            B::spill_store(self, reg, slot as u16);
        }
        if info.effects.contains(Effects::ALLOC) || info.effects.contains(Effects::PYTHON) {
            self.clear_dead_roots();
        }
        self.call_arguments(&args, info.args)?;
        if info.effects.publishes() {
            publish(self)?;
        }
        Ok(())
    }

    /// Clears the callee-saved registers and spill slots that hold no live value at the current
    /// point, just before a call that may collect (emitted backwards: the clearing runs before
    /// the call).
    ///
    /// The collector scans the native stack and callee-saved registers conservatively (gc.md
    /// "Native locals are roots"): a dead object pointer left there, e.g. a list's items
    /// buffer before a reallocation, would keep its object alive across the call. A spill
    /// slot is live when a ref defined before this point owns it; the others hold values of
    /// later instructions (an earlier iteration's) or nothing of this run.
    pub fn clear_dead_roots(&mut self) {
        let (regs, mut slots) = self.dead_roots();
        if self.curins == self.first_clear {
            self.end_deferring(&slots);
        } else {
            self.defer_clears(&mut slots);
        }
        if !regs.is_empty() || !slots.is_empty() {
            B::clear_roots(self, regs, &slots);
        }
    }

    /// Whether an earlier clearing covers spill slot `slot` ([`Self::defer_clears`]).
    pub(crate) fn deferred(&self, slot: u16) -> bool {
        self.deferred_clears[usize::from(slot) / 64] & (1 << (slot % 64)) != 0
    }

    /// Takes out of `slots`, dead before the call being assembled, the ones an earlier
    /// clearing covers, and leaves the others to it too when the call is outside the loop
    /// body and after the trace's first clearing call ([`Self::first_clear`]): every run
    /// reaches such a call straight through that one, and a slot dead here is written before
    /// it only by a value that takes it, which none may from now on (a slot stayed dead
    /// before most of the calls in between as well, each of which cleared it again).
    /// Calls in the loop body keep their clears (a later instruction's value of the previous
    /// iteration), as do the staging slots and, to leave [`DEFER_ROOM`] slots for recycling,
    /// a trace near the spill limit.
    fn defer_clears(&mut self, slots: &mut Vec<u16>) {
        let in_body = self.loopref.0 != 0 && self.curins > self.loopref;
        let defer = self.deferring && !in_body && self.next_spill + DEFER_ROOM <= MAX_SPILL;
        let staged = self.staged;
        let mut moved = false;
        slots.retain(|&slot| {
            if self.deferred(slot) {
                return false;
            }
            if !defer || slot <= staged {
                return true;
            }
            self.deferred_clears[usize::from(slot) / 64] |= 1 << (slot % 64);
            moved = true;
            false
        });
        if moved {
            let deferred = self.deferred_clears;
            self.free_spills
                .retain(|&(slot, _)| deferred[usize::from(slot) / 64] & (1 << (slot % 64)) == 0);
        }
    }

    /// The trace's first clearing call clears `slots`, the deferred ones among them (no
    /// value took one, so each is still dead here; its own result's slot is free only once
    /// the call is assembled): values that die before this call may take them again, and
    /// the calls assembled from now on run before it and clear for themselves.
    fn end_deferring(&mut self, slots: &[u16]) {
        let here = self.curins.0;
        for slot in 1..self.next_spill {
            if self.deferred(slot) {
                debug_assert!(slots.contains(&slot), "deferred slot {slot} is not dead");
                self.free_spills.push((slot, here));
            }
        }
        self.deferred_clears = [0; (MAX_SPILL as usize + 1).div_ceil(64)];
        self.deferring = false;
    }

    /// Clears, right after the trace head (emitted before it), the deferred slots no call
    /// took over: [`Self::first_clear`] names a call the backend assembled without clearing.
    fn clear_head_spills(&mut self) {
        let slots: Vec<u16> = (1..self.next_spill).filter(|&slot| self.deferred(slot)).collect();
        if !slots.is_empty() {
            B::clear_roots(self, RegSet::EMPTY, &slots);
        }
    }

    /// Reserves the dead-root clears at this instruction for an out-of-line call.
    pub(crate) fn dead_roots(&mut self) -> (RegSet, Vec<u16>) {
        if no_clear() {
            return (RegSet::EMPTY, Vec::new());
        }
        // Inside the loop body a register free here may still be given (later in the backward
        // pass) to a value defined before `LOOP` whose uses in the body all precede this call:
        // that value is live around the back edge, so no register is cleared there. Spill
        // slots are safe: such a value's slot is assigned later, beyond `next_spill` here.
        let in_body = self.loopref.0 != 0 && self.curins > self.loopref;
        let regs = if in_body {
            RegSet::EMPTY
        } else {
            B::GPR.minus(B::SCRATCH).intersect(self.free)
        };
        let mut open = [false; MAX_SPILL as usize + 1];
        let mut r = IrRef::FIRST;
        while r < self.curins {
            open[usize::from(self.spill(r))] = true;
            r = IrRef(r.0 + 1);
        }
        let slots: Vec<u16> = (1..self.next_spill)
            .filter(|slot| !open[usize::from(*slot)])
            .collect();
        // A free slot cleared here holds nothing live from this call on: a value that lives
        // across the call may not take it any more.
        let here = self.curins.0;
        for (slot, floor) in &mut self.free_spills {
            if slots.contains(slot) {
                *floor = (*floor).min(here);
            }
        }
        self.cleared_spills
            .extend(slots.iter().map(|&slot| (slot, here)));
        (regs, slots)
    }

    /// Clears, right after a side trace's head (emitted before it), the spill slots its
    /// parent's tree may have written that this trace never uses (`ExitSnapshot::spill_top`):
    /// the head has read the parent's values, and nothing of this trace reaches those slots,
    /// so a dead object they point to (the exhausted iterator of the loop the parent left)
    /// would stay alive under the conservative scan for as long as this trace and the traces
    /// it links to run (`float_ops`: 80000 points kept through each outer iteration, +38 M
    /// instructions of collection on x2-w15). The slots this trace uses are cleared before
    /// its calls ([`Self::clear_dead_roots`]).
    fn clear_parent_spills(&mut self) {
        let Some((parent, _)) = self.input.parent else {
            return;
        };
        if no_clear() {
            return;
        }
        let slots: Vec<u16> = (self.next_spill..parent.spill_top)
            .collect();
        if !slots.is_empty() {
            B::clear_roots(self, RegSet::EMPTY, &slots);
        }
    }

    /// Evicts what a call clobbers and moves the result of `r` from the result register.
    pub fn call_result(&mut self, r: IrRef) -> Result<(), AsmError> {
        let mut drop = B::SCRATCH;
        let dest = self.reg(r);
        if has_reg(dest) {
            drop = drop.without(dest);
        }
        self.evict_set(drop)?;
        if self.used(r) && self.ir.ty(r).base() != IrType::NIL {
            let fp = self.ir.ty(r).is_fp();
            self.dest_reg(r, if fp { B::FPRET } else { B::RET })?;
        }
        Ok(())
    }

    /// Places the arguments of a call (above it): `kinds` in C order, `Thread` from the
    /// pinned TH register, `F64` in FP argument registers (`F32` rounded to single precision
    /// there), everything else in integer ones (`Val` arguments boxed by their IR type).
    pub fn call_arguments(
        &mut self,
        args: &[IrRef],
        kinds: &[crate::ir::ArgKind],
    ) -> Result<(), AsmError> {
        // Each argument's value must not live in the register of an argument set up before
        // it in program order (placed after it here): those registers are excluded.
        let mut targets = Vec::with_capacity(kinds.len());
        let mut gprs = B::ARG_GPR.iter().chain(B::STACK_ARG_GPR);
        let mut fprs = B::ARG_FPR.iter();
        for kind in kinds {
            let reg = if kind.is_fp() { fprs.next() } else { gprs.next() };
            targets.push(*reg.ok_or(AsmError::BadIr("too many arguments"))?);
        }
        let result = self.place_arguments(args, kinds, &targets);
        self.excluded = RegSet::EMPTY;
        result
    }

    /// Places each argument into its register `targets[i]`; see [`Asm::call_arguments`].
    fn place_arguments(
        &mut self,
        args: &[IrRef],
        kinds: &[crate::ir::ArgKind],
        targets: &[Reg],
    ) -> Result<(), AsmError> {
        let mut next = args.iter();
        let only_fp = kinds.iter().all(|kind| kind.is_fp());
        let prev = self.clobbers.partition_point(|&call| call < self.curins);
        let prev_call = prev.checked_sub(1).map(|i| self.clobbers[i]);
        // A CARG cell may be shared and occurs before the instruction that consumes it.
        // Check actual argument uses for calls between their definition and this call.
        if let Some(call) = prev_call {
            for &arg in args {
                if arg >= IrRef::FIRST && arg < call {
                    self.use_info_mut(arg).flags |= UseInfo::CROSSES_CALL;
                }
            }
        }
        for (index, kind) in kinds.iter().enumerate() {
            let reg = targets[index];
            self.excluded = targets[index + 1..]
                .iter()
                .fold(RegSet::EMPTY, |set, later| set.with(*later));
            match kind {
                crate::ir::ArgKind::Thread => B::mov(self, reg, B::TH),
                crate::ir::ArgKind::F64 => {
                    let arg = *next
                        .next()
                        .ok_or(AsmError::BadIr("missing call argument"))?;
                    if !(only_fp && B::remat_f64_arg(self, reg, arg)?) {
                        self.left(reg, arg)?;
                    }
                }
                crate::ir::ArgKind::F32 => {
                    let arg = *next
                        .next()
                        .ok_or(AsmError::BadIr("missing call argument"))?;
                    // Rounded into the argument register from a register of its own, which
                    // keeps the double: an earlier argument may be the same ref.
                    if arg.is_const() && !has_reg(self.reg(arg)) {
                        B::f32_arg(self, reg, reg);
                        B::remat(self, reg, arg);
                    } else {
                        let src = self.alloc1(arg, B::FPR.without(reg))?;
                        B::f32_arg(self, reg, src);
                    }
                }
                other => {
                    let arg = *next
                        .next()
                        .ok_or(AsmError::BadIr("missing call argument"))?;
                    if *other == crate::ir::ArgKind::Val && self.ir.ty(arg).base() != IrType::VAL {
                        B::box_to(self, reg, arg)?;
                    } else {
                        self.left(reg, arg)?;
                    }
                }
            }
        }
        Ok(())
    }
}
