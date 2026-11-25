//! Large objects: anything above `MAX_SMALL_SIZE` gets its own read-write mapping below
//! `2**47`, recorded in a side table ordered by address together with its mark, age and
//! freeze state.
//!
//! The table answers interior-address lookups with one ordered-map search, behind a bounds
//! check that rejects most candidate words without touching the map.

use core::mem;
use core::ops::Range;
use core::ptr::NonNull;
use std::collections::BTreeMap;

use abi::GcHeader;

use crate::arena::{Census, Mark, POISON, Scope};
use crate::error::HeapError;
use crate::mapping::{Access, Mapping, page_size};

/// One large object.
struct LargeObject {
    /// The object's own mapping; the object starts at its base. A buffer's mapping may
    /// reserve more address space than it uses, so that it can grow in place.
    mapping: Mapping,
    /// The object's slot: its requested size rounded up to 16 bytes.
    slot_size: usize,
    /// The whole pages of the mapping the slot uses: what the heap counts as mapped and
    /// allocated. The pages past them are reserved address space never touched yet.
    used: usize,
    /// Bytes of the mapping that may be resident: the slot's pages, or more when a previous
    /// object of a reused mapping touched more (what the cache counts once it is freed).
    resident: usize,
    /// Found reachable in the current collection.
    marked: bool,
    /// Survived a collection.
    old: bool,
    /// A permanent root until unfrozen.
    frozen: bool,
    /// Registered for finalization.
    registered: bool,
    /// Of a kind whose content holds no references (a byte string, a str, a big int):
    /// marking it costs nothing.
    leaf: bool,
}

impl LargeObject {
    const fn header(&self) -> NonNull<GcHeader> {
        self.mapping.base().cast()
    }
}

/// The side table of large objects.
#[derive(Default)]
pub struct LargeObjects {
    /// Every large object, keyed by start address.
    objects: BTreeMap<usize, LargeObject>,
    /// Lowest start address ever mapped; meaningful once `high` is nonzero.
    low: usize,
    /// Highest end address ever mapped; zero before the first object.
    high: usize,
    /// Bytes mapped for the objects in the table.
    mapped: usize,
    /// Mappings of freed objects kept for reuse (most recently freed last), so a program
    /// that keeps replacing large objects (a growing list's storage, a file read in megabyte
    /// chunks, a byte string rebuilt by concatenation) reuses resident pages instead of
    /// mapping, faulting in and unmapping fresh ones for each: at most [`CACHE_ENTRIES`]
    /// mappings, those of at most [`BIG_ENTRY`] touched bytes holding [`CACHE_SMALL`] in
    /// all, and at most one bigger (the biggest freed). Each comes with the bytes its object
    /// used (touched pages; the rest of its reservation was never touched and costs no
    /// memory). Each sweep, each fresh mapping and substantial external allocations unmap the
    /// oldest until [`CACHE_KEPT`] remain: above that, the cache holds only what the latest
    /// sweep freed, pages that were resident just before it.
    cache: Vec<(Mapping, usize)>,
    /// Touched bytes of the cached mappings.
    cached: usize,
    /// Bytes mapped for the old objects of kinds without references.
    old_leaf: usize,
}

/// The most freed mappings [`LargeObjects`] keeps for reuse: lists just past the small
/// classes die by the dozen in every minor collection.
const CACHE_ENTRIES: usize = 64;
/// The most touched bytes of the freed mappings of at most [`BIG_ENTRY`] bytes
/// [`LargeObjects`] keeps for reuse: about what one nursery of allocation replaces.
const CACHE_SMALL: usize = 4 << 20;
/// Touched bytes above which a freed mapping is big: [`LargeObjects`] keeps one, the biggest,
/// for the multi-megabyte byte strings of streaming I/O.
const BIG_ENTRY: usize = 1 << 20;
/// The touched bytes of freed mappings [`LargeObjects`] keeps across a sweep.
const CACHE_KEPT: usize = 1 << 20;

/// The transparent huge page size on x86-64 and aarch64 Linux with 4 KiB pages.
const HUGE_PAGE: usize = 2 << 20;

