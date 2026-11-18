//! Executable memory for traces (LuaJIT `lj_mcode.c`): one area per thread, bump allocation
//! downward, write protection, instruction-cache flushes.
//!
//! **One area.** A thread's machine code lives in a single mapping of at most
//! [`MAX_AREA`] bytes (`--jit-maxmcode`, default 32 MiB), so any two addresses in it are
//! within reach of an arm64 `b`/`bl` (±128 MiB) and an x86-64 `rel32`; calls out of the area
//! (Rust helpers, the exit handler) use absolute addresses (docs/contracts/jit-ir.md §7.1).
//! Pages are only committed when written, so an unused area costs address space only.
//!
//! **Growth.** On macOS arm64 the area's address range is reserved inaccessible and only its
//! top is mapped `MAP_JIT` ([`FIRST_CHUNK`] bytes, doubling on demand through
//! [`McodeArea::grow`]): XNU copies a `MAP_JIT` mapping eagerly at `fork`, walking its whole
//! size, so a fully mapped 32 MiB area made every `os.fork()` cost hundreds of microseconds
//! more. `MAP_JIT` cannot be combined with `MAP_FIXED`, so a chunk is placed by unmapping
//! that part of the reservation and mapping it again with its address as the hint; if another
//! thread took the hole meanwhile, the area stops growing. Elsewhere the whole area is mapped
//! at once (a private untouched mapping costs nothing at `fork`).
//!
//! **Allocation** runs downward, as LuaJIT's: the committed code occupies `[top, end)`; a
//! [`Reservation`] hands out the free space `[start, top)` writable, the assembler writes the
//! trace ending at `top` (exit stubs first, backwards), and [`Reservation::commit`] makes the
//! code from its first byte executable and moves `top` down to that byte (16-aligned).
//! [`Reservation::abort`] (or dropping the reservation) changes nothing. When the area is full
//! the engine flushes every trace ([`McodeArea::flush`]).
//!
//! **W^X.** Code is never writable and executable at once for the thread: on macOS arm64 the
//! area is mapped with `MAP_JIT` and `pthread_jit_write_protect_np` switches this thread
//! between writing and executing; elsewhere (Linux, macOS x86-64 including Rosetta 2, which
//! was probed to accept both) the area is `mprotect`ed RW while a reservation or a
//! [`PatchGuard`] is open and RX otherwise. Writes happen in Rust while no trace runs on the
//! thread (a trace calling back into the interpreter returns into its code only after the
//! write window closed), so code above the window may itself be on the native stack.
//! Instruction caches are flushed for every written range before it becomes executable
//! (`sys_icache_invalidate` on macOS, `dc cvau`/`ic ivau` on Linux arm64, nothing on x86-64).

use core::ptr::NonNull;
use std::io;

/// The largest area: every branch inside it stays within arm64 `b`/`bl` range.
pub const MAX_AREA: usize = 128 << 20;

/// Bytes of a fresh area made usable at once; [`McodeArea::grow`] doubles that on demand.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const FIRST_CHUNK: usize = 256 << 10;
/// Bytes of a fresh area made usable at once: all of it where mapping costs nothing at `fork`.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
pub const FIRST_CHUNK: usize = MAX_AREA;

/// Alignment of the free space's end after every commit; assemblers that want an aligned
/// first byte place it there themselves.
pub const CODE_ALIGN: usize = 16;

/// Why machine-code memory could not be provided or changed.
#[derive(Debug)]
pub enum McodeError {
    /// The area could not be mapped.
    Map(io::Error),
    /// Changing the protection failed.
    Protect(io::Error),
    /// The area has no room for the trace (the engine flushes and may retry).
    Full,
    /// The requested size is zero or above [`MAX_AREA`].
    BadSize,
    /// A write outside the committed code.
    OutOfRange,
}

impl core::fmt::Display for McodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Map(error) => write!(f, "cannot map machine-code memory: {error}"),
            Self::Protect(error) => write!(f, "cannot change machine-code protection: {error}"),
            Self::Full => f.write_str("machine-code area full"),
            Self::BadSize => f.write_str("machine-code area size out of range"),
            Self::OutOfRange => f.write_str("write outside the committed machine code"),
        }
    }
}

