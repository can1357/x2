//! Executable memory for traces (LuaJIT `lj_mcode.c`): one area per thread, bump allocation
//! downward, write protection, instruction-cache flushes.
//!
//! **One area.** A thread's machine code lives in a single mapping of at most
//! [`MAX_AREA`] bytes (`--jit-maxmcode`, default 32 MiB), so any two addresses in it are
//! within reach of an arm64 `b`/`bl` (±128 MiB) and an x86-64 `rel32`; calls out of the area
//! (Rust helpers, the exit handler) use absolute addresses (docs/contracts/jit-ir.md §7.1),
//! except on x86-64 Linux, where the area lies within `rel32` reach of x2's text when an
//! address there is free (`pal::memory::slab::reserve`) and those calls are direct.
//! Pages are only committed when written, so an unused area costs address space only.
//!
//! **Growth.** On macOS arm64 the area's address range is reserved inaccessible and only its
//! top is mapped `MAP_JIT` ([`FIRST_CHUNK`] bytes, doubling on demand through
//! [`McodeArea::grow`]): XNU copies a `MAP_JIT` mapping eagerly at `fork`, walking its whole
//! size, so a fully mapped 32 MiB area made every `os.fork()` cost hundreds of microseconds
//! more. `MAP_JIT` cannot be combined with `MAP_FIXED`, and unmapping a chunk of the
//! reservation to map it again at a hint leaves a hole another thread's mapping can take. So
//! a chunk is mapped `MAP_JIT` anywhere and copied over its part of the reservation by
//! `mach_vm_remap` (`VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE`), which replaces the reserved pages
//! in one step (`pal::memory::slab::commit`); if that fails, the area stops growing.
//! Elsewhere the whole area is mapped at once (a private untouched mapping costs nothing at
//! `fork`).
//!
//! **Allocation** runs downward, as LuaJIT's: the committed code occupies `[top, end)`; a
//! [`Reservation`] hands out the free space `[start, top)` writable, the assembler writes the
//! trace ending at `top` (exit stubs first, backwards), and [`Reservation::commit`] makes the
//! code from its first byte executable and moves `top` down to that byte (16-aligned).
//! [`Reservation::abort`] (or dropping the reservation) changes nothing. When the area is full
//! the engine flushes every trace ([`McodeArea::flush`]).
//!
//! **W^X.** Code is never writable and executable at once. On Linux the area is two views of
//! one `memfd` (`pal::memory::slab::reserve`): the code view always read-execute, a write view
//! at another address always read-write, so a write window (a [`Reservation`] or a
//! [`PatchGuard`]) costs no system call; after a `fork` the area copies itself into a private
//! file before it is written (`pal::memory::slab::realias`), so neither process sees the
//! other's code. Under `--jit-perf` the area stays one anonymous mapping, because `perf
//! report` applies `/tmp/perf-<pid>.map` and VTune its JIT API regions to anonymous
//! mappings only. On macOS arm64 the area is mapped with `MAP_JIT` and
//! `pthread_jit_write_protect_np` switches this thread between writing and executing;
//! elsewhere (macOS x86-64 including Rosetta 2, which was probed to accept both, Linux under
//! `--jit-perf` or when a `memfd` cannot be mapped executable) the area is `mprotect`ed RW
//! while a write window is open and RX otherwise. Writes happen in Rust while no trace runs
//! on the thread (a trace calling back into the interpreter returns into its code only after
//! the write window closed), so code above the window may itself be on the native stack.
//! Instruction caches are flushed for every written range before it can run
//! (`sys_icache_invalidate` on macOS, `dc cvau`/`ic ivau` on Linux arm64, nothing on x86-64).

use pal::memory::slab as os;
use core::ptr::NonNull;
use std::io;

/// The largest area: every branch inside it stays within arm64 `b`/`bl` range.
pub const MAX_AREA: usize = 128 << 20;

/// Bytes of a fresh area made usable at once; [`McodeArea::grow`] doubles that on demand.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const FIRST_CHUNK: usize = 64 << 10;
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

/// Whether a write window is open on the area.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protection {
    /// Code may run; nothing may be written.
    Executable,
    /// A reservation or patch is open: code may be written (through the write view where the
    /// area is aliased); nothing in the area may run on this thread.
    Writable,
}

