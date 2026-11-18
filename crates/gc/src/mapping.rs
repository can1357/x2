//! Anonymous memory mappings placed entirely below `2**47` (PLAN.md rule V7).
//!
//! A `Value` carries 47 address bits, so every heap byte must sit below `2**47`. Most
//! systems place anonymous mappings there anyway, but arm64 Linux with 48-bit address
//! spaces does not. Like `lj_alloc.c` in LuaJIT, we pass address hints, verify where the
//! kernel put the mapping, and retry with other hints, failing loudly when none fits.
//!
//! Each mapping exposes its provenance once when created, so `Value::as_ptr` (which rebuilds
//! pointers with `with_exposed_provenance_mut`) is sound for every address inside it.

use core::ffi::c_void;
use core::iter;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};
use std::io;

use crate::error::HeapError;

/// Exclusive upper bound for every heap address.
pub const ADDRESS_LIMIT: usize = 1 << 47;

/// Fixed hints tried when the moving hint fails, spread through the low `128 TiB`; zero at the
/// end means "no hint", which already lands low on most systems.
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
static NEXT_HINT: AtomicUsize = AtomicUsize::new(HINTS[0]);

/// Initial protection of a new mapping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// Inaccessible address space, committed piecewise with [`Mapping::commit`].
    Reserved,
    /// Readable and writable from the start.
    ReadWrite,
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
        let page = page_size();
        debug_assert!(
            size > 0 && size.is_multiple_of(page),
            "mapping size {size} is not whole pages"
        );
        debug_assert!(
            align.is_power_of_two(),
            "alignment {align} is not a power of two"
        );
        let align = align.max(page);
        let span = size
            .checked_add(align - page)
            .ok_or(HeapError::TooLarge { bytes: size })?;
        let mut errno = 0;
        for hint in iter::once(NEXT_HINT.load(Ordering::Relaxed)).chain(HINTS) {
            let raw = match map_at(hint, span, access) {
                Ok(raw) => raw,
                Err(code) => {
                    errno = code;
                    continue;
                }
            };
            let start = raw.addr();
            let aligned = start.next_multiple_of(align);
            let head = aligned - start;
            if aligned
                .checked_add(size)
                .is_some_and(|end| end <= ADDRESS_LIMIT)
            {
                // SAFETY: the head and tail ranges lie inside the mapping just created, are
                // page-aligned, and nothing refers to them.
                unsafe {
                    unmap(raw, head);
                    unmap(raw.wrapping_add(head + size), span - head - size);
                }
                let base = raw.wrapping_add(head);
                let _ = base.expose_provenance();
                NEXT_HINT.store(aligned + size, Ordering::Relaxed);
                // SAFETY: mmap never returns a successful mapping at address zero.
                let base = unsafe { NonNull::new_unchecked(base) };
                return Ok(Self { base, size });
            }
            // SAFETY: `raw..raw + span` is the mapping just created, and nothing refers to it.
            unsafe {
                unmap(raw, span);
            }
        }
        Err(if errno == 0 {
            HeapError::AddressSpace { bytes: size }
        } else {
            HeapError::Os { bytes: size, errno }
        })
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
    /// multiple of the page size no larger than the mapping.
    pub fn truncate(&mut self, size: usize) {
        self.assert_inside(0, size);
        debug_assert!(
            size > 0 && size.is_multiple_of(page_size()),
            "mapping size {size} is not whole pages"
        );
        // SAFETY: the tail lies inside this mapping, which this value owns, is page-aligned,
        // and nothing refers to it any more.
        unsafe {
            unmap(self.base.as_ptr().wrapping_add(size), self.size - size);
        }
        self.size = size;
    }

    /// Makes `len` bytes at `offset` readable and writable; both are multiples of the page
    /// size. Never-touched pages read as zero.
    pub fn commit(&self, offset: usize, len: usize) -> Result<(), HeapError> {
        self.assert_inside(offset, len);
        // SAFETY: the range lies inside this mapping, which this value owns.
        let status = unsafe {
            libc::mprotect(
                self.base.as_ptr().wrapping_add(offset).cast::<c_void>(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(HeapError::Os {
                bytes: len,
                errno: last_errno(),
            })
        }
    }

    /// Gives `len` bytes at `offset` back to the system and makes them inaccessible; both are
    /// multiples of the page size. A later [`Self::commit`] sees zero bytes again.
    pub fn decommit(&self, offset: usize, len: usize) {
        self.assert_inside(offset, len);
        let start = self.base.as_ptr().wrapping_add(offset);
        // SAFETY: MAP_FIXED replaces only pages inside this mapping, which this value owns and
        // whose contents nothing refers to any more.
        let raw = unsafe {
            libc::mmap(
                start.cast::<c_void>(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            // The pages stay committed; restore the all-zero state by hand instead.
            // SAFETY: the failed call left the committed range mapped and writable.
            unsafe {
                ptr::write_bytes(start, 0, len);
            }
        }
    }

    fn assert_inside(&self, offset: usize, len: usize) {
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.size),
            "range of {len} bytes at {offset} outside a {}-byte mapping",
            self.size
        );
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this value owns the whole mapping, and the heap drops it only once no
        // object inside it is used again.
        unsafe {
            unmap(self.base.as_ptr(), self.size);
        }
    }
}

/// The system page size, queried once: on macOS `sysconf` asks the kernel each time, and
/// every large allocation rounds to pages.
pub fn page_size() -> usize {
    static PAGE_SIZE: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        // SAFETY: sysconf has no preconditions.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(size).expect("sysconf(_SC_PAGESIZE) failed")
    });
    *PAGE_SIZE
}

/// One anonymous private mapping of `len` bytes near `hint` (zero for none).
fn map_at(hint: usize, len: usize, access: Access) -> Result<*mut u8, i32> {
    let (prot, extra_flags) = match access {
        Access::Reserved => (libc::PROT_NONE, libc::MAP_NORESERVE),
        Access::ReadWrite => (libc::PROT_READ | libc::PROT_WRITE, 0),
    };
    // SAFETY: without MAP_FIXED the hint is advisory and the kernel never replaces existing
    // mappings; the result is a fresh mapping or MAP_FAILED.
    let raw = unsafe {
        libc::mmap(
            ptr::without_provenance_mut::<c_void>(hint),
            len,
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANON | extra_flags,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        Err(last_errno())
    } else {
        Ok(raw.cast::<u8>())
    }
}

/// Unmaps `len` bytes at `start`; zero lengths are skipped.
///
/// # Safety
/// The range must be page-aligned, mapped, and unreferenced from now on.
unsafe fn unmap(start: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    // SAFETY: guaranteed by the caller.
    let status = unsafe { libc::munmap(start.cast::<c_void>(), len) };
    debug_assert_eq!(status, 0, "munmap failed with errno {}", last_errno());
}

/// The calling thread's `errno`.
fn last_errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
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
