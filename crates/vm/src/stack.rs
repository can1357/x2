//! The value stack's reserved region (PLAN.md §2.5, F1), and the pool of free regions that
//! execution contexts reuse (ADR 0179 "Stack regions").
//!
//! One mapping per value stack, reserved once and never moved, so `BASE` pointers stay valid
//! for the life of a frame and the collector can scan `[start, top)` linearly. The usable part
//! is readable and writable and starts zeroed (zero bits are the float `0.0`, a valid `Value`,
//! and the bottom sentinel frame is four zero words); one inaccessible guard page follows it,
//! so a frame that overruns the `ENTER` check faults instead of corrupting memory.
//!
//! The guard page is a guard marker on Linux 6.13 and later (`madvise(MADV_GUARD_INSTALL)`):
//! the mapping stays one map entry, and merges with neighbouring anonymous mappings, so value
//! stacks do not use up `vm.max_map_count` (two entries each with `mprotect`). The first
//! reservation probes for it; if that `madvise` fails, this and every later guard page is a
//! `PROT_NONE` page (`mprotect`) instead, as it always is elsewhere. Both fault on any access,
//! survive `fork`, and survive the page release of [`StackPool`]'s cleaning.
//!
//! A [`StackPool`] keeps the regions of freed execution contexts for the next context instead
//! of unmapping them. A region goes back cleaned: every slot the value-stack rules let code
//! have written (below the high-water mark plus the JIT's margin) is zero again, so it holds
//! what a fresh region holds up to slots the collector already set to `None`.

use core::ptr::{NonNull, null_mut};
#[cfg(target_os = "linux")]
use core::sync::atomic::{AtomicU8, Ordering};
use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};

use abi::Value;

/// Usable bytes of every thread's value stack.
pub const STACK_BYTES: usize = 64 << 20;

/// The written prefix up to which a returned region is zeroed in place, its pages staying
/// resident for the next user; a region written further has all its pages released instead.
pub const POOL_RESIDENT_BYTES: usize = 64 << 10;

/// A reserved value-stack mapping: `[start, end)` usable, then one guard page.
#[derive(Debug)]
pub struct StackRegion {
    /// First byte of the mapping.
    base: NonNull<u8>,
    /// Bytes mapped, guard page included.
    mapped: usize,
    /// Bytes usable for slots.
    usable: usize,
}

// SAFETY: a region owns its mapping exclusively; moving that ownership to another thread (a
// pool shared by the process) moves no access to memory another thread still uses.
unsafe impl Send for StackRegion {}

impl StackRegion {
    /// Maps `usable` bytes (rounded up to whole pages) of zeroed slots followed by a guard page
    /// (a guard marker where the kernel has them, module docs).
    pub fn reserve(usable: usize) -> io::Result<Self> {
        Self::reserve_guarded(usable, true)
    }

    /// [`Self::reserve`], with the guard page always a `PROT_NONE` page when `markers` is
    /// false (tests of the fallback).
    fn reserve_guarded(usable: usize, markers: bool) -> io::Result<Self> {
        let page = page_size();
        let usable = usable.next_multiple_of(page);
        let mapped = usable + page;
        // SAFETY: a fresh anonymous private mapping touches no existing memory.
        let base = unsafe {
            libc::mmap(
                null_mut(),
                mapped,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let Some(base) = NonNull::new(base.cast::<u8>()) else {
            return Err(io::Error::other("mmap returned null"));
        };
        // SAFETY: the guard page is the last page of the mapping created above.
        if let Err(error) = unsafe { install_guard(base.as_ptr().add(usable), page, markers) } {
            // SAFETY: unmaps exactly the mapping created above, which nothing references yet.
            unsafe { libc::munmap(base.as_ptr().cast(), mapped) };
            return Err(error);
        }
        Ok(Self {
            base,
            mapped,
            usable,
        })
    }

    /// First slot.
    pub const fn start(&self) -> *mut Value {
        self.base.as_ptr().cast()
    }

    /// One past the last usable slot; the guard page starts here.
    pub const fn end(&self) -> *mut Value {
        // SAFETY: `usable` bytes from `base` lie inside the mapping.
        unsafe { self.base.as_ptr().add(self.usable).cast() }
    }

    /// Zeroes `[start, dirty_end)` (clamped to the usable part): in place when it is at most
    /// [`POOL_RESIDENT_BYTES`], otherwise by releasing every usable page, which reads as zero
    /// again on its next touch. The guard page stays inaccessible.
    ///
    /// # Safety
    /// Nothing else reads or writes the region during the call.
    unsafe fn clean(&mut self, dirty_end: *mut Value) -> io::Result<()> {
        let dirty = dirty_end
            .addr()
            .saturating_sub(self.base.addr().get())
            .min(self.usable);
        if dirty <= POOL_RESIDENT_BYTES {
            // SAFETY: `dirty` bytes from `base` lie in the usable part, which the caller owns.
            unsafe { self.base.as_ptr().write_bytes(0, dirty) };
            return Ok(());
        }
        // SAFETY: as above; the whole usable part is released.
        unsafe { release_pages(self.base, self.usable) }
    }
}

impl Drop for StackRegion {
    fn drop(&mut self) {
        // SAFETY: the region owns this mapping; the thread state that used it is gone.
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.mapped) };
    }
}

