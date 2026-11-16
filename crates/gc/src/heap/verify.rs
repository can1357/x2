//! The heap verifier: a full walk checking the invariants the collector relies on.

use core::ptr::NonNull;
use std::collections::HashSet;

use abi::{GcFlags, GcHeader, ObjKind};

use super::{Heap, Roots};
use crate::error::VerifyError;
use crate::trace::Tracer;

impl Heap {
    /// Checks every invariant the collector relies on and reports the first violation:
    /// every precise root and every live object's type pointer and traced reference points
    /// at the start of an allocated object; every allocated object has a valid, registered
    /// kind whose size function fits its slot; every free arena slot is all zero bytes.
    ///
    /// Generational and incremental invariants too: `OLD` agrees with the object's age,
    /// `WATCH` is set exactly on old objects that are not `REMEMBERED`, `REMEMBERED` exactly
    /// on the objects in the remembered set; outside a major cycle no old, unremembered
    /// object refers to a young one ([`VerifyError::UnrecordedEdge`]); during a major cycle
    /// no marked, unremembered object refers to an object that is neither marked nor on the
    /// mark stack ([`VerifyError::LostEdge`]).
    ///
    /// Costs a walk of the whole heap. Run it between mutator steps (for example after every
    /// allocation in stress mode); it allocates nothing on the heap and never collects. The
    /// root source's `report` is called and so clears its stale stack slots, as a collection
    /// would.
    pub fn verify(&self) -> Result<(), VerifyError> {
        let mut tracer = Tracer::new();
        if let Some(mut source) = self.roots {
            // SAFETY: `set_root_source` requires the source to be valid and unaliased during
            // verification.
            unsafe { source.as_mut() }.report(&mut Roots::new(&mut tracer));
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
            self.tracer.pending().iter().copied().collect()
        } else {
            HashSet::new()
        };
        let sets = Sets { remembered, gray };
        for object in self.arenas.objects().chain(self.large.objects()) {
            self.verify_object(object, &mut tracer, &sets)?;
        }
        match self.arenas.first_dirty_free_slot() {
            Some(slot) => Err(VerifyError::DirtyFreeSlot {
                slot: slot.addr().get(),
            }),
            None => Ok(()),
        }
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
        tracer.object(unsafe { object.as_ref() }.ty());
        if let Some(trace) = ops.trace {
            // SAFETY: the object is allocated and of the kind `trace` was registered for.
            unsafe {
                trace(object, tracer);
            }
        }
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
        self.verify_generation(object, flags, &targets, sets)
    }

    /// Checks the age, barrier and marking invariants of one object with flags `flags` and
    /// outgoing references `targets`.
    fn verify_generation(
        &self,
        object: NonNull<GcHeader>,
        flags: GcFlags,
        targets: &[NonNull<GcHeader>],
        sets: &Sets,
    ) -> Result<(), VerifyError> {
        let addr = object.addr().get();
        let old = self.is_old(addr);
        let marked = self.is_marked(addr);
        let flagged_old = flags.contains(GcFlags::OLD);
        let remembered = flags.contains(GcFlags::REMEMBERED);
        // During a major cycle, objects become `OLD` when marked and old at the sweep.
        let age_agrees = flagged_old == old || (self.marking && flagged_old && marked);
        let watch_agrees = flags.contains(GcFlags::WATCH) == (flagged_old && !remembered);
        if !age_agrees || !watch_agrees || remembered != sets.remembered.contains(&object) {
            return Err(VerifyError::BadFlags {
                object: addr,
                flags: flags.bits(),
            });
        }
        if remembered {
            return Ok(());
        }
        for &target in targets {
            let target_addr = target.addr().get();
            if !self.marking && old && !self.is_old(target_addr) {
                return Err(VerifyError::UnrecordedEdge {
                    object: addr,
                    target: target_addr,
                });
            }
            let reachable = self.is_marked(target_addr) || sets.gray.contains(&target);
            if self.marking && marked && !reachable {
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
            .alloc(PAIR, ptr::null_mut(), 20_000)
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
    fn writes_to_free_slots_are_reported() {
        let mut fixture = Fixture::small();
        let a = fixture.pair(int(1), Value::NONE);
        // `a` fills slot 0 of a fresh 32-byte class arena, so slot 1 starts 32 bytes later.
        let free_slot = a.cast::<u8>().as_ptr().wrapping_add(32);
        // SAFETY: the next slot of the arena is committed, free and unreferenced.
        unsafe {
            free_slot.wrapping_add(8).write(1);
        }
        let slot = free_slot.addr();
        assert_eq!(
            fixture.heap.verify(),
            Err(VerifyError::DirtyFreeSlot { slot })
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