impl std::error::Error for McodeError {}

/// What this thread may do with the area right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protection {
    /// Code may run; nothing may be written.
    Executable,
    /// A reservation or patch is open: code may be written; nothing in the area may run.
    Writable,
}

/// One thread's machine-code area; see the module docs.
#[derive(Debug)]
pub struct McodeArea {
    /// Start of the mapping.
    base: NonNull<u8>,
    /// Bytes reserved (a multiple of the page size).
    size: usize,
    /// Offset of the lowest usable byte: `[low, size)` is mapped for code, `[0, low)` is
    /// reserved only (a multiple of the page size).
    low: usize,
    /// End of what the area still owns below `low`: `[0, floor)` is reserved; `[floor, low)`
    /// was lost to another mapping when a [`Self::grow`] raced one (normally `floor == low`).
    floor: usize,
    /// Offset of the lowest committed byte: `[top, size)` holds code, `[low, top)` is free.
    top: usize,
    /// The current protection for this thread.
    protection: Protection,
}

impl McodeArea {
    /// Reserves an area of `size` bytes (rounded up to whole pages), executable and empty,
    /// and makes its top [`FIRST_CHUNK`] bytes usable.
    pub fn new(size: usize) -> Result<Self, McodeError> {
        if size == 0 || size > MAX_AREA {
            return Err(McodeError::BadSize);
        }
        let page = os::page_size();
        let size = size.div_ceil(page) * page;
        let base = os::reserve(size).map_err(McodeError::Map)?;
        let mut area = Self {
            base,
            size,
            low: size,
            floor: size,
            top: size,
            protection: Protection::Executable,
        };
        let first = FIRST_CHUNK.div_ceil(page) * page;
        area.extend(first.min(size)).map_err(McodeError::Map)?;
        Ok(area)
    }

    /// Makes more of the reservation usable below the free space (doubling the usable
    /// part); false when all of it is usable already or no more can be mapped.
    pub fn grow(&mut self) -> bool {
        let mapped = self.size - self.low;
        self.floor == self.low && self.low > 0 && self.extend(mapped.min(self.low)).is_ok()
    }

    /// Maps the `len` reserved bytes below `low` for code.
    fn extend(&mut self, len: usize) -> io::Result<()> {
        let offset = self.low - len;
        // SAFETY: `[offset, low)` is reserved by this area and holds nothing.
        match unsafe { os::commit(self.base, offset, len) } {
            Ok(()) => {
                self.low = offset;
                self.floor = offset;
                Ok(())
            }
            Err((error, kept)) => {
                if !kept {
                    self.floor = offset;
                }
                Err(error)
            }
        }
    }

    /// The first byte of the area.
    pub const fn base(&self) -> *const u8 {
        self.base.as_ptr().cast_const()
    }

    /// Bytes reserved.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Bytes of committed code.
    pub const fn used(&self) -> usize {
        self.size - self.top
    }

    /// The current protection for this thread.
    pub const fn protection(&self) -> Protection {
        self.protection
    }

    /// Whether `addr` lies inside the committed code.
    pub fn contains(&self, addr: usize) -> bool {
        let base = self.base.as_ptr().addr();
        (base + self.top..base + self.size).contains(&addr)
    }

