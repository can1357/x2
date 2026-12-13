//! Green Tea `8 KiB` small-object spans with compact per-chunk side bitmaps, lazy cold
//! bitmaps, `noscan` leaf spans, and a FIFO span queue ready for both serial and parallel STW
//! marking.
//!
//! Architecture:
//! - Small objects (`<= 512` bytes, classes `0..20`) live in full `8 KiB` spans carved from
//!   `256 KiB` reservation chunks (`32` spans per chunk).
//! - Each `256 KiB` Green Tea chunk owns one compact side [`GtChunk`] (`~9 KiB`) holding all
//!   32 spans' descriptors and hot bitmaps (`seen`, `scanned`, `old`, `alloc`). Cold bitmaps
//!   (`release`, `registered`, `frozen`) are allocated lazily only for chunks that actually
//!   use them, saving ~40% side memory.
//! - Chunk-level `u32` summary masks (`active`, `young_mask`, `old_mask`, `seen_mask`,
//!   `release_mask`, `listed_mask`) allow minor sweeps to reclaim completely dead nursery
//!   chunks in one shot without per-span list churn.
//! - [`Space::Noscan`] spans hold immutable, exact-builtin, fieldless leaves (e.g. exact inline
//!   `str` and `bytes`). In major collections, marking an already-old `noscan` object sets
//!   `seen | scanned` in [`GtChunk`] and returns immediately — never enqueuing the span and
//!   never loading the object's cache line.

use alloc::collections::VecDeque;
use core::hint::cold_path;
use core::ops::Range;
use core::ptr::{self, NonNull};
use core::slice;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

use abi::{GcFlags, GcHeader};

use crate::arena::{
    ARENA_SIZE, BANDS, Bits, Census, Cursor, Cursors, Mark, POISON, Release, Scope, Space,
    fresh_leaf, run_mask, untouched, written_at,
};
use crate::size_class::{GT_MAGIC_SHIFT, GT_SLOT_MAGIC, SizeClass};

extern crate alloc;

/// `log2(SPAN_SIZE)` (`14` = `16 KiB`, matching Apple Silicon's hardware page size and fitting
/// comfortably inside L1d cache while halving refill and sweep frequency vs `8 KiB`).
pub const SPAN_SHIFT: u32 = 14;

/// Size of one Green Tea small-object span (`16 KiB`).
pub const SPAN_SIZE: usize = 1 << SPAN_SHIFT;

/// Number of `16 KiB` Green Tea spans per `256 KiB` reservation chunk (`16`).
pub const SPANS_PER_CHUNK: usize = ARENA_SIZE / SPAN_SIZE;

/// Bitmask covering every sub-span slot `0..SPANS_PER_CHUNK` in a [`GtChunk`].
pub const ALL_SPANS_MASK: u32 = ((1_u64 << SPANS_PER_CHUNK) - 1) as u32;

/// Maximum `u64` bitmap words per `16 KiB` span (`16384 / 16 = 1024 = 16 * 64`).
pub const SPAN_WORDS: usize = 16;

/// Sentinel `avail_idx` indicating the span is not currently on a free-slot list.
const UNLISTED: u32 = u32::MAX;

/// Span holds (or may hold) young objects and must be visited by minor collections.
pub const FLAG_YOUNG: u8 = 1 << 0;
/// Span is currently enqueued on a Green Tea span queue.
pub const FLAG_QUEUED: u8 = 1 << 1;
/// More than one object was discovered in this span while queued (disable representative fast path).
pub const FLAG_HIT: u8 = 1 << 2;
/// At least one slot in this span has `seen` set during the current collection.
pub const FLAG_HAS_SEEN: u8 = 1 << 3;
/// At least one slot in this span is old (`old` bitmap may be non-zero).
pub const FLAG_HAS_OLD: u8 = 1 << 4;
/// At least one slot in this span may need a `ReleaseFn` call when freed.
pub const FLAG_HAS_RELEASE: u8 = 1 << 5;
/// Span belongs to [`Space::Noscan`] (immutable exact-builtin leaves with no fields).
pub const FLAG_NOSCAN: u8 = 1 << 6;

/// Type alias for a lazily allocated cold per-chunk bitmap (`2 KiB`).
type ColdBitmap = [[u64; SPAN_WORDS]; SPANS_PER_CHUNK];

/// Result of Green Tea edge discovery in a [`GtSpan`] during serial major marking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SpanMark {
    /// Already seen; nothing to do.
    AlreadySeen,
    /// Already-old `noscan` leaf: marked black (`seen | scanned`) with zero object access.
    NoscanOld,
    /// Fresh young `noscan` leaf: marked black (`seen | scanned`); caller promotes header flags.
    NoscanYoung,
    /// Newly seen in an already-queued (or currently hot) scannable span.
    MarkedOnly,
    /// Newly seen and the span transitioned from unqueued to queued.
    EnqueueSpan,
}

/// Result of direct single-pass DFS marking in a [`GtSpan`] during minor/rescue walks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirectMark {
    /// Already old or already seen.
    Skip,
    /// Fresh young `noscan` leaf promoted immediately (only needs `OLD | WATCH` header write).
    NoscanPromoted,
    /// Newly marked slot (`aged` is true if arena leaf aging kept it young).
    Fresh { aged: bool },
}

/// Result of atomic parallel edge discovery in a [`GtSpan`] during parallel STW major marking.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ParallelMark {
    /// Already seen by another thread or earlier edge.
    AlreadySeen,
    /// Already-old `noscan` leaf: claimed black with zero object access.
    NoscanOld,
    /// Young `noscan` leaf: claimed black; defer `OLD | WATCH` header update until join.
    NoscanYoung,
    /// Newly seen in an already-queued scannable span.
    MarkedOnly,
    /// Newly seen and this thread won the `FLAG_QUEUED` transition: enqueue `GtSpan`.
    EnqueueSpan(NonNull<GtSpan>),
}

/// Compact 32-byte metadata descriptor for one `8 KiB` span inside a [`GtChunk`].
#[repr(C)]
pub struct GtSpan {
    /// `ceil(2**40 / slot_size)` for division-free [`Self::slot_of`].
    slot_magic: u64,
    /// Owning [`GtChunk`] (stable address inside `Box<GtChunk>`).
    chunk_ptr: *mut GtChunk,
    /// Index in its `gt_available` free-slot list, or [`UNLISTED`].
    avail_idx: u32,
    /// Whole slots that fit in [`SPAN_SIZE`].
    slot_count: u16,
    /// First gray slot discovered when this span was enqueued (Green Tea representative).
    representative: u16,
    /// Slot byte size (`class.bytes()`, `16..=512`).
    slot_size: u16,
    /// Free slots recorded when listed on `gt_available`.
    listed_free: u16,
    /// Bitflags (`FLAG_*`). Atomic for lock-free parallel marking.
    pub(crate) flags: AtomicU8,
    /// `SizeClass` index (`0..20`).
    class: u8,
    /// `Space` discriminant.
    space: u8,
    /// Active bitmap words (`1..=8`).
    words: u8,
}

const _: () = {
    assert!(size_of::<GtSpan>() == 32);
    assert!(SPAN_SIZE / 16 == SPAN_WORDS * 64);
};

