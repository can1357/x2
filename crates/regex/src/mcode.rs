//! Executable storage for immutable backtracking and DFA kernels.
//!
//! Apple silicon can publish sub-page kernels because its `MAP_JIT` write windows are
//! thread-local. On hosts where protection applies to a whole page for all threads,
//! each kernel needs its own mapping to avoid taking execute access away from readers.

use core::ptr::NonNull;
use pal::memory;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic counter bumped after every code write window closes.
static CODE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Returns the number of committed machine-code generations so far.
pub fn code_epoch() -> u64 {
    CODE_EPOCH.load(Ordering::Acquire)
}

#[derive(Debug)]
struct Mapping {
    base: NonNull<u8>,
    len: usize,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: this is the last owner of the complete mapping.
        let _ = unsafe { memory::release(self.base, self.len) };
    }
}

// SAFETY: the mapping outlives every code block that can read or execute it. Only
// the allocating thread may write, and only to bytes it has not published yet.
unsafe impl Send for Mapping {}
// SAFETY: no published range is ever overwritten or made non-executable for readers.
unsafe impl Sync for Mapping {}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod storage {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Arc, Weak};

    pub(super) type Owner = Arc<Mapping>;
    const CHUNK: usize = 64 * 1024;

    // Weak so even the current slab is unmapped on the last kernel's drop. A
    // full slab is retired as a unit; no freelist, writer lock, or fork hook.
    thread_local! {
        static CURSOR: RefCell<(Weak<Mapping>, usize)> = const { RefCell::new((Weak::new(), 0)) };
    }

    pub(super) fn publish(bytes: &[u8]) -> io::Result<(Owner, NonNull<u8>)> {
        let size = rounded(bytes.len(), 16)?;
        let (owner, offset) = CURSOR.with_borrow_mut(|(current, next)| -> io::Result<_> {
            if let Some(owner) = current.upgrade()
                && size <= owner.len - *next
            {
                let offset = *next;
                *next += size;
                return Ok((owner, offset));
            }
            let len = rounded(size.max(CHUNK), memory::page_size())?;
            let owner = Arc::new(Mapping { base: memory::allocate_jit_slab(len)?, len });
            if size < CHUNK {
                *current = Arc::downgrade(&owner);
                *next = size;
            }
            Ok((owner, 0))
        })?;
        // SAFETY: the bump cursor reserved `[offset, offset + size)` inside `owner`'s mapping.
        let base = unsafe { owner.base.add(offset) };
        // SAFETY: that range is this thread's unpublished reservation, so nothing reads or
        // executes it yet; the write window affects only this thread, which calls no
        // generated code inside it, and the flush covers exactly the bytes just copied.
        unsafe {
            memory::slab::protect(owner.base, owner.len, true)?;
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.as_ptr(), bytes.len());
            memory::enable_jit_execution();
            memory::flush_instruction_cache(base, bytes.len())?;
        }
        Ok((owner, base))
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod storage {
    use super::*;

    pub(super) type Owner = Mapping;

    pub(super) fn publish(bytes: &[u8]) -> io::Result<(Owner, NonNull<u8>)> {
        let len = rounded(bytes.len(), memory::page_size())?;
        let base = memory::allocate_code(len)?;
        let owner = Mapping { base, len };
        // SAFETY: the whole writable mapping is private until publication; the
        // owner releases it on failure as well as after successful use.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.as_ptr(), bytes.len());
            memory::seal_code(base, len, bytes.len())?;
        }
        Ok((owner, base))
    }
}

fn rounded(size: usize, alignment: usize) -> io::Result<usize> {
    size.checked_next_multiple_of(alignment)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "code size overflow"))
}

/// An immutable executable range and the mapping that keeps it alive.
#[derive(Debug)]
pub struct CodeBlock {
    base: NonNull<u8>,
    mapping: storage::Owner,
    code_len: usize,
}

// SAFETY: the owning mapping keeps the address stable even if this block is moved.
unsafe impl Send for CodeBlock {}
// SAFETY: readers only have access to immutable, already-published bytes.
unsafe impl Sync for CodeBlock {}

impl CodeBlock {
    /// Copies machine code into executable memory and publishes it to the instruction cache.
    ///
    /// # Errors
    /// Returns an I/O error if mapping or changing page protection fails, or if `bytes` is empty.
    pub fn new(bytes: &[u8]) -> io::Result<Self> {
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot allocate empty executable code block",
            ));
        }
        let (mapping, base) = storage::publish(bytes)?;
        CODE_EPOCH.fetch_add(1, Ordering::Release);
        Ok(Self { base, mapping, code_len: bytes.len() })
    }

    /// Address of the first instruction byte.
    #[inline]
    pub const fn as_ptr(&self) -> *const u8 {
        self.base.as_ptr().cast_const()
    }

    /// Length of the committed machine code in bytes.
    #[inline]
    pub const fn len(&self) -> usize {
        self.code_len
    }

    /// Whether the code block has zero length (never true for constructed blocks).
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.code_len == 0
    }

    /// Size of the backing mapping, which can be shared by several blocks.
    #[inline]
    pub fn mapped_len(&self) -> usize {
        self.mapping.len
    }

    /// Raw slice of the committed machine code bytes.
    #[inline]
    pub const fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping keeps the immutable range readable for the lifetime of `self`.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.code_len) }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn sibling_kernels_share_storage_until_the_last_owner_drops() {
        let a = CodeBlock::new(&[1; 7]).unwrap();
        let b = CodeBlock::new(&[2; 23]).unwrap();
        let slab = Arc::downgrade(&a.mapping);
        assert!(Arc::ptr_eq(&a.mapping, &b.mapping));
        assert_eq!(b.as_ptr().addr() - a.as_ptr().addr(), 16);
        let large = CodeBlock::new(&vec![3; a.mapped_len() + 1]).unwrap();
        assert!(!Arc::ptr_eq(&a.mapping, &large.mapping));
        drop(a);
        std::thread::spawn(move || assert_eq!(b.bytes(), &[2; 23])).join().unwrap();
        assert!(slab.upgrade().is_none());
    }
}