    /// Opens the usable free space `[low, top)` for writing; [`McodeError::Full`] when none
    /// is left (callers needing more [`Self::grow`] the area and reserve again).
    pub fn reserve(&mut self) -> Result<Reservation<'_>, McodeError> {
        self.reserve_for(CODE_ALIGN)
    }

    /// [`Self::reserve`] with at least `len` free bytes, growing the area as needed.
    pub fn reserve_for(&mut self, len: usize) -> Result<Reservation<'_>, McodeError> {
        while self.top - self.low < len.max(CODE_ALIGN) {
            if !self.grow() {
                return Err(McodeError::Full);
            }
        }
        self.set_protection(Protection::Writable)?;
        Ok(Reservation {
            area: self,
            closed: false,
        })
    }

    /// Opens the committed code for patching (side-trace links, unpatched exits); the guard
    /// restores the executable protection and flushes what was written when dropped.
    pub fn patch(&mut self) -> Result<PatchGuard<'_>, McodeError> {
        self.set_protection(Protection::Writable)?;
        Ok(PatchGuard {
            area: self,
            dirty: None,
        })
    }

    /// Forgets every trace: the whole area is free again. The caller has made sure that no
    /// code in it can run any more (anchors unpatched, no trace on the native stack).
    pub const fn flush(&mut self) {
        self.top = self.size;
    }

    /// Switches this thread's protection.
    fn set_protection(&mut self, protection: Protection) -> Result<(), McodeError> {
        if self.protection == protection {
            return Ok(());
        }
        // SAFETY: `[low, size)` is mapped.
        let usable = unsafe { NonNull::new_unchecked(self.base.as_ptr().add(self.low)) };
        os::protect(
            usable,
            self.size - self.low,
            protection == Protection::Writable,
        )
        .map_err(McodeError::Protect)?;
        self.protection = protection;
        Ok(())
    }

    /// Flushes `[start, end)` from the instruction cache and makes the area executable.
    fn finish_writing(&mut self, start: usize, end: usize) {
        if start < end {
            // SAFETY: `[start, end)` lies inside the mapping (offsets checked by the callers).
            unsafe { os::flush_icache(self.base.as_ptr().add(start), end - start) };
        }
        // A failure to restore the protection leaves the area writable, which the next
        // attempt to run code would fault on; retry once, then record the state honestly.
        if self.set_protection(Protection::Executable).is_err() {
            let _ = self.set_protection(Protection::Executable);
        }
        // Threads parked meanwhile synchronise their instruction streams when they take the
        // GIL again (docs/design/threads.md §7.6).
        vm::gil::note_code_write();
    }
}

impl Drop for McodeArea {
    fn drop(&mut self) {
        // SAFETY: `[0, floor)` and `[low, size)` are this area's (reserved or mapped), each
        // unmapped once; `[floor, low)` may belong to another mapping now.
        unsafe {
            if self.floor > 0 {
                os::unmap(self.base, self.floor);
            }
            os::unmap(
                NonNull::new_unchecked(self.base.as_ptr().add(self.low)),
                self.size - self.low,
            );
        }
    }
}

/// The free space of an area opened for one trace ([`McodeArea::reserve`]).
#[derive(Debug)]
pub struct Reservation<'a> {
    /// The area.
    area: &'a mut McodeArea,
    /// Set once committed or aborted.
    closed: bool,
}

impl Reservation<'_> {
    /// The address of the free space's first byte.
    pub const fn lo(&self) -> *mut u8 {
        self.area.base.as_ptr().wrapping_add(self.area.low)
    }

    /// The address one past the free space's last byte: the trace's code ends here.
    pub const fn hi(&self) -> *mut u8 {
        self.area.base.as_ptr().wrapping_add(self.area.top)
    }

    /// The free space as a byte buffer (writable until the reservation closes).
    pub const fn buffer(&mut self) -> &mut [u8] {
        // SAFETY: `[base + low, base + top)` is mapped, writable for this thread while the
        // reservation is open (the area is borrowed mutably, so nothing else writes it), and
        // the slice's lifetime is tied to this borrow.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.area.base.as_ptr().add(self.area.low),
                self.area.top - self.area.low,
            )
        }
    }

    /// Commits the code written at `[start, len)` of [`Self::buffer`] (`len` = the buffer's
    /// length): flushes it, makes it executable, and returns the address of its first byte.
    /// The free space now ends at `start` rounded down to [`CODE_ALIGN`].
    pub fn commit(mut self, start: usize) -> Result<*const u8, McodeError> {
        let end = self.area.top;
        let start = self.area.low + start;
        if start >= end {
            return Err(McodeError::OutOfRange);
        }
        self.closed = true;
        self.area.top = start - start % CODE_ALIGN;
        self.area.finish_writing(start, end);
        Ok(self.area.base.as_ptr().wrapping_add(start).cast_const())
    }

    /// Discards whatever was written; the area is unchanged.
    pub fn abort(mut self) {
        self.close_without_code();
    }

    /// Restores the executable protection without committing anything.
    fn close_without_code(&mut self) {
        if !self.closed {
            self.closed = true;
            self.area.finish_writing(0, 0);
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.close_without_code();
    }
}

