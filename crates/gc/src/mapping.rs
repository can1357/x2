//! Anonymous memory mappings placed entirely below `2**47` (rule V7).
//!
//! A `Value` carries 47 address bits, so every heap byte must sit below `2**47`. Most
//! systems place anonymous mappings there anyway, but arm64 Linux with 48-bit address
//! spaces does not. Like `lj_alloc.c` in LuaJIT, we pass address hints, verify where the
//! kernel put the mapping, and retry with other hints, failing loudly when none fits.
//!
//! On Windows, [`pal::memory::allocate_below`] places each reservation itself: its address
//! requirements bound the end below `2**47` and set the alignment, so no hints or trimming are
//! needed. Windows releases only whole reservations, so [`Mapping::truncate`] decommits the
//! tail there (its memory goes back; its address space stays reserved until the mapping is
//! dropped), and read-write mappings are charged against the system commit limit when
//! created, since Windows does not overcommit.
//!
//! Each mapping exposes its provenance once when created, so `Value::as_ptr` (which rebuilds
//! pointers with `with_exposed_provenance_mut`) is sound for every address inside it.
//!
//! A *growable* mapping ([`Mapping::map_growable`]) maps a prefix of a larger range it
//! *claims*, and [`Mapping::grow`] maps more of the claim exactly at its end. On macOS a
//! reservation's cost grows with its size, about 0.8 µs per GiB to map and again to unmap at
//! exit: mapping all 64 GiB of the default arena reservation up front cost every process
//! about 0.1 ms. Placement keeps claims free of this module's own mappings ([`CLAIMS`]), and
//! systems place unhinted mappings far from them (low addresses on macOS, top-down below the
//! stack on Linux), so a claim grows to its full size unless foreign code maps inside it.
//! Windows releases only whole reservations and Emscripten has no address space to spare,
//! so there a growable mapping maps its whole claim at once.

#[cfg(all(unix, not(target_os = "emscripten")))]
use core::iter;
use core::ptr::{self, NonNull};
#[cfg(all(unix, not(target_os = "emscripten")))]
use core::sync::atomic::{AtomicUsize, Ordering};
use std::io;
#[cfg(all(unix, not(target_os = "emscripten")))]
use std::sync::{Mutex, PoisonError};

use pal::memory;

use crate::error::HeapError;

/// The system page size, queried once: on macOS `sysconf` asks the kernel each time, and
/// every large allocation rounds to pages.
pub use pal::memory::page_size;

/// Exclusive upper bound for every heap address.
#[cfg(not(target_os = "emscripten"))]
pub const ADDRESS_LIMIT: usize = 1 << 47;

/// Fixed hints tried when the moving hint fails, spread through the low `128 TiB`; zero at the
/// end means "no hint", which already lands low on most systems.
#[cfg(all(unix, not(target_os = "emscripten")))]
const HINTS: [usize; 7] = [
    0x1000_0000_0000,
    0x2000_0000_0000,
    0x0800_0000_0000,
    0x3000_0000_0000,
    0x0200_0000_0000,
    0x0040_0000_0000,
    0,
];

/// Where the next mapping is tried first: just past the latest successful one. Only a hint
/// shared by every heap in the process; correctness never depends on it.
#[cfg(all(unix, not(target_os = "emscripten")))]
static NEXT_HINT: AtomicUsize = AtomicUsize::new(HINTS[0]);

/// The claims of live growable mappings, as `start..end` address pairs (each mapping's mapped
/// prefix included): [`place`] refuses a mapping that overlaps one, so a claim stays free for
/// its owner to grow into.
#[cfg(all(unix, not(target_os = "emscripten")))]
static CLAIMS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Makes `address` the first place the next mapping is tried: a heap restored from an image
/// asks for the arena base it was captured at (ADR 0213), so its objects keep their
/// addresses. Only a hint; nothing depends on it being honoured.
pub(crate) fn prefer_next(address: usize) {
    #[cfg(all(unix, not(target_os = "emscripten")))]
    NEXT_HINT.store(address, Ordering::Relaxed);
    #[cfg(not(all(unix, not(target_os = "emscripten"))))]
    let _ = address;
}

