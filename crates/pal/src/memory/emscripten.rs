//! Aligned, zeroed blocks in Emscripten linear memory; no per-page protection.

use std::io;
use std::ptr::{self, NonNull};

/// Allocation granularity used by the heap and value stack, not a Wasm memory page.
pub const fn page_size() -> usize {
    4096
}

/// Access to a value-stack allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Readable and writable for the lifetime of the allocation.
    ReadWrite,
}

/// Allocates zeroed writable bytes at page granularity.
pub fn allocate(len: usize, Access::ReadWrite: Access) -> io::Result<NonNull<u8>> {
    allocate_aligned(len, page_size())
}

/// Allocates a zeroed block with at least `align` alignment, without moving other blocks.
pub fn allocate_aligned(len: usize, align: usize) -> io::Result<NonNull<u8>> {
    let mut raw = ptr::null_mut();
    // SAFETY: `raw` is an out-pointer. posix_memalign rejects invalid alignment.
    let status = unsafe { libc::posix_memalign(&raw mut raw, align.max(page_size()), len) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    let base = NonNull::new(raw.cast::<u8>()).ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    // SAFETY: the fresh allocation owns `len` bytes.
    unsafe { base.as_ptr().write_bytes(0, len) };
    Ok(base)
}

/// Frees a whole allocation for reuse by the allocator. Linear memory does not shrink.
///
/// # Safety
/// `base` must be the start of a live allocation from this module, with no remaining users.
pub unsafe fn release(base: NonNull<u8>, _len: usize) -> io::Result<()> {
    // SAFETY: the address came from posix_memalign and is relinquished by the caller.
    unsafe { libc::free(base.as_ptr().cast()) };
    Ok(())
}
