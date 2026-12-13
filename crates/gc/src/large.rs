//! Large objects: anything above `MAX_SMALL_SIZE`, recorded in a side table ordered by
//! address together with its mark, age and freeze state. Those of at most [`POOL_LIMIT`]
//! mapped bytes share pool chunks (`pool.rs`); bigger ones get their own read-write mapping
//! below `2**47`.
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

mod image;
mod pool;

use pool::{POOL_LIMIT, Pool};

/// One large object.
struct LargeObject {
    /// The object's first byte.
    base: NonNull<u8>,
    /// The object's own mapping, which starts at `base`, or `None` for one in a pool chunk. A
    /// buffer's mapping may reserve more address space than it uses, so that it can grow in
    /// place.
    mapping: Option<Mapping>,
    /// The object's slot: its requested size rounded up to 16 bytes.
    slot_size: usize,
    /// The whole pages of the mapping the slot uses: what the heap counts as mapped and
    /// allocated. The pages past them are reserved address space never touched yet.
    used: usize,
    /// Bytes of its own mapping that may be resident: the slot's pages, or more when a
    /// previous object of a reused mapping touched more (what the cache counts once it is
    /// freed).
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
    /// A young leaf object that a minor collection already reached and kept young, or that
    /// must not be kept young ([`LargeObjects::pin`]): the next minor that reaches it
    /// promotes it.
    aged: bool,
}