/// `madvise` advice installing guard markers (Linux 6.13+; the `libc` crate lacks it).
#[cfg(target_os = "linux")]
const MADV_GUARD_INSTALL: libc::c_int = 102;

/// Whether guard markers work: [`MARKERS_UNKNOWN`] until the first marker guard is
/// installed, then [`MARKERS_YES`] or [`MARKERS_NO`] for the life of the process.
#[cfg(target_os = "linux")]
static GUARD_MARKERS: AtomicU8 = AtomicU8::new(MARKERS_UNKNOWN);
/// [`GUARD_MARKERS`]: not probed yet.
#[cfg(target_os = "linux")]
const MARKERS_UNKNOWN: u8 = 0;
/// [`GUARD_MARKERS`]: the kernel installs guard markers.
#[cfg(target_os = "linux")]
const MARKERS_YES: u8 = 1;
/// [`GUARD_MARKERS`]: it does not (`EINVAL` before Linux 6.13, or a seccomp filter's error).
#[cfg(target_os = "linux")]
const MARKERS_NO: u8 = 2;

/// Makes the page at `guard` fault on every access: a guard marker if `markers` and the
/// kernel has them (probed by the first call that tries; any error means it has not), else
/// `PROT_NONE`.
///
/// # Safety
/// `guard` is a page of a private anonymous mapping the caller owns, and nothing uses it.
#[cfg(target_os = "linux")]
unsafe fn install_guard(guard: *mut u8, page: usize, markers: bool) -> io::Result<()> {
    if markers && GUARD_MARKERS.load(Ordering::Relaxed) != MARKERS_NO {
        // SAFETY: caller contract; a marker only makes the page fault on access.
        if unsafe { libc::madvise(guard.cast(), page, MADV_GUARD_INSTALL) } == 0 {
            GUARD_MARKERS.store(MARKERS_YES, Ordering::Relaxed);
            return Ok(());
        }
        GUARD_MARKERS.store(MARKERS_NO, Ordering::Relaxed);
    }
    // SAFETY: caller contract.
    unsafe { protect_guard(guard, page) }
}

/// Makes the page at `guard` fault on every access (`PROT_NONE`; no guard markers here).
///
/// # Safety
/// `guard` is a page of a private anonymous mapping the caller owns, and nothing uses it.
#[cfg(not(target_os = "linux"))]
unsafe fn install_guard(guard: *mut u8, page: usize, _markers: bool) -> io::Result<()> {
    // SAFETY: caller contract.
    unsafe { protect_guard(guard, page) }
}

