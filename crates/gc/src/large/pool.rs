//! Medium large objects: those of at most [`POOL_LIMIT`] mapped bytes share 2 MiB chunks
//! instead of getting a mapping each, placed on whole pages by a per-chunk page bitmap.
//!
//! A program that keeps replacing medium objects (a list growing past the small classes, a
//! file read in chunks, a pickle load) then reuses resident pages: no `mmap`/`munmap` per
//! object and no fresh-page faults. Freed pages stay resident for the next objects, within the
//! budget of `LargeObjects::trim_cache`: beyond it, the highest chunks give theirs back first,
//! and an empty chunk is unmapped.

use core::ops::Range;
use core::ptr::NonNull;

use crate::error::HeapError;
use crate::mapping::{Access, Mapping, page_size};

/// Mapped bytes up to which a large object lives in a pool chunk: an eighth of a chunk, so a
/// chunk never strands much space and growing lists keep moving until they are big enough
/// for a mapping of their own to pay.
pub const POOL_LIMIT: usize = 256 << 10;

/// Bytes of one pool chunk.
pub const CHUNK: usize = 2 << 20;

/// Bitmap words per chunk: one bit per page, pages of at least 4 KiB.
const WORDS: usize = CHUNK / 4096 / 64;

/// One bit per page of a chunk.
type Bits = [u64; WORDS];

/// One chunk: a mapping with the state of each page.
struct Chunk {
    mapping: Mapping,
    /// Pages holding objects.
    used: Bits,
    /// Free pages just after a growing object (a buffer) that it may grow into: placements
    /// avoid them while the chunk has other room, and take them before a new chunk is mapped.
    reserved: Bits,
    /// Pages an object touched since the chunk was mapped or the page committed again: they
    /// may hold nonzero bytes. Every used page is dirty.
    dirty: Bits,
    /// Pages decommitted (outside Linux), inaccessible until committed again.
    decommitted: Bits,
}

/// The chunks of medium large objects.
#[derive(Default)]
pub struct Pool {
    /// Every chunk, in address order.
    chunks: Vec<Chunk>,
    /// Bytes of the dirty pages no object uses: resident memory kept for reuse.
    idle: usize,
}

impl Pool {
    /// Places an object of `pages` pages and reserves the free pages after it up to
    /// `preferred` pages in all (at least `pages`), so that it can grow in place: its first
    /// byte and how many of its leading bytes may be nonzero, or `None` when no chunk has room.
    ///
    /// The first run, in address order, of pages neither used nor reserved that holds
    /// `preferred` pages wins, else the first that holds `pages`, else the first run of unused
    /// pages that holds them (cutting another object's reservation short).
    pub fn alloc(
        &mut self,
        pages: usize,
        preferred: usize,
    ) -> Result<Option<(NonNull<u8>, usize)>, HeapError> {
        let limit = pages_per_chunk();
        let mut fallback = None;
        for (index, chunk) in self.chunks.iter().enumerate() {
            let taken = taken(chunk);
            match find_run(&taken, limit, pages, preferred) {
                Some((start, true)) => return self.claim(index, start, pages, preferred).map(Some),
                Some((start, false)) if fallback.is_none() => fallback = Some((index, start)),
                _ => {}
            }
        }
        if fallback.is_none() {
            fallback = self.chunks.iter().enumerate().find_map(|(index, chunk)| {
                find_run(&chunk.used, limit, pages, pages).map(|(start, _)| (index, start))
            });
        }
        match fallback {
            Some((index, start)) => self.claim(index, start, pages, preferred).map(Some),
            None => Ok(None),
        }
    }

    /// Maps a fresh, empty chunk and returns its addresses.
    pub fn add_chunk(&mut self) -> Result<Range<usize>, HeapError> {
        let mapping = Mapping::map_low(CHUNK, 1, Access::ReadWrite)?;
        // A huge page would make every page of it resident at the first touch, the zero
        // pages of never-written objects and reservations included.
        #[cfg(target_os = "linux")]
        // SAFETY: the chunk owns the fresh mapping.
        unsafe {
            pal::memory::avoid_huge_pages(mapping.base(), CHUNK);
        }
        let addr = mapping.addr();
        let index = self
            .chunks
            .partition_point(|chunk| chunk.mapping.addr() < addr);
        self.chunks.insert(
            index,
            Chunk {
                mapping,
                used: [0; WORDS],
                reserved: [0; WORDS],
                dirty: [0; WORDS],
                decommitted: [0; WORDS],
            },
        );
        Ok(addr..addr + CHUNK)
    }