impl LargeObject {
    const fn header(&self) -> NonNull<GcHeader> {
        self.base.cast()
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
    /// The chunks holding the objects of at most [`POOL_LIMIT`] mapped bytes.
    pool: Pool,
    /// Own mappings of freed objects kept for reuse (most recently freed last), so a program
    /// that keeps replacing big objects (a growing list's storage, a file read in megabyte
    /// chunks, a byte string rebuilt by concatenation, `b * n` or `s * n` in a loop) reuses
    /// resident pages instead of mapping, faulting in and unmapping fresh ones for each: up
    /// to [`CACHE_LIMIT`] touched bytes in mappings within it, and at most one bigger (the
    /// biggest freed). Each comes with the bytes its object used (touched pages; the rest of
    /// its reservation was never touched and costs no memory). Each sweep, each fresh mapping or
    /// arena and substantial external allocations unmap the oldest until [`CACHE_KEPT`]
    /// remain: above that, the cache holds only what the latest sweep freed, pages that were
    /// resident just before it, so it never raises the peak.
    cache: Vec<(Mapping, usize)>,
    /// Touched bytes of the cached mappings.
    cached: usize,
    /// Bytes mapped for the old objects of kinds without references.
    old_leaf: usize,
    /// Leaf objects allocated since the last sweep: while there are none, no minor keeps an
    /// object young ([`LargeObjects::start_aging`]).
    fresh_leaves: usize,
    /// The minor collection in progress keeps fresh leaf objects young once
    /// ([`LargeObjects::mark`]).
    aging: bool,
}

/// The most touched bytes of freed mappings [`LargeObjects`] keeps for reuse: every object
/// a sweep frees in a loop replacing objects of up to several megabytes (one nursery of
/// allocation, up to its 64 MiB maximum, holds several of them), so the next ones fault in
/// no fresh pages. One bigger mapping is kept besides them, the biggest, for the huge byte
/// strings of streaming I/O.
const CACHE_LIMIT: usize = 64 << 20;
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

/// The address space an object of `mapped` bytes reserves in its own mapping when asked for
/// `wanted` (at least `mapped`): just under a huge page while the object fills less than half
/// of one, so that a buffer growing out of the pool chunks is not backed by a huge page, all
/// of it resident at the first touch, for a few hundred KiB.
fn reservation(mapped: usize, wanted: usize) -> usize {
    if mapped < HUGE_PAGE / 2 && wanted >= HUGE_PAGE {
        HUGE_PAGE - page_size()
    } else {
        wanted
    }
}

/// Large objects of more bytes than this have mappings of their own: they can grow in place
/// within a big reservation ([`LargeObjects::try_grow`]) and give pages back
/// ([`LargeObjects::trim`]); smaller ones share pool chunks.
pub const OWN_MAPPING_ABOVE: usize = POOL_LIMIT;

/// The fewest bytes [`LargeObjects::trim`] gives back: below this the pages stay.
pub const TRIM_MIN: usize = 64 << 10;

/// Bytes mapped for a large object of `size` bytes: whole pages.
pub fn mapped_size(size: usize) -> Result<usize, HeapError> {
    size.checked_next_multiple_of(page_size())
        .ok_or(HeapError::TooLarge { bytes: size })
}

impl LargeObjects {
    /// Allocates a large object of `size` bytes; `mapped` is [`mapped_size`] of `size`. It
    /// asks for `reserve` bytes (whole pages, at least `mapped`) of address space, so that
    /// [`Self::try_grow`] can use the rest in place: an object in a pool chunk is placed
    /// before that many free bytes when a chunk has them, a bigger one reserves them in its
    /// own mapping.
    ///
    /// Returns the object and how many of its leading bytes may be nonzero: none for fresh
    /// pages, the pages previous objects touched for reused ones (the pages past them were
    /// never touched and read as zero). `leaf` says that its kind has no references
    /// ([`Self::old_leaf_bytes`]).
    pub fn alloc(
        &mut self,
        size: usize,
        mapped: usize,
        reserve: usize,
        leaf: bool,
    ) -> Result<(NonNull<u8>, usize), HeapError> {
        let wanted = reserve.max(mapped);
        let (base, mapping, dirty) = if mapped <= POOL_LIMIT {
            let page = page_size();
            let (pages, preferred) = (mapped / page, wanted.min(POOL_LIMIT) / page);
            let placed = if let Some(placed) = self.pool.alloc(pages, preferred)? {
                placed
            } else {
                // New pages: give back the cached ones first, so the cache never adds to
                // the peak.
                self.trim_cache();
                let chunk = self.pool.add_chunk()?;
                self.note_span(chunk.start, chunk.end);
                self.pool
                    .alloc(pages, preferred)?
                    .expect("a fresh chunk holds a pooled object")
            };
            (placed.0, None, placed.1)
        } else {
            let wanted = reservation(mapped, wanted);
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
            self.note_span(mapping.addr(), mapping.addr() + mapping.size());
            (mapping.base(), Some(mapping), dirty)
        };
        let start = base.addr().get();
        self.mapped += mapped;
        let object = LargeObject {
            base,
            mapping,
            slot_size: size.next_multiple_of(16),
            used: mapped,
            resident: mapped.max(dirty),
            marked: false,
            old: false,
            frozen: false,
            registered: false,
            leaf,
            aged: false,
        };
        self.fresh_leaves += usize::from(leaf);
        self.objects.insert(start, object);
        Ok((base, dirty))
    }

    /// Widens [`Self::span`] to cover `start..end`.
    fn note_span(&mut self, start: usize, end: usize) {
        self.low = if self.high == 0 {
            start
        } else {
            self.low.min(start)
        };
        self.high = self.high.max(end);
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
        let (old, frozen) = (object.old, object.frozen);
        self.free(start, object);
        (used, old, frozen)
    }

    /// Returns the pages of the freed object that started at `start` to its pool chunk, or
    /// keeps its own mapping for reuse.
    fn free(&mut self, start: usize, object: LargeObject) {
        match object.mapping {
            Some(mapping) => self.retire(mapping, object.used.max(object.resident)),
            None => self.pool.free(start, object.used),
        }
    }