/// Committed code opened for writing ([`McodeArea::patch`]).
#[derive(Debug)]
pub struct PatchGuard<'a> {
    /// The area.
    area: &'a mut McodeArea,
    /// Offsets `[start, end)` written so far.
    dirty: Option<(usize, usize)>,
}

impl PatchGuard<'_> {
    /// Writes `bytes` at `addr`, which must lie with all of `bytes` inside the committed code.
    pub fn write(&mut self, addr: *mut u8, bytes: &[u8]) -> Result<(), McodeError> {
        let base = self.area.base.as_ptr().addr();
        let start = addr.addr().wrapping_sub(base);
        let end = start.wrapping_add(bytes.len());
        if start < self.area.top || end > self.area.size || end < start {
            return Err(McodeError::OutOfRange);
        }
        // SAFETY: `[start, end)` lies inside the committed part of the mapping, writable for
        // this thread while the guard is open.
        unsafe {
            self.area
                .base
                .as_ptr()
                .add(start)
                .copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        }
        self.dirty = Some(match self.dirty {
            Some((lo, hi)) => (lo.min(start), hi.max(end)),
            None => (start, end),
        });
        Ok(())
    }

    /// Writes one 32-bit instruction word (arm64) little-endian at `addr`.
    pub fn write_u32(&mut self, addr: *mut u8, word: u32) -> Result<(), McodeError> {
        self.write(addr, &word.to_le_bytes())
    }
}

impl Drop for PatchGuard<'_> {
    fn drop(&mut self) {
        let (start, end) = self.dirty.unwrap_or((0, 0));
        self.area.finish_writing(start, end);
    }
}

/// The host's mapping primitives.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod os {
    use core::ffi::c_void;
    use core::ptr::NonNull;
    use std::io;

    unsafe extern "C" {
        /// `libkern/OSCacheControl.h`: invalidates the instruction cache for a range.
        fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }

    /// The page size.
    pub fn page_size() -> usize {
        // SAFETY: `sysconf` has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(page).unwrap_or(16384)
    }

    /// Reserves `size` bytes of address space, inaccessible until [`commit`]ted.
    pub fn reserve(size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: an anonymous private mapping with no address hint.
        let base = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        NonNull::new(base.cast::<u8>()).ok_or_else(|| io::Error::other("mmap returned null"))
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
    pub fn protect(_base: NonNull<u8>, _size: usize, writable: bool) -> io::Result<()> {
        // SAFETY: changes only this thread's view of `MAP_JIT` memory.
        unsafe { libc::pthread_jit_write_protect_np(i32::from(!writable)) };
        Ok(())
    }

    /// Invalidates the instruction cache for `[start, start + len)`.
    ///
    /// # Safety
    /// The range lies inside a mapping.
    pub unsafe fn flush_icache(start: *mut u8, len: usize) {
        // SAFETY: caller contract.
        unsafe { sys_icache_invalidate(start.cast::<c_void>(), len) };
    }

    /// Unmaps part of the area.
    ///
    /// # Safety
    /// `base`/`size` describe a range from [`reserve`], unmapped once.
    pub unsafe fn unmap(base: NonNull<u8>, size: usize) {
        // SAFETY: caller contract.
        unsafe { libc::munmap(base.as_ptr().cast(), size) };
    }
}

