//! Page allocation and protection. Callers own mapping policy and track live ranges.

use std::io;
use std::ptr::NonNull;

/// Access allowed to a page range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Reserved address space with no accessible pages.
    Reserved,
    /// Readable and writable pages.
    ReadWrite,
    /// Readable and executable pages.
    ReadExecute,
}

/// OS page size in bytes. On x86, the base page is always 4 KiB.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
pub const fn page_size() -> usize {
    0x1000
}

/// Maps zero-filled pages at a system-selected address.
pub use platform::allocate;
/// Maps pages with an advisory address hint, without replacing any mapping.
#[cfg(unix)]
pub use platform::allocate_near;
/// OS page size in bytes, queried once on platforms with variable page sizes.
#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub use platform::page_size;
/// Changes access to pages in an owned allocation.
pub use platform::protect;
/// Releases a whole allocation (partial ranges are allowed only on Unix).
pub use platform::release;
/// Commits reserved pages read/write, preserving previously committed contents.
///
/// # Safety
/// Caller owns the page-aligned range and synchronizes access.
pub unsafe fn commit(base: NonNull<u8>, len: usize) -> io::Result<()> {
    // SAFETY: caller owns the page-aligned reservation and synchronizes access.
    unsafe { platform::commit(base, len) }
}
/// Incrementally populated native code reservations.
pub mod slab;
/// Returns physical pages while retaining their address reservation.
pub use platform::discard;
/// Publishes generated code to the processor's instruction cache.
pub use platform::flush_instruction_cache;

#[cfg(windows)]
/// Windows placement policy for aligned allocations within a bounded address range.
pub use platform::allocate_below;

/// Maps writable scratch pages on Unix, deferring backing allocation to first touch.
#[cfg(unix)]
pub fn allocate_lazy_read_write(len: usize) -> io::Result<NonNull<u8>> {
    // SAFETY: requests a fresh private mapping, without an address constraint.
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let base = NonNull::new(raw.cast()).ok_or_else(|| io::Error::other("mmap returned null"))?;
    #[cfg(target_os = "linux")]
    // SAFETY: advisory on a fresh mapping; scratch chunks are smaller than huge pages.
    unsafe {
        libc::madvise(raw, len, libc::MADV_NOHUGEPAGE)
    };
    Ok(base)
}

/// Asks Linux not to back an owned mapping with transparent huge pages, so that only the pages
/// touched become resident.
///
/// # Safety
/// The caller owns the page-aligned range.
#[cfg(target_os = "linux")]
pub unsafe fn avoid_huge_pages(base: NonNull<u8>, len: usize) {
    // SAFETY: advisory on a range the caller owns; failure only leaves huge pages allowed.
    unsafe { libc::madvise(base.as_ptr().cast(), len, libc::MADV_NOHUGEPAGE) };
}

