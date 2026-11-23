//! Target CPU capabilities for safe optional instruction selection.

/// Proof that the CPU running the generated code supports SSE4.1 (`roundsd`).
///
/// Obtained from [`CpuFeatures::sse41`]; the encoder's `roundsd` methods require it, so the
/// backend cannot emit SSE4.1 code without consulting the feature flags. SSE2 is part of the
/// x86-64 baseline and needs no check.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Sse41(());

/// Proof that AVX is available and the operating system preserves the YMM register state.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Avx(());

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
    /// AVX with OS support for the extended register state.
    pub avx: bool,
    /// FMA3 hardware support; [`Self::fma3`] also requires AVX.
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
        avx: false,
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
                sse4_1: std::arch::is_x86_feature_detected!("sse4.1")
                    && std::arch::is_x86_feature_detected!("ssse3")
                    && std::arch::is_x86_feature_detected!("sse3"),
                avx: std::arch::is_x86_feature_detected!("avx"),
                fma: std::arch::is_x86_feature_detected!("fma"),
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

    /// The AVX capability, when available.
    pub const fn avx(self) -> Option<Avx> {
        if self.avx { Some(Avx(())) } else { None }
    }

    /// The FMA3 capability, when available.
    pub const fn fma3(self) -> Option<Fma> {
        if self.avx && self.fma {
            Some(Fma(()))
        } else {
            None
        }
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