/// Initial protection of a new mapping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// Inaccessible address space, committed piecewise with [`Mapping::commit`].
    Reserved,
    /// Readable and writable from the start.
    ReadWrite,
}

#[cfg(not(target_os = "emscripten"))]
impl Access {
    /// The platform layer's equivalent.
    const fn pal(self) -> memory::Access {
        match self {
            Self::Reserved => memory::Access::Reserved,
            Self::ReadWrite => memory::Access::ReadWrite,
        }
    }
}

/// An owned anonymous mapping below [`ADDRESS_LIMIT`], unmapped on drop.
#[derive(Debug)]
pub struct Mapping {
    base: NonNull<u8>,
    /// Bytes mapped from `base`.
    size: usize,
    /// Bytes from `base` the mapping may grow to ([`Self::grow`]); `size` for one that
    /// cannot grow. Past `size` the range is listed in [`CLAIMS`].
    claimed: usize,
}

impl Mapping {
    /// Maps `size` zeroed bytes ending at or below [`ADDRESS_LIMIT`].
    ///
    /// `size` is a multiple of the page size. The start is aligned to `align`, a power of
    /// two; page alignment is implied.
    pub fn map_low(size: usize, align: usize, access: Access) -> Result<Self, HeapError> {
        debug_assert!(
            size > 0 && size.is_multiple_of(page_size()),
            "mapping size {size} is not whole pages"
        );
        debug_assert!(
            align.is_power_of_two(),
            "alignment {align} is not a power of two"
        );
        let base = place(size, size, align, access)?;
        Ok(Self { base, size, claimed: size })
    }

    /// Like [`Self::map_low`] for `size` bytes, but claims `claimed` bytes from the start
    /// (a multiple of the page size, at least `size`), also ending at or below
    /// [`ADDRESS_LIMIT`], for [`Self::grow`]. Where mappings cannot grow, maps all `claimed`.
    pub fn map_growable(
        size: usize,
        claimed: usize,
        align: usize,
        access: Access,
    ) -> Result<Self, HeapError> {
        debug_assert!(
            size > 0 && size <= claimed && claimed.is_multiple_of(page_size()),
            "growable mapping of {size} bytes claiming {claimed}"
        );
        #[cfg(any(not(unix), target_os = "emscripten"))]
        let size = claimed;
        debug_assert!(
            size.is_multiple_of(page_size()),
            "mapping size {size} is not whole pages"
        );
        debug_assert!(
            align.is_power_of_two(),
            "alignment {align} is not a power of two"
        );
        let base = place(size, claimed, align, access)?;
        Ok(Self { base, size, claimed })
    }

    /// Maps the claim up to `size` bytes from the start (a multiple of the page size, past
    /// the current size and at most [`Self::claimed`]) with the mapping's `access`, exactly
    /// at the current end.
    ///
    /// # Errors
    /// [`HeapError::Os`] when the system refuses the pages, and [`HeapError::AddressSpace`]
    /// when a foreign mapping lies in the way: then the mapping gives up the rest of its claim
    /// and stays at its current size.
    pub fn grow(&mut self, size: usize, access: Access) -> Result<(), HeapError> {
        debug_assert!(
            size > self.size && size <= self.claimed && size.is_multiple_of(page_size()),
            "growing a {}-byte mapping claiming {} to {size}",
            self.size,
            self.claimed
        );
        #[cfg(any(not(unix), target_os = "emscripten"))]
        {
            let _ = access;
            unreachable!("only Unix mappings claim more than they map")
        }
        #[cfg(all(unix, not(target_os = "emscripten")))]
        {
            let end = self.addr() + self.size;
            let len = size - self.size;
            let raw = memory::allocate_near(end, len, access.pal()).map_err(|error| HeapError::Os {
                bytes: len,
                errno: errno(&error),
            })?;
            if raw.addr().get() != end {
                // SAFETY: the mapping was just created elsewhere, and nothing refers to it.
                unsafe { unmap(raw, len) };
                self.release_claim();
                self.claimed = self.size;
                return Err(HeapError::AddressSpace { bytes: size });
            }
            let _ = raw.as_ptr().expose_provenance();
            self.size = size;
            if self.size == self.claimed {
                self.release_claim();
            }
            Ok(())
        }
    }