/// Compact side descriptor for one `256 KiB` Green Tea chunk (`32 × 8 KiB` spans).
///
/// Hot fields (`spans`, `seen`, `scanned`, `old`, `alloc`) occupy `~9 KiB`; cold bitmaps
/// (`release`, `registered`, `frozen`) are allocated lazily only when needed.
#[repr(C, align(64))]
pub struct GtChunk {
    /// First byte of this `256 KiB` chunk inside the reservation.
    base: NonNull<u8>,
    /// Index of this `256 KiB` chunk in `Arenas::table`.
    chunk: u32,
    /// Bitmask of active `8 KiB` sub-spans (`0..32`).
    pub(crate) active: u32,
    /// Bitmask of sub-spans that may hold young objects.
    pub(crate) young_mask: u32,
    /// Bitmask of sub-spans that hold at least one old object.
    pub(crate) old_mask: u32,
    /// Bitmask of sub-spans that received at least one `seen` mark in this collection.
    pub(crate) seen_mask: AtomicU32,
    /// Bitmask of sub-spans that may hold objects needing a `ReleaseFn`.
    pub(crate) release_mask: u32,
    /// Bitmask of sub-spans currently listed on `Arenas::gt_available`.
    pub(crate) listed_mask: u32,
    /// Whether this chunk is currently on `Arenas::young_gt_chunks`.
    pub(crate) in_young_list: bool,
    /// Per-span 32-byte descriptors (`1 KiB`).
    pub(crate) spans: [GtSpan; SPANS_PER_CHUNK],
    /// Green Tea gray + black bits (`2 KiB`; atomic for parallel STW major marking).
    pub(crate) seen: [[AtomicU64; SPAN_WORDS]; SPANS_PER_CHUNK],
    /// Green Tea black bits (`2 KiB`; atomic for parallel STW major marking).
    pub(crate) scanned: [[AtomicU64; SPAN_WORDS]; SPANS_PER_CHUNK],
    /// Generational `old` bits (`2 KiB`).
    pub(crate) old: [[u64; SPAN_WORDS]; SPANS_PER_CHUNK],
    /// Allocation bits (`2 KiB`; stable addresses for JIT sparse `Cursor::alloc_word`).
    pub(crate) alloc: [[u64; SPAN_WORDS]; SPANS_PER_CHUNK],
    /// Lazy release bits (allocated only if a span in this chunk allocates `Release::Needed`).
    pub(crate) release: Option<Box<ColdBitmap>>,
    /// Lazy finalizer registration bits.
    pub(crate) registered: Option<Box<ColdBitmap>>,
    /// Lazy frozen root bits.
    pub(crate) frozen: Option<Box<ColdBitmap>>,
}

// SAFETY: `GtChunk` is only accessed concurrently during stop-the-world parallel marking or
// parallel release-free full sweeps, where workers perform atomic `seen`/`scanned`/`flags`
// updates or disjoint per-chunk sweeps.
unsafe impl Sync for GtChunk {}
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "base and spans[*].chunk_ptr are pinned heap/reservation pointers owned by Arenas"
)]
// SAFETY: owned exclusively by `Arenas`; `GtSpan::chunk_ptr` is a self-pointer into `Box<GtChunk>`.
unsafe impl Send for GtChunk {}

