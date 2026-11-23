//! Target CPU capabilities for safe optional instruction selection.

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
