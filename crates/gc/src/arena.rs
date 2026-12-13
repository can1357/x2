//! Small-object arenas: `256 KiB` chunks of one size class, carved from a single reservation
//! below `2**47`, with side allocation, mark, age and freeze bitmaps.
//!
//! The reservation is mapped inaccessible once at heap creation; fresh chunks become
//! readable and writable in batches on macOS. An empty chunk may stay committed without a
//! descriptor for reuse. A recycling heap's reservation outlives it in a process-wide pool,
//! its used chunks still committed, for the next heap to open without page faults. An
//! active arena's descriptor sits in a table indexed by chunk number. Interior lookups check
//! its allocation bitmaps and the class cursor's consumed prefix, which is published to the
//! bitmaps before collection.
//!
//! Freed slots are not cleared: the sweep only updates bitmaps, and allocation writes the
//! header and, unless the caller initialises the object itself, zeroes the payload. Only
//! objects of kinds with a release function are visited when they die (the `release`
//! bitmap), so a sweep costs a few word operations per 64 slots.
//!
//! Generations live in place. A minor visits only arenas a cursor allocated from or the
//! previous minor left with objects kept young for finalization.

use core::hint::cold_path;
use core::mem::{self, ManuallyDrop};
use core::ops::Range;
use core::ptr::{self, NonNull};
use core::slice;
use std::sync::{Mutex, PoisonError};

mod image;

use abi::{GcFlags, GcHeader};

use crate::error::HeapError;
use crate::mapping::{Access, Mapping};
use crate::size_class::{CLASS_COUNT, GT_CLASS_COUNT, SizeClass};
use crate::span::{
    ALL_SPANS_MASK, DirectMark, GtChunk, GtSpan, ParallelMark, SPAN_SHIFT, SPAN_SIZE, SpanMark,
};

/// Bytes per arena chunk; chunks are aligned to their size inside the reservation.
pub const ARENA_SIZE: usize = 1 << ARENA_SHIFT;

// Adjacent mprotect calls can leave separate VM map entries on macOS, each copied at fork,
// and each costs a system call: Linux spent 20 µs committing a small program's 56 chunks one
// at a time, 3 µs in 2 MiB batches. Commit 2 MiB at a time on Unix; untouched pages still
// need no physical backing, and the reservation is `MAP_NORESERVE` on Linux. Windows
// commits inside one reservation without splitting it, but charges each committed chunk
// against the commit limit, so it commits one at a time.
const COMMIT_CHUNKS: usize = if cfg!(windows) { 1 } else { 8 };

/// Address space the reservation maps at first; the rest of it is claimed and mapped in
/// place as the heap grows ([`Arenas::map_through`]), each step at least doubling the mapped
/// part. macOS charges by the mapped size, at creation and again at exit; `1 GiB` costs
/// about a microsecond, where the whole default `64 GiB` cost about 0.1 ms per process.
// Tests map four chunks first, so every test heap past them grows its mapping.
const INITIAL_MAPPED: usize = if cfg!(test) { 4 * ARENA_SIZE } else { 1 << 30 };

/// The fixed-point shift of [`Arena::slot_of`]'s reciprocal multiplication.
const MAGIC_SHIFT: u32 = 40;

/// `log2(ARENA_SIZE)`.
const ARENA_SHIFT: u32 = 18;

/// Which objects a sweep may free.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// A minor collection: only young objects can die.
    Young,
    /// A major collection: every unmarked object dies.
    Full,
}

/// Whether this arena object's header permits leaving it young for one more minor.
/// Traced objects, notably weak-reference objects, must promote immediately: weak
/// tables can drop an old referent's entry from the minor scan once its refs promote.
#[inline]
pub const fn fresh_leaf(flags: GcFlags) -> bool {
    flags.contains(GcFlags::NO_FIELDS)
        && !flags.contains(GcFlags::AGED)
        && !flags.contains(GcFlags::OLD)
}

/// Which walk discovered an object. Minor roots may promote or age objects; the later
/// rescue walk marks without ageing. Majors defer the side age update until their final
/// sweep so remark can still find young objects marked between slices.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// The ordinary roots and remembered edges of a minor.
    Minor,
    /// Newly queued finalizers and their referents in a minor.
    Rescue,
    /// A full collection, including its finalizer walk.
    Major,
}

/// What a sweep kept, freed and promoted. Bytes are slot sizes, or whole pages for large
/// objects.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Census {
    /// Objects left allocated in the swept arenas.
    pub objects: usize,
    /// Bytes those objects occupy.
    pub bytes: usize,
    /// Objects freed.
    pub freed_objects: usize,
    /// Bytes the freed objects occupied.
    pub freed_bytes: usize,
    /// Bytes of freed objects whose side age bit was old at the major sweep.
    pub freed_old_bytes: usize,
    /// Young objects that survived and became old.
    pub promoted_objects: usize,
    /// Bytes the promoted objects occupy.
    pub promoted_bytes: usize,
    /// Objects marked only to keep them alive for a minor's finalizers.
    pub retained_young: usize,
    /// Heap bytes occupied by those young objects.
    pub retained_bytes: usize,
}

impl Census {
    /// The totals of `self` and `other`.
    pub const fn plus(self, other: Self) -> Self {
        Self {
            objects: self.objects + other.objects,
            bytes: self.bytes + other.bytes,
            freed_objects: self.freed_objects + other.freed_objects,
            freed_bytes: self.freed_bytes + other.freed_bytes,
            freed_old_bytes: self.freed_old_bytes + other.freed_old_bytes,
            promoted_objects: self.promoted_objects + other.promoted_objects,
            promoted_bytes: self.promoted_bytes + other.promoted_bytes,
            retained_young: self.retained_young + other.retained_young,
            retained_bytes: self.retained_bytes + other.retained_bytes,
        }
    }
}

/// The positions of the set bits of a word, lowest first.
pub struct Bits(pub u64);

/// Whether `bytes` holds one byte throughout, zero or [`POISON`]: what free slots that
/// nothing wrote to hold (never used, or freed while poisoning). One `memcmp` of the bytes
/// against themselves shifted by one, which stays fast in unoptimized builds.
pub fn untouched(bytes: &[u8]) -> bool {
    matches!(bytes.first(), Some(&(0 | POISON))) && bytes[1..] == bytes[..bytes.len() - 1]
}

/// The offset of the first byte of the free slot `bytes` that differs from its fill, zero or
/// [`POISON`] by its first byte; `None` when the slot is [`untouched`].
pub fn written_at(bytes: &[u8]) -> Option<usize> {
    if untouched(bytes) {
        return None;
    }
    let fill = if bytes[0] == POISON { POISON } else { 0 };
    bytes.iter().position(|&byte| byte != fill)
}

/// Bits of `slots` in one bitmap word.
pub fn run_mask(slots: &Range<usize>, word: usize) -> u64 {
    let base = word * 64;
    let end = slots.end.saturating_sub(base).min(64);
    let start = slots.start.saturating_sub(base);
    if start >= end {
        return 0;
    }
    (u64::MAX << start) & (u64::MAX >> (64 - end))
}

impl Iterator for Bits {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if self.0 == 0 {
            return None;
        }
        let bit = self.0.trailing_zeros() as usize;
        self.0 &= self.0 - 1;
        Some(bit)
    }
}

/// One arena: a chunk of equal slots of one size class plus its side bitmaps.
pub struct Arena {
    /// First byte of the chunk; slot `i` starts at `base + i * class.bytes()`.
    base: NonNull<u8>,
    /// Index of the chunk in the reservation.
    chunk: usize,
    class: SizeClass,
    /// The space whose objects it holds.
    space: Space,
    /// Whole slots that fit in the chunk; any tail beyond them is never handed out.
    slot_count: usize,
    /// `ceil(2**32 / class.bytes())`: [`Self::slot_of`] divides by the slot size with one
    /// multiplication.
    slot_magic: u64,
    /// Set while the arena may hold young objects and needs the next minor sweep.
    young: bool,
    /// Index in its free-slot list, if listed. A retained young arena can be swept again
    /// without a cursor having taken it off that list.
    available: Option<usize>,
    /// Free slots when it was listed: selects its list ([`Self::band`]).
    listed_free: usize,
    /// Words per bitmap: one bit per slot.
    words: usize,
    /// The [`BITMAPS`] side bitmaps, each `words` long, one after the other: bit `i` of
    /// bitmap [`ALLOCATED`] is set while slot `i` holds an object, of [`MARKS`] once it is found
    /// reachable in the current collection, of [`OLD`] while it holds an object that survived
    /// a collection, of [`FROZEN`] while it holds a permanent root, of [`REGISTERED`] once its
    /// object is registered for finalization, and of [`RELEASE`] while its object's kind has
    /// a release function and the object was not allocated without it
    /// (`Heap::alloc_unreleased`): the only dead objects a sweep visits. Sized by the class,
    /// so an arena of large slots costs a few words, not a bitmap for 16-byte slots.
    bits: Box<[u64]>,
}

/// The byte a sweep fills freed slots (and dead large objects) with while poisoning is on (debug
/// builds and `--gc-verify`): a freed object then reads as kind 0xcb (unregistered) with a
/// non-canonical type pointer, so a use after free traps or fails verification at once.
pub const POISON: u8 = 0xcb;

/// Occupancy bands of the free-slot lists: quarters of an arena's slots in use.
pub const BANDS: usize = 4;
/// Bands whose arenas a cursor takes before any other memory: under a quarter in use, so
/// objects allocated together land in long free runs next to each other. The other bands
/// are dense: their free slots lie scattered between old objects.
const SPARSE_BANDS: usize = 1;
/// The share of the committed arena bytes (one in this many) that the free slots of
/// listed dense arenas may add up to while cursors pass them over for empty chunks.
const HOLE_SHARE: usize = 8;

/// Bitmap of allocated slots.
const ALLOCATED: usize = 0;
/// Bitmap of slots marked in the current collection.
const MARKS: usize = 1;
/// Bitmap of old slots.
const OLD: usize = 2;
/// Bitmap of frozen slots.
const FROZEN: usize = 3;
/// Bitmap of slots registered for finalization.
const REGISTERED: usize = 4;
/// Bitmap of slots whose kind has a release function.
const RELEASE: usize = 5;
/// Number of side bitmaps.
const BITMAPS: usize = 6;

impl Arena {
    fn new(base: NonNull<u8>, chunk: usize, class: SizeClass, space: Space) -> Self {
        let slot_count = ARENA_SIZE / class.bytes();
        let words = slot_count.div_ceil(64);
        Self {
            base,
            chunk,
            class,
            space,
            slot_count,
            slot_magic: (1_u64 << MAGIC_SHIFT).div_ceil(class.bytes() as u64),
            young: false,
            available: None,
            listed_free: 0,
            words,
            bits: vec![0; BITMAPS * words].into_boxed_slice(),
        }
    }

    /// The slot holding byte `offset` of the chunk: `offset / class.bytes()`, by one
    /// multiplication with [`Self::slot_magic`].
    ///
    /// Exact for every `offset < ARENA_SIZE` (`2**18`): the rounding error of the magic is
    /// below `offset / 2**40 < 2**-22`, while the fractional part of `offset / bytes` is at
    /// most `1 - 1 / bytes` with `bytes <= 32768 = 2**15`; the product stays below `2**18 *
    /// 2**36 = 2**54`.
    #[inline(always)]
    const fn slot_of(&self, offset: usize) -> usize {
        debug_assert!(offset < ARENA_SIZE, "offset outside the chunk");
        let slot = ((offset as u64 * self.slot_magic) >> MAGIC_SHIFT) as usize;
        debug_assert!(slot == offset / self.class.bytes(), "slot magic mismatch");
        slot
    }

    const fn word_count(&self) -> usize {
        self.words
    }

    /// The occupancy band of its free-slot list: the quarter of its slots in use.
    const fn band(&self) -> usize {
        (self.slot_count - self.listed_free) * BANDS / self.slot_count
    }

    /// Word `word` (below [`Self::word_count`]) of bitmap `map` (below [`BITMAPS`]).
    #[inline(always)]
    fn at(&self, map: usize, word: usize) -> u64 {
        debug_assert!(
            map < BITMAPS && word < self.words,
            "bitmap index out of range"
        );
        // SAFETY: `bits` holds `BITMAPS * words` words and every caller passes a bitmap
        // constant and a word of a slot below `slot_count`, so the index is in bounds.
        unsafe { *self.bits.get_unchecked(map * self.words + word) }
    }

    /// Word `word` (below [`Self::word_count`]) of bitmap `map` (below [`BITMAPS`]), mutably.
    #[inline(always)]
    fn at_mut(&mut self, map: usize, word: usize) -> &mut u64 {
        debug_assert!(
            map < BITMAPS && word < self.words,
            "bitmap index out of range"
        );
        let index = map * self.words + word;
        // SAFETY: as in `at`.
        unsafe { self.bits.get_unchecked_mut(index) }
    }

    /// Bitmap `map`.
    fn bitmap(&self, map: usize) -> &[u64] {
        &self.bits[map * self.words..(map + 1) * self.words]
    }

    /// Slots of bitmap word `word` that exist and hold no object.
    fn free_bits(&self, word: usize) -> u64 {
        let remaining = self.slot_count - word * 64;
        let existing = if remaining >= 64 {
            u64::MAX
        } else {
            (1 << remaining) - 1
        };
        !self.at(ALLOCATED, word) & existing
    }

    /// The longest free run starting at the lowest free bit of `word`, up to `max_slots`.
    fn free_run(&self, word: usize, free: u64, max_slots: usize) -> Range<usize> {
        let bit = free.trailing_zeros() as usize;
        let start = word * 64 + bit;
        let limit = (start + max_slots).min(self.slot_count);
        let mut end = start + (free >> bit).trailing_ones() as usize;
        while end < limit && end.is_multiple_of(64) {
            let leading = self.free_bits(end / 64).trailing_ones() as usize;
            end += leading;
            if leading != 64 {
                break;
            }
        }
        start..end.min(limit)
    }

    /// The first bitmap word at or after `from` with a free slot, and its free bits.
    fn next_free_word(&self, from: usize) -> Option<(usize, u64)> {
        (from..self.word_count()).find_map(|word| {
            let free = self.free_bits(word);
            (free != 0).then_some((word, free))
        })
    }

    fn is_allocated(&self, slot: usize) -> bool {
        self.at(ALLOCATED, slot / 64) & (1 << (slot % 64)) != 0
    }

    /// The object in `slot`, which must be below `slot_count`.
    const fn slot(&self, slot: usize) -> NonNull<GcHeader> {
        // SAFETY: slot < slot_count, so the offset stays inside the arena's chunk.
        unsafe { self.base.add(slot * self.class.bytes()) }.cast()
    }

