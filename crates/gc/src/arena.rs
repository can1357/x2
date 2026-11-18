//! Small-object arenas: `256 KiB` chunks of one size class, carved from a single reservation
//! below `2**47`, with side allocation, mark, age and freeze bitmaps.
//!
//! The reservation is mapped inaccessible once at heap creation; a chunk becomes readable
//! and writable when it becomes an arena, and inaccessible again when a sweep leaves it
//! empty. An arena's descriptor sits in a table indexed by chunk number, so mapping any
//! address to the object around it is a subtract, a shift, a table load, a division and a
//! bitmap test ([`Arenas::object_containing`]).
//!
//! Freed slots are not cleared: the sweep only updates bitmaps, and allocation writes the
//! header and, unless the caller initialises the object itself, zeroes the payload. Only
//! objects of kinds with a release function are visited when they die (the `release`
//! bitmap), so a sweep costs a few word operations per 64 slots.
//!
//! Generations live in place. A minor visits only arenas a cursor allocated from or the
//! previous minor left with objects kept young for finalization.

use core::mem;
use core::ptr::{self, NonNull};
use core::slice;

use abi::GcHeader;

use crate::error::HeapError;
use crate::mapping::{Access, Mapping};
use crate::size_class::{CLASS_COUNT, SizeClass};

/// Bytes per arena chunk; chunks are aligned to their size inside the reservation.
pub const ARENA_SIZE: usize = 1 << ARENA_SHIFT;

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

/// Which walk discovered an object. Minor roots promote immediately; the later rescue
/// walk marks without ageing. Majors defer the side age update until their final sweep
/// so the remark can still find young objects marked between slices.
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
            promoted_objects: self.promoted_objects + other.promoted_objects,
            promoted_bytes: self.promoted_bytes + other.promoted_bytes,
            retained_young: self.retained_young + other.retained_young,
            retained_bytes: self.retained_bytes + other.retained_bytes,
        }
    }
}

