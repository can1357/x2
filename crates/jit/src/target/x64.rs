//! x86-64 registers, register sets and trace calling convention.
//!
//! The only supported ABI is System V AMD64 (macOS and Linux). Windows x64 is not supported:
//! its argument registers (`rcx`, `rdx`, `r8`, `r9`), callee-saved `rsi`/`rdi`/`xmm6`-`xmm15` and
//! mandatory 32-byte shadow space differ, and nothing here describes them.
//!
//! Register numbers follow `docs/contracts/jit-ir.md` §7.1: GPRs by hardware number (`rax` 0 ...
//! `r15` 15), `xmm0`-`xmm15` as 32-47. A register set ([`RegSet`]) has bit `n` for register `n`.
//!
//! Inside a trace `rbx` holds BASE and `r12` holds TH (both callee-saved, so helper calls keep
//! them). `rsp` points at spill slot 0 for the whole trace (16-byte aligned, so a `call` needs no
//! adjustment) and `rbp` is the frame pointer of `x2_jit_enter`, kept so profilers and
//! debuggers can unwind through trace code. `r11` is the scratch register for helper calls
//! (`mov r11, imm64; call r11`) and for any instruction the emitter must split; `xmm15` is the
//! floating-point scratch register. Traces never store below `rsp` (no red-zone use): the exit
//! stubs and helper calls push onto that stack.
//!
//! Code placement: `jmp`, `jcc` and `call` reach ±2 GiB (`rel32`). The mcode area, which holds
//! every trace, its exit stubs and links between traces, must therefore lie within one 2 GiB
//! window; helpers and the exit handler outside that window are reached through `r11` or an
//! 8-byte literal (`jmp [rip + lit]`).

use crate::emit::x64::{Gpr, Xmm};

/// A set of registers in the contract numbering (bit `n` = register `n`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct RegSet(pub u64);

impl RegSet {
    /// The empty set.
    pub const EMPTY: Self = Self(0);

    /// The set holding exactly the register numbered `reg`.
    pub const fn single(reg: u8) -> Self {
        Self(1 << reg)
    }

    /// The set holding `gpr`.
    pub const fn gpr(gpr: Gpr) -> Self {
        Self::single(gpr.code())
    }

    /// The set holding `xmm`.
    pub const fn xmm(xmm: Xmm) -> Self {
        Self::single(xmm_number(xmm))
    }

    /// Whether register `reg` is in the set.
    pub const fn contains(self, reg: u8) -> bool {
        reg < 64 && self.0 & (1 << reg) != 0
    }

    /// The set with register `reg` added.
    pub const fn with(self, reg: u8) -> Self {
        Self(self.0 | (1 << reg))
    }

    /// The set with register `reg` removed.
    pub const fn without(self, reg: u8) -> Self {
        Self(self.0 & !(1 << reg))
    }

    /// The union of two sets.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The registers in `self` that are not in `other`.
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

    /// The number of registers in the set.
    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }

    /// The lowest-numbered register in the set.
    pub const fn first(self) -> Option<u8> {
        if self.0 == 0 {
            None
        } else {
            Some(self.0.trailing_zeros() as u8)
        }
    }
}

/// The contract number of `xmm` (32 + its encoding).
pub const fn xmm_number(xmm: Xmm) -> u8 {
    32 + xmm.code()
}

/// The GPR numbered `reg` (0-15).
pub const fn gpr_of(reg: u8) -> Option<Gpr> {
    Gpr::new(reg)
}

/// The XMM register numbered `reg` (32-47).
pub const fn xmm_of(reg: u8) -> Option<Xmm> {
    if reg >= 32 { Xmm::new(reg - 32) } else { None }
}

/// Whether register number `reg` names an XMM register.
pub const fn is_fpr(reg: u8) -> bool {
    reg >= 32
}

/// The register holding the interpreter's frame base (`BASE`) inside traces.
pub const BASE: Gpr = Gpr::RBX;
/// The register holding the current thread (`TH`) inside traces.
pub const TH: Gpr = Gpr::R12;
/// The general-purpose scratch register (helper-call target, split instructions).
pub const TMP: Gpr = Gpr::R11;
/// The floating-point scratch register.
pub const FP_TMP: Xmm = Xmm::XMM15;
/// The stack pointer; it points at spill slot 0 for the whole trace.
///
/// The trace addresses its frame from `rsp` only, so `x2_jit_enter`'s frame pointer `rbp` is
/// an allocatable register: the trampoline saves it and its epilogue restores it.
pub const SP: Gpr = Gpr::RSP;