    fn cursor<'a>(&self, cursors: Cursors<'a>) -> Option<&'a Cursor> {
        match self.space {
            Space::Shared => cursors
                .shared
                .iter()
                .map(|classes| &classes[self.class.index()])
                .find(|cursor| ptr::eq(cursor.arena, self)),
            Space::Functions => {
                Some(&cursors.functions[self.class.index()]).filter(|cursor| ptr::eq(cursor.arena, self))
            }
            Space::Noscan => None,
        }
    }

    fn pending(&self, cursors: Cursors<'_>) -> Range<usize> {
        self.cursor(cursors)
            .map_or(0..0, |cursor| cursor.pending(self))
    }

    /// The allocated object whose slot contains byte `offset` of the chunk.
    fn object_containing(&self, offset: usize, cursors: Cursors<'_>) -> Option<NonNull<GcHeader>> {
        let slot = self.slot_of(offset);
        if slot < self.slot_count
            && (self.is_allocated(slot)
                || self
                    .cursor(cursors)
                    .is_some_and(|cursor| cursor.contains(self.base.addr().get() + offset)))
        {
            Some(self.slot(slot))
        } else {
            None
        }
    }

    /// Marks the slot for `walk`, returning whether it was already old or stays young this
    /// minor and whether the mark is new. Major walks read a new mark's age from its header.
    #[inline(always)]
    fn mark(&mut self, offset: usize, walk: Mark, age_leaves: bool) -> (bool, bool) {
        // Taking a cursor always puts its arena on the young list. If the last
        // sweep left no young survivors and no allocation has reused this arena
        // since, every child pointing here is old: no slot or bitmap access.
        if walk != Mark::Major && !self.young {
            return (true, false);
        }
        let slot = self.slot_of(offset);
        debug_assert!(
            offset.is_multiple_of(self.class.bytes())
                && slot < self.slot_count
                && self.is_allocated(slot),
            "marking offset {offset:#x}, which is not the start of an allocated slot"
        );
        let (word, bit) = (slot / 64, 1 << (slot % 64));
        if walk != Mark::Major && self.at(OLD, word) & bit != 0 {
            return (true, false);
        }
        let marks = self.at_mut(MARKS, word);
        if *marks & bit != 0 {
            return (false, false);
        }
        *marks |= bit;
        if walk == Mark::Minor {
            if age_leaves && self.at(REGISTERED, word) & bit == 0 {
                // SAFETY: this is a freshly marked allocated slot; the collector alone
                // writes its flags. Leave the side age clear to sweep it young.
                let header = unsafe { self.slot(slot).as_mut() };
                let flags = header.flags();
                if fresh_leaf(flags) {
                    header.set_flags(flags.with(GcFlags::AGED));
                    return (true, true);
                }
            }
            *self.at_mut(OLD, word) |= bit;
        }
        (false, true)
    }

    /// Sets the registration bit of the object starting at byte `offset`; true if it was
    /// clear.
    fn register(&mut self, offset: usize) -> bool {
        let slot = self.slot_of(offset);
        let (word, bit) = (slot / 64, 1 << (slot % 64));
        let registered = self.at_mut(REGISTERED, word);
        let fresh = *registered & bit == 0;
        *registered |= bit;
        fresh
    }

    /// Clears the registration bit of the object starting at byte `offset`.
    fn unregister(&mut self, offset: usize) {
        let slot = self.slot_of(offset);
        *self.at_mut(REGISTERED, slot / 64) &= !(1 << (slot % 64));
    }

    /// Whether the object at `offset` survives as marking stands: marked, or (`minor`) old.
    /// In a minor collection an arena off the young list holds only old objects.
    #[inline]
    fn survives(&self, offset: usize, minor: bool) -> bool {
        if minor && !self.young {
            return true;
        }
        let slot = self.slot_of(offset);
        let (word, bit) = (slot / 64, 1 << (slot % 64));
        (minor && self.at(OLD, word) & bit != 0) || self.at(MARKS, word) & bit != 0
    }

    /// Whether bit `offset / slot size` of bitmap `map` is set.
    fn bit(&self, map: usize, offset: usize) -> bool {
        let slot = self.slot_of(offset);
        self.at(map, slot / 64) & (1 << (slot % 64)) != 0
    }

    /// Frees every slot `scope` frees, in one pass over the bitmap words: hands each dead
    /// object whose kind has a release function to `release`, then clears its bits (with
    /// `poison` the freed slots are also filled with [`POISON`], else their bytes stay as they
    /// are), clears all marks and counts what the sweep kept, freed and promoted.
    ///
    /// A word's dead objects are released before any bit of that word changes; release
    /// functions read only the dying object (the [`crate::ReleaseFn`] contract), so other
    /// words may already be swept when they run.
    fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        let mut kept = 0;
        let mut freed = 0;
        let mut freed_old = 0;
        let mut promoted = 0;
        let mut retained_young = 0;
        for word in 0..self.word_count() {
            let (allocated, marks, old) = (
                self.at(ALLOCATED, word),
                self.at(MARKS, word),
                self.at(OLD, word),
            );
            let survivors = match scope {
                Scope::Young => marks | old,
                Scope::Full => marks,
            };
            debug_assert_eq!(
                self.at(FROZEN, word) & !survivors,
                0,
                "a frozen object was not kept"
            );
            let dead = allocated & !survivors;
            let released = self.at(RELEASE, word);
            for bit in Bits(dead & released) {
                release(self.slot(word * 64 + bit));
            }
            kept += survivors.count_ones() as usize;
            freed += dead.count_ones() as usize;
            // A minor never marks an already-old slot: marks with OLD are promotions;
            // other marks are ordinary survivors kept young or objects reached by rescue.
            match scope {
                Scope::Young => {
                    promoted += (marks & old).count_ones() as usize;
                    retained_young += (marks & !old).count_ones() as usize;
                }
                Scope::Full => {
                    promoted += (marks & !old).count_ones() as usize;
                    freed_old += (dead & old).count_ones() as usize;
                }
            }
            if poison {
                cold_path();
                for bit in Bits(dead) {
                    let slot = self.slot(word * 64 + bit).cast::<u8>();
                    // SAFETY: a dead object's slot, `class.bytes()` long inside the chunk; it
                    // was released above and nothing may refer to it any more.
                    unsafe { slot.as_ptr().write_bytes(POISON, self.class.bytes()) };
                }
            }
            *self.at_mut(ALLOCATED, word) = survivors;
            if scope == Scope::Full {
                *self.at_mut(OLD, word) = survivors;
            }
            *self.at_mut(REGISTERED, word) &= survivors;
            *self.at_mut(RELEASE, word) = released & survivors;
            *self.at_mut(MARKS, word) = 0;
        }
        let slot_size = self.class.bytes();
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

    /// [`Arenas::written_free_slot`] for this arena.
    ///
    /// Walks the free runs of each bitmap word and compares a whole run at once
    /// ([`untouched`]); only a run that fails is checked slot by slot.
    fn written_free_slot(&self, pending: &Range<usize>) -> Option<(usize, usize)> {
        let size = self.class.bytes();
        (0..self.word_count()).find_map(|word| {
            let mut free = self.free_bits(word) & !run_mask(pending, word);
            while free != 0 {
                let bit = free.trailing_zeros() as usize;
                let len = (free >> bit).trailing_ones() as usize;
                free &= !((u64::MAX >> (64 - len)) << bit);
                let start = self.slot(word * 64 + bit).cast::<u8>().as_ptr();
                // SAFETY: `len` free slots of this committed chunk: `len * size` readable
                // bytes that no object owns.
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

    /// The objects whose bits are set in every bitmap of `maps` and clear in every bitmap of
    /// `excluded`, in address order.
    fn objects_where<const N: usize, const M: usize>(
        &self,
        maps: [usize; N],
        excluded: [usize; M],
    ) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        (0..self.word_count()).flat_map(move |word| {
            let set = maps
                .iter()
                .fold(u64::MAX, |bits, &map| bits & self.at(map, word));
            let bits = excluded
                .iter()
                .fold(set, |bits, &map| bits & !self.at(map, word));
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Materializes the consumed prefix in its two side bitmaps.
    fn publish(&mut self, slots: &Range<usize>, release: Release) {
        if slots.is_empty() {
            return;
        }
        for word in slots.start / 64..=(slots.end - 1) / 64 {
            let mask = run_mask(slots, word);
            *self.at_mut(ALLOCATED, word) |= mask;
            if release == Release::Needed {
                *self.at_mut(RELEASE, word) |= mask;
            }
        }
    }

    /// All occupied slots, including those whose bits have not been materialized yet.
    fn objects(&self, pending: Range<usize>) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        (0..self.word_count()).flat_map(move |word| {
            let bits = self.at(ALLOCATED, word) | run_mask(&pending, word);
            Bits(bits).map(move |bit| self.slot(word * 64 + bit))
        })
    }

    /// Makes every young object old; counts them as promoted.
    fn promote(&mut self) -> Census {
        let mut promoted = 0;
        for word in 0..self.word_count() {
            let allocated = self.at(ALLOCATED, word);
            promoted += (allocated & !self.at(OLD, word)).count_ones() as usize;
            *self.at_mut(OLD, word) = allocated;
        }
        self.young = false;
        Census {
            promoted_objects: promoted,
            promoted_bytes: promoted * self.class.bytes(),
            ..Census::default()
        }
    }

    /// Freezes every allocated object and returns how many objects are frozen.
    fn freeze(&mut self) -> usize {
        let words = self.words;
        self.bits
            .copy_within(ALLOCATED * words..(ALLOCATED + 1) * words, FROZEN * words);
        self.bitmap(FROZEN)
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// Unfreezes every object.
    fn unfreeze(&mut self) {
        let words = self.words;
        self.bits[FROZEN * words..(FROZEN + 1) * words].fill(0);
    }

    /// Unmarks every object.
    fn clear_marks(&mut self) {
        let words = self.words;
        self.bits[MARKS * words..(MARKS + 1) * words].fill(0);
    }
}

/// Tags a `*mut GtChunk` pointer with bit 0 for storage in [`Arenas::table`].
#[inline(always)]
fn tag_gt_chunk(chunk: *mut GtChunk) -> *mut Arena {
    debug_assert_eq!(chunk.addr() & 1, 0);
    chunk.map_addr(|a| a | 1).cast::<Arena>()
}

/// Extracts `*mut GtChunk` if `entry` is a tagged Green Tea chunk pointer.
#[inline(always)]
pub fn untag_gt_chunk(entry: *mut Arena) -> Option<*mut GtChunk> {
    (!entry.is_null() && (entry.addr() & 1) != 0)
        .then(|| entry.map_addr(|a| a & !1).cast::<GtChunk>())
}

/// Extracts `*mut Arena` if `entry` is an untagged non-null medium arena pointer.
#[inline(always)]
fn untag_medium_arena(entry: *mut Arena) -> Option<*mut Arena> {
    (!entry.is_null() && (entry.addr() & 1) == 0).then_some(entry)
}

/// Result of Green Tea discovery for one pointer edge during serial `Mark::Major`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GtMajorEdge {
    /// Not in a Green Tea chunk (medium arena or large object; defer to `medium_work`).
    NonGt,
    /// Already seen.
    Skip,
    /// Already-old `noscan` leaf: marked black with zero object access.
    NoscanOld,
    /// Fresh young `noscan` leaf: marked black; caller promotes header flags.
    NoscanYoung,
    /// Newly seen in an already-queued scannable span.
    GtMarked,
    /// Newly seen in the currently hot span (drain intra-span).
    GtSelfHit,
    /// Newly seen in an unqueued scannable span; push to `SpanQueue`.
    GtEnqueue(NonNull<GtSpan>),
}

/// Result of direct single-pass DFS marking during `Mark::Minor` / `Mark::Rescue`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MinorEdge {
    /// Outside the arena reservation (caller checks large objects).
    Outside,
    /// Already old or already seen.
    Skip,
    /// Fresh young `noscan` leaf promoted immediately (only write `OLD | WATCH`).
    NoscanPromoted,
    /// Newly marked arena/span object (`aged` is true if leaf aging kept it young).
    Fresh { aged: bool },
}

/// Read-only view of `Arenas` lent to parallel STW major-marking workers.
#[derive(Clone, Copy)]
pub struct ParallelArenaView {
    region_addr: usize,
    table_ptr: *const *mut Arena,
    table_len: usize,
}

// SAFETY: only accessed during stop-the-world parallel marking while `Arenas::table` is
// immutable and `GtChunk` atomic bitmaps handle concurrent updates safely.
unsafe impl Send for ParallelArenaView {}
// SAFETY: same as `Send`.
unsafe impl Sync for ParallelArenaView {}

impl ParallelArenaView {
    /// Lock-free parallel Green Tea edge discovery. Returns `None` if `addr` is not in a
    /// Green Tea chunk (medium arena or large object: defer to serial/medium queue).
    #[inline(always)]
    pub(crate) fn mark_gt_parallel(&self, addr: usize) -> Option<ParallelMark> {
        let offset = addr.wrapping_sub(self.region_addr);
        let chunk_idx = offset >> ARENA_SHIFT;
        if chunk_idx >= self.table_len {
            return None;
        }
        // SAFETY: `chunk_idx < self.table_len` in the immutable table slice.
        let entry = unsafe { *self.table_ptr.add(chunk_idx) };
        let gt_ptr = untag_gt_chunk(entry)?;
        // SAFETY: `gt_ptr` points to a live `GtChunk` owned by `Arenas`.
        let gt = unsafe { &*gt_ptr };
        let sub = (offset & (ARENA_SIZE - 1)) >> SPAN_SHIFT;
        Some(gt.mark_seen_parallel(sub, offset & (SPAN_SIZE - 1)))
    }
}

/// Location of an address inside [`Arenas`].
#[derive(Clone, Copy)]
enum Located {
    /// Active `8 KiB` Green Tea span and byte offset within it (`< SPAN_SIZE`).
    Gt(*mut GtSpan, usize),
    /// Active `256 KiB` medium arena and byte offset within it (`< ARENA_SIZE`).
    Medium(*mut Arena, usize),
    /// Inside the reservation, but in an inactive chunk or inactive sub-span.
    Inactive,
}

/// The arena reservation and the descriptor of every chunk in use.
pub struct Arenas {
    /// Taken by [`Drop`] when the reservation goes back to [`SPARES`].
    region: ManuallyDrop<Mapping>,
    /// Whether the reservation goes back to [`SPARES`] on drop ([`Self::recycled`]).
    recycle: bool,
    /// Chunks the reservation holds.
    chunk_capacity: usize,
    /// Exclusive end of the last fresh commit; `[table.len(), committed_end)` is unused
    /// and writable. Recycled chunks below `table.len()` are tracked separately.
    committed_end: usize,
    /// Descriptor per `256 KiB` chunk, indexed by chunk number:
    /// - null: inactive chunk;
    /// - bit 0 = 1: tagged `*mut GtChunk` (`Box::into_raw`, 32 × 8 KiB Green Tea spans);
    /// - bit 0 = 0 (non-null): `*mut Arena` (`Box::into_raw`, medium `640..=8192 B` arena).
    table: Vec<*mut Arena>,
    /// Green Tea chunks that may have free `8 KiB` sub-spans (`0 < active < u32::MAX`).
    gt_partial: Vec<usize>,
    /// `256 KiB` chunks currently open (medium arenas + Green Tea chunks with >= 1 active span).
    open: usize,
    /// Decommitted chunks below `table.len()`, reusable by any class.
    free_chunks: Vec<usize>,
    /// Committed chunks below `table.len()` holding a dropped heap's stale bytes, reusable
    /// by any class without a page fault ([`Self::recycled`]).
    spare_chunks: Vec<usize>,
    /// Empty committed medium chunks with recycled `Box<Arena>` descriptors.
    #[expect(clippy::vec_box, reason = "recycle the descriptor allocation as well as its bitmaps")]
    cached_chunks: Vec<Box<Arena>>,
    /// Empty committed Green Tea chunks with recycled `Box<GtChunk>` descriptors.
    cached_gt_chunks: Vec<Box<GtChunk>>,
    /// Per space, class and occupancy band ([`Arena::band`]), medium arenas with free slots.
    available: [[[Vec<usize>; BANDS]; CLASS_COUNT]; SPACES],
    /// Per space, Green Tea class (`0..GT_CLASS_COUNT`) and band, `8 KiB` spans with free slots.
    gt_available: [[[Vec<NonNull<GtSpan>>; BANDS]; GT_CLASS_COUNT]; SPACES],
    /// 4-bit non-empty-band bitmask per `(space, class)` for O(1) `take_listed_gt` miss checks.
    gt_avail_mask: [[u8; GT_CLASS_COUNT]; SPACES],
    /// Bytes of the free slots in the listed arenas/spans of the dense bands.
    dense_free: usize,
    /// Medium arenas that may hold young objects.
    young: Vec<usize>,
    /// Green Tea `256 KiB` chunks with `young_mask != 0` (~8 chunks per 2 MiB nursery).
    young_gt_chunks: Vec<*mut GtChunk>,
}

impl Arenas {
    /// Reserves `bytes` of address space (rounded up to whole arenas, at least one).
    pub fn reserve(bytes: usize) -> Result<Self, HeapError> {
        let bytes = bytes
            .max(ARENA_SIZE)
            .checked_next_multiple_of(ARENA_SIZE)
            .ok_or(HeapError::TooLarge { bytes })?;
        let region =
            Mapping::map_growable(bytes.min(INITIAL_MAPPED), bytes, ARENA_SIZE, Access::Reserved)?;
        Ok(Self::adopt(Spare {
            region,
            used: 0,
            committed_end: 0,
            free_chunks: Vec::new(),
            dirty_chunks: Vec::new(),
        }))
    }

    /// Like [`Self::reserve`], but takes a dropped recycling heap's reservation of the same
    /// size from [`SPARES`] when there is one, its used chunks still committed and holding
    /// stale bytes, and gives the reservation back there on drop.
    pub fn recycled(bytes: usize) -> Result<Self, HeapError> {
        let rounded = bytes
            .max(ARENA_SIZE)
            .checked_next_multiple_of(ARENA_SIZE)
            .ok_or(HeapError::TooLarge { bytes })?;
        let spare = {
            let mut spares = SPARES.lock().unwrap_or_else(PoisonError::into_inner);
            let found = spares
                .iter()
                .rposition(|spare| spare.region.claimed() == rounded);
            found.map(|index| spares.swap_remove(index))
        };
        let mut arenas = match spare {
            Some(spare) => Self::adopt(spare),
            None => Self::reserve(rounded)?,
        };
        arenas.recycle = true;
        Ok(arenas)
    }

    fn adopt(spare: Spare) -> Self {
        Self {
            chunk_capacity: spare.region.claimed() / ARENA_SIZE,
            region: ManuallyDrop::new(spare.region),
            recycle: false,
            committed_end: spare.committed_end,
            table: vec![ptr::null_mut(); spare.used],
            gt_partial: Vec::new(),
            open: 0,
            free_chunks: spare.free_chunks,
            spare_chunks: spare.dirty_chunks,
            cached_chunks: Vec::new(),
            cached_gt_chunks: Vec::new(),
            available: [const { [const { [const { Vec::new() }; BANDS] }; CLASS_COUNT] }; SPACES],
            gt_available: [const { [const { [const { Vec::new() }; BANDS] }; GT_CLASS_COUNT] };
                SPACES],
            gt_avail_mask: [[0; GT_CLASS_COUNT]; SPACES],
            dense_free: 0,
            young: Vec::new(),
            young_gt_chunks: Vec::new(),
        }
    }

    /// Read-only view for parallel stop-the-world major marking workers.
    pub(crate) fn parallel_view(&self) -> ParallelArenaView {
        ParallelArenaView {
            region_addr: self.region.addr(),
            table_ptr: self.table.as_ptr(),
            table_len: self.table.len(),
        }
    }

    /// Whether chunks inherited from a dropped heap still hold its stale bytes.
    pub const fn has_spare_chunks(&self) -> bool {
        !self.spare_chunks.is_empty()
    }

    /// Fills the chunks inherited from a dropped heap with [`POISON`], as a poisoning sweep
    /// leaves the chunks it caches.
    pub fn poison_spare_chunks(&mut self) {
        for &chunk in &self.spare_chunks {
            // SAFETY: a spare chunk is committed, inside the reservation, and holds no object.
            unsafe {
                self.region
                    .base()
                    .add(chunk * ARENA_SIZE)
                    .as_ptr()
                    .write_bytes(POISON, ARENA_SIZE);
            }
        }
    }

    /// Locates `addr` inside the reservation: returns `None` outside the reservation, or
    /// [`Located`] inside it.
    #[inline]
    fn locate(&self, addr: usize) -> Option<Located> {
        let offset = addr.wrapping_sub(self.region.addr());
        if offset >= self.region.size() {
            return None;
        }
        let chunk = offset >> ARENA_SHIFT;
        let entry = self.table.get(chunk).copied().unwrap_or(ptr::null_mut());
        if let Some(gt_ptr) = untag_gt_chunk(entry) {
            // SAFETY: tagged table entry points to a live `Box<GtChunk>`.
            let gt = unsafe { &*gt_ptr };
            let sub = (offset & (ARENA_SIZE - 1)) >> SPAN_SHIFT;
            if (gt.active & (1_u32 << sub)) == 0 {
                return Some(Located::Inactive);
            }
            // SAFETY: `sub < 32`, inside `gt.spans`.
            let span = unsafe { ptr::addr_of_mut!((*gt_ptr).spans[sub]) };
            Some(Located::Gt(span, offset & (SPAN_SIZE - 1)))
        } else if !entry.is_null() {
            Some(Located::Medium(entry, offset & (ARENA_SIZE - 1)))
        } else {
            Some(Located::Inactive)
        }
    }

    /// The reservation's addresses: every arena object lies inside.
    pub fn span(&self) -> Range<usize> {
        self.region.addr()..self.region.addr() + self.region.size()
    }

    /// Publishes the consumed part of `cursor` before anyone changes its allocation bits.
    pub fn publish(&self, cursor: &mut Cursor) {
        if cursor.settled != cursor.top {
            if let Some(span_ptr) = cursor.gt_span() {
                // SAFETY: one mutator owns the live cursor and its `GtSpan`.
                let span = unsafe { &mut *span_ptr };
                debug_assert!(untag_gt_chunk(self.table[span.chunk()]).is_some());
                span.publish(&cursor.pending_gt(span), cursor.release);
            } else {
                // SAFETY: one mutator owns the live cursor and its descriptor.
                let arena = unsafe { &mut *cursor.arena };
                debug_assert_eq!(self.table[arena.chunk], cursor.arena);
                arena.publish(&cursor.pending(arena), cursor.release);
            }
            cursor.settled = cursor.top;
        }
    }

    /// Reclaims an unpublished slot, returning its size, age, freeze bit and cursor reuse;
    /// with `poison` the slot is filled with [`POISON`], as a sweep fills what it frees.
    ///
    /// # Safety
    /// `addr` starts a live unpublished arena object and `cursors` belong to this heap.
    pub unsafe fn discard(
        &mut self,
        addr: usize,
        cursors: &mut SharedCursors,
        noscan: &mut NoscanCursors,
        reuse: bool,
        poison: bool,
    ) -> (usize, bool, bool, bool) {
        match self.locate(addr).expect("an arena object") {
            Located::Gt(span_ptr, span_offset) => {
                // SAFETY: the address denotes a live Green Tea span object.
                let span = unsafe { &mut *span_ptr };
                let slot = span.slot_of(span_offset);
                let word = slot >> 6;
                let bit = 1_u64 << (slot & 63);
                debug_assert_eq!(span.slot(slot).addr().get(), addr);
                let cursor = match span.space() {
                    Space::Shared => cursors
                        .iter_mut()
                        .map(|classes| &mut classes[span.class().index()])
                        .find(|cursor| cursor.is_gt_span(span)),
                    Space::Noscan => {
                        let c = &mut noscan[span.class().index()];
                        c.is_gt_span(span).then_some(c)
                    }
                    Space::Functions => panic!("a discarded object is no function"),
                };
                if let Some(cursor) = cursor.as_deref() {
                    span.publish(&cursor.pending_gt(span), cursor.release);
                }
                let (old, frozen) = span.discard_slot(slot, poison);
                let mut reissued = false;
                if let Some(cursor) = cursor {
                    cursor.settled = cursor.top;
                    if reuse && cursor.top.addr() != 0 && addr + span.slot_size() == cursor.top.addr()
                    {
                        cursor.top = span.slot(slot).cast::<u8>().as_ptr();
                        cursor.settled = cursor.top;
                        reissued = true;
                    } else if reuse && !cursor.alloc_word.is_null() && cursor.word == word {
                        cursor.free |= bit;
                        reissued = true;
                    } else {
                        cursor.next_word = cursor.next_word.min(word);
                    }
                }
                (span.slot_size(), old, frozen, reissued)
            }
            Located::Medium(arena, offset) => {
                // SAFETY: the address denotes a live arena object.
                let entry = unsafe { &mut *arena };
                let slot = entry.slot_of(offset);
                let word = slot / 64;
                let bit = 1 << (slot % 64);
                debug_assert_eq!(entry.slot(slot).addr().get(), addr);
                debug_assert_eq!(entry.space, Space::Shared, "a discarded object is no function");
                let cursor = cursors
                    .iter_mut()
                    .map(|classes| &mut classes[entry.class.index()])
                    .find(|cursor| cursor.arena == arena);
                if let Some(cursor) = cursor.as_deref() {
                    entry.publish(&cursor.pending(entry), cursor.release);
                }
                debug_assert_ne!(entry.at(ALLOCATED, word) & bit, 0);
                debug_assert_eq!(entry.at(REGISTERED, word) & bit, 0);
                let old = entry.at(OLD, word) & bit != 0;
                let frozen = entry.at(FROZEN, word) & bit != 0;
                for map in [ALLOCATED, OLD, MARKS, FROZEN, RELEASE] {
                    *entry.at_mut(map, word) &= !bit;
                }
                if poison {
                    // SAFETY: the relinquished object's slot, `class.bytes()` long inside the chunk.
                    unsafe {
                        entry
                            .slot(slot)
                            .cast::<u8>()
                            .as_ptr()
                            .write_bytes(POISON, entry.class.bytes());
                    }
                }
                let mut reissued = false;
                if let Some(cursor) = cursor {
                    cursor.settled = cursor.top;
                    if reuse
                        && cursor.top.addr() != 0
                        && addr + entry.class.bytes() == cursor.top.addr()
                    {
                        cursor.top = entry.slot(slot).cast::<u8>().as_ptr();
                        cursor.settled = cursor.top;
                        reissued = true;
                    } else if reuse && !cursor.alloc_word.is_null() && cursor.word == word {
                        cursor.free |= bit;
                        reissued = true;
                    } else {
                        cursor.next_word = cursor.next_word.min(word);
                    }
                }
                (entry.class.bytes(), old, frozen, reissued)
            }
            Located::Inactive => unreachable!("discarding an inactive slot"),
        }
    }

    /// The allocated arena object whose slot contains `addr`, if any.
    #[inline]
    pub fn object_containing(&self, addr: usize, cursors: Cursors<'_>) -> Option<NonNull<GcHeader>> {
        match self.locate(addr)? {
            Located::Gt(span, offset) => {
                // SAFETY: active `GtSpan` inside live `GtChunk`.
                unsafe { &*span }.object_containing(offset, cursors)
            }
            Located::Medium(arena, offset) => {
                // SAFETY: non-null table entries are live descriptors owned by this table.
                unsafe { &*arena }.object_containing(offset, cursors)
            }
            Located::Inactive => None,
        }
    }

    /// Green Tea edge discovery for serial `Mark::Major` on compact `GtChunk` side bitmaps.
    #[inline(always)]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "marking writes to the GtChunk side bitmaps this table owns"
    )]
    pub(crate) fn mark_gt_major(
        &mut self,
        addr: usize,
        current_span: Option<NonNull<GtSpan>>,
    ) -> GtMajorEdge {
        let offset = addr.wrapping_sub(self.region.addr());
        let Some(&entry) = self.table.get(offset >> ARENA_SHIFT) else {
            return GtMajorEdge::NonGt;
        };
        let Some(gt_ptr) = untag_gt_chunk(entry) else {
            return GtMajorEdge::NonGt;
        };
        let sub = (offset & (ARENA_SIZE - 1)) >> SPAN_SHIFT;
        // SAFETY: `gt_ptr` points to a live `GtChunk` owned by `self.table`.
        let gt = unsafe { &mut *gt_ptr };
        debug_assert_ne!(
            gt.active & (1_u32 << sub),
            0,
            "{addr:#x} points into an inactive Green Tea sub-span"
        );
        let span_ptr = ptr::from_mut(&mut gt.spans[sub]);
        let is_current = current_span.is_some_and(|cur| cur.as_ptr() == span_ptr);
        match gt.mark_seen_major(sub, offset & (SPAN_SIZE - 1), is_current) {
            SpanMark::AlreadySeen => GtMajorEdge::Skip,
            SpanMark::NoscanOld => GtMajorEdge::NoscanOld,
            SpanMark::NoscanYoung => GtMajorEdge::NoscanYoung,
            SpanMark::MarkedOnly => {
                if is_current {
                    GtMajorEdge::GtSelfHit
                } else {
                    GtMajorEdge::GtMarked
                }
            }
            SpanMark::EnqueueSpan => {
                // SAFETY: `span_ptr` points to `gt.spans[sub]`.
                GtMajorEdge::GtEnqueue(unsafe { NonNull::new_unchecked(span_ptr) })
            }
        }
    }

    /// Direct single-pass DFS marking for `Mark::Minor` / `Mark::Rescue` across both `GtChunk`
    /// spans and medium arenas (zero `SpanQueue` overhead on small L2-resident nurseries).
    #[inline(always)]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "marking writes to the chunk/arena descriptors this table owns"
    )]
    pub(crate) fn mark_direct_minor(
        &mut self,
        addr: usize,
        walk: Mark,
        age_leaves: bool,
    ) -> MinorEdge {
        let offset = addr.wrapping_sub(self.region.addr());
        let Some(&entry) = self.table.get(offset >> ARENA_SHIFT) else {
            return if offset < self.region.size() {
                MinorEdge::Skip
            } else {
                MinorEdge::Outside
            };
        };
        if let Some(gt_ptr) = untag_gt_chunk(entry) {
            let sub = (offset & (ARENA_SIZE - 1)) >> SPAN_SHIFT;
            // SAFETY: `gt_ptr` points to a live `GtChunk` owned by `self.table`.
            let gt = unsafe { &mut *gt_ptr };
            return match gt.mark_direct_minor(sub, offset & (SPAN_SIZE - 1), walk, age_leaves) {
                DirectMark::Skip => MinorEdge::Skip,
                DirectMark::NoscanPromoted => MinorEdge::NoscanPromoted,
                DirectMark::Fresh { aged } => MinorEdge::Fresh { aged },
            };
        }
        // SAFETY: non-null non-tagged entries are live medium `Arena` descriptors.
        if let Some(arena) = unsafe { entry.as_mut() } {
            let (old, fresh) = arena.mark(offset & (ARENA_SIZE - 1), walk, age_leaves);
            return if fresh {
                MinorEdge::Fresh { aged: old }
            } else {
                MinorEdge::Skip
            };
        }
        MinorEdge::Skip
    }

    /// Marks an object in a medium `256 KiB` arena (`640..=8192 B`); returns `None` outside
    /// the reservation so the caller checks large objects.
    #[inline]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "marking writes to the arena descriptors this table owns"
    )]
    pub(crate) fn mark_medium(
        &mut self,
        addr: usize,
        walk: Mark,
        age_leaves: bool,
    ) -> Option<(bool, bool)> {
        let offset = addr.wrapping_sub(self.region.addr());
        let entry = self
            .table
            .get(offset >> ARENA_SHIFT)
            .copied()
            .unwrap_or(ptr::null_mut());
        debug_assert!(untag_gt_chunk(entry).is_none(), "GT chunk routed to mark_medium");
        // SAFETY: non-null untagged table entries are live medium `Arena` descriptors.
        if let Some(arena) = unsafe { entry.as_mut() } {
            return Some(arena.mark(offset & (ARENA_SIZE - 1), walk, age_leaves));
        }
        let inside = offset < self.region.size();
        debug_assert!(!inside, "{addr:#x} points into a chunk that is not an arena");
        inside.then_some((false, false))
    }

    #[cfg(test)]
    fn mark(&mut self, addr: usize, walk: Mark, age_leaves: bool) -> Option<(bool, bool)> {
        if walk != Mark::Major {
            return match self.mark_direct_minor(addr, walk, age_leaves) {
                MinorEdge::Outside => None,
                MinorEdge::Skip => Some((false, false)),
                MinorEdge::NoscanPromoted => Some((false, true)),
                MinorEdge::Fresh { aged } => Some((aged, true)),
            };
        }
        match self.mark_gt_major(addr, None) {
            GtMajorEdge::NonGt => self.mark_medium(addr, walk, age_leaves),
            GtMajorEdge::Skip => Some((false, false)),
            GtMajorEdge::NoscanOld
            | GtMajorEdge::NoscanYoung
            | GtMajorEdge::GtMarked
            | GtMajorEdge::GtSelfHit
            | GtMajorEdge::GtEnqueue(_) => Some((false, true)),
        }
    }

    /// Makes a marked survivor old when the minor cannot retain its incoming remembered edges.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "promotion writes to the arena descriptors this table owns"
    )]
    pub(crate) fn promote_kept(&mut self, addr: usize) -> bool {
        let Some(loc) = self.locate(addr) else {
            return false;
        };
        match loc {
            Located::Gt(span, offset) => {
                // SAFETY: active `GtSpan` owned by this table.
                unsafe { &mut *span }.promote_kept(offset);
                true
            }
            Located::Medium(arena, offset) => {
                // SAFETY: live descriptor owned by this table.
                let arena = unsafe { &mut *arena };
                debug_assert!(arena.bit(MARKS, offset) && !arena.bit(OLD, offset));
                let slot = arena.slot_of(offset);
                *arena.at_mut(OLD, slot / 64) |= 1 << (slot % 64);
                true
            }
            Located::Inactive => panic!("a kept arena object in an inactive slot"),
        }
    }

    /// Records that the arena object starting at `addr` is registered for finalization:
    /// `Some(true)` the first time, `Some(false)` after, `None` outside the reservation.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "registration writes to the arena descriptors this table owns"
    )]
    pub fn register(&mut self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &mut *span }.register(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &mut *arena }.register(offset),
            Located::Inactive => false,
        })
    }

    /// Clears the finalization registration of the arena object starting at `addr`; false
    /// outside the reservation.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "registration writes to the arena descriptors this table owns"
    )]
    pub fn unregister(&mut self, addr: usize) -> bool {
        let Some(loc) = self.locate(addr) else {
            return false;
        };
        match loc {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &mut *span }.unregister(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &mut *arena }.unregister(offset),
            Located::Inactive => {}
        }
        true
    }

    /// Whether the arena object starting at `addr` is registered for finalization; `None`
    /// outside the reservation.
    pub fn is_registered(&self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.is_registered(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.bit(REGISTERED, offset),
            Located::Inactive => false,
        })
    }

    /// Slot size of the arena object starting at `addr`; `None` outside the reservation or in
    /// an inactive chunk/span.
    pub fn capacity(&self, addr: usize) -> Option<usize> {
        match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, _) => Some(unsafe { &*span }.slot_size()),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, _) => Some(unsafe { &*arena }.class.bytes()),
            Located::Inactive => None,
        }
    }

    /// Whether the arena object starting at `addr` survives as marking stands: marked (`seen`),
    /// or with `minor` (a minor collection, never during a major cycle) old.
    #[inline]
    pub fn survives(&self, addr: usize, minor: bool) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.survives(offset, minor),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.survives(offset, minor),
            Located::Inactive => false,
        })
    }

    /// Whether the arena object starting at `addr` is marked (`seen`); `None` outside the
    /// reservation.
    pub fn is_marked(&self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.is_seen(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.bit(MARKS, offset),
            Located::Inactive => false,
        })
    }

    /// Whether the arena object starting at `addr` is fully scanned (black: `scanned` for
    /// Green Tea spans, `MARKS` for medium arenas); `None` outside the reservation.
    pub fn is_black(&self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.is_scanned(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.bit(MARKS, offset),
            Located::Inactive => false,
        })
    }

    /// Whether the arena object starting at `addr` is old; `None` outside the reservation.
    pub fn is_old(&self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.is_old(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.bit(OLD, offset),
            Located::Inactive => false,
        })
    }

    /// [`Self::is_old`] for a minor collection's root filter, answered from the span/arena
    /// metadata alone when it holds no young object.
    #[inline]
    pub fn is_old_outside_major(&self, addr: usize) -> Option<bool> {
        match self.locate(addr)? {
            Located::Gt(span, offset) => {
                // SAFETY: active `GtSpan` owned by this table.
                let span = unsafe { &*span };
                Some(!span.is_young() || span.is_old(offset))
            }
            Located::Medium(arena, offset) => {
                // SAFETY: live descriptor owned by this table.
                let arena = unsafe { &*arena };
                Some(!arena.young || arena.bit(OLD, offset))
            }
            Located::Inactive => None,
        }
    }

    /// Whether the arena object starting at `addr` is frozen; `None` outside the reservation.
    pub fn is_frozen(&self, addr: usize) -> Option<bool> {
        Some(match self.locate(addr)? {
            // SAFETY: active `GtSpan` owned by this table.
            Located::Gt(span, offset) => unsafe { &*span }.is_frozen(offset),
            // SAFETY: live descriptor owned by this table.
            Located::Medium(arena, offset) => unsafe { &*arena }.bit(FROZEN, offset),
            Located::Inactive => false,
        })
    }

    /// Points an exhausted `cursor` of `space` at up to `max_slots` free slots: further
    /// slots of its current span/arena, then a listed span/arena with room, then a fresh one.
    pub fn refill(
        &mut self,
        cursor: &mut Cursor,
        space: Space,
        class: SizeClass,
        max_slots: usize,
        release: Release,
    ) -> Result<(), HeapError> {
        debug_assert_eq!(cursor.held(), 0);
        debug_assert_ne!(max_slots, 0);
        if class.is_green_tea() {
            return self.refill_gt(cursor, space, class, max_slots, release);
        }
        loop {
            if let Some(arena) = cursor.medium_arena() {
                // SAFETY: a cursor's arena is a live descriptor owned by this table.
                let arena = unsafe { &*arena };
                if let Some((word, free)) = arena.next_free_word(cursor.next_word) {
                    let slots = arena.free_run(word, free, max_slots);
                    if slots.len() < 8
                        && slots.len() < max_slots
                        && slots.len() < free.count_ones() as usize
                    {
                        cursor.open_sparse(word, free, max_slots, release);
                    } else {
                        cursor.open(arena, &slots, release);
                    }
                    return Ok(());
                }
            }
            let arena = match self.take_listed(space, class) {
                Some(arena) => arena,
                None => self.open_arena(space, class)?.as_ptr(),
            };
            // SAFETY: the arena is a live descriptor owned by this table.
            unsafe {
                if !(*arena).young {
                    (*arena).young = true;
                    self.young.push((*arena).chunk);
                }
            }
            cursor.arena = arena;
            cursor.next_word = 0;
        }
    }

    /// Refills a cursor for a Green Tea small size class (`<= 512 B`) from `8 KiB` spans.
    fn refill_gt(
        &mut self,
        cursor: &mut Cursor,
        space: Space,
        class: SizeClass,
        max_slots: usize,
        release: Release,
    ) -> Result<(), HeapError> {
        loop {
            if let Some(span_ptr) = cursor.gt_span() {
                // SAFETY: a cursor's span is an active `GtSpan` inside a live `GtChunk`.
                let span = unsafe { &*span_ptr };
                if cursor.next_word < span.word_count()
                    && let Some((word, free)) = span.next_free_word(cursor.next_word)
                {
                    let slots = span.free_run(word, free, max_slots);
                    if slots.len() < 8
                        && slots.len() < max_slots
                        && slots.len() < free.count_ones() as usize
                    {
                        cursor.open_sparse_gt(word, free, max_slots, release);
                    } else {
                        cursor.open_gt(span, &slots, release);
                    }
                    return Ok(());
                }
            }
            let (mut span_ptr, fresh) = match self.take_listed_gt(space, class) {
                Some(span) => (span, false),
                None => (self.open_gt_span(space, class)?, true),
            };
            // SAFETY: the span is active and owned by this table.
            let span = unsafe { span_ptr.as_mut() };
            if !span.is_young() {
                span.set_young(true);
                let chunk_ptr = span.chunk_ptr();
                // SAFETY: `chunk_ptr` is a live `Box<GtChunk>` owned by `self.table`.
                let gt = unsafe { &mut *chunk_ptr };
                if !gt.in_young_list {
                    gt.in_young_list = true;
                    self.young_gt_chunks.push(chunk_ptr);
                }
            }
            cursor.set_gt_span(span_ptr.as_ptr());
            if fresh {
                let count = span.slot_count().min(max_slots);
                cursor.open_gt(span, &(0..count), release);
                return Ok(());
            }
            cursor.next_word = 0;
        }
    }

    /// Takes a listed `8 KiB` Green Tea span of `(space, class)` if sparse or past `HOLE_SHARE`.
    #[inline]
    fn take_listed_gt(&mut self, space: Space, class: SizeClass) -> Option<NonNull<GtSpan>> {
        let mask = self.gt_avail_mask[space as usize][class.index()];
        if mask == 0 {
            return None;
        }
        let sparse_mask = mask & ((1_u8 << SPARSE_BANDS) - 1);
        let band = if sparse_mask != 0 {
            sparse_mask.trailing_zeros() as usize
        } else if self.dense_free.saturating_mul(HOLE_SHARE) <= self.committed_bytes() {
            return None;
        } else {
            mask.trailing_zeros() as usize
        };
        let span = *self.gt_available[space as usize][class.index()][band].last()?;
        self.unlist_gt(span);
        Some(span)
    }

    /// Removes `span` from `gt_available` if listed.
    fn unlist_gt(&mut self, mut span_ptr: NonNull<GtSpan>) {
        // SAFETY: `span_ptr` is an active `GtSpan` owned by this table.
        let span = unsafe { span_ptr.as_mut() };
        let Some(index) = span.avail_index() else {
            return;
        };
        span.set_avail_index(None);
        let band = span.band();
        if band >= SPARSE_BANDS {
            self.dense_free -= span.listed_free() * span.slot_size();
        }
        let s = span.space() as usize;
        let c = span.class().index();
        let list = &mut self.gt_available[s][c][band];
        list.swap_remove(index);
        if let Some(moved) = list.get_mut(index) {
            // SAFETY: free lists hold distinct active spans.
            unsafe { moved.as_mut() }.set_avail_index(Some(index));
        } else if list.is_empty() {
            self.gt_avail_mask[s][c] &= !(1_u8 << band);
        }
    }

    /// Inserts unlisted `span` into `gt_available` with `free` free slots.
    fn list_gt(&mut self, mut span_ptr: NonNull<GtSpan>, free: usize) {
        // SAFETY: `span_ptr` is an active `GtSpan` owned by this table.
        let span = unsafe { span_ptr.as_mut() };
        span.set_listed_free(free);
        let band = span.band();
        if band >= SPARSE_BANDS {
            self.dense_free += free * span.slot_size();
        }
        let s = span.space() as usize;
        let c = span.class().index();
        let list = &mut self.gt_available[s][c][band];
        span.set_avail_index(Some(list.len()));
        list.push(span_ptr);
        self.gt_avail_mask[s][c] |= 1_u8 << band;
    }

    /// Allocates and initializes a fresh `8 KiB` Green Tea span for `(space, class)`.
    fn open_gt_span(
        &mut self,
        space: Space,
        class: SizeClass,
    ) -> Result<NonNull<GtSpan>, HeapError> {
        // First try an already-committed GT chunk with a free 8 KiB sub-span.
        while let Some(&chunk) = self.gt_partial.last() {
            let Some(gt_ptr) = untag_gt_chunk(self.table[chunk]) else {
                self.gt_partial.pop();
                continue;
            };
            // SAFETY: tagged entry points to a live `Box<GtChunk>`.
            let gt = unsafe { &mut *gt_ptr };
            if gt.active == ALL_SPANS_MASK {
                self.gt_partial.pop();
                continue;
            }
            let sub = (!gt.active).trailing_zeros() as usize;
            let span_ptr = gt.open_span(sub, class, space);
            if gt.active == ALL_SPANS_MASK {
                self.gt_partial.pop();
            }
            return Ok(span_ptr);
        }
        // Otherwise claim a fresh 256 KiB chunk with a `Box<GtChunk>` descriptor.
        let mut gt_box = if let Some(mut cached) = self.cached_gt_chunks.pop() {
            let chunk = cached.chunk_index();
            // SAFETY: cached chunk is committed inside the reservation.
            let base = unsafe { self.region.base().add(chunk * ARENA_SIZE) };
            cached.reset(base, chunk);
            cached
        } else {
            let chunk = self.claim_raw_chunk()?;
            // SAFETY: `chunk` is committed inside the reservation.
            let base = unsafe { self.region.base().add(chunk * ARENA_SIZE) };
            GtChunk::new(base, chunk)
        };
        let chunk = gt_box.chunk_index();
        let span_ptr = gt_box.open_span(0, class, space);
        let tagged = tag_gt_chunk(Box::into_raw(gt_box));
        if chunk == self.table.len() {
            self.table.push(tagged);
        } else {
            self.table[chunk] = tagged;
        }
        self.open += 1;
        self.gt_partial.push(chunk);
        Ok(span_ptr)
    }

    /// Claims one committed `256 KiB` chunk index (without creating a descriptor).
    fn claim_raw_chunk(&mut self) -> Result<usize, HeapError> {
        if let Some(gt) = self.cached_gt_chunks.pop() {
            return Ok(gt.chunk_index());
        }
        if let Some(arena) = self.cached_chunks.pop() {
            return Ok(arena.chunk);
        }
        if let Some(chunk) = self.spare_chunks.pop() {
            return Ok(chunk);
        }
        let chunk = match self.free_chunks.pop() {
            Some(chunk) => chunk,
            None if self.table.len() < self.chunk_capacity => self.table.len(),
            None => {
                return Err(HeapError::ReservationFull {
                    reserved: self.region.size(),
                });
            }
        };
        if chunk < self.table.len() {
            if let Err(error) = self.region.commit(chunk * ARENA_SIZE, ARENA_SIZE) {
                self.free_chunks.push(chunk);
                return Err(error);
            }
        } else if chunk == self.committed_end {
            let mut count = COMMIT_CHUNKS.min(self.chunk_capacity - chunk);
            if let Err(error) = self.map_through(chunk + count) {
                count = count.min((self.region.size() / ARENA_SIZE).saturating_sub(chunk));
                if count == 0 {
                    return Err(error);
                }
            }
            self.region.commit(chunk * ARENA_SIZE, count * ARENA_SIZE)?;
            self.committed_end += count;
        }
        Ok(chunk)
    }

    /// Closes an empty `8 KiB` Green Tea span; if its `256 KiB` chunk becomes completely empty,
    /// caches or decommits the chunk.
    fn close_gt_span(&mut self, span_ptr: NonNull<GtSpan>, cache_chunks: usize, poison: bool) {
        self.unlist_gt(span_ptr);
        // SAFETY: `span_ptr` is an active `GtSpan` with zero live objects.
        let (chunk, sub, span_base, gt_ptr) = unsafe {
            let span = span_ptr.as_ref();
            (span.chunk(), span.sub_index(), span.base(), span.chunk_ptr())
        };
        // SAFETY: `gt_ptr` is a live `Box<GtChunk>` owned by `self.table[chunk]`.
        let (was_full, next_active) = unsafe {
            let gt = &mut *gt_ptr;
            let was_full = gt.active == ALL_SPANS_MASK;
            gt.active &= !(1_u32 << sub);
            (was_full, gt.active)
        };
        if next_active == 0 {
            self.table[chunk] = ptr::null_mut();
            // SAFETY: `gt_ptr` came from `Box::into_raw` and was just removed from `self.table`.
            let gt_box = unsafe { Box::from_raw(gt_ptr) };
            self.open -= 1;
            if self.cached_chunks.len() + self.cached_gt_chunks.len() < cache_chunks {
                if poison {
                    // SAFETY: this committed chunk has no remaining objects or spans.
                    unsafe {
                        self.region
                            .base()
                            .add(chunk * ARENA_SIZE)
                            .as_ptr()
                            .write_bytes(POISON, ARENA_SIZE);
                    }
                }
                self.cached_gt_chunks.push(gt_box);
            } else {
                drop(gt_box);
                self.decommit_chunk(chunk);
            }
        } else {
            if poison {
                // SAFETY: inactive `8 KiB` span inside a committed GT chunk.
                unsafe {
                    span_base.as_ptr().write_bytes(POISON, SPAN_SIZE);
                }
            }
            if was_full {
                self.gt_partial.push(chunk);
            }
        }
    }

    /// Takes the listed arena of `class` that a cursor should fill next; `None` when an
    /// empty chunk is the better choice or nothing is listed.
    fn take_listed(&mut self, space: Space, class: SizeClass) -> Option<*mut Arena> {
        let lists = &self.available[space as usize][class.index()];
        let listed = |bands: &[Vec<usize>]| bands.iter().position(|list| !list.is_empty());
        let band = match listed(&lists[..SPARSE_BANDS]) {
            Some(band) => band,
            None if self.dense_free.saturating_mul(HOLE_SHARE) <= self.committed_bytes() => {
                return None;
            }
            None => SPARSE_BANDS + listed(&lists[SPARSE_BANDS..])?,
        };
        let arena = self.table[*lists[band].last()?];
        self.unlist(arena);
        Some(arena)
    }

    /// Takes `arena`, a live descriptor of this table, off its free-slot list, if listed.
    fn unlist(&mut self, arena: *mut Arena) {
        // SAFETY: the caller passes a live descriptor owned by this table and holds no
        // reference to it.
        let entry = unsafe { &mut *arena };
        let Some(index) = entry.available.take() else {
            return;
        };
        let band = entry.band();
        if band >= SPARSE_BANDS {
            self.dense_free -= entry.listed_free * entry.class.bytes();
        }
        let list = &mut self.available[entry.space as usize][entry.class.index()][band];
        list.swap_remove(index);
        if let Some(&moved) = list.get(index) {
            // SAFETY: the free lists contain distinct, live chunks.
            unsafe { (*self.table[moved]).available = Some(index) };
        }
    }

    /// Lists `arena`, a live unlisted descriptor of this table with `free` free slots.
    fn list(&mut self, arena: *mut Arena, free: usize) {
        // SAFETY: as in `unlist`.
        let entry = unsafe { &mut *arena };
        entry.listed_free = free;
        let band = entry.band();
        if band >= SPARSE_BANDS {
            self.dense_free += free * entry.class.bytes();
        }
        let list = &mut self.available[entry.space as usize][entry.class.index()][band];
        entry.available = Some(list.len());
        list.push(entry.chunk);
    }

    /// Reuses a committed empty chunk, or commits one, as a medium arena of `class`.
    fn open_arena(&mut self, space: Space, class: SizeClass) -> Result<NonNull<Arena>, HeapError> {
        let arena = if let Some(mut arena) = self.cached_chunks.pop() {
            if arena.class == class {
                arena.bits.fill(0);
                arena.young = false;
                arena.available = None;
                arena.space = space;
            } else {
                *arena = Arena::new(arena.base, arena.chunk, class, space);
            }
            arena
        } else {
            let chunk = self.claim_raw_chunk()?;
            // SAFETY: chunk < chunk_capacity, inside the reservation.
            let base = unsafe { self.region.base().add(chunk * ARENA_SIZE) };
            Box::new(Arena::new(base, chunk, class, space))
        };
        let chunk = arena.chunk;
        let arena = Box::into_raw(arena);
        if chunk == self.table.len() {
            self.table.push(arena);
        } else {
            self.table[chunk] = arena;
        }
        self.open += 1;
        // SAFETY: `Box::into_raw` never returns null.
        Ok(unsafe { NonNull::new_unchecked(arena) })
    }

    /// Caches the empty arena or returns its descriptor and committed pages.
    fn close_arena(&mut self, chunk: usize, cache_chunks: usize, poison: bool) {
        let arena = self.table[chunk];
        // A minor may empty a retained arena before a cursor reuses its free slots.
        self.unlist(arena);
        self.table[chunk] = ptr::null_mut();
        // SAFETY: the entry came from `Box::into_raw`, and it was just removed from the table.
        let descriptor = unsafe { Box::from_raw(arena) };
        self.open -= 1;
        if self.cached_chunks.len() + self.cached_gt_chunks.len() < cache_chunks {
            if poison {
                // SAFETY: this committed chunk has no remaining objects or descriptor.
                unsafe {
                    self.region
                        .base()
                        .add(chunk * ARENA_SIZE)
                        .as_ptr()
                        .write_bytes(POISON, ARENA_SIZE);
                }
            }
            self.cached_chunks.push(descriptor);
        } else {
            self.decommit_chunk(chunk);
        }
    }

    /// Returns committed empty chunks beyond `keep` to the system.
    pub fn trim_cache(&mut self, keep: usize) {
        while self.cached_chunks.len() + self.cached_gt_chunks.len() > keep {
            if let Some(gt) = self.cached_gt_chunks.pop() {
                let chunk = gt.chunk_index();
                drop(gt);
                self.decommit_chunk(chunk);
            } else if let Some(arena) = self.cached_chunks.pop() {
                self.decommit_chunk(arena.chunk);
            }
        }
    }

    /// Maps the reservation through its first `chunks` chunks (at most the capacity), so they
    /// can be committed: grows the mapped part in place to at least twice its size.
    ///
    /// # Errors
    /// The system's refusal, or [`HeapError::ReservationFull`] when a foreign mapping took
    /// the claimed range past the mapped part: the capacity then ends there.
    pub(crate) fn map_through(&mut self, chunks: usize) -> Result<(), HeapError> {
        let end = chunks * ARENA_SIZE;
        let mapped = self.region.size();
        if end <= mapped {
            return Ok(());
        }
        cold_path();
        let claimed = self.region.claimed();
        debug_assert!(end <= claimed, "chunk {chunks} past the reservation");
        let wanted = end.max(2 * mapped).min(claimed);
        // A refusal of the doubled size may still leave room for the chunks needed now.
        let grown = match self.region.grow(wanted, Access::Reserved) {
            Err(HeapError::Os { .. }) if wanted > end => self.region.grow(end, Access::Reserved),
            grown => grown,
        };
        grown.map_err(|error| {
            self.chunk_capacity = self.region.claimed() / ARENA_SIZE;
            match error {
                HeapError::AddressSpace { .. } => HeapError::ReservationFull {
                    reserved: self.region.size(),
                },
                error => error,
            }
        })
    }

    fn decommit_chunk(&mut self, chunk: usize) {
        self.region.decommit(chunk * ARENA_SIZE, ARENA_SIZE);
        self.free_chunks.push(chunk);
    }

    /// Bytes of arena memory committed, including cached empty and spare chunks.
    pub const fn committed_bytes(&self) -> usize {
        (self.open + self.cached_chunks.len() + self.cached_gt_chunks.len() + self.spare_chunks.len())
            * ARENA_SIZE
    }

    /// Per size class, the arenas/spans open and the bytes of their allocated slots.
    pub fn class_usage(&self, cursors: Cursors<'_>) -> [(usize, usize); CLASS_COUNT] {
        let mut usage = [(0, 0); CLASS_COUNT];
        for span in self.gt_spans() {
            let slots = span.allocated_count();
            let entry = &mut usage[span.class().index()];
            entry.0 += 1;
            let pending = span.pending(cursors).len();
            entry.1 += (slots + pending) * span.slot_size();
        }
        for arena in self.arenas() {
            let words = arena.words;
            let slots: usize = arena.bits[ALLOCATED * words..(ALLOCATED + 1) * words]
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum();
            let entry = &mut usage[arena.class.index()];
            entry.0 += 1;
            let pending = arena.pending(cursors).len();
            entry.1 += (slots + pending) * arena.class.bytes();
        }
        usage
    }

    /// Bytes of Rust-heap memory the arena bookkeeping holds: descriptors with their side
    /// bitmaps, the chunk table and the chunk lists.
    pub fn side_bytes(&self) -> usize {
        let descriptors: usize = self
            .arenas()
            .chain(self.cached_chunks.iter().map(Box::as_ref))
            .map(|arena| size_of::<Arena>() + arena.bits.len() * size_of::<u64>())
            .sum();
        let gt_chunks: usize = self
            .gt_chunks()
            .chain(self.cached_gt_chunks.iter().map(Box::as_ref))
            .map(GtChunk::side_bytes)
            .sum();
        let lists: usize = self.available.iter().flatten().flatten().map(Vec::capacity).sum::<usize>()
            + self.free_chunks.capacity()
            + self.cached_chunks.capacity()
            + self.cached_gt_chunks.capacity()
            + self.young.capacity()
            + self.gt_partial.capacity();
        let gt_lists: usize = self
            .gt_available
            .iter()
            .flatten()
            .flatten()
            .map(Vec::capacity)
            .sum::<usize>()
            + self.young_gt_chunks.capacity();
        descriptors
            + gt_chunks
            + self.table.capacity() * size_of::<*mut Arena>()
            + lists * size_of::<usize>()
            + gt_lists * size_of::<NonNull<GtSpan>>()
    }

    /// Frees every object `scope` frees, handing it to `release` first (and with `poison`
    /// filling its slot with [`POISON`] after). Empty spans/arenas close; up to `cache_chunks`
    /// empty chunks stay committed. Reset cursors before sweeping.
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        cache_chunks: usize,
        allow_parallel: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        self.trim_cache(cache_chunks);
        let mut young = mem::take(&mut self.young);
        let mut young_gt_chunks = mem::take(&mut self.young_gt_chunks);
        let slots = self.table.len();
        if scope == Scope::Full {
            for list in self.available.iter_mut().flatten().flatten() {
                list.clear();
            }
            for list in self.gt_available.iter_mut().flatten().flatten() {
                list.clear();
            }
            self.gt_avail_mask = [[0; GT_CLASS_COUNT]; SPACES];
            self.dense_free = 0;
        }
        let mut census = Census::default();
        match scope {
            Scope::Young => {
                young_gt_chunks.retain(|&gt_ptr| {
                    self.sweep_young_gt_chunk(gt_ptr, poison, cache_chunks, &mut census, release)
                });
                young.retain(|&chunk| {
                    self.sweep_one_medium(chunk, scope, poison, cache_chunks, &mut census, release)
                });
            }
            Scope::Full => {
                for &gt_ptr in &young_gt_chunks {
                    // SAFETY: live `GtChunk` owned by `self.table`.
                    unsafe { (*gt_ptr).in_young_list = false };
                }
                young_gt_chunks.clear();
                young.clear();

                // Collect release-free GT chunks for parallel bitmap sweep when safe and worthwhile.
                let mut par_chunks: Vec<*mut GtChunk> = Vec::new();
                for chunk in 0..slots {
                    if let Some(gt_ptr) = untag_gt_chunk(self.table[chunk]) {
                        // SAFETY: tagged entry points to a live `Box<GtChunk>`.
                        let can_par = allow_parallel
                            && !poison
                            && unsafe { (*gt_ptr).release_mask } == 0;
                        if can_par {
                            par_chunks.push(gt_ptr);
                        } else {
                            // SAFETY: live `Box<GtChunk>`.
                            let active = unsafe { (*gt_ptr).active };
                            for sub in Bits(u64::from(active)) {
                                // SAFETY: `sub` is active inside `gt_ptr`.
                                let span_ptr = unsafe { (*gt_ptr).span_ptr(sub) };
                                self.sweep_one_gt(
                                    span_ptr,
                                    scope,
                                    poison,
                                    cache_chunks,
                                    &mut census,
                                    release,
                                );
                            }
                        }
                    } else {
                        self.sweep_one_medium(
                            chunk,
                            scope,
                            poison,
                            cache_chunks,
                            &mut census,
                            release,
                        );
                    }
                }

                if !par_chunks.is_empty() {
                    let results = if par_chunks.len() >= 24 {
                        crate::parallel::sweep_gt_chunks_parallel(&par_chunks)
                    } else {
                        par_chunks
                            .iter()
                            .map(|&gt_ptr| {
                                // SAFETY: disjoint live `GtChunk` owned by `self.table`.
                                unsafe { (*gt_ptr).sweep_full_release_free() }
                            })
                            .collect()
                    };
                    for (&gt_ptr, (chunk_census, empty_mask)) in
                        par_chunks.iter().zip(results)
                    {
                        census = census.plus(chunk_census);
                        self.finish_swept_gt_chunk(gt_ptr, empty_mask, cache_chunks);
                    }
                }
            }
        }
        self.young = young;
        self.young_gt_chunks = young_gt_chunks;
        census
    }

    /// Sweeps all young spans of one `256 KiB` Green Tea chunk in a minor collection, using the
    /// whole-chunk fast path when every span in the chunk died completely.
    fn sweep_young_gt_chunk(
        &mut self,
        gt_ptr: *mut GtChunk,
        poison: bool,
        cache_chunks: usize,
        census: &mut Census,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> bool {
        if !poison {
            // SAFETY: live `Box<GtChunk>` owned by `self.table`.
            if let Some(dead_census) = unsafe { (*gt_ptr).try_sweep_dead_nursery_chunk() } {
                *census = census.plus(dead_census);
                self.close_empty_gt_chunk(gt_ptr, cache_chunks, false);
                return false;
            }
        }
        // SAFETY: live `Box<GtChunk>` owned by `self.table`.
        let (young_mask, mut closed_mask) = unsafe {
            let gt = &mut *gt_ptr;
            let mut ym = gt.young_mask;
            let mut cm = 0_u32;
            if !poison && gt.frozen.is_none() {
                // Batch-close all completely dead, unmarked, old-free, release-free, unlisted spans
                // in this partially-surviving chunk without calling `GtSpan::sweep` or `unlist_gt`.
                let fast_dead = ym
                    & !(gt.old_mask | *gt.seen_mask.get_mut() | gt.release_mask | gt.listed_mask);
                if fast_dead != 0 {
                    let mut freed_objects = 0;
                    let mut freed_bytes = 0;
                    for sub in Bits(u64::from(fast_dead)) {
                        let span = &gt.spans[sub];
                        let words = span.word_count();
                        let count: usize = gt.alloc[sub][..words]
                            .iter()
                            .map(|w| w.count_ones() as usize)
                            .sum();
                        freed_objects += count;
                        freed_bytes += count * span.slot_size();
                    }
                    census.freed_objects += freed_objects;
                    census.freed_bytes += freed_bytes;
                    gt.young_mask &= !fast_dead;
                    ym &= !fast_dead;
                    cm = fast_dead;
                }
            }
            (ym, cm)
        };
        let mut any_retained = false;
        for sub in Bits(u64::from(young_mask)) {
            // SAFETY: `sub` is active inside `gt_ptr`.
            let mut span_ptr = unsafe { (*gt_ptr).span_ptr(sub) };
            // SAFETY: exclusive during sweep.
            let span = unsafe { span_ptr.as_mut() };
            let counts = span.sweep(Scope::Young, poison, release);
            let free = span.slot_count() - counts.objects;
            let listed = span.avail_index().is_some().then_some(span.listed_free());
            let retained = counts.retained_young != 0;
            span.set_young(retained);
            any_retained |= retained;
            *census = census.plus(counts);
            if counts.objects == 0 {
                self.unlist_gt(span_ptr);
                closed_mask |= 1_u32 << sub;
            } else if listed != Some(free) {
                self.unlist_gt(span_ptr);
                if free != 0 {
                    self.list_gt(span_ptr, free);
                }
            }
        }
        if closed_mask != 0 {
            // SAFETY: live `Box<GtChunk>` owned by `self.table`.
            let (was_full, next_active, chunk) = unsafe {
                let gt = &mut *gt_ptr;
                let was_full = gt.active == ALL_SPANS_MASK;
                gt.active &= !closed_mask;
                (was_full, gt.active, gt.chunk_index())
            };
            if next_active == 0 {
                // SAFETY: chunk has no live spans left.
                unsafe { (*gt_ptr).in_young_list = false };
                self.close_empty_gt_chunk(gt_ptr, cache_chunks, poison);
                return false;
            }
            if poison {
                for sub in Bits(u64::from(closed_mask)) {
                    // SAFETY: closed sub-span inside committed GT chunk.
                    unsafe {
                        self.region
                            .base()
                            .add(chunk * ARENA_SIZE + sub * SPAN_SIZE)
                            .as_ptr()
                            .write_bytes(POISON, SPAN_SIZE);
                    }
                }
            }
            if was_full {
                self.gt_partial.push(chunk);
            }
        }
        if !any_retained {
            // SAFETY: live `Box<GtChunk>`.
            unsafe { (*gt_ptr).in_young_list = false };
        }
        any_retained
    }

    /// Closes an already-emptied `GtChunk` (`active == 0`), caching or decommitting its `256 KiB`.
    fn close_empty_gt_chunk(&mut self, gt_ptr: *mut GtChunk, cache_chunks: usize, poison: bool) {
        // SAFETY: `gt_ptr` came from `Box::into_raw` and has `active == 0`.
        let gt_box = unsafe { Box::from_raw(gt_ptr) };
        let chunk = gt_box.chunk_index();
        self.table[chunk] = ptr::null_mut();
        self.open -= 1;
        if self.cached_chunks.len() + self.cached_gt_chunks.len() < cache_chunks {
            if poison {
                // SAFETY: committed chunk with no remaining objects or spans.
                unsafe {
                    self.region
                        .base()
                        .add(chunk * ARENA_SIZE)
                        .as_ptr()
                        .write_bytes(POISON, ARENA_SIZE);
                }
            }
            self.cached_gt_chunks.push(gt_box);
        } else {
            drop(gt_box);
            self.decommit_chunk(chunk);
        }
    }

    /// Finishes metadata list updates for a `GtChunk` whose bitmaps were swept by
    /// [`GtChunk::sweep_full_release_free`].
    fn finish_swept_gt_chunk(&mut self, gt_ptr: *mut GtChunk, empty_mask: u32, cache_chunks: usize) {
        // SAFETY: live `Box<GtChunk>` owned by `self.table`.
        let (was_full, next_active, chunk) = unsafe {
            let gt = &mut *gt_ptr;
            let was_full = gt.active == ALL_SPANS_MASK;
            gt.active &= !empty_mask;
            (was_full, gt.active, gt.chunk_index())
        };
        if next_active == 0 {
            self.close_empty_gt_chunk(gt_ptr, cache_chunks, false);
            return;
        }
        if was_full && empty_mask != 0 {
            self.gt_partial.push(chunk);
        }
        for sub in Bits(u64::from(next_active)) {
            // SAFETY: `sub` is active inside `gt_ptr`.
            let span_ptr = unsafe { (*gt_ptr).span_ptr(sub) };
            // SAFETY: active span in `gt_ptr`; `listed_free` was computed in `sweep_full_release_free`.
            let free = unsafe { span_ptr.as_ref().listed_free() };
            if free != 0 {
                self.list_gt(span_ptr, free);
            }
        }
    }

    fn sweep_one_gt(
        &mut self,
        mut span_ptr: NonNull<GtSpan>,
        scope: Scope,
        poison: bool,
        cache_chunks: usize,
        census: &mut Census,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> bool {
        // SAFETY: active inline `GtSpan` owned by this table; exclusive during sweep.
        let span = unsafe { span_ptr.as_mut() };
        if scope == Scope::Full {
            span.set_avail_index(None);
        }
        let counts = span.sweep(scope, poison, release);
        let free = span.slot_count() - counts.objects;
        let listed = span.avail_index().is_some().then_some(span.listed_free());
        span.set_young(counts.retained_young != 0);
        let is_young = span.is_young();
        *census = census.plus(counts);
        if counts.objects == 0 {
            self.close_gt_span(span_ptr, cache_chunks, poison);
            return false;
        }
        if listed != Some(free) {
            self.unlist_gt(span_ptr);
            if free != 0 {
                self.list_gt(span_ptr, free);
            }
        }
        is_young
    }

    fn sweep_one_medium(
        &mut self,
        chunk: usize,
        scope: Scope,
        poison: bool,
        cache_chunks: usize,
        census: &mut Census,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> bool {
        let Some(entry) = untag_medium_arena(self.table[chunk]) else {
            return false;
        };
        // SAFETY: untagged non-null table entries are live medium descriptors.
        let arena = unsafe { &mut *entry };
        if scope == Scope::Full {
            arena.available = None;
        }
        let counts = arena.sweep(scope, poison, release);
        let free = arena.slot_count - counts.objects;
        let listed = arena.available.is_some().then_some(arena.listed_free);
        arena.young = counts.retained_young != 0;
        let is_young = arena.young;
        *census = census.plus(counts);
        if counts.objects == 0 {
            self.close_arena(chunk, cache_chunks, poison);
            return false;
        }
        if listed != Some(free) {
            self.unlist(entry);
            if free != 0 {
                self.list(entry, free);
            }
        }
        is_young
    }

    /// The first free slot holding bytes other than zeros (never used since its chunk was
    /// committed) or [`POISON`] (freed by a poisoning sweep), with the address of the first
    /// such byte; meaningful only while every sweep has poisoned.
    pub fn written_free_slot(&self, cursors: Cursors<'_>) -> Option<(usize, usize)> {
        self.gt_spans()
            .find_map(|span| span.written_free_slot(&span.pending(cursors)))
            .or_else(|| {
                self.arenas()
                    .find_map(|arena| arena.written_free_slot(&arena.pending(cursors)))
            })
    }

    /// Every active `GtChunk` descriptor in use.
    fn gt_chunks(&self) -> impl Iterator<Item = &GtChunk> + '_ {
        self.table
            .iter()
            .filter_map(|&entry| untag_gt_chunk(entry))
            // SAFETY: tagged entries point to live `Box<GtChunk>` descriptors owned by this table.
            .map(|gt| unsafe { &*gt })
    }

    /// Every active `8 KiB` Green Tea span.
    fn gt_spans(&self) -> impl Iterator<Item = &GtSpan> + '_ {
        self.gt_chunks()
            .flat_map(|gt| Bits(u64::from(gt.active)).map(|sub| &gt.spans[sub]))
    }

    /// Every medium arena descriptor in use.
    fn arenas(&self) -> impl Iterator<Item = &Arena> + '_ {
        self.table
            .iter()
            .filter_map(|&entry| untag_medium_arena(entry))
            // SAFETY: untagged non-null entries are live medium descriptors.
            .map(|arena| unsafe { &*arena })
    }

    /// The medium arenas on the young list.
    fn young_arenas(&self) -> impl Iterator<Item = &Arena> + '_ {
        self.young
            .iter()
            // SAFETY: young chunks are medium arenas owned by this table.
            .filter_map(|&chunk| untag_medium_arena(self.table[chunk]).map(|a| unsafe { &*a }))
    }

    /// The Green Tea spans on the young list.
    fn young_gt_spans(&self) -> impl Iterator<Item = &GtSpan> + '_ {
        self.young_gt_chunks.iter().flat_map(|&gt_ptr| {
            // SAFETY: every chunk on `young_gt_chunks` is a live `Box<GtChunk>`.
            let gt = unsafe { &*gt_ptr };
            Bits(u64::from(gt.young_mask)).map(move |sub| &gt.spans[sub])
        })
    }

    /// Every allocated arena/span object, in address order.
    pub fn objects<'a>(
        &'a self,
        cursors: Cursors<'a>,
    ) -> impl Iterator<Item = NonNull<GcHeader>> + 'a {
        self.gt_spans()
            .flat_map(move |span| span.objects(span.pending(cursors)))
            .chain(
                self.arenas()
                    .flat_map(move |arena| arena.objects(arena.pending(cursors))),
            )
    }

    /// Every young arena/span object.
    pub fn young_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.young_gt_spans()
            .flat_map(GtSpan::young_objects)
            .chain(
                self.young_arenas()
                    .flat_map(|arena| arena.objects_where([ALLOCATED], [OLD])),
            )
    }

    /// Every marked (`seen`) young arena/span object.
    pub fn marked_young(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.young_gt_spans()
            .flat_map(GtSpan::marked_young)
            .chain(
                self.young_arenas()
                    .flat_map(|arena| arena.objects_where([ALLOCATED, MARKS], [OLD])),
            )
    }

    /// Every gray (`seen & !scanned`) Green Tea object (used by verifier).
    pub fn gray_gt_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.gt_spans().flat_map(GtSpan::gray_objects)
    }

    /// Makes every young arena/span object old and empties the young lists.
    pub fn promote(&mut self) -> Census {
        let mut census = Census::default();
        for gt_ptr in mem::take(&mut self.young_gt_chunks) {
            // SAFETY: every chunk on `young_gt_chunks` is a live `Box<GtChunk>`.
            let gt = unsafe { &mut *gt_ptr };
            let mask = gt.young_mask;
            gt.in_young_list = false;
            for sub in Bits(u64::from(mask)) {
                census = census.plus(gt.spans[sub].promote());
            }
        }
        let chunks = mem::take(&mut self.young);
        for chunk in chunks {
            if let Some(entry) = untag_medium_arena(self.table[chunk]) {
                // SAFETY: medium arena owned by this table.
                census = census.plus(unsafe { &mut *entry }.promote());
            }
        }
        census
    }

    /// Every frozen arena/span object.
    pub fn frozen(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.gt_spans()
            .flat_map(GtSpan::frozen_objects)
            .chain(
                self.arenas()
                    .flat_map(|arena| arena.objects_where([FROZEN], [])),
            )
    }

    /// Freezes every allocated arena/span object and returns how many were frozen.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "freezing mutates descriptors owned by this table"
    )]
    pub fn freeze(&mut self) -> usize {
        let mut total = 0;
        for &entry in &self.table {
            if let Some(gt_ptr) = untag_gt_chunk(entry) {
                // SAFETY: tagged entry points to a live `Box<GtChunk>`.
                let active = unsafe { (*gt_ptr).active };
                for sub in Bits(u64::from(active)) {
                    // SAFETY: `sub` is active inside `gt_ptr`.
                    total += unsafe { &mut (*gt_ptr).spans[sub] }.freeze();
                }
            } else if !entry.is_null() {
                // SAFETY: live medium descriptor owned by this table.
                total += unsafe { &mut *entry }.freeze();
            }
        }
        total
    }

    /// Unfreezes every arena/span object.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "unfreezing mutates descriptors owned by this table"
    )]
    pub fn unfreeze(&mut self) {
        for &entry in &self.table {
            if let Some(gt_ptr) = untag_gt_chunk(entry) {
                // SAFETY: tagged entry points to a live `Box<GtChunk>`.
                let active = unsafe { (*gt_ptr).active };
                for sub in Bits(u64::from(active)) {
                    // SAFETY: `sub` is active inside `gt_ptr`.
                    unsafe { &mut (*gt_ptr).spans[sub] }.unfreeze();
                }
            } else if !entry.is_null() {
                // SAFETY: live medium descriptor owned by this table.
                unsafe { &mut *entry }.unfreeze();
            }
        }
    }

    /// Unmarks every arena/span object (an abandoned marking cycle).
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "clearing marks mutates descriptors owned by this table"
    )]
    pub fn clear_marks(&mut self) {
        for &entry in &self.table {
            if let Some(gt_ptr) = untag_gt_chunk(entry) {
                // SAFETY: tagged entry points to a live `Box<GtChunk>`.
                let active = unsafe { (*gt_ptr).active };
                for sub in Bits(u64::from(active)) {
                    // SAFETY: `sub` is active inside `gt_ptr`.
                    unsafe { &mut (*gt_ptr).spans[sub] }.clear_marks();
                }
            } else if !entry.is_null() {
                // SAFETY: live medium descriptor owned by this table.
                unsafe { &mut *entry }.clear_marks();
            }
        }
    }
}

