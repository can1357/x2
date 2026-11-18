//! `AArch64` registers, register sets and trace calling convention.
//!
//! The supported ABIs are AAPCS64 (Linux) and Apple's arm64 variant (macOS). Register numbers
//! follow `docs/contracts/jit-ir.md` §7.1: `x0`-`x30` are 0-30, 31 is `sp`/the zero register
//! (never a value register), `d0`-`d31` are 32-63. A register set ([`RegSet`]) has bit `n` for
//! register `n`.
//!
//! Inside a trace `x19` holds BASE and `x20` holds TH (both callee-saved, so helper calls keep
//! them). `x16` and `x17` are the scratch registers for exit stubs, helper calls
//! (`movz`/`movk x17` + `blr x17`) and any instruction the backend must split (LuaJIT's
//! `RID_TMP`); the zero register (`xzr`, LuaJIT's `RID_ZERO`) supplies constant 0. `x18` is the
//! platform register, reserved on Darwin and never touched. `x29` stays the frame pointer of
//! `x2_jit_enter` so profilers and debuggers can unwind through trace code; `x30` is only
//! written by `bl`/`blr` (helper calls, exit stubs) since traces never return. There is no FP
//! scratch register: every `d` register is allocatable, and the FP constant 0 comes from
//! `movi`/`fmov` from `xzr`.
//!
//! `sp` points at spill slot 0 for the whole trace and is 16-byte aligned, as AAPCS64 requires
//! at every call; traces never store below `sp` (Darwin has no red zone guarantee for JIT code
//! and the exit stubs store `lr` at `[sp]`, which is spill slot 0).
//!
//! Darwin differences from AAPCS64 that matter for helper calls: `x18` is reserved; arguments
//! narrower than 32 bits are sign- or zero-extended to 32 bits by the caller; stack arguments
//! are packed at their natural size rather than in 8-byte slots; variadic arguments always go
//! on the stack (helpers are never variadic, and take at most eight integer and eight FP
//! arguments, so no stack arguments are passed).
//!
//! Branch ranges: `b`/`bl` ±128 MiB, `b.cond`/`cbz`/`cbnz`/`adr`/literal loads ±1 MiB,
//! `tbz`/`tbnz` ±32 KiB, `adrp` ±4 GiB. Helpers and the exit handler beyond ±128 MiB of the
//! mcode area are reached through `x17` (`ldr x17, literal` or `movz`/`movk`) and `blr`.

