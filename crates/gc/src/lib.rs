//! `gc`: the x2 heap and its tracing, non-moving garbage collector.
//!
//! Every object starts with an [`abi::GcHeader`], is 16-byte aligned and lives below
//! `2**47`, so its address fits a NaN-boxed [`abi::Value`] (rule V7). Objects up to 8192
//! bytes live in size-class arenas carved from one reservation, with side allocation
//! bitmaps; bigger ones share pool chunks up to 256 KiB or get their own mapping, recorded in a
//! side table. Objects never move.
//!
//! The interpreter owns a [`Heap`] and passes it explicitly to allocating code; there is no
//! global heap. Per-kind behaviour (tracing, size, release of
//! out-of-line memory) is registered by the `objects` crate as [`KindOps`].
//!
//! Collection is generational and in place: minors free young garbage, normally promoting
//! survivors. A minor can give leaf objects one more collection to die young: this includes
//! some large leaves and, adaptively, certified fieldless arena objects. A byte-paced minor
//! enables arena aging at one eighth fieldless survivors among young candidates, and disables
//! it below one sixteenth. This saves premature promotions when many leaves survive and avoids
//! extra scanning when few do. [`abi::GcFlags::AGED`] records the first survival; promotion
//! clears it. [`Heap::barrier`] maintains remembered edges to young objects across minors.
//! Weak tables must revisit entries that stay young. Registered finalizers promote if reached
//! by the ordinary walk; rescue of a newly dead finalizer does not advance its age.
//! Major collections mark incrementally and finish stop-the-world. Collection runs only
//! from the allocation slow path (nursery or object threshold, every allocation in stress
//! mode, never while automatic collection is disabled
//! except to avoid running out of memory) or from [`Heap::collect`]. Roots are the
//! embedder's [`RootSource`] (value stack, globals, extra roots), a conservative scan of the
//! native stack and callee-saved registers, the frozen objects and the finalizer queue; weak
//! tables are swept through the same source between marking and sweeping. Objects
//! registered with [`Heap::register_finalizer`] are resurrected for one cycle when found
//! dead and handed to the embedder by [`Heap::pop_finalizer`]. [`Heap::verify`] checks the
//! heap's invariants, and [`HeapConfig::verify`] runs it around every collection step.
//!
//! The full contract for other crates is `docs/contracts/gc.md`.
//!
//! Out-of-line buffers such as list items and dict entries come from the system allocator,
//! not from this heap. Their owner traces them and frees them in its [`ReleaseFn`]. A pointer
//! into such a buffer never keeps the owner alive, so none may be held across a call that can
//! allocate (rule G2).

mod arena;
mod error;
mod heap;
mod image;
mod kind;
mod large;
mod mapping;
#[cfg_attr(target_os = "emscripten", path = "wasm_stack.rs")]
mod native_stack;
mod parallel;
#[cfg(not(target_os = "emscripten"))]
mod scratch;
mod size_class;
mod span;
#[cfg(test)]
mod test_fixture;
mod trace;

pub use arena::Cursor;
pub use error::{HeapError, VerifyError};
#[cfg(debug_assertions)]
pub use heap::ConservativeHit;
pub use heap::{
    AllocObserver, AllocSite, CollectionKind, CollectionLog, CollectionRecord, Heap, HeapConfig,
    HeapStats,
    HeapUsage, Liveness, PAUSE_BUCKETS, RootSource, Roots, Stress, UnpublishedAllocation,
    ValueStack,
};
pub use image::{
    ArenaChunkImage, ChunkImage, GtChunkImage, HeapImage, ImageClassifier, ImageReader,
    ImageRefusal, ImageWriter, LargeImage, Relocation, SpanImage, U32Words, U64Words,
};
pub use kind::{KindOps, ReleaseFn, SizeFn, TraceFn};
pub use large::OWN_MAPPING_ABOVE;
pub use native_stack::{NativeFloor, current_stack_base, current_stack_limit};
#[cfg(not(target_os = "emscripten"))]
pub use scratch::{ScratchAlloc, scratch};
pub use size_class::SizeClass;
pub use trace::{EphemeronOps, SKIP_BLOCK, TraceMode, Tracer, any_heap, any_heap_in};

/// The process's global allocator: the system allocator, with [`scratch`] scopes.
#[cfg(not(target_os = "emscripten"))]
#[global_allocator]
static ALLOCATOR: ScratchAlloc = ScratchAlloc;

/// Runs work using the system allocator. Linear memory cannot decommit scratch chunks.
#[cfg(target_os = "emscripten")]
#[inline]
pub fn scratch<R>(work: impl FnOnce() -> R) -> R {
    work()
}