/// The start alignment of a fresh mapping of `size` bytes: a huge page when it spans one,
/// so the kernel can back it with transparent huge pages (one fault and one bulk clear
/// per 2 MiB rather than 512 faults; a fresh multi-megabyte buffer otherwise spends more
/// time faulting than being written), else the page alignment.
const fn huge_page_alignment(size: usize) -> usize {
    if size >= HUGE_PAGE { HUGE_PAGE } else { 1 }
}

/// Bytes mapped for a large object of `size` bytes: whole pages.
pub fn mapped_size(size: usize) -> Result<usize, HeapError> {
    size.checked_next_multiple_of(page_size())
        .ok_or(HeapError::TooLarge { bytes: size })
}

impl LargeObjects {
    /// Maps a large object of `size` bytes; `mapped` is [`mapped_size`] of `size`. The
    /// mapping reserves `reserve` bytes (whole pages, at least `mapped`) of address space;
    /// [`Self::try_grow`] uses the rest in place.
    ///
    /// Returns the object and how many of its leading bytes may be nonzero: none for a fresh
    /// mapping, the pages its previous object touched for a reused cached one (the pages
    /// past them were never touched and read as zero). `leaf` says that its kind has no
    /// references ([`Self::old_leaf_bytes`]).
    pub fn alloc(
        &mut self,
        size: usize,
        mapped: usize,
        reserve: usize,
        leaf: bool,
    ) -> Result<(NonNull<u8>, usize), HeapError> {
        let wanted = reserve.max(mapped);
        let (mapping, dirty) = if let Some(cached) = self.take_cached(wanted) {
            cached
        } else {
            // New pages: give back the cached ones first, so the cache never adds to
            // the peak.
            self.trim_cache();
            (
                Mapping::map_low(wanted, huge_page_alignment(wanted), Access::ReadWrite)?,
                0,
            )
        };
        let base = mapping.base();
        let start = mapping.addr();
        self.low = if self.high == 0 {
            start
        } else {
            self.low.min(start)
        };
        self.high = self.high.max(start + mapping.size());
        self.mapped += mapped;
        let object = LargeObject {
            mapping,
            slot_size: size.next_multiple_of(16),
            used: mapped,
            resident: mapped.max(dirty),
            marked: false,
            old: false,
            frozen: false,
            registered: false,
            leaf,
        };
        self.objects.insert(start, object);
        Ok((base, dirty))
    }

    /// The smallest cached mapping of at least `wanted` bytes with its touched bytes. A
    /// bigger one gives its tail back first, so the object holds no address space or
    /// resident pages past what it asked for.
    fn take_cached(&mut self, wanted: usize) -> Option<(Mapping, usize)> {
        let index = self
            .cache
            .iter()
            .enumerate()
            .filter(|(_, (mapping, _))| {
                if cfg!(target_os = "emscripten") {
                    mapping.size() == wanted
                } else {
                    mapping.size() >= wanted
                }
            })
            .min_by_key(|(_, (mapping, _))| mapping.size())
            .map(|(index, _)| index)?;
        let (mapping, touched) = self.cache.remove(index);
        self.cached -= touched;
        #[cfg(not(target_os = "emscripten"))]
        let mapping = {
            let mut mapping = mapping;
            if mapping.size() > wanted {
                mapping.truncate(wanted);
            }
            mapping
        };
        Some((mapping, touched.min(wanted)))
    }

    /// Retires a large unpublished byte string without waiting for a sweep.
    pub fn discard_unpublished(&mut self, start: usize, poison: bool) -> (usize, bool, bool) {
        let object = self.objects.remove(&start).expect("a live large object");
        debug_assert!(!object.registered);
        let used = object.used;
        self.mapped -= used;
        if object.old && object.leaf {
            self.old_leaf -= used;
        }
        if poison {
            // SAFETY: the relinquished object's mapping holds `used` writable bytes.
            unsafe {
                object
                    .header()
                    .cast::<u8>()
                    .as_ptr()
                    .write_bytes(POISON, used);
            }
        }
        self.retire(object.mapping, used.max(object.resident));
        (used, object.old, object.frozen)
    }