/// The positions of the set bits of a word, lowest first.
struct Bits(u64);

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
    /// Whole slots that fit in the chunk; any tail beyond them is never handed out.
    slot_count: usize,
    /// `ceil(2**32 / class.bytes())`: [`Self::slot_of`] divides by the slot size with one
    /// multiplication.
    slot_magic: u64,
    /// Set while the arena may hold young objects and needs the next minor sweep.
    young: bool,
    /// Index in the class's free-slot list, if listed. A retained young arena can be
    /// swept again without a cursor having taken it off that list.
    available: Option<usize>,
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
    fn new(base: NonNull<u8>, chunk: usize, class: SizeClass) -> Self {
        let slot_count = ARENA_SIZE / class.bytes();
        let words = slot_count.div_ceil(64);
        Self {
            base,
            chunk,
            class,
            slot_count,
            slot_magic: (1_u64 << MAGIC_SHIFT).div_ceil(class.bytes() as u64),
            young: false,
            available: None,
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

    /// The allocated object whose slot contains byte `offset` of the chunk.
    fn object_containing(&self, offset: usize) -> Option<NonNull<GcHeader>> {
        let slot = self.slot_of(offset);
        if slot < self.slot_count && self.is_allocated(slot) {
            Some(self.slot(slot))
        } else {
            None
        }
    }

    /// Marks the slot for `walk`, returning its previous age and whether the mark is new.
    fn mark(&mut self, offset: usize, walk: Mark) -> (bool, bool) {
        let slot = self.slot_of(offset);
        debug_assert!(
            offset.is_multiple_of(self.class.bytes())
                && slot < self.slot_count
                && self.is_allocated(slot),
            "marking offset {offset:#x}, which is not the start of an allocated slot"
        );
        let (word, bit) = (slot / 64, 1 << (slot % 64));
        let old = self.at(OLD, word) & bit != 0;
        if old && walk != Mark::Major {
            return (true, false);
        }
        let marks = self.at_mut(MARKS, word);
        let unmarked = *marks & bit == 0;
        *marks |= bit;
        if walk == Mark::Minor {
            *self.at_mut(OLD, word) |= bit;
        }
        (old, unmarked)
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

    /// Whether bit `offset / slot size` of bitmap `map` is set.
    fn bit(&self, map: usize, offset: usize) -> bool {
        let slot = self.slot_of(offset);
        self.at(map, slot / 64) & (1 << (slot % 64)) != 0
    }

    /// Hands every object `scope` frees whose kind has a release function to `release`, and
    /// counts what the sweep keeps, frees and promotes. Bitmaps are left untouched;
    /// [`Self::reclaim`] applies the sweep.
    fn release_dead(&self, scope: Scope, release: &mut impl FnMut(NonNull<GcHeader>)) -> Census {
        let mut kept = 0;
        let mut freed = 0;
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
            for bit in Bits(dead & self.at(RELEASE, word)) {
                release(self.slot(word * 64 + bit));
            }
            kept += survivors.count_ones() as usize;
            freed += dead.count_ones() as usize;
            // A minor never marks an already-old slot: marks with OLD are exactly
            // ordinary promotions; marks without OLD were reached only by rescue.
            match scope {
                Scope::Young => {
                    promoted += (marks & old).count_ones() as usize;
                    retained_young += (marks & !old).count_ones() as usize;
                }
                Scope::Full => promoted += (marks & !old).count_ones() as usize,
            }
        }
        let slot_size = self.class.bytes();
        Census {
            objects: kept,
            bytes: kept * slot_size,
            freed_objects: freed,
            freed_bytes: freed * slot_size,
            promoted_objects: promoted,
            promoted_bytes: promoted * slot_size,
            retained_young,
            retained_bytes: retained_young * slot_size,
        }
    }

    /// Frees every slot `scope` frees (by clearing its bits; with `poison` the freed slots are
    /// also filled with [`POISON`], else their bytes stay as they are) and clears all marks.
    fn reclaim(&mut self, scope: Scope, poison: bool) {
        for word in 0..self.word_count() {
            let survivors = match scope {
                Scope::Young => self.at(MARKS, word) | self.at(OLD, word),
                Scope::Full => self.at(MARKS, word),
            };
            if poison {
                for bit in Bits(self.at(ALLOCATED, word) & !survivors) {
                    let slot = self.slot(word * 64 + bit).cast::<u8>();
                    // SAFETY: a dead object's slot, `class.bytes()` long inside the chunk; the
                    // sweep released it and nothing may refer to it any more.
                    unsafe { slot.as_ptr().write_bytes(POISON, self.class.bytes()) };
                }
            }
            *self.at_mut(ALLOCATED, word) = survivors;
            if scope == Scope::Full {
                *self.at_mut(OLD, word) = survivors;
            }
            *self.at_mut(REGISTERED, word) &= survivors;
            *self.at_mut(RELEASE, word) &= survivors;
            *self.at_mut(MARKS, word) = 0;
        }
    }

    /// [`Arenas::written_free_slot`] for this arena.
    fn written_free_slot(&self) -> Option<(usize, usize)> {
        let size = self.class.bytes();
        (0..self.slot_count)
            .filter(|&slot| !self.is_allocated(slot))
            .find_map(|slot| {
                let start = self.slot(slot).cast::<u8>().as_ptr();
                // SAFETY: a free slot of this committed chunk: `size` readable bytes that no
                // object owns.
                let bytes = unsafe { slice::from_raw_parts(start, size) };
                let fill = bytes[0];
                let fill = if fill == POISON { POISON } else { 0 };
                bytes
                    .iter()
                    .position(|&byte| byte != fill)
                    .map(|offset| (start.addr(), start.addr() + offset))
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
    region: Mapping,
    /// Chunks the reservation holds.
    chunk_capacity: usize,
    /// Descriptor per chunk, indexed by chunk number; null for chunks that are not arenas.
    /// Descriptors come from `Box::into_raw` and are freed when their arena closes or on drop.
    table: Vec<*mut Arena>,
    /// Chunks that are arenas.
    open: usize,
    /// Chunks below `table.len()` that are not arenas, reusable by any class.
    free_chunks: Vec<usize>,
    /// Per class, the arenas a sweep left with free slots, not yet given to a cursor.
    available: [Vec<usize>; CLASS_COUNT],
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
        let region = Mapping::map_low(bytes, ARENA_SIZE, Access::Reserved)?;
        Ok(Self {
            region,
            chunk_capacity: bytes / ARENA_SIZE,
            table: Vec::new(),
            open: 0,
            free_chunks: Vec::new(),
            available: [const { Vec::new() }; CLASS_COUNT],
            young: Vec::new(),
        })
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

    /// Reclaims an unpublished slot, returning its size, age, freeze bit and cursor reuse;
    /// with `poison` the slot is filled with [`POISON`], as a sweep fills what it frees.
    ///
    /// # Safety
    /// `addr` starts a live unpublished arena object whose size class owns `cursor`.
    pub unsafe fn discard(
        &mut self,
        addr: usize,
        cursor: &mut Cursor,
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
        if cursor.arena == arena {
            if reuse && cursor.alloc_word == entry.at_mut(ALLOCATED, word) {
                // Preserve a capped cursor's rewind position.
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
    pub fn object_containing(&self, addr: usize) -> Option<NonNull<GcHeader>> {
        let (arena, offset) = self.locate(addr)?;
        // SAFETY: non-null table entries are live descriptors owned by this table.
        unsafe { arena.as_ref() }?.object_containing(offset)
    }

    /// Marks the arena object starting at `addr` for `walk`, with one
    /// lookup: `Some((old, newly marked))`, or `None` outside the reservation. A chunk of the
    /// reservation that is not an arena reports `(false, false)`: never marked, never old.
    #[inline]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "marking writes to the arena descriptors this table owns"
    )]
    pub(crate) fn mark(&mut self, addr: usize, walk: Mark) -> Option<(bool, bool)> {
        let (arena, offset) = self.locate(addr)?;
        debug_assert!(
            !arena.is_null(),
            "{addr:#x} points into a chunk that is not an arena"
        );
        // SAFETY: non-null table entries are live descriptors owned by this table.
        Some(unsafe { arena.as_mut() }.map_or((false, false), |arena| arena.mark(offset, walk)))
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

    /// Whether the arena object starting at `addr` is marked; `None` outside the reservation.
    pub fn is_marked(&self, addr: usize) -> Option<bool> {
        self.test(addr, MARKS)
    }

    /// Whether the arena object starting at `addr` is old; `None` outside the reservation.
    pub fn is_old(&self, addr: usize) -> Option<bool> {
        self.test(addr, OLD)
    }

    /// Whether the arena object starting at `addr` is frozen; `None` outside the reservation.
    pub fn is_frozen(&self, addr: usize) -> Option<bool> {
        self.test(addr, FROZEN)
    }

    /// Points `cursor` at the next free slots of `class`: further words of its arena, then
    /// arenas a sweep left with room, then a new arena. Every arena a cursor takes joins the
    /// young list.
    pub fn refill(&mut self, cursor: &mut Cursor, class: SizeClass) -> Result<(), HeapError> {
        loop {
            if let Some(arena) = NonNull::new(cursor.arena) {
                // SAFETY: a cursor's arena is a live descriptor owned by this table.
                let found = unsafe { arena.as_ref() }.next_free_word(cursor.next_word);
                if let Some((word, free)) = found {
                    cursor.start_word(arena, word, free);
                    return Ok(());
                }
            }
            let arena = match self.available[class.index()].pop() {
                Some(chunk) => self.table[chunk],
                None => self.open_arena(class)?.as_ptr(),
            };
            // SAFETY: the arena is a live descriptor owned by this table; the place
            // expressions create no references.
            unsafe {
                (*arena).available = None;
                if !(*arena).young {
                    (*arena).young = true;
                    self.young.push((*arena).chunk);
                }
            }
            cursor.arena = arena;
            cursor.next_word = 0;
        }
    }

    /// Commits an unused chunk as an empty arena of `class`.
    fn open_arena(&mut self, class: SizeClass) -> Result<NonNull<Arena>, HeapError> {
        let chunk = match self.free_chunks.pop() {
            Some(chunk) => chunk,
            None if self.table.len() < self.chunk_capacity => self.table.len(),
            None => {
                return Err(HeapError::ReservationFull {
                    reserved: self.region.size(),
                });
            }
        };
        let offset = chunk * ARENA_SIZE;
        if let Err(error) = self.region.commit(offset, ARENA_SIZE) {
            if chunk < self.table.len() {
                self.free_chunks.push(chunk);
            }
            return Err(error);
        }
        // SAFETY: chunk < chunk_capacity, so the chunk lies inside the reservation.
        let base = unsafe { self.region.base().add(offset) };
        let arena = Box::into_raw(Box::new(Arena::new(base, chunk, class)));
        if chunk == self.table.len() {
            self.table.push(arena);
        } else {
            self.table[chunk] = arena;
        }
        self.open += 1;
        // SAFETY: `Box::into_raw` never returns null.
        Ok(unsafe { NonNull::new_unchecked(arena) })
    }

    /// Returns `chunk`'s memory to the system and frees its descriptor.
    fn close_arena(&mut self, chunk: usize) {
        let arena = self.table[chunk];
        // A minor may empty a retained arena before a cursor reuses its free slots.
        // SAFETY: `chunk` names a live descriptor, still owned by the table.
        let entry = unsafe { &*arena };
        if let Some(index) = entry.available {
            let list = &mut self.available[entry.class.index()];
            list.swap_remove(index);
            if let Some(&moved) = list.get(index) {
                // SAFETY: the free list contains distinct, live chunks.
                unsafe { (*self.table[moved]).available = Some(index) };
            }
        }
        self.table[chunk] = ptr::null_mut();
        // SAFETY: the entry came from `Box::into_raw`, and it was just removed from the table.
        drop(unsafe { Box::from_raw(arena) });
        self.region.decommit(chunk * ARENA_SIZE, ARENA_SIZE);
        self.free_chunks.push(chunk);
        self.open -= 1;
    }

    /// Bytes of arena memory committed: whole chunks.
    pub const fn committed_bytes(&self) -> usize {
        self.open * ARENA_SIZE
    }

    /// Per size class, the arenas open and the bytes of their allocated slots.
    pub fn class_usage(&self) -> [(usize, usize); CLASS_COUNT] {
        let mut usage = [(0, 0); CLASS_COUNT];
        for arena in self.arenas() {
            let words = arena.words;
            let slots: usize = arena.bits[ALLOCATED * words..(ALLOCATED + 1) * words]
                .iter()
                .map(|word| word.count_ones() as usize)
                .sum();
            let entry = &mut usage[arena.class.index()];
            entry.0 += 1;
            entry.1 += slots * arena.class.bytes();
        }
        usage
    }

    /// Bytes of Rust-heap memory the arena bookkeeping holds: descriptors with their side
    /// bitmaps, the chunk table and the chunk lists.
    pub fn side_bytes(&self) -> usize {
        let descriptors: usize = self
            .arenas()
            .map(|arena| size_of::<Arena>() + arena.bits.len() * size_of::<u64>())
            .sum();
        let lists: usize = self.available.iter().map(Vec::capacity).sum::<usize>()
            + self.free_chunks.capacity()
            + self.young.capacity();
        descriptors + self.table.capacity() * size_of::<*mut Arena>() + lists * size_of::<usize>()
    }

    /// Frees every object `scope` frees, handing it to `release` first (and with `poison`
    /// filling its slot with [`POISON`] after). Empty arenas are closed. Arenas with free
    /// slots are available for allocation even when the next minor must sweep them again.
    /// Reset all cursors before the next allocation.
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        let mut young = mem::take(&mut self.young);
        let slots = self.table.len();
        if scope == Scope::Full {
            for list in &mut self.available {
                list.clear();
            }
        }
        let mut census = Census::default();
        let mut sweep = |chunk: usize| {
            // SAFETY: non-null table entries are live descriptors owned by this table, and
            // nothing else refers to them during the sweep.
            let Some(arena) = (unsafe { self.table[chunk].as_mut() }) else {
                return false;
            };
            if scope == Scope::Full {
                arena.available = None;
            }
            let counts = arena.release_dead(scope, release);
            let (class, slot_count) = (arena.class, arena.slot_count);
            census = census.plus(counts);
            if counts.objects == 0 {
                self.close_arena(chunk);
                return false;
            }
            arena.reclaim(scope, poison);
            if counts.objects < slot_count && arena.available.is_none() {
                let list = &mut self.available[class.index()];
                arena.available = Some(list.len());
                list.push(chunk);
            }
            arena.young = counts.retained_young != 0;
            arena.young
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
    pub fn written_free_slot(&self) -> Option<(usize, usize)> {
        self.arenas().find_map(Arena::written_free_slot)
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
    pub fn objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.arenas()
            .flat_map(|arena| arena.objects_where([ALLOCATED], []))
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
        for &arena in &self.table {
            if !arena.is_null() {
                // SAFETY: every non-null entry came from `Box::into_raw` and is freed only here.
                drop(unsafe { Box::from_raw(arena) });
            }
        }
    }
}

/// Per-class allocation cursor: the free slots of one bitmap word of one arena.
///
/// Popping a slot is a `trailing_zeros`, a bit clear, a bitmap-bit set and a multiply-add.
/// Anything that frees slots or closes arenas must reset every cursor to [`Cursor::EMPTY`],
/// because `free` is a snapshot of the bitmap. The heap caps `free` at refill so that the
/// cursor never hands out more slots than the collection triggers allow.
#[derive(Clone, Copy)]
pub struct Cursor {
    /// Free slots of the current word not yet handed out.
    free: u64,
    /// Address of the first slot covered by the current word.
    word_base: *mut u8,
    /// The allocation-bitmap word `free` was taken from.
    alloc_word: *mut u64,
    /// The release-bitmap word for the same slots.
    release_word: *mut u64,
    /// The arena being allocated from; null before the first refill.
    arena: *mut Arena,
    /// Next bitmap word of `arena` to inspect.
    next_word: usize,
}

impl Cursor {
    /// Byte offset of `free` (`u64`): the free slots of the current word, one bit each.
    pub const FREE_OFFSET: usize = mem::offset_of!(Self, free);
    /// Byte offset of `word_base` (`*mut u8`): the address of the current word's slot 0.
    pub const WORD_BASE_OFFSET: usize = mem::offset_of!(Self, word_base);
    /// Byte offset of `alloc_word` (`*mut u64`): the allocation-bitmap word of `free`.
    pub const ALLOC_WORD_OFFSET: usize = mem::offset_of!(Self, alloc_word);
    /// Byte offset of `release_word` (`*mut u64`): the release-bitmap word of `free`.
    pub const RELEASE_WORD_OFFSET: usize = mem::offset_of!(Self, release_word);

    /// A cursor with nothing to hand out.
    pub const EMPTY: Self = Self {
        free: 0,
        word_base: ptr::null_mut(),
        alloc_word: ptr::null_mut(),
        release_word: ptr::null_mut(),
        arena: ptr::null_mut(),
        next_word: 0,
    };

    /// Takes the lowest free slot of the current word and marks it allocated; with
    /// [`Release::Needed`] also marks it as needing its kind's release function when it dies.
    /// The slot is 16-byte aligned, `slot_size` (the class size) long, and holds whatever
    /// its previous object left.
    #[inline(always)]
    pub const fn pop(&mut self, slot_size: usize, release: Release) -> Option<NonNull<u8>> {
        if self.free == 0 {
            return None;
        }
        let bit = self.free.trailing_zeros();
        self.free &= self.free - 1;
        // SAFETY: `free` is nonzero only after `start_word`, which pointed `alloc_word` and
        // `release_word` at bitmap words of a live arena.
        unsafe {
            *self.alloc_word |= 1 << bit;
            if matches!(release, Release::Needed) {
                *self.release_word |= 1 << bit;
            }
        }
        let slot = self.word_base.wrapping_add(bit as usize * slot_size);
        // SAFETY: the slot lies inside a committed arena chunk, which never starts at zero.
        Some(unsafe { NonNull::new_unchecked(slot) })
    }

    /// Free slots the cursor still holds.
    pub const fn held(&self) -> usize {
        self.free.count_ones() as usize
    }

    /// Keeps at most the lowest `slots` free slots. The others stay free in the bitmap and
    /// the cursor returns to their word at its next refill, so capping never strands slots.
    pub const fn cap(&mut self, slots: usize) {
        if slots >= 64 || (self.free.count_ones() as usize) <= slots {
            return;
        }
        let mut kept = 0;
        let mut rest = self.free;
        let mut count = 0;
        while count < slots {
            kept |= rest.isolate_lowest_one();
            rest &= rest - 1;
            count += 1;
        }
        self.free = kept;
        self.rewind();
    }

    /// Gives up the slots the cursor holds but keeps its arena: the next refill continues in
    /// the same word, where those slots are still free in the bitmap.
    pub const fn release_slots(&mut self) {
        if self.free != 0 {
            self.free = 0;
            self.rewind();
        }
    }

    /// Points the next refill back at the current word.
    const fn rewind(&mut self) {
        self.next_word = self.next_word.saturating_sub(1);
    }

    /// Switches to bitmap word `word` of `arena`, whose free slots are `free`.
    fn start_word(&mut self, arena: NonNull<Arena>, word: usize, free: u64) {
        let arena = arena.as_ptr();
        // SAFETY: `arena` is a live descriptor nothing else borrows during a refill, and
        // `word` is below its bitmap length; its bitmaps never move while it lives.
        let (alloc_word, release_word, base, slot_size) = unsafe {
            let words = (*arena).words;
            let bits = (*arena).bits.as_mut_ptr();
            (
                bits.add(ALLOCATED * words + word),
                bits.add(RELEASE * words + word),
                (*arena).base,
                (*arena).class.bytes(),
            )
        };
        self.free = free;
        self.alloc_word = alloc_word;
        self.release_word = release_word;
        self.word_base = base.as_ptr().wrapping_add(word * 64 * slot_size);
        self.arena = arena;
        self.next_word = word + 1;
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

#[cfg(test)]
mod tests {
    use core::ptr::NonNull;

    use super::{ARENA_SIZE, Arena, Arenas, Cursor, Mark, Release, Scope};
    use crate::size_class::{CLASS_COUNT, SizeClass};

    #[test]
    fn the_slot_magic_divides_every_chunk_offset_exactly() {
        for index in 0..CLASS_COUNT {
            let class = SizeClass::from_index(index);
            let arena = Arena::new(NonNull::dangling(), 0, class);
            let bytes = class.bytes();
            for offset in 0..ARENA_SIZE {
                let slot = ((offset as u64 * arena.slot_magic) >> super::MAGIC_SHIFT) as usize;
                assert_eq!(slot, offset / bytes, "class {bytes}, offset {offset:#x}");
            }
        }
    }

    #[test]
    fn retained_arenas_can_be_reused_or_closed_by_the_next_minor() {
        let mut arenas = Arenas::reserve(3 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let allocate = |arenas: &mut Arenas| {
            let mut cursor = Cursor::EMPTY;
            arenas.refill(&mut cursor, class).expect("refill");
            cursor.pop(class.bytes(), Release::NotNeeded).expect("slot")
        };
        for _ in 0..3 {
            let slot = allocate(&mut arenas);
            arenas.mark(slot.addr().get(), Mark::Rescue);
        }
        arenas.sweep(Scope::Young, false, &mut |_| {});
        // All three have free slots. Take one; the minor closes the other two while
        // they are still listed as available and promotes the new occupant of the third.
        let live = allocate(&mut arenas);
        arenas.mark(live.addr().get(), Mark::Minor);
        let next = arenas.sweep(Scope::Young, false, &mut |_| {});
        assert_eq!((next.freed_objects, next.promoted_objects), (3, 1));
        assert_eq!(arenas.committed_bytes(), ARENA_SIZE);
        for _ in 0..3 {
            assert_ne!(allocate(&mut arenas), live);
        }
        assert_eq!(arenas.committed_bytes(), 3 * ARENA_SIZE);
    }

    #[test]
    fn a_capped_cursor_strands_no_slot() {
        let mut arenas = Arenas::reserve(4 * ARENA_SIZE).expect("reserve");
        let class = SizeClass::for_size(48).expect("small");
        let mut cursor = Cursor::EMPTY;
        let mut slots = Vec::new();
        for _ in 0..10 {
            arenas.refill(&mut cursor, class).expect("refill");
            cursor.cap(1);
            let slot = cursor
                .pop(class.bytes(), Release::NotNeeded)
                .expect("a slot");
            slots.push(slot.addr().get());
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
        arenas.refill(&mut cursor, class).expect("refill");
        let first = cursor
            .pop(class.bytes(), Release::NotNeeded)
            .expect("a slot");
        cursor.release_slots();
        assert_eq!(cursor.held(), 0);
        arenas.refill(&mut cursor, class).expect("refill");
        let second = cursor
            .pop(class.bytes(), Release::NotNeeded)
            .expect("a slot");
        assert_eq!(second.addr().get() - first.addr().get(), class.bytes());
        assert_eq!(
            arenas.committed_bytes(),
            ARENA_SIZE,
            "no second arena was opened"
        );
    }
}