    /// Bytes the mapping may grow to ([`Self::grow`]), its size when it cannot grow.
    #[inline(always)]
    pub const fn claimed(&self) -> usize {
        self.claimed
    }

    /// Removes this mapping's entry from [`CLAIMS`], if it has one.
    fn release_claim(&self) {
        #[cfg(all(unix, not(target_os = "emscripten")))]
        if self.claimed > self.size {
            let start = self.addr();
            let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(index) = claims.iter().position(|&(claim, _)| claim == start) {
                claims.swap_remove(index);
            }
        }
    }

    /// First byte of the mapping. Rebuilt from the exposed address, so the pointers derived
    /// from it reach the parts [`Self::grow`] mapped later, too.
    #[inline(always)]
    pub fn base(&self) -> NonNull<u8> {
        // SAFETY: the base of a live mapping is not null.
        unsafe { NonNull::new_unchecked(ptr::with_exposed_provenance_mut(self.base.addr().get())) }
    }

    /// Address of the first byte of the mapping.
    #[inline(always)]
    pub fn addr(&self) -> usize {
        self.base.addr().get()
    }

    /// Length of the mapping in bytes.
    #[inline(always)]
    pub const fn size(&self) -> usize {
        self.size
    }

    /// Gives the tail past the first `size` bytes back to the system; `size` is a nonzero
    /// multiple of the page size no larger than the mapping. On Windows the tail's address
    /// space stays reserved, inaccessible, until the mapping is dropped.
    #[cfg(not(target_os = "emscripten"))]
    pub fn truncate(&mut self, size: usize) {
        self.assert_inside(0, size);
        debug_assert!(
            size > 0 && size.is_multiple_of(page_size()),
            "mapping size {size} is not whole pages"
        );
        debug_assert_eq!(self.claimed, self.size, "truncating a growable mapping");
        let tail = self.at(size);
        let len = self.size - size;
        // SAFETY: the tail lies inside this mapping, which this value owns, is page-aligned,
        // and nothing refers to it any more.
        unsafe {
            #[cfg(unix)]
            unmap(tail, len);
            // Only whole reservations can be released: the tail's memory goes back now, its
            // address space with the rest when the mapping is dropped.
            #[cfg(windows)]
            {
                let status = memory::discard(tail, len);
                debug_assert!(status.is_ok(), "decommitting a mapping tail failed: {status:?}");
            }
        }
        self.size = size;
        self.claimed = size;
    }

    /// Makes `len` bytes at `offset` readable and writable; both are multiples of the page
    /// size. Never-touched pages read as zero; on Windows, pages already committed keep their
    /// contents. In Emscripten the allocation is already writable; commit validates the range.
    pub fn commit(&self, offset: usize, len: usize) -> Result<(), HeapError> {
        self.assert_inside(offset, len);
        #[cfg(target_os = "emscripten")]
        return Ok(());
        #[cfg(not(target_os = "emscripten"))]
        // SAFETY: the page-aligned range lies inside this mapping, which this value owns.
        unsafe { memory::commit(self.at(offset), len) }.map_err(|error| HeapError::Os {
            bytes: len,
            errno: errno(&error),
        })
    }