    /// Marks `pages` pages at `start` of chunk `index` used, committing any it gave back, and
    /// reserves the free pages after them up to `preferred` pages in all: the first byte and
    /// how many leading bytes may be nonzero.
    fn claim(
        &mut self,
        index: usize,
        start: usize,
        pages: usize,
        preferred: usize,
    ) -> Result<(NonNull<u8>, usize), HeapError> {
        let page = page_size();
        let chunk = &mut self.chunks[index];
        let end = start + pages;
        commit_given_back(chunk, start, end)?;
        let dirty = last_set(&chunk.dirty, start, end).map_or(0, |last| (last + 1 - start) * page);
        self.idle -= count(&chunk.dirty, start, end) * page;
        set(&mut chunk.used, start, end);
        clear(&mut chunk.reserved, start, end);
        set(&mut chunk.dirty, start, end);
        let limit = pages_per_chunk();
        let room = next_set(&taken(chunk), end, limit).unwrap_or(limit);
        set(
            &mut chunk.reserved,
            end,
            room.min(start + preferred).max(end),
        );
        // SAFETY: the run lies inside the chunk's mapping.
        let base = unsafe { chunk.mapping.base().add(start * page) };
        Ok((base, dirty))
    }

    /// Grows the object at `addr` from `from` to `to` used bytes (whole pages) in place when
    /// the pages after it are unused (reserved by it or free) and never given back; true when
    /// it did (or `to` fits).
    pub fn grow(&mut self, addr: usize, from: usize, to: usize) -> bool {
        if to <= from {
            return true;
        }
        let page = page_size();
        let index = self.chunk_of(addr);
        let chunk = &mut self.chunks[index];
        let first = (addr - chunk.mapping.addr()) / page;
        let (start, end) = (first + from / page, first + to / page);
        if end > pages_per_chunk()
            || count(&chunk.used, start, end) != 0
            || count(&chunk.decommitted, start, end) != 0
        {
            return false;
        }
        self.idle -= count(&chunk.dirty, start, end) * page;
        set(&mut chunk.used, start, end);
        clear(&mut chunk.reserved, start, end);
        set(&mut chunk.dirty, start, end);
        true
    }

    /// Frees the `used` bytes (whole pages) of the object at `addr` and what remains of its
    /// reservation (the reserved pages right after it); its pages stay resident for reuse.
    pub fn free(&mut self, addr: usize, used: usize) {
        let page = page_size();
        let index = self.chunk_of(addr);
        let chunk = &mut self.chunks[index];
        let start = (addr - chunk.mapping.addr()) / page;
        let end = start + used / page;
        clear(&mut chunk.used, start, end);
        let limit = pages_per_chunk();
        let reserved = next_clear(&chunk.reserved, end, limit);
        clear(&mut chunk.reserved, end, reserved);
        self.idle += used;
    }

    /// Bytes of resident pages no object uses.
    pub const fn idle_bytes(&self) -> usize {
        self.idle
    }

    /// Gives back idle pages, the highest chunks' first (placement reuses the lowest), until at
    /// most `keep` bytes of them remain; a chunk found empty is unmapped.
    pub fn shed_to(&mut self, keep: usize) {
        let page = page_size();
        let limit = pages_per_chunk();
        for index in (0..self.chunks.len()).rev() {
            if self.idle <= keep {
                break;
            }
            let chunk = &mut self.chunks[index];
            if chunk.used.iter().all(|&word| word == 0) {
                self.idle -= count(&chunk.dirty, 0, limit) * page;
                self.chunks.remove(index);
                continue;
            }
            let mut idle = [0; WORDS];
            for (word, bits) in idle.iter_mut().enumerate() {
                *bits = chunk.dirty[word] & !chunk.used[word];
            }
            let mut start = 0;
            while let Some(first) = next_set(&idle, start, limit) {
                let end = next_clear(&idle, first, limit);
                let (offset, len) = (first * page, (end - first) * page);
                // Linux drops the pages and keeps them accessible, reading as zero: no VMA
                // split now, no commit at reuse.
                #[cfg(target_os = "linux")]
                // SAFETY: the idle run lies inside the chunk's mapping; nothing refers to it.
                let dropped =
                    unsafe { pal::memory::advise_unused(chunk.mapping.base().add(offset), len) }
                        .is_ok();
                #[cfg(not(target_os = "linux"))]
                let dropped = false;
                if !dropped {
                    chunk.mapping.decommit(offset, len);
                    set(&mut chunk.decommitted, first, end);
                }
                clear(&mut chunk.dirty, first, end);
                self.idle -= (end - first) * page;
                start = end;
            }
        }
    }

    /// Gives every idle page back and unmaps every empty chunk (`gc.collect()`).
    pub fn release(&mut self) {
        self.shed_to(0);
        self.chunks
            .retain(|chunk| chunk.used.iter().any(|&word| word != 0));
    }