impl Drop for Arenas {
    fn drop(&mut self) {
        let mut used = Vec::with_capacity(
            self.open
                + self.cached_chunks.len()
                + self.cached_gt_chunks.len()
                + self.spare_chunks.len(),
        );
        for &entry in &self.table {
            if let Some(gt_ptr) = untag_gt_chunk(entry) {
                // SAFETY: every tagged entry came from `Box::into_raw`.
                used.push(unsafe { Box::from_raw(gt_ptr) }.chunk_index());
            } else if !entry.is_null() {
                // SAFETY: every non-null untagged entry came from `Box::into_raw`.
                used.push(unsafe { Box::from_raw(entry) }.chunk);
            }
        }
        // SAFETY: the region is taken or dropped once, here.
        let region = unsafe { ManuallyDrop::take(&mut self.region) };
        if !self.recycle {
            return;
        }
        used.extend(self.cached_chunks.iter().map(|arena| arena.chunk));
        used.extend(self.cached_gt_chunks.iter().map(|gt| gt.chunk_index()));
        used.append(&mut self.spare_chunks);
        if used.len() > SPARE_CHUNKS {
            return;
        }
        let spare = Spare {
            region,
            used: self.table.len(),
            committed_end: self.committed_end,
            free_chunks: mem::take(&mut self.free_chunks),
            dirty_chunks: used,
        };
        let mut spares = SPARES.lock().unwrap_or_else(PoisonError::into_inner);
        if spares.len() < SPARE_REGIONS {
            spares.push(spare);
        }
    }
}

