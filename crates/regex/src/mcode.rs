//! Executable memory allocator for compiled regex machine code.
//!
//! Code pages come from [`pal::memory::allocate_code`] and are published with
//! [`pal::memory::seal_code`], which owns the platform W^X transition (`MAP_JIT` on macOS
//! `AArch64`, RW→RX elsewhere) and instruction-cache maintenance.
//!
//! Each compiled [`CodeBlock`] owns its executable memory directly (rounded up to the OS page
//! size) and releases it on drop, so `CompiledProgram` is `Send + Sync`
//! and can be cached across threads safely.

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

/// An immutable, executable machine-code buffer owned by a compiled regex kernel.
///
/// The buffer is mapped read+execute while live and unmapped on [`Drop`].
/// Because the bytes are never mutated after publication, sharing `&CodeBlock` across
/// threads is sound.
#[derive(Debug)]
pub struct CodeBlock {
    base: NonNull<u8>,
    mapped_len: usize,
    code_len: usize,
}

// SAFETY: The mapped bytes are immutable and executable once constructed; `Drop` runs only
// after the last owner releases the `CodeBlock`.
unsafe impl Send for CodeBlock {}
// SAFETY: Concurrent threads may execute the same immutable machine code safely.
unsafe impl Sync for CodeBlock {}

impl CodeBlock {
    /// Allocates executable memory, copies `bytes` into it, flushes the instruction cache,
    /// and switches the mapping to read+execute.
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
        let page = memory::page_size();
        let mapped_len = bytes
            .len()
            .checked_add(page - 1)
            .map(|n| n & !(page - 1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "code size overflow"))?;
        let base = memory::allocate_code(mapped_len)?;
        // SAFETY: `base` points to `mapped_len >= bytes.len()` writable bytes owned by this call.
        let sealed = unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.as_ptr(), bytes.len());
            memory::seal_code(base, mapped_len, bytes.len())
        };
        if let Err(err) = sealed {
            // SAFETY: the mapping is still owned here after a failed seal and is released once.
            let _ = unsafe { memory::release(base, mapped_len) };
            return Err(err);
        }
        CODE_EPOCH.fetch_add(1, Ordering::Release);
        Ok(Self {
            base,
            mapped_len,
            code_len: bytes.len(),
        })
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

    /// Mapped size in bytes (multiple of OS page size).
    #[inline]
    pub const fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Raw slice of the committed machine code bytes (readable since the mapping is RX).
    #[inline]
    pub const fn bytes(&self) -> &[u8] {
        // SAFETY: `base..base + code_len` is mapped readable for the lifetime of `self`.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.code_len) }
    }
}

impl Drop for CodeBlock {
    fn drop(&mut self) {
        // SAFETY: `base`/`mapped_len` came from `allocate_code` and is released once.
        let _ = unsafe { memory::release(self.base, self.mapped_len) };
    }
}
