//! Scratch memory: Rust heap memory for short-lived bulk work (decoding a cached code unit)
//! kept apart from the malloc heap.
//!
//! Work that allocates many short-lived blocks while long-lived ones are allocated around it
//! leaves holes in the malloc heap once the short-lived blocks are freed: resident memory
//! that only later requests of fitting sizes reuse (after `import asyncio`, 1.2 MB of holes
//! left by the decoded code units of cached modules). Inside [`scratch`], the process's
//! global allocator ([`ScratchAlloc`]) takes the calling thread's allocations of at most
//! [`MAX_BLOCK`] bytes from a chunk of [`CHUNK`] bytes instead, by bumping a pointer. The
//! chunks lie in one address range reserved by the first scope; a chunk's pages are committed
//! when a scope takes it (on Windows; elsewhere the kernel does so on first touch). Each chunk
//! counts its live blocks: once the scope that filled it has moved on and its last block is
//! freed, its pages go back to the system and the next scope may take it. A block may outlive
//! its scope (it keeps its chunk resident) and may be freed by any thread. Outside a scope,
//! and for larger or over-aligned requests, every call goes to the system allocator unchanged.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::Cell;
use core::hint::cold_path;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::alloc::System;

use pal::memory;

/// Bytes of one chunk.
const CHUNK: usize = 1 << 20;
/// Chunks in the reserved range: one bit each in [`FREE`].
const CHUNKS: usize = 64;
/// The largest block a chunk serves; larger ones go to the system allocator.
const MAX_BLOCK: usize = 64 << 10;
/// The largest alignment a chunk serves.
const MAX_ALIGN: usize = 4096;
/// Added to a chunk's count once the scope that filled it has moved on.
const RETIRED: usize = 1 << (usize::BITS - 1);

/// Start of the reserved range; null until the first scope reserves it (or when reserving
/// failed, which leaves every allocation to the system allocator).
static BASE: AtomicPtr<u8> = AtomicPtr::new(ptr::null_mut());
/// Per chunk: its live blocks, plus [`RETIRED`] once no scope fills it any more.
static LIVE: [AtomicUsize; CHUNKS] = [const { AtomicUsize::new(0) }; CHUNKS];
/// One bit per chunk, set while the chunk is free (its pages zero and not resident; on
/// Windows, decommitted).
static FREE: AtomicU64 = AtomicU64::new(u64::MAX);

/// The calling thread's scope depth and the chunk its scopes fill.
struct Bump {
    /// Nested [`scratch`] scopes running on this thread.
    depth: Cell<u32>,
    /// The chunk being filled, or [`CHUNKS`] for none.
    chunk: Cell<usize>,
    /// The chunk's first unused byte.
    next: Cell<*mut u8>,
    /// The end of the chunk.
    end: Cell<*mut u8>,
}

thread_local! {
    static BUMP: Bump = const {
        Bump {
            depth: Cell::new(0),
            chunk: Cell::new(CHUNKS),
            next: Cell::new(ptr::null_mut()),
            end: Cell::new(ptr::null_mut()),
        }
    };
}

impl Bump {
    /// A block for `layout` from this thread's chunk, taking a free chunk when it is full;
    /// `None` outside a scope or when no chunk is free.
    fn alloc(&self, layout: Layout) -> Option<*mut u8> {
        if self.depth.get() == 0 {
            return None;
        }
        loop {
            let next = self.next.get();
            let room = self.end.get().addr() - next.addr();
            let pad = next.align_offset(layout.align());
            if self.chunk.get() < CHUNKS && pad <= room && layout.size() <= room - pad {
                let block = next.wrapping_add(pad);
                self.next.set(block.wrapping_add(layout.size()));
                LIVE[self.chunk.get()].fetch_add(1, Ordering::Relaxed);
                return Some(block);
            }
            self.retire();
            let base = BASE.load(Ordering::Relaxed);
            if base.is_null() {
                cold_path();
                return None;
            }
            let chunk = claim()?;
            let start = base.wrapping_add(chunk * CHUNK);
            self.chunk.set(chunk);
            self.next.set(start);
            self.end.set(start.wrapping_add(CHUNK));
        }
    }

    /// Stops filling the current chunk: it goes back to the system once its blocks are freed.
    fn retire(&self) {
        let chunk = self.chunk.replace(CHUNKS);
        if chunk < CHUNKS && LIVE[chunk].fetch_add(RETIRED, Ordering::AcqRel) == 0 {
            release(chunk);
        }
    }
}

/// Takes a free chunk, committing its pages on Windows (which does not commit on first touch);
/// a chunk that cannot be committed stays free and `None` is returned.
fn claim() -> Option<usize> {
    let mut free = FREE.load(Ordering::Relaxed);
    while free != 0 {
        let chunk = free.trailing_zeros() as usize;
        match FREE.compare_exchange_weak(
            free,
            free & !(1 << chunk),
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                #[cfg(windows)]
                if !commit(chunk) {
                    // Over the commit limit: leave the work to the system allocator, which
                    // reports the shortage the usual way. The chunk is still decommitted.
                    FREE.fetch_or(1 << chunk, Ordering::Release);
                    return None;
                }
                return Some(chunk);
            }
            Err(now) => free = now,
        }
    }
    None
}