    /// Index of the chunk holding `addr`.
    fn chunk_of(&self, addr: usize) -> usize {
        let index = self
            .chunks
            .partition_point(|chunk| chunk.mapping.addr() <= addr)
            - 1;
        debug_assert!(addr - self.chunks[index].mapping.addr() < CHUNK);
        index
    }
}

/// The pages of `chunk` used or reserved.
fn taken(chunk: &Chunk) -> Bits {
    let mut taken = chunk.used;
    for (word, reserved) in taken.iter_mut().zip(chunk.reserved) {
        *word |= reserved;
    }
    taken
}

/// Commits the given-back pages among `start..end` of `chunk` again.
fn commit_given_back(chunk: &mut Chunk, start: usize, end: usize) -> Result<(), HeapError> {
    let Some(first) = next_set(&chunk.decommitted, start, end).filter(|&p| p < end) else {
        return Ok(());
    };
    let last = last_set(&chunk.decommitted, first, end).expect("a given-back page");
    let page = page_size();
    chunk
        .mapping
        .commit(first * page, (last + 1 - first) * page)?;
    clear(&mut chunk.decommitted, first, last + 1);
    Ok(())
}

/// Pages per chunk.
#[cfg_attr(
    any(target_arch = "x86", target_arch = "x86_64"),
    expect(
        clippy::missing_const_for_fn,
        reason = "the page size is known only at run time outside x86"
    )
)]
fn pages_per_chunk() -> usize {
    CHUNK / page_size()
}

/// The first free run of at least `preferred` pages among the first `limit` pages, with true,
/// or else the first of at least `pages`, with false.
fn find_run(used: &Bits, limit: usize, pages: usize, preferred: usize) -> Option<(usize, bool)> {
    let mut fallback = None;
    let mut page = 0;
    while page < limit {
        let start = next_clear(used, page, limit);
        if start >= limit {
            break;
        }
        let end = next_set(used, start, limit).unwrap_or(limit).min(limit);
        if end - start >= preferred {
            return Some((start, true));
        }
        if end - start >= pages && fallback.is_none() {
            fallback = Some(start);
        }
        page = end;
    }
    fallback.map(|start| (start, false))
}

/// The first set bit at or after `from`, if any before the end of the bitmap.
const fn next_set(bits: &Bits, from: usize, limit: usize) -> Option<usize> {
    if from >= limit {
        return None;
    }
    let mut word = from / 64;
    let mut current = bits[word] & (!0 << (from % 64));
    loop {
        if current != 0 {
            return Some(word * 64 + current.trailing_zeros() as usize);
        }
        word += 1;
        if word * 64 >= limit {
            return None;
        }
        current = bits[word];
    }
}

/// The first clear bit at or after `from`, or `limit` when none is before it.
fn next_clear(bits: &Bits, from: usize, limit: usize) -> usize {
    if from >= limit {
        return limit;
    }
    let mut word = from / 64;
    let mut current = !bits[word] & (!0 << (from % 64));
    loop {
        if current != 0 {
            return (word * 64 + current.trailing_zeros() as usize).min(limit);
        }
        word += 1;
        if word * 64 >= limit {
            return limit;
        }
        current = !bits[word];
    }
}

/// Each word of the bit range `start..end` with the mask of its bits in the range.
fn masks(start: usize, end: usize) -> impl DoubleEndedIterator<Item = (usize, u64)> {
    (start / 64..end.div_ceil(64)).map(move |word| {
        let low = start.max(word * 64) - word * 64;
        let high = end.min(word * 64 + 64) - word * 64;
        let ones = if high - low == 64 {
            !0
        } else {
            (1 << (high - low)) - 1
        };
        (word, ones << low)
    })
}

/// Sets the bits `start..end`.
fn set(bits: &mut Bits, start: usize, end: usize) {
    for (word, mask) in masks(start, end) {
        bits[word] |= mask;
    }
}

/// Clears the bits `start..end`.
fn clear(bits: &mut Bits, start: usize, end: usize) {
    for (word, mask) in masks(start, end) {
        bits[word] &= !mask;
    }
}

/// Number of set bits among `start..end`.
fn count(bits: &Bits, start: usize, end: usize) -> usize {
    masks(start, end)
        .map(|(word, mask)| (bits[word] & mask).count_ones() as usize)
        .sum()
}

/// The last set bit among `start..end`, if any.
fn last_set(bits: &Bits, start: usize, end: usize) -> Option<usize> {
    masks(start, end).rev().find_map(|(word, mask)| {
        let set = bits[word] & mask;
        (set != 0).then(|| word * 64 + 63 - set.leading_zeros() as usize)
    })
}