    /// Keeps the mapping of a freed object for reuse, unmapping the oldest cached ones to make
    /// room (the newest frees are the likeliest to be asked for again: a growing object
    /// leaves its smaller predecessors behind); a big one replaces only a smaller big one.
    fn retire(&mut self, mapping: Mapping, touched: usize) {
        if touched > BIG_ENTRY {
            if let Some(index) = self.cache.iter().position(|&(_, used)| used > BIG_ENTRY) {
                if self.cache[index].1 >= touched {
                    return;
                }
                let (_, used) = self.cache.remove(index);
                self.cached -= used;
            }
        } else {
            let mut small: usize = self
                .cache
                .iter()
                .map(|&(_, used)| used)
                .filter(|&used| used <= BIG_ENTRY)
                .sum();
            while small + touched > CACHE_SMALL {
                let Some(index) = self.cache.iter().position(|&(_, used)| used <= BIG_ENTRY) else {
                    break;
                };
                let (_, used) = self.cache.remove(index);
                self.cached -= used;
                small -= used;
            }
        }
        if self.cache.len() >= CACHE_ENTRIES {
            let (_, used) = self.cache.remove(0);
            self.cached -= used;
        }
        self.cached += touched;
        self.cache.push((mapping, touched));
    }

    /// Unmaps the oldest cached mappings until at most [`CACHE_KEPT`] touched bytes remain:
    /// before the heap maps new pages or a live object makes a substantial external allocation.
    pub fn trim_cache(&mut self) {
        while self.cached > CACHE_KEPT {
            let (_, touched) = self.cache.remove(0);
            self.cached -= touched;
        }
    }

    /// Unmaps every cached mapping (an explicit `gc.collect()` returns their memory).
    pub fn release_cache(&mut self) {
        self.cache.clear();
        self.cached = 0;
    }

    /// Bytes of freed mappings kept for reuse.
    pub const fn cached_bytes(&self) -> usize {
        self.cached
    }

    /// Grows the slot of the large object starting at `addr` to `size` bytes in place when
    /// its reservation holds them: returns the bytes newly counted as mapped (zero when the
    /// slot already covers `size`), or `None` when there is no such object or no room.
    pub fn try_grow(&mut self, addr: usize, size: usize) -> Option<usize> {
        let object = self.objects.get_mut(&addr)?;
        let needed = mapped_size(size).ok()?;
        if needed > object.mapping.size() {
            return None;
        }
        object.slot_size = object.slot_size.max(size.next_multiple_of(16));
        let added = needed.saturating_sub(object.used);
        object.used += added;
        self.mapped += added;
        if object.old && object.leaf {
            self.old_leaf += added;
        }
        Some(added)
    }

    /// Addresses from the lowest start of a large mapping ever made to the highest end:
    /// every large object lies inside (empty before the first mapping).
    pub const fn span(&self) -> Range<usize> {
        self.low..self.high
    }

    /// The large object whose slot contains `addr`, if any.
    #[inline]
    pub fn object_containing(&self, addr: usize) -> Option<NonNull<GcHeader>> {
        if addr < self.low || addr >= self.high {
            return None;
        }
        let (&start, object) = self.objects.range(..=addr).next_back()?;
        if addr - start < object.slot_size {
            Some(object.header())
        } else {
            None
        }
    }

    /// Marks the large object starting at `addr` for `walk`, with one lookup:
    /// `Some((previously old, newly marked))`, or `None`
    /// when no large object starts there. Addresses outside every mapping ever made are
    /// rejected without a lookup.
    pub(crate) fn mark(&mut self, addr: usize, walk: Mark) -> Option<(bool, bool)> {
        if addr < self.low || addr >= self.high {
            return None;
        }
        let object = self.objects.get_mut(&addr)?;
        let old = object.old;
        if old && walk != Mark::Major {
            return Some((true, false));
        }
        if walk == Mark::Minor {
            object.old = true;
        }
        Some((old, !mem::replace(&mut object.marked, true)))
    }

    /// Makes the old large object starting at `addr` young again, unless it is frozen,
    /// registered for finalization, or marked by the major cycle in progress (its sweep keeps
    /// a marked object and makes it old, so it must keep `OLD` and `WATCH`: it then dies at
    /// the next major); true when it changed.
    pub fn demote(&mut self, addr: usize) -> bool {
        if addr < self.low || addr >= self.high {
            return false;
        }
        let Some(object) = self.objects.get_mut(&addr) else {
            return false;
        };
        if !object.old || object.frozen || object.registered || object.marked {
            return false;
        }
        object.old = false;
        true
    }