/// Tells Unix that the contents of an owned mapping are no longer needed.
/// Linux guarantees zeroes on its next touch; other Unix callers must not assume this.
///
/// # Safety
/// The caller owns the page-aligned range and relinquishes its contents.
#[cfg(unix)]
pub unsafe fn advise_unused(base: NonNull<u8>, len: usize) -> io::Result<()> {
    // SAFETY: the caller owns the range and no references to its contents survive.
    if unsafe { libc::madvise(base.as_ptr().cast(), len, libc::MADV_DONTNEED) } != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Allocates `usable` writable bytes followed by one inaccessible guard page.
/// `usable` is a multiple of the OS page size. Returns the base and total reserved length.
pub fn allocate_guarded(usable: usize, markers: bool) -> io::Result<(NonNull<u8>, usize)> {
    let size = usable
        .checked_add(page_size())
        .ok_or_else(|| io::Error::other("guarded mapping is too large"))?;
    #[cfg(windows)]
    let access = Access::Reserved;
    #[cfg(unix)]
    let access = Access::ReadWrite;
    let base = allocate(size, access)?;
    #[cfg(windows)]
    let prepared = {
        let _ = markers;
        // SAFETY: the usable prefix belongs to this private reservation. Leave the
        // guard uncommitted rather than spending commit charge on inaccessible memory.
        unsafe { commit(base, usable) }
    };
    #[cfg(unix)]
    // SAFETY: the last page lies inside the private mapping and has no users.
    let prepared = unsafe { guard_page(base.add(usable), markers) };
    if let Err(error) = prepared {
        // SAFETY: this mapping has not been published.
        let _ = unsafe { release(base, size) };
        return Err(error);
    }
    Ok((base, size))
}

/// Makes an owned page inaccessible; Linux can use an in-place guard marker.
///
/// # Safety
/// The caller owns the page and no references to it survive.
#[cfg(unix)]
unsafe fn guard_page(base: NonNull<u8>, markers: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if markers && GUARD_MARKERS.load(std::sync::atomic::Ordering::Relaxed) != 2 {
        // SAFETY: the page is owned and page-aligned. 102 is MADV_GUARD_INSTALL.
        let guarded = unsafe { libc::madvise(base.as_ptr().cast(), page_size(), 102) } == 0;
        GUARD_MARKERS.store(
            if guarded { 1 } else { 2 },
            std::sync::atomic::Ordering::Relaxed,
        );
        if guarded {
            return Ok(());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = markers;
    // SAFETY: access has been relinquished by the caller.
    unsafe { protect(base, page_size(), Access::Reserved) }
}

#[cfg(target_os = "linux")]
static GUARD_MARKERS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether this process has installed a Linux guard marker successfully.
#[cfg(target_os = "linux")]
pub fn guard_markers_available() -> bool {
    GUARD_MARKERS.load(std::sync::atomic::Ordering::Relaxed) == 1
}

/// Discards an owned range and makes it readable, writable, and zero-filled again.
///
/// # Safety
/// The caller owns the page-aligned range and retains no references into its contents.
pub unsafe fn reset_read_write(base: NonNull<u8>, len: usize) -> io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: discarding private anonymous read/write pages zero-fills them.
        unsafe { advise_unused(base, len) }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // SAFETY: MAP_FIXED replaces only pages relinquished by the caller. One syscall
        // keeps the range writable if it fails.
        let raw = unsafe {
            libc::mmap(
                base.as_ptr().cast(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(windows)]
    {
        // SAFETY: the entire range is owned and no references survive the reset.
        unsafe {
            discard(base, len)?;
            commit(base, len)
        }
    }
}

/// Allocates an untouched `MAP_JIT` slab without changing the calling thread's W^X
/// mode. Writers open a thread-local write window only for the range being populated.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn allocate_jit_slab(len: usize) -> io::Result<NonNull<u8>> {
    // SAFETY: this requests a fresh private mapping and replaces no existing pages.
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_JIT,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    NonNull::new(raw.cast()).ok_or_else(|| io::Error::other("mmap returned null"))
}

/// Allocates a private writable code region for a single write followed by [`seal_code`].
/// On Apple silicon the caller must write and seal on the same thread.
pub fn allocate_code(len: usize) -> io::Result<NonNull<u8>> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let base = allocate_jit_slab(len)?;
        // SAFETY: changes W^X access of only the calling thread's JIT mappings.
        unsafe { libc::pthread_jit_write_protect_np(0) };
        Ok(base)
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let base = allocate(len, Access::ReadWrite)?;
        #[cfg(target_os = "linux")]
        // SAFETY: the range is a fresh mapping of len bytes; this is an advisory hint.
        unsafe {
            libc::madvise(base.as_ptr().cast(), len, libc::MADV_NOHUGEPAGE)
        };
        Ok(base)
    }
}

/// Selects execute (not write) access to all `MAP_JIT` pages on the calling thread.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn enable_jit_execution() {
    // SAFETY: changes only the calling thread's JIT permission.
    unsafe { libc::pthread_jit_write_protect_np(1) };
}

/// Makes written code executable. The caller retains the allocation on failure.
///
/// # Safety
/// `base` and `mapped_len` identify an owned code mapping; `code_len` is the written
/// prefix. On Apple silicon this must run on the same thread as the writes.
pub unsafe fn seal_code(base: NonNull<u8>, mapped_len: usize, code_len: usize) -> io::Result<()> {
    debug_assert!(code_len <= mapped_len);
    // SAFETY: caller owns and synchronizes the entire mapping through publication.
    unsafe {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        enable_jit_execution();
        #[cfg(windows)]
        protect(base, mapped_len, Access::ReadExecute)?;
        flush_instruction_cache(base, code_len)?;
        #[cfg(all(unix, not(all(target_os = "macos", target_arch = "aarch64"))))]
        protect(base, mapped_len, Access::ReadExecute)?;
    }
    Ok(())
}

#[cfg(unix)]
mod platform {
    use super::{Access, NonNull, io};

    /// Returns the cached OS page size.
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    pub fn page_size() -> usize {
        use std::sync::LazyLock;

        static PAGE: LazyLock<usize> = LazyLock::new(|| {
            // SAFETY: sysconf has no preconditions.
            usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
                .expect("sysconf(_SC_PAGESIZE)")
        });
        *PAGE
    }

    const fn protection(access: Access) -> libc::c_int {
        match access {
            Access::Reserved => libc::PROT_NONE,
            Access::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
            Access::ReadExecute => libc::PROT_READ | libc::PROT_EXEC,
        }
    }

    /// Maps zero-filled pages, reserving without swap commitment on Linux for `Reserved`.
    pub fn allocate(len: usize, access: Access) -> io::Result<NonNull<u8>> {
        allocate_near(0, len, access)
    }