impl GtChunk {
    /// Allocates a zeroed [`GtChunk`] descriptor for `chunk` starting at `base` directly on
    /// the heap via `alloc_zeroed` (avoiding a ~9 KiB stack frame and `memmove`).
    pub fn new(base: NonNull<u8>, chunk: usize) -> Box<Self> {
        let layout = alloc::alloc::Layout::new::<Self>();
        // SAFETY: `GtChunk` is non-zero-sized; all zeroed bitmaps/masks/flags are valid, and
        // non-zero fields (`base`, `chunk`, `spans[*].chunk_ptr`, `spans[*].avail_idx`, and the
        // `Option<Box<_>>` headers) are explicitly initialized below before constructing `Box`.
        let raw = unsafe { alloc::alloc::alloc_zeroed(layout) }.cast::<Self>();
        if raw.is_null() {
            alloc::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `raw` is a uniquely owned, zeroed allocation matching `Layout::new::<Self>()`.
        unsafe {
            ptr::addr_of_mut!((*raw).base).write(base);
            ptr::addr_of_mut!((*raw).chunk).write(chunk as u32);
            ptr::addr_of_mut!((*raw).release).write(None);
            ptr::addr_of_mut!((*raw).registered).write(None);
            ptr::addr_of_mut!((*raw).frozen).write(None);
            let spans = ptr::addr_of_mut!((*raw).spans).cast::<GtSpan>();
            for i in 0..SPANS_PER_CHUNK {
                let sp = spans.add(i);
                ptr::addr_of_mut!((*sp).chunk_ptr).write(raw);
                ptr::addr_of_mut!((*sp).avail_idx).write(UNLISTED);
            }
            Box::from_raw(raw)
        }
    }

    /// Reinitializes a recycled [`GtChunk`] for `(base, chunk)` without re-allocating.
    pub fn reset(&mut self, base: NonNull<u8>, chunk: usize) {
        self.base = base;
        self.chunk = chunk as u32;
        self.active = 0;
        self.young_mask = 0;
        self.old_mask = 0;
        *self.seen_mask.get_mut() = 0;
        self.release_mask = 0;
        self.listed_mask = 0;
        self.in_young_list = false;
    }

    /// Chunk index in `Arenas::table`.
    #[inline(always)]
    pub const fn chunk_index(&self) -> usize {
        self.chunk as usize
    }

    /// Heap bytes owned by this chunk descriptor (including any lazily allocated cold bitmaps).
    pub fn side_bytes(&self) -> usize {
        let cold = (usize::from(self.release.is_some())
            + usize::from(self.registered.is_some())
            + usize::from(self.frozen.is_some()))
            * size_of::<ColdBitmap>();
        size_of::<Self>() + cold
    }

    /// Opens sub-span `sub` (`0..32`) for `(class, space)` and returns its [`GtSpan`] pointer.
    pub fn open_span(&mut self, sub: usize, class: SizeClass, space: Space) -> NonNull<GtSpan> {
        debug_assert!(sub < SPANS_PER_CHUNK);
        debug_assert!(class.is_green_tea());
        debug_assert_eq!(self.active & (1_u32 << sub), 0);
        let slot_size = class.bytes();
        let slot_count = SPAN_SIZE / slot_size;
        let words = slot_count.div_ceil(64);
        let chunk_ptr = ptr::from_mut(self);
        let bit = 1_u32 << sub;
        self.active |= bit;
        self.young_mask &= !bit;
        self.old_mask &= !bit;
        *self.seen_mask.get_mut() &= !bit;
        self.release_mask &= !bit;
        self.listed_mask &= !bit;
        let flags = if space == Space::Noscan {
            FLAG_NOSCAN
        } else {
            0
        };
        let span = &mut self.spans[sub];
        span.slot_magic = GT_SLOT_MAGIC[class.index()];
        span.chunk_ptr = chunk_ptr;
        span.avail_idx = UNLISTED;
        span.slot_count = slot_count as u16;
        span.representative = 0;
        span.slot_size = slot_size as u16;
        span.listed_free = 0;
        *span.flags.get_mut() = flags;
        span.class = class.index() as u8;
        span.space = space as u8;
        span.words = words as u8;
        self.alloc[sub][..words].fill(0);
        #[cfg(debug_assertions)]
        for w in 0..words {
            debug_assert_eq!(*self.seen[sub][w].get_mut(), 0);
            debug_assert_eq!(*self.scanned[sub][w].get_mut(), 0);
            debug_assert_eq!(self.old[sub][w], 0);
            if let Some(rel) = self.release.as_deref() {
                debug_assert_eq!(rel[sub][w], 0);
            }
            if let Some(reg) = self.registered.as_deref() {
                debug_assert_eq!(reg[sub][w], 0);
            }
            if let Some(frz) = self.frozen.as_deref() {
                debug_assert_eq!(frz[sub][w], 0);
            }
        }
        // SAFETY: `&mut self.spans[sub]` is non-null inside `Box<GtChunk>`.
        unsafe { NonNull::new_unchecked(ptr::from_mut(&mut self.spans[sub])) }
    }

    /// Pointer to active sub-span `sub`.
    #[inline(always)]
    pub const fn span_ptr(&mut self, sub: usize) -> NonNull<GtSpan> {
        // SAFETY: `sub < SPANS_PER_CHUNK`.
        unsafe { NonNull::new_unchecked(ptr::from_mut(&mut self.spans[sub])) }
    }

    /// Whole-chunk dead nursery sweep fast path: returns `Some(Census)` if every active span in
    /// this chunk is young, unmarked, unlisted, old-free, and release-free.
    #[inline]
    pub fn try_sweep_dead_nursery_chunk(&mut self) -> Option<Census> {
        if self.active == 0
            || self.young_mask != self.active
            || (self.old_mask
                | *self.seen_mask.get_mut()
                | self.release_mask
                | self.listed_mask)
                != 0
            || self.frozen.is_some()
        {
            return None;
        }
        let mut freed_objects = 0;
        let mut freed_bytes = 0;
        for sub in Bits(u64::from(self.active)) {
            let span = &self.spans[sub];
            let words = span.word_count();
            let count: usize = self.alloc[sub][..words]
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum();
            freed_objects += count;
            freed_bytes += count * span.slot_size();
        }
        self.active = 0;
        self.young_mask = 0;
        self.in_young_list = false;
        Some(Census {
            freed_objects,
            freed_bytes,
            ..Census::default()
        })
    }

    /// Parallel-safe full sweep of this chunk when `release_mask == 0`, `!poison`, and no
    /// allocation observer is active. Updates bitmaps and span flags in place; returns the
    /// chunk's `Census` and bitmask of spans that became completely empty (to be closed serially).
    pub fn sweep_full_release_free(&mut self) -> (Census, u32) {
        debug_assert_eq!(self.release_mask, 0);
        let mut census = Census::default();
        let mut empty_mask = 0_u32;
        let mut next_old_mask = 0_u32;
        for sub in Bits(u64::from(self.active)) {
            let span = &mut self.spans[sub];
            let words = span.word_count();
            let slot_size = span.slot_size();
            let mut kept = 0;
            let mut freed = 0;
            let mut freed_old = 0;
            let mut promoted = 0;
            for word in 0..words {
                let allocated = self.alloc[sub][word];
                let marks = *self.seen[sub][word].get_mut();
                let old = self.old[sub][word];
                debug_assert_eq!(
                    self.frozen.as_deref().map_or(0, |f| f[sub][word]) & !marks,
                    0,
                    "a frozen object was not kept"
                );
                let dead = allocated & !marks;
                kept += marks.count_ones() as usize;
                freed += dead.count_ones() as usize;
                promoted += (marks & !old).count_ones() as usize;
                freed_old += (dead & old).count_ones() as usize;
                self.alloc[sub][word] = marks;
                self.old[sub][word] = marks;
                if let Some(reg) = self.registered.as_deref_mut() {
                    reg[sub][word] &= marks;
                }
                *self.seen[sub][word].get_mut() = 0;
                *self.scanned[sub][word].get_mut() = 0;
            }
            span.set_avail_index(None);
            span.set_listed_free(span.slot_count() - kept);
            let f = span.flags.get_mut();
            *f &= !(FLAG_YOUNG | FLAG_QUEUED | FLAG_HIT | FLAG_HAS_SEEN | FLAG_HAS_OLD);
            if kept != 0 {
                *f |= FLAG_HAS_OLD;
                next_old_mask |= 1_u32 << sub;
            } else {
                empty_mask |= 1_u32 << sub;
            }
            census.objects += kept;
            census.bytes += kept * slot_size;
            census.freed_objects += freed;
            census.freed_bytes += freed * slot_size;
            census.freed_old_bytes += freed_old * slot_size;
            census.promoted_objects += promoted;
            census.promoted_bytes += promoted * slot_size;
        }
        self.young_mask = 0;
        self.old_mask = next_old_mask;
        *self.seen_mask.get_mut() = 0;
        self.listed_mask = 0;
        self.in_young_list = false;
        (census, empty_mask)
    }

    /// Serial Green Tea edge discovery for `Mark::Major` on `(sub, span_offset)`.
    #[inline(always)]
    pub fn mark_seen_major(
        &mut self,
        sub: usize,
        span_offset: usize,
        is_current: bool,
    ) -> SpanMark {
        let span = &mut self.spans[sub];
        let slot = span.slot_of(span_offset);
        debug_assert!(
            span_offset.is_multiple_of(span.slot_size())
                && slot < span.slot_count()
                && (self.alloc[sub][slot >> 6] & (1_u64 << (slot & 63))) != 0,
            "marking offset {span_offset:#x} in GT span {sub}, not an allocated slot start"
        );
        let word = slot >> 6;
        let bit = 1_u64 << (slot & 63);
        let seen_word = self.seen[sub][word].get_mut();
        if (*seen_word & bit) != 0 {
            return SpanMark::AlreadySeen;
        }
        *seen_word |= bit;
        let flags = span.flags.get_mut();
        if (*flags & FLAG_NOSCAN) != 0 {
            return if (self.old[sub][word] & bit) != 0 {
                SpanMark::NoscanOld
            } else {
                SpanMark::NoscanYoung
            };
        }
        if is_current {
            return SpanMark::MarkedOnly;
        }
        if (*flags & FLAG_QUEUED) == 0 {
            *flags = (*flags | FLAG_QUEUED) & !FLAG_HIT;
            span.representative = slot as u16;
            SpanMark::EnqueueSpan
        } else {
            *flags |= FLAG_HIT;
            SpanMark::MarkedOnly
        }
    }

    /// Parallel lock-free Green Tea edge discovery for `Mark::Major` on `(sub, span_offset)`.
    ///
    /// - For `FLAG_NOSCAN` spans (`Space::Noscan`), the span is never queued or scanned, so a
    ///   single `Relaxed` read-check + `fetch_or` on `seen` suffices.
    /// - For scannable spans, uses a read-only `Relaxed` duplicate check before `SeqCst`
    ///   `seen.fetch_or` and `flags.load` so that any worker popping and clearing `FLAG_QUEUED`
    ///   (`fetch_and(!FLAG_QUEUED, SeqCst)`) before loading `seen` is guaranteed either to
    ///   observe the new `seen` bit or to have this thread observe `FLAG_QUEUED == 0` and
    ///   re-enqueue the span.
    #[inline(always)]
    pub fn mark_seen_parallel(&self, sub: usize, span_offset: usize) -> ParallelMark {
        let span = &self.spans[sub];
        let slot = span.slot_of(span_offset);
        let word = slot >> 6;
        let bit = 1_u64 << (slot & 63);
        let seen_atom = &self.seen[sub][word];
        // Fast read-only duplicate filter avoids dirtying shared cache lines on dense graphs.
        if (seen_atom.load(Ordering::Relaxed) & bit) != 0 {
            return ParallelMark::AlreadySeen;
        }
        let f_relaxed = span.flags.load(Ordering::Relaxed);
        if (f_relaxed & FLAG_NOSCAN) != 0 {
            let prev = seen_atom.fetch_or(bit, Ordering::Relaxed);
            if (prev & bit) != 0 {
                return ParallelMark::AlreadySeen;
            }
            return if (self.old[sub][word] & bit) != 0 {
                ParallelMark::NoscanOld
            } else {
                ParallelMark::NoscanYoung
            };
        }
        let prev = seen_atom.fetch_or(bit, Ordering::SeqCst);
        if (prev & bit) != 0 {
            return ParallelMark::AlreadySeen;
        }
        let f = span.flags.load(Ordering::SeqCst);
        if (f & FLAG_QUEUED) == 0 {
            let prev_f = span.flags.fetch_or(FLAG_QUEUED | FLAG_HIT, Ordering::SeqCst);
            if (prev_f & FLAG_QUEUED) == 0 {
                // SAFETY: `span` is inside this live `GtChunk`.
                let ptr = unsafe { NonNull::new_unchecked(ptr::from_ref(span).cast_mut()) };
                return ParallelMark::EnqueueSpan(ptr);
            }
        } else if (f & FLAG_HIT) == 0 {
            span.flags.fetch_or(FLAG_HIT, Ordering::Relaxed);
        }
        ParallelMark::MarkedOnly
    }

    /// Direct single-pass DFS mark for `Mark::Minor` / `Mark::Rescue` (avoids `SpanQueue`
    /// overhead on small L2-resident nurseries).
    #[inline(always)]
    pub fn mark_direct_minor(
        &mut self,
        sub: usize,
        span_offset: usize,
        walk: Mark,
        age_leaves: bool,
    ) -> DirectMark {
        let sub_bit = 1_u32 << sub;
        if (self.young_mask & sub_bit) == 0 {
            return DirectMark::Skip;
        }
        let span = &mut self.spans[sub];
        let flags = *span.flags.get_mut();
        let slot = span.slot_of(span_offset);
        let word = slot >> 6;
        let bit = 1_u64 << (slot & 63);
        if (flags & FLAG_HAS_OLD) != 0 && (self.old[sub][word] & bit) != 0 {
            return DirectMark::Skip;
        }
        let seen_word = self.seen[sub][word].get_mut();
        if (*seen_word & bit) != 0 {
            return DirectMark::Skip;
        }
        *seen_word |= bit;
        *self.seen_mask.get_mut() |= sub_bit;
        *span.flags.get_mut() |= FLAG_HAS_SEEN;
        if walk == Mark::Minor {
            let is_registered = self
                .registered
                .as_deref()
                .is_some_and(|reg| (reg[sub][word] & bit) != 0);
            if age_leaves && !is_registered {
                // SAFETY: freshly marked allocated slot inside this span.
                let mut obj = unsafe { self.base.add(sub * SPAN_SIZE + slot * span.slot_size()) }
                    .cast::<GcHeader>();
                // SAFETY: collector owns the flags byte of this live allocated slot.
                let header = unsafe { obj.as_mut() };
                let hflags = header.flags();
                if fresh_leaf(hflags) {
                    header.set_flags(hflags.with(GcFlags::AGED));
                    return DirectMark::Fresh { aged: true };
                }
            }
            self.old[sub][word] |= bit;
            self.old_mask |= sub_bit;
            *span.flags.get_mut() |= FLAG_HAS_OLD;
            if (flags & FLAG_NOSCAN) != 0 {
                return DirectMark::NoscanPromoted;
            }
        }
        DirectMark::Fresh { aged: false }
    }
}

impl GtSpan {
    /// Owning [`GtChunk`] shared reference.
    #[inline(always)]
    pub fn chunk_ref(&self) -> &GtChunk {
        // SAFETY: active spans point to their live `Box<GtChunk>`.
        unsafe { &*self.chunk_ptr }
    }