    /// Records that the large object starting at `addr` is registered for finalization; true
    /// the first time.
    pub fn register(&mut self, addr: usize) -> bool {
        self.objects
            .get_mut(&addr)
            .is_some_and(|object| !mem::replace(&mut object.registered, true))
    }

    /// Clears the finalization registration of the large object starting at `addr`.
    pub fn unregister(&mut self, addr: usize) {
        if let Some(object) = self.objects.get_mut(&addr) {
            object.registered = false;
        }
    }

    /// Whether the large object starting at `addr` is registered for finalization; `None` if
    /// there is none.
    pub fn is_registered(&self, addr: usize) -> Option<bool> {
        self.objects.get(&addr).map(|object| object.registered)
    }

    /// Slot size of the large object starting at `addr`; `None` if there is none.
    pub fn capacity(&self, addr: usize) -> Option<usize> {
        self.objects.get(&addr).map(|object| object.slot_size)
    }

    /// Whether the large object starting at `addr` is marked; `None` if there is none.
    pub fn is_marked(&self, addr: usize) -> Option<bool> {
        self.objects.get(&addr).map(|object| object.marked)
    }

    /// Whether the large object starting at `addr` is old; `None` if there is none.
    pub fn is_old(&self, addr: usize) -> Option<bool> {
        self.objects.get(&addr).map(|object| object.old)
    }

    /// Whether the large object starting at `addr` is frozen; `None` if there is none.
    pub fn is_frozen(&self, addr: usize) -> Option<bool> {
        self.objects.get(&addr).map(|object| object.frozen)
    }