    /// Keeps the mapping of a freed object for reuse, unmapping the oldest cached ones to make
    /// room within [`CACHE_LIMIT`] (the newest frees are the likeliest to be asked for again:
    /// a growing object leaves its smaller predecessors behind); one past the limit is kept
    /// besides them, replacing only a smaller one past it.
    fn retire(&mut self, mapping: Mapping, touched: usize) {
        if touched > CACHE_LIMIT {
            if let Some(index) = self.cache.iter().position(|&(_, used)| used > CACHE_LIMIT) {
                if self.cache[index].1 >= touched {
                    return;
                }
                let (_, used) = self.cache.remove(index);
                self.cached -= used;
            }
        } else {
            let mut kept: usize = self
                .cache
                .iter()
                .map(|&(_, used)| used)
                .filter(|&used| used <= CACHE_LIMIT)
                .sum();
            while kept + touched > CACHE_LIMIT {
                let index = self
                    .cache
                    .iter()
                    .position(|&(_, used)| used <= CACHE_LIMIT)
                    .expect("the kept bytes are in cached mappings within the limit");
                let (_, used) = self.cache.remove(index);
                self.cached -= used;
                kept -= used;
            }
        }
        self.cached += touched;
        self.cache.push((mapping, touched));
    }

    /// Unmaps the oldest cached mappings, then gives back idle pool pages ([`Pool::shed_to`]),
    /// until at most [`CACHE_KEPT`] bytes of both remain: at each sweep, before the heap maps
    /// new pages and when a live object makes a substantial external allocation.
    pub fn trim_cache(&mut self) {
        self.trim_mappings();
        self.pool.shed_to(CACHE_KEPT - self.cached);
    }

    /// Unmaps the oldest cached mappings until at most [`CACHE_KEPT`] touched bytes remain,
    /// leaving the pool's idle pages: when the heap commits new arena pages.
    pub fn trim_mappings(&mut self) {
        while self.cached > CACHE_KEPT {
            let (_, touched) = self.cache.remove(0);
            self.cached -= touched;
        }
    }

    /// Unmaps every cached mapping and gives back the pool's idle pages (an explicit
    /// `gc.collect()` returns their memory).
    pub fn release_cache(&mut self) {
        self.cache.clear();
        self.cached = 0;
        self.pool.release();
    }

    /// Bytes of freed memory kept for reuse: cached mappings and idle pool pages.
    pub const fn cached_bytes(&self) -> usize {
        self.cached + self.pool.idle_bytes()
    }

