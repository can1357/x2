//! The heap verifier: a full walk checking the invariants the collector relies on.

use core::ops::Range;
use core::ptr::NonNull;
use std::collections::{HashMap, HashSet};

use abi::{GcFlags, GcHeader, ObjKind};

use super::collect::RootSearch;
use super::{Heap, Roots};
use crate::error::VerifyError;
use crate::trace::Tracer;

/// In stress mode, the verifications between two scans of every free arena byte
/// ([`Heap::verify`]).
const FREE_SCAN_PERIOD: u32 = 256;

impl Heap {
    /// Checks every invariant the collector relies on and reports the first violation:
    /// every precise root and every live object's type pointer and traced reference points
    /// at the start of an allocated object; every allocated object has a valid, registered
    /// kind whose size function fits its slot.
    ///
    /// Generational and incremental invariants too: `OLD` agrees with the object's age,
    /// `WATCH` is set exactly on old objects that are not `REMEMBERED`, `REMEMBERED` exactly
    /// on the objects in the remembered set; outside a major cycle no old, unremembered object
    /// that the last minor did not hold for the next one refers to a young one outside its
    /// recorded cards ([`VerifyError::UnrecordedEdge`]);
    /// during a major cycle no marked, unremembered object refers from a clean slot to an
    /// object that is neither marked nor on the mark stack ([`VerifyError::LostEdge`]).
    /// While every sweep has poisoned what it freed (debug builds, verify mode from the
    /// start), every free arena slot still holds only zeros or the poison
    /// ([`VerifyError::FreedSlotWritten`]). In stress mode that scan of every free byte runs
    /// at every [`FREE_SCAN_PERIOD`]th verification only, since stress verifies at every
    /// allocation: a write to a freed slot is then reported up to that many verifications
    /// late, or missed if the slot is reused first.
    ///
    /// Costs a walk of the whole heap. Run it between mutator steps (for example after every
    /// allocation in stress mode); it allocates nothing on the heap and never collects. The
    /// root source's `report` is called and so clears its stale stack slots, as a collection
    /// would.
    pub fn verify(&self) -> Result<(), VerifyError> {
        let mut tracer = Tracer::for_verifier();
        if let Some(mut source) = self.roots {
            // SAFETY: `set_root_source` requires the source to be valid and unaliased during
            // verification.
            unsafe { source.as_mut() }.report(&mut Roots::for_verifier(self, &mut tracer));
            while let Some(target) = tracer.pop() {
                if !self.is_object_start(target) {
                    return Err(VerifyError::BadRoot {
                        target: target.addr().get(),
                    });
                }
            }
        }
        let remembered: HashSet<NonNull<GcHeader>> =
            self.remembered.borrow().iter().copied().collect();
        let gray: HashSet<NonNull<GcHeader>> = if self.marking {
            self.tracer
                .pending()
                .iter()
                .copied()
                .chain(self.medium_work.iter().copied())
                .chain(self.arenas.gray_gt_objects())
                .collect()
        } else {
            HashSet::new()
        };
        let mut cards: HashMap<_, Vec<_>> = HashMap::new();
        self.cards.borrow().ranges(|owner, slots| {
            if !remembered.contains(&owner) {
                cards.entry(owner).or_default().push(slots);
            }
        });
        let sets = Sets {
            remembered,
            gray,
            cards,
            held: self.held.iter().copied().collect(),
        };
        for object in self
            .arenas
            .objects(self.all_cursors())
            .chain(self.large.objects())
        {
            self.verify_object(object, &mut tracer, &sets)?;
        }
        let verification = self.verifications.get().wrapping_add(1);
        self.verifications.set(verification);
        if self.always_poisoned
            && (!self.config.stress || verification.is_multiple_of(FREE_SCAN_PERIOD))
            && let Some((slot, at)) = self.arenas.written_free_slot(self.all_cursors())
        {
            return Err(VerifyError::FreedSlotWritten { slot, at });
        }
        Ok(())
    }