/// The host's mapping primitives.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod os {
    use core::ptr::NonNull;
    use std::io;

    /// The page size.
    pub fn page_size() -> usize {
        // SAFETY: `sysconf` has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(page).unwrap_or(4096)
    }

    /// Maps `size` bytes read-execute at once (nothing written yet): an untouched private
    /// mapping costs nothing at `fork` here, so [`commit`] has nothing left to do.
    pub fn reserve(size: usize) -> io::Result<NonNull<u8>> {
        // SAFETY: an anonymous private mapping with no address hint.
        let base = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        // Transparent huge pages would back the first trace's page with 2 MiB of zeroed
        // memory (the area is 2 MiB-aligned when large): the JIT's peak RSS on small programs.
        // Advice only: a kernel without THP refuses it, which changes nothing.
        #[cfg(target_os = "linux")]
        // SAFETY: `base`/`size` is the mapping just made.
        unsafe {
            libc::madvise(base, size, libc::MADV_NOHUGEPAGE);
        }
        NonNull::new(base.cast::<u8>()).ok_or_else(|| io::Error::other("mmap returned null"))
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
    pub fn protect(base: NonNull<u8>, size: usize, writable: bool) -> io::Result<()> {
        let protection = if writable {
            libc::PROT_READ | libc::PROT_WRITE
        } else {
            libc::PROT_READ | libc::PROT_EXEC
        };
        // SAFETY: `base`/`size` describe the area's mapping.
        if unsafe { libc::mprotect(base.as_ptr().cast(), size, protection) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Makes the data cache's view of `[start, start + len)` visible to instruction fetch.
    ///
    /// # Safety
    /// The range lies inside a mapping.
    #[cfg(target_arch = "aarch64")]
    pub unsafe fn flush_icache(start: *mut u8, len: usize) {
        let ctr: u64;
        // SAFETY: CTR_EL0 is readable at EL0 on Linux.
        unsafe { core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
        let dline = 4_usize << ((ctr >> 16) & 0xf);
        let iline = 4_usize << (ctr & 0xf);
        let (first, end) = (start.addr(), start.addr() + len);
        let mut line = first & !(dline - 1);
        while line < end {
            // SAFETY: cleans a cache line of the caller's range (caller contract).
            unsafe { core::arch::asm!("dc cvau, {}", in(reg) line, options(nostack)) };
            line += dline;
        }
        // SAFETY: a barrier.
        unsafe { core::arch::asm!("dsb ish", options(nostack)) };
        let mut line = first & !(iline - 1);
        while line < end {
            // SAFETY: invalidates an instruction-cache line of the caller's range.
            unsafe { core::arch::asm!("ic ivau, {}", in(reg) line, options(nostack)) };
            line += iline;
        }
        // SAFETY: barriers.
        unsafe { core::arch::asm!("dsb ish", "isb", options(nostack)) };
    }

    /// Nothing: x86-64 instruction fetch sees data writes.
    ///
    /// # Safety
    /// None (the signature matches the other targets).
    #[cfg(not(target_arch = "aarch64"))]
    pub const unsafe fn flush_icache(_start: *mut u8, _len: usize) {}

    /// Unmaps part of the area.
    ///
    /// # Safety
    /// `base`/`size` describe a range from [`reserve`], unmapped once.
    pub unsafe fn unmap(base: NonNull<u8>, size: usize) {
        // SAFETY: caller contract.
        unsafe { libc::munmap(base.as_ptr().cast(), size) };
    }
}

#[cfg(test)]
mod tests {
    use super::{McodeArea, McodeError, Protection};

    /// `mov w0, #42; ret`.
    #[cfg(target_arch = "aarch64")]
    const RET42: &[u8] = &[0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    /// `mov w0, #7; ret`.
    #[cfg(target_arch = "aarch64")]
    const RET7: &[u8] = &[0xe0, 0x00, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
    /// `mov eax, 42; ret`.
    #[cfg(target_arch = "x86_64")]
    const RET42: &[u8] = &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3];
    /// `mov eax, 7; ret`.
    #[cfg(target_arch = "x86_64")]
    const RET7: &[u8] = &[0xb8, 0x07, 0x00, 0x00, 0x00, 0xc3];

    /// Calls the code at `entry` as `extern "C" fn() -> i32`.
    fn call(entry: *const u8) -> i32 {
        // SAFETY: the tests only pass the address of committed `RET*` code, a complete
        // function of this signature.
        let function: extern "C" fn() -> i32 = unsafe { core::mem::transmute(entry) };
        function()
    }

    /// Writes `code` at the top of a fresh reservation and commits it.
    fn install(area: &mut McodeArea, code: &[u8]) -> *const u8 {
        let mut reservation = area.reserve().expect("reserve");
        assert_eq!(reservation.area.protection(), Protection::Writable);
        let buffer = reservation.buffer();
        // The code ends where it ends; its first byte is aligned (as assemblers place it).
        let start = (buffer.len() - code.len()) & !(super::CODE_ALIGN - 1);
        buffer[start..start + code.len()].copy_from_slice(code);
        reservation.commit(start).expect("commit")
    }

    #[test]
    fn allocate_write_execute_patch_and_execute_again() {
        let mut area = McodeArea::new(1 << 20).expect("map");
        assert_eq!(area.protection(), Protection::Executable);
        assert_eq!(area.used(), 0);
        let entry = install(&mut area, RET42);
        assert_eq!(area.protection(), Protection::Executable);
        assert!(area.contains(entry.addr()));
        assert_eq!(call(entry), 42);
        {
            let mut guard = area.patch().expect("patch");
            guard.write(entry.cast_mut(), RET7).expect("write");
        }
        assert_eq!(area.protection(), Protection::Executable);
        assert_eq!(call(entry), 7);
        // A second trace goes below the first, 16-aligned, and both keep running.
        let second = install(&mut area, RET42);
        assert!(second < entry);
        assert_eq!(second.addr() % super::CODE_ALIGN, 0);
        assert_eq!((call(entry), call(second)), (7, 42));
    }

    #[test]
    fn abort_and_drop_leave_the_area_unchanged() {
        let mut area = McodeArea::new(1 << 16).expect("map");
        let entry = install(&mut area, RET42);
        let used = area.used();
        let reservation = area.reserve().expect("reserve");
        reservation.abort();
        assert_eq!(
            (area.used(), area.protection()),
            (used, Protection::Executable)
        );
        drop(area.reserve().expect("reserve"));
        assert_eq!(
            (area.used(), area.protection()),
            (used, Protection::Executable)
        );
        assert_eq!(call(entry), 42);
    }

    #[test]
    fn patches_outside_the_committed_code_are_refused() {
        let mut area = McodeArea::new(1 << 16).expect("map");
        let entry = install(&mut area, RET42);
        let mut guard = area.patch().expect("patch");
        let below = entry.cast_mut().wrapping_sub(16);
        assert!(matches!(
            guard.write(below, RET7),
            Err(McodeError::OutOfRange)
        ));
        drop(guard);
        assert_eq!(area.protection(), Protection::Executable);
        assert_eq!(call(entry), 42);
    }

    #[test]
    fn flush_frees_everything_and_full_areas_refuse() {
        let mut area = McodeArea::new(1 << 14).expect("map");
        let size = area.size();
        let entry = install(&mut area, RET42);
        assert_eq!(call(entry), 42);
        let mut reservation = area.reserve().expect("reserve");
        let len = reservation.buffer().len();
        // Commit everything that is left, from the first byte of the area.
        reservation.buffer()[..RET7.len()].copy_from_slice(RET7);
        let low = reservation.commit(0).expect("commit at the bottom");
        assert_eq!(call(low), 7);
        assert!(len < size);
        assert!(matches!(area.reserve(), Err(McodeError::Full)));
        area.flush();
        assert_eq!(area.used(), 0);
        let again = install(&mut area, RET7);
        assert_eq!(call(again), 7);
    }

    #[test]
    fn growing_keeps_the_code_and_reaches_the_whole_area() {
        let mut area = McodeArea::new(4 << 20).expect("map");
        let size = area.size();
        let entry = install(&mut area, RET42);
        // Everything but the first trace's 16 bytes becomes usable, the bottom included.
        let mut reservation = area.reserve_for(size - 16).expect("grow");
        assert_eq!(reservation.lo().cast_const(), area_base(&reservation));
        reservation.buffer()[..RET7.len()].copy_from_slice(RET7);
        let low = reservation.commit(0).expect("commit at the bottom");
        assert_eq!((call(entry), call(low)), (42, 7));
        assert!(!area.grow());
        assert!(matches!(area.reserve(), Err(McodeError::Full)));
    }

    /// The area's first byte, through an open reservation.
    fn area_base(reservation: &super::Reservation<'_>) -> *const u8 {
        reservation.area.base()
    }

    #[test]
    fn sizes_are_bounded() {
        assert!(matches!(McodeArea::new(0), Err(McodeError::BadSize)));
        assert!(matches!(
            McodeArea::new(super::MAX_AREA + 1),
            Err(McodeError::BadSize)
        ));
    }
}
