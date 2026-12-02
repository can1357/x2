//! Remembered cards for large indexed containers. Coordinates belong to the owner, not its
//! relocatable buffer. Partially dirty owners keep `WATCH`: an ordinary barrier supersedes
//! their cards, so unindexed and structural writes retain the whole-object fallback.

use core::cell::Cell;
use core::ops::Range;
use core::ptr::NonNull;
use std::collections::HashMap;

use abi::GcHeader;

use super::Heap;
use crate::arena::Scope;
use crate::trace::Tracer;

const CARD: usize = 1 << Heap::CARD_SHIFT;
const WORD: usize = u64::BITS as usize;
const MIN_ENTRIES: usize = 8 * CARD;
const MIN_CACHED_ENTRIES: usize = 16 * CARD;
const CACHE_LEN: usize = Heap::CARD_CACHE_MASK + 1;
type Block = (NonNull<GcHeader>, usize);

/// One bitmap per touched block, in insertion order for deterministic collection. Nearby
/// writes usually hit the last bitmap without hashing; storage is reused between collections.
#[derive(Default)]
pub(super) struct DirtyCards {
    blocks: Vec<(Block, u64)>,
    positions: HashMap<Block, usize>,
    cache: Vec<Cell<u64>>,
    cache_used: bool,
}

impl DirtyCards {
    fn record(&mut self, owner: NonNull<GcHeader>, slots: Range<usize>) {
        let first = slots.start / CARD;
        let last = (slots.end - 1) / CARD;
        for word in first / WORD..=last / WORD {
            let base = word * WORD;
            let lo = first.saturating_sub(base);
            let hi = (last - base).min(WORD - 1);
            let mask = (u64::MAX << lo) & (u64::MAX >> (WORD - 1 - hi));
            let key = (owner, word);
            if let Some((previous, bits)) = self.blocks.last_mut()
                && *previous == key
            {
                *bits |= mask;
            } else {
                let index = *self.positions.entry(key).or_insert_with(|| {
                    let index = self.blocks.len();
                    self.blocks.push((key, 0));
                    index
                });
                self.blocks[index].1 |= mask;
            }
        }
    }

    /// Publishes an exact fast-path cache for the cards already recorded in `blocks`.
    fn cache(&mut self, base: &Cell<*const u64>, owner: NonNull<GcHeader>, index: usize) {
        let Some((bucket, key)) = Heap::card_cache_key(owner, index) else {
            return;
        };
        if self.cache.is_empty() {
            self.cache.resize_with(CACHE_LEN, || Cell::new(0));
            base.set(self.cache.as_ptr().cast());
        }
        self.cache[bucket].set(key);
        self.cache_used = true;
    }

    /// Visits runs of adjacent cards, reading no clean entries between disjoint writes.
    pub(super) fn ranges(&self, mut visit: impl FnMut(NonNull<GcHeader>, Range<usize>)) {
        for &((owner, word), mut bits) in &self.blocks {
            let base = word * WORD * CARD;
            while bits != 0 {
                let lo = bits.trailing_zeros();
                let hi = lo + (bits >> lo).trailing_ones();
                visit(
                    owner,
                    base + lo as usize * CARD..base.saturating_add(hi as usize * CARD),
                );
                bits &= u64::MAX.unbounded_shl(hi);
            }
        }
    }

    /// A tag is only a hit while its authoritative card is in `blocks`. Invalidate all
    /// tags when consuming or dropping that log, before any owner can die and its address
    /// can be reused. A collision replaces a tag but does not remove a recorded card.
    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.positions.clear();
        if core::mem::take(&mut self.cache_used) {
            self.cache.fill(Cell::new(0));
        }
    }
}

impl Heap {
    /// Shift from a physical item index to a card index, used by compiled indexed stores.
    pub const CARD_SHIFT: usize = 7;

    /// Mask of the direct-mapped cache's bucket, for compiled indexed stores.
    pub const CARD_CACHE_MASK: usize = 4095;

    /// Owner shift in an exact packed cache key, above a physical card number.
    pub const CARD_OWNER_SHIFT: u32 = 17;

    /// Exclusive slot bound of packed keys; bigger indices always take the normal path.
    pub const CARD_INDEX_LIMIT: usize = 1 << (Self::CARD_OWNER_SHIFT + 4 + Self::CARD_SHIFT as u32);

    /// Offset of the nullable card-cache base pointer within the stable runtime heap.
    pub const CARD_CACHE_OFFSET: usize = core::mem::offset_of!(Self, card_cache_base);

    /// The exact key needs all 43 bits of the aligned owner address below 2^47 and
    /// 21 bits of card index. No tag is zero because the owner address is nonzero.
    #[inline(always)]
    fn card_cache_key(owner: NonNull<GcHeader>, index: usize) -> Option<(usize, u64)> {
        if index >= Self::CARD_INDEX_LIMIT {
            return None;
        }
        let owner = owner.addr().get();
        debug_assert!(owner as u64 >> 47 == 0 && owner & 15 == 0);
        let card = index >> Self::CARD_SHIFT;
        let bucket = ((owner >> 4) + card) & Self::CARD_CACHE_MASK;
        Some((bucket, ((owner as u64) << Self::CARD_OWNER_SHIFT) | card as u64))
    }

