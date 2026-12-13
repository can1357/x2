//! Capturing a heap into a [`HeapImage`] and rebuilding a heap from one (ADR 0213).

use core::ops::Range;
use core::ptr::{self, NonNull};
use std::borrow::Cow;

use abi::{GcHeader, ObjKind, Value};

use super::{Heap, HeapConfig};
use crate::arena::ARENA_SIZE;
use crate::error::HeapError;
use crate::image::{
    ArenaChunkImage, HeapImage, ImageClassifier, ImageRefusal, LargeImage, Relocation, U32Words,
};
use crate::size_class::SizeClass;
use crate::span::SPAN_SIZE;

/// Where a classification writes the word indices it finds.
struct Words<'a> {
    heap: &'a mut U32Words<'static>,
    statics: &'a mut U32Words<'static>,
    /// The classifier's static offsets of the object at hand (scratch).
    declared: &'a mut Vec<u32>,
    /// The classifier's opaque ranges of the object at hand (scratch).
    opaque: &'a mut Vec<Range<usize>>,
}

impl Heap {
    /// The operations registered for `kind`, if any (a heap image records them, ADR 0213).
    pub fn kind_ops(&self, kind: abi::ObjKind) -> Option<crate::KindOps> {
        self.kinds.get(kind).copied()
    }

    /// Whether `kind` was opted into parallel worker-thread scanning (recorded by heap images).
    pub const fn is_kind_parallel_safe(&self, kind: abi::ObjKind) -> bool {
        self.kinds.is_parallel_safe(kind)
    }

