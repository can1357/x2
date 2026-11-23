//! Register sets and calling conventions of the supported instruction sets.

pub mod arm64;
pub mod x64;

/// Whether the host's backend assembles `MULERR` (a fused multiply): always on `AArch64`,
/// with FMA3 on x86-64.
#[must_use]
pub fn fused_multiply() -> bool {
    if cfg!(target_arch = "aarch64") {
        true
    } else {
        isa::x64::CpuFeatures::detect().fma3().is_some()
    }
}