/// Reservations of dropped recycling heaps ([`Arenas::recycled`]), ready for the next ones.
static SPARES: Mutex<Vec<Spare>> = Mutex::new(Vec::new());

/// Reservations [`SPARES`] keeps at most; more are unmapped.
const SPARE_REGIONS: usize = 16;

/// Used chunks a reservation may keep committed to enter [`SPARES`]: `16 MiB`. A larger
/// heap unmaps instead, bounding the memory spares hold to `256 MiB`.
const SPARE_CHUNKS: usize = 64;

/// A reservation and the state of its chunks, between heaps.
struct Spare {
    region: Mapping,
    /// Chunks below this were used: each is decommitted (in `free_chunks`) or committed
    /// with stale bytes (in `dirty_chunks`).
    used: usize,
    /// Exclusive end of the committed prefix; chunks from `used` on are unused and zero.
    committed_end: usize,
    free_chunks: Vec<usize>,
    dirty_chunks: Vec<usize>,
}

/// Allocation cursors by release policy and then size class.
/// The shared arenas' cursors, by [`Release`] policy and size class.
pub type SharedCursors = [[Cursor; CLASS_COUNT]; 2];
/// The function space's cursors ([`Space::Functions`]), by size class.
pub type FunctionCursors = [Cursor; CLASS_COUNT];
/// The `noscan` leaf space's cursors ([`Space::Noscan`]), for Green Tea classes (`<= 512 B`).
pub type NoscanCursors = [Cursor; GT_CLASS_COUNT];

