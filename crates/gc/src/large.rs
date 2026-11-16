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
    /// The object's own mapping; the object starts at its base.
    mapping: Mapping,
    /// The object's slot: its requested size rounded up to 16 bytes.
    slot_size: usize,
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
}

/// Bytes mapped for a large object of `size` bytes: whole pages.
pub fn mapped_size(size: usize) -> Result<usize, HeapError> {
    size.checked_next_multiple_of(page_size())
        .ok_or(HeapError::TooLarge { bytes: size })
}

impl LargeObjects {
    /// Maps a zeroed large object of `size` bytes; `mapped` is [`mapped_size`] of `size`.
    pub fn alloc(&mut self, size: usize, mapped: usize) -> Result<NonNull<u8>, HeapError> {
        let mapping = Mapping::map_low(mapped, 1, Access::ReadWrite)?;
        let base = mapping.base();
        let start = mapping.addr();
        self.low = if self.high == 0 {
            start
        } else {
            self.low.min(start)
        };
        self.high = self.high.max(start + mapped);
        self.mapped += mapped;
        let object = LargeObject {
            mapping,
            slot_size: size.next_multiple_of(16),
            marked: false,
            old: false,
            frozen: false,
            registered: false,
        };
        self.objects.insert(start, object);
        Ok(base)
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

    /// Marks the large object starting at `addr`; true if it exists and was unmarked.
    pub fn mark(&mut self, addr: usize) -> bool {
        self.objects
            .get_mut(&addr)
            .is_some_and(|object| !mem::replace(&mut object.marked, true))
    }

    /// Records that the large object starting at `addr` is registered for finalization; true
    /// the first time.
    pub fn register(&mut self, addr: usize) -> bool {
        self.objects
            .get_mut(&addr)
            .is_some_and(|object| !mem::replace(&mut object.registered, true))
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

    /// Unmaps every object `scope` frees, handing it to `release` first, makes every
    /// survivor old and clears all marks.
    pub fn sweep(&mut self, scope: Scope, release: &mut impl FnMut(NonNull<GcHeader>)) -> Census {
        let mut census = Census::default();
        let mut unmapped = 0;
        self.objects.retain(|_, object| {
            let marked = mem::take(&mut object.marked);
            let survives = match scope {
                Scope::Young => marked || object.old,
                Scope::Full => marked,
            };
            debug_assert!(survives || !object.frozen, "a frozen object was not kept");
            let size = object.mapping.size();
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
                unmapped += size;
                release(object.header());
            }
            survives
        });
        self.mapped -= unmapped;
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
                census.promoted_bytes += object.mapping.size();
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
}
