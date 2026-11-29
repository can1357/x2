//! Reservations incrementally populated by the trace JIT.
//!
//! [`reserve`] returns the area's code view and the view its bytes are written through. They
//! are one mapping where a write window switches the protection ([`protect`]: macOS, Linux
//! without a usable `memfd`, other hosts). On Linux they are two views of one `memfd`, the
//! code view read-execute and the write view read-write, so no page is ever writable and
//! executable and opening a write window costs no system call. The shared file would carry
//! one process's writes into the other's code after `fork`, so each process gives an aliased
//! area a private copy of its file ([`realias`]) before writing it after a fork
//! ([`fork_generation`]).

/// The host's mapping primitives.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod platform {
    use core::ptr::NonNull;
    use std::io;

    /// The page size.
    pub use super::super::page_size;

    /// Reserves `size` bytes of address space, inaccessible until [`commit`]ted; code is
    /// written in place (`alias` has no effect).
    pub fn reserve(size: usize, _alias: bool) -> io::Result<(NonNull<u8>, NonNull<u8>)> {
        let base = super::super::allocate(size, super::super::Access::Reserved)?;
        Ok((base, base))
    }

    /// Always 0: no area is aliased here.
    pub const fn fork_generation() -> u64 {
        0
    }

    /// Never called: no area is aliased here.
    ///
    /// # Safety
    /// None (the signature matches the Linux version).
    pub const unsafe fn realias(
        _base: NonNull<u8>,
        write: NonNull<u8>,
        _size: usize,
        _from: usize,
    ) -> io::Result<NonNull<u8>> {
        Ok(write)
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

    /// Maps `size` bytes at once (nothing written yet): an untouched mapping costs nothing
    /// at `fork` here, so [`commit`] has nothing left to do. On Linux with `alias`, two views
    /// of a fresh `memfd` (code read-execute, write read-write); otherwise, or when the
    /// `memfd` cannot be mapped executable (`vm.memfd_noexec=2`, a sandbox), one private
    /// read-execute mapping written in place. On x86-64 Linux the code view goes within
    /// `rel32` reach of x2's own text when an address there is free ([`near`]).
    pub fn reserve(size: usize, alias: bool) -> io::Result<(NonNull<u8>, NonNull<u8>)> {
        #[cfg(target_os = "linux")]
        if alias && let Ok(views) = alias::map(size) {
            return Ok(views);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = alias;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let near = near::map(size, |at| {
            // SAFETY: a fresh private mapping at a free address (`MAP_FIXED_NOREPLACE`).
            let raw = unsafe {
                libc::mmap(
                    at.cast(),
                    size,
                    libc::PROT_READ | libc::PROT_EXEC,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            NonNull::new(raw.cast()).ok_or_else(|| io::Error::other("mmap returned null"))
        });
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let near = None;
        let base = match near {
            Some(base) => base,
            None => super::super::allocate(size, super::super::Access::ReadExecute)?,
        };
        #[cfg(target_os = "linux")]
        // SAFETY: advisory on the freshly created mapping.
        unsafe {
            libc::madvise(base.as_ptr().cast(), size, libc::MADV_NOHUGEPAGE)
        };
        Ok((base, base))
    }

    /// How many times this process (or an ancestor since the area was mapped) has
    /// forked: an aliased area whose generation is older shares its file with another
    /// process and must be [`realias`]ed before it is written.
    #[cfg(target_os = "linux")]
    pub fn fork_generation() -> u64 {
        alias::FORKS.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Always 0: no area is aliased here.
    #[cfg(not(target_os = "linux"))]
    pub const fn fork_generation() -> u64 {
        0
    }

    /// Gives the aliased area at `base` (write view `write`, `size` bytes) a private file:
    /// copies its bytes `[from, size)` into a fresh `memfd`, maps that over the code view in
    /// one step (same addresses, same bytes), unmaps the old write view and returns the
    /// new one. On failure the area keeps its old file and must not be written.
    ///
    /// # Safety
    /// `base`/`write`/`size` are an aliased pair from [`reserve`], no write window is open,
    /// and `from <= size`.
    #[cfg(target_os = "linux")]
    pub unsafe fn realias(
        base: NonNull<u8>,
        write: NonNull<u8>,
        size: usize,
        from: usize,
    ) -> io::Result<NonNull<u8>> {
        // SAFETY: caller contract.
        unsafe { alias::replace(base, write, size, from) }
    }

    /// Never called: no area is aliased here.
    ///
    /// # Safety
    /// None (the signature matches the Linux version).
    #[cfg(not(target_os = "linux"))]
    pub const unsafe fn realias(
        _base: NonNull<u8>,
        write: NonNull<u8>,
        _size: usize,
        _from: usize,
    ) -> io::Result<NonNull<u8>> {
        Ok(write)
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

    /// Code placement within `rel32` reach of x2's own text: trace code then calls Rust
    /// helpers and jumps to the exit handler with `call`/`jmp rel32` instead of `mov r11,
    /// imm64; call r11` (13 bytes, two uops and an indirect branch).
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    mod near {
        use core::ptr::NonNull;
        use std::io;

        /// How far a `rel32` displacement reaches, less slack for instruction lengths.
        const REACH: usize = (1 << 31) - (1 << 16);
        /// Alignment of the candidate addresses.
        const ALIGN: usize = 2 << 20;
        /// Candidates tried on each side of the text.
        const PROBES: usize = 16;

        /// The span `[start, end)` of the executable segments of the object holding this code.
        fn text() -> Option<(usize, usize)> {
            struct Found {
                probe: usize,
                span: Option<(usize, usize)>,
            }
            unsafe extern "C" fn each(
                info: *mut libc::dl_phdr_info,
                _: libc::size_t,
                data: *mut libc::c_void,
            ) -> libc::c_int {
                // SAFETY: `dl_iterate_phdr` passes a valid entry with `dlpi_phnum` program
                // headers at `dlpi_phdr`, and `data` is the caller's `Found`.
                let (info, found) = unsafe { (&*info, &mut *data.cast::<Found>()) };
                if info.dlpi_phdr.is_null() {
                    return 0;
                }
                // SAFETY: as above.
                let headers =
                    unsafe { core::slice::from_raw_parts(info.dlpi_phdr, info.dlpi_phnum.into()) };
                let mut span: Option<(usize, usize)> = None;
                for header in headers
                    .iter()
                    .filter(|h| h.p_type == libc::PT_LOAD && h.p_flags & libc::PF_X != 0)
                {
                    let lo = (info.dlpi_addr + header.p_vaddr) as usize;
                    let hi = lo + header.p_memsz as usize;
                    span = Some(span.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
                }
                match span {
                    Some((lo, hi)) if (lo..hi).contains(&found.probe) => {
                        found.span = span;
                        1
                    }
                    _ => 0,
                }
            }
            let mut found = Found {
                probe: text as fn() -> Option<(usize, usize)> as usize,
                span: None,
            };
            // SAFETY: the callback only reads the entries it is given and writes `found`.
            unsafe { libc::dl_iterate_phdr(Some(each), (&raw mut found).cast()) };
            found.span
        }

        /// Maps `size` bytes through `map_at` (an `mmap` at the given address with
        /// `MAP_FIXED_NOREPLACE`) at the first free candidate from which all of the text lies
        /// within `rel32` reach: just below the image first (nothing grows into it), then the
        /// top of the reach above it (farthest from the `brk` heap). `None` when every
        /// candidate is taken.
        pub fn map(
            size: usize,
            mut map_at: impl FnMut(*mut u8) -> io::Result<NonNull<u8>>,
        ) -> Option<NonNull<u8>> {
            let (start, end) = text()?;
            let lowest = end.saturating_sub(REACH).max(ALIGN);
            let highest = start.checked_add(REACH)?.checked_sub(size)?;
            let down = move |from: usize| {
                (0..PROBES).map_while(move |k| from.checked_sub(k.checked_mul(size)?))
            };
            let below = start
                .checked_sub(size)
                .map(|top| down(top & !(ALIGN - 1)))
                .into_iter()
                .flatten();
            let above = down(highest & !(ALIGN - 1)).take_while(|&at| at >= start + REACH / 2);
            for at in below
                .chain(above)
                .filter(|&at| (lowest..=highest).contains(&at))
            {
                let Ok(base) = map_at(core::ptr::without_provenance_mut(at)) else {
                    continue;
                };
                if base.as_ptr().addr() == at {
                    return Some(base);
                }
                // A kernel before 4.17 takes the address as a hint only.
                // SAFETY: the mapping just made, unused.
                unsafe { libc::munmap(base.as_ptr().cast(), size) };
            }
            None
        }
    }

    /// The Linux `memfd` views.
    #[cfg(target_os = "linux")]
    mod alias {
        use core::ptr::NonNull;
        use core::sync::atomic::{AtomicU64, Ordering};
        use std::io;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        /// Forks of this process and its ancestors since the first area ([`count_fork`]).
        pub static FORKS: AtomicU64 = AtomicU64::new(0);

        /// `pthread_atfork` prepare handler: both sides of the fork see the new generation.
        extern "C" fn count_fork() {
            FORKS.fetch_add(1, Ordering::Relaxed);
        }

        /// A fresh `memfd` of `size` bytes that may be mapped executable.
        fn file(size: usize) -> io::Result<OwnedFd> {
            let name = c"x2-jit";
            // `MFD_EXEC` keeps `vm.memfd_noexec=1` from sealing the file non-executable;
            // kernels before 6.3 reject the flag.
            // SAFETY: a valid C string and flags; the result is checked.
            let mut fd =
                unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_EXEC) };
            if fd < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
                // SAFETY: as above.
                fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
            }
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `fd` is a fresh descriptor owned by nothing else.
            let file = unsafe { OwnedFd::from_raw_fd(fd) };
            let len = libc::off_t::try_from(size)
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            // SAFETY: sizes the fresh file; the pages stay unallocated until touched.
            if unsafe { libc::ftruncate(file.as_raw_fd(), len) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(file)
        }

        /// Maps all of `file` shared with `prot`, anywhere when `at` is null, else at `at`
        /// as `fixed` says (`MAP_FIXED`: replacing what is there; `MAP_FIXED_NOREPLACE`:
        /// only if the range is free).
        fn view(
            file: &OwnedFd,
            at: *mut u8,
            size: usize,
            prot: libc::c_int,
            fixed: libc::c_int,
        ) -> io::Result<NonNull<u8>> {
            // SAFETY: a shared mapping of an owned file; a replacing fixed address is the
            // caller's own code view (`replace`).
            let raw = unsafe {
                libc::mmap(
                    at.cast(),
                    size,
                    prot,
                    libc::MAP_SHARED | fixed,
                    file.as_raw_fd(),
                    0,
                )
            };
            if raw == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: advisory, on the mapping just made (huge pages stay off, as for the
            // private mapping).
            unsafe { libc::madvise(raw, size, libc::MADV_NOHUGEPAGE) };
            NonNull::new(raw.cast()).ok_or_else(|| io::Error::other("mmap returned null"))
        }

        /// The code and write views of a fresh `memfd` of `size` bytes, the code view near
        /// x2's text where [`super::near`] finds room (x86-64).
        pub fn map(size: usize) -> io::Result<(NonNull<u8>, NonNull<u8>)> {
            static HOOK: std::sync::Once = std::sync::Once::new();
            // SAFETY: registers a handler that only bumps an atomic.
            HOOK.call_once(|| unsafe {
                libc::pthread_atfork(Some(count_fork), None, None);
            });
            let file = file(size)?;
            let code = libc::PROT_READ | libc::PROT_EXEC;
            #[cfg(target_arch = "x86_64")]
            let near = super::near::map(size, |at| {
                view(&file, at, size, code, libc::MAP_FIXED_NOREPLACE)
            });
            #[cfg(not(target_arch = "x86_64"))]
            let near = None;
            let base = match near {
                Some(base) => base,
                None => view(&file, core::ptr::null_mut(), size, code, 0)?,
            };
            match view(
                &file,
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                0,
            ) {
                Ok(write) => Ok((base, write)),
                Err(error) => {
                    // SAFETY: the code view mapped above, unused.
                    unsafe { libc::munmap(base.as_ptr().cast(), size) };
                    Err(error)
                }
            }
        }

        /// [`super::realias`].
        ///
        /// # Safety
        /// As [`super::realias`].
        pub unsafe fn replace(
            base: NonNull<u8>,
            write: NonNull<u8>,
            size: usize,
            from: usize,
        ) -> io::Result<NonNull<u8>> {
            let file = file(size)?;
            let fresh = view(
                &file,
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                0,
            )?;
            // SAFETY: `[from, size)` lies in both views (caller contract), which are
            // distinct mappings.
            unsafe {
                fresh
                    .as_ptr()
                    .add(from)
                    .copy_from_nonoverlapping(base.as_ptr().add(from), size - from);
            }
            if let Err(error) = view(
                &file,
                base.as_ptr(),
                size,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_FIXED,
            ) {
                // SAFETY: the fresh write view mapped above.
                unsafe { libc::munmap(fresh.as_ptr().cast(), size) };
                return Err(error);
            }
            // SAFETY: the old write view is the caller's and now unused; the copied bytes
            // are new physical pages behind the code view.
            unsafe {
                libc::munmap(write.as_ptr().cast(), size);
                super::flush_icache(base.as_ptr().add(from), size - from);
            }
            Ok(fresh)
        }
    }
}

pub use platform::{
    commit, flush_icache, fork_generation, page_size, protect, realias, reserve, unmap,
};
