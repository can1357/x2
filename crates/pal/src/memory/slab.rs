//! Reservations incrementally populated by the trace JIT.

/// The host's mapping primitives.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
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
    /// of write and execute applies).
    ///
    /// Darwin refuses `MAP_JIT | MAP_FIXED` (`EINVAL`), and
    /// unmapping the range to map it again at a hint leaves a hole another thread's mapping
    /// can take. So a fresh `MAP_JIT` chunk is mapped anywhere and copied over the range by
    /// `mach_vm_remap` with `VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE`: the kernel replaces the
    /// reserved pages under one map lock, and the copy of the untouched chunk keeps its
    /// per-thread write protection. On failure, the flag tells whether the range is still
    /// reserved (a failed remap is assumed to have released it).
    ///
    /// # Safety
    /// The range lies in a reservation from [`reserve`] and holds nothing.
    pub unsafe fn commit(
        base: NonNull<u8>,
        offset: usize,
        len: usize,
    ) -> Result<(), (io::Error, bool)> {
        /// `VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE` (`<mach/vm_statistics.h>`): place the copy
        /// at the given address, replacing the mappings there.
        const FIXED_OVERWRITE: i32 = 0x4000;
        /// `VM_INHERIT_COPY` (`<mach/vm_inherit.h>`), what `mmap` gives a private mapping.
        const INHERIT_COPY: u32 = 1;
        unsafe extern "C" {
            /// This task's port (`mach_task_self()`).
            static mach_task_self_: u32;
            /// `<mach/mach_vm.h>`; `copy` is a `boolean_t`.
            fn mach_vm_remap(
                target_task: u32,
                target_address: *mut u64,
                size: u64,
                mask: u64,
                flags: i32,
                src_task: u32,
                src_address: u64,
                copy: i32,
                cur_protection: *mut i32,
                max_protection: *mut i32,
                inheritance: u32,
            ) -> i32;
        }
        let rwx = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
        // SAFETY: an anonymous private mapping without an address: nothing is replaced.
        let chunk = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                rwx,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
                -1,
                0,
            )
        };
        if chunk == libc::MAP_FAILED {
            return Err((io::Error::last_os_error(), true));
        }
        // SAFETY: caller contract.
        let at = unsafe { base.as_ptr().add(offset) };
        let mut target = at.addr() as u64;
        let (mut current, mut max) = (0, 0);
        // SAFETY: the target range is this reservation's and holds nothing (caller contract);
        // the source is the untouched chunk mapped above, copied, not shared.
        let result = unsafe {
            mach_vm_remap(
                mach_task_self_,
                &raw mut target,
                len as u64,
                0,
                FIXED_OVERWRITE,
                mach_task_self_,
                chunk.addr() as u64,
                1,
                &raw mut current,
                &raw mut max,
                INHERIT_COPY,
            )
        };
        // SAFETY: the chunk mapped above; its copy, if any, lives on at `at`.
        unsafe { libc::munmap(chunk, len) };
        if result != libc::KERN_SUCCESS {
            return Err((
                io::Error::other(format!("mach_vm_remap of machine code failed ({result})")),
                false,
            ));
        }
        Ok(())
    }

    /// Switches this thread between writing (`writable`) and executing `MAP_JIT` memory.
    ///
    /// # Safety
    /// None of its own: the call changes only this thread's `MAP_JIT` view and touches no
    /// memory. The signature matches the mprotect version, whose caller must own
    /// `[base, base + size)` and serialize code writes with execution; callers meet that
    /// contract on every host.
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
    pub const unsafe fn commit(
        _base: NonNull<u8>,
        _offset: usize,
        _len: usize,
    ) -> Result<(), (io::Error, bool)> {
        Ok(())
    }

    /// Makes the usable area read-write (`writable`) or read-execute.
    ///
    /// # Safety
    /// `base`/`size` describe a range from [`reserve`] that the caller owns, and no thread
    /// executes code in it while it is writable or writes it while it is executable.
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