    /// Copies every allocated object into a [`HeapImage`], with the positions of the words
    /// that hold heap addresses and of those `classifier` declares to point into the
    /// executable.
    ///
    /// Run it right after a full collection ([`Self::collect`]), with no allocation since:
    /// every object must be old. A word that is neither data nor a declared static pointer
    /// but points into the executable, a boxed heap value that does not name an object, and a
    /// raw word pointing into free heap memory refuse the capture, as do objects the
    /// classifier does not admit, a collection in progress, pending finalizers and frozen
    /// objects. The heap itself is not changed, except that allocation grants are retired.
    ///
    /// # Errors
    /// The first refusal.
    pub fn capture_image(
        &mut self,
        classifier: &dyn ImageClassifier,
    ) -> Result<HeapImage<'static>, ImageRefusal> {
        if self.marking || self.collecting {
            return Err(ImageRefusal::new("a collection is in progress", 0));
        }
        if self.finalizers.queued().next().is_some() {
            return Err(ImageRefusal::new("objects await finalization", 0));
        }
        if self.frozen_objects != 0 {
            return Err(ImageRefusal::new("gc.freeze() froze objects", 0));
        }
        self.reset_cursors();
        let executable = classifier.executable();
        let span = self.arenas.span();
        let mut image = HeapImage {
            arena_base: span.start,
            arena_bytes: span.len(),
            ..HeapImage::default()
        };
        let mut declared = Vec::new();
        let mut opaque = Vec::new();
        let mut chunks = self.arenas.image_chunks()?;
        for chunk in &mut chunks {
            match chunk {
                ArenaChunkImage::Medium(chunk) => {
                    let size = SizeClass::from_index(usize::from(chunk.class)).bytes();
                    let base = span.start + chunk.chunk as usize * ARENA_SIZE;
                    for slot in 0..chunk.slots as usize {
                        if !chunk.allocated.bit(slot) {
                            continue;
                        }
                        let address = base + slot * size;
                        let object = NonNull::new(ptr::with_exposed_provenance_mut::<GcHeader>(address))
                            .expect("arena objects are not null");
                        let start = slot * size;
                        let mut words = Words {
                            heap: &mut chunk.heap_words,
                            statics: &mut chunk.static_words,
                            declared: &mut declared,
                            opaque: &mut opaque,
                        };
                        self.classify(
                            object,
                            &mut chunk.bytes.to_mut()[start..start + size],
                            (start / 8) as u32,
                            classifier,
                            &executable,
                            &mut words,
                        )?;
                        if self.arenas.is_registered(address) == Some(true) {
                            image.finalizers.push(address);
                        }
                        image.objects += 1;
                        image.bytes += size;
                    }
                }
                ArenaChunkImage::Gt(gt_chunk) => {
                    let chunk_base = span.start + gt_chunk.chunk as usize * ARENA_SIZE;
                    for sub_span in &mut gt_chunk.spans {
                        let size = SizeClass::from_index(usize::from(sub_span.class)).bytes();
                        let base = chunk_base + usize::from(sub_span.sub) * SPAN_SIZE;
                        for slot in 0..sub_span.slots as usize {
                            if !sub_span.allocated.bit(slot) {
                                continue;
                            }
                            let address = base + slot * size;
                            let object = NonNull::new(ptr::with_exposed_provenance_mut::<GcHeader>(address))
                                .expect("span objects are not null");
                            let start = slot * size;
                            let mut words = Words {
                                heap: &mut sub_span.heap_words,
                                statics: &mut sub_span.static_words,
                                declared: &mut declared,
                                opaque: &mut opaque,
                            };
                            self.classify(
                                object,
                                &mut sub_span.bytes.to_mut()[start..start + size],
                                (start / 8) as u32,
                                classifier,
                                &executable,
                                &mut words,
                            )?;
                            if self.arenas.is_registered(address) == Some(true) {
                                image.finalizers.push(address);
                            }
                            image.objects += 1;
                            image.bytes += size;
                        }
                    }
                }
            }
        }
        image.chunks = chunks;
        for entry in self.large.image_entries() {
            let address = entry.object.addr().get();
            if !entry.old {
                return Err(ImageRefusal::new("a young object", address));
            }
            if entry.frozen {
                return Err(ImageRefusal::new("gc.freeze() froze objects", address));
            }
            let mut bytes = vec![0; entry.size];
            // SAFETY: the object's slot is mapped and `size` bytes long; no mutator runs.
            unsafe {
                ptr::copy_nonoverlapping(
                    entry.object.cast::<u8>().as_ptr(),
                    bytes.as_mut_ptr(),
                    entry.size,
                );
            }
            let mut large = LargeImage {
                address,
                size: entry.size,
                leaf: entry.leaf,
                bytes: Cow::Owned(Vec::new()),
                heap_words: U32Words::default(),
                static_words: U32Words::default(),
            };
            let mut words = Words {
                heap: &mut large.heap_words,
                statics: &mut large.static_words,
                declared: &mut declared,
                opaque: &mut opaque,
            };
            self.classify(entry.object, &mut bytes, 0, classifier, &executable, &mut words)?;
            large.bytes = Cow::Owned(bytes);
            if self.large.is_registered(address) == Some(true) {
                image.finalizers.push(address);
            }
            image.objects += 1;
            image.bytes += entry.used;
            image.large.push(large);
        }
        Ok(image)
    }

    /// Classifies the words of `object`, whose copy is `copy` (its slot), starting at word
    /// `first` of the region `words` indexes; zeroes the copy past the object's size.
    fn classify(
        &self,
        object: NonNull<GcHeader>,
        copy: &mut [u8],
        first: u32,
        classifier: &dyn ImageClassifier,
        executable: &Range<usize>,
        words: &mut Words<'_>,
    ) -> Result<(), ImageRefusal> {
        let address = object.addr().get();
        // SAFETY: an allocated object's header is initialised.
        let kind = unsafe { object.as_ref() }.kind();
        let Some(ops) = self.kinds.get(kind) else {
            return Err(ImageRefusal::new(
                format!("an object of unregistered kind {kind:?}"),
                address,
            ));
        };
        classifier
            .admit(object)
            .map_err(|reason| ImageRefusal::new(reason, address))?;
        // A buffer's size is its header only (its owner knows what it holds): it keeps its whole
        // slot. Every other object keeps its content size.
        let size = if kind == ObjKind::Buffer {
            copy.len()
        } else {
            // SAFETY: the object is allocated and of the kind `size` was registered for.
            unsafe { (ops.size)(object) }
        };
        if size > copy.len() {
            return Err(ImageRefusal::new("an object larger than its slot", address));
        }
        copy[size..].fill(0);
        let scrubbed = classifier.scrub(object).unwrap_or(0..0);
        if let Some(bytes) = copy.get_mut(scrubbed.start..scrubbed.end.min(size)) {
            bytes.fill(0);
        }
        classifier.canonicalize(object, &mut copy[..size]);
        words.declared.clear();
        classifier.statics(object, words.declared);
        words.opaque.clear();
        classifier.opaque(object, words.opaque);
        let mut offset = 0;
        while offset + 8 <= size {
            // The second header word holds the collector flags, kind, layout and `aux`.
            if offset == 8
                || scrubbed.contains(&offset)
                || words.opaque.iter().any(|range| range.contains(&offset))
            {
                offset += 8;
                continue;
            }
            let word = u64::from_le_bytes(copy[offset..offset + 8].try_into().expect("eight bytes"));
            let index = first + (offset / 8) as u32;
            if words.declared.contains(&(offset as u32)) {
                if word != 0 {
                    if !executable.contains(&(word as usize)) {
                        return Err(ImageRefusal::new(
                            format!("the static word at offset {offset} points outside the executable"),
                            address,
                        ));
                    }
                    words.statics.push(index);
                }
            } else if word != 0 && self.heap_word(word) {
                words.heap.push(index);
            } else if kind != ObjKind::Buffer && executable.contains(&(word as usize)) {
                // A buffer holds values and plain data (list items, dict and set tables,
                // string builders); its bytes past what its owner uses are stale, so a word
                // there that looks like an address in the executable is data.
                return Err(ImageRefusal::new(
                    format!("an undeclared pointer into the executable ({word:#x}) at offset {offset} of a {kind:?} object"),
                    address,
                ));
            }
            offset += 8;
        }
        Ok(())
    }

    /// Whether `word` holds a heap reference: a boxed value naming an allocated object, or a
    /// raw address inside one. Any other word is data, which the image copies unchanged:
    /// packed fields (a type's instance layout, flag words) can look like boxed values, and a
    /// word that names no object start references nothing the image must move.
    fn heap_word(&self, word: u64) -> bool {
        if word >= Value::HEAP_MIN {
            let address = (word & Value::PAYLOAD_MASK) as usize;
            return self
                .object_containing(address)
                .is_some_and(|object| object.addr().get() == address);
        }
        let address = word as usize;
        (self.arenas.span().contains(&address) || self.large.span().contains(&address))
            && self.object_containing(address).is_some()
    }

    /// Creates a heap holding the objects of `image`, all old, with every heap reference
    /// moved to their new addresses and every pointer into the executable moved by `slide`
    /// (the executable's address now minus its address when the image was captured,
    /// wrapping). Arena and Green Tea chunks keep their indices in the new reservation, so
    /// arena objects move by one distance; large objects are placed one by one. Returns the
    /// heap and the [`Relocation`] the embedder applies to the references it keeps outside the
    /// heap.
    ///
    /// The kinds are not registered: register them before the heap allocates or collects.
    ///
    /// # Errors
    /// Memory errors, and [`HeapError::Image`] for an image that does not fit (a chunk the
    /// reservation cannot hold, a reference to no captured object).
    pub fn restore_image(
        config: HeapConfig,
        image: &HeapImage<'_>,
        slide: usize,
    ) -> Result<(Self, Relocation), HeapError> {
        // The captured arena base, when free, keeps every arena object where it was: then
        // only the large objects and the executable's slide move words.
        crate::mapping::prefer_next(image.arena_base);
        let mut heap = Self::new(config)?;
        let span = heap.arenas.span();
        let arena = image.arena_base
            ..image
                .arena_base
                .checked_add(image.arena_bytes)
                .ok_or(HeapError::Image)?;
        let mut relocation = Relocation::new(arena, span.start, slide);
        if let Some(last) = image.chunks.last() {
            heap.arenas.precommit_image(last.chunk() as usize)?;
        }
        let mut placed: Vec<(NonNull<u8>, &U32Words<'_>, &U32Words<'_>)> =
            Vec::with_capacity(image.chunks.len() * 4 + image.large.len());
        for chunk in &image.chunks {
            match chunk {
                ArenaChunkImage::Medium(chunk) => {
                    let base = heap.arenas.install_medium_chunk(chunk)?;
                    placed.push((base, &chunk.heap_words, &chunk.static_words));
                }
                ArenaChunkImage::Gt(gt_chunk) => {
                    let chunk_base = heap.arenas.install_gt_chunk(gt_chunk)?;
                    for sub_span in &gt_chunk.spans {
                        // SAFETY: `sub < SPANS_PER_CHUNK`, inside the installed chunk.
                        let span_base = unsafe { chunk_base.add(usize::from(sub_span.sub) * SPAN_SIZE) };
                        placed.push((span_base, &sub_span.heap_words, &sub_span.static_words));
                    }
                }
            }
        }
        for large in &image.large {
            let (base, _) = heap.large.restore_object(large.size, large.leaf)?;
            // SAFETY: the new object's slot holds `size` bytes; the decoder checked the copy's
            // length.
            unsafe { ptr::copy_nonoverlapping(large.bytes.as_ptr(), base.as_ptr(), large.size) };
            relocation.add_large(large.address, large.address + large.size, base.addr().get());
            placed.push((base, &large.heap_words, &large.static_words));
        }
        let moved = !relocation.is_identity();
        for (base, heap_words, static_words) in placed {
            if moved {
                for word in heap_words.iter() {
                    // SAFETY: the decoder (or the capture) bounds every index by the copied
                    // bytes, which now lie at `base`; objects and their words are 8-byte aligned.
                    let at = unsafe { base.as_ptr().add(word as usize * 8).cast::<u64>() };
                    // SAFETY: as above.
                    let moved = relocation.word(unsafe { at.read() }).ok_or(HeapError::Image)?;
                    // SAFETY: as above.
                    unsafe { at.write(moved) };
                }
            }
            if slide != 0 {
                for word in static_words.iter() {
                    // SAFETY: as above.
                    unsafe {
                        let at = base.as_ptr().add(word as usize * 8).cast::<u64>();
                        at.write(at.read().wrapping_add(slide as u64));
                    }
                }
            }
        }
        for &object in &image.finalizers {
            let address = relocation.address(object).ok_or(HeapError::Image)?;
            let object = heap.object_containing(address).ok_or(HeapError::Image)?;
            if object.addr().get() != address {
                return Err(HeapError::Image);
            }
            heap.register_finalizer(object);
        }
        heap.stats.objects_allocated += image.objects as u64;
        heap.stats.bytes_allocated += image.bytes as u64;
        heap.stats.live_objects += image.objects;
        heap.stats.live_bytes += image.bytes;
        heap.note_committed();
        heap.refresh_limits();
        Ok((heap, relocation))
    }
}