    /// Where the root source reported `target`, a root that is no live object
    /// ([`VerifyError::BadRoot`]), as a suffix of the verifier's message: the word that held
    /// it and the source's description ([`Roots::label`]), from a second report that looks
    /// for it. A verifier's report changes nothing but stale stack slots it clears again, so
    /// the second one reports the same roots.
    pub(super) fn bad_root_source(&self, target: usize) -> String {
        let Some(mut source) = self.roots else {
            return String::new();
        };
        let mut tracer = Tracer::for_verifier();
        let mut search = RootSearch::new(target);
        // SAFETY: as in `verify`.
        unsafe { source.as_mut() }.report(&mut Roots::for_search(self, &mut tracer, &mut search));
        search.describe()
    }

    /// Checks one allocated object's kind, size and outgoing references.
    fn verify_object(
        &self,
        object: NonNull<GcHeader>,
        tracer: &mut Tracer,
        sets: &Sets,
    ) -> Result<(), VerifyError> {
        let addr = object.addr().get();
        // SAFETY: allocated objects start with a header; the kind byte is read raw because it
        // is not yet known to be a valid `ObjKind`.
        let byte = unsafe { object.cast::<u8>().add(GcHeader::KIND_OFFSET).read() };
        let kind = ObjKind::from_u8(byte).ok_or(VerifyError::InvalidKind { object: addr, byte })?;
        let ops = self
            .kinds
            .get(kind)
            .ok_or(VerifyError::UnregisteredKind { object: addr, kind })?;
        let capacity = self
            .arenas
            .capacity(addr)
            .or_else(|| self.large.capacity(addr))
            .unwrap_or(0);
        // SAFETY: the object is allocated and of the kind `size` was registered for.
        let size = unsafe { (ops.size)(object) };
        if size > capacity {
            return Err(VerifyError::Oversized {
                object: addr,
                size,
                capacity,
            });
        }
        // SAFETY: the header was validated above.
        let header = unsafe { object.as_ref() };
        if let Some(trace) = ops.trace {
            // SAFETY: the object is allocated and of the kind `trace` was registered for.
            unsafe {
                trace(object, tracer);
            }
        }
        if header.flags().contains(GcFlags::NO_FIELDS) && !tracer.is_empty() {
            return Err(VerifyError::LeafHasFields { object: addr });
        }
        tracer.object(header.ty());
        let targets: Vec<NonNull<GcHeader>> = tracer.drain().collect();
        for &target in &targets {
            if !self.is_object_start(target) {
                return Err(VerifyError::BadReference {
                    object: addr,
                    target: target.addr().get(),
                });
            }
        }
        // SAFETY: the header was validated above.
        let flags = unsafe { object.as_ref() }.flags();
        self.verify_generation(object, flags, &targets, sets, tracer)
    }

    /// Checks the age, barrier and marking invariants of one object with flags `flags` and
    /// outgoing references `targets`.
    fn verify_generation(
        &self,
        object: NonNull<GcHeader>,
        flags: GcFlags,
        targets: &[NonNull<GcHeader>],
        sets: &Sets,
        tracer: &mut Tracer,
    ) -> Result<(), VerifyError> {
        let addr = object.addr().get();
        let old = self.is_old(addr);
        let black = self.is_black(addr);
        let flagged_old = flags.contains(GcFlags::OLD);
        let remembered = flags.contains(GcFlags::REMEMBERED);
        // During a major cycle, objects become `OLD` when scanned (black) and old at the sweep.
        let age_agrees = flagged_old == old || (self.marking && flagged_old && black);
        let watch_agrees = flags.contains(GcFlags::WATCH) == (flagged_old && !remembered);
        if !age_agrees
            || !watch_agrees
            || (flagged_old && flags.contains(GcFlags::AGED))
            || remembered != sets.remembered.contains(&object)
        {
            return Err(VerifyError::BadFlags {
                object: addr,
                flags: flags.bits(),
            });
        }
        if remembered {
            return Ok(());
        }
        let mut covered = HashSet::new();
        if let Some(cards) = sets.cards.get(&object) {
            for slots in cards {
                self.trace_card(object, slots.clone(), tracer);
            }
            covered.extend(tracer.drain());
        }
        for &target in targets {
            let target_addr = target.addr().get();
            if !self.marking
                && old
                && !self.is_old(target_addr)
                && !covered.contains(&target)
                && !sets.held.contains(&object)
            {
                return Err(VerifyError::UnrecordedEdge {
                    object: addr,
                    target: target_addr,
                });
            }
            let reachable = self.is_marked(target_addr) || sets.gray.contains(&target);
            if self.marking && black && !reachable && !covered.contains(&target) {
                return Err(VerifyError::LostEdge {
                    object: addr,
                    target: target_addr,
                });
            }
        }
        Ok(())
    }
}

