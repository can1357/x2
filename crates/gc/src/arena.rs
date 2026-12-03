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

use abi::{GcFlags, GcHeader};

use crate::error::HeapError;
use crate::mapping::{Access, Mapping};
use crate::size_class::{CLASS_COUNT, SizeClass};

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
struct Bits(u64);

/// Whether `bytes` holds one byte throughout, zero or [`POISON`]: what free slots that
/// nothing wrote to hold (never used, or freed while poisoning). One `memcmp` of the bytes
/// against themselves shifted by one, which stays fast in unoptimized builds.
fn untouched(bytes: &[u8]) -> bool {
    matches!(bytes.first(), Some(&(0 | POISON))) && bytes[1..] == bytes[..bytes.len() - 1]
}

/// The offset of the first byte of the free slot `bytes` that differs from its fill, zero or
/// [`POISON`] by its first byte; `None` when the slot is [`untouched`].
fn written_at(bytes: &[u8]) -> Option<usize> {
    if untouched(bytes) {
        return None;
    }
    let fill = if bytes[0] == POISON { POISON } else { 0 };
    bytes.iter().position(|&byte| byte != fill)
}

/// Bits of `slots` in one bitmap word.
fn run_mask(slots: &Range<usize>, word: usize) -> u64 {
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
const BANDS: usize = 4;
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
    /// Descriptor per chunk, indexed by chunk number; null for chunks that are not arenas.
    /// Descriptors come from `Box::into_raw` and are freed when their arena closes or on drop.
    table: Vec<*mut Arena>,
    /// Chunks that are arenas.
    open: usize,
    /// Decommitted chunks below `table.len()`, reusable by any class.
    free_chunks: Vec<usize>,
    /// Committed chunks below `table.len()` holding a dropped heap's stale bytes, reusable
    /// by any class without a page fault ([`Self::recycled`]).
    spare_chunks: Vec<usize>,
    /// Empty committed chunks. Keeping the unpublished descriptor across an empty/reuse
    /// cycle lets a same-class refill reuse both it and its bitmap allocation.
    #[expect(clippy::vec_box, reason = "recycle the descriptor allocation as well as its bitmaps")]
    cached_chunks: Vec<Box<Arena>>,
    /// Per space, class and occupancy band ([`Arena::band`]), the arenas a sweep left with
    /// free slots, not yet given to a cursor.
    available: [[[Vec<usize>; BANDS]; CLASS_COUNT]; SPACES],
    /// Bytes of the free slots in the listed arenas of the dense bands.
    dense_free: usize,
    /// Arenas that may hold young objects, from allocation or finalizer rescue.
    young: Vec<usize>,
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
    ///
    /// Worker heaps come and go together: reusing their pages skips the `munmap` at exit and
    /// the page faults at the next start, both serialized on the process's address-space lock.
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
            open: 0,
            free_chunks: spare.free_chunks,
            spare_chunks: spare.dirty_chunks,
            cached_chunks: Vec::new(),
            available: [const { [const { [const { Vec::new() }; BANDS] }; CLASS_COUNT] }; SPACES],
            dense_free: 0,
            young: Vec::new(),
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

    /// The descriptor of the arena whose chunk holds `addr`, or `None` when `addr` is outside
    /// the reservation, and the offset of `addr` inside its chunk. The descriptor is null for
    /// chunks that are not arenas.
    #[inline]
    fn locate(&self, addr: usize) -> Option<(*mut Arena, usize)> {
        let offset = addr.wrapping_sub(self.region.addr());
        if offset >= self.region.size() {
            return None;
        }
        let arena = self
            .table
            .get(offset >> ARENA_SHIFT)
            .copied()
            .unwrap_or(ptr::null_mut());
        Some((arena, offset & (ARENA_SIZE - 1)))
    }

    /// The reservation's addresses: every arena object lies inside.
    pub fn span(&self) -> Range<usize> {
        self.region.addr()..self.region.addr() + self.region.size()
    }

    /// Publishes the consumed part of `cursor` before anyone changes its allocation bits.
    pub fn publish(&self, cursor: &mut Cursor) {
        if cursor.settled != cursor.top {
            // SAFETY: one mutator owns the live cursor and its descriptor; no arena
            // iterator runs while the grant is published.
            let arena = unsafe { &mut *cursor.arena };
            debug_assert_eq!(self.table[arena.chunk], cursor.arena);
            arena.publish(&cursor.pending(arena), cursor.release);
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
        reuse: bool,
        poison: bool,
    ) -> (usize, bool, bool, bool) {
        let (arena, offset) = self.locate(addr).expect("an arena object");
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
            if reuse && cursor.top.addr() != 0 && addr + entry.class.bytes() == cursor.top.addr() {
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

    /// The allocated arena object whose slot contains `addr`, if any.
    #[inline]
    pub fn object_containing(&self, addr: usize, cursors: Cursors<'_>) -> Option<NonNull<GcHeader>> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        let arena = unsafe { arena.as_ref() }?;
        arena.object_containing(offset, cursors)
    }

    /// Marks the arena object starting at `addr` for `walk`, with one
    /// lookup: `Some((already old or kept young in a minor, newly marked))`, or `None`
    /// outside the reservation.
    /// An inactive chunk reports `(false, false)`: never marked, never old.
    #[inline]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "marking writes to the arena descriptors this table owns"
    )]
    pub(crate) fn mark(&mut self, addr: usize, walk: Mark, age_leaves: bool) -> Option<(bool, bool)> {
        let offset = addr.wrapping_sub(self.region.addr());
        // Every published chunk is inside the reservation. Test its table index first,
        // so an arena edge does not also need the reservation's upper bound.
        let arena = self
            .table
            .get(offset >> ARENA_SHIFT)
            .copied()
            .unwrap_or(ptr::null_mut());
        // SAFETY: non-null table entries are live descriptors owned by this table.
        if let Some(arena) = unsafe { arena.as_mut() } {
            return Some(arena.mark(offset & (ARENA_SIZE - 1), walk, age_leaves));
        }
        let inside = offset < self.region.size();
        debug_assert!(!inside, "{addr:#x} points into a chunk that is not an arena");
        inside.then_some((false, false))
    }

    /// Makes a marked survivor old when the minor cannot retain its incoming remembered edges.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "promotion writes to the arena descriptors this table owns"
    )]
    pub(crate) fn promote_kept(&mut self, addr: usize) -> bool {
        let Some((arena, offset)) = self.locate(addr) else {
            return false;
        };
        // SAFETY: a retained object still has a published descriptor owned by this table.
        let arena = unsafe { arena.as_mut() }.expect("a kept arena object");
        debug_assert!(arena.bit(MARKS, offset) && !arena.bit(OLD, offset));
        let slot = arena.slot_of(offset);
        *arena.at_mut(OLD, slot / 64) |= 1 << (slot % 64);
        true
    }

    /// Records that the arena object starting at `addr` is registered for finalization:
    /// `Some(true)` the first time, `Some(false)` after, `None` outside the reservation.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "registration writes to the arena descriptors this table owns"
    )]
    pub fn register(&mut self, addr: usize) -> Option<bool> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        Some(unsafe { arena.as_mut() }.is_some_and(|arena| arena.register(offset)))
    }

    /// Clears the finalization registration of the arena object starting at `addr`; false
    /// outside the reservation.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "registration writes to the arena descriptors this table owns"
    )]
    pub fn unregister(&mut self, addr: usize) -> bool {
        let Some((arena, offset)) = self.locate(addr) else {
            return false;
        };
        // SAFETY: non-null table entries are live descriptors owned by this table.
        if let Some(arena) = unsafe { arena.as_mut() } {
            arena.unregister(offset);
        }
        true
    }

    /// Whether the arena object starting at `addr` is registered for finalization; `None`
    /// outside the reservation.
    pub fn is_registered(&self, addr: usize) -> Option<bool> {
        self.test(addr, REGISTERED)
    }

    /// Slot size of the arena object starting at `addr`; `None` outside the reservation or in
    /// a chunk that is not an arena.
    pub fn capacity(&self, addr: usize) -> Option<usize> {
        let (arena, _) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        unsafe { arena.as_ref() }.map(|arena| arena.class.bytes())
    }

    /// Whether the arena object starting at `addr` has its bit set in bitmap `map`; `None`
    /// outside the reservation.
    fn test(&self, addr: usize, map: usize) -> Option<bool> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        Some(unsafe { arena.as_ref() }.is_some_and(|arena| arena.bit(map, offset)))
    }

    /// Whether the arena object starting at `addr` survives as marking stands: marked, or
    /// with `minor` (a minor collection, never during a major cycle) old. One descriptor
    /// lookup answers both. `None` outside the reservation.
    #[inline]
    pub fn survives(&self, addr: usize, minor: bool) -> Option<bool> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        Some(unsafe { arena.as_ref() }.is_some_and(|arena| arena.survives(offset, minor)))
    }

    /// Whether the arena object starting at `addr` is marked; `None` outside the reservation.
    pub fn is_marked(&self, addr: usize) -> Option<bool> {
        self.test(addr, MARKS)
    }

    /// Whether the arena object starting at `addr` is old; `None` outside the reservation.
    pub fn is_old(&self, addr: usize) -> Option<bool> {
        self.test(addr, OLD)
    }

    /// [`Self::is_old`] for a minor collection's root filter, answered from the arena
    /// descriptor alone when its arena holds no young object: `None` outside the reservation
    /// or in a chunk that is not an arena. Valid only outside a major cycle, where an arena
    /// off the young list holds only old objects ([`Arena::mark`]).
    #[inline]
    pub fn is_old_outside_major(&self, addr: usize) -> Option<bool> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        let arena = unsafe { arena.as_ref() }?;
        Some(!arena.young || arena.bit(OLD, offset))
    }

    /// Whether the arena object starting at `addr` is frozen; `None` outside the reservation.
    pub fn is_frozen(&self, addr: usize) -> Option<bool> {
        self.test(addr, FROZEN)
    }

    /// Points an exhausted `cursor` of `space` at up to `max_slots` free slots: further
    /// slots of its arena, then the arena [`Self::take_listed`] picks among those of the
    /// space a sweep left with room, then a new arena. Every arena a cursor takes joins
    /// the young list.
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
        loop {
            if let Some(arena) = NonNull::new(cursor.arena) {
                // SAFETY: a cursor's arena is a live descriptor owned by this table.
                let arena = unsafe { arena.as_ref() };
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
            // SAFETY: the arena is a live descriptor owned by this table; the place
            // expressions create no references.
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

    /// Takes the listed arena of `class` that a cursor should fill next; `None` when an
    /// empty chunk is the better choice or nothing is listed.
    ///
    /// Sparse arenas come first. A dense arena's holes scatter the objects a cursor puts
    /// there between old ones (pi's event fan-out spent a tenth of its mutator time on the
    /// cache misses), so an empty chunk is preferred to them while the holes passed over
    /// stay within the [`HOLE_SHARE`] of the committed bytes; past it the cursor fills the
    /// emptiest dense arenas of its class until they are. A cursor thus takes an empty
    /// chunk past a listed dense arena only while all the unused holes cost at most that
    /// share.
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

    /// Reuses a committed empty chunk, or commits one, as an arena of `class`.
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
        } else if let Some(chunk) = self.spare_chunks.pop() {
            // SAFETY: chunk < table.len() <= chunk_capacity, inside the reservation.
            let base = unsafe { self.region.base().add(chunk * ARENA_SIZE) };
            Box::new(Arena::new(base, chunk, class, space))
        } else {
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
                    // The part already mapped may still hold this chunk.
                    count = count.min((self.region.size() / ARENA_SIZE).saturating_sub(chunk));
                    if count == 0 {
                        return Err(error);
                    }
                }
                self.region.commit(chunk * ARENA_SIZE, count * ARENA_SIZE)?;
                self.committed_end += count;
            }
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
        if self.cached_chunks.len() < cache_chunks {
            if poison {
                // A different class may reuse this chunk. Make every possible free slot
                // uniformly poisoned, even if it spans both formerly free and used slots.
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
        while self.cached_chunks.len() > keep {
            let arena = self.cached_chunks.pop().expect("an excess chunk");
            self.decommit_chunk(arena.chunk);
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
        (self.open + self.cached_chunks.len() + self.spare_chunks.len()) * ARENA_SIZE
    }

    /// Per size class, the arenas open and the bytes of their allocated slots.
    pub fn class_usage(&self, cursors: Cursors<'_>) -> [(usize, usize); CLASS_COUNT] {
        let mut usage = [(0, 0); CLASS_COUNT];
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
        let lists: usize = self.available.iter().flatten().flatten().map(Vec::capacity).sum::<usize>()
            + self.free_chunks.capacity()
            + self.cached_chunks.capacity()
            + self.young.capacity();
        descriptors + self.table.capacity() * size_of::<*mut Arena>() + lists * size_of::<usize>()
    }

    /// Frees every object `scope` frees, handing it to `release` first (and with `poison`
    /// filling its slot with [`POISON`] after). Empty arenas close; up to `cache_chunks`
    /// empty chunks stay committed. Arenas with free slots are available for allocation
    /// even when the next minor must sweep them again. Reset cursors before sweeping.
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        cache_chunks: usize,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        self.trim_cache(cache_chunks);
        let mut young = mem::take(&mut self.young);
        let slots = self.table.len();
        if scope == Scope::Full {
            for list in self.available.iter_mut().flatten().flatten() {
                list.clear();
            }
            self.dense_free = 0;
        }
        let mut census = Census::default();
        let mut sweep = |chunk: usize| {
            let entry = self.table[chunk];
            // SAFETY: non-null table entries are live descriptors owned by this table, and
            // nothing else refers to them during the sweep.
            let Some(arena) = (unsafe { entry.as_mut() }) else {
                return false;
            };
            if scope == Scope::Full {
                arena.available = None;
            }
            let counts = arena.sweep(scope, poison, release);
            let free = arena.slot_count - counts.objects;
            let listed = arena.available.is_some().then_some(arena.listed_free);
            arena.young = counts.retained_young != 0;
            let young = arena.young;
            census = census.plus(counts);
            if counts.objects == 0 {
                self.close_arena(chunk, cache_chunks, poison);
                return false;
            }
            // A retained arena that lost objects since it was listed may change band.
            if listed != Some(free) {
                self.unlist(entry);
                if free != 0 {
                    self.list(entry, free);
                }
            }
            young
        };
        match scope {
            Scope::Young => young.retain(|&chunk| sweep(chunk)),
            Scope::Full => {
                young.clear();
                for chunk in 0..slots {
                    sweep(chunk);
                }
            }
        }
        self.young = young;
        census
    }

    /// The first free slot holding bytes other than zeros (never used since its chunk was
    /// committed) or [`POISON`] (freed by a poisoning sweep), with the address of the first
    /// such byte; meaningful only while every sweep has poisoned.
    pub fn written_free_slot(&self, cursors: Cursors<'_>) -> Option<(usize, usize)> {
        self.arenas()
            .find_map(|arena| arena.written_free_slot(&arena.pending(cursors)))
    }

    /// Every arena descriptor in use.
    fn arenas(&self) -> impl Iterator<Item = &Arena> + '_ {
        self.table
            .iter()
            // SAFETY: non-null table entries are live descriptors owned by this table.
            .filter_map(|&arena| unsafe { arena.as_ref() })
    }

    /// The arenas on the young list.
    fn young_arenas(&self) -> impl Iterator<Item = &Arena> + '_ {
        self.young
            .iter()
            // SAFETY: young chunks are arenas; their descriptors are owned by this table.
            .filter_map(|&chunk| unsafe { self.table[chunk].as_ref() })
    }

    /// Every allocated arena object, in address order.
    pub fn objects<'a>(
        &'a self,
        cursors: Cursors<'a>,
    ) -> impl Iterator<Item = NonNull<GcHeader>> + 'a {
        self.arenas()
            .flat_map(move |arena| arena.objects(arena.pending(cursors)))
    }

    /// Every young arena object.
    pub fn young_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.young_arenas()
            .flat_map(|arena| arena.objects_where([ALLOCATED], [OLD]))
    }

    /// Every marked young arena object.
    pub fn marked_young(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.young_arenas()
            .flat_map(|arena| arena.objects_where([ALLOCATED, MARKS], [OLD]))
    }

    /// Makes every young arena object old and empties the young list. Every cursor must be
    /// reset before the next allocation.
    pub fn promote(&mut self) -> Census {
        let chunks = mem::take(&mut self.young);
        chunks
            .into_iter()
            // SAFETY: young chunks are arenas; their descriptors are owned by this table and
            // nothing else refers to them.
            .filter_map(|chunk| unsafe { self.table[chunk].as_mut() })
            .map(Arena::promote)
            .fold(Census::default(), Census::plus)
    }

    /// Every frozen arena object.
    pub fn frozen(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.arenas()
            .flat_map(|arena| arena.objects_where([FROZEN], []))
    }

    /// Freezes every allocated arena object and returns how many arena objects are frozen.
    pub fn freeze(&mut self) -> usize {
        self.table
            .iter_mut()
            // SAFETY: non-null table entries are live descriptors owned by this table, and
            // nothing else refers to them while the table is borrowed mutably.
            .filter_map(|arena| unsafe { (*arena).as_mut() })
            .map(Arena::freeze)
            .sum()
    }

    /// Unfreezes every arena object.
    pub fn unfreeze(&mut self) {
        for arena in &mut self.table {
            // SAFETY: as in `freeze`.
            if let Some(arena) = unsafe { (*arena).as_mut() } {
                arena.unfreeze();
            }
        }
    }

    /// Unmarks every arena object (an abandoned marking cycle).
    pub fn clear_marks(&mut self) {
        for arena in &mut self.table {
            // SAFETY: as in `freeze`.
            if let Some(arena) = unsafe { (*arena).as_mut() } {
                arena.clear_marks();
            }
        }
    }
}