/// Commits the pages of a claimed chunk read-write; they read as zero.
#[cfg(windows)]
fn commit(chunk: usize) -> bool {
    // SAFETY: the chunk lies inside the reserved range, and committing never moves it.
    unsafe { memory::commit(chunk_start(chunk), CHUNK) }.is_ok()
}

/// The first byte of `chunk`, once the range is reserved.
fn chunk_start(chunk: usize) -> NonNull<u8> {
    let start = BASE.load(Ordering::Relaxed).wrapping_add(chunk * CHUNK);
    // SAFETY: chunks are only claimed after the range was reserved, and it never moves, so
    // `start` lies inside it.
    unsafe { NonNull::new_unchecked(start) }
}

/// Gives the pages of a retired chunk without live blocks back to the system and frees it.
/// A chunk whose pages cannot be dropped stays taken: [`ScratchAlloc::alloc_zeroed`] relies
/// on free chunks reading as zero.
fn release(chunk: usize) {
    let start = chunk_start(chunk);
    // The pages stay read-write: no scope commits a chunk again.
    #[cfg(unix)]
    // SAFETY: the chunk lies inside the reserved range and no live block is in it.
    let dropped = unsafe { memory::advise_unused(start, CHUNK) }.is_ok();
    // Decommitted pages read as zero when the chunk is committed again.
    #[cfg(windows)]
    // SAFETY: as above; decommitting keeps the reservation.
    let dropped = unsafe { memory::discard(start, CHUNK) }.is_ok();
    if dropped {
        LIVE[chunk].store(0, Ordering::Relaxed);
        FREE.fetch_or(1 << chunk, Ordering::Release);
    }
}

/// The chunk holding `block`, if it is a scratch block.
fn chunk_of(block: *mut u8) -> Option<usize> {
    let base = BASE.load(Ordering::Relaxed);
    let offset = block.addr().wrapping_sub(base.addr());
    (!base.is_null() && offset < CHUNK * CHUNKS).then_some(offset / CHUNK)
}

/// Frees a scratch block of `chunk`.
fn free_block(chunk: usize) {
    if LIVE[chunk].fetch_sub(1, Ordering::AcqRel) == RETIRED + 1 {
        release(chunk);
    }
}

/// Reserves the chunks' address range (pages are committed on first touch).
#[cfg(unix)]
fn reserve() {
    let size = CHUNK * CHUNKS;
    if let Ok(start) = memory::allocate_lazy_read_write(size) {
        publish(start, size);
    }
}

/// Reserves the chunks' address range, inaccessible until [`claim`] commits a chunk.
#[cfg(windows)]
fn reserve() {
    let size = CHUNK * CHUNKS;
    if let Ok(start) = memory::allocate(size, memory::Access::Reserved) {
        publish(start, size);
    }
}

/// Makes a fresh reservation of `size` bytes the chunks' range, or releases it when another
/// thread reserved first.
fn publish(start: NonNull<u8>, size: usize) {
    if BASE
        .compare_exchange(
            ptr::null_mut(),
            start.as_ptr(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        )
        .is_err()
    {
        // SAFETY: another thread reserved first; this reservation was never handed out, and
        // `start` is its base.
        let _ = unsafe { memory::release(start, size) };
    }
}

/// Fixes glibc's mmap threshold at its initial 128 KiB, once per process.
///
/// By default glibc raises the threshold to the size of each mapped block freed (up to
/// 32 MiB), so after the first 16 MiB temporary (a pickle output buffer, a file's
/// contents) is freed, the next ones come from the brk heap, which keeps their pages after
/// they are freed unless they lie at its top: `IoPerf`'s `serial` micro peaked at 185 MB
/// instead of 169 MB, `bytes_slice` at 146 MB instead of 112 MB, and `import asyncio` at
/// 31.4 MB instead of 30.5 MB. Mapped blocks go back to the system when freed.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn fix_mmap_threshold() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: `mallopt` only changes allocator parameters.
        unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10) };
    });
}

/// Fixes glibc's mmap threshold (nothing to do with other allocators).
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub const fn fix_mmap_threshold() {}

/// Runs `work` with the calling thread's allocations of at most [`MAX_BLOCK`] bytes taken
/// from scratch chunks (see the module documentation). Scopes nest; leaving the outermost
/// one retires the thread's chunk.
pub fn scratch<R>(work: impl FnOnce() -> R) -> R {
    /// Leaves the scope, also when `work` unwinds.
    struct Scope;

    impl Drop for Scope {
        fn drop(&mut self) {
            BUMP.with(|bump| {
                let depth = bump.depth.get() - 1;
                bump.depth.set(depth);
                if depth == 0 {
                    bump.retire();
                }
            });
        }
    }

    if BASE.load(Ordering::Acquire).is_null() {
        reserve();
    }
    BUMP.with(|bump| bump.depth.set(bump.depth.get() + 1));
    let _scope = Scope;
    work()
}