/// The remembered set and the mark stack, as sets, for the verifier.
struct Sets {
    remembered: HashSet<NonNull<GcHeader>>,
    gray: HashSet<NonNull<GcHeader>>,
    cards: HashMap<NonNull<GcHeader>, Vec<Range<usize>>>,
    /// Old objects the next minor rescans (`Heap::held`): their edges are recorded.
    held: HashSet<NonNull<GcHeader>>,
}

#[cfg(test)]
mod tests {
    use core::ptr;

    use abi::{GcHeader, Kind, Value};

    use crate::error::VerifyError;
    use crate::test_fixture::{Fixture, PAIR, int, value};

    #[test]
    fn a_consistent_heap_verifies() {
        let mut fixture = Fixture::small();
        let a = fixture.pair(int(1), Value::NONE);
        let b = fixture.pair(value(a), Value::TRUE);
        fixture.roots().extra.push(value(b));
        fixture.node(value(b), 32);
        fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), 50_000)
            .expect("large pair");
        assert_eq!(fixture.heap.verify(), Ok(()));
        fixture.heap.collect();
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn a_reference_to_a_non_object_is_reported() {
        let mut fixture = Fixture::small();
        let a = fixture.pair(int(1), Value::NONE);
        let interior = a.cast::<u8>().as_ptr().wrapping_add(16);
        // SAFETY: `a` is allocated and nothing else refers to its fields.
        unsafe {
            (*a.as_ptr()).second = Value::heap(Kind::Obj, interior);
        }
        let expected = VerifyError::BadReference {
            object: a.addr().get(),
            target: interior.addr(),
        };
        assert_eq!(fixture.heap.verify(), Err(expected));
    }

    #[test]
    fn a_dangling_root_is_reported() {
        let mut fixture = Fixture::small();
        let a = fixture.pair(int(1), Value::NONE);
        let free_slot = a.cast::<u8>().as_ptr().wrapping_add(32);
        fixture
            .roots()
            .extra
            .push(Value::heap(Kind::Obj, free_slot));
        assert_eq!(
            fixture.heap.verify(),
            Err(VerifyError::BadRoot {
                target: free_slot.addr()
            })
        );
    }

    #[test]
    fn invalid_kind_bytes_are_reported() {
        let mut fixture = Fixture::small();
        let a = fixture.pair(int(1), Value::NONE);
        let kind = a.cast::<u8>().as_ptr().wrapping_add(GcHeader::KIND_OFFSET);
        // SAFETY: the byte lies in the header of an allocated object nothing else is reading.
        unsafe {
            kind.write(0);
        }
        let expected = VerifyError::InvalidKind {
            object: a.addr().get(),
            byte: 0,
        };
        assert_eq!(fixture.heap.verify(), Err(expected));
        // Restore the header so dropping the heap stays sound.
        // SAFETY: as above.
        unsafe {
            kind.write(PAIR as u8);
        }
    }
}