use crate::emit::arm64::{B_RANGE, BCOND_RANGE, Fpr, Gpr, TB_RANGE};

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

    /// The inclusive range of register numbers `first..=last`.
    pub const fn range(first: u8, last: u8) -> Self {
        let width = last - first + 1;
        let bits = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        Self(bits << first)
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

/// The contract number of `x<n>` (`n`).
pub const fn gpr_number(gpr: Gpr) -> Option<u8> {
    gpr.number()
}

/// The contract number of `fpr` (32 + its encoding).
pub const fn fpr_number(fpr: Fpr) -> u8 {
    32 + fpr.code() as u8
}

/// The GPR numbered `reg` (0-30); 31 and above are not value registers.
pub const fn gpr_of(reg: u8) -> Option<Gpr> {
    Gpr::x(reg)
}

/// The FP register numbered `reg` (32-63).
pub const fn fpr_of(reg: u8) -> Option<Fpr> {
    if reg >= 32 { Fpr::d(reg - 32) } else { None }
}

/// Whether register number `reg` names an FP register.
pub const fn is_fpr(reg: u8) -> bool {
    reg >= 32
}

/// The register holding the interpreter's frame base (`BASE`) inside traces.
pub const BASE: Gpr = Gpr::X19;
/// The register holding the current thread (`TH`) inside traces.
pub const TH: Gpr = Gpr::X20;
/// The first scratch register (exit stubs, split instructions; LuaJIT's `RID_TMP`).
pub const TMP: Gpr = Gpr::X16;
/// The second scratch register: helper-call target (`blr x17`) and far exit-handler calls.
pub const TMP2: Gpr = Gpr::X17;
/// The zero register (constant 0 source; LuaJIT's `RID_ZERO`).
pub const ZERO: Gpr = Gpr::ZR;
/// The stack pointer; it points at spill slot 0 for the whole trace.
pub const SP: Gpr = Gpr::SP;
/// The frame pointer of `x2_jit_enter`, never allocated.
pub const FP: Gpr = Gpr::FP;
/// The link register, written only by calls.
pub const LR: Gpr = Gpr::LR;
/// The Darwin platform register, never touched.
pub const PLATFORM: Gpr = Gpr::X18;

/// Every GPR number 0-30.
pub const ALL_GPRS: RegSet = RegSet::range(0, 30);
/// Every FP register number 32-63.
pub const ALL_FPRS: RegSet = RegSet::range(32, 63);

/// Registers that never hold trace values: `x16`-`x20`, `x29`, `x30` and 31 (`sp`/`xzr`).
pub const RESERVED: RegSet = RegSet::range(16, 20).with(29).with(30).with(31);

/// Allocatable GPRs: `x0`-`x15`, `x21`-`x28` (24 registers).
pub const ALLOCATABLE_GPRS: RegSet = ALL_GPRS.minus(RESERVED);
/// Allocatable FP registers: `d0`-`d31`.
pub const ALLOCATABLE_FPRS: RegSet = ALL_FPRS;
/// Every allocatable register.
pub const ALLOCATABLE: RegSet = ALLOCATABLE_GPRS.union(ALLOCATABLE_FPRS);

/// Registers a call may clobber: `x0`-`x17`, `x30`, `d0`-`d7` and `d16`-`d31` (`d8`-`d15`
/// keep only their low 64 bits, which is all a trace uses).
pub const CALLER_SAVED: RegSet = RegSet::range(0, 17)
    .with(30)
    .union(RegSet::range(32, 39))
    .union(RegSet::range(48, 63));
/// Registers a call preserves: `x19`-`x29` and `d8`-`d15` (and `sp`).
pub const CALLEE_SAVED: RegSet = RegSet::range(19, 29).union(RegSet::range(40, 47));
/// Allocatable registers that survive helper calls: `x21`-`x28`, `d8`-`d15`.
pub const ALLOCATABLE_CALLEE_SAVED: RegSet = ALLOCATABLE.intersect(CALLEE_SAVED);
/// Allocatable registers a helper call clobbers (the call's scratch set).
pub const SCRATCH: RegSet = ALLOCATABLE.intersect(CALLER_SAVED);

/// Integer argument registers, in order.
pub const ARG_GPRS: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
/// Floating-point argument registers (`d0`-`d7`), in order.
pub const ARG_FPRS: [u8; 8] = [32, 33, 34, 35, 36, 37, 38, 39];
/// The integer result register (`x0`).
pub const RET_GPR: u8 = 0;
/// The second integer result register (`x1`, 128-bit or pair results).
pub const RET_GPR2: u8 = 1;
/// The floating-point result register (`d0`).
pub const RET_FPR: u8 = 32;
/// `sp` alignment required at every call.
pub const CALL_STACK_ALIGN: u64 = 16;

/// Byte offset of `ExitState.gpr` (§7.3).
pub const EXIT_GPR_OFFSET: usize = 0;
/// Byte offset of `ExitState.fpr` (§7.3).
pub const EXIT_FPR_OFFSET: usize = 256;
/// Size of `ExitState` (§7.3).
pub const EXIT_STATE_SIZE: usize = 512;
/// Size of one spill slot; slot `i` is `[sp + 8 * i]` (slot 0 is the exit stubs' `lr`).
pub const SPILL_SLOT_BYTES: usize = 8;
/// The `ExitState.gpr` index holding the trace's `sp` (the spill base) at the exit.
pub const SP_INDEX: usize = 31;
/// Size of one exit stub (`bl common`).
pub const EXIT_STUB_BYTES: usize = 4;
/// Bytes from `common` to stub 0 with the near handler call: `str lr, [sp]`,
/// `bl handler`, then the `trace_id` and `nexits` data words.
pub const EXIT_COMMON_BYTES: usize = 16;
/// Bytes from `common` to stub 0 with the far handler call: `str lr, [sp]`,
/// `ldr x17, literal`, `blr x17`, then `trace_id` and `nexits` (the 8-byte literal follows the
/// stubs).
pub const EXIT_COMMON_FAR_BYTES: usize = 20;

/// The `ExitState` byte offset of register number `reg` (GPR 0-31 or FP 32-63).
pub const fn exit_offset(reg: u8) -> usize {
    if reg >= 32 {
        EXIT_FPR_OFFSET + 8 * (reg as usize - 32)
    } else {
        EXIT_GPR_OFFSET + 8 * reg as usize
    }
}

/// The exit number of a handler entry: `([sp] - (lr + 12)) / 4`, where `lr` is the address of
/// the `trace_id` word and `saved_lr` the `[sp]` value (stub `k`'s address + 4).
pub const fn exit_number(lr: u64, saved_lr: u64) -> u64 {
    saved_lr.wrapping_sub(lr.wrapping_add(12)) / 4
}

const fn reaches(from: u64, to: u64, range: i64) -> bool {
    let distance = to.wrapping_sub(from) as i64;
    distance % 4 == 0 && distance >= -range && distance < range
}

/// Whether a `b`/`bl` at `from` reaches `to`.
pub const fn b_reaches(from: u64, to: u64) -> bool {
    reaches(from, to, B_RANGE)
}

/// Whether a `b.cond`/`cbz`/`cbnz` (or literal load) at `from` reaches `to`.
pub const fn bcond_reaches(from: u64, to: u64) -> bool {
    reaches(from, to, BCOND_RANGE)
}

/// Whether a `tbz`/`tbnz` at `from` reaches `to`.
pub const fn tb_reaches(from: u64, to: u64) -> bool {
    reaches(from, to, TB_RANGE)
}

/// Proof that the target supports the Common Short Sequence Compression instructions.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Cssc(());

/// Optional instruction-set extensions of the CPU the generated code will run on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct CpuFeatures {
    /// `FEAT_CSSC` (scalar signed integer `smin` and `smax`).
    pub cssc: bool,
}

impl CpuFeatures {
    /// Baseline `AArch64` without optional extensions.
    pub const BASELINE: Self = Self { cssc: false };

    /// The features of the running CPU; the baseline on non-AArch64 hosts.
    #[cfg_attr(
        not(target_arch = "aarch64"),
        expect(clippy::missing_const_for_fn, reason = "only AArch64 hosts query CSSC")
    )]
    pub fn detect() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Self {
                cssc: std::arch::is_aarch64_feature_detected!("cssc"),
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            Self::BASELINE
        }
    }

    /// The CSSC capability, when available.
    pub const fn cssc(self) -> Option<Cssc> {
        if self.cssc { Some(Cssc(())) } else { None }
    }
}