    /// Discards the contents of a range. A later [`Self::commit`] sees zero bytes again.
    /// Emscripten clears the range in place because linear memory cannot decommit pages.
    pub fn decommit(&self, offset: usize, len: usize) {
        self.assert_inside(offset, len);
        let start = self.at(offset);
        #[cfg(not(target_os = "emscripten"))]
        // SAFETY: the relinquished range lies inside this owned mapping.
        if unsafe { memory::discard(start, len) }.is_ok() {
            return;
        }
        // SAFETY: the range is writable after a failed discard, or always on Emscripten.
        unsafe { ptr::write_bytes(start.as_ptr(), 0, len) };
    }

    /// The byte `offset` bytes into the mapping; `offset` is at most its size.
    fn at(&self, offset: usize) -> NonNull<u8> {
        debug_assert!(offset <= self.size, "offset {offset} past the mapping");
        // SAFETY: the offset stays inside the mapping or one past its end.
        unsafe { self.base().add(offset) }
    }

    fn assert_inside(&self, offset: usize, len: usize) {
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.size),
            "range of {len} bytes at {offset} outside a {}-byte mapping",
            self.size
        );
    }
}

// SAFETY: a mapping owns its pages like a `Box` owns its allocation; any thread may use or
// unmap them once it holds the value.
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this value owns the whole mapping, and the heap drops it only once no
        // object inside it is used again. On Windows the base is the reservation's own, and
        // releasing it frees the whole reservation, including a tail that `truncate` only
        // decommitted.
        unsafe { unmap(self.base, self.size) };
        self.release_claim();
    }
}

/// Maps `size` bytes (whole pages) aligned to `align` (a power of two) and claims `claim`
/// bytes (at least `size`) from the start, the claim ending at or below [`ADDRESS_LIMIT`] and
/// overlapping no other in [`CLAIMS`]; exposes the mapping's provenance. A claim past `size`
/// joins [`CLAIMS`], and the next mapping is tried past its end.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn place(size: usize, claim: usize, align: usize, access: Access) -> Result<NonNull<u8>, HeapError> {
    let page = page_size();
    let align = align.max(page);
    let span = size
        .checked_add(align - page)
        .ok_or(HeapError::TooLarge { bytes: size })?;
    // Held across the attempts, so no other thread's claim lands on this one meanwhile.
    let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut last_errno = 0;
    for hint in iter::once(NEXT_HINT.load(Ordering::Relaxed)).chain(HINTS) {
        let raw = match memory::allocate_near(hint, span, access.pal()) {
            Ok(raw) => raw,
            Err(error) => {
                last_errno = errno(&error);
                continue;
            }
        };
        let start = raw.addr().get();
        let aligned = start.next_multiple_of(align);
        let head = aligned - start;
        let fits = aligned.checked_add(claim).is_some_and(|end| {
            end <= ADDRESS_LIMIT
                && !claims
                    .iter()
                    .any(|&(start, claimed_end)| aligned < claimed_end && start < end)
        });
        if fits {
            // SAFETY: `head + size <= span`, so both stay inside the mapping just created or
            // one past its end.
            let (base, tail) = unsafe { (raw.add(head), raw.add(head + size)) };
            // SAFETY: the head and tail ranges lie inside the mapping just created, are
            // page-aligned, and nothing refers to them.
            unsafe {
                unmap(raw, head);
                unmap(tail, span - head - size);
            }
            let _ = base.as_ptr().expose_provenance();
            if claim > size {
                claims.push((aligned, aligned + claim));
            }
            NEXT_HINT.store(aligned + claim, Ordering::Relaxed);
            return Ok(base);
        }
        // SAFETY: `raw..raw + span` is the mapping just created, and nothing refers to it.
        unsafe {
            unmap(raw, span);
        }
    }
    Err(if last_errno == 0 {
        HeapError::AddressSpace { bytes: size }
    } else {
        HeapError::Os {
            bytes: size,
            errno: last_errno,
        }
    })
}