/// Every cursor of a heap, for walks that must see the slots a cursor has handed out but
/// not published yet.
#[derive(Clone, Copy)]
pub struct Cursors<'a> {
    pub shared: &'a SharedCursors,
    pub functions: &'a FunctionCursors,
    pub noscan: &'a NoscanCursors,
}

/// Which arenas/spans an object is allocated in. A space has its own free-slot lists, so its
/// objects never share a span with another space's objects of the same size.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Space {
    /// Objects of every kind except functions and `noscan` leaves.
    Shared = 0,
    /// Function objects.
    Functions = 1,
    /// Immutable exact-builtin fieldless leaf objects (`str`, inline `bytes`, etc.) whose
    /// type is a permanent runtime root. Major marking sets `seen | scanned` in the compact
    /// side bitmap and never touches the object's cache line or enqueues the span.
    Noscan = 2,
}

impl Space {
    /// Decodes a space discriminant (for heap images, ADR 0213).
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Shared),
            1 => Some(Self::Functions),
            2 => Some(Self::Noscan),
            _ => None,
        }
    }
}

/// Number of spaces.
const SPACES: usize = 3;

/// A contiguous allocation grant for one size class and release policy.
///
/// Bumping `top` publishes one object. The consumed prefix `[settled, top)` is
/// visible even before its bits reach the side maps.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Cursor {
    top: *mut u8,
    limit: *mut u8,
    settled: *mut u8,
    arena: *mut Arena,
    next_word: usize,
    release: Release,
    /// Fragmented-word grant, exclusive with a pointer run.
    free: u64,
    word_base: *mut u8,
    alloc_word: *mut u64,
    release_word: *mut u64,
    word: usize,
}

