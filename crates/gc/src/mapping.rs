//! Anonymous memory mappings placed entirely below `2**47` (PLAN.md rule V7).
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

#[cfg(all(unix, not(target_os = "emscripten")))]
use core::iter;
use core::ptr::{self, NonNull};
#[cfg(all(unix, not(target_os = "emscripten")))]
use core::sync::atomic::{AtomicUsize, Ordering};
use std::io;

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
    size: usize,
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
        let base = place(size, align, access)?;
        Ok(Self { base, size })
    }

    /// First byte of the mapping.
    #[inline(always)]
    pub const fn base(&self) -> NonNull<u8> {
        self.base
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
        unsafe { self.base.add(offset) }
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
    }
}

/// Maps `size` bytes (whole pages) aligned to `align` (a power of two) and ending at or below
/// [`ADDRESS_LIMIT`], exposing their provenance.
#[cfg(all(unix, not(target_os = "emscripten")))]
fn place(size: usize, align: usize, access: Access) -> Result<NonNull<u8>, HeapError> {
    let page = page_size();
    let align = align.max(page);
    let span = size
        .checked_add(align - page)
        .ok_or(HeapError::TooLarge { bytes: size })?;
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
        if aligned
            .checked_add(size)
            .is_some_and(|end| end <= ADDRESS_LIMIT)
        {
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
            NEXT_HINT.store(aligned + size, Ordering::Relaxed);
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
fn place(size: usize, align: usize, access: Access) -> Result<NonNull<u8>, HeapError> {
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
fn place(size: usize, align: usize, _access: Access) -> Result<NonNull<u8>, HeapError> {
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
