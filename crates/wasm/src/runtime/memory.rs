//! `WebAssembly` linear memory backed by a virtual-address reservation.
//!
//! [`LinearMemory::new`] reserves the memory's whole maximum size (4 GiB when unbounded) as
//! inaccessible address space ([`Access::Reserved`]), which costs no physical memory, and
//! makes the initial pages readable and writable ([`Access::ReadWrite`]; on Windows this
//! commits them against the system commit limit). [`LinearMemory::grow`] makes further
//! pages accessible in place, so the base address never moves: AOT code, Python
//! `memoryview`s and raw pointers held by the embedder stay valid across `memory.grow`.
//! Accesses are bounds-checked explicitly against [`LinearMemory::size_bytes`]; nothing relies
//! on faults in the inaccessible tail.
//!
//! An embedder that hands out views of the memory whose length must follow growth (the JS
//! API's `Memory.prototype.buffer`, detached by every `memory.grow`) registers a
//! [`GrowthListener`]; growth from guest code and from the host both reach it.

use core::any::Any;
use core::fmt;
use core::ptr::{self, NonNull};
use core::slice;
use std::rc::Rc;

use pal::memory::{self, Access};

use crate::types::{LinkError, Trap, TrapCode, WasmError};

/// Bytes per `WebAssembly` page.
pub const WASM_PAGE_SIZE: usize = 65_536;

/// Largest page count of a 32-bit memory (4 GiB).
pub const MAX_WASM_PAGES: u32 = 65_536;

/// Embedder state told when a [`LinearMemory`] gains pages.
pub trait GrowthListener: Any {
    /// Runs after [`LinearMemory::grow`] added pages, while the memory is still borrowed by
    /// the grower: it must not access the memory.
    fn grown(&self);
}

/// A linear memory: [`Self::size_pages`] accessible pages at a fixed base address.
pub struct LinearMemory {
    /// Start of the reservation (dangling when `reserve_bytes == 0`).
    base: NonNull<u8>,
    /// Bytes of address space reserved by [`memory::allocate`]; `0` means nothing is reserved.
    reserve_bytes: usize,
    /// Current page count; the first `pages * WASM_PAGE_SIZE` bytes are readable and writable.
    pages: u32,
    /// Declared maximum page count.
    max_pages: Option<u32>,
    /// Told about every growth that adds pages.
    listener: Option<Rc<dyn GrowthListener>>,
}

fn resource_error(what: String) -> WasmError {
    WasmError::Link(LinkError::ResourceExhausted(what.into()))
}

fn oob() -> Trap {
    Trap::new(TrapCode::MemoryOutOfBounds)
}

/// The byte range `offset .. offset + len` if it lies within `size` bytes.
const fn checked_range(offset: usize, len: usize, size: usize) -> Option<usize> {
    match offset.checked_add(len) {
        Some(end) if end <= size => Some(end),
        _ => None,
    }
}

impl LinearMemory {
    /// A memory of `min_pages` zeroed pages that may grow to `max_pages` (or to
    /// [`MAX_WASM_PAGES`] when unbounded).
    pub fn new(min_pages: u32, max_pages: Option<u32>) -> Result<Self, WasmError> {
        let limit = max_pages.unwrap_or(MAX_WASM_PAGES);
        if limit > MAX_WASM_PAGES || min_pages > limit {
            return Err(resource_error(format!(
                "memory of {min_pages} pages (maximum {limit}, at most {MAX_WASM_PAGES})"
            )));
        }
        let reserve_bytes = limit as usize * WASM_PAGE_SIZE;
        if reserve_bytes == 0 {
            return Ok(Self {
                base: NonNull::dangling(),
                reserve_bytes: 0,
                pages: 0,
                max_pages,
                listener: None,
            });
        }
        let Ok(base) = memory::allocate(reserve_bytes, Access::Reserved) else {
            return Err(resource_error(format!(
                "{reserve_bytes} bytes of address space for linear memory"
            )));
        };
        let mut memory = Self {
            base,
            reserve_bytes,
            pages: 0,
            max_pages,
            listener: None,
        };
        // On failure `memory` drops and releases the reservation.
        if memory.grow(min_pages) < 0 {
            return Err(resource_error(format!(
                "{min_pages} pages of linear memory"
            )));
        }
        Ok(memory)
    }

