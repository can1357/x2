//! The arena side of heap images (ADR 0213): copying the used prefix of every active medium
//! arena chunk and Green Tea `16 KiB` sub-span with its bitmaps, and installing such a copy
//! into a fresh heap at the same chunk and sub-span indices.

use core::ptr::{self, NonNull};
use std::borrow::Cow;

use super::{
    ALLOCATED, ARENA_SIZE, Arena, Arenas, Bits, FROZEN, OLD, REGISTERED, RELEASE, Space,
    tag_gt_chunk, untag_gt_chunk,
};
use crate::error::HeapError;
use crate::image::{
    ArenaChunkImage, ChunkImage, GtChunkImage, ImageRefusal, SpanImage, U32Words, U64Words,
};
use crate::size_class::SizeClass;
use crate::span::{
    ALL_SPANS_MASK, FLAG_HAS_OLD, FLAG_HAS_RELEASE, GtChunk, SPAN_SIZE, SPAN_WORDS, SPANS_PER_CHUNK,
};

impl Arenas {
    /// Every non-empty medium arena and Green Tea chunk as image records, in ascending chunk
    /// order, without their word classification: the used prefix of each chunk or sub-span
    /// with free slots zeroed, and its allocation and release bitmaps. Every allocated object
    /// must be old and none frozen.
    pub(crate) fn image_chunks(&self) -> Result<Vec<ArenaChunkImage<'static>>, ImageRefusal> {
        let mut chunks = Vec::new();
        for (chunk_idx, &entry) in self.table.iter().enumerate() {
            if entry.is_null() {
                continue;
            }
            if let Some(gt_ptr) = untag_gt_chunk(entry) {
                // SAFETY: tagged non-null entries are live `Box<GtChunk>` descriptors owned by
                // `self.table`.
                let gt = unsafe { &*gt_ptr };
                let mut spans = Vec::new();
                for sub in Bits(u64::from(gt.active)) {
                    let span = &gt.spans[sub];
                    let words = span.word_count();
                    let alloc_row = &gt.alloc[sub][..words];
                    let old_row = &gt.old[sub][..words];
                    let Some(last) = (0..words)
                        .rev()
                        .find(|&word| alloc_row[word] != 0)
                        .map(|word| word * 64 + 63 - alloc_row[word].leading_zeros() as usize)
                    else {
                        continue;
                    };
                    for word in 0..words {
                        if alloc_row[word] & !old_row[word] != 0 {
                            return Err(ImageRefusal::new(
                                "a young object",
                                span.base().addr().get(),
                            ));
                        }
                    }
                    if let Some(frozen) = gt.frozen.as_deref()
                        && frozen[sub][..words].iter().any(|&word| word != 0)
                    {
                        return Err(ImageRefusal::new(
                            "gc.freeze() froze objects",
                            span.base().addr().get(),
                        ));
                    }
                    let slots = last + 1;
                    let size = span.slot_size();
                    let mut bytes = vec![0; slots * size];
                    for slot in 0..slots {
                        if alloc_row[slot / 64] & (1_u64 << (slot % 64)) != 0 {
                            // SAFETY: `slot` is below `span.slot_count()`; its bytes are
                            // inside the committed chunk and copied while no mutator runs.
                            unsafe {
                                ptr::copy_nonoverlapping(
                                    span.slot(slot).cast::<u8>().as_ptr(),
                                    bytes.as_mut_ptr().add(slot * size),
                                    size,
                                );
                            }
                        }
                    }
                    let release = match gt.release.as_deref() {
                        Some(rel) if rel[sub][..words].iter().any(|&w| w != 0) => {
                            U64Words::from_slice(&rel[sub][..words])
                        }
                        _ => U64Words::default(),
                    };
                    spans.push(SpanImage {
                        sub: sub as u8,
                        class: span.class().index() as u8,
                        space: span.space() as u8,
                        slots: slots as u32,
                        allocated: U64Words::from_slice(alloc_row),
                        release,
                        bytes: Cow::Owned(bytes),
                        heap_words: U32Words::default(),
                        static_words: U32Words::default(),
                    });
                }
                if !spans.is_empty() {
                    chunks.push(ArenaChunkImage::Gt(GtChunkImage {
                        chunk: chunk_idx as u32,
                        spans,
                    }));
                }
            } else {
                // SAFETY: untagged non-null entries are live `Box<Arena>` descriptors owned by
                // `self.table`.
                let arena = unsafe { &*entry };
                let words = arena.word_count();
                let Some(last) = (0..words)
                    .rev()
                    .find(|&word| arena.at(ALLOCATED, word) != 0)
                    .map(|word| {
                        word * 64 + 63 - arena.at(ALLOCATED, word).leading_zeros() as usize
                    })
                else {
                    continue;
                };
                for word in 0..words {
                    if arena.at(ALLOCATED, word) & !arena.at(OLD, word) != 0 {
                        return Err(ImageRefusal::new(
                            "a young object",
                            arena.base.addr().get(),
                        ));
                    }
                    if arena.at(FROZEN, word) != 0 {
                        return Err(ImageRefusal::new(
                            "gc.freeze() froze objects",
                            arena.base.addr().get(),
                        ));
                    }
                }
                let slots = last + 1;
                let size = arena.class.bytes();
                let mut bytes = vec![0; slots * size];
                for slot in 0..slots {
                    if arena.is_allocated(slot) {
                        // SAFETY: `slot` is below the arena's slot count; its bytes are inside
                        // the committed chunk and are copied while no mutator runs.
                        unsafe {
                            ptr::copy_nonoverlapping(
                                arena.slot(slot).cast::<u8>().as_ptr(),
                                bytes.as_mut_ptr().add(slot * size),
                                size,
                            );
                        }
                    }
                }
                let release_slice = arena.bitmap(RELEASE);
                let release = if release_slice.iter().any(|&w| w != 0) {
                    U64Words::from_slice(release_slice)
                } else {
                    U64Words::default()
                };
                chunks.push(ArenaChunkImage::Medium(ChunkImage {
                    chunk: arena.chunk as u32,
                    class: arena.class.index() as u8,
                    space: arena.space as u8,
                    slots: slots as u32,
                    allocated: U64Words::from_slice(arena.bitmap(ALLOCATED)),
                    release,
                    bytes: Cow::Owned(bytes),
                    heap_words: U32Words::default(),
                    static_words: U32Words::default(),
                }));
            }
        }
        Ok(chunks)
    }

    /// Commits `[committed_end, max_chunk + 1)` in one step before installing a sequence of
    /// image chunks, avoiding one commit system call per chunk.
    pub(crate) fn precommit_image(&mut self, max_chunk: usize) -> Result<(), HeapError> {
        if max_chunk >= self.chunk_capacity {
            return Err(HeapError::Image);
        }
        if max_chunk >= self.committed_end {
            let start = self.committed_end;
            self.map_through(max_chunk + 1)?;
            self.region
                .commit(start * ARENA_SIZE, (max_chunk + 1 - start) * ARENA_SIZE)?;
            self.committed_end = max_chunk + 1;
        }
        Ok(())
    }

    /// Claims chunk `chunk` inside the reservation, committing or clearing it as needed so it
    /// is writable and zeroed past the prefix the caller will overwrite.
    fn claim_image_chunk(&mut self, chunk: usize) -> Result<NonNull<u8>, HeapError> {
        if chunk >= self.chunk_capacity {
            return Err(HeapError::Image);
        }
        if chunk < self.table.len() {
            if !self.table[chunk].is_null() {
                return Err(HeapError::Image);
            }
            if let Some(index) = self.free_chunks.iter().position(|&free| free == chunk) {
                self.free_chunks.swap_remove(index);
                self.region.commit(chunk * ARENA_SIZE, ARENA_SIZE)?;
            } else if let Some(index) = self.spare_chunks.iter().position(|&spare| spare == chunk) {
                self.spare_chunks.swap_remove(index);
                self.clear_chunk(chunk);
            } else if let Some(index) = self.cached_chunks.iter().position(|arena| arena.chunk == chunk) {
                drop(self.cached_chunks.swap_remove(index));
                self.clear_chunk(chunk);
            } else if let Some(index) = self.cached_gt_chunks.iter().position(|gt| gt.chunk_index() == chunk) {
                drop(self.cached_gt_chunks.swap_remove(index));
                self.clear_chunk(chunk);
            } else {
                return Err(HeapError::Image);
            }
        } else {
            if chunk >= self.committed_end {
                let start = self.committed_end;
                self.map_through(chunk + 1)?;
                self.region
                    .commit(start * ARENA_SIZE, (chunk + 1 - start) * ARENA_SIZE)?;
                self.committed_end = chunk + 1;
            }
            while self.table.len() < chunk {
                let gap = self.table.len();
                self.table.push(ptr::null_mut());
                self.spare_chunks.push(gap);
            }
            self.table.push(ptr::null_mut());
        }
        // SAFETY: `chunk < chunk_capacity`, inside the reservation, committed above.
        Ok(unsafe { self.region.base().add(chunk * ARENA_SIZE) })
    }

    /// Installs a medium arena chunk from `image`, all objects old; returns its first byte.
    pub(crate) fn install_medium_chunk(&mut self, image: &ChunkImage<'_>) -> Result<NonNull<u8>, HeapError> {
        let chunk = image.chunk as usize;
        let class = SizeClass::from_index(usize::from(image.class));
        let space = Space::from_u8(image.space).ok_or(HeapError::Image)?;
        let base = self.claim_image_chunk(chunk)?;
        // SAFETY: the decoder bounded the copied prefix by the chunk's slots; the chunk is
        // committed, writable and holds no object yet.
        unsafe {
            ptr::copy_nonoverlapping(image.bytes.as_ptr(), base.as_ptr(), image.bytes.len());
        }
        let mut arena = Box::new(Arena::new(base, chunk, class, space));
        let mut count = 0;
        let has_release = !image.release.is_empty();
        for word in 0..arena.word_count() {
            let allocated = image.allocated.get(word);
            let release = if has_release { image.release.get(word) & allocated } else { 0 };
            *arena.at_mut(ALLOCATED, word) = allocated;
            *arena.at_mut(OLD, word) = allocated;
            *arena.at_mut(RELEASE, word) = release;
            *arena.at_mut(REGISTERED, word) = 0;
            count += allocated.count_ones() as usize;
        }
        let free = arena.slot_count - count;
        let raw = Box::into_raw(arena);
        self.table[chunk] = raw;
        self.open += 1;
        if free > 0 {
            self.list(raw, free);
        }
        Ok(base)
    }

    /// Installs a Green Tea chunk and its active `16 KiB` sub-spans from `image`, all objects
    /// old; returns the chunk's first byte.
    pub(crate) fn install_gt_chunk(&mut self, image: &GtChunkImage<'_>) -> Result<NonNull<u8>, HeapError> {
        let chunk = image.chunk as usize;
        let base = self.claim_image_chunk(chunk)?;
        let mut gt_box = GtChunk::new(base, chunk);
        let mut to_list: Vec<(NonNull<crate::span::GtSpan>, usize)> = Vec::new();
        for span_img in &image.spans {
            let sub = usize::from(span_img.sub);
            let class = SizeClass::from_index(usize::from(span_img.class));
            let space = Space::from_u8(span_img.space).ok_or(HeapError::Image)?;
            let span_ptr = gt_box.open_span(sub, class, space);
            // SAFETY: `sub < SPANS_PER_CHUNK`, inside the committed chunk; the decoder bounded
            // `span_img.bytes` by the span's slots.
            unsafe {
                let span_base = base.add(sub * SPAN_SIZE);
                ptr::copy_nonoverlapping(
                    span_img.bytes.as_ptr(),
                    span_base.as_ptr(),
                    span_img.bytes.len(),
                );
            }
            let words = gt_box.spans[sub].word_count();
            let mut count = 0;
            let mut any_release = false;
            let has_release = !span_img.release.is_empty();
            for word in 0..words {
                let allocated = span_img.allocated.get(word);
                gt_box.alloc[sub][word] = allocated;
                gt_box.old[sub][word] = allocated;
                count += allocated.count_ones() as usize;
                if has_release {
                    let rel = span_img.release.get(word) & allocated;
                    if rel != 0 {
                        let rel_map = gt_box
                            .release
                            .get_or_insert_with(|| Box::new([[0; SPAN_WORDS]; SPANS_PER_CHUNK]));
                        rel_map[sub][word] = rel;
                        any_release = true;
                    }
                }
            }
            let sub_bit = 1_u32 << sub;
            if count != 0 {
                gt_box.old_mask |= sub_bit;
                *gt_box.spans[sub].flags.get_mut() |= FLAG_HAS_OLD;
            }
            if any_release {
                gt_box.release_mask |= sub_bit;
                *gt_box.spans[sub].flags.get_mut() |= FLAG_HAS_RELEASE;
            }
            let free = gt_box.spans[sub].slot_count() - count;
            if free > 0 {
                to_list.push((span_ptr, free));
            }
        }
        let partial = gt_box.active != ALL_SPANS_MASK;
        let raw = Box::into_raw(gt_box);
        self.table[chunk] = tag_gt_chunk(raw);
        self.open += 1;
        if partial {
            self.gt_partial.push(chunk);
        }
        for (span_ptr, free) in to_list {
            self.list_gt(span_ptr, free);
        }
        Ok(base)
    }

    /// Zeroes a committed chunk that held a dropped heap's bytes.
    fn clear_chunk(&self, chunk: usize) {
        // SAFETY: the chunk is committed, inside the reservation, and holds no object.
        unsafe {
            self.region
                .base()
                .add(chunk * ARENA_SIZE)
                .as_ptr()
                .write_bytes(0, ARENA_SIZE);
        }
    }
}