/// Makes the page at `guard` inaccessible with `mprotect`.
///
/// # Safety
/// As [`install_guard`].
unsafe fn protect_guard(guard: *mut u8, page: usize) -> io::Result<()> {
    // SAFETY: caller contract.
    if unsafe { libc::mprotect(guard.cast(), page, libc::PROT_NONE) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Drops the physical pages of `[base, base + len)`, a page-aligned range of a private
/// anonymous read-write mapping: each reads as zero on its next touch. Linux: `MADV_DONTNEED`
/// (map entries unchanged).
///
/// # Safety
/// The range is a whole-page part of a mapping the caller owns, and nothing else uses it.
#[cfg(target_os = "linux")]
unsafe fn release_pages(base: NonNull<u8>, len: usize) -> io::Result<()> {
    // SAFETY: caller contract; `MADV_DONTNEED` on private anonymous memory zero-fills it.
    if unsafe { libc::madvise(base.as_ptr().cast(), len, libc::MADV_DONTNEED) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Drops the physical pages of `[base, base + len)`, a page-aligned range of a private
/// anonymous read-write mapping: each reads as zero on its next touch. Elsewhere (macOS):
/// a fresh anonymous mapping replaces the range in place (`MAP_FIXED`); `MADV_DONTNEED` and
/// `MADV_FREE` there leave the old contents readable.
///
/// # Safety
/// The range is a whole-page part of a mapping the caller owns, and nothing else uses it.
#[cfg(not(target_os = "linux"))]
unsafe fn release_pages(base: NonNull<u8>, len: usize) -> io::Result<()> {
    // SAFETY: caller contract: replacing the range unmaps only memory the caller owns.
    let mapped = unsafe {
        libc::mmap(
            base.as_ptr().cast(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A bounded pool of free value-stack regions of one size, shared by every thread.
///
/// [`Self::take`] reuses one before mapping a new one; [`Self::give_back`] cleans a region and
/// keeps it unless the pool is full, when it is unmapped.
#[derive(Debug)]
pub struct StackPool {
    /// Usable bytes of every region the pool hands out.
    usable: usize,
    /// The most regions it keeps.
    capacity: usize,
    /// The free regions, cleaned; the most recently returned last.
    free: Mutex<Vec<StackRegion>>,
}

impl StackPool {
    /// An empty pool of regions with `usable` bytes, keeping at most `capacity` of them.
    pub const fn new(usable: usize, capacity: usize) -> Self {
        Self {
            usable,
            capacity,
            free: Mutex::new(Vec::new()),
        }
    }

    /// The most recently returned free region, or a newly reserved one: either way, every slot
    /// holds zero bits or `None`, and every slot below the `dirty_end` it was given back with
    /// (at least the bottom sentinel frame's) is zero.
    pub fn take(&self) -> io::Result<StackRegion> {
        let pooled = self.lock().pop();
        pooled.map_or_else(|| StackRegion::reserve(self.usable), Ok)
    }

    /// Keeps `region` for a later [`Self::take`], cleaned up to `dirty_end`
    /// ([`StackRegion::clean`]), or unmaps it when the pool is full (or cleaning failed).
    ///
    /// # Safety
    /// `region` came from this pool's [`Self::take`], nothing refers to its slots any more,
    /// and every slot at or above `dirty_end` holds zero bits or `None` (vm.md "Value stack":
    /// what code may write lies below the high-water mark plus the JIT's margin, and a
    /// collection that lowers the mark sets what lies above it to `None`).
    pub unsafe fn give_back(&self, mut region: StackRegion, dirty_end: *mut Value) {
        if self.lock().len() >= self.capacity {
            return;
        }
        // SAFETY: caller contract: the region is no longer in use.
        if unsafe { region.clean(dirty_end) }.is_err() {
            return;
        }
        let mut free = self.lock();
        if free.len() < self.capacity {
            free.push(region);
        }
    }

    /// The free regions, poisoning ignored: a region list cannot be left half-updated.
    fn lock(&self) -> MutexGuard<'_, Vec<StackRegion>> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The system page size.
fn page_size() -> usize {
    // SAFETY: `sysconf` has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).unwrap_or(1 << 14)
}

#[cfg(test)]
mod tests {
    use abi::Value;

    use super::{POOL_RESIDENT_BYTES, StackPool, StackRegion, page_size};

    #[test]
    fn region_is_zeroed_writable_and_rounded_to_pages() {
        let region = StackRegion::reserve(1000).expect("reserve");
        let slots = region.end().addr() - region.start().addr();
        assert!(slots >= 1000 && slots.is_multiple_of(4096), "{slots} bytes");
        // SAFETY: both slots are inside the usable part of the mapping.
        unsafe {
            assert_eq!(region.start().read().to_bits(), 0);
            let last = region.end().sub(1);
            assert_eq!(last.read().to_bits(), 0);
            last.write(Value::NONE);
            assert_eq!(last.read(), Value::NONE);
        }
    }

    /// Whether the page holding `slot` is resident.
    fn resident(slot: *mut Value) -> bool {
        let page = page_size();
        let start = slot
            .cast::<u8>()
            .wrapping_sub(slot.addr() & (page - 1))
            .cast::<libc::c_void>();
        let mut state = 0u8;
        // SAFETY: one page of a live mapping, one result byte.
        let done = unsafe { libc::mincore(start, page, (&raw mut state).cast()) };
        assert_eq!(done, 0, "mincore failed");
        state & 1 != 0
    }

    #[test]
    fn pool_reuses_zeroed_regions_and_respects_its_bound() {
        let pool = StackPool::new(1 << 20, 2);
        let shallow = pool.take().expect("take");
        let deep = pool.take().expect("take");
        let extra = pool.take().expect("take");
        let slots = POOL_RESIDENT_BYTES / size_of::<Value>();
        let (shallow_start, deep_start) = (shallow.start(), deep.start());
        // SAFETY: every slot written lies inside the usable part of its region.
        unsafe {
            shallow.start().write(Value::NONE);
            shallow.start().add(slots - 1).write(Value::NONE);
            deep.start().write(Value::NONE);
            deep.start().add(slots + 1000).write(Value::NONE);
            pool.give_back(shallow, shallow_start.add(slots));
            pool.give_back(deep, deep_start.add(slots + 1001));
            let extra_start = extra.start();
            pool.give_back(extra, extra_start);
        }
        assert_eq!(
            pool.lock().len(),
            2,
            "the third region is unmapped, not kept"
        );

        // Last in, first out: the deep region, released whole.
        let deep = pool.take().expect("take");
        assert_eq!(deep.start(), deep_start);
        assert!(!resident(deep.start()) && !resident(deep.start().wrapping_add(slots + 1000)));
        // SAFETY: slots inside the region.
        unsafe {
            assert_eq!(deep.start().read().to_bits(), 0);
            assert_eq!(deep.start().add(slots + 1000).read().to_bits(), 0);
        }

        // The shallow one, zeroed in place: its written page stays resident.
        let shallow = pool.take().expect("take");
        assert_eq!(shallow.start(), shallow_start);
        assert!(resident(shallow.start()));
        // SAFETY: slots inside the region.
        unsafe {
            assert_eq!(shallow.start().read().to_bits(), 0);
            assert_eq!(shallow.start().add(slots - 1).read().to_bits(), 0);
        }

        // Empty again: a new region is reserved.
        let fresh = pool.take().expect("take");
        assert!(fresh.start() != shallow_start && fresh.start() != deep_start);
    }

    #[test]
    fn guard_page_faults() {
        for markers in [true, false] {
            let region = StackRegion::reserve_guarded(1 << 16, markers).expect("reserve");
            assert_guard_faults(&region, &format!("fresh, markers allowed: {markers}"));
        }
        // Cleaned by releasing its pages (written past the resident prefix), then reused.
        let pool = StackPool::new(1 << 20, 1);
        let region = pool.take().expect("take");
        let (start, end) = (region.start(), region.end());
        // SAFETY: the last usable slot; the whole region counts as written.
        unsafe {
            end.sub(1).write(Value::NONE);
            pool.give_back(region, end);
        }
        let region = pool.take().expect("take");
        assert_eq!(region.start(), start, "the pooled region is reused");
        assert_guard_faults(&region, "pooled and reused");
    }

    /// Asserts that writing the first byte past `region`'s usable part kills a forked child.
    fn assert_guard_faults(region: &StackRegion, what: &str) {
        // SAFETY: the child only writes into the guard page (which must kill it) and exits
        // without touching any state shared with the parent's other threads.
        unsafe {
            let child = libc::fork();
            assert!(child >= 0, "fork failed");
            if child == 0 {
                region.end().cast::<u64>().write_volatile(1);
                libc::_exit(0);
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &raw mut status, 0), child);
            assert!(
                libc::WIFSIGNALED(status),
                "writing the guard page ({what}) did not fault (status {status})"
            );
        }
    }

    /// With guard markers the guard page is no map entry of its own; the fallback's is.
    #[cfg(target_os = "linux")]
    #[test]
    fn guard_markers_add_no_map_entry() {
        use core::sync::atomic::Ordering;

        use super::{GUARD_MARKERS, MARKERS_YES};

        let marked = StackRegion::reserve_guarded(1 << 16, true).expect("reserve");
        let protected = StackRegion::reserve_guarded(1 << 16, false).expect("reserve");
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read /proc/self/maps");
        // Whether the map entry holding the guard page is inaccessible (else it is the
        // region's own read-write entry, the guard a marker in it).
        let guard_entry = |region: &StackRegion| {
            let guard = region.end().addr();
            let line = maps
                .lines()
                .find(|line| {
                    let range = line.split(' ').next().expect("range");
                    let (start, end) = range.split_once('-').expect("start-end");
                    let parse = |hex| usize::from_str_radix(hex, 16).expect("hex address");
                    (parse(start)..parse(end)).contains(&guard)
                })
                .expect("the guard page is mapped");
            line.contains(" ---p ")
        };
        assert!(
            guard_entry(&protected),
            "the mprotect guard is its own entry"
        );
        let markers = GUARD_MARKERS.load(Ordering::Relaxed) == MARKERS_YES;
        assert_eq!(
            guard_entry(&marked),
            !markers,
            "guard markers in use: {markers}"
        );
    }
}