/// Every GPR number 0-15.
pub const ALL_GPRS: RegSet = RegSet(0xffff);
/// Every XMM register number 32-47.
pub const ALL_FPRS: RegSet = RegSet(0xffff << 32);

/// Registers that never hold trace values: `rsp`, BASE, TH, `r11`, `xmm15`.
pub const RESERVED: RegSet = RegSet::EMPTY
    .with(Gpr::RSP.code())
    .with(BASE.code())
    .with(TH.code())
    .with(TMP.code())
    .with(xmm_number(FP_TMP));

/// Allocatable GPRs: `rax rcx rdx rbp rsi rdi r8 r9 r10 r13 r14 r15`.
pub const ALLOCATABLE_GPRS: RegSet = ALL_GPRS.minus(RESERVED);
/// Allocatable XMM registers: `xmm0`-`xmm14`.
pub const ALLOCATABLE_FPRS: RegSet = ALL_FPRS.minus(RESERVED);
/// Every allocatable register.
pub const ALLOCATABLE: RegSet = ALLOCATABLE_GPRS.union(ALLOCATABLE_FPRS);

/// Registers a System V call may clobber: `rax rcx rdx rsi rdi r8-r11` and every XMM register.
pub const CALLER_SAVED: RegSet = RegSet::EMPTY
    .with(Gpr::RAX.code())
    .with(Gpr::RCX.code())
    .with(Gpr::RDX.code())
    .with(Gpr::RSI.code())
    .with(Gpr::RDI.code())
    .with(Gpr::R8.code())
    .with(Gpr::R9.code())
    .with(Gpr::R10.code())
    .with(Gpr::R11.code())
    .union(ALL_FPRS);
/// Registers a System V call preserves: `rbx rbp r12-r15` (and `rsp`).
pub const CALLEE_SAVED: RegSet = ALL_GPRS.minus(CALLER_SAVED).without(Gpr::RSP.code());
/// Allocatable registers that survive helper calls: `rbp r13 r14 r15`.
pub const ALLOCATABLE_CALLEE_SAVED: RegSet = ALLOCATABLE.intersect(CALLEE_SAVED);
/// Allocatable registers a helper call clobbers (the call's scratch set).
pub const SCRATCH: RegSet = ALLOCATABLE.intersect(CALLER_SAVED);

/// Integer argument registers of a System V call, in order.
pub const ARG_GPRS: [Gpr; 6] = [Gpr::RDI, Gpr::RSI, Gpr::RDX, Gpr::RCX, Gpr::R8, Gpr::R9];
/// Floating-point argument registers of a System V call, in order.
pub const ARG_FPRS: [Xmm; 8] = [
    Xmm::XMM0,
    Xmm::XMM1,
    Xmm::XMM2,
    Xmm::XMM3,
    Xmm::XMM4,
    Xmm::XMM5,
    Xmm::XMM6,
    Xmm::XMM7,
];
/// The integer result register.
pub const RET_GPR: Gpr = Gpr::RAX;
/// The second integer result register (128-bit or pair results).
pub const RET_GPR2: Gpr = Gpr::RDX;
/// The floating-point result register.
pub const RET_FPR: Xmm = Xmm::XMM0;
/// `rsp` alignment required at every `call` instruction (before the return address push).
///
/// Trace `rsp` satisfies it already; stack arguments (a seventh integer argument and beyond)
/// are stored into spill slots below the call rather than pushed. Helpers are never
/// variadic, so `al` need not hold the vector-register count.
pub const CALL_STACK_ALIGN: u64 = 16;

/// Byte offset of `ExitState.gpr` (§7.3).
pub const EXIT_GPR_OFFSET: usize = 0;
/// Byte offset of `ExitState.fpr` (§7.3).
pub const EXIT_FPR_OFFSET: usize = 256;
/// Size of `ExitState` (§7.3).
pub const EXIT_STATE_SIZE: usize = 512;
/// Size of one spill slot; slot `i` is `[rsp + 8 * i]`.
pub const SPILL_SLOT_BYTES: usize = 8;
/// The `ExitState.gpr` index holding the trace's `rsp` (the spill base) at the exit.
pub const SP_INDEX: usize = 4;
/// Size of one exit stub: `push imm32 k` (5 bytes) + `jmp rel32 common` (5 bytes).
pub const EXIT_STUB_BYTES: usize = 10;