    /// Owning [`GtChunk`] raw pointer.
    #[inline(always)]
    pub const fn chunk_ptr(&self) -> *mut GtChunk {
        self.chunk_ptr
    }

    /// Sub-span index `0..32` within its owning [`GtChunk`].
    #[inline(always)]
    pub fn sub_index(&self) -> usize {
        // SAFETY: `self` is an element of `(*self.chunk_ptr).spans`.
        let first = unsafe { ptr::addr_of!((*self.chunk_ptr).spans[0]) }.addr();
        (ptr::from_ref(self).addr() - first) / size_of::<Self>()
    }

    /// Start address of this span's `8 KiB` slot memory.
    #[inline(always)]
    pub fn base(&self) -> NonNull<u8> {
        let sub = self.sub_index();
        // SAFETY: `sub < 32`, inside the `256 KiB` chunk.
        unsafe { self.chunk_ref().base.add(sub * SPAN_SIZE) }
    }

    /// Owning `256 KiB` chunk index.
    #[inline(always)]
    pub fn chunk(&self) -> usize {
        self.chunk_ref().chunk as usize
    }

    /// Size class of this span.
    #[inline(always)]
    pub const fn class(&self) -> SizeClass {
        SizeClass::from_index(self.class as usize)
    }

    /// Slot size in bytes.
    #[inline(always)]
    pub const fn slot_size(&self) -> usize {
        self.slot_size as usize
    }

    /// Space this span belongs to.
    #[inline(always)]
    pub const fn space(&self) -> Space {
        match self.space {
            1 => Space::Functions,
            2 => Space::Noscan,
            _ => Space::Shared,
        }
    }

    /// Total object slots in this span.
    #[inline(always)]
    pub const fn slot_count(&self) -> usize {
        self.slot_count as usize
    }

    /// Active bitmap words (`1..=8`).
    #[inline(always)]
    pub const fn word_count(&self) -> usize {
        self.words as usize
    }

    /// Whether this span may contain young objects.
    #[inline(always)]
    pub fn is_young(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & FLAG_YOUNG) != 0
    }

    /// Sets or clears the young flag and updates the chunk's `young_mask` (serial).
    #[inline(always)]
    pub fn set_young(&mut self, young: bool) {
        let sub_bit = 1_u32 << self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        let f = self.flags.get_mut();
        if young {
            *f |= FLAG_YOUNG;
            // SAFETY: exclusive serial access; `young_mask` is disjoint from `spans`.
            unsafe { (*chunk_ptr).young_mask |= sub_bit };
        } else {
            *f &= !FLAG_YOUNG;
            // SAFETY: exclusive serial access; `young_mask` is disjoint from `spans`.
            unsafe { (*chunk_ptr).young_mask &= !sub_bit };
        }
    }