/// One thread's machine-code area; see the module docs.
#[derive(Debug)]
pub struct McodeArea {
    /// Start of the mapping (the code view).
    base: NonNull<u8>,
    /// Start of the view code is written through: `base` where a write window switches the
    /// protection, a read-write alias of the same pages otherwise.
    write: NonNull<u8>,
    /// [`os::fork_generation`] when the aliased pages became this process's own.
    forks: u64,
    /// Bytes reserved (a multiple of the page size).
    size: usize,
    /// Offset of the lowest usable byte: `[low, size)` is mapped for code, `[0, low)` is
    /// reserved only (a multiple of the page size).
    low: usize,
    /// End of what the area still owns below `low`: `[0, floor)` is reserved; `[floor, low)`
    /// was released by a failed [`Self::grow`] (normally `floor == low`).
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
        let (base, write) = os::reserve(size, !crate::perf::enabled()).map_err(McodeError::Map)?;
        let mut area = Self {
            base,
            write,
            forks: os::fork_generation(),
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

    /// Switches this thread's protection: an aliased area only records it (after taking
    /// its pages private if a fork shares them).
    fn set_protection(&mut self, protection: Protection) -> Result<(), McodeError> {
        if self.protection == protection {
            return Ok(());
        }
        if self.write != self.base {
            let forks = os::fork_generation();
            if protection == Protection::Writable && forks != self.forks {
                // SAFETY: an aliased pair from `reserve`, no window open, `top <= size`.
                self.write = unsafe { os::realias(self.base, self.write, self.size, self.top) }
                    .map_err(McodeError::Protect)?;
                self.forks = forks;
            }
            self.protection = protection;
            return Ok(());
        }
        // SAFETY: `[low, size)` is mapped.
        let usable = unsafe { NonNull::new_unchecked(self.base.as_ptr().add(self.low)) };
        // SAFETY: the area owns the mapped usable range and serializes trace publication.
        unsafe { os::protect(usable, self.size - self.low, protection == Protection::Writable) }
            .map_err(McodeError::Protect)?;
        self.protection = protection;
        Ok(())
    }

    /// Writes a patch into previously committed code under an existing write guard.
    fn write_patch(&mut self, addr: *mut u8, bytes: &[u8]) -> Result<(usize, usize), McodeError> {
        let start = addr.addr().wrapping_sub(self.base.as_ptr().addr());
        let end = start.checked_add(bytes.len()).ok_or(McodeError::OutOfRange)?;
        if start < self.top || end > self.size {
            return Err(McodeError::OutOfRange);
        }
        // SAFETY: the caller holds exclusive write access and the destination is committed.
        unsafe { self.write.as_ptr().add(start).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        Ok((start, end))
    }

    /// Flushes `[start, end)` from the instruction cache and closes the write window.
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
        // unmapped once; `[floor, low)` may belong to another mapping now. An aliased area
        // maps all of its write view.
        unsafe {
            if self.write != self.base {
                os::unmap(self.write, self.size);
            }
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

    /// The free space as a byte buffer (writable until the reservation closes). Where the
    /// area is aliased the buffer is the write view: code addresses come from [`Self::lo`]
    /// and [`Self::hi`], never from the buffer.
    pub const fn buffer(&mut self) -> &mut [u8] {
        // SAFETY: `[write + low, write + top)` is mapped, writable for this thread while the
        // reservation is open (the area is borrowed mutably, so nothing else writes it), and
        // the slice's lifetime is tied to this borrow.
        unsafe {
            core::slice::from_raw_parts_mut(
                self.area.write.as_ptr().add(self.area.low),
                self.area.top - self.area.low,
            )
        }
    }

    /// Commits the code written at `[start, len)` of [`Self::buffer`] (`len` = the buffer's
    /// length): flushes it, makes it executable, and returns the address of its first byte.
    /// The free space now ends at `start` rounded down to [`CODE_ALIGN`].
    pub fn commit(self, start: usize) -> Result<*const u8, McodeError> {
        self.publish(start, None)
    }

    /// Publishes a block and redirects its stub under the same write guard and GIL.
    /// No scan/flush of the (possibly large) gap between the two code ranges.
    pub(crate) fn commit_patched(
        self, start: usize, stub: *mut u8, bytes: &[u8],
    ) -> Result<*const u8, McodeError> {
        self.publish(start, Some((stub, bytes)))
    }

    fn publish(mut self, start: usize, patch: Option<(*mut u8, &[u8])>) -> Result<*const u8, McodeError> {
        let end = self.area.top;
        let start = self.area.low + start;
        if start >= end {
            return Err(McodeError::OutOfRange);
        }
        if let Some((stub, bytes)) = patch {
            let (lo, hi) = self.area.write_patch(stub, bytes)?;
            // SAFETY: write_patch validated [lo, hi) in this area. The new block below it
            // is flushed by finish_writing before execution resumes on any thread.
            unsafe { os::flush_icache(self.area.base.as_ptr().add(lo), hi - lo) };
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
        let (start, end) = self.area.write_patch(addr, bytes)?;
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

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn fork_child_can_execute_inherited_code_before_compiling_anything() {
        let mut interpreter = vm::Interpreter::new(vm::VmConfig::default()).expect("interpreter");
        let mut area = McodeArea::new(1 << 16).expect("map");
        let entry = install(&mut area, RET42);
        // SAFETY: only this test's thread uses the interpreter and the inherited area.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // Exercise the bad starting permission deterministically. No reservation is
            // open and the area's metadata still says that the code is executable.
            // SAFETY: the child is single-threaded, and this is not JIT code.
            unsafe { libc::pthread_jit_write_protect_np(0) };
            interpreter.main_context_mut().after_fork_child();
            // SAFETY: exit just the child, without running the parent's destructors.
            unsafe { libc::_exit(i32::from(call(entry) != 42)) };
        }
        let mut status = 0;
        // SAFETY: pid is our child and status is writable.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        assert_eq!(status, 0, "unexpected wait status: {status}");
    }

    /// After `fork` the aliased pages are still shared: a patch on either side must not
    /// reach the other process's code.
    #[cfg(target_os = "linux")]
    #[test]
    fn fork_keeps_each_processs_patches_to_itself() {
        let mut area = McodeArea::new(1 << 16).expect("map");
        let first = install(&mut area, RET42);
        let second = install(&mut area, RET42);
        let mut pipe = [0; 2];
        // SAFETY: `pipe` has room for both descriptors.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        // SAFETY: the child only patches, calls code and exits (no allocation, no locks).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed: {}", std::io::Error::last_os_error());
        if pid == 0 {
            let mut byte = 0u8;
            // SAFETY: reads one byte into `byte` once the parent has patched `first`.
            let woke = unsafe { libc::read(pipe[0], (&raw mut byte).cast(), 1) } == 1;
            let isolated = woke && call(first) == 42;
            let patched = area
                .patch()
                .and_then(|mut guard| guard.write(second.cast_mut(), RET7))
                .is_ok();
            let ok = isolated && patched && call(second) == 7;
            // SAFETY: exit just the child, without running the parent's destructors.
            unsafe { libc::_exit(i32::from(!ok)) };
        }
        area.patch()
            .expect("patch")
            .write(first.cast_mut(), RET7)
            .expect("write");
        assert_eq!(call(first), 7);
        // SAFETY: writes one byte from a live local to the pipe's write end.
        assert_eq!(unsafe { libc::write(pipe[1], [1u8].as_ptr().cast(), 1) }, 1);
        let mut status = 0;
        // SAFETY: pid is our child and status is writable.
        assert_eq!(unsafe { libc::waitpid(pid, &raw mut status, 0) }, pid);
        // SAFETY: closes the descriptors `pipe` created.
        unsafe {
            libc::close(pipe[0]);
            libc::close(pipe[1]);
        }
        assert_eq!(status, 0, "unexpected wait status: {status}");
        assert_eq!((call(first), call(second)), (7, 42));
        let third = install(&mut area, RET7);
        assert_eq!((call(first), call(second), call(third)), (7, 42, 7));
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
    fn rejected_stub_patch_does_not_publish_its_block() {
        let mut area = McodeArea::new(1 << 16).expect("map");
        let entry = install(&mut area, RET42);
        let used = area.used();
        let mut reservation = area.reserve().expect("reserve");
        let start = reservation.buffer().len() - RET7.len();
        reservation.buffer()[start..].copy_from_slice(RET7);
        let uncommitted = reservation.lo().wrapping_add(start);
        assert!(matches!(
            reservation.commit_patched(start, uncommitted, RET7),
            Err(McodeError::OutOfRange)
        ));
        assert_eq!(area.used(), used);
        assert_eq!(area.protection(), Protection::Executable);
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