/// The `ExitState` byte offset of register number `reg` (GPR 0-15 or XMM 32-47).
pub const fn exit_offset(reg: u8) -> usize {
    if reg >= 32 {
        EXIT_FPR_OFFSET + 8 * (reg as usize - 32)
    } else {
        EXIT_GPR_OFFSET + 8 * reg as usize
    }
}

/// Whether a `rel32` branch or RIP-relative operand ending at `from` reaches `to`.
pub const fn rel32_reaches(from: u64, to: u64) -> bool {
    let distance = to.wrapping_sub(from) as i64;
    distance as i32 as i64 == distance
}

/// Proof that the CPU running the generated code supports SSE4.1 (`roundsd`).
///
/// Obtained from [`CpuFeatures::sse41`]; the encoder's `roundsd` methods require it, so the
/// backend cannot emit SSE4.1 code without consulting the feature flags. SSE2 is part of the
/// x86-64 baseline and needs no check.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Sse41(());

/// Proof that the CPU running the generated code supports FMA3 (`vfmsub231sd`).
///
/// Obtained from [`CpuFeatures::fma3`]; the encoder's fused multiply methods require it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Fma(());

/// Proof that the CPU running the generated code supports BMI1 (`blsr`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Bmi1(());

/// Proof that the CPU running the generated code supports BMI2 (`shlx`, `shrx`, `sarx`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Bmi2(());

/// Proof that the CPU running the generated code supports `popcnt`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Popcnt(());

/// Proof that the CPU running the generated code supports `lzcnt` (ABM / LZCNT).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Lzcnt(());

/// Optional instruction-set extensions of the CPU the generated code will run on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct CpuFeatures {
    /// SSE4.1 (`roundsd` for `floor`, `ceil` and `trunc`).
    pub sse4_1: bool,
    /// FMA3 with AVX (the fused multiply of `MULERR`).
    pub fma: bool,
    /// BMI1 (clear the lowest set bit of the allocation cursor).
    pub bmi1: bool,
    /// BMI2 (three-operand raw integer shifts).
    pub bmi2: bool,
    /// POPCNT (population count).
    pub popcnt: bool,
    /// LZCNT (leading zero count).
    pub lzcnt: bool,
}

impl CpuFeatures {
    /// The baseline (SSE2 only).
    pub const BASELINE: Self = Self {
        sse4_1: false,
        fma: false,
        bmi1: false,
        bmi2: false,
        popcnt: false,
        lzcnt: false,
    };

    /// The features of the running CPU; the baseline on non-x86-64 hosts.
    #[cfg_attr(
        not(target_arch = "x86_64"),
        expect(clippy::missing_const_for_fn, reason = "only x86-64 hosts query CPUID")
    )]
    pub fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            Self {
                sse4_1: std::arch::is_x86_feature_detected!("sse4.1"),
                // (The VEX encoding needs the OS to keep the AVX state: `avx` says it does.)
                fma: std::arch::is_x86_feature_detected!("fma")
                    && std::arch::is_x86_feature_detected!("avx"),
                // VEX-encoded BMI instructions use only GPRs and need no AVX state.
                bmi1: std::arch::is_x86_feature_detected!("bmi1"),
                bmi2: std::arch::is_x86_feature_detected!("bmi2"),
                popcnt: std::arch::is_x86_feature_detected!("popcnt"),
                lzcnt: std::arch::is_x86_feature_detected!("lzcnt"),
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Self::BASELINE
        }
    }

    /// The SSE4.1 capability, when available.
    pub const fn sse41(self) -> Option<Sse41> {
        if self.sse4_1 { Some(Sse41(())) } else { None }
    }

    /// The FMA3 capability, when available.
    pub const fn fma3(self) -> Option<Fma> {
        if self.fma { Some(Fma(())) } else { None }
    }

    /// The BMI1 capability, when available.
    pub const fn bmi1(self) -> Option<Bmi1> {
        if self.bmi1 { Some(Bmi1(())) } else { None }
    }

    /// The BMI2 capability, when available.
    pub const fn bmi2(self) -> Option<Bmi2> {
        if self.bmi2 { Some(Bmi2(())) } else { None }
    }

    /// The POPCNT capability, when available.
    pub const fn popcnt(self) -> Option<Popcnt> {
        if self.popcnt { Some(Popcnt(())) } else { None }
    }

    /// The LZCNT capability, when available.
    pub const fn lzcnt(self) -> Option<Lzcnt> {
        if self.lzcnt { Some(Lzcnt(())) } else { None }
    }
}