    /// Grows the slot of the large object starting at `addr` to `size` bytes in place when
    /// its reservation holds them (or, in a pool chunk, the pages after it are free and the
    /// object stays within [`POOL_LIMIT`]): returns the bytes newly counted as mapped (zero
    /// when the slot already covers `size`), or `None` when there is no such object or no
    /// room.
    pub fn try_grow(&mut self, addr: usize, size: usize) -> Option<usize> {
        let object = self.objects.get_mut(&addr)?;
        let needed = mapped_size(size).ok()?;
        let room = match &object.mapping {
            Some(mapping) => needed <= mapping.size(),
            None => {
                needed <= object.used
                    || (needed <= POOL_LIMIT && self.pool.grow(addr, object.used, needed))
            }
        };
        if !room {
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

    /// Gives back the pages of the large object starting at `addr`, in its own mapping, past
    /// its first `size` bytes, when that frees at least [`TRIM_MIN`] bytes: its slot shrinks
    /// to `size`, and the pages count as neither mapped nor allocated any more (their
    /// address space stays reserved, so [`Self::try_grow`] could take them again). Returns
    /// the bytes given back. Its owners must never touch the bytes past `size` again.
    pub fn trim(&mut self, addr: usize, size: usize) -> usize {
        let Some(object) = self.objects.get_mut(&addr) else { return 0 };
        let Some(mapping) = &object.mapping else { return 0 };
        let Ok(needed) = mapped_size(size.max(1)) else { return 0 };
        if !cfg!(unix) || needed >= object.used || object.used - needed < TRIM_MIN {
            return 0;
        }
        let released = object.used - needed;
        mapping.decommit(needed, released);
        object.used = needed;
        object.slot_size = object.slot_size.min(size.next_multiple_of(16));
        self.mapped -= released;
        if object.old && object.leaf {
            self.old_leaf = self.old_leaf.saturating_sub(released);
        }
        released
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
    /// `Some((needs no promotion, newly marked))`, or `None` when no large object starts
    /// there. The first is whether it was old, or, in a minor that keeps objects young
    /// ([`Self::start_aging`]), whether this is a fresh leaf that it keeps young once:
    /// a leaf's content costs no marking when it is reached again, while promoting it
    /// costs a major collection to free it (a byte string or str rebuilt in a loop dies
    /// young at the next minor instead). Addresses outside every mapping ever made are
    /// rejected without a lookup.
    // Out of line: the marking loop, its only caller, mostly reaches arena objects.
    #[cold]
    #[inline(never)]
    pub(crate) fn mark(&mut self, addr: usize, walk: Mark) -> Option<(bool, bool)> {
        if addr < self.low || addr >= self.high {
            return None;
        }
        let aging = self.aging;
        let object = self.objects.get_mut(&addr)?;
        let old = object.old;
        if old && walk != Mark::Major {
            return Some((true, false));
        }
        if mem::replace(&mut object.marked, true) {
            return Some((old, false));
        }
        if walk == Mark::Minor {
            // A registered object promotes: young registrations move to the old list.
            if aging && object.leaf && !object.aged && !object.registered {
                object.aged = true;
                return Some((true, true));
            }
            object.old = true;
        }
        Some((old, true))
    }

    /// Whether the minor collection in progress keeps fresh leaf objects young once.
    pub(crate) const fn is_aging(&self) -> bool {
        self.aging
    }

    /// Starts a minor collection: it keeps fresh leaf objects young once when leaf objects
    /// were allocated since the last sweep; true then. The sweep ends it.
    pub(crate) fn start_aging(&mut self) -> bool {
        self.aging = self.fresh_leaves != 0;
        self.aging
    }

    /// Whether the minor in progress leaves the large object starting at `addr` young: a
    /// leaf it kept young, or a fresh one it has not reached yet (which it will keep young
    /// when it does): a dirty card that refers to it stays dirty for the next minor. Only
    /// meaningful while [`Self::start_aging`]'s minor marks.
    pub(crate) fn stays_young(&self, addr: usize) -> bool {
        if !self.aging || addr < self.low || addr >= self.high {
            return false;
        }
        self.objects
            .get(&addr)
            .is_some_and(|object| {
                object.leaf
                    && !object.old
                    && !object.registered
                    && (object.marked || !object.aged)
            })
    }

    /// Promotes the leaf starting at `addr` that the minor in progress marked and would have
    /// kept young: its sweep counts it promoted.
    pub(crate) fn promote_kept(&mut self, addr: usize) {
        let object = self.objects.get_mut(&addr).expect("a kept large object");
        debug_assert!(object.marked && !object.old);
        object.old = true;
    }

    /// Makes the large object starting at `addr` promote like any other object when the
    /// minor in progress, which has marked nothing yet, marks it: for an ordinary root, which
    /// its source may stop reporting once it is old (`Roots::stable_values`).
    pub(crate) fn pin(&mut self, addr: usize) {
        if addr < self.low || addr >= self.high {
            return;
        }
        if let Some(object) = self.objects.get_mut(&addr) {
            debug_assert!(!object.marked, "pinned before marking");
            object.aged = true;
        }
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

    /// Whether the large object starting at `addr` survives as marking stands: marked, or
    /// with `minor` old; `None` if there is none.
    pub fn survives(&self, addr: usize, minor: bool) -> Option<bool> {
        self.objects.get(&addr).map(|object| (minor && object.old) || object.marked)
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

    /// Trims the cache and the pool's idle pages to [`CACHE_KEPT`], then returns to the pool,
    /// caches or unmaps every object `scope` frees,
    /// handing it to `release` first (and with `poison` filling its bytes with [`POISON`]
    /// after) and clears all marks. Minor rescue marks keep their objects young, and so do
    /// the marks of the leaf objects a minor keeps young once ([`Self::mark`]).
    pub fn sweep(
        &mut self,
        scope: Scope,
        poison: bool,
        release: &mut impl FnMut(NonNull<GcHeader>),
    ) -> Census {
        // Beyond a small reserve, what the previous sweep freed and nothing reused since
        // goes back to the system.
        self.trim_cache();
        self.aging = false;
        self.fresh_leaves = 0;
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
            self.free(start, object);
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
    use super::pool::CHUNK;
    use super::{CACHE_KEPT, CACHE_LIMIT, LargeObjects, POOL_LIMIT, mapped_size};
    use crate::arena::{Mark, Scope};
    use crate::mapping::page_size;

    /// Allocates a large object of `size` bytes reserving `reserve` bytes: its address and its
    /// possibly dirty bytes.
    fn alloc_reserving(objects: &mut LargeObjects, size: usize, reserve: usize) -> (usize, usize) {
        let mapped = mapped_size(size).expect("a mappable size");
        let (base, dirty) = objects
            .alloc(size, mapped, reserve.max(mapped), true)
            .expect("a mapping");
        (base.addr().get(), dirty)
    }

    /// Allocates a large object of `size` bytes: its address and its possibly dirty bytes.
    fn alloc(objects: &mut LargeObjects, size: usize) -> (usize, usize) {
        alloc_reserving(objects, size, 0)
    }

    /// Frees every object: none is marked.
    fn free_all(objects: &mut LargeObjects) {
        objects.sweep(Scope::Full, false, &mut |_| {});
    }

    #[test]
    fn a_freed_mapping_is_reused_with_its_touched_bytes_dirty() {
        let mut objects = LargeObjects::default();
        for size in [POOL_LIMIT / 2, POOL_LIMIT + 64 * page_size()] {
            let (first, dirty) = alloc(&mut objects, size);
            assert_eq!(dirty, 0, "fresh pages are zero");
            free_all(&mut objects);
            assert_eq!(objects.cached_bytes(), size);
            let (second, dirty) = alloc(&mut objects, size - 16);
            assert_eq!(second, first, "the freed pages come back");
            assert_eq!(dirty, size);
            assert_eq!(objects.cached_bytes(), 0);
            free_all(&mut objects);
            objects.release_cache();
        }
    }

    #[test]
    fn idle_pooled_pages_past_the_budget_are_given_back_and_read_zero_again() {
        let mut objects = LargeObjects::default();
        let (kept, _) = alloc(&mut objects, POOL_LIMIT);
        let freed: Vec<usize> = (0..5).map(|_| alloc(&mut objects, POOL_LIMIT).0).collect();
        for &addr in &freed {
            // SAFETY: the object owns `POOL_LIMIT` writable bytes.
            unsafe { (addr as *mut u8).write_bytes(0x5a, POOL_LIMIT) };
        }
        assert!(objects.mark(kept, Mark::Minor).is_some());
        objects.sweep(Scope::Young, false, &mut |_| {});
        assert_eq!(
            objects.cached_bytes(),
            5 * POOL_LIMIT,
            "freed pages stay for reuse"
        );
        // Nothing reused them since: the next sweep keeps only the budget.
        objects.sweep(Scope::Young, false, &mut |_| {});
        assert!(objects.cached_bytes() <= CACHE_KEPT);
        let (again, dirty) = alloc(&mut objects, POOL_LIMIT);
        assert_eq!((again, dirty), (freed[0], 0));
        // SAFETY: the object owns `POOL_LIMIT` bytes, committed again.
        let bytes = unsafe { core::slice::from_raw_parts_mut(again as *mut u8, POOL_LIMIT) };
        assert!(bytes.iter().all(|&byte| byte == 0));
        bytes.fill(1);
        free_all(&mut objects);
        objects.release_cache();
        assert_eq!(objects.cached_bytes(), 0);
    }

    #[test]
    fn a_pooled_buffer_grows_into_its_reservation_until_a_neighbour() {
        let mut objects = LargeObjects::default();
        let page = page_size();
        let (buffer, _) = alloc_reserving(&mut objects, 2 * page, 4 * page);
        let (next, _) = alloc(&mut objects, 2 * page);
        assert_eq!(next, buffer + 4 * page, "placed past the reservation");
        assert_eq!(objects.try_grow(buffer, 4 * page), Some(2 * page));
        assert_eq!(objects.try_grow(buffer, 4 * page + 16), None);
        // A full chunk hands reserved pages to other objects before mapping another.
        let (grower, _) = alloc_reserving(&mut objects, page, 8 * page);
        assert_eq!(grower, next + 2 * page);
        let free = CHUNK / page - 14;
        for _ in 0..free {
            alloc(&mut objects, page);
        }
        let (stolen, _) = alloc(&mut objects, page);
        assert_eq!(
            stolen,
            grower + page,
            "the reservation went to a new object"
        );
        assert_eq!(objects.try_grow(grower, 2 * page), None);
    }

    #[test]
    fn stale_small_mappings_make_room_for_the_latest_frees() {
        let mut objects = LargeObjects::default();
        // Many own mappings that no later request fits in, then a sweep's worth of bigger
        // ones: the bigger ones must be cached and reused.
        for _ in 0..64 {
            alloc(&mut objects, POOL_LIMIT + 1);
        }
        free_all(&mut objects);
        let size = POOL_LIMIT + 64 * 1024 - 100;
        let count = CACHE_LIMIT / mapped_size(size).expect("a mappable size");
        let freed: Vec<usize> = (0..count).map(|_| alloc(&mut objects, size).0).collect();
        free_all(&mut objects);
        let reused = (0..count)
            .filter(|_| freed.contains(&alloc(&mut objects, size + 8).0))
            .count();
        assert_eq!(reused, count);
    }

    #[test]
    fn only_the_biggest_mapping_past_the_limit_is_kept_and_trimming_drops_it() {
        let mut objects = LargeObjects::default();
        let big = CACHE_LIMIT + 4 * page_size();
        let bigger = CACHE_LIMIT + 6 * page_size();
        alloc(&mut objects, big);
        let (kept, _) = alloc(&mut objects, bigger);
        free_all(&mut objects);
        assert_eq!(
            objects.cached_bytes(),
            bigger,
            "one mapping past the limit, the biggest"
        );
        let (reused, dirty) = alloc(&mut objects, big);
        assert_eq!(reused, kept, "a smaller request takes it, cut to its size");
        assert_eq!(dirty, big);
        free_all(&mut objects);
        assert_eq!(objects.cached_bytes(), big);
        objects.trim_cache();
        assert!(objects.cached_bytes() <= CACHE_KEPT);
    }

    /// A loop replacing multi-megabyte objects (`b'x' * 10_000_000`) frees several of them in
    /// each sweep: all of them come back for the next ones, with no fresh pages to fault in,
    /// and the next sweep gives back what nothing reused.
    #[test]
    fn every_mapping_a_sweep_frees_is_reused_within_the_limit() {
        let mut objects = LargeObjects::default();
        let size = 10 << 20;
        let freed: Vec<usize> = (0..4).map(|_| alloc(&mut objects, size).0).collect();
        free_all(&mut objects);
        assert_eq!(objects.cached_bytes(), 4 * size);
        for _ in 0..3 {
            let (again, dirty) = alloc(&mut objects, size - 16);
            assert!(freed.contains(&again), "a freed mapping comes back");
            assert_eq!(dirty, size);
        }
        assert_eq!(objects.cached_bytes(), size);
        // Past the limit, the oldest frees make room for the newest.
        let count = CACHE_LIMIT / size + 2;
        for _ in 0..count {
            alloc(&mut objects, size);
        }
        free_all(&mut objects);
        assert_eq!(objects.cached_bytes(), CACHE_LIMIT / size * size);
        objects.sweep(Scope::Young, false, &mut |_| {});
        assert!(
            objects.cached_bytes() <= CACHE_KEPT,
            "a sweep trims what nothing reused"
        );
        objects.release_cache();
    }
}