/// Reserves `size` bytes (whole pages) aligned to `align` (a power of two) and ending at or
/// below [`ADDRESS_LIMIT`], committing them for [`Access::ReadWrite`], and exposes their
/// provenance. One reservation honours both bounds, so it is exactly the mapping and its base
/// is the one [`unmap`] releases.
#[cfg(windows)]
fn place(size: usize, _claim: usize, align: usize, access: Access) -> Result<NonNull<u8>, HeapError> {
    let base = memory::allocate_below(size, align, ADDRESS_LIMIT, access.pal()).map_err(
        |error| match error.raw_os_error() {
            Some(errno) => HeapError::Os { bytes: size, errno },
            // No range below the limit is large enough.
            None => HeapError::AddressSpace { bytes: size },
        },
    )?;
    if base
        .addr()
        .get()
        .checked_add(size)
        .is_none_or(|end| end > ADDRESS_LIMIT)
    {
        // The requirements rule this out; fail loudly rather than hand out addresses a
        // `Value` cannot hold.
        // SAFETY: the reservation was just created and is not handed out.
        unsafe { unmap(base, size) };
        return Err(HeapError::AddressSpace { bytes: size });
    }
    debug_assert!(
        base.addr().get().is_multiple_of(align),
        "reservation misaligned for {align}"
    );
    let _ = base.as_ptr().expose_provenance();
    Ok(base)
}

/// Allocates the whole arena or large object in linear memory. Every Wasm32 address fits.
#[cfg(target_os = "emscripten")]
fn place(size: usize, _claim: usize, align: usize, _access: Access) -> Result<NonNull<u8>, HeapError> {
    let base = memory::allocate_aligned(size, align).map_err(|error| HeapError::Os {
        bytes: size,
        errno: errno(&error),
    })?;
    let _ = base.as_ptr().expose_provenance();
    Ok(base)
}

/// Unmaps `len` bytes at `start`; zero lengths are skipped. On Windows `start` must be the
/// base of a reservation made by [`place`], all of which is released.
///
/// # Safety
/// The range must be page-aligned, mapped, owned by the caller, and unreferenced from now on.
unsafe fn unmap(start: NonNull<u8>, len: usize) {
    // SAFETY: guaranteed by the caller.
    let status = unsafe { memory::release(start, len) };
    debug_assert!(status.is_ok(), "unmapping {len} bytes failed: {status:?}");
}