/// The process's global allocator: the system allocator, except for the small allocations
/// made inside [`scratch`] scopes.
pub struct ScratchAlloc;

// SAFETY: scratch blocks are disjoint ranges of a reserved mapping, each handed out once
// and aligned as asked; every other call is forwarded to the system allocator, and a block
// goes back to whichever allocator produced it (`chunk_of` tells them apart).
unsafe impl GlobalAlloc for ScratchAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() <= MAX_BLOCK
            && layout.align() <= MAX_ALIGN
            && let Some(block) = BUMP.with(|bump| bump.alloc(layout))
        {
            return block;
        }
        // SAFETY: forwarded with the caller's guarantees.
        unsafe { System.alloc(layout) }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if layout.size() <= MAX_BLOCK
            && layout.align() <= MAX_ALIGN
            && let Some(block) = BUMP.with(|bump| bump.alloc(layout))
        {
            // A chunk is zero when taken (fresh, or its pages dropped by `release`) and
            // its bytes are handed out once, so the block is still zero. Only Linux's
            // `MADV_DONTNEED` and Windows' decommit promise that for dropped pages (macOS
            // may keep their bytes).
            #[cfg(not(any(target_os = "linux", windows)))]
            // SAFETY: `block` is a fresh allocation of `layout.size()` bytes.
            unsafe {
                block.write_bytes(0, layout.size());
            }
            return block;
        }
        // SAFETY: forwarded with the caller's guarantees.
        unsafe { System.alloc_zeroed(layout) }
    }

    #[inline]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if let Some(chunk) = chunk_of(block) {
            free_block(chunk);
        } else {
            // SAFETY: not a scratch block, so the system allocator produced it.
            unsafe { System.dealloc(block, layout) };
        }
    }

    #[inline]
    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if chunk_of(block).is_none() {
            // SAFETY: not a scratch block, so the system allocator produced it.
            return unsafe { System.realloc(block, layout, new_size) };
        }
        // SAFETY: the caller guarantees that `new_size`, rounded up to `layout.align()`,
        // does not overflow `isize`.
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: `new_size` is nonzero (caller contract).
        let moved = unsafe { self.alloc(new_layout) };
        if !moved.is_null() {
            // SAFETY: both blocks are valid for the bytes copied and do not overlap.
            unsafe {
                ptr::copy_nonoverlapping(block, moved, layout.size().min(new_size));
                self.dealloc(block, layout);
            }
        }
        moved
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::{chunk_of, scratch};

    #[test]
    fn small_blocks_of_a_scope_are_scratch_blocks_and_others_are_not() {
        let outside = [1u8; 100];
        let (inside, big) = scratch(|| (vec![2u8; 100], vec![3u8; 1 << 20]));
        assert!(chunk_of(outside.as_ptr().cast_mut()).is_none());
        assert!(chunk_of(inside.as_ptr().cast_mut()).is_some());
        assert!(
            chunk_of(big.as_ptr().cast_mut()).is_none(),
            "too big for a chunk"
        );
        assert_eq!(inside, [2; 100], "outlives its scope");
        assert_eq!(big.len(), 1 << 20);
    }

    #[test]
    fn a_growing_scratch_vector_keeps_its_contents_into_the_system_allocator() {
        let grown = scratch(|| {
            let mut items = Vec::new();
            for index in 0..100_000u32 {
                items.push(index);
            }
            items
        });
        assert!(
            chunk_of(grown.as_ptr().cast_mut().cast()).is_none(),
            "outgrew a chunk"
        );
        assert!(grown.iter().copied().eq(0..100_000));
        let zeroed = scratch(|| vec![0u64; 512]);
        assert!(zeroed.iter().all(|&word| word == 0));
    }

    #[test]
    fn scratch_blocks_may_be_freed_by_another_thread_and_nested_scopes_share_a_chunk() {
        let blocks: Vec<Box<[u8]>> = scratch(|| {
            (0..=u8::MAX)
                .map(|index| scratch(|| vec![index; 300].into_boxed_slice()))
                .collect()
        });
        assert!(
            blocks
                .iter()
                .all(|block| chunk_of(block.as_ptr().cast_mut()).is_some())
        );
        thread::spawn(move || {
            for (index, block) in (0..=u8::MAX).zip(&blocks) {
                assert!(block.iter().all(|&byte| byte == index));
            }
            drop(blocks);
        })
        .join()
        .expect("freeing thread");
        let again = scratch(|| vec![7u8; 300]);
        assert_eq!(again, [7; 300]);
    }
}
