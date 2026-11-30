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
    ///
    /// One probe of the operating system per process, cached: `std_detect`'s first use reads
    /// every feature it knows (dozens of `sysctl` calls on macOS, about 60 µs of the first
    /// trace compile) where only CSSC matters.
    #[cfg_attr(
        not(target_arch = "aarch64"),
        expect(clippy::missing_const_for_fn, reason = "only AArch64 hosts query CSSC")
    )]
    pub fn detect() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            static CSSC: std::sync::LazyLock<bool> = std::sync::LazyLock::new(probe_cssc);
            Self { cssc: *CSSC }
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

/// Whether the CPU implements `FEAT_CSSC`: macOS's `hw.optional.arm.FEAT_CSSC` sysctl.
#[cfg(all(target_arch = "aarch64", target_vendor = "apple"))]
fn probe_cssc() -> bool {
    use core::ffi::{c_char, c_int, c_void};
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> c_int;
    }
    let mut value: u32 = 0;
    let mut len = size_of::<u32>();
    // SAFETY: a NUL-terminated name, an output buffer of `len` bytes, no new value.
    let status = unsafe {
        sysctlbyname(
            c"hw.optional.arm.FEAT_CSSC".as_ptr(),
            (&raw mut value).cast(),
            &raw mut len,
            core::ptr::null_mut(),
            0,
        )
    };
    status == 0 && value != 0
}

/// Whether the CPU implements `FEAT_CSSC`: Linux's `HWCAP2_CSSC` in the auxiliary vector.
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
fn probe_cssc() -> bool {
    use core::ffi::c_ulong;
    /// `AT_HWCAP2` (`<elf.h>`).
    const AT_HWCAP2: c_ulong = 26;
    /// `HWCAP2_CSSC` (`<asm/hwcap.h>`).
    const HWCAP2_CSSC: c_ulong = 1 << 34;
    unsafe extern "C" {
        fn getauxval(kind: c_ulong) -> c_ulong;
    }
    // SAFETY: `getauxval` reads the process's auxiliary vector; an unknown type returns 0.
    unsafe { getauxval(AT_HWCAP2) & HWCAP2_CSSC != 0 }
}

/// Other `AArch64` hosts: no probe, the baseline.
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple"), not(target_os = "linux")))]
const fn probe_cssc() -> bool {
    false
}

#[cfg(test)]
mod tests {
    /// The one-feature probe reads what `std_detect`'s full detection reads.
    #[test]
    #[cfg(all(target_arch = "aarch64", any(target_vendor = "apple", target_os = "linux")))]
    fn the_cssc_probe_agrees_with_std_detect() {
        assert_eq!(super::CpuFeatures::detect().cssc, std::arch::is_aarch64_feature_detected!("cssc"));
    }
}