    #[inline(always)]
    fn has_dirty_card(&self, owner: NonNull<GcHeader>, index: usize) -> bool {
        let base = self.card_cache_base.get();
        if base.is_null() {
            return false;
        }
        Self::card_cache_key(owner, index).is_some_and(|(bucket, key)| {
            // SAFETY: the published cache allocation has CACHE_LEN live cells, shared
            // under the GIL, and the mask keeps `bucket` inside that allocation.
            unsafe { base.add(bucket).read() == key }
        })
    }

    /// Whether a leaf store to an indexed owner must take the barrier instead of storing.
    ///
    /// # Safety
    /// As for [`Self::barrier_cached_for`]. The answer expires at the next safepoint.
    #[inline(always)]
    pub unsafe fn needs_indexed_barrier<'a>(
        owner: NonNull<GcHeader>,
        index: usize,
        heap: impl FnOnce() -> &'a Self,
    ) -> bool {
        // SAFETY: the owner is live, and a dirty card covers this physical index.
        (unsafe { Self::needs_barrier(owner) }) && !heap().has_dirty_card(owner, index)
    }

    /// Records writes to logical list or dict slots, testing a cached dirty card inline.
    ///
    /// # Safety
    /// As for [`Self::barrier_range`]; no safepoint is allowed when resolving `heap`.
    #[inline(always)]
    pub unsafe fn barrier_cached_for<'a>(
        owner: NonNull<GcHeader>,
        extent: usize,
        slots: Range<usize>,
        heap: impl FnOnce() -> &'a Self,
    ) {
        // SAFETY: callers supply the live owner of the written slots.
        if unsafe { Self::needs_barrier(owner) } && !slots.is_empty() {
            let heap = heap();
            let last = slots.end - 1;
            if slots.start >> Self::CARD_SHIFT == last >> Self::CARD_SHIFT
                && heap.has_dirty_card(owner, last)
            {
                return;
            }
            heap.barrier_range_slow(owner, extent, slots, true);
        }
    }

    /// Records new heap edges in `slots` of an indexed owner. Its trace function visits
    /// [`Tracer::item_range`]; `extent` is the logical table size. Small or dense updates
    /// use the ordinary barrier. Moving entries must cover their destinations; replacing
    /// storage or changing the index layout requires [`Heap::barrier`].
    ///
    /// # Safety
    /// `owner` must be a live object of this heap. Its visitor and writer must agree on
    /// the slot numbering, with no safepoint between the store and this barrier.
    #[inline]
    pub unsafe fn barrier_range(
        &self,
        owner: NonNull<GcHeader>,
        extent: usize,
        slots: Range<usize>,
    ) {
        // SAFETY: as for `barrier`, the mutator supplies the live owner of the written slots.
        if unsafe { Self::needs_barrier(owner) } {
            self.barrier_range_slow(owner, extent, slots, false);
        }
    }

    /// [`Self::barrier_range`] for an owner with `WATCH`: remembers it or dirties the cards
    /// of `slots`. Out of line, so the inlined barrier stays one load and one test (a leaf
    /// interpreter handler gets no stack frame from it).
    #[cold]
    #[inline(never)]
    fn barrier_range_slow(
        &self,
        owner: NonNull<GcHeader>,
        extent: usize,
        slots: Range<usize>,
        cached: bool,
    ) {
        if slots.is_empty() {
            return;
        }
        // A range covering half the object or more remembers the whole object.
        let most = slots.len() >= extent.div_ceil(2);
        let min_entries = if cached { MIN_CACHED_ENTRIES } else { MIN_ENTRIES };
        if extent < min_entries || most {
            self.remember(owner);
        } else {
            let mut cards = self.cards.borrow_mut();
            let first = slots.start;
            let single_card = first >> Self::CARD_SHIFT == (slots.end - 1) >> Self::CARD_SHIFT;
            cards.record(owner, slots);
            if cached && single_card {
                cards.cache(&self.card_cache_base, owner, first);
            }
        }
    }

    pub(super) fn trace_card(
        &self,
        owner: NonNull<GcHeader>,
        slots: Range<usize>,
        tracer: &mut Tracer,
    ) {
        tracer.with_item_range(slots, |tracer| self.trace_fields(owner, tracer));
    }

    /// Full barriers supersede cards. At major remark, an unmarked owner is either dead or
    /// still to be marked in full; its dirty edges must not keep otherwise dead objects alive.
    /// In a minor, keep runs that may still refer to young survivors. Invalidate the tag
    /// cache before rebuilding the log: only cards in the new log may earn a cache hit.
    pub(super) fn trace_dirty_cards(&mut self, scope: Scope, tracer: &mut Tracer) {
        let aging = scope == Scope::Young && self.ages_young();
        let mut held = Vec::new();
        self.cards.borrow().ranges(|owner, slots| {
            // SAFETY: cards belong to allocated owners and are cleared before every sweep.
            if unsafe { Self::needs_barrier(owner) }
                && (scope == Scope::Young || self.is_marked(owner.addr().get()))
            {
                let before = tracer.pending().len();
                self.trace_card(owner, slots.clone(), tracer);
                if aging
                    && tracer.pending()[before..]
                        .iter()
                        .any(|&child| self.stays_young(child))
                {
                    held.push((owner, slots));
                }
            }
        });
        let cards = self.cards.get_mut();
        cards.clear();
        for (owner, slots) in held {
            cards.record(owner, slots);
        }
    }
}