    /// Trims the cache to [`CACHE_KEPT`], then caches (or unmaps) every object `scope` frees,
    /// handing it to `release` first (and with `poison` filling its bytes with [`POISON`]
    /// after) and clears all marks. Minor rescue marks keep their objects young.
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        // Beyond a small reserve, what the previous sweep freed and nothing reused since
        // goes back to the system.
        self.trim_cache();
        let mut census = Census::default();
        let mut dead = Vec::new();
        for (&start, object) in &mut self.objects {
            let marked = mem::take(&mut object.marked);
            let survives = match scope {
                Scope::Young => marked || object.old,
                Scope::Full => marked,
            };
            debug_assert!(survives || !object.frozen, "a frozen object was not kept");
            let size = object.used;
            if survives {
                census.objects += 1;
                census.bytes += size;
                let promoted = match scope {
                    Scope::Young => marked && object.old,
                    Scope::Full => !object.old,
                };
                if promoted {
                    object.old = true;
                    census.promoted_objects += 1;
                    census.promoted_bytes += size;
                    if object.leaf {
                        self.old_leaf += size;
                    }
                }
                if !object.old {
                    census.retained_young += 1;
                    census.retained_bytes += size;
                }
            } else {
                if object.old {
                    census.freed_old_bytes += size;
                    if object.leaf {
                        self.old_leaf -= size;
                    }
                }
                census.freed_objects += 1;
                census.freed_bytes += size;
                release(object.header());
                if poison {
                    // SAFETY: the dead object's mapping holds `size` writable bytes from its
                    // start; nothing may refer to it any more.
                    unsafe {
                        object
                            .header()
                            .cast::<u8>()
                            .as_ptr()
                            .write_bytes(POISON, size);
                    }
                }
                dead.push(start);
            }
        }
        for start in dead {
            let object = self.objects.remove(&start).expect("a dead large object");
            self.mapped -= object.used;
            self.retire(object.mapping, object.used.max(object.resident));
        }
        census
    }

    /// Bytes mapped for large objects.
    pub const fn mapped_bytes(&self) -> usize {
        self.mapped
    }

    /// Bytes mapped for the old large objects whose kind has no references: memory a major
    /// collection frees or keeps without marking work.
    pub const fn old_leaf_bytes(&self) -> usize {
        self.old_leaf
    }

    /// Number of large objects allocated.
    pub const fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Every large object, in address order.
    pub fn objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.objects.values().map(LargeObject::header)
    }

    /// Every young large object.
    pub fn young_objects(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.objects
            .values()
            .filter(|object| !object.old)
            .map(LargeObject::header)
    }

    /// Every marked young large object.
    pub fn marked_young(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.objects
            .values()
            .filter(|object| object.marked && !object.old)
            .map(LargeObject::header)
    }

    /// Makes every large object old; counts the young ones as promoted.
    pub fn promote(&mut self) -> Census {
        let mut census = Census::default();
        for object in self.objects.values_mut() {
            if !mem::replace(&mut object.old, true) {
                census.promoted_objects += 1;
                census.promoted_bytes += object.used;
                if object.leaf {
                    self.old_leaf += object.used;
                }
            }
        }
        census
    }

    /// Every frozen large object.
    pub fn frozen(&self) -> impl Iterator<Item = NonNull<GcHeader>> + '_ {
        self.objects
            .values()
            .filter(|object| object.frozen)
            .map(LargeObject::header)
    }

    /// Freezes every large object and returns how many there are.
    pub fn freeze(&mut self) -> usize {
        for object in self.objects.values_mut() {
            object.frozen = true;
        }
        self.objects.len()
    }

    /// Unfreezes every large object.
    pub fn unfreeze(&mut self) {
        for object in self.objects.values_mut() {
            object.frozen = false;
        }
    }

    /// Unmarks every large object (an abandoned marking cycle).
    pub fn clear_marks(&mut self) {
        for object in self.objects.values_mut() {
            object.marked = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BIG_ENTRY, CACHE_KEPT, LargeObjects, mapped_size};
    use crate::arena::Scope;
    use crate::mapping::page_size;

    /// Allocates a large object of `size` bytes: its address and its possibly dirty bytes.
    fn alloc(objects: &mut LargeObjects, size: usize) -> (usize, usize) {
        let mapped = mapped_size(size).expect("a mappable size");
        let (base, dirty) = objects
            .alloc(size, mapped, mapped, true)
            .expect("a mapping");
        (base.addr().get(), dirty)
    }

    /// Frees every object: none is marked.
    fn free_all(objects: &mut LargeObjects) {
        objects.sweep(Scope::Full, false, &mut |_| {});
    }

    #[test]
    fn a_freed_mapping_is_reused_with_its_touched_bytes_dirty() {
        let mut objects = LargeObjects::default();
        let size = 64 * page_size();
        let (first, dirty) = alloc(&mut objects, size);
        assert_eq!(dirty, 0, "a fresh mapping is zero");
        free_all(&mut objects);
        assert_eq!(objects.cached_bytes(), size);
        let (second, dirty) = alloc(&mut objects, size - 16);
        assert_eq!(second, first, "the freed mapping comes back");
        assert_eq!(dirty, size);
        assert_eq!(objects.cached_bytes(), 0);
    }

    #[test]
    fn stale_small_mappings_make_room_for_the_latest_frees() {
        let mut objects = LargeObjects::default();
        // Sizes in bytes, not pages: the cache's budget is in bytes (16 KiB pages on macOS).
        let page = 4096;
        // Many small predecessors that no later request fits in, then a sweep's worth of
        // bigger ones: the bigger ones must be cached and reused.
        for _ in 0..super::CACHE_ENTRIES {
            alloc(&mut objects, 3 * page);
        }
        free_all(&mut objects);
        let size = 22 * page - 100;
        let freed: Vec<usize> = (0..20).map(|_| alloc(&mut objects, size).0).collect();
        free_all(&mut objects);
        let reused = (0..20)
            .filter(|_| freed.contains(&alloc(&mut objects, size + 8).0))
            .count();
        assert_eq!(reused, 20);
    }

    #[test]
    fn only_the_biggest_big_mapping_is_kept_and_trimming_drops_it() {
        let mut objects = LargeObjects::default();
        let big = 4 * BIG_ENTRY;
        let bigger = 6 * BIG_ENTRY;
        alloc(&mut objects, big);
        let (kept, _) = alloc(&mut objects, bigger);
        free_all(&mut objects);
        assert_eq!(
            objects.cached_bytes(),
            bigger,
            "one big mapping, the biggest"
        );
        let (reused, dirty) = alloc(&mut objects, big);
        assert_eq!(reused, kept, "a smaller request takes it, cut to its size");
        assert_eq!(dirty, big);
        free_all(&mut objects);
        assert_eq!(objects.cached_bytes(), big);
        objects.trim_cache();
        assert!(objects.cached_bytes() <= CACHE_KEPT);
    }
}
