//! Reservations incrementally populated by the trace JIT.

/// The host's mapping primitives.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
    use core::ffi::c_void;
    use core::ptr::NonNull;
    use std::io;

    /// The page size.
    pub use super::super::page_size;

    /// Reserves `size` bytes of address space, inaccessible until [`commit`]ted.
    pub fn reserve(size: usize) -> io::Result<NonNull<u8>> {
        super::super::allocate(size, super::super::Access::Reserved)
    }

    /// Maps `[base + offset, base + offset + len)` of a reservation with `MAP_JIT` (read,
    /// write and execute; this thread's `pthread_jit_write_protect_np` state decides which
    /// of write and execute applies). `MAP_JIT` refuses `MAP_FIXED`, so the range is
    /// unmapped and mapped again with its address as the hint. On failure, the flag tells
    /// whether the range is still reserved (another thread may have mapped into it).
    ///
    /// # Safety
    /// The range lies in a reservation from [`reserve`] and holds nothing.
    pub unsafe fn commit(
        base: NonNull<u8>,
        offset: usize,
        len: usize,
    ) -> Result<(), (io::Error, bool)> {
        /// Maps `len` bytes at the hint `at`; the address the kernel chose, or the error.
        fn map_at(at: *mut c_void, len: usize, prot: i32, flags: i32) -> io::Result<*mut c_void> {
            // SAFETY: an anonymous private mapping without `MAP_FIXED`: nothing is replaced.
            let got = unsafe {
                libc::mmap(
                    at,
                    len,
                    prot,
                    libc::MAP_PRIVATE | libc::MAP_ANON | flags,
                    -1,
                    0,
                )
            };
            if got == libc::MAP_FAILED {
                Err(io::Error::last_os_error())
            } else {
                Ok(got)
            }
        }
        // SAFETY: caller contract.
        let at = unsafe { base.as_ptr().add(offset) }.cast::<c_void>();
        // SAFETY: the range is this reservation's (caller contract).
        if unsafe { libc::munmap(at, len) } != 0 {
            return Err((io::Error::last_os_error(), true));
        }
        let rwx = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        let error = match map_at(at, len, rwx, libc::MAP_JIT) {
            Ok(got) if got == at => return Ok(()),
            Ok(got) => {
                // SAFETY: the mapping just made elsewhere.
                unsafe { libc::munmap(got, len) };
                io::Error::other("the machine-code reservation was taken")
            }
            Err(error) => error,
        };
        // Reserve the range again if it is still free.
        let kept = match map_at(at, len, libc::PROT_NONE, 0) {
            Ok(got) if got == at => true,
            Ok(got) => {
                // SAFETY: the mapping just made elsewhere.
                unsafe { libc::munmap(got, len) };
                false
            }
            Err(_) => false,
        };
        Err((error, kept))
    }

    /// Switches this thread between writing (`writable`) and executing `MAP_JIT` memory.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is shared with the mprotect version, which can fail"
    )]
    pub unsafe fn protect(_base: NonNull<u8>, _size: usize, writable: bool) -> io::Result<()> {
        // SAFETY: changes only this thread's view of `MAP_JIT` memory.
        unsafe { libc::pthread_jit_write_protect_np(i32::from(!writable)) };
        Ok(())
    }

    /// Invalidates the instruction cache for `[start, start + len)`.
    ///
    /// # Safety
    /// The range lies inside a mapping.
    pub unsafe fn flush_icache(start: *mut u8, len: usize) {
        if let Some(start) = NonNull::new(start) {
            // SAFETY: the caller supplies the live mapped code range.
            let _ = unsafe { super::super::flush_instruction_cache(start, len) };
        }
    }

    /// Unmaps part of the area.
    ///
    /// # Safety
    /// `base`/`size` describe a range from [`reserve`], unmapped once.
    pub unsafe fn unmap(base: NonNull<u8>, size: usize) {
        // SAFETY: caller owns the range and gives up access.
        let _ = unsafe { super::super::release(base, size) };
    }
}

/// The host's mapping primitives.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod platform {
    use core::ptr::NonNull;
    use std::io;

    /// The page size.
    pub use super::super::page_size;

    /// Maps `size` bytes read-execute at once (nothing written yet): an untouched private
    /// mapping costs nothing at `fork` here, so [`commit`] has nothing left to do.
    pub fn reserve(size: usize) -> io::Result<NonNull<u8>> {
        let base = super::super::allocate(size, super::super::Access::ReadExecute)?;
        #[cfg(target_os = "linux")]
        // SAFETY: advisory on the freshly created mapping.
        unsafe {
            libc::madvise(base.as_ptr().cast(), size, libc::MADV_NOHUGEPAGE)
        };
        Ok(base)
    }

    /// Nothing: [`reserve`] mapped the whole area.
    ///
    /// # Safety
    /// None (the signature matches the macOS arm64 version).
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature is shared with the MAP_JIT version, which can fail"
    )]
    pub const unsafe fn commit(
        _base: NonNull<u8>,
        _offset: usize,
        _len: usize,
    ) -> Result<(), (io::Error, bool)> {
        Ok(())
    }

    /// Makes the usable area read-write (`writable`) or read-execute.
    pub unsafe fn protect(base: NonNull<u8>, size: usize, writable: bool) -> io::Result<()> {
        use super::super::Access;
        let access = if writable {
            Access::ReadWrite
        } else {
            Access::ReadExecute
        };
        // SAFETY: the caller owns the region and serializes code writes.
        unsafe { super::super::protect(base, size, access) }
    }

    /// Makes the data cache's view of `[start, start + len)` visible to instruction fetch.
    ///
    /// # Safety
    /// The range lies inside a mapping.
    pub unsafe fn flush_icache(start: *mut u8, len: usize) {
        if let Some(start) = NonNull::new(start) {
            // SAFETY: the caller supplies the live mapped code range.
            let _ = unsafe { super::super::flush_instruction_cache(start, len) };
        }
    }

    /// Unmaps part of the area.
    ///
    /// # Safety
    /// `base`/`size` describe a range from [`reserve`], unmapped once.
    pub unsafe fn unmap(base: NonNull<u8>, size: usize) {
        // SAFETY: caller owns the range and gives up access.
        let _ = unsafe { super::super::release(base, size) };
    }
}

pub use platform::{commit, flush_icache, page_size, protect, reserve, unmap};