impl Drop for Arenas {
    fn drop(&mut self) {
        let mut used =
            Vec::with_capacity(self.open + self.cached_chunks.len() + self.spare_chunks.len());
        for &arena in &self.table {
            if !arena.is_null() {
                // SAFETY: every non-null entry came from `Box::into_raw` and is freed only here.
                used.push(unsafe { Box::from_raw(arena) }.chunk);
            }
        }
        // SAFETY: the region is taken or dropped once, here.
        let region = unsafe { ManuallyDrop::take(&mut self.region) };
        if !self.recycle {
            return;
        }
        used.extend(self.cached_chunks.iter().map(|arena| arena.chunk));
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

/// Every cursor of a heap, for walks that must see the slots a cursor has handed out but
/// not published yet.
#[derive(Clone, Copy)]
pub struct Cursors<'a> {
    pub shared: &'a SharedCursors,
    pub functions: &'a FunctionCursors,
}

/// Which arenas an object is allocated in. A space has its own free-slot lists, so its
/// objects never share an arena with another space's objects of the same size.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Space {
    /// Objects of every kind but functions.
    Shared,
    /// Function objects. A program makes them next to the short-lived objects that use
    /// them (a promise's resolving functions, a callback's closure) but touches them far
    /// less: in a shared arena they spread the hot objects over more cache lines (pi's
    /// event fan-out allocates three functions among six promises per update, all of
    /// one size class).
    Functions,
}