    /// Whether this span is currently queued.
    #[inline(always)]
    pub fn is_queued(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & FLAG_QUEUED) != 0
    }

    /// Sets or clears the queued flag (serial).
    #[inline(always)]
    pub fn set_queued(&mut self, queued: bool) {
        let f = self.flags.get_mut();
        if queued {
            *f |= FLAG_QUEUED;
        } else {
            *f &= !FLAG_QUEUED;
        }
    }

    /// Whether more than one object was marked while queued (serial).
    #[inline(always)]
    pub fn is_hit(&self) -> bool {
        (self.flags.load(Ordering::Relaxed) & FLAG_HIT) != 0
    }

    /// Sets or clears the multi-hit flag (serial).
    #[inline(always)]
    pub fn set_hit(&mut self, hit: bool) {
        let f = self.flags.get_mut();
        if hit {
            *f |= FLAG_HIT;
        } else {
            *f &= !FLAG_HIT;
        }
    }

    /// Marks that this span holds at least one old object (serial).
    #[inline(always)]
    pub fn note_old(&mut self) {
        let sub_bit = 1_u32 << self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        *self.flags.get_mut() |= FLAG_HAS_OLD;
        // SAFETY: exclusive serial access; `old_mask` is disjoint from `spans`.
        unsafe { (*chunk_ptr).old_mask |= sub_bit };
    }

    /// Marks that this span may hold an object needing a `ReleaseFn` call (serial).
    #[inline(always)]
    pub fn note_release(&mut self) {
        let sub_bit = 1_u32 << self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        *self.flags.get_mut() |= FLAG_HAS_RELEASE;
        // SAFETY: exclusive serial access; `release_mask` is disjoint from `spans`.
        unsafe { (*chunk_ptr).release_mask |= sub_bit };
    }

    /// The representative slot index for single-object span scans.
    #[inline(always)]
    pub const fn representative(&self) -> usize {
        self.representative as usize
    }

    /// Free-list index, if listed.
    #[inline(always)]
    pub const fn avail_index(&self) -> Option<usize> {
        if self.avail_idx == UNLISTED {
            None
        } else {
            Some(self.avail_idx as usize)
        }
    }

    /// Sets the free-list index (`None` unlists) and updates `listed_mask`.
    #[inline(always)]
    pub fn set_avail_index(&mut self, idx: Option<usize>) {
        let sub_bit = 1_u32 << self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        if let Some(i) = idx {
            self.avail_idx = i as u32;
            // SAFETY: exclusive serial access; `listed_mask` is disjoint from `spans`.
            unsafe { (*chunk_ptr).listed_mask |= sub_bit };
        } else {
            self.avail_idx = UNLISTED;
            // SAFETY: exclusive serial access; `listed_mask` is disjoint from `spans`.
            unsafe { (*chunk_ptr).listed_mask &= !sub_bit };
        }
    }

    /// Free slots recorded when listed.
    #[inline(always)]
    pub const fn listed_free(&self) -> usize {
        self.listed_free as usize
    }

    /// Updates `listed_free`.
    #[inline(always)]
    pub const fn set_listed_free(&mut self, free: usize) {
        self.listed_free = free as u16;
    }

    /// Occupancy band `0..BANDS`.
    #[inline(always)]
    pub const fn band(&self) -> usize {
        (self.slot_count() - self.listed_free()) * BANDS / self.slot_count()
    }

    /// Slot index for byte `offset` (`< SPAN_SIZE`) via one reciprocal multiply.
    #[inline(always)]
    pub const fn slot_of(&self, offset: usize) -> usize {
        debug_assert!(offset < SPAN_SIZE);
        let slot = ((offset as u64 * self.slot_magic) >> GT_MAGIC_SHIFT) as usize;
        debug_assert!(slot == offset / self.slot_size as usize);
        slot
    }

    /// Object header pointer for `slot` (`< slot_count`).
    #[inline(always)]
    pub fn slot(&self, slot: usize) -> NonNull<GcHeader> {
        // SAFETY: `slot < slot_count`, so `slot * slot_size < SPAN_SIZE`.
        unsafe { self.base().add(slot * self.slot_size as usize) }.cast()
    }

    /// Free-slot bitmask for `word` (`< word_count`).
    #[inline(always)]
    pub fn free_bits(&self, word: usize) -> u64 {
        let remaining = self.slot_count() - word * 64;
        let existing = if remaining >= 64 {
            u64::MAX
        } else {
            (1_u64 << remaining) - 1
        };
        let sub = self.sub_index();
        !self.chunk_ref().alloc[sub][word] & existing
    }

    /// Longest contiguous free run starting at the lowest free bit of `word`, up to `max_slots`.
    pub fn free_run(&self, word: usize, free: u64, max_slots: usize) -> Range<usize> {
        let bit = free.trailing_zeros() as usize;
        let start = word * 64 + bit;
        let slot_count = self.slot_count();
        let limit = (start + max_slots).min(slot_count);
        let mut end = start + (free >> bit).trailing_ones() as usize;
        if end < limit && end.is_multiple_of(64) {
            let alloc = &self.chunk_ref().alloc[self.sub_index()];
            while end < limit && end.is_multiple_of(64) {
                let w = end >> 6;
                let remaining = slot_count - end;
                let existing = if remaining >= 64 {
                    u64::MAX
                } else {
                    (1_u64 << remaining) - 1
                };
                let leading = (!alloc[w] & existing).trailing_ones() as usize;
                end += leading;
                if leading != 64 {
                    break;
                }
            }
        }
        start..end.min(limit)
    }

    /// First bitmap word at or after `from` with a free slot, and its free bits.
    pub fn next_free_word(&self, from: usize) -> Option<(usize, u64)> {
        let words = self.word_count();
        if from >= words {
            return None;
        }
        let slot_count = self.slot_count();
        let alloc = &self.chunk_ref().alloc[self.sub_index()];
        for word in from..words {
            let remaining = slot_count - word * 64;
            let existing = if remaining >= 64 {
                u64::MAX
            } else {
                (1_u64 << remaining) - 1
            };
            let free = !alloc[word] & existing;
            if free != 0 {
                return Some((word, free));
            }
        }
        None
    }

    /// Whether `slot` is marked allocated in `alloc`.
    #[inline(always)]
    pub fn is_allocated(&self, slot: usize) -> bool {
        let sub = self.sub_index();
        (self.chunk_ref().alloc[sub][slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    /// Active cursor holding this span, if any.
    fn cursor<'a>(&self, cursors: Cursors<'a>) -> Option<&'a Cursor> {
        let class = usize::from(self.class);
        match self.space() {
            Space::Shared => cursors
                .shared
                .iter()
                .map(|classes| &classes[class])
                .find(|cursor| cursor.is_gt_span(self)),
            Space::Functions => {
                Some(&cursors.functions[class]).filter(|cursor| cursor.is_gt_span(self))
            }
            Space::Noscan => Some(&cursors.noscan[class]).filter(|cursor| cursor.is_gt_span(self)),
        }
    }

    /// Consumed but unpublished slot range in this span's active cursor.
    pub fn pending(&self, cursors: Cursors<'_>) -> Range<usize> {
        self.cursor(cursors)
            .map_or(0..0, |cursor| cursor.pending_gt(self))
    }

    /// Object whose allocated slot contains `span_offset` (`< SPAN_SIZE`), if any.
    #[inline]
    pub fn object_containing(
        &self,
        span_offset: usize,
        cursors: Cursors<'_>,
    ) -> Option<NonNull<GcHeader>> {
        let slot = self.slot_of(span_offset);
        if slot < self.slot_count()
            && (self.is_allocated(slot)
                || self
                    .cursor(cursors)
                    .is_some_and(|cursor| cursor.contains(self.base().addr().get() + span_offset)))
        {
            Some(self.slot(slot))
        } else {
            None
        }
    }

    /// Whether the slot at `span_offset` survives as marking stands.
    #[inline(always)]
    pub fn survives(&self, span_offset: usize, minor: bool) -> bool {
        if minor && !self.is_young() {
            return true;
        }
        let slot = self.slot_of(span_offset);
        let (word, bit) = (slot >> 6, 1_u64 << (slot & 63));
        let sub = self.sub_index();
        let chunk = self.chunk_ref();
        (minor && (chunk.old[sub][word] & bit) != 0)
            || (chunk.seen[sub][word].load(Ordering::Relaxed) & bit) != 0
    }

    /// Whether the slot at `span_offset` has been discovered (`seen`).
    #[inline(always)]
    pub fn is_seen(&self, span_offset: usize) -> bool {
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        (self.chunk_ref().seen[sub][slot >> 6].load(Ordering::Relaxed) & (1_u64 << (slot & 63)))
            != 0
    }

    /// Whether the slot at `span_offset` has been fully scanned (black).
    #[inline(always)]
    pub fn is_scanned(&self, span_offset: usize) -> bool {
        if (self.flags.load(Ordering::Relaxed) & FLAG_NOSCAN) != 0 {
            return self.is_seen(span_offset);
        }
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        (self.chunk_ref().scanned[sub][slot >> 6].load(Ordering::Relaxed) & (1_u64 << (slot & 63)))
            != 0
    }

    /// Whether the slot at `span_offset` is old.
    #[inline(always)]
    pub fn is_old(&self, span_offset: usize) -> bool {
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        (self.chunk_ref().old[sub][slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    /// Whether the slot at `span_offset` is frozen.
    #[inline(always)]
    pub fn is_frozen(&self, span_offset: usize) -> bool {
        let Some(frozen) = self.chunk_ref().frozen.as_deref() else {
            return false;
        };
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        (frozen[sub][slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    /// Whether the slot at `span_offset` is registered for finalization.
    #[inline(always)]
    pub fn is_registered(&self, span_offset: usize) -> bool {
        let Some(reg) = self.chunk_ref().registered.as_deref() else {
            return false;
        };
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        (reg[sub][slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    /// Registers `span_offset` for finalization; returns `true` if newly registered.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "mutates owning GtChunk's registered bitmap"
    )]
    pub fn register(&mut self, span_offset: usize) -> bool {
        let slot = self.slot_of(span_offset);
        let (word, bit) = (slot >> 6, 1_u64 << (slot & 63));
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive mutator access; `registered` is disjoint from `spans`.
        let reg = unsafe {
            let slot_opt = ptr::addr_of_mut!((*chunk_ptr).registered);
            let map = (*slot_opt)
                .get_or_insert_with(|| Box::new([[0; SPAN_WORDS]; SPANS_PER_CHUNK]));
            &mut map[sub][word]
        };
        let fresh = (*reg & bit) == 0;
        *reg |= bit;
        fresh
    }

    /// Clears finalization registration at `span_offset`.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "mutates owning GtChunk's registered bitmap"
    )]
    pub fn unregister(&mut self, span_offset: usize) {
        let slot = self.slot_of(span_offset);
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive mutator access; `registered` is disjoint from `spans`.
        unsafe {
            if let Some(reg) = (*ptr::addr_of_mut!((*chunk_ptr).registered)).as_deref_mut() {
                reg[sub][slot >> 6] &= !(1_u64 << (slot & 63));
            }
        }
    }

    /// Promotes a kept young leaf in place.
    pub fn promote_kept(&mut self, span_offset: usize) {
        let slot = self.slot_of(span_offset);
        let (word, bit) = (slot >> 6, 1_u64 << (slot & 63));
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive collector access; `old` and `seen` are disjoint from `spans`.
        unsafe {
            debug_assert!(
                ((*chunk_ptr).seen[sub][word].load(Ordering::Relaxed) & bit) != 0
                    && ((*chunk_ptr).old[sub][word] & bit) == 0
            );
            (*chunk_ptr).old[sub][word] |= bit;
        }
        self.note_old();
    }

    /// Publishes the consumed prefix `slots` into `alloc` (and `release` if needed).
    #[inline]
    pub fn publish(&mut self, slots: &Range<usize>, release: Release) {
        if slots.is_empty() {
            return;
        }
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        if release == Release::Needed {
            self.note_release();
            // SAFETY: exclusive mutator access; `alloc`/`release` are disjoint from `spans`.
            unsafe {
                let rel_map = (*ptr::addr_of_mut!((*chunk_ptr).release))
                    .get_or_insert_with(|| Box::new([[0; SPAN_WORDS]; SPANS_PER_CHUNK]));
                let alloc_row = &mut (*chunk_ptr).alloc[sub];
                let rel_row = &mut rel_map[sub];
                for word in slots.start / 64..=(slots.end - 1) / 64 {
                    let mask = run_mask(slots, word);
                    alloc_row[word] |= mask;
                    rel_row[word] |= mask;
                }
            }
        } else if slots.start == 0 {
            let full = (slots.end >> 6).min(SPAN_WORDS);
            let rem = slots.end & 63;
            // SAFETY: exclusive mutator access; `alloc` is disjoint from `spans`.
            // Use `|= u64::MAX` in a small bounded loop to keep inline stores instead of a
            // dynamic-library `_platform_memset` call on 1..=16 `u64` words.
            unsafe {
                let alloc = &mut (*chunk_ptr).alloc[sub];
                for word in alloc.iter_mut().take(full) {
                    *word |= u64::MAX;
                }
                if rem != 0 {
                    *alloc.get_unchecked_mut(full) |= (1_u64 << rem) - 1;
                }
            }
        } else {
            for word in slots.start / 64..=(slots.end - 1) / 64 {
                let mask = run_mask(slots, word);
                // SAFETY: exclusive mutator access; `alloc` is disjoint from `spans`.
                unsafe { (*chunk_ptr).alloc[sub][word] |= mask };
            }
        }
    }

    /// Sweeps this span in one pass over its `1..=8` bitmap words.
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        let words = self.word_count();
        let slot_size = self.slot_size();
        let sub = self.sub_index();
        let sub_bit = 1_u32 << sub;
        let base = self.base();
        let chunk_ptr = self.chunk_ptr;
        let flags = *self.flags.get_mut();
        // Fast path for a completely dead young span.
        if scope == Scope::Young
            && !poison
            && (flags & (FLAG_HAS_OLD | FLAG_HAS_SEEN | FLAG_HAS_RELEASE)) == 0
        {
            // SAFETY: `alloc` is disjoint from `spans`.
            let freed: usize = unsafe { &(&(*chunk_ptr).alloc[sub])[..words] }
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum();
            return Census {
                freed_objects: freed,
                freed_bytes: freed * slot_size,
                ..Census::default()
            };
        }
        let mut kept = 0;
        let mut freed = 0;
        let mut freed_old = 0;
        let mut promoted = 0;
        let mut retained_young = 0;
        let mut any_old = false;
        let mut any_release = false;
        let has_release = (flags & FLAG_HAS_RELEASE) != 0;
        for word in 0..words {
            // SAFETY: exclusive collector access; bitmap arrays are disjoint from `spans`.
            let (allocated, marks, old) = unsafe {
                (
                    (*chunk_ptr).alloc[sub][word],
                    *(*chunk_ptr).seen[sub][word].get_mut(),
                    (*chunk_ptr).old[sub][word],
                )
            };
            let survivors = match scope {
                Scope::Young => marks | old,
                Scope::Full => marks,
            };
            // SAFETY: `frozen` is disjoint from `spans`.
            let frozen_word = unsafe {
                (*ptr::addr_of!((*chunk_ptr).frozen))
                    .as_deref()
                    .map_or(0, |f| f[sub][word])
            };
            debug_assert_eq!(frozen_word & !survivors, 0, "a frozen object was not kept");
            let dead = allocated & !survivors;
            if has_release {
                // SAFETY: `release` is disjoint from `spans`.
                let released = unsafe {
                    (*ptr::addr_of!((*chunk_ptr).release))
                        .as_deref()
                        .map_or(0, |r| r[sub][word])
                };
                for bit in Bits(dead & released) {
                    // SAFETY: slot lies inside this span.
                    let obj = unsafe { base.add((word * 64 + bit) * slot_size) }.cast();
                    release(obj);
                }
                let next_rel = released & survivors;
                // SAFETY: `release` is disjoint from `spans`.
                unsafe {
                    if let Some(rel) = (*ptr::addr_of_mut!((*chunk_ptr).release)).as_deref_mut() {
                        rel[sub][word] = next_rel;
                    }
                }
                any_release |= next_rel != 0;
            }
            kept += survivors.count_ones() as usize;
            freed += dead.count_ones() as usize;
            match scope {
                Scope::Young => {
                    promoted += (marks & old).count_ones() as usize;
                    retained_young += (marks & !old).count_ones() as usize;
                    any_old |= old != 0;
                }
                Scope::Full => {
                    promoted += (marks & !old).count_ones() as usize;
                    freed_old += (dead & old).count_ones() as usize;
                    any_old |= survivors != 0;
                }
            }
            if poison && dead != 0 {
                cold_path();
                for bit in Bits(dead) {
                    // SAFETY: dead object slot inside this span.
                    unsafe {
                        base.add((word * 64 + bit) * slot_size)
                            .as_ptr()
                            .write_bytes(POISON, slot_size);
                    }
                }
            }
            // SAFETY: bitmap arrays are disjoint from `spans`.
            unsafe {
                (*chunk_ptr).alloc[sub][word] = survivors;
                if scope == Scope::Full {
                    (*chunk_ptr).old[sub][word] = survivors;
                    *(*chunk_ptr).scanned[sub][word].get_mut() = 0;
                }
                if let Some(reg) = (*ptr::addr_of_mut!((*chunk_ptr).registered)).as_deref_mut() {
                    reg[sub][word] &= survivors;
                }
                *(*chunk_ptr).seen[sub][word].get_mut() = 0;
            }
        }
        let f = self.flags.get_mut();
        *f &= !(FLAG_QUEUED | FLAG_HIT | FLAG_HAS_SEEN | FLAG_HAS_OLD | FLAG_HAS_RELEASE);
        // SAFETY: exclusive serial access; summary masks are disjoint from `spans`.
        unsafe {
            *(*chunk_ptr).seen_mask.get_mut() &= !sub_bit;
            if any_old {
                *f |= FLAG_HAS_OLD;
                (*chunk_ptr).old_mask |= sub_bit;
            } else {
                (*chunk_ptr).old_mask &= !sub_bit;
            }
            if any_release {
                *f |= FLAG_HAS_RELEASE;
                (*chunk_ptr).release_mask |= sub_bit;
            } else {
                (*chunk_ptr).release_mask &= !sub_bit;
            }
        }
        Census {
            objects: kept,
            bytes: kept * slot_size,
            freed_objects: freed,
            freed_bytes: freed * slot_size,
            freed_old_bytes: freed_old * slot_size,
            promoted_objects: promoted,
            promoted_bytes: promoted * slot_size,
            retained_young,
            retained_bytes: retained_young * slot_size,
        }
    }

    /// Checks whether any free slot in this span was written to while poisoning is on.
    pub fn written_free_slot(&self, pending: &Range<usize>) -> Option<(usize, usize)> {
        let size = self.slot_size();
        (0..self.word_count()).find_map(|word| {
            let mut free = self.free_bits(word) & !run_mask(pending, word);
            while free != 0 {
                let bit = free.trailing_zeros() as usize;
                let len = (free >> bit).trailing_ones() as usize;
                free &= !((u64::MAX >> (64 - len)) << bit);
                let start = self.slot(word * 64 + bit).cast::<u8>().as_ptr();
                // SAFETY: `len` free slots inside `0..SPAN_SIZE`.
                let run = unsafe { slice::from_raw_parts(start, len * size) };
                if untouched(run) {
                    continue;
                }
                for bytes in run.chunks_exact(size) {
                    if let Some(offset) = written_at(bytes) {
                        let at = bytes.as_ptr().addr();
                        return Some((at, at + offset));
                    }
                }
            }
            None
        })
    }

    /// All allocated objects in this span, including `pending`.
    pub fn objects(&self, pending: Range<usize>) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        let sub = self.sub_index();
        (0..self.word_count()).flat_map(move |word| {
            let bits = self.chunk_ref().alloc[sub][word] | run_mask(&pending, word);
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Young allocated objects in this span.
    pub fn young_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        let sub = self.sub_index();
        (0..self.word_count()).flat_map(move |word| {
            let chunk = self.chunk_ref();
            let bits = chunk.alloc[sub][word] & !chunk.old[sub][word];
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Marked (`seen`) young objects in this span.
    pub fn marked_young(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        let sub = self.sub_index();
        (0..self.word_count()).flat_map(move |word| {
            let chunk = self.chunk_ref();
            let bits = chunk.alloc[sub][word]
                & chunk.seen[sub][word].load(Ordering::Relaxed)
                & !chunk.old[sub][word];
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Gray (`seen & !scanned`) objects in this span (for verifier).
    pub fn gray_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        let sub = self.sub_index();
        let words = if (self.flags.load(Ordering::Relaxed) & FLAG_NOSCAN) != 0 {
            0
        } else {
            self.word_count()
        };
        (0..words).flat_map(move |word| {
            let chunk = self.chunk_ref();
            let bits = chunk.seen[sub][word].load(Ordering::Relaxed)
                & !chunk.scanned[sub][word].load(Ordering::Relaxed);
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Frozen objects in this span.
    pub fn frozen_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        let sub = self.sub_index();
        let words = if self.chunk_ref().frozen.is_some() {
            self.word_count()
        } else {
            0
        };
        (0..words).flat_map(move |word| {
            let bits = self
                .chunk_ref()
                .frozen
                .as_deref()
                .map_or(0, |f| f[sub][word]);
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Promotes every young object in this span.
    pub fn promote(&mut self) -> Census {
        let mut promoted = 0;
        let mut any_old = false;
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        for word in 0..self.word_count() {
            // SAFETY: exclusive collector access; `alloc`/`old` are disjoint from `spans`.
            unsafe {
                let allocated = (*chunk_ptr).alloc[sub][word];
                promoted += (allocated & !(*chunk_ptr).old[sub][word]).count_ones() as usize;
                (*chunk_ptr).old[sub][word] = allocated;
                any_old |= allocated != 0;
            }
        }
        if any_old {
            self.note_old();
        }
        self.set_young(false);
        Census {
            promoted_objects: promoted,
            promoted_bytes: promoted * self.slot_size(),
            ..Census::default()
        }
    }

    /// Freezes every allocated slot in this span.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "mutates owning GtChunk's frozen bitmap"
    )]
    pub fn freeze(&mut self) -> usize {
        let mut count = 0;
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        let words = self.word_count();
        // SAFETY: exclusive access; `alloc`/`frozen` are disjoint from `spans`.
        unsafe {
            let alloc_row = &(&(*chunk_ptr).alloc[sub])[..words];
            if !alloc_row.iter().any(|&w| w != 0) {
                return 0;
            }
            let frozen_map = (*ptr::addr_of_mut!((*chunk_ptr).frozen))
                .get_or_insert_with(|| Box::new([[0; SPAN_WORDS]; SPANS_PER_CHUNK]));
            for (dst, &alloc) in frozen_map[sub][..words].iter_mut().zip(alloc_row) {
                *dst = alloc;
                count += alloc.count_ones() as usize;
            }
        }
        count
    }

    /// Unfreezes every slot in this span.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "mutates owning GtChunk's frozen bitmap"
    )]
    pub fn unfreeze(&mut self) {
        let words = self.word_count();
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive access; `frozen` is disjoint from `spans`.
        unsafe {
            if let Some(frozen) = (*ptr::addr_of_mut!((*chunk_ptr).frozen)).as_deref_mut() {
                frozen[sub][..words].fill(0);
            }
        }
    }

    /// Clears all Green Tea mark/scan state (for an abandoned major cycle).
    pub fn clear_marks(&mut self) {
        let words = self.word_count();
        let sub = self.sub_index();
        let sub_bit = 1_u32 << sub;
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive access; `seen`/`scanned`/`seen_mask` are disjoint from `spans`.
        unsafe {
            for w in 0..words {
                *(*chunk_ptr).seen[sub][w].get_mut() = 0;
                *(*chunk_ptr).scanned[sub][w].get_mut() = 0;
            }
            *(*chunk_ptr).seen_mask.get_mut() &= !sub_bit;
        }
        *self.flags.get_mut() &= !(FLAG_QUEUED | FLAG_HIT | FLAG_HAS_SEEN);
    }

    /// Clears one discarded slot's bits and forces a bitmap scan if it was the queued
    /// representative.
    pub fn discard_slot(&mut self, slot: usize, poison: bool) -> (bool, bool) {
        let word = slot >> 6;
        let bit = 1_u64 << (slot & 63);
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: exclusive mutator access; bitmap arrays are disjoint from `spans`.
        let (old, frozen) = unsafe {
            debug_assert_ne!((*chunk_ptr).alloc[sub][word] & bit, 0);
            debug_assert_eq!(
                (*ptr::addr_of!((*chunk_ptr).registered))
                    .as_deref()
                    .map_or(0, |r| r[sub][word])
                    & bit,
                0
            );
            let old = ((*chunk_ptr).old[sub][word] & bit) != 0;
            let frozen = (*ptr::addr_of!((*chunk_ptr).frozen))
                .as_deref()
                .is_some_and(|f| (f[sub][word] & bit) != 0);
            (*chunk_ptr).alloc[sub][word] &= !bit;
            (*chunk_ptr).old[sub][word] &= !bit;
            *(*chunk_ptr).seen[sub][word].get_mut() &= !bit;
            *(*chunk_ptr).scanned[sub][word].get_mut() &= !bit;
            if let Some(frz) = (*ptr::addr_of_mut!((*chunk_ptr).frozen)).as_deref_mut() {
                frz[sub][word] &= !bit;
            }
            if let Some(rel) = (*ptr::addr_of_mut!((*chunk_ptr).release)).as_deref_mut() {
                rel[sub][word] &= !bit;
            }
            (old, frozen)
        };
        if self.is_queued() && !self.is_hit() && self.representative as usize == slot {
            self.set_hit(true);
        }
        if poison {
            // SAFETY: relinquished slot inside `0..SPAN_SIZE`.
            unsafe {
                self.slot(slot)
                    .cast::<u8>()
                    .as_ptr()
                    .write_bytes(POISON, self.slot_size());
            }
        }
        (old, frozen)
    }

    /// Count of allocated slots in `alloc`.
    pub fn allocated_count(&self) -> usize {
        let sub = self.sub_index();
        self.chunk_ref().alloc[sub][..self.word_count()]
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum()
    }

    /// Returns stable pointers to `alloc[sub][word]` and (when `release == Needed`)
    /// `release[sub][word]` for sparse cursor grants.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "lazily initializes owning GtChunk's release bitmap and yields mutable pointers"
    )]
    pub fn word_ptrs(&mut self, word: usize, release: Release) -> (*mut u64, *mut u64) {
        let sub = self.sub_index();
        let chunk_ptr = self.chunk_ptr;
        // SAFETY: `alloc` and lazy `release` live at stable heap addresses.
        unsafe {
            let alloc_ptr = ptr::addr_of_mut!((*chunk_ptr).alloc[sub][word]);
            let release_ptr = if release == Release::Needed {
                let rel_map = (*ptr::addr_of_mut!((*chunk_ptr).release))
                    .get_or_insert_with(|| Box::new([[0; SPAN_WORDS]; SPANS_PER_CHUNK]));
                ptr::addr_of_mut!(rel_map[sub][word])
            } else {
                ptr::null_mut()
            };
            (alloc_ptr, release_ptr)
        }
    }
}

/// FIFO queue of Green Tea spans awaiting linear scanning.
#[derive(Default)]
pub struct SpanQueue {
    queue: VecDeque<NonNull<GtSpan>>,
}

impl SpanQueue {
    /// Creates an empty queue.
    pub const fn new() -> Self {
        Self {
            queue: VecDeque::new(),
        }
    }

    /// Number of queued spans.
    #[inline(always)]
    pub const fn len(&self) -> usize {
        self.queue.len()
    }

    /// Enqueues a newly discovered span at the back (FIFO ripening).
    #[inline(always)]
    pub fn push_back(&mut self, span: NonNull<GtSpan>) {
        self.queue.push_back(span);
    }

    /// Re-enqueues a partially scanned span at the front when a slice budget ends mid-span.
    #[inline]
    pub fn push_front(&mut self, span: NonNull<GtSpan>) {
        self.queue.push_front(span);
    }

    /// Pops the oldest (ripest) span from the front.
    #[inline(always)]
    pub fn pop_front(&mut self) -> Option<NonNull<GtSpan>> {
        self.queue.pop_front()
    }

    /// Whether no spans are queued.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Clears the queue (abandoned cycle).
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// Trims excess ring-buffer capacity after a major collection finishes.
    pub fn trim(&mut self, keep: usize) {
        if self.queue.is_empty() {
            self.queue.shrink_to(keep);
        }
    }

    /// Heap bytes reserved by the ring buffer.
    pub fn reserved_bytes(&self) -> usize {
        self.queue.capacity() * size_of::<NonNull<GtSpan>>()
    }

    /// Takes the underlying `VecDeque` for parallel hand-off.
    pub fn take_all(&mut self) -> VecDeque<NonNull<GtSpan>> {
        core::mem::take(&mut self.queue)
    }

    /// Extends the queue from remaining parallel spans.
    pub fn extend_from(&mut self, other: impl IntoIterator<Item = NonNull<GtSpan>>) {
        self.queue.extend(other);
    }
}