    /// Maps pages, asking for `hint` without requiring it.
    pub fn allocate_near(hint: usize, len: usize, access: Access) -> io::Result<NonNull<u8>> {
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
        #[cfg(target_os = "linux")]
        let flags = flags
            | if access == Access::Reserved {
                libc::MAP_NORESERVE
            } else {
                0
            };
        // SAFETY: a null address asks the system for a fresh anonymous mapping.
        let raw = unsafe {
            libc::mmap(
                std::ptr::without_provenance_mut(hint),
                len,
                protection(access),
                flags,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(raw.cast()).ok_or_else(|| io::Error::other("mmap returned null"))
    }

    /// Commits pages read/write in an existing reservation.
    pub(super) unsafe fn commit(base: NonNull<u8>, len: usize) -> io::Result<()> {
        // SAFETY: the reservation belongs to the caller.
        unsafe { protect(base, len, Access::ReadWrite) }
    }

    /// Unmaps an owned, page-aligned range.
    ///
    /// # Safety
    /// Nothing can access the range after it is unmapped.
    pub unsafe fn release(base: NonNull<u8>, len: usize) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        // SAFETY: caller owns the range and relinquishes access.
        status(unsafe { libc::munmap(base.as_ptr().cast(), len) })
    }

    /// Applies page access to an owned, page-aligned range.
    ///
    /// # Safety
    /// No access to the range may conflict with the requested protection.
    pub unsafe fn protect(base: NonNull<u8>, len: usize, access: Access) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        // SAFETY: caller owns the range and synchronizes access.
        status(unsafe { libc::mprotect(base.as_ptr().cast(), len, protection(access)) })
    }

    /// Replaces an owned page range with a zero-filled inaccessible mapping.
    ///
    /// # Safety
    /// Caller owns the entire range; no references to its contents can survive this call.
    pub unsafe fn discard(base: NonNull<u8>, len: usize) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let flags = libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED;
        #[cfg(target_os = "linux")]
        let flags = flags | libc::MAP_NORESERVE;
        // SAFETY: MAP_FIXED can replace only the range the caller relinquished.
        let raw = unsafe { libc::mmap(base.as_ptr().cast(), len, libc::PROT_NONE, flags, -1, 0) };
        if raw == libc::MAP_FAILED {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Synchronizes newly written instructions with instruction fetch.
    ///
    /// # Safety
    /// The range must be mapped, readable and contain the published code only.
    #[cfg_attr(
        not(target_arch = "aarch64"),
        expect(
            clippy::missing_const_for_fn,
            reason = "the arm64 body runs cache maintenance instructions, so no target's version is const"
        )
    )]
    pub unsafe fn flush_instruction_cache(base: NonNull<u8>, len: usize) -> io::Result<()> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            unsafe extern "C" {
                fn sys_icache_invalidate(start: *mut core::ffi::c_void, len: usize);
            }
            // SAFETY: caller supplied the live instruction range.
            unsafe { sys_icache_invalidate(base.as_ptr().cast(), len) };
        }
        #[cfg(all(not(target_os = "macos"), target_arch = "aarch64"))]
        {
            use core::arch::asm;
            let ctr: u64;
            // SAFETY: CTR_EL0 is readable from user mode.
            unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
            let data_line = 4_usize << ((ctr >> 16) & 15);
            let instruction_line = 4_usize << (ctr & 15);
            let start = base.addr().get();
            let end = start + len;
            // SAFETY: the caller owns the mapped code, including affected cache lines.
            unsafe {
                for line in ((start & !(data_line - 1))..end).step_by(data_line) {
                    asm!("dc cvau, {}", in(reg) line, options(nostack));
                }
                asm!("dsb ish", options(nostack));
                for line in ((start & !(instruction_line - 1))..end).step_by(instruction_line) {
                    asm!("ic ivau, {}", in(reg) line, options(nostack));
                }
                asm!("dsb ish", "isb", options(nostack));
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        let _ = (base, len); // x86 instruction caches are coherent.
        Ok(())
    }

    fn status(code: libc::c_int) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
#[path = "memory/windows.rs"]
mod platform;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_pages_recommit_as_zero_without_moving_the_base() {
        let page = page_size();
        let base = allocate(2 * page, Access::Reserved).expect("reserve");
        // SAFETY: both pages are within the owned reservation. The second remains
        // inaccessible until first committed; it must survive resetting the first.
        unsafe {
            let second = base.add(page);
            commit(base, page).expect("commit first");
            commit(second, page).expect("commit second");
            base.as_ptr().write(17);
            second.as_ptr().write(23);
            discard(base, page).expect("discard first");
            commit(base, page).expect("recommit first");
            assert_eq!(base.as_ptr().read(), 0);
            assert_eq!(second.as_ptr().read(), 23);
            release(base, 2 * page).expect("release");
        }
    }
}