impl Cursor {
    /// Byte offset of the next slot's pointer.
    pub const TOP_OFFSET: usize = mem::offset_of!(Self, top);

    /// Byte offset of the exclusive limit, or null when there is no grant.
    pub const LIMIT_OFFSET: usize = mem::offset_of!(Self, limit);

    /// Byte offset of the sparse grant's free bits, or zero outside a sparse grant.
    pub const FREE_OFFSET: usize = mem::offset_of!(Self, free);
    /// Byte offset of the sparse word's first slot.
    pub const WORD_BASE_OFFSET: usize = mem::offset_of!(Self, word_base);
    /// Byte offset of the pointer to the sparse grant's allocation word.
    pub const ALLOC_WORD_OFFSET: usize = mem::offset_of!(Self, alloc_word);
    /// Byte offset of the pointer to the sparse grant's release word.
    pub const RELEASE_WORD_OFFSET: usize = mem::offset_of!(Self, release_word);

    /// A cursor with nothing to hand out.
    pub(crate) const EMPTY: Self = Self {
        top: ptr::null_mut(),
        limit: ptr::null_mut(),
        settled: ptr::null_mut(),
        arena: ptr::null_mut(),
        next_word: 0,
        release: Release::NotNeeded,
        free: 0,
        word_base: ptr::null_mut(),
        alloc_word: ptr::null_mut(),
        release_word: ptr::null_mut(),
        word: 0,
    };