/// Number of spaces.
const SPACES: usize = 2;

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
            // SAFETY: a contiguous grant has a live descriptor of the cursor's class.
            let arena = unsafe { &*self.arena };
            // Count from the slot reciprocal instead of dividing by the class size.
            arena.slot_of(self.limit.addr() - self.top.addr() - 1) + 1
        } else {
            0
        }
    }

    fn contains(&self, addr: usize) -> bool {
        self.settled.addr() <= addr && addr < self.top.addr()
    }

    fn pending(&self, arena: &Arena) -> Range<usize> {
        if self.settled == self.top || !ptr::eq(self.arena, arena) {
            return 0..0;
        }
        let base = arena.base.addr().get();
        arena.slot_of(self.settled.addr() - base)..arena.slot_of(self.top.addr() - base - 1) + 1
    }

    /// Revokes the unused part after the consumed bits were published, keeping the arena.
    pub(crate) fn revoke(&mut self) {
        debug_assert_eq!(self.settled, self.top);
        if self.free != 0 {
            self.next_word = self.next_word.min(self.word);
        } else if self.top != self.limit {
            // SAFETY: an unexhausted run has a live arena, and `top` points at a slot in it.
            let arena = unsafe { &*self.arena };
            let slot = arena.slot_of(self.top.addr() - arena.base.addr().get());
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

    /// `shared` with no function cursor in use.
    fn all(shared: &super::SharedCursors) -> super::Cursors<'_> {
        const IDLE: &super::FunctionCursors = &[Cursor::EMPTY; CLASS_COUNT];
        super::Cursors {
            shared,
            functions: IDLE,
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
            assert!(arenas.locate(base + 8).is_some_and(|(arena, _)| !arena.is_null()));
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
        arenas.sweep(Scope::Young, false, 0, &mut |_| {});
        // All three have free slots. Take one; the minor closes the other two while
        // they are still listed as available and promotes the new occupant of the third.
        let live = allocate(&mut arenas);
        arenas.mark(live.addr().get(), Mark::Minor, false);
        let next = arenas.sweep(Scope::Young, false, 0, &mut |_| {});
        assert_eq!((next.freed_objects, next.promoted_objects), (3, 1));
        assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
        for _ in 0..3 {
            assert_ne!(allocate(&mut arenas), live);
        }
        assert_eq!(arenas.committed_bytes(), 3 * ARENA_SIZE);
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
        arenas.sweep(Scope::Young, false, 0, &mut |_| {});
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
        let chunk = |slot: NonNull<u8>| (slot.addr().get() - base) / ARENA_SIZE;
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
        assert_ne!(chunk(function), chunk(shared));
        for slot in [function, shared] {
            arenas.mark(slot.addr().get(), Mark::Minor, false);
        }
        arenas.sweep(Scope::Young, false, 0, &mut |_| {});
        // Both arenas are listed and nearly empty: each space takes its own.
        assert_eq!(chunk(take(&mut arenas, Space::Shared)), chunk(shared));
        assert_eq!(chunk(take(&mut arenas, Space::Functions)), chunk(function));
        assert_eq!(arenas.committed_bytes(), 2 * ARENA_SIZE);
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
        let minor = arenas.sweep(Scope::Young, false, 0, &mut |_| {});
        assert_eq!(minor.promoted_bytes, class.bytes());

        let mut cursor = Cursor::EMPTY;
        arenas
            .refill(&mut cursor, Space::Shared, class, 64, Release::NotNeeded)
            .expect("refill");
        cursor
            .take(class.bytes(), Release::NotNeeded)
            .expect("slot");
        arenas.publish(&mut cursor);
        let major = arenas.sweep(Scope::Full, false, 0, &mut |_| {});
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
            arenas.sweep(Scope::Full, poison, 1, &mut |dead| {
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
            arenas.sweep(Scope::Full, poison, 1, &mut |_| {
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
        arenas.sweep(Scope::Young, false, 0, &mut |_| {});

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
        arenas.sweep(Scope::Young, false, 0, &mut |_| {});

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
        let census = arenas.sweep(Scope::Full, false, 0, &mut |_| released += 1);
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
        let census = arenas.sweep(Scope::Full, false, 0, &mut |_| released += 1);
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
