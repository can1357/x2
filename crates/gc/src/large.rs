//! Large objects: anything above `MAX_SMALL_SIZE` gets its own read-write mapping below
//! `2**47`, recorded in a side table ordered by address together with its mark, age and
//! freeze state.
//!
//! The table answers interior-address lookups with one ordered-map search, behind a bounds
//! check that rejects most candidate words without touching the map.

use core::mem;
use core::ptr::NonNull;
use std::collections::BTreeMap;

use abi::GcHeader;

use crate::arena::{Census, Scope};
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
    /// Found reachable in the current collection.
    marked: bool,
    /// Survived a collection.
    old: bool,
    /// A permanent root until unfrozen.
    frozen: bool,
    /// Registered for finalization.
    registered: bool,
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
    /// that keeps replacing large buffers (a growing list's storage) does not map and unmap
    /// for each: at most [`CACHE_ENTRIES`] mappings holding [`CACHE_BYTES`] of touched pages
    /// in all. Each comes with the bytes its object used (touched pages; the rest of its
    /// reservation was never touched and costs no memory).
    cache: Vec<(Mapping, usize)>,
    /// Touched bytes of the cached mappings.
    cached: usize,
}

/// The most freed mappings [`LargeObjects`] keeps for reuse: lists just past the small
/// classes die by the dozen in every minor collection.
const CACHE_ENTRIES: usize = 64;
/// The most touched bytes of freed mappings [`LargeObjects`] keeps for reuse.
const CACHE_BYTES: usize = 1 << 20;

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
    /// Returns the object and whether its memory is zero: a fresh mapping is, a reused cached
    /// one holds whatever its previous object left.
    pub fn alloc(
        &mut self,
        size: usize,
        mapped: usize,
        reserve: usize,
    ) -> Result<(NonNull<u8>, bool), HeapError> {
        let wanted = reserve.max(mapped);
        let (mapping, zeroed) = match self.take_cached(wanted) {
            Some(mapping) => (mapping, false),
            None => (Mapping::map_low(wanted, 1, Access::ReadWrite)?, true),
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
            marked: false,
            old: false,
            frozen: false,
            registered: false,
        };
        self.objects.insert(start, object);
        Ok((base, zeroed))
    }

    /// The smallest cached mapping of at least `wanted` bytes and at most twice that (a
    /// bigger one would hold address space and resident pages the object never uses).
    fn take_cached(&mut self, wanted: usize) -> Option<Mapping> {
        let index = self
            .cache
            .iter()
            .enumerate()
            .filter(|(_, (mapping, _))| {
                (wanted..=wanted.saturating_mul(2)).contains(&mapping.size())
            })
            .min_by_key(|(_, (mapping, _))| mapping.size())
            .map(|(index, _)| index)?;
        let (mapping, touched) = self.cache.swap_remove(index);
        self.cached -= touched;
        Some(mapping)
    }

    /// Keeps the mapping of a freed object for reuse when the cache has room; unmaps it
    /// otherwise.
    fn retire(&mut self, mapping: Mapping, touched: usize) {
        if self.cache.len() < CACHE_ENTRIES && self.cached + touched <= CACHE_BYTES {
            self.cached += touched;
            self.cache.push((mapping, touched));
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
        Some(added)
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

    /// Marks the large object starting at `addr` unless it is old and `skip_old` (a minor
    /// collection's sticky marks), with one lookup: `Some((old, newly marked))`, or `None`
    /// when no large object starts there. Addresses outside every mapping ever made are
    /// rejected without a lookup.
    pub fn mark_unless_old(&mut self, addr: usize, skip_old: bool) -> Option<(bool, bool)> {
        if addr < self.low || addr >= self.high {
            return None;
        }
        let object = self.objects.get_mut(&addr)?;
        if object.old && skip_old {
            return Some((true, false));
        }
        Some((object.old, !mem::replace(&mut object.marked, true)))
    }

    /// Makes the old large object starting at `addr` young again, unless it is frozen or
    /// registered for finalization; true when it changed.
    pub fn demote(&mut self, addr: usize) -> bool {
        if addr < self.low || addr >= self.high {
            return false;
        }
        let Some(object) = self.objects.get_mut(&addr) else {
            return false;
        };
        if !object.old || object.frozen || object.registered {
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

    /// Unmaps (or caches) every object `scope` frees, handing it to `release` first, makes
    /// every survivor old and clears all marks.
    pub fn sweep(&mut self, scope: Scope, release: &mut impl FnMut(NonNull<GcHeader>)) -> Census {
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
                if !object.old {
                    census.promoted_objects += 1;
                    census.promoted_bytes += size;
                }
                object.old = true;
            } else {
                census.freed_objects += 1;
                census.freed_bytes += size;
                release(object.header());
                dead.push(start);
            }
        }
        for start in dead {
            let object = self.objects.remove(&start).expect("a dead large object");
            self.mapped -= object.used;
            self.retire(object.mapping, object.used);
        }
        census
    }

    /// Bytes mapped for large objects.
    pub const fn mapped_bytes(&self) -> usize {
        self.mapped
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
