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

/// Whether the host's backend assembles `POPCNT`: always on `AArch64` (`cnt`/`addv`), with the
/// x86-64 `POPCNT` feature otherwise.
#[must_use]
pub fn popcnt() -> bool {
    if cfg!(target_arch = "aarch64") {
        true
    } else {
        isa::x64::CpuFeatures::detect().popcnt().is_some()
    }
}

/// Bytes of one numbered exit stub in host machine code.
pub const EXIT_STUB_BYTES: usize = cfg_select! {
    target_arch = "aarch64" => arm64::EXIT_STUB_BYTES,
    _ => x64::EXIT_STUB_BYTES,
};
