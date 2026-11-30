//! Remembered cards for large indexed containers. Coordinates belong to the owner, not its
//! relocatable buffer. Partially dirty owners keep `WATCH`: an ordinary barrier supersedes
//! their cards, so unindexed and structural writes retain the whole-object fallback.

use core::ops::Range;
use core::ptr::NonNull;
use std::collections::HashMap;

use abi::GcHeader;

use super::Heap;
use crate::arena::Scope;
use crate::trace::Tracer;

const CARD: usize = 128;
const WORD: usize = u64::BITS as usize;
const MIN_ENTRIES: usize = 8 * CARD;
type Block = (NonNull<GcHeader>, usize);

/// One bitmap per touched block, in insertion order for deterministic collection. Nearby
/// writes usually hit the last bitmap without hashing; storage is reused between collections.
#[derive(Default)]
pub(super) struct DirtyCards {
    blocks: Vec<(Block, u64)>,
    positions: HashMap<Block, usize>,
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

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.positions.clear();
    }
}

impl Heap {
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
            self.barrier_range_slow(owner, extent, slots);
        }
    }

    /// [`Self::barrier_range`] for an owner with `WATCH`: remembers it or dirties the cards
    /// of `slots`. Out of line, so the inlined barrier stays one load and one test (a leaf
    /// interpreter handler gets no stack frame from it).
    #[cold]
    #[inline(never)]
    fn barrier_range_slow(&self, owner: NonNull<GcHeader>, extent: usize, slots: Range<usize>) {
        if slots.is_empty() {
            return;
        }
        // A range covering half the object or more remembers the whole object.
        let most = slots.len() >= extent.div_ceil(2);
        if extent < MIN_ENTRIES || most {
            self.remember(owner);
        } else {
            self.cards.borrow_mut().record(owner, slots);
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
    /// In a minor that keeps fresh large leaf objects young, a card that refers to one of
    /// them stays dirty for the next minor, which must see that reference again.
    pub(super) fn trace_dirty_cards(&mut self, scope: Scope, tracer: &mut Tracer) {
        let aging = scope == Scope::Young && self.large.is_aging();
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