    /// Hands out one slot from a contiguous or sparse grant.
    #[inline(always)]
    pub(crate) fn take(&mut self, slot_size: usize, release: Release) -> Option<NonNull<u8>> {
        if self.top.addr() < self.limit.addr() {
            let slot = self.top;
            // SAFETY: a nonempty run is bounded by a live arena; advance by one slot.
            return Some(unsafe {
                self.top = slot.add(slot_size);
                NonNull::new_unchecked(slot)
            });
        }
        if self.free == 0 {
            return None;
        }
        let bit = self.free.trailing_zeros();
        self.free &= self.free - 1;
        // SAFETY: a sparse grant's word and slot pointers belong to its live arena.
        Some(unsafe {
            *self.alloc_word |= 1 << bit;
            if release == Release::Needed {
                *self.release_word |= 1 << bit;
            }
            NonNull::new_unchecked(self.word_base.add(bit as usize * slot_size))
        })
    }

    /// Unused slot count for either kind of grant.
    pub(crate) fn held(&self) -> usize {
        if self.free != 0 {
            self.free.count_ones() as usize
        } else if self.top != self.limit {
            if let Some(span_ptr) = self.gt_span() {
                // SAFETY: a contiguous grant has an active inline `GtSpan`.
                let span = unsafe { &*span_ptr };
                span.slot_of(self.limit.addr() - self.top.addr() - 1) + 1
            } else {
                // SAFETY: a contiguous grant has a live descriptor of the cursor's class.
                let arena = unsafe { &*self.arena };
                // Count from the slot reciprocal instead of dividing by the class size.
                arena.slot_of(self.limit.addr() - self.top.addr() - 1) + 1
            }
        } else {
            0
        }
    }

    #[inline(always)]
    fn gt_span(&self) -> Option<*mut GtSpan> {
        (!self.arena.is_null() && (self.arena.addr() & 1) != 0)
            .then(|| self.arena.map_addr(|a| a & !1).cast())
    }

    #[inline(always)]
    fn medium_arena(&self) -> Option<*mut Arena> {
        (!self.arena.is_null() && (self.arena.addr() & 1) == 0).then_some(self.arena)
    }

    #[inline(always)]
    fn set_gt_span(&mut self, span: *mut GtSpan) {
        debug_assert_eq!(span.addr() & 1, 0);
        self.arena = span.map_addr(|a| a | 1).cast::<Arena>();
    }

    #[inline(always)]
    pub(crate) fn is_gt_span(&self, span: &GtSpan) -> bool {
        self.gt_span().is_some_and(|p| ptr::eq(p, span))
    }

    pub(crate) fn contains(&self, addr: usize) -> bool {
        self.settled.addr() <= addr && addr < self.top.addr()
    }

    fn pending(&self, arena: &Arena) -> Range<usize> {
        if self.settled == self.top || self.medium_arena() != Some(ptr::from_ref(arena).cast_mut())
        {
            return 0..0;
        }
        let base = arena.base.addr().get();
        arena.slot_of(self.settled.addr() - base)..arena.slot_of(self.top.addr() - base - 1) + 1
    }

    pub(crate) fn pending_gt(&self, span: &GtSpan) -> Range<usize> {
        if self.settled == self.top || !self.is_gt_span(span) {
            return 0..0;
        }
        let base = span.base().addr().get();
        span.slot_of(self.settled.addr() - base)..span.slot_of(self.top.addr() - base - 1) + 1
    }

    /// Revokes the unused part after the consumed bits were published, keeping the arena/span.
    pub(crate) fn revoke(&mut self) {
        debug_assert_eq!(self.settled, self.top);
        if self.free != 0 {
            self.next_word = self.next_word.min(self.word);
        } else if self.top != self.limit {
            let slot = if let Some(span_ptr) = self.gt_span() {
                // SAFETY: an unexhausted run has an active inline `GtSpan`.
                let span = unsafe { &*span_ptr };
                span.slot_of(self.top.addr() - span.base().addr().get())
            } else {
                // SAFETY: an unexhausted run has a live arena, and `top` points at a slot in it.
                let arena = unsafe { &*self.arena };
                arena.slot_of(self.top.addr() - arena.base.addr().get())
            };
            self.next_word = self.next_word.min(slot / 64);
        }
        self.top = ptr::null_mut();
        self.settled = ptr::null_mut();
        self.limit = ptr::null_mut();
        self.free = 0;
        self.alloc_word = ptr::null_mut();
    }

    fn open(&mut self, arena: &Arena, slots: &Range<usize>, release: Release) {
        debug_assert_eq!(self.settled, self.top);
        let start = arena.slot(slots.start).cast::<u8>().as_ptr();
        // SAFETY: the exclusive end is in or exactly one past the arena's mapping.
        let end = unsafe { start.add(slots.len() * arena.class.bytes()) };
        self.top = start;
        self.settled = start;
        self.next_word = slots.end / 64;
        self.limit = end;
        self.release = release;
    }

    fn open_gt(&mut self, span: &GtSpan, slots: &Range<usize>, release: Release) {
        debug_assert_eq!(self.settled, self.top);
        let start = span.slot(slots.start).cast::<u8>().as_ptr();
        // SAFETY: the exclusive end is inside or one past the span's slot region.
        let end = unsafe { start.add(slots.len() * span.slot_size()) };
        self.top = start;
        self.settled = start;
        self.next_word = slots.end / 64;
        self.limit = end;
        self.release = release;
    }

    fn open_sparse(&mut self, word: usize, free: u64, limit: usize, release: Release) {
        // SAFETY: refill selected this word from the live descriptor and its bitmap storage
        // does not move. No shared reference to it is used after opening the sparse grant.
        let arena = unsafe { &mut *self.arena };
        let granted = if free.count_ones() as usize <= limit {
            free
        } else {
            let mut rest = free;
            for _ in 0..limit {
                rest &= rest - 1;
            }
            free ^ rest
        };
        self.word = word;
        self.next_word = word + usize::from(granted == free);
        self.free = granted;
        self.word_base = arena.slot(word * 64).cast::<u8>().as_ptr();
        let bits = arena.bits.as_mut_ptr();
        self.alloc_word = bits.wrapping_add(ALLOCATED * arena.words + word);
        self.release_word = bits.wrapping_add(RELEASE * arena.words + word);
        self.release = release;
    }

    fn open_sparse_gt(&mut self, word: usize, free: u64, limit: usize, release: Release) {
        // SAFETY: refill selected this word from the active inline `GtSpan`.
        let span = unsafe { &mut *self.gt_span().expect("a GT cursor") };
        if release == Release::Needed {
            span.note_release();
        }
        let granted = if free.count_ones() as usize <= limit {
            free
        } else {
            let mut rest = free;
            for _ in 0..limit {
                rest &= rest - 1;
            }
            free ^ rest
        };
        self.word = word;
        self.next_word = word + usize::from(granted == free);
        self.free = granted;
        self.word_base = span.slot(word * 64).cast::<u8>().as_ptr();
        let (alloc_word, release_word) = span.word_ptrs(word, release);
        self.alloc_word = alloc_word;
        self.release_word = release_word;
        self.release = release;
    }
}

/// Whether a new object's kind has a release function the sweep must call when it dies.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Release {
    /// The kind owns memory outside the heap.
    Needed,
    /// The kind owns nothing outside the heap.
    NotNeeded,
}

impl Release {
    // Every inlined allocation fast path, in every crate, indexes by it: without the hint
    // a non-LTO build calls this one-instruction function and spills around the call.
    #[inline]
    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use super::{ARENA_SIZE, Arena, Arenas, Cursor, Mark, POISON, Release, Scope, Space};
    use crate::size_class::{CLASS_COUNT, SizeClass};