    /// Current size in pages.
    pub const fn size_pages(&self) -> u32 {
        self.pages
    }

    /// Current size in bytes.
    pub const fn size_bytes(&self) -> usize {
        self.pages as usize * WASM_PAGE_SIZE
    }

    /// Declared maximum size in pages.
    pub const fn max_pages(&self) -> Option<u32> {
        self.max_pages
    }

    /// The registered growth listener, if any.
    pub fn listener(&self) -> Option<&Rc<dyn GrowthListener>> {
        self.listener.as_ref()
    }

    /// Registers the listener told about every later growth, replacing any previous one.
    pub fn set_listener(&mut self, listener: Rc<dyn GrowthListener>) {
        self.listener = Some(listener);
    }

    /// Base address; stable for the memory's lifetime.
    pub const fn data_ptr(&self) -> *mut u8 {
        self.base.as_ptr()
    }

    /// The accessible bytes.
    pub const fn as_slice(&self) -> &[u8] {
        // SAFETY: the first `size_bytes` bytes from `base` are mapped readable and writable
        // (or the length is 0 and `base` is dangling but aligned and non-null), and `&self`
        // excludes Rust writers for the borrow's duration.
        unsafe { slice::from_raw_parts(self.base.as_ptr(), self.size_bytes()) }
    }

