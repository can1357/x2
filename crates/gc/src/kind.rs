//! Per-[`ObjKind`] behaviour supplied by the `objects` crate: tracing, sizing and releasing.
//!
//! Out-of-line buffers (list items, dict entries, bigint limbs) come from the system
//! allocator, never from the GC heap. The owning object frees them in its [`ReleaseFn`] and
//! reports their size through [`Heap::note_external_alloc`](crate::Heap::note_external_alloc)
//! so they count toward the collection budget. A pointer into such a buffer does not keep its
//! owner alive: conservative scanning only recognises addresses inside heap slots, so code
//! must never hold one across a call that can allocate (rule G2).

use core::ptr::NonNull;

use abi::{GcHeader, ObjKind};

use crate::arena::Release;
use crate::trace::Tracer;

/// Reports every outgoing reference of a live object to the tracer, except the header's type
/// pointer, which the collector traces itself.
///
/// Called during collection on objects of the registered kind only. It must not allocate,
/// run Python code or write to the heap.
pub type TraceFn = unsafe fn(NonNull<GcHeader>, &mut Tracer);

/// The byte size of a live object of the registered kind, header included: at most the size
/// it was allocated with.
pub type SizeFn = unsafe fn(NonNull<GcHeader>) -> usize;

/// Frees the memory a dying object owns outside the heap and returns how many bytes that was.
///
/// Called exactly once per object, when it is reclaimed or the heap is dropped. Other heap
/// objects may already be gone, so it must read only the dying object and its own buffers,
/// and it must not allocate on the heap or run Python code.
pub type ReleaseFn = unsafe fn(NonNull<GcHeader>) -> usize;

/// What the collector needs to know about one [`ObjKind`].
#[derive(Clone, Copy)]
pub struct KindOps {
    /// Reports outgoing references; `None` for kinds whose only reference is the type.
    pub trace: Option<TraceFn>,
    /// Computes the object's size; used by the heap verifier.
    pub size: SizeFn,
    /// Frees out-of-line memory; `None` for kinds that own none.
    pub release: Option<ReleaseFn>,
}

/// The registration table: [`KindOps`] per kind discriminant.
pub struct KindTable {
    ops: [Option<KindOps>; 256],
    /// 256-bit bitmap of kinds opted into worker-thread stop-the-world parallel tracing
    /// (`docs/contracts/gc.md`).
    parallel: [u64; 4],
}

impl KindTable {
    /// A table with no kind registered.
    pub const EMPTY: Self = Self {
        ops: [None; 256],
        parallel: [0; 4],
    };

    /// Registers the behaviour of `kind`.
    ///
    /// # Panics
    /// If `kind` is already registered.
    pub fn register(&mut self, kind: ObjKind, ops: KindOps) {
        let entry = &mut self.ops[kind as usize];
        assert!(entry.is_none(), "{kind:?} is registered twice");
        *entry = Some(ops);
    }

    /// Marks `kind`'s registered trace function as safe for concurrent read-only execution on
    /// stop-the-world parallel marking worker threads (no TLS, no C API hooks, no mutable side
    /// state).
    pub const fn set_parallel_safe(&mut self, kind: ObjKind, safe: bool) {
        let index = kind as usize;
        let word = index >> 6;
        let bit = 1_u64 << (index & 63);
        if safe {
            self.parallel[word] |= bit;
        } else {
            self.parallel[word] &= !bit;
        }
    }

    /// Whether `kind` is opted into parallel worker-thread scanning.
    #[inline(always)]
    pub const fn is_parallel_safe(&self, kind: ObjKind) -> bool {
        let index = kind as usize;
        (self.parallel[index >> 6] & (1_u64 << (index & 63))) != 0
    }

    /// Returns `kind`'s trace function if it is opted into parallel worker-thread scanning.
    #[inline(always)]
    pub const fn parallel_trace(&self, kind: ObjKind) -> Option<TraceFn> {
        let index = kind as usize;
        if (self.parallel[index >> 6] & (1_u64 << (index & 63))) != 0 {
            match &self.ops[index] {
                Some(ops) => ops.trace,
                None => None,
            }
        } else {
            None
        }
    }

    /// Whether `kind` has a registered trace function at all (false for `trace: None`).
    #[inline(always)]
    pub const fn has_trace(&self, kind: ObjKind) -> bool {
        matches!(&self.ops[kind as usize], Some(KindOps { trace: Some(_), .. }))
    }

    /// The behaviour registered for `kind`, if any.
    #[inline]
    pub const fn get(&self, kind: ObjKind) -> Option<&KindOps> {
        self.ops[kind as usize].as_ref()
    }

    /// Whether objects of `kind` must be handed to a release function when they die.
    #[inline(always)]
    pub const fn release_of(&self, kind: ObjKind) -> Release {
        match &self.ops[kind as usize] {
            Some(KindOps {
                release: Some(_), ..
            }) => Release::Needed,
            _ => Release::NotNeeded,
        }
    }

    /// Runs the release function of `object`'s kind, if it has one, and returns the bytes it
    /// freed outside the heap.
    ///
    /// # Safety
    /// `object` is an allocated object with an initialised header that is being reclaimed;
    /// it is released exactly once.
    pub unsafe fn release(&self, object: NonNull<GcHeader>) -> usize {
        // SAFETY: the caller guarantees an initialised header.
        let kind = unsafe { object.as_ref() }.kind();
        match self.get(kind).and_then(|ops| ops.release) {
            // SAFETY: the object is of the registered kind and released only here.
            Some(release) => unsafe { release(object) },
            None => 0,
        }
    }
}