/// The OS error code carried by `error`: `errno`, or the Win32 error on Windows.
fn errno(error: &io::Error) -> i32 {
    error.raw_os_error().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use core::slice;

    use super::{ADDRESS_LIMIT, Access, Mapping, page_size};

    #[test]
    fn read_write_mappings_are_low_zeroed_and_writable() {
        let size = 4 * page_size();
        let mapping = Mapping::map_low(size, 1, Access::ReadWrite).expect("map");
        assert!(mapping.addr().is_multiple_of(page_size()));
        assert!(mapping.addr() + size <= ADDRESS_LIMIT);
        assert_eq!(mapping.size(), size);
        // SAFETY: the mapping is readable and writable for `size` bytes and owned here.
        let bytes = unsafe { slice::from_raw_parts_mut(mapping.base().as_ptr(), size) };
        assert!(bytes.iter().all(|&byte| byte == 0));
        bytes[size - 1] = 0xa5;
        assert_eq!(bytes[size - 1], 0xa5);
    }

    #[test]
    fn reservations_honour_alignment_and_commit_on_demand() {
        let align = 1 << 18;
        let size = 8 * align;
        let mapping = Mapping::map_low(size, align, Access::Reserved).expect("reserve");
        assert!(mapping.addr().is_multiple_of(align));
        assert!(mapping.addr() + size <= ADDRESS_LIMIT);
        mapping.commit(3 * align, align).expect("commit");
        // SAFETY: the committed range is readable and writable.
        let chunk =
            unsafe { slice::from_raw_parts_mut(mapping.base().as_ptr().add(3 * align), align) };
        assert!(chunk.iter().all(|&byte| byte == 0));
        chunk[0] = 1;
        chunk[align - 1] = 2;
        assert_eq!((chunk[0], chunk[align - 1]), (1, 2));
    }

    #[test]
    fn decommitted_pages_read_as_zero_when_committed_again() {
        let page = page_size();
        let mapping = Mapping::map_low(4 * page, 1, Access::Reserved).expect("reserve");
        mapping.commit(page, 2 * page).expect("commit");
        // SAFETY: the committed range is readable and writable.
        let bytes =
            unsafe { slice::from_raw_parts_mut(mapping.base().as_ptr().add(page), 2 * page) };
        bytes.fill(0x5a);
        mapping.decommit(page, 2 * page);
        mapping.commit(page, 2 * page).expect("commit again");
        // SAFETY: as above; the old view is not used again.
        let bytes = unsafe { slice::from_raw_parts(mapping.base().as_ptr().add(page), 2 * page) };
        assert!(bytes.iter().all(|&byte| byte == 0));
    }

    /// A growable mapping's claim stays free of later mappings, so it grows in place: the
    /// base stays, and the grown part commits and reads as zero like the rest.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    #[test]
    fn growable_mappings_keep_their_claim_and_grow_in_place() {
        let page = page_size();
        let mut mapping =
            Mapping::map_growable(4 * page, 64 * page, page, Access::Reserved).expect("reserve");
        let base = mapping.addr();
        assert_eq!((mapping.size(), mapping.claimed()), (4 * page, 64 * page));
        let others: Vec<Mapping> = (0..16)
            .map(|_| Mapping::map_low(page, 1, Access::ReadWrite).expect("map"))
            .collect();
        for other in &others {
            assert!(
                other.addr() + page <= base || other.addr() >= base + 64 * page,
                "{:#x} inside the claim at {base:#x}",
                other.addr()
            );
        }
        mapping.grow(64 * page, Access::Reserved).expect("grow");
        assert_eq!((mapping.addr(), mapping.size()), (base, 64 * page));
        mapping.commit(63 * page, page).expect("commit");
        // SAFETY: the committed page is readable and writable.
        let bytes = unsafe { slice::from_raw_parts_mut(mapping.base().as_ptr().add(63 * page), page) };
        assert!(bytes.iter().all(|&byte| byte == 0));
        bytes[page - 1] = 7;
        assert_eq!(bytes[page - 1], 7);
    }

    /// A foreign mapping at the end of the mapped part makes the growth fail without moving
    /// or unmapping anything, and the mapping gives up the rest of its claim.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    #[test]
    fn a_blocked_growth_gives_up_the_claim() {
        let page = page_size();
        let mut mapping =
            Mapping::map_growable(2 * page, 16 * page, page, Access::Reserved).expect("reserve");
        let end = mapping.addr() + 2 * page;
        let foreign = pal::memory::allocate_near(end, page, pal::memory::Access::ReadWrite)
            .expect("foreign mapping");
        if foreign.addr().get() == end {
            assert!(matches!(
                mapping.grow(16 * page, Access::Reserved),
                Err(crate::error::HeapError::AddressSpace { .. })
            ));
            assert_eq!((mapping.size(), mapping.claimed()), (2 * page, 2 * page));
            // SAFETY: the foreign page is mapped read-write and owned here.
            unsafe { foreign.as_ptr().write(1) };
        }
        drop(mapping);
        // SAFETY: as above; dropping the mapping left the foreign page alone.
        unsafe {
            assert!(foreign.addr().get() != end || foreign.as_ptr().read() == 1);
            pal::memory::release(foreign, page).expect("release");
        }
    }

    #[test]
    fn successive_mappings_do_not_overlap() {
        let size = page_size();
        let mappings: Vec<Mapping> = (0..16)
            .map(|_| Mapping::map_low(size, 1, Access::ReadWrite).expect("map"))
            .collect();
        let mut starts: Vec<usize> = mappings.iter().map(Mapping::addr).collect();
        starts.sort_unstable();
        for pair in starts.windows(2) {
            assert!(pair[0] + size <= pair[1], "{pair:x?}");
        }
    }
}