    /// `shared` with no function or noscan cursor in use.
    fn all(shared: &super::SharedCursors) -> super::Cursors<'_> {
        const IDLE_FN: &super::FunctionCursors = &[Cursor::EMPTY; CLASS_COUNT];
        const IDLE_NS: &super::NoscanCursors = &[Cursor::EMPTY; super::GT_CLASS_COUNT];
        super::Cursors {
            shared,
            functions: IDLE_FN,
            noscan: IDLE_NS,
        }
    }

    #[test]
    fn the_slot_magic_divides_every_chunk_offset_exactly() {
        for index in 0..CLASS_COUNT {
            let class = SizeClass::from_index(index);
            let arena = Arena::new(NonNull::dangling(), 0, class, Space::Shared);
            let bytes = class.bytes();
            for offset in 0..ARENA_SIZE {
                let slot = ((offset as u64 * arena.slot_magic) >> super::MAGIC_SHIFT) as usize;
                assert_eq!(slot, offset / bytes, "class {bytes}, offset {offset:#x}");
            }
        }
    }

    /// Arenas past the first mapped part come from the same reservation, contiguous with
    /// the earlier ones, and every chunk's objects are found by address.
    #[test]
    fn arenas_past_the_initial_mapping_extend_the_reservation_in_place() {
        let mut arenas = Arenas::reserve(64 * ARENA_SIZE).expect("reserve");
        let start = arenas.span().start;
        assert!(arenas.span().len() < 64 * ARENA_SIZE, "maps only a prefix at first");
        let class = SizeClass::for_size(48).expect("small");
        let bases: Vec<usize> = (0..40)
            .map(|_| {
                let arena = arenas.open_arena(Space::Shared, class).expect("open");
                // SAFETY: the descriptor is live and owned by `arenas`.
                unsafe { arena.as_ref() }.base.addr().get()
            })
            .collect();
        assert_eq!(arenas.span().start, start);
        for (chunk, &base) in bases.iter().enumerate() {
            assert_eq!(base, start + chunk * ARENA_SIZE);
            assert!(arenas.span().contains(&(base + ARENA_SIZE - 1)));
            assert!(
                arenas
                    .locate(base + 8)
                    .is_some_and(|loc| !matches!(loc, super::Located::Inactive))
            );
            // SAFETY: the chunk is committed, writable and holds no object.
            unsafe { core::ptr::with_exposed_provenance_mut::<u8>(base).write_bytes(1, ARENA_SIZE) };
        }
    }

    /// A foreign mapping right past the mapped part stops the growth: the arenas already
    /// mapped stay usable, and the next one past them reports the reservation full.
    #[cfg(all(unix, not(target_os = "emscripten")))]
    #[test]
    fn a_foreign_mapping_in_the_claim_ends_the_reservation_there() {
        let mut arenas = Arenas::reserve(64 * ARENA_SIZE).expect("reserve");
        let mapped = arenas.span().len() / ARENA_SIZE;
        let end = arenas.span().end;
        let foreign = pal::memory::allocate_near(end, ARENA_SIZE, pal::memory::Access::Reserved)
            .expect("foreign mapping");
        if foreign.addr().get() == end {
            let class = SizeClass::for_size(48).expect("small");
            for _ in 0..mapped {
                arenas.open_arena(Space::Shared, class).expect("a mapped chunk");
            }
            assert!(matches!(
                arenas.open_arena(Space::Shared, class),
                Err(crate::error::HeapError::ReservationFull { reserved }) if reserved == mapped * ARENA_SIZE
            ));
            assert_eq!(arenas.span().end, end, "the foreign mapping is not the heap's");
            assert!(arenas.open_arena(Space::Shared, class).is_err(), "and the capacity stays there");
        }
        // SAFETY: the foreign mapping was created above and nothing refers to it.
        unsafe { pal::memory::release(foreign, ARENA_SIZE) }.expect("release");
    }

    #[test]
    fn retained_arenas_can_be_reused_or_closed_by_the_next_minor() {
        let mut arenas = Arenas::reserve(3 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let allocate = |arenas: &mut Arenas| {
            let mut cursor = Cursor::EMPTY;
            arenas
                .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
                .expect("refill");
            let slot = cursor
                .take(class.bytes(), Release::NotNeeded)
                .expect("slot");
            arenas.publish(&mut cursor);
            slot
        };
        for _ in 0..3 {
            let slot = allocate(&mut arenas);
            arenas.mark(slot.addr().get(), Mark::Rescue, false);
        }
        arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});
        // All three have free slots. Take one; the minor closes the other two while
        // they are still listed as available and promotes the new occupant of the third.
        let live = allocate(&mut arenas);
        arenas.mark(live.addr().get(), Mark::Minor, false);
        let next = arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});
        assert_eq!((next.freed_objects, next.promoted_objects), (3, 1));
        assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
        for _ in 0..3 {
            assert_ne!(allocate(&mut arenas), live);
        }
        // Small classes share 8 KiB spans inside a single 256 KiB chunk instead of opening
        // three separate 256 KiB chunks.
        assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
    }

    /// Dense arenas' holes scatter what a cursor allocates between old objects: a cursor
    /// fills sparse arenas, then empty chunks, and dense holes only while they exceed
    /// their share of the committed bytes.
    #[test]
    fn cursors_pass_dense_holes_for_empty_chunks_only_within_their_share() {
        let mut arenas = Arenas::reserve(8 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::from_index(CLASS_COUNT - 1);
        let slots = ARENA_SIZE / class.bytes();
        // Free slots of each dense arena: two such arenas pass the share, one does not.
        let holes = slots / 4;
        let base = arenas.span().start;
        let chunk = |slot: NonNull<u8>| (slot.addr().get() - base) / ARENA_SIZE;
        let take = |arenas: &mut Arenas, cursor: &mut Cursor, count: usize| {
            arenas
                .refill(cursor, Space::Shared, class, count, Release::NotNeeded)
                .expect("refill");
            let taken: Vec<_> = (0..count)
                .map(|_| cursor.take(class.bytes(), Release::NotNeeded).expect("slot"))
                .collect();
            arenas.publish(cursor);
            taken
        };
        // Chunk 0 keeps one object; chunks 1 and 2 keep all but `holes`.
        let mut cursor = Cursor::EMPTY;
        for kept in [1, slots - holes, slots - holes] {
            for &slot in &take(&mut arenas, &mut cursor, slots)[..kept] {
                arenas.mark(slot.addr().get(), Mark::Minor, false);
            }
        }
        arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});
        assert_eq!(arenas.committed_bytes(), 3 * ARENA_SIZE);

        let mut cursor = Cursor::EMPTY;
        let sparse = take(&mut arenas, &mut cursor, slots - 1);
        assert!(sparse.iter().all(|&slot| chunk(slot) == 0), "the sparse arena first");
        let dense = take(&mut arenas, &mut cursor, holes);
        assert!(dense.iter().all(|&slot| chunk(slot) == chunk(dense[0])));
        assert!(matches!(chunk(dense[0]), 1 | 2), "dense holes past their share");
        assert_eq!(arenas.committed_bytes(), 3 * ARENA_SIZE);
        // The holes left are within it: an empty chunk keeps the next objects together.
        let fresh = take(&mut arenas, &mut cursor, holes);
        assert!(fresh.iter().all(|&slot| chunk(slot) == 3), "an empty chunk");
    }

    #[test]
    fn a_space_refills_only_from_its_own_arenas() {
        let mut arenas = Arenas::reserve(4 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(80).expect("small");
        let base = arenas.span().start;
        let span = |slot: NonNull<u8>| (slot.addr().get() - base) / super::SPAN_SIZE;
        let take = |arenas: &mut Arenas, space: Space| {
            let mut cursor = Cursor::EMPTY;
            arenas
                .refill(&mut cursor, space, class, 64, Release::NotNeeded)
                .expect("refill");
            let slot = cursor
                .take(class.bytes(), Release::NotNeeded)
                .expect("slot");
            arenas.publish(&mut cursor);
            slot
        };
        let function = take(&mut arenas, Space::Functions);
        let shared = take(&mut arenas, Space::Shared);
        assert_ne!(span(function), span(shared));
        for slot in [function, shared] {
            arenas.mark(slot.addr().get(), Mark::Minor, false);
        }
        arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});
        // Both spans are listed and nearly empty: each space takes its own.
        assert_eq!(span(take(&mut arenas, Space::Shared)), span(shared));
        assert_eq!(span(take(&mut arenas, Space::Functions)), span(function));
        // Both 8 KiB spans live inside the same 256 KiB commit chunk.
        assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
    }

    #[test]
    fn a_major_census_separates_old_deaths_from_young_deaths() {
        let mut arenas = Arenas::reserve(ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("refill");
        let old = cursor
            .take(class.bytes(), Release::NotNeeded)
            .expect("slot");
        arenas.publish(&mut cursor);
        arenas.mark(old.addr().get(), Mark::Minor, false);
        let minor = arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});
        assert_eq!(minor.promoted_bytes, class.bytes());

        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("refill");
        cursor
            .take(class.bytes(), Release::NotNeeded)
            .expect("slot");
        arenas.publish(&mut cursor);
        let major = arenas.sweep(Scope::Full, false, 0, false, &mut |_| {});
        assert_eq!(major.freed_bytes, 2 * class.bytes());
        assert_eq!(major.freed_old_bytes, class.bytes());
    }

    #[test]
    fn cached_chunks_can_change_class_without_publishing_stale_objects() {
        for poison in [false, true] {
            let mut arenas = Arenas::reserve(ARENA_SIZE).expect("reserve");
            let small = SizeClass::for_size(48).expect("small");
            let larger = SizeClass::for_size(80).expect("small");
            let mut cursor = Cursor::EMPTY;
            arenas
                .refill(&mut cursor, Space::Shared, small, 1, Release::Needed)
                .expect("refill");
            let slot = cursor.take(small.bytes(), Release::Needed).expect("slot");
            // SAFETY: the entire slot is just allocated and no other code uses it.
            unsafe { slot.as_ptr().write_bytes(0x5a, small.bytes()) };
            let addr = slot.addr().get();
            arenas.publish(&mut cursor);
            arenas.sweep(Scope::Full, poison, 1, false, &mut |dead| {
                assert_eq!(dead.addr().get(), addr);
            });
            assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
            let mut cursors = [[Cursor::EMPTY; CLASS_COUNT]; 2];
            assert_eq!(arenas.objects(all(&cursors)).count(), 0);
            assert_eq!(arenas.object_containing(addr + 8, all(&cursors)), None);

            let cursor = &mut cursors[Release::NotNeeded.index()][larger.index()];
            arenas
                .refill(cursor, Space::Shared, larger, 1, Release::NotNeeded)
                .expect("reuse");
            assert_eq!(arenas.objects(all(&cursors)).count(), 0);
            assert_eq!(arenas.object_containing(addr + 8, all(&cursors)), None);
            if poison {
                assert_eq!(arenas.written_free_slot(all(&cursors)), None);
            }
            let cursor = &mut cursors[Release::NotNeeded.index()][larger.index()];
            let fresh = cursor
                .take(larger.bytes(), Release::NotNeeded)
                .expect("slot");
            assert_eq!(fresh.addr().get(), addr);
            // SAFETY: a single byte of the still-committed slot is readable.
            let first = unsafe { fresh.as_ptr().read() };
            assert_eq!(first, if poison { POISON } else { 0x5a });
            arenas.publish(cursor);
            arenas.sweep(Scope::Full, poison, 1, false, &mut |_| {
                panic!("a recycled slot inherited its old release bit");
            });
            arenas.trim_cache(0);
            assert_eq!(arenas.committed_bytes(), 0);
        }
    }

    #[test]
    fn a_run_stops_at_a_survivor_and_only_handed_out_slots_are_visible() {
        let mut arenas = Arenas::reserve(ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let bytes = class.bytes();
        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 68, Release::NotNeeded)
            .expect("refill");
        for _ in 0..67 {
            cursor.take(bytes, Release::NotNeeded).expect("slot");
        }
        let old = cursor.take(bytes, Release::NotNeeded).expect("survivor");
        arenas.publish(&mut cursor);
        arenas.mark(old.addr().get(), Mark::Minor, false);
        arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});

        let mut cursors = [[Cursor::EMPTY; CLASS_COUNT]; 2];
        let index = class.index();
        let policy = Release::NotNeeded.index();
        arenas
            .refill(&mut cursors[policy][index], Space::Shared, class, 128, Release::NotNeeded)
            .expect("refill");
        assert_eq!(cursors[policy][index].held(), 67);
        let tail = old.addr().get() - 3 * bytes;
        assert_eq!(arenas.object_containing(tail + 8, all(&cursors)), None);
        assert_eq!(arenas.objects(all(&cursors)).count(), 1);
        for _ in 0..64 {
            cursors[policy][index]
                .take(bytes, Release::NotNeeded)
                .expect("slot");
        }
        assert_eq!(arenas.objects(all(&cursors)).count(), 65);
        assert_eq!(arenas.object_containing(tail + 8, all(&cursors)), None);
        let slot = cursors[policy][index]
            .take(bytes, Release::NotNeeded)
            .expect("tail");
        assert_eq!(slot.addr().get(), tail);
        assert_eq!(
            arenas.object_containing(tail + 8, all(&cursors)),
            Some(slot.cast())
        );
        let cursor = &mut cursors[policy][index];
        arenas.publish(cursor);
        cursor.revoke();
        assert_eq!(cursor.held(), 0);
        arenas
            .refill(cursor, Space::Shared, class, 1, Release::NotNeeded)
            .expect("resume");
        assert_eq!(
            cursor
                .take(bytes, Release::NotNeeded)
                .expect("slot")
                .addr()
                .get(),
            tail + bytes
        );
    }

    #[test]
    fn a_fragmented_word_grants_many_holes_at_once_without_publishing_them() {
        let mut arenas = Arenas::reserve(ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let bytes = class.bytes();
        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("first word");
        let slots: Vec<_> = (0..64)
            .map(|_| cursor.take(bytes, Release::NotNeeded).expect("slot"))
            .collect();
        arenas.publish(&mut cursor);
        for slot in slots.iter().step_by(2) {
            arenas.mark(slot.addr().get(), Mark::Minor, false);
        }
        arenas.sweep(Scope::Young, false, 0, false, &mut |_| {});

        let mut cursors = [[Cursor::EMPTY; CLASS_COUNT]; 2];
        let cursor = &mut cursors[Release::Needed.index()][class.index()];
        arenas
            .refill(cursor, Space::Shared, class, 20, Release::Needed)
            .expect("sparse word");
        assert_eq!(cursor.held(), 20);
        assert_eq!(cursor.top, cursor.limit, "not a contiguous grant");
        for &slot in slots.iter().skip(1).step_by(2).take(20) {
            assert_eq!(cursor.take(bytes, Release::Needed), Some(slot));
        }
        assert_eq!(cursor.take(bytes, Release::Needed), None);
        assert_eq!(arenas.objects(all(&cursors)).count(), 52);
        assert_eq!(
            arenas.object_containing(slots[41].addr().get(), all(&cursors)),
            None
        );

        let mut released = 0;
        let census = arenas.sweep(Scope::Full, false, 0, false, &mut |_| released += 1);
        assert_eq!(census.freed_objects, 52);
        assert_eq!(released, 20);
    }

    #[test]
    fn release_policies_keep_separate_grants_for_the_same_size() {
        let mut arenas = Arenas::reserve(2 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let bytes = class.bytes();
        let mut cursors = [[Cursor::EMPTY; CLASS_COUNT]; 2];
        let [release, plain] = &mut cursors;
        let release = &mut release[class.index()];
        let plain = &mut plain[class.index()];
        arenas
            .refill(release, Space::Shared, class, 128, Release::Needed)
            .expect("release grant");
        arenas
            .refill(plain, Space::Shared, class, 128, Release::NotNeeded)
            .expect("plain grant");
        for _ in 0..65 {
            release.take(bytes, Release::Needed).expect("release slot");
            plain.take(bytes, Release::NotNeeded).expect("plain slot");
        }
        let tail = plain.top.addr();
        assert_eq!(arenas.objects(all(&cursors)).count(), 130);
        assert_eq!(arenas.object_containing(tail, all(&cursors)), None);
        for policy in &mut cursors {
            arenas.publish(&mut policy[class.index()]);
        }
        let mut released = 0;
        let census = arenas.sweep(Scope::Full, false, 0, false, &mut |_| released += 1);
        assert_eq!(census.freed_objects, 130);
        assert_eq!(released, 65);
    }

    #[test]
    fn a_capped_cursor_strands_no_slot() {
        let mut arenas = Arenas::reserve(4 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let mut cursor = Cursor::EMPTY;
        let mut slots = Vec::new();
        for _ in 0..10 {
            arenas
                .refill(&mut cursor, Space::Shared, class, 1, Release::NotNeeded)
                .expect("refill");
            let slot = cursor
                .take(class.bytes(), Release::NotNeeded)
                .expect("a slot");
            slots.push(slot.addr().get());
            arenas.publish(&mut cursor);
        }
        for pair in slots.windows(2) {
            assert_eq!(pair[1] - pair[0], class.bytes(), "{pair:x?}");
        }
    }

    #[test]
    fn a_cursor_that_releases_its_slots_resumes_in_the_same_word() {
        let mut arenas = Arenas::reserve(4 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("refill");
        let first = cursor
            .take(class.bytes(), Release::NotNeeded)
            .expect("a slot");
        arenas.publish(&mut cursor);
        cursor.revoke();
        assert_eq!(cursor.held(), 0);
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("refill");
        let second = cursor
            .take(class.bytes(), Release::NotNeeded)
            .expect("a slot");
        assert_eq!(second.addr().get() - first.addr().get(), class.bytes());
        assert_eq!(
            arenas.committed_bytes(),
            ARENA_SIZE,
            "no second arena was opened"
        );
    }
}