    /// The accessible bytes, mutably.
    pub const fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as in `as_slice`, and `&mut self` makes the borrow unique.
        unsafe { slice::from_raw_parts_mut(self.base.as_ptr(), self.size_bytes()) }
    }

    /// The `len` bytes at `offset`, or an out-of-bounds trap.
    pub fn read(&self, offset: usize, len: usize) -> Result<&[u8], Trap> {
        let end = checked_range(offset, len, self.size_bytes()).ok_or_else(oob)?;
        Ok(&self.as_slice()[offset..end])
    }

    /// Copies `src` to `offset`, or traps (writing nothing) if it does not fit.
    pub fn write(&mut self, offset: usize, src: &[u8]) -> Result<(), Trap> {
        let end = checked_range(offset, src.len(), self.size_bytes()).ok_or_else(oob)?;
        self.as_mut_slice()[offset..end].copy_from_slice(src);
        Ok(())
    }

    /// The little-endian `u32` at `offset`.
    pub fn read_u32(&self, offset: usize) -> Result<u32, Trap> {
        let bytes = self.read(offset, 4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Stores `val` little-endian at `offset`.
    pub fn write_u32(&mut self, offset: usize, val: u32) -> Result<(), Trap> {
        self.write(offset, &val.to_le_bytes())
    }

    /// Stores `val` little-endian at `offset`.
    pub fn write_u64(&mut self, offset: usize, val: u64) -> Result<(), Trap> {
        self.write(offset, &val.to_le_bytes())
    }

    /// `memory.grow`: adds `delta` zeroed pages, returning the previous page count, or `-1`
    /// (changing nothing) past the maximum or when the pages cannot be committed.
    pub fn grow(&mut self, delta: u32) -> i32 {
        let old = self.pages;
        if delta == 0 {
            return old as i32;
        }
        let limit = self.max_pages.unwrap_or(MAX_WASM_PAGES).min(MAX_WASM_PAGES);
        let Some(new) = old.checked_add(delta).filter(|&new| new <= limit) else {
            return -1;
        };
        let old_bytes = old as usize * WASM_PAGE_SIZE;
        let delta_bytes = delta as usize * WASM_PAGE_SIZE;
        if old_bytes + delta_bytes > self.reserve_bytes {
            return -1;
        }
        // SAFETY: `old_bytes + delta_bytes <= reserve_bytes`, so the range lies inside our
        // reservation, and `old_bytes` and `delta_bytes` are multiples of the 64 KiB page
        // size and therefore of the OS page size; the newly accessible pages were never
        // accessible before, so they read as zero and nothing else refers to them.
        let start = unsafe { self.base.add(old_bytes) };
        // SAFETY: as above.
        if unsafe { memory::commit(start, delta_bytes) }.is_err() {
            return -1;
        }
        self.pages = new;
        if let Some(listener) = &self.listener {
            listener.grown();
        }
        old as i32
    }

    /// `memory.fill`: stores `val` into `len` bytes at `dst`; traps (writing nothing) if the
    /// range is out of bounds.
    pub fn fill(&mut self, dst: u32, val: u8, len: u32) -> Result<(), Trap> {
        let (dst, len) = (dst as usize, len as usize);
        let end = checked_range(dst, len, self.size_bytes()).ok_or_else(oob)?;
        self.as_mut_slice()[dst..end].fill(val);
        Ok(())
    }

    /// `memory.copy`: copies `len` bytes from `src` to `dst` (the ranges may overlap); traps
    /// (writing nothing) if either range is out of bounds.
    pub fn copy(&mut self, dst: u32, src: u32, len: u32) -> Result<(), Trap> {
        let (dst, src, len) = (dst as usize, src as usize, len as usize);
        let size = self.size_bytes();
        if checked_range(dst, len, size).is_none() || checked_range(src, len, size).is_none() {
            return Err(oob());
        }
        let base = self.base.as_ptr();
        // SAFETY: both ranges lie within the accessible `size` bytes (checked above) and
        // `ptr::copy` permits overlap.
        unsafe {
            ptr::copy(base.add(src), base.add(dst), len);
        }
        Ok(())
    }

    /// `memory.init`: copies `segment[src_offset .. src_offset + len]` to `dst`; traps
    /// (writing nothing) if either range is out of bounds.
    pub fn init(&mut self, dst: u32, src_offset: u32, len: u32, segment: &[u8]) -> Result<(), Trap> {
        let (src, len) = (src_offset as usize, len as usize);
        let end = checked_range(src, len, segment.len()).ok_or_else(oob)?;
        self.write(dst as usize, &segment[src..end])
    }
}

impl Drop for LinearMemory {
    fn drop(&mut self) {
        if self.reserve_bytes != 0 {
            // SAFETY: `base .. base + reserve_bytes` is exactly the reservation `new` created,
            // and no reference into it outlives `self`.
            let _ = unsafe { memory::release(self.base, self.reserve_bytes) };
        }
    }
}

impl fmt::Debug for LinearMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinearMemory")
            .field("base", &self.base)
            .field("pages", &self.pages)
            .field("max_pages", &self.max_pages)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_memory_is_zeroed_and_sized() {
        let mem = LinearMemory::new(2, Some(4)).unwrap();
        assert_eq!(mem.size_pages(), 2);
        assert_eq!(mem.size_bytes(), 2 * WASM_PAGE_SIZE);
        assert_eq!(mem.max_pages(), Some(4));
        assert!(mem.as_slice().iter().all(|&b| b == 0));
    }

    #[test]
    fn read_write_and_bounds() {
        let mut mem = LinearMemory::new(1, None).unwrap();
        mem.write_u32(8, 0xDEAD_BEEF).unwrap();
        assert_eq!(mem.read_u32(8).unwrap(), 0xDEAD_BEEF);
        assert_eq!(mem.read(8, 4).unwrap(), &[0xEF, 0xBE, 0xAD, 0xDE]);
        mem.write_u64(16, 0x0102_0304_0506_0708).unwrap();
        assert_eq!(mem.read(16, 8).unwrap(), &[8, 7, 6, 5, 4, 3, 2, 1]);
        let last = WASM_PAGE_SIZE - 4;
        mem.write_u32(last, 7).unwrap();
        assert_eq!(mem.read_u32(last).unwrap(), 7);
        let err = mem.read_u32(last + 1).unwrap_err();
        assert_eq!(err.code, TrapCode::MemoryOutOfBounds);
        assert!(mem.write(WASM_PAGE_SIZE, &[1]).is_err());
        assert!(mem.read(usize::MAX, 2).is_err());
        assert_eq!(mem.read(WASM_PAGE_SIZE, 0).unwrap(), &[] as &[u8]);
    }

    #[test]
    fn grow_keeps_base_and_contents() {
        let mut mem = LinearMemory::new(1, Some(3)).unwrap();
        let base = mem.data_ptr();
        mem.write(100, b"hello").unwrap();
        assert_eq!(mem.grow(0), 1);
        assert_eq!(mem.grow(1), 1);
        assert_eq!(mem.size_pages(), 2);
        assert_eq!(mem.data_ptr(), base);
        assert_eq!(mem.read(100, 5).unwrap(), b"hello");
        assert_eq!(mem.read_u32(2 * WASM_PAGE_SIZE - 4).unwrap(), 0);
        assert_eq!(mem.grow(2), -1);
        assert_eq!(mem.size_pages(), 2);
        assert_eq!(mem.grow(1), 2);
        assert_eq!(mem.grow(1), -1);
        assert_eq!(mem.grow(u32::MAX), -1);
    }

    #[test]
    fn unbounded_memory_grows_to_the_hard_limit_only() {
        let mut mem = LinearMemory::new(0, None).unwrap();
        assert_eq!(mem.size_bytes(), 0);
        assert!(mem.read(0, 1).is_err());
        assert_eq!(mem.grow(MAX_WASM_PAGES + 1), -1);
        assert_eq!(mem.grow(1), 0);
        mem.write_u32(0, 5).unwrap();
        assert_eq!(mem.read_u32(0).unwrap(), 5);
    }

    #[test]
    fn zero_maximum_maps_nothing() {
        let mut mem = LinearMemory::new(0, Some(0)).unwrap();
        assert_eq!(mem.size_bytes(), 0);
        assert!(mem.as_slice().is_empty());
        assert_eq!(mem.grow(0), 0);
        assert_eq!(mem.grow(1), -1);
        assert!(mem.fill(0, 1, 0).is_ok());
        assert!(mem.fill(1, 1, 0).is_err());
    }

    #[test]
    fn invalid_limits_are_rejected() {
        assert!(LinearMemory::new(2, Some(1)).is_err());
        assert!(LinearMemory::new(0, Some(MAX_WASM_PAGES + 1)).is_err());
        assert!(LinearMemory::new(MAX_WASM_PAGES + 1, None).is_err());
    }

    #[test]
    fn fill_copy_init() {
        let mut mem = LinearMemory::new(1, Some(1)).unwrap();
        mem.fill(10, 0xAB, 4).unwrap();
        assert_eq!(mem.read(9, 6).unwrap(), &[0, 0xAB, 0xAB, 0xAB, 0xAB, 0]);
        assert!(mem.fill(WASM_PAGE_SIZE as u32 - 1, 1, 2).is_err());
        assert!(mem.fill(WASM_PAGE_SIZE as u32, 1, 0).is_ok());
        assert!(mem.fill(WASM_PAGE_SIZE as u32 + 1, 1, 0).is_err());

        mem.write(0, &[1, 2, 3, 4, 5, 6]).unwrap();
        // Forward overlap (dst > src).
        mem.copy(2, 0, 4).unwrap();
        assert_eq!(mem.read(0, 6).unwrap(), &[1, 2, 1, 2, 3, 4]);
        // Backward overlap (dst < src).
        mem.write(0, &[1, 2, 3, 4, 5, 6]).unwrap();
        mem.copy(0, 2, 4).unwrap();
        assert_eq!(mem.read(0, 6).unwrap(), &[3, 4, 5, 6, 5, 6]);
        assert!(mem.copy(0, WASM_PAGE_SIZE as u32 - 2, 4).is_err());
        assert!(mem.copy(WASM_PAGE_SIZE as u32 - 2, 0, 4).is_err());
        assert!(mem.copy(u32::MAX, 0, 2).is_err());

        let segment = [9, 8, 7, 6];
        mem.init(100, 1, 2, &segment).unwrap();
        assert_eq!(mem.read(100, 2).unwrap(), &[8, 7]);
        assert!(mem.init(100, 3, 2, &segment).is_err());
        assert!(mem.init(WASM_PAGE_SIZE as u32 - 1, 0, 2, &segment).is_err());
        assert!(mem.init(0, 4, 0, &segment).is_ok());
        assert!(mem.init(0, 5, 0, &segment).is_err());
        // A failed operation writes nothing.
        assert_eq!(mem.read(WASM_PAGE_SIZE - 1, 1).unwrap(), &[0]);
    }
}
