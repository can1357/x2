//! Collection: minor collections of the young generation, and major collections that
//! mark incrementally in slices and finish stop-the-world.
//!
//! **Minor.** Roots are the embedder's precise roots ([`RootSource::report`]), every word of
//! the native stack and callee-saved registers, and remembered old objects or their dirty
//! cards. Other old objects count as live without tracing. Reachable young objects promote;
//! objects reached only in the subsequent finalizer walk stay young.
//!
//! **Major.** A cycle pushes the same precise and conservative roots plus the frozen objects
//! and the finalizer queue, then marks in slices between allocations. The barrier keeps
//! new edges from old objects in remembered owners or cards. Objects become old (`WATCH`)
//! the moment they are marked, so the final phase only has to rescan the roots, marked
//! remembered owners or cards, and marked objects allocated during the cycle before it sweeps
//! everything.
//!
//! Both end with the weak sweep, finalizer discovery and the sweep proper. Collection runs
//! only from the allocation slow path or an explicit [`Heap::collect`] (rule G4).

#[cfg(not(target_os = "emscripten"))]
use core::arch::naked_asm;
use core::ffi::c_void;
use core::hint::cold_path;
use core::mem;
use core::ops::Range;
use core::ptr::{self, NonNull};
use core::slice;
use core::time::Duration;
use std::time::Instant;

use abi::{GcFlags, GcHeader, Value};

use super::log::{Collection, perf_counter_ns};
use super::{Heap, HeapStats, PAUSE_BUCKETS, update_flags};
use crate::arena::{ARENA_SIZE, Census, GtMajorEdge, Mark, MinorEdge, Scope, fresh_leaf};
use crate::native_stack;
use crate::parallel::{self, PARALLEL_EDGE_THRESHOLD, PARALLEL_SPAN_THRESHOLD};
use crate::trace::{EphemeronOps, Tracer};

/// Objects a stress-mode marking slice traces.
const STRESS_SLICE: usize = 16;

/// Stress mode starts a major cycle after this many minor collections.
const STRESS_MINORS_PER_MAJOR: u32 = 8;

/// The smallest marking slice, in objects.
const MIN_SLICE: usize = 1024;

/// A marking slice traces this many objects per object allocated since the previous one.
pub(super) const SLICE_RATE: usize = 4;

/// Soft target for ordinary marking (weak processing and finalization are atomic).
const MARK_TARGET: Duration = Duration::from_millis(4);

/// Mark-stack capacity, in references, a major collection keeps when it ends (8 KiB).
const MARK_STACK_KEPT: usize = 1024;

/// The embedder's roots: implemented by the interpreter's thread state and installed with
/// [`Heap::set_root_source`].
///
/// A minor collection calls `report`, `sweep_weak` and `collection_finished` once each. A
/// major cycle calls `report` at its start and again in its final phase, then `sweep_weak`
/// and `collection_finished` once. None of them may allocate on the heap, collect or run
/// Python code.
pub trait RootSource {
    /// Reports every precise root: the value stack, interpreter globals and any extra
    /// roots (rule G1). Weak references must not be reported.
    fn report(&mut self, roots: &mut Roots<'_>);

    /// Called once marking is complete and before anything is freed, so weak tables (the
    /// interned strings, weak references) can drop entries whose objects [`Liveness`]
    /// reports dead. Dead objects are still intact during the call. A dead object that a
    /// registered finalizer reaches survives one more cycle, but no weak table may keep a
    /// pointer to it.
    fn sweep_weak(&mut self, liveness: &Liveness<'_>);

    /// Called once per collection after finalizer discovery and resurrection, before the
    /// sweep: [`Liveness`] now also counts what registered finalizers keep alive.
    ///
    /// Same restrictions as [`Self::sweep_weak`]. Does nothing by default.
    fn sweep_after_finalizers(&mut self, _liveness: &Liveness<'_>) {}

    /// Called after the sweep with the updated counters, so the embedder can schedule work
    /// for its next safe point (`gc.callbacks`, weak-reference callbacks, finalizers when
    /// `stats.finalizers_pending` is nonzero), typically by setting its poll flag. Does
    /// nothing by default.
    fn collection_finished(&mut self, _stats: &HeapStats) {}
}

/// A value stack as rule F1 describes it: `[start, top)` holds live values, and
/// `[top, high_water)` holds stale slots that the collector overwrites with `None`.
#[derive(Clone, Copy, Debug)]
pub struct ValueStack {
    /// First slot.
    pub start: *mut Value,
    /// One past the last live slot.
    pub top: *mut Value,
    /// One past the highest slot any frame has used.
    pub high_water: *mut Value,
}

/// The sink a [`RootSource`] reports roots to.
pub struct Roots<'a> {
    heap: &'a Heap,
    tracer: &'a mut Tracer,
    kind: CollectionKind,
    /// Set for the verifier's call ([`Heap::verify`]).
    verify: bool,
    /// Set for the verifier's second report, which looks for where a root that is no live
    /// object came from ([`Heap::bad_root_source`]).
    search: Option<&'a mut RootSearch>,
    /// A minor that keeps fresh large leaf objects young: an ordinary root pins the one it
    /// reaches directly ([`Tracer::pin`]).
    aging: bool,
    /// Inside [`Self::stable_values`].
    stable: bool,
}

/// What the verifier's second report looks for: a root that is no live object
/// ([`VerifyError::BadRoot`](crate::VerifyError::BadRoot)), the word that held it and the
/// source's label for it ([`Roots::label`]).
pub(super) struct RootSearch {
    /// The bad root's address.
    target: usize,
    /// The address of the word that held it (0 when it was reported alone, as a value or an
    /// object); `None` until it is reported.
    found: Option<usize>,
    /// The source's description of where it came from.
    label: Option<String>,
}

impl RootSearch {
    /// A search for the root `target`.
    pub(super) const fn new(target: usize) -> Self {
        Self {
            target,
            found: None,
            label: None,
        }
    }

    /// Notes the first word of `values` that holds the target.
    fn find(&mut self, values: &[Value]) {
        if self.found.is_none()
            && let Some(value) = values
                .iter()
                .find(|value| value.is_heap() && value.addr() == self.target)
        {
            self.found = Some(ptr::from_ref(value).addr());
        }
    }

    /// The suffix of the verifier's message: where the target was reported from.
    pub(super) fn describe(&self) -> String {
        match (self.found, &self.label) {
            (None, _) => " (a second report did not find it)".to_owned(),
            (Some(0), Some(label)) => format!(" (reported by {label})"),
            (Some(0), None) => " (reported alone, by an unlabelled source)".to_owned(),
            (Some(word), Some(label)) => format!(" (word {word:#x}: {label})"),
            (Some(word), None) => format!(" (word {word:#x}, by an unlabelled source)"),
        }
    }
}

impl<'a> Roots<'a> {
    /// A sink pushing every root reported for `heap` onto `tracer` for a collection of `kind`.
    pub(super) const fn new(heap: &'a Heap, tracer: &'a mut Tracer, kind: CollectionKind) -> Self {
        Self {
            heap,
            tracer,
            kind,
            verify: false,
            search: None,
            aging: matches!(kind, CollectionKind::Minor) && heap.ages_young(),
            stable: false,
        }
    }

    /// The sink of the verifier's root report: asks as a major and marks nothing.
    pub(super) const fn for_verifier(heap: &'a Heap, tracer: &'a mut Tracer) -> Self {
        Self {
            heap,
            tracer,
            kind: CollectionKind::Major,
            verify: true,
            search: None,
            aging: false,
            stable: false,
        }
    }

    /// The sink of the verifier's second report, which looks for where the root `search`
    /// names came from: as [`Self::for_verifier`].
    pub(super) const fn for_search(
        heap: &'a Heap,
        tracer: &'a mut Tracer,
        search: &'a mut RootSearch,
    ) -> Self {
        Self {
            heap,
            tracer,
            kind: CollectionKind::Major,
            verify: true,
            search: Some(search),
            aging: false,
            stable: false,
        }
    }

    /// Names the source of a root that is no live object, for the verifier's message: when
    /// this report is the verifier's search for one ([`Heap::verify`] found it) and the
    /// source reported it since its previous call, `describe` is called once with the address
    /// of the word that held it (0 when it was reported alone, through [`Self::value`] or
    /// [`Self::object`]). A source calls this after each part of its report; otherwise it
    /// costs one test.
    #[inline]
    pub fn label(&mut self, describe: impl FnOnce(usize) -> String) {
        if let Some(search) = self.search.as_deref_mut()
            && let Some(word) = search.found
            && search.label.is_none()
        {
            search.label = Some(describe(word));
        }
    }

    /// Whether this report is the verifier's ([`Heap::verify`]) rather than a collection's: a
    /// source then reports every root it may report and changes no state of its own.
    #[must_use]
    pub const fn is_verify(&self) -> bool {
        self.verify
    }

    /// Whether `value` survives this collection as marking stands now: an immediate, a value
    /// outside the heap, a marked object, or in a minor an old one.
    #[must_use]
    #[inline]
    pub fn is_live(&self, value: Value) -> bool {
        let scope = match self.kind {
            CollectionKind::Minor => Scope::Young,
            CollectionKind::Major => Scope::Full,
        };
        !value.is_heap() || self.heap.survives(value.addr(), scope)
    }

    /// Reports every object that an aligned word in `range` points into, read as a raw address
    /// and as a NaN-boxed value: the conservative native-stack test, for the native stack of a
    /// thread parked away from the interpreter (docs/design/threads.md §6.1). Words stored
    /// inside the `Heap` itself are skipped, as in the collecting thread's scan.
    ///
    /// # Safety
    /// `range` lies in mapped, readable memory that nothing writes during the collection.
    pub unsafe fn conservative(&mut self, range: Range<usize>) {
        let word = size_of::<usize>();
        let own = (&raw const *self.heap).addr();
        let skip = own..own + size_of::<Heap>();
        let start = range.start.next_multiple_of(word);
        let end = range.end & !(word - 1);
        for addr in (start..end).step_by(word) {
            if skip.contains(&addr) {
                continue;
            }
            // SAFETY: `addr` is an aligned word of `range` (caller contract). The read is
            // volatile, as the native scan reads stacks whatever Rust types live there.
            let bits = unsafe { ptr::read_volatile(ptr::with_exposed_provenance::<usize>(addr)) };
            for object in self.heap.candidates(bits).into_iter().flatten() {
                self.tracer.object(object.as_ptr());
            }
        }
    }

    /// Whether the collection asking for roots is minor or major (the verifier asks as a
    /// major), so a source may skip roots that only keep old objects alive in a minor.
    #[must_use]
    pub const fn kind(&self) -> CollectionKind {
        self.kind
    }

    /// Marks every heap value in `[start, top)` of `stack`, then overwrites
    /// `[top, high_water)` with `None` so stale slots can never dangle (rule F1).
    ///
    /// # Safety
    /// `start <= top <= high_water` point into one live, aligned array of `Value`s that is
    /// valid for reads and writes and not otherwise borrowed, and `[start, top)` holds valid
    /// values whose heap pointers are live objects.
    pub unsafe fn value_stack(&mut self, stack: ValueStack) {
        // SAFETY: guaranteed by the caller.
        let (live, dead) = unsafe {
            let live_len = stack.top.offset_from_unsigned(stack.start);
            let dead_len = stack.high_water.offset_from_unsigned(stack.top);
            (
                slice::from_raw_parts(stack.start, live_len),
                slice::from_raw_parts_mut(stack.top, dead_len),
            )
        };
        self.stable_values(live);
        dead.fill(Value::NONE);
    }

    /// Reports root values that the source reports again at every collection for as long as
    /// it holds them, such as an interpreter's value stack. An aging object that only
    /// such roots (and old objects that stay remembered) reach may stay young past one
    /// minor collection, and then dies young when they drop it. Every other root promotes
    /// what it reaches directly, so a source may stop reporting what it reported once in a
    /// minor (constants compiled into code, cached names): it is old afterwards.
    pub fn stable_values(&mut self, values: &[Value]) {
        let stable = mem::replace(&mut self.stable, true);
        self.values(values);
        self.stable = stable;
    }

    /// Reports one root value.
    #[inline]
    pub fn value(&mut self, value: Value) {
        if value.is_heap() {
            self.object(value.as_ptr::<GcHeader>());
        }
    }

    /// Reports root values held outside the value stack.
    pub fn values(&mut self, values: &[Value]) {
        if let Some(search) = self.search.as_deref_mut() {
            search.find(values);
        } else if self.kind == CollectionKind::Major {
            // Neither a per-value age test nor verifier search bookkeeping is
            // needed on a full mark / ordinary verification report.
            self.tracer.values(values);
            return;
        }
        for &value in values {
            self.value(value);
        }
    }

    /// Reports a root object pointer; null is ignored.
    ///
    /// A minor collection drops old roots here: it treats every old object as live without
    /// marking it, so pushing one only costs a lookup. Outside a major cycle (minors never
    /// run inside one) the header's `OLD` flag is exactly the side bitmaps' age. An arena
    /// object's age comes from its arena descriptor (no young object at all) or the compact
    /// age bitmap rather than its header: the runtime's roots (types, names, singletons) are
    /// mostly old and scattered, so their headers would each cost a cache miss.
    #[inline]
    pub fn object<T>(&mut self, object: *mut T) {
        let Some(header) = NonNull::new(object.cast::<GcHeader>()) else {
            return;
        };
        if let Some(search) = self.search.as_deref_mut() {
            cold_path();
            if search.found.is_none() && header.addr().get() == search.target {
                search.found = Some(0);
            }
        }
        if self.kind == CollectionKind::Minor
            && self
                .heap
                .arenas
                .is_old_outside_major(header.addr().get())
                .unwrap_or_else(|| {
                    // SAFETY: a reported root is the start of a heap object (the contract of
                    // every reporting function), so its header is initialised and readable.
                    unsafe { header.as_ref() }.flags().contains(GcFlags::OLD)
                })
        {
            return;
        }
        if self.aging && !self.stable {
            let addr = header.addr().get();
            let in_arena = self.heap.arenas.span().contains(&addr);
            let pin = if in_arena {
                // SAFETY: this root is an allocated object start.
                self.heap.ages_arena_leaves() && fresh_leaf(unsafe { header.as_ref() }.flags())
            } else {
                self.heap.large.span().contains(&addr)
            };
            if pin {
                self.tracer.pin(header);
            }
        }
        self.tracer.object(header.as_ptr());
    }
}

/// Which generation a collection frees; see [`Liveness::kind`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CollectionKind {
    /// A minor collection: only young objects, including those kept for finalizers, can die.
    Minor,
    /// A major collection: any unreachable object dies.
    Major,
}

/// Which objects survive the collection in progress; handed to [`RootSource::sweep_weak`].
pub struct Liveness<'a> {
    heap: &'a Heap,
    scope: Scope,
}

impl Liveness<'_> {
    /// Whether this is a minor or a major collection. An old object is always live in a minor.
    pub const fn kind(&self) -> CollectionKind {
        match self.scope {
            Scope::Young => CollectionKind::Minor,
            Scope::Full => CollectionKind::Major,
        }
    }

    /// Whether `value` survives: immediates always do, heap values when marked (or old, in
    /// a minor collection).
    #[inline]
    pub fn is_live(&self, value: Value) -> bool {
        !value.is_heap() || self.heap.survives(value.addr(), self.scope)
    }

    /// Whether `value` is a young heap object, which only a collection that has promoted it
    /// stops reporting young (a rescued object stays young past a minor collection).
    #[inline]
    pub fn is_young(&self, value: Value) -> bool {
        value.is_heap() && self.heap.is_young(value.addr())
    }

    /// Whether the object starting at `object` survives. Objects outside the heap always do.
    #[inline]
    pub fn is_object_live(&self, object: NonNull<GcHeader>) -> bool {
        self.heap.survives(object.addr().get(), self.scope)
    }

    /// [`Self::is_young`] for the object starting at `object`. A weak table whose minor
    /// sweep visits only young referents must retain the entry until this returns false
    /// or the object dies: ordinary aging and finalizer rescue can keep a survivor young.
    #[inline]
    pub fn is_object_young(&self, object: NonNull<GcHeader>) -> bool {
        self.heap.is_young(object.addr().get())
    }
}

/// The part of the nursery budget (one in this many) that must be in use for a turn's end
/// to collect.
const TURN_FLOOR_DIVISOR: usize = 8;
/// Turns in a row under an eighth of the nursery budget that end burst mode
/// ([`Heap::note_turn`]).
const TURN_BURST_TURNS: u8 = 4;
/// The most bytes the last major may have left for a cycle that starts at a turn's end to
/// run in that one pause.
const TURN_MAJOR_BYTES: usize = 64 << 20;

/// Collection requested at an explicit mutator safepoint.
#[repr(u8)]
#[derive(Clone, Copy)]
enum ExplicitCollection {
    Full,
    Young,
    Finish,
    Snapshot,
    Turn,
    TurnMajor,
}

/// The snapshot entry shim takes this instead of a bare heap pointer, keeping the result
/// and all snapshot bookkeeping off ordinary heaps and collection paths.
struct SnapshotCollection<'a> {
    heap: &'a mut Heap,
    roots: Vec<NonNull<GcHeader>>,
}

impl Heap {
    /// Runs a full stop-the-world collection now: an explicit safepoint (rule G4). A major
    /// cycle in progress is abandoned first ([`Self::abandon_major`]).
    ///
    /// # Panics
    /// If called from inside a collection (a root source, weak hook or release function), or
    /// if a reachable object has a kind that was never registered.
    pub fn collect(&mut self) {
        self.collect_explicit(ExplicitCollection::Full);
    }

    /// Collects the full heap and returns the roots it started marking from (possibly
    /// repeated), plus any finalizers queued by the sweep. Includes conservative roots
    /// from the collection's actual mutator register spill and stack range. Embedders
    /// must also report roots their own weak sweep newly acquired. As with trace edges,
    /// reported pointers may be outside the heap; resolve them against allocated nodes.
    /// Allocated addresses are valid only until the next managed allocation or collection.
    pub fn collect_snapshot_roots(&mut self) -> Vec<NonNull<GcHeader>> {
        let mut request = SnapshotCollection {
            heap: self,
            roots: Vec::new(),
        };
        // SAFETY: the Snapshot entry receives this live, exclusive request, not a bare heap.
        unsafe {
            Self::collect_entry(ptr::from_mut(&mut request).cast(), ExplicitCollection::Snapshot);
        }
        request.roots
    }

    fn collect_full(&mut self, record_roots: impl FnOnce(&[NonNull<GcHeader>])) {
        let started = self.enter();
        if self.marking {
            self.abandon_major();
            // Only automatic cycles are ever in progress here, and this one freed nothing.
            self.major_backoff =
                (self.major_backoff + 1).min(super::pacing::MAJOR_BACKOFF_LIMIT);
        }
        self.start_major();
        record_roots(self.tracer.pending());
        self.finish_major(None);
        self.leave(started);
    }

    /// Drops a major cycle in progress without collecting: its marks and gray stack. The
    /// full collection that follows marks from today's roots, so it keeps a subset of what
    /// finishing the cycle would have kept, without first tracing everything that was live
    /// when the cycle started (a program that drops a large structure and exits).
    ///
    /// Allocation does not mark, so the cycle's state is its marks, its gray stack and the
    /// young objects it marked, which marking flagged old (and watched, or remembered since
    /// a store into them). Those become young again: their flags are cleared and they leave
    /// the remembered set, which only holds old owners outside a cycle.
    fn abandon_major(&mut self) {
        for object in self.arenas.marked_young().chain(self.large.marked_young()) {
            // SAFETY: a marked object is allocated; its flags are the collector's.
            unsafe {
                update_flags(object, |flags| {
                    flags
                        .without(GcFlags::OLD)
                        .without(GcFlags::WATCH)
                        .without(GcFlags::REMEMBERED)
                });
            }
        }
        let remembered = self.remembered.get_mut();
        remembered.retain(|owner| {
            // SAFETY: remembered owners are allocated objects.
            unsafe { owner.as_ref() }
                .flags()
                .contains(GcFlags::REMEMBERED)
        });
        self.marking = false;
        self.tracer.clear();
        self.span_queue.clear();
        self.medium_work.clear();
        self.arenas.clear_marks();
        self.large.clear_marks();
    }

    /// [`Self::collect`] for an explicit `gc.collect()` from Python: the conservative scan
    /// of the native stack covers only `floor..stack base`, so stale copies of dead
    /// temporaries in the frames between the current stack pointer and `floor` (the
    /// interpreter's slow path, call dispatch and the native `gc.collect` itself) keep
    /// nothing alive. Callee-saved registers are still scanned.
    ///
    /// Sound only if no frame below `floor` holds the sole reference to a heap object the
    /// program still uses: every such object must also be reachable from a precise root or
    /// from a frame at or above `floor`. A `floor` that does not lie on the current thread's
    /// stack above the collector's own frame is ignored: the whole stack is scanned.
    ///
    /// Returns the number CPython's `gc.collect()` reports: the freed objects that were on
    /// a reference cycle among the garbage or reachable only from one (the cyclic-garbage
    /// census, `heap/cycles.rs`); a program without reference cycles gets 0.
    ///
    /// # Panics
    /// As [`Self::collect`].
    pub fn collect_with_native_floor(&mut self, floor: *const u8) -> usize {
        self.cyclic_census = Some(0);
        self.collect_from_stack_address(floor.addr());
        // The arena sweep already drained its cache; return reusable large mappings too.
        self.large.release_cache();
        self.note_committed();
        self.cyclic_census.take().unwrap_or(0)
    }

    /// Runs an ordinary full collection with a restricted current-thread native-stack scan.
    ///
    /// Only the scan boundary changes. This does not request the cyclic-garbage census or
    /// flush the large-object cache as an explicit `gc.collect()` does.
    ///
    /// # Safety
    /// As for [`Self::collect_with_native_floor`]: pass the address of a live [`crate::NativeFloor`],
    /// or null for the full scan. Every heap object still needed below the floor must also
    /// be reachable from a precise root or the part of the native stack at or above the floor.
    ///
    /// # Panics
    /// As [`Self::collect`].
    pub unsafe fn collect_at_native_floor(&mut self, floor: *const u8) {
        self.collect_from_stack_address(floor.addr());
    }

    fn collect_from_stack_address(&mut self, floor: usize) {
        self.native_floor = Some(floor);
        self.collect();
        self.native_floor = None;
    }

    /// [`Self::collect_young`] scanning the native stack only from `floor` up, as
    /// [`Self::collect_with_native_floor`] does for a full collection: words below `floor`
    /// (frames of calls that returned, and the collector's own) are not roots.
    ///
    /// # Panics
    /// As [`Self::collect`].
    pub fn collect_young_with_native_floor(&mut self, floor: *const u8) {
        self.native_floor = Some(floor.addr());
        self.collect_young();
        self.native_floor = None;
    }

    /// Records `base` as the native stack base of the calling thread, which runs the
    /// interpreter from now on (a GIL hand-off): the collector's own native scan then reads up
    /// to it without asking the system (docs/design/threads.md §3.4).
    pub fn set_stack_base(&mut self, base: usize) {
        self.stack_base.set(base);
    }

    /// Sets whether [`Self::collect_with_native_floor`] keeps the cyclic garbage its census
    /// counts instead of freeing it (`gc.DEBUG_SAVEALL`): those objects, and what they refer
    /// to, stay alive (rooted by the heap) until [`Self::take_saved_garbage`] hands them over.
    /// Other collections ignore the setting.
    pub const fn set_save_cyclic_garbage(&mut self, save: bool) {
        self.save_garbage = save;
    }

    /// Whether explicit collections keep the cyclic garbage they count
    /// ([`Self::set_save_cyclic_garbage`]; `gc.DEBUG_SAVEALL`).
    pub const fn saves_cyclic_garbage(&self) -> bool {
        self.save_garbage
    }

    /// Takes the objects explicit collections saved since the last call (see
    /// [`Self::set_save_cyclic_garbage`]); from then on they are the caller's to keep alive.
    pub fn take_saved_garbage(&mut self) -> Vec<NonNull<GcHeader>> {
        mem::take(&mut self.saved)
    }

    /// Collects the young generation now (`gc.collect(0)`): a minor collection, or, while a
    /// major cycle is in progress, that cycle's completion.
    ///
    /// # Panics
    /// As [`Self::collect`].
    pub fn collect_young(&mut self) {
        self.collect_explicit(ExplicitCollection::Young);
    }

    /// Notes the end of an event-loop turn and returns whether [`Self::collect_at_turn`]
    /// may collect. For an event loop to call at every turn: a heap outside burst mode
    /// whose turn was small only counts the turn's bytes.
    ///
    /// The turn rules ([`Self::collect_at_turn`], [`Self::major_limit`]) hold in burst
    /// mode alone. A turn after the first collection that allocated at least an eighth of
    /// the nursery budget enters it: such a turn's end is a point where much of the nursery just died.
    /// [`TURN_BURST_TURNS`] smaller turns in a row leave it; where every turn is small a
    /// turn's end is always near and tells the heap nothing, and it collects by its
    /// budget and limits alone, as a heap without an event loop.
    #[inline]
    pub fn note_turn(&mut self) -> bool {
        // `bytes_allocated` counts grants whole and falls when a collection or a revocation
        // refunds their unused parts: the difference is the turn's bytes plus the change of
        // the unused parts, which falls below zero for a turn that allocated less than was
        // refunded in it. Such a turn counts as empty.
        let allocated = self.stats.bytes_allocated;
        self.turn_bytes = allocated.saturating_sub(self.turn_start);
        self.turn_start = allocated;
        if !self.burst && self.turn_bytes < (self.nursery.bytes / TURN_FLOOR_DIVISOR) as u64 {
            return false;
        }
        self.note_burst_turn()
    }

    /// [`Self::note_turn`] for a burst turn or a heap in burst mode.
    #[cold]
    fn note_burst_turn(&mut self) -> bool {
        // `turn_bytes` counts grants whole: a refill that took a fresh arena looks like a
        // quarter of a mebibyte allocated. Less the grants still unused it is a lower bound.
        let turn = self.turn_bytes.saturating_sub(self.unused().1);
        if self.stats.collections == 0 {
            // Start-up runs before the first collection in a nursery of its own size
            // ([`Self::set_startup_nursery`]); its turns are no bursts of the program.
            return false;
        }
        if turn >= (self.nursery.bytes / TURN_FLOOR_DIVISOR) as u64 {
            self.burst = true;
            self.small_turns = 0;
        } else if !self.burst {
            return false;
        } else {
            self.small_turns += 1;
            if self.small_turns == TURN_BURST_TURNS {
                self.leave_burst_mode();
                return false;
            }
        }
        self.turns = self.turns.wrapping_add(1);
        self.turn_forced
            || self.stats.bytes_allocated.saturating_add(self.turn_bytes) > self.bytes_limit
    }

    /// Ends burst mode: the turn rules stop and what they left pending is dropped.
    fn leave_burst_mode(&mut self) {
        self.burst = false;
        self.small_turns = 0;
        self.turn_forced = false;
        self.turn_kept = false;
        self.turn_major = false;
        self.turns_before_major = self.turns;
        self.turns_at_major = self.turns;
        self.nursery.leave_bursts();
        self.refresh_limits();
    }

    /// Whether old growth is past the limit that holds at a turn's end, for a heap in
    /// burst mode whose turns end ([`Self::major_limit`]).
    fn due_at_turn(&mut self) -> bool {
        if self.config.stress || !self.burst || self.turns == self.turns_before_major {
            return false;
        }
        self.at_turn = true;
        let due = self.major_due();
        self.at_turn = false;
        due
    }

    /// Collects at the end of an event-loop turn ([`Self::note_turn`]): the program's job
    /// queue is empty and it is about to run the next task or wait for one. What the turn
    /// allocated is then mostly dead (a burst of pending promises has settled), so a minor
    /// collection here marks only roots, and the next turn starts with an empty nursery
    /// instead of running out of budget in the middle of its burst, when everything the
    /// burst holds is live and would be promoted for nothing.
    ///
    /// The minor runs when the next turn would not fit: the bytes allocated since the last
    /// collection plus those of the turn that just ended pass the nursery budget, and at
    /// least an eighth of the budget is in use. A program of small turns thus collects
    /// within one turn of where the budget alone would have it, and a burst as large as
    /// the budget at its own end. The minor is an automatic one in every respect: a sample
    /// for the budget when the allocation path's would be, and it may start a major cycle.
    /// A cycle that a minor inside the turn left for its end runs first
    /// ([`Self::major_limit`]). Returns whether anything was collected.
    ///
    /// `floor` as for [`Self::collect_young_with_native_floor`].
    ///
    /// # Panics
    /// As [`Self::collect`].
    pub fn collect_at_turn(&mut self, floor: *const u8) -> bool {
        self.turn_forced = false;
        if !self.automatic || self.marking || self.config.stress || self.observer.is_some() {
            cold_path();
            return false;
        }
        let turn = self.turn_bytes as usize;
        let before = self.nursery.bytes;
        self.nursery.turn_ended(turn, mem::take(&mut self.turn_kept));
        if self.nursery.bytes != before {
            self.refresh_limits();
        }
        let operation = if mem::take(&mut self.turn_major) && self.due_at_turn() {
            ExplicitCollection::TurnMajor
        } else {
            let allocated =
                (self.bytes_since_collection() as u64).saturating_sub(self.reclaimed.0) as usize;
            let budget = self.nursery.bytes;
            if allocated < budget / TURN_FLOOR_DIVISOR || allocated.saturating_add(turn) <= budget {
                return false;
            }
            ExplicitCollection::Turn
        };
        self.native_floor = Some(floor.addr());
        self.collect_explicit(operation);
        self.native_floor = None;
        true
    }

    fn collect_turn(&mut self) {
        let started = self.enter();
        // The allocation the budget is asked to hold next: another turn like this one.
        self.minor(Some(self.turn_bytes as usize));
        if self.due_at_turn() || self.major_due() {
            self.turn_major_cycle();
        }
        self.leave(started);
    }

    /// The major cycle of a turn's end. What the turn allocated is dead here, so the cycle
    /// marks the live heap alone; one that starts inside a later turn also marks the burst
    /// that turn holds and keeps what the turn allocates while it marks. A heap whose last
    /// major left at most [`TURN_MAJOR_BYTES`] is collected in this pause; a larger one
    /// gets the incremental cycle.
    fn turn_major_cycle(&mut self) {
        self.start_major();
        if self.size_after_major <= TURN_MAJOR_BYTES {
            // An automatic cycle: it trains the nursery ceiling and the growth like one
            // that the allocation path finishes.
            self.at_turn = true;
            self.finish_major(None);
            self.at_turn = false;
        }
    }

    fn collect_turn_major(&mut self) {
        let started = self.enter();
        self.turn_major_cycle();
        self.leave(started);
    }

    fn collect_minor_or_finish(&mut self) {
        let started = self.enter();
        if self.marking {
            self.finish_major(None);
        } else {
            self.minor(None);
        }
        self.leave(started);
    }

    /// The automatic collection step the allocation slow path runs when a trigger is due
    /// (before allocating `pending` bytes): a marking slice (finishing the cycle once marking
    /// is done) while a major cycle is in progress, otherwise a minor collection, which may
    /// start a major cycle.
    #[inline(never)]
    pub(super) fn collection_step(&mut self, pending: usize) {
        let started = self.enter();
        if self.marking {
            let budget = if self.config.stress {
                STRESS_SLICE
            } else {
                self.slice_budget(pending)
            };
            self.stats.mark_slices += 1;
            if self.mark_slice(budget) {
                self.finish_major((!self.config.stress).then_some(pending));
            }
            if self.marking {
                self.bytes_at_slice = self.stats.bytes_allocated;
                self.objects_at_slice = self.stats.objects_allocated;
                self.reclaimed = (0, 0);
                self.external_at_slice = self.external_since_collection;
                self.verify_point("after a marking slice");
            }
        } else {
            let census = self.minor(Some(pending));
            let kept = census.promoted_bytes + census.retained_bytes;
            if self.burst && kept != 0 && kept >= census.freed_bytes {
                // The budget ran out inside a turn's burst: the turn's end sizes it.
                self.turn_kept = true;
                self.turn_forced = true;
            }
            if !self.major_due() {
                // Past the ordinary limit inside a turn: the cycle waits for the turn's end.
                if self.due_at_turn() {
                    self.turn_major = true;
                    self.turn_forced = true;
                }
            } else {
                self.start_major();
                // An allocation of a nursery or more would finish the cycle at the next step
                // anyway ([`Self::slice_budget`]); finishing it now frees the garbage it
                // finds before that allocation adds to the peak.
                if !self.config.stress && pending >= self.nursery.bytes {
                    self.stats.mark_slices += 1;
                    let budget = self.slice_budget(pending);
                    if self.mark_slice(budget) {
                        self.finish_major(Some(pending));
                    }
                }
            }
        }
        self.leave(started);
    }

    /// The objects the next marking slice traces: [`SLICE_RATE`] per object allocated since
    /// the previous slice, and at least the share of the live objects that the bytes
    /// allocated since then (with the `pending` allocation that triggered the slice) are of
    /// the nursery budget, so marking also keeps pace with allocation measured in bytes.
    ///
    /// A program whose allocation is mostly large buffers (a growing list) allocates few
    /// objects per byte; paced by objects alone, its marking would crawl at [`MIN_SLICE`]
    /// per slice, and every buffer it replaced during the long cycle would survive it as
    /// floating garbage. Paced by bytes, a cycle finishes within about one budget of
    /// allocation, and a single allocation of a budget or more finishes it at once.
    fn slice_budget(&self, pending: usize) -> usize {
        let objects =
            (self.stats.objects_allocated - self.objects_at_slice - self.reclaimed.1) as usize;
        let bytes = (self.stats.bytes_allocated - self.bytes_at_slice - self.reclaimed.0)
            .saturating_add(self.external_since_slice())
            .saturating_add(pending as u64);
        let budget = self.nursery.bytes.max(1) as u128;
        let by_bytes = (self.stats.live_objects as u128 * u128::from(bytes)).div_ceil(budget);
        let by_bytes = usize::try_from(by_bytes).unwrap_or(usize::MAX);
        objects
            .saturating_mul(SLICE_RATE)
            .max(by_bytes)
            .max(MIN_SLICE)
    }

    /// Finishes a major cycle in progress, as its own pause.
    pub(super) fn finish_cycle(&mut self) {
        self.collect_explicit(ExplicitCollection::Finish);
    }

    fn finish_cycle_inner(&mut self) {
        let started = self.enter();
        self.finish_major(None);
        self.leave(started);
    }

    #[inline(always)]
    fn collect_explicit(&mut self, operation: ExplicitCollection) {
        // SAFETY: `self` is a live, exclusively borrowed heap for the whole call.
        unsafe { Self::collect_entry(ptr::from_mut(self).cast(), operation) };
    }

    /// Spills the caller's registers before Rust can move any grant pointers through them.
    #[unsafe(naked)]
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    unsafe extern "C-unwind" fn collect_entry(_heap: *mut c_void, _op: ExplicitCollection) {
        // SAFETY: rdi and rsi are forwarded; rdx points to the contiguous mutator spill.
        // Keep the SysV call aligned and describe the frame to the unwinder.
        naked_asm!(
            ".cfi_startproc",
            "push rbp",
            ".cfi_adjust_cfa_offset 8",
            "push rbx",
            ".cfi_adjust_cfa_offset 8",
            "push r12",
            ".cfi_adjust_cfa_offset 8",
            "push r13",
            ".cfi_adjust_cfa_offset 8",
            "push r14",
            ".cfi_adjust_cfa_offset 8",
            "push r15",
            ".cfi_adjust_cfa_offset 8",
            "push 0",
            ".cfi_adjust_cfa_offset 8",
            "lea rdx, [rsp + 8]",
            "call {collect}",
            "add rsp, 56",
            ".cfi_adjust_cfa_offset -56",
            "ret",
            ".cfi_endproc",
            collect = sym Self::collect_at_entry,
        )
    }

    #[unsafe(naked)]
    #[cfg(all(target_arch = "aarch64", not(windows)))]
    unsafe extern "C-unwind" fn collect_entry(_heap: *mut c_void, _op: ExplicitCollection) {
        // SAFETY: x0 and x1 are forwarded; x2 points to the contiguous mutator spill.
        // SP stays aligned and x30 is saved for the return address and the unwinder.
        naked_asm!(
            ".cfi_startproc",
            "sub sp, sp, #160",
            ".cfi_def_cfa_offset 160",
            "stp x19, x20, [sp]",
            "stp x21, x22, [sp, #16]",
            "stp x23, x24, [sp, #32]",
            "stp x25, x26, [sp, #48]",
            "stp x27, x28, [sp, #64]",
            "stp x29, x30, [sp, #80]",
            ".cfi_offset 30, -72",
            "stp d8, d9, [sp, #96]",
            "stp d10, d11, [sp, #112]",
            "stp d12, d13, [sp, #128]",
            "stp d14, d15, [sp, #144]",
            "mov x2, sp",
            "bl {collect}",
            "ldr x30, [sp, #88]",
            ".cfi_restore 30",
            "add sp, sp, #160",
            ".cfi_def_cfa_offset 0",
            "ret",
            ".cfi_endproc",
            collect = sym Self::collect_at_entry,
        )
    }

    #[unsafe(naked)]
    #[cfg(all(target_arch = "x86_64", windows))]
    unsafe extern "C-unwind" fn collect_entry(_heap: *mut c_void, _op: ExplicitCollection) {
        // SAFETY: rcx and rdx are forwarded; r8 points to the contiguous mutator spill. The
        // frame is the callee's 32-byte home area, the 28-word spill of every Win64
        // callee-saved register, and 8 bytes of padding that align the call. Only r8 is
        // modified; the Rust callee preserves the saved registers. SEH codes describe the
        // single stack allocation for the unwinder.
        naked_asm!(
            ".seh_proc {this}",
            "sub rsp, 264",
            ".seh_stackalloc 264",
            ".seh_endprologue",
            "mov [rsp + 32], rbx",
            "mov [rsp + 40], rbp",
            "mov [rsp + 48], rdi",
            "mov [rsp + 56], rsi",
            "mov [rsp + 64], r12",
            "mov [rsp + 72], r13",
            "mov [rsp + 80], r14",
            "mov [rsp + 88], r15",
            "movaps [rsp + 96], xmm6",
            "movaps [rsp + 112], xmm7",
            "movaps [rsp + 128], xmm8",
            "movaps [rsp + 144], xmm9",
            "movaps [rsp + 160], xmm10",
            "movaps [rsp + 176], xmm11",
            "movaps [rsp + 192], xmm12",
            "movaps [rsp + 208], xmm13",
            "movaps [rsp + 224], xmm14",
            "movaps [rsp + 240], xmm15",
            "lea r8, [rsp + 32]",
            "call {collect}",
            "add rsp, 264",
            "ret",
            ".seh_endproc",
            this = sym Self::collect_entry,
            collect = sym Self::collect_at_entry,
        )
    }

    #[unsafe(naked)]
    #[cfg(all(target_arch = "aarch64", windows))]
    unsafe extern "C-unwind" fn collect_entry(_heap: *mut c_void, _op: ExplicitCollection) {
        // SAFETY: as the AAPCS64 shim above (the Windows ARM64 callee-saved set is the same;
        // x18 holds the TEB, not values), with SEH codes instead of CFI. Each prologue and
        // epilogue instruction has exactly one unwind code, so the frame record pair is
        // stored there and the other registers in the body.
        naked_asm!(
            ".seh_proc {this}",
            "sub sp, sp, #160",
            ".seh_stackalloc 160",
            "stp x29, x30, [sp, #80]",
            ".seh_save_fplr 80",
            ".seh_endprologue",
            "stp x19, x20, [sp]",
            "stp x21, x22, [sp, #16]",
            "stp x23, x24, [sp, #32]",
            "stp x25, x26, [sp, #48]",
            "stp x27, x28, [sp, #64]",
            "stp d8, d9, [sp, #96]",
            "stp d10, d11, [sp, #112]",
            "stp d12, d13, [sp, #128]",
            "stp d14, d15, [sp, #144]",
            "mov x2, sp",
            "bl {collect}",
            ".seh_startepilogue",
            "ldp x29, x30, [sp, #80]",
            ".seh_save_fplr 80",
            "add sp, sp, #160",
            ".seh_stackalloc 160",
            ".seh_endepilogue",
            "ret",
            ".seh_endproc",
            this = sym Self::collect_entry,
            collect = sym Self::collect_at_entry,
        )
    }

    #[cfg(target_os = "emscripten")]
    #[inline(never)]
    unsafe extern "C-unwind" fn collect_entry(heap: *mut c_void, operation: ExplicitCollection) {
        let floor = crate::NativeFloor::capture();
        // SAFETY: the caller owns the heap; the C stack anchor lives through the collection.
        unsafe { Self::collect_at_entry(heap, operation, floor.address().cast()) };
    }

    unsafe extern "C-unwind" fn collect_at_entry(
        heap: *mut c_void,
        operation: ExplicitCollection,
        registers: *const usize,
    ) {
        let (heap, snapshot) = if matches!(operation, ExplicitCollection::Snapshot) {
            // SAFETY: `collect_snapshot_roots` supplies a live, unaliased request.
            let request = unsafe { &mut *heap.cast::<SnapshotCollection<'_>>() };
            (&mut *request.heap, Some(&mut request.roots))
        } else {
            // SAFETY: for every other operation the shim forwards `collect_explicit`'s heap.
            (unsafe { &mut *heap.cast::<Self>() }, None)
        };
        assert!(!heap.collecting, "collection started during a collection");
        let saved = heap.entry_roots;
        if saved.is_none() {
            heap.entry_roots = Some(super::EntryRoots {
                floor: registers.addr(),
                ty: ptr::null_mut(),
            });
        }
        match operation {
            ExplicitCollection::Full => heap.collect_full(|_| {}),
            ExplicitCollection::Young => heap.collect_minor_or_finish(),
            ExplicitCollection::Turn => heap.collect_turn(),
            ExplicitCollection::TurnMajor => heap.collect_turn_major(),
            ExplicitCollection::Finish => heap.finish_cycle_inner(),
            ExplicitCollection::Snapshot => {
                let roots = snapshot.expect("snapshot request");
                heap.collect_full(|reported| roots.extend_from_slice(reported));
                // Finalizer discovery keeps newly queued objects alive for another cycle.
                roots.extend(heap.finalizers.queued());
            }
        }
        heap.entry_roots = saved;
    }

    /// Opens a collection pause.
    fn enter(&mut self) -> Instant {
        assert!(!self.collecting, "collection started during a collection");
        self.collecting = true;
        let started = Instant::now();
        self.release_cursor_slots();
        started
    }

    /// Closes a collection pause: records its duration and recomputes the triggers.
    fn leave(&mut self, started: Instant) {
        let pause = started.elapsed();
        let stats = &mut self.stats;
        stats.last_pause = pause;
        stats.max_pause = stats.max_pause.max(pause);
        stats.total_pause += pause;
        stats.pause_histogram[pause_bucket(pause)] += 1;
        self.refresh_limits();
        self.collecting = false;
    }

    /// Whether the minor that just finished should start a major cycle.
    const fn major_due(&mut self) -> bool {
        if self.config.stress {
            self.stress_minors += 1;
            if self.stress_minors >= STRESS_MINORS_PER_MAJOR {
                self.stress_minors = 0;
                return true;
            }
            return false;
        }
        let external = self.stats.external_bytes;
        self.stats.live_bytes - self.rescued.1 + external > self.major_limit()
            || self.large.old_leaf_bytes() + external > self.large_limit(self.old_marked_bytes())
    }

    /// Objects allocated and not freed yet: the `heap_size` a collection logs.
    const fn live_object_count(&self) -> u64 {
        self.stats
            .objects_allocated
            .saturating_sub(self.stats.objects_collected)
    }

    /// A minor collection: marks the young objects reachable from the roots and the
    /// remembered owners, then keeps newly discovered finalizers and their referents young.
    fn minor(&mut self, pending: Option<usize>) -> Census {
        let started = Instant::now();
        let sample = !self.config.stress
            && pending.is_some_and(|pending| {
                let allocated =
                    self.stats.bytes_allocated - self.bytes_at_collection - self.reclaimed.0;
                self.nursery
                    .byte_paced(allocated, self.external_since_collection as u64, pending)
            });
        let heap_size = self.live_object_count();
        self.verify_point("before a minor collection");
        self.reset_cursors();
        self.large.start_aging();
        let aging = self.ages_young();
        let mut tracer = mem::take(&mut self.tracer);
        self.report_roots(&mut tracer, CollectionKind::Minor);
        if aging {
            let pins = tracer.take_pins();
            for &pin in &pins {
                // Nothing is marked yet. A non-repeating root must promote its leaf
                // immediately; its source may omit it from the next minor's roots.
                let addr = pin.addr().get();
                if self.arenas.span().contains(&addr) {
                    // SAFETY: this young root is allocated; setting its survivor bit
                    // makes it promote even if its root source only reports young entries.
                    unsafe { update_flags(pin, |flags| flags.with(GcFlags::AGED)) };
                } else {
                    self.large.pin(addr);
                }
            }
            tracer.return_pins(pins);
        }
        self.scan_native_stack(&mut tracer);
        // A safe point need not have drained the previous minor's queue yet.
        for object in self.finalizers.queued() {
            tracer.object(object.as_ptr());
        }
        for &object in &self.saved {
            tracer.object(object.as_ptr());
        }
        let mut remembered = mem::take(self.remembered.get_mut());
        for &owner in &remembered {
            self.trace_children(owner, &mut tracer);
        }
        // A held owner not already scanned as remembered can stay held if it still
        // points to a new young survivor. Never add it through both paths: a mutable
        // owner could otherwise accumulate one redundant full scan every minor.
        let mut held = mem::take(&mut self.held);
        for &owner in &held {
            // SAFETY: held owners are old and live until a major clears the list.
            if unsafe { owner.as_ref() }.flags().contains(GcFlags::REMEMBERED) {
                continue;
            }
            let before = tracer.pending().len();
            self.trace_children(owner, &mut tracer);
            if aging && tracer.pending()[before..].iter().any(|&child| self.stays_young(child)) {
                self.carried.push(owner);
            }
        }
        self.trace_dirty_cards(Scope::Young, &mut tracer);
        self.mark(&mut tracer, Mark::Minor, usize::MAX);
        self.settle_ephemerons(&mut tracer, Mark::Minor, Scope::Young);
        self.sweep_weak(Scope::Young);
        self.queue_dead_finalizers(Scope::Young, &mut tracer);
        let rescued = !tracer.is_empty();
        self.mark(&mut tracer, Mark::Rescue, usize::MAX);
        self.settle_ephemerons(&mut tracer, Mark::Rescue, Scope::Young);
        self.sweep_after_finalizers(Scope::Young);
        let tables = self.sweep_ephemerons(&mut tracer, Scope::Young);
        self.tracer = tracer;
        for &owner in &remembered {
            // SAFETY: remembered owners are old, so a minor never frees them.
            unsafe {
                update_flags(owner, rewatch);
            }
        }
        held.clear();
        mem::swap(&mut held, &mut self.carried);
        let mut kept = mem::take(&mut self.kept);
        if !kept.is_empty() && held.len() + remembered.len() + tables.len() > HELD_LIMIT {
            // Rescanning that many objects at the next minor would cost more than a major's
            // share for those objects: promote them now, as any other object.
            for &object in &kept {
                if !self.arenas.promote_kept(object.addr().get()) {
                    self.large.promote_kept(object.addr().get());
                }
                // SAFETY: a kept object is marked and allocated; the collector owns its flags.
                unsafe { update_flags(object, promoted) };
            }
            kept.clear();
        }
        if kept.is_empty() {
            held.clear();
        } else {
            // Some ordinary survivors stayed young. Replay whole remembered owners and
            // newly promoted owners, including ones an elided barrier may write just after
            // resuming. They have WATCH again, so later writes take the barrier as usual.
            // A weak-key table does not report a value it settled twice; replay the old
            // tables it settled too. Dirty cards have their own replay in trace_dirty_cards.
            held.extend(remembered.iter().copied());
            if !tables.is_empty() {
                held.extend(tables.iter().map(|&(owner, _)| owner).filter(|owner| {
                    // SAFETY: a settled table is a live object.
                    unsafe { owner.as_ref() }.flags().contains(GcFlags::OLD)
                }));
                // A settled table can also be remembered, held, or freshly promoted.
                held.sort_unstable();
                held.dedup();
            }
        }
        self.held = held;
        self.carried.shrink_to(CARRIED_KEPT);
        kept.clear();
        self.kept = kept;
        remembered.clear();
        *self.remembered.get_mut() = remembered;
        if rescued {
            // The rescue walk leaves what it marks young, so an old weak-key table can now
            // hold a young key or value: remember it, so the next minor settles and sweeps it.
            for (owner, _) in tables {
                self.barrier(owner);
            }
        }
        let census = self.sweep(Scope::Young);
        let elapsed = started.elapsed();
        let ts_stop = perf_counter_ns();
        if pending.is_some() && !self.config.stress {
            self.nursery.note_promotions(census.promoted_bytes);
            self.nursery.note_examined(
                census.promoted_bytes + census.retained_bytes + census.freed_bytes,
            );
        }
        if !self.config.stress {
            self.note_startup_survival(&census);
        }
        if sample {
            let before = self.nursery.bytes;
            self.nursery.after_minor(&census, elapsed);
            if self.nursery.bytes < before {
                self.arenas.trim_cache(self.nursery.bytes / ARENA_SIZE);
            }
        }
        self.stats.minor_collections += 1;
        self.stats.minor_collections_since_major += 1;
        self.stats.minor_objects_collected += census.freed_objects as u64;
        let candidates = census.freed_objects + census.promoted_objects + census.retained_young;
        self.nursery.sample_aging(candidates, sample);
        let candidates = candidates as u64;
        self.stats.minor_candidates += candidates;
        self.stats.minor_time += elapsed;
        self.log.record(
            0,
            &Collection {
                ts_stop,
                duration: elapsed,
                collected: census.freed_objects as u64,
                candidates,
                heap_size,
            },
        );
        self.count_young_survivors(&census);
        self.finish_collection(census);
        self.verify_point("after a minor collection");
        census
    }

    /// Counts the minors in a row that kept under an eighth of the young bytes they examined
    /// while a startup floor holds, and withdraws the floor at [`super::STARTUP_QUIET_MINORS`]
    /// of them ([`Heap::set_startup_major_floor`]). A TS program importing its modules keeps
    /// two thirds or more of each nursery; once it runs, a few percent.
    fn note_startup_survival(&mut self, census: &Census) {
        if self.major_floor == super::MAJOR_FLOOR {
            return;
        }
        let surviving = census.promoted_bytes + census.retained_bytes;
        let young = surviving + census.freed_bytes;
        if young == 0 {
            return;
        }
        if surviving >= young.div_ceil(8) {
            self.quiet_minors = 0;
            return;
        }
        self.quiet_minors += 1;
        if self.quiet_minors >= super::STARTUP_QUIET_MINORS {
            self.major_floor = super::MAJOR_FLOOR;
            self.quiet_minors = 0;
        }
    }

    /// Starts a major cycle: pushes every root onto the mark stack. Marking proceeds in
    /// slices.
    fn start_major(&mut self) {
        debug_assert!(!self.marking, "a major cycle is already in progress");
        self.marking = true;
        self.remark_deferred = false;
        self.set_slice_interval();
        let mut tracer = mem::take(&mut self.tracer);
        tracer.record_buffer_extents(true);
        self.push_major_roots(&mut tracer);
        self.tracer = tracer;
        self.bytes_at_slice = self.stats.bytes_allocated;
        self.objects_at_slice = self.stats.objects_allocated;
        self.external_at_slice = self.external_since_collection;
    }

    /// Move the *trigger*, rather than capping marking after allocation already incurred
    /// the work. Small allocations then buy smaller slices at the same overall rate; a
    /// genuinely large allocation still pays its share before it can grow the heap.
    fn set_slice_interval(&mut self) {
        let nursery = self.nursery.bytes as u128;
        let live = self.stats.live_objects.max(1) as u128;
        self.slice_bytes = (nursery * self.slice_work as u128 / live)
            .min(nursery.div_ceil(4))
            .max(1) as u64;
    }

    /// One marking slice of at most `budget` objects; true once the mark stack is empty.
    fn mark_slice(&mut self, budget: usize) -> bool {
        let started = Instant::now();
        let mut tracer = mem::take(&mut self.tracer);
        let done = self.mark(&mut tracer, Mark::Major, budget);
        self.tracer = tracer;
        let elapsed = started.elapsed();
        self.stats.major_time += elapsed;
        if !done && !self.config.stress {
            // A nonterminal walk completed exactly `budget` fresh objects. Its elapsed
            // time also includes duplicate gray edges and the objects' trace callbacks.
            let work = (budget as u128 * MARK_TARGET.as_nanos() / elapsed.as_nanos().max(1))
                .clamp(MIN_SLICE as u128, (2 * self.slice_work).min(65_536) as u128);
            self.slice_work = work as usize;
            self.set_slice_interval();
        }
        done
    }

    /// The final, stop-the-world phase of a major cycle: rescans the roots, the marked
    /// remembered owners and the marked objects allocated during the cycle, finishes
    /// marking, and sweeps the whole heap. A normal automatic step carries its pending
    /// allocation, may defer a long remark walk once, and samples old deaths on completion.
    fn finish_major(&mut self, pending: Option<usize>) {
        let sample = pending.is_some() || self.at_turn;
        let started = Instant::now();
        let heap_size = self.live_object_count();
        self.verify_point("before a major collection's final phase");
        self.reset_cursors();
        let mut tracer = mem::take(&mut self.tracer);
        self.push_major_roots(&mut tracer);
        let mut remembered = mem::take(self.remembered.get_mut());
        for &owner in &remembered {
            if self.is_marked(owner.addr().get()) {
                self.trace_children(owner, &mut tracer);
            }
        }
        self.trace_dirty_cards(Scope::Full, &mut tracer);
        let mut last_type = ptr::null_mut();
        for object in self.arenas.marked_young().chain(self.large.marked_young()) {
            // SAFETY: a marked young object is allocated; its header is initialized.
            let header = unsafe { object.as_ref() };
            let ty = header.ty();
            if ty != last_type {
                tracer.object(ty);
                last_type = ty;
            }
            if !header.flags().contains(GcFlags::NO_FIELDS) {
                self.trace_fields(object, &mut tracer);
            }
        }
        let budget = if !self.remark_deferred && pending.is_some_and(|n| n < self.nursery.bytes) {
            self.slice_work
        } else {
            usize::MAX
        };
        if !self.mark(&mut tracer, Mark::Major, budget) {
            // All marked dirty-card edges are now marked or on this stack. Later partial
            // writes will dirty cards again; whole owners remain remembered throughout.
            // Do not clear any weak entry, discover finalizers, or reclaim until a fresh
            // remark completes. Limit this to one retry so root churn cannot starve sweep.
            self.remark_deferred = true;
            self.tracer = tracer;
            *self.remembered.get_mut() = remembered;
            self.stats.major_time += started.elapsed();
            return;
        }
        self.settle_ephemerons(&mut tracer, Mark::Major, Scope::Full);
        if self.save_garbage
            && let Some(found) = self.cyclic_census
        {
            self.save_cyclic_garbage(found, &mut tracer);
        }
        self.marking = false;
        self.sweep_weak(Scope::Full);
        // The census includes what the finalizers are about to keep for one more cycle, as
        // CPython's cycle collector counts the garbage it finalizes and then frees in the same
        // collection; the next census skips those objects. It runs before the root source's
        // last sweep, which may cut edges of dead objects (the C API unbinds dead C objects)
        // it must still see.
        let garbage =
            (self.cyclic_census.is_some() && !self.save_garbage).then(|| self.cyclic_garbage());
        self.queue_dead_finalizers(Scope::Full, &mut tracer);
        self.mark(&mut tracer, Mark::Major, usize::MAX);
        self.settle_ephemerons(&mut tracer, Mark::Major, Scope::Full);
        if let Some(garbage) = garbage
            && let Some(found) = self.cyclic_census
        {
            let mut counted = 0;
            for object in garbage {
                let addr = object.addr().get();
                if self.census_counted.contains(&addr) {
                    continue;
                }
                counted += 1;
                if self.is_marked(addr) {
                    self.census_counted.insert(addr);
                }
            }
            self.cyclic_census = Some(found + counted);
        }
        self.sweep_after_finalizers(Scope::Full);
        self.sweep_ephemerons(&mut tracer, Scope::Full);
        let extents = tracer.take_buffer_extents();
        self.trim_buffers(extents);
        tracer.trim(MARK_STACK_KEPT);
        self.span_queue.trim(MARK_STACK_KEPT);
        if self.medium_work.is_empty() {
            self.medium_work.shrink_to(MARK_STACK_KEPT);
        }
        self.tracer = tracer;
        for &owner in &remembered {
            if self.is_marked(owner.addr().get()) {
                // SAFETY: the owner is marked, so it survives this collection.
                unsafe {
                    update_flags(owner, rewatch);
                }
            }
        }
        remembered.clear();
        *self.remembered.get_mut() = remembered;
        let census = self.sweep(Scope::Full);
        self.nursery.after_major(&census, sample);
        let old = self.stats.live_bytes - self.rescued.1;
        let productive =
            census.freed_old_bytes != 0 && census.freed_old_bytes >= old.div_ceil(8);
        if productive {
            self.major_floor = super::MAJOR_FLOOR;
        }
        if sample {
            // Like the nursery, the growth trains on automatic cycles only: an explicit
            // collection runs wherever the program asks, not where the limit put it.
            self.major_backoff = if productive {
                0
            } else {
                (self.major_backoff + 1).min(super::pacing::MAJOR_BACKOFF_LIMIT)
            };
        }
        self.turns_before_major = self.turns_at_major;
        self.turns_at_major = self.turns;
        self.stats.major_collections += 1;
        self.stats.minor_collections_since_major = 0;
        self.stats.major_objects_collected += census.freed_objects as u64;
        self.stats.major_candidates += (census.freed_objects + census.objects) as u64;
        self.stats.major_time += started.elapsed();
        // The cycle's marking slices count toward its duration (`major_time` only grows).
        let duration = self.stats.major_time.saturating_sub(self.major_time_logged);
        self.major_time_logged = self.stats.major_time;
        self.log.record(
            self.major_generation,
            &Collection {
                ts_stop: perf_counter_ns(),
                duration,
                collected: census.freed_objects as u64,
                candidates: (census.freed_objects + census.objects) as u64,
                heap_size,
            },
        );
        self.rescued = (0, 0);
        self.stats.live_objects = census.objects;
        self.stats.live_bytes = census.bytes;
        self.size_after_major = census.bytes + self.stats.external_bytes;
        self.large_after_major = self.large.old_leaf_bytes() + self.stats.external_bytes;
        self.stress_minors = 0;
        self.finish_collection(census);
        self.verify_point("after a major collection");
    }

    /// `gc.DEBUG_SAVEALL`: takes the census before the weak sweep and keeps what it counts
    /// alive, marking it (and what it refers to) as a root would be, for the embedder to
    /// take with [`Heap::take_saved_garbage`]. Their weak references are not cleared and
    /// their finalizers do not run (CPython clears and finalizes them first); see
    /// [`Heap::set_save_cyclic_garbage`].
    fn save_cyclic_garbage(&mut self, found: usize, tracer: &mut Tracer) {
        let garbage = self.cyclic_garbage();
        self.cyclic_census = Some(found + garbage.len());
        for &object in &garbage {
            tracer.object(object.as_ptr());
        }
        self.mark(tracer, Mark::Major, usize::MAX);
        self.settle_ephemerons(tracer, Mark::Major, Scope::Full);
        self.saved.extend(garbage);
    }

    /// Makes every object old without collecting: the young generation joins the old one,
    /// and the remembered set is emptied because no young object is left.
    pub(super) fn promote_all(&mut self) {
        self.reset_cursors();
        let young: Vec<NonNull<GcHeader>> = self
            .arenas
            .young_objects()
            .chain(self.large.young_objects())
            .collect();
        for object in young {
            // SAFETY: the object is allocated; it becomes old below.
            unsafe {
                update_flags(object, promoted);
            }
        }
        let census = self.arenas.promote().plus(self.large.promote());
        self.count_young_survivors(&census);
        self.stats.promoted_objects += census.promoted_objects as u64;
        self.cards.get_mut().clear();
        let remembered = mem::take(self.remembered.get_mut());
        for owner in remembered {
            // SAFETY: remembered owners are allocated old objects.
            unsafe {
                update_flags(owner, rewatch);
            }
        }
        self.promote_finalizers();
    }

    /// Pushes the roots of a major cycle: the precise roots, the native stack, the frozen
    /// objects and the finalizer queue.
    fn push_major_roots(&mut self, tracer: &mut Tracer) {
        self.report_roots(tracer, CollectionKind::Major);
        self.scan_native_stack(tracer);
        if self.frozen_objects != 0 {
            for object in self.arenas.frozen().chain(self.large.frozen()) {
                tracer.object(object.as_ptr());
            }
        }
        for object in self.finalizers.queued() {
            tracer.object(object.as_ptr());
        }
        for &object in &self.saved {
            tracer.object(object.as_ptr());
        }
    }

    /// Asks the root source for the precise roots.
    fn report_roots(&self, tracer: &mut Tracer, kind: CollectionKind) {
        if let Some(mut source) = self.roots {
            // SAFETY: `set_root_source` requires the source to be valid and unaliased during
            // collection.
            unsafe { source.as_mut() }.report(&mut Roots::new(self, tracer, kind));
        }
    }

    /// Lets the root source clear its weak tables.
    fn sweep_weak(&self, scope: Scope) {
        if let Some(mut source) = self.roots {
            // SAFETY: as in `report_roots`.
            unsafe { source.as_mut() }.sweep_weak(&Liveness { heap: self, scope });
        }
    }

    /// Lets the root source drop what died once finalizers resurrected what they reach.
    fn sweep_after_finalizers(&self, scope: Scope) {
        if let Some(mut source) = self.roots {
            // SAFETY: as in `report_roots`.
            unsafe { source.as_mut() }.sweep_after_finalizers(&Liveness { heap: self, scope });
        }
    }

    /// Whether an allocated object starts at `addr`.
    fn is_allocated_at(&self, addr: usize) -> bool {
        self.object_containing(addr)
            .is_some_and(|object| object.addr().get() == addr)
    }

    /// Keep the old population and replace (don't accumulate) the young population.
    const fn count_young_survivors(&mut self, census: &Census) {
        self.stats.live_objects = self.stats.live_objects - self.rescued.0
            + census.promoted_objects
            + census.retained_young;
        self.stats.live_bytes =
            self.stats.live_bytes - self.rescued.1 + census.promoted_bytes + census.retained_bytes;
        self.rescued = (census.retained_young, census.retained_bytes);
    }

    /// Bookkeeping shared by minor and major collections once the sweep is done.
    fn finish_collection(&mut self, census: Census) {
        if !self.census_counted.is_empty() {
            let mut counted = mem::take(&mut self.census_counted);
            counted.retain(|&addr| self.is_allocated_at(addr));
            self.census_counted = counted;
        }
        let stats = &mut self.stats;
        stats.collections += 1;
        stats.objects_collected += census.freed_objects as u64;
        stats.bytes_collected += census.freed_bytes as u64;
        stats.promoted_objects += census.promoted_objects as u64;
        self.bytes_at_collection = stats.bytes_allocated;
        self.objects_at_collection = stats.objects_allocated;
        self.reclaimed = (0, 0);
        self.external_since_collection = 0;
        self.note_committed();
        if let Some(mut source) = self.roots {
            // SAFETY: as in `report_roots`.
            unsafe { source.as_mut() }.collection_finished(&self.stats);
        }
    }

    /// Runs the verifier in verify mode and panics with `point` on the first error; a root
    /// that is no live object is followed by where the root source reported it from.
    fn verify_point(&self, point: &str) {
        if self.config.verify
            && let Err(error) = self.verify()
        {
            let source = if let crate::VerifyError::BadRoot { target } = error {
                self.bad_root_source(target)
            } else {
                String::new()
            };
            panic!("heap verification failed {point}: {error}{source}");
        }
    }

    /// Scans the mutator's entry snapshot and frames above it, excluding this heap.
    /// Collector registers and frames are not roots: publishing grants can leave their
    /// start or end addresses in registers or spills, accidentally keeping objects alive.
    fn scan_native_stack(&mut self, tracer: &mut Tracer) {
        let base = self.stack_base.get();
        let own = (&raw const *self).addr();
        #[cfg(debug_assertions)]
        let mut hits = Vec::new();
        #[cfg(debug_assertions)]
        let mut spill_start = None;
        let heap = &*self;
        let start = if let Some(roots) = self.entry_roots {
            // The pending allocation's type can be held only in an argument register.
            tracer.object(roots.ty);
            native_stack::ScanStart::Entry {
                registers: roots.floor,
                floor: self.native_floor,
            }
        } else {
            native_stack::ScanStart::Current(self.native_floor)
        };
        let skip = own..own + size_of::<Self>();
        // Most stack words (return addresses, stack pointers, small integers, boxed
        // immediates) point nowhere near the heap: one range test rejects them before any
        // arena or large-object lookup.
        let (arenas, large) = (self.arenas.span(), self.large.span());
        let span = if large.is_empty() {
            arenas
        } else {
            arenas.start.min(large.start)..arenas.end.max(large.end)
        };
        native_stack::spill_and_scan(base, start, skip, &mut |location, word| {
            // The first location visited is the start of the register spill buffer.
            #[cfg(debug_assertions)]
            let register = location
                < *spill_start.get_or_insert(location)
                    + native_stack::SPILL_WORDS * size_of::<usize>();
            #[cfg(not(debug_assertions))]
            let _ = location;
            let value = Value::from_bits(word as u64);
            if !(span.contains(&word) || (value.is_heap() && span.contains(&value.addr()))) {
                return;
            }
            for object in heap.candidates(word).into_iter().flatten() {
                #[cfg(debug_assertions)]
                hits.push(ConservativeHit {
                    location,
                    register,
                    word,
                    object: object.addr().get(),
                });
                tracer.object(object.as_ptr());
            }
        });
        #[cfg(debug_assertions)]
        {
            self.conservative_hits = hits;
        }
    }

    /// The objects `word` points into, read as a raw address and as a NaN-boxed value.
    fn candidates(&self, word: usize) -> [Option<NonNull<GcHeader>>; 2] {
        let value = Value::from_bits(word as u64);
        let boxed = if value.is_heap() {
            self.object_containing(value.addr())
        } else {
            None
        };
        [self.object_containing(word), boxed]
    }

    /// Marks and traces objects from `tracer`, the mark stack, until it is empty or `budget`
    /// objects were marked; true when it is empty. In a minor collection old objects are
    /// skipped. Young objects get `OLD | WATCH` unless first reached by the rescue walk.
    ///
    /// The age test and mark share one lookup. For each storage family, remember the
    /// last actual type pushed in this walk. A mixed graph of lists, strings and dicts
    /// then pushes their builtin types just once each; a subclass has its own pointer.
    /// The earlier edge is pending or marked until the walk drains.
    fn mark(&mut self, tracer: &mut Tracer, walk: Mark, budget: usize) -> bool {
        if walk == Mark::Major {
            self.mark_major_greentea(tracer, budget)
        } else if walk == Mark::Minor && self.ages_arena_leaves() {
            self.mark_minor_walk::<true>(tracer, walk, budget)
        } else {
            self.mark_minor_walk::<false>(tracer, walk, budget)
        }
    }

    /// Direct single-pass DFS marking for `Mark::Minor` / `Mark::Rescue` over compact
    /// `GtChunk` side bitmaps (avoids FIFO `SpanQueue` overhead on small L2-resident nurseries).
    fn mark_minor_walk<const ARENA_AGING: bool>(
        &mut self,
        tracer: &mut Tracer,
        walk: Mark,
        budget: usize,
    ) -> bool {
        let mut marked = 0;
        let mut last_types = [ptr::null_mut(); 32];
        let mut last_leaf_type = ptr::null_mut();
        let aging = walk == Mark::Minor && (ARENA_AGING || self.large.is_aging());
        let mut old_leaf_type = ptr::null_mut();
        let mut fieldless_survivors = 0;
        tracer.begin_shared_owner_dedup();
        while marked < budget {
            let Some(object) = tracer.pop() else {
                break;
            };
            let addr = object.addr().get();
            let (old, in_arena) = match self.arenas.mark_direct_minor(addr, walk, ARENA_AGING) {
                MinorEdge::Skip => continue,
                MinorEdge::NoscanPromoted => {
                    marked += 1;
                    tracer.wake(object);
                    // SAFETY: freshly promoted immutable leaf; collector owns its flags.
                    unsafe { update_flags(object, promoted) };
                    fieldless_survivors += 1;
                    continue;
                }
                MinorEdge::Fresh { aged } => (aged, true),
                MinorEdge::Outside => {
                    let Some((old, true)) = self.large.mark(addr, walk) else {
                        continue;
                    };
                    (old, false)
                }
            };
            marked += 1;
            tracer.wake(object);
            self.scan_marked_object::<false>(
                object,
                old,
                in_arena,
                walk,
                aging,
                tracer,
                &mut last_types,
                &mut last_leaf_type,
                &mut old_leaf_type,
                &mut fieldless_survivors,
            );
        }
        if walk == Mark::Minor {
            self.nursery.note_fieldless(fieldless_survivors);
        }
        tracer.end_shared_owner_dedup();
        tracer.is_empty()
    }

    /// Green Tea span-based marking walk for `Mark::Major`:
    ///
    /// - Uses compact per-chunk `GtChunk` side bitmaps (`seen` / `scanned`) for low TLB
    ///   footprint and `Space::Noscan` zero-object-touch marking of old immutable leaves.
    /// - Hands off to [`parallel::mark_parallel`] once `span_queue` exceeds
    ///   [`PARALLEL_SPAN_THRESHOLD`] spans (when not in stress mode or ephemeron settling).
    /// - Falls back to serial FIFO span scanning with intra-span L1 drain and single-object
    ///   representative optimization for small heaps / incremental slices.
    fn mark_major_greentea(&mut self, tracer: &mut Tracer, budget: usize) -> bool {
        let mut marked = 0;
        let mut last_types = [ptr::null_mut(); 32];
        let mut last_leaf_type = ptr::null_mut();
        let mut old_leaf_type = ptr::null_mut();
        let mut fieldless_survivors = 0;
        let mut tried_parallel = false;
        tracer.begin_shared_owner_dedup();

        while marked < budget {
            // Phase 0: If `tracer.pending` already holds a massive edge batch (e.g. from a
            // 500k-element List/Dict or large root set), hand it directly to parallel oblet
            // marking instead of draining it serially on thread 0. Only engage worker threads
            // on full STW majors or large slices (>= 65,536 objects) so tiny ~1 ms incremental
            // slices avoid multi-core wakeup cycles and worker-stack RSS.
            if !self.config.stress
                && tracer.has_no_waiting()
                && tracer.pending().len() >= PARALLEL_EDGE_THRESHOLD
                && budget.saturating_sub(marked) >= 65_536
            {
                let mut initial = self.span_queue.take_all();
                let rem_budget = if budget == usize::MAX {
                    usize::MAX
                } else {
                    budget - marked
                };
                let record_extents = tracer.is_recording_extents();
                if let Some(outcome) = parallel::mark_parallel(
                    self.arenas.parallel_view(),
                    &self.kinds,
                    &mut initial,
                    tracer.pending_mut(),
                    record_extents,
                    rem_budget,
                ) {
                    marked += outcome.marked;
                    for object in outcome.young_to_promote {
                        // SAFETY: workers joined; collector owns header flags serially.
                        unsafe {
                            let byte = super::gc_byte(object);
                            let flags = GcFlags::from_bits(byte.read());
                            if !flags.contains(GcFlags::OLD) {
                                byte.write(promoted(flags).bits());
                            }
                        }
                    }
                    for worker_tracer in outcome.tracers {
                        tracer.merge_from_worker(worker_tracer);
                    }
                    self.medium_work.extend(outcome.medium_defer);
                    self.span_queue.extend_from(outcome.leftover_spans);
                    tracer.pending_mut().extend(outcome.leftover_edges);
                    for object in outcome.serial_defer {
                        self.trace_fields(object, tracer);
                    }
                    tried_parallel = true;
                    continue;
                }
                self.span_queue.extend_from(initial);
            }

            // Phase 1: Drain newly emitted edges into compact `GtChunk` bitmaps (`SpanQueue`)
            // and the non-Green-Tea object worklist.
            while let Some(object) = tracer.pop() {
                let addr = object.addr().get();
                match self.arenas.mark_gt_major(addr, None) {
                    GtMajorEdge::Skip => {}
                    GtMajorEdge::NoscanOld => {
                        marked += 1;
                        tracer.wake(object);
                    }
                    GtMajorEdge::NoscanYoung => {
                        marked += 1;
                        tracer.wake(object);
                        // SAFETY: newly marked young leaf; collector owns its flags.
                        unsafe {
                            let byte = super::gc_byte(object);
                            let flags = GcFlags::from_bits(byte.read());
                            if !flags.contains(GcFlags::OLD) {
                                byte.write(promoted(flags).bits());
                            }
                        }
                    }
                    GtMajorEdge::GtMarked | GtMajorEdge::GtSelfHit => {
                        tracer.wake(object);
                    }
                    GtMajorEdge::GtEnqueue(span) => {
                        tracer.wake(object);
                        self.span_queue.push_back(span);
                    }
                    GtMajorEdge::NonGt => {
                        self.medium_work.push(object);
                    }
                }
            }

            // Phase 1b: Hand off to parallel STW Green Tea marking once enough spans are queued
            // and the remaining slice budget is large enough to amortize waking worker threads.
            if !self.config.stress
                && tracer.has_no_waiting()
                && self.span_queue.len() >= PARALLEL_SPAN_THRESHOLD
                && budget.saturating_sub(marked) >= 65_536
                && (!tried_parallel || self.span_queue.len() >= PARALLEL_SPAN_THRESHOLD * 2)
            {
                let mut initial = self.span_queue.take_all();
                let rem_budget = if budget == usize::MAX {
                    usize::MAX
                } else {
                    budget - marked
                };
                let record_extents = tracer.is_recording_extents();
                if let Some(outcome) = parallel::mark_parallel(
                    self.arenas.parallel_view(),
                    &self.kinds,
                    &mut initial,
                    tracer.pending_mut(),
                    record_extents,
                    rem_budget,
                ) {
                    marked += outcome.marked;
                    for object in outcome.young_to_promote {
                        // SAFETY: workers joined; collector owns header flags serially.
                        unsafe {
                            let byte = super::gc_byte(object);
                            let flags = GcFlags::from_bits(byte.read());
                            if !flags.contains(GcFlags::OLD) {
                                byte.write(promoted(flags).bits());
                            }
                        }
                    }
                    for worker_tracer in outcome.tracers {
                        tracer.merge_from_worker(worker_tracer);
                    }
                    self.medium_work.extend(outcome.medium_defer);
                    self.span_queue.extend_from(outcome.leftover_spans);
                    tracer.pending_mut().extend(outcome.leftover_edges);
                    for object in outcome.serial_defer {
                        self.trace_fields(object, tracer);
                    }
                    tried_parallel = true;
                    continue;
                }
                self.span_queue.extend_from(initial);
                tried_parallel = true;
            }

            // Phase 2: Drain one non-Green-Tea object (`> 512 B` medium arena or large object).
            if let Some(object) = self.medium_work.pop() {
                let addr = object.addr().get();
                let arena_mark = self.arenas.mark_medium(addr, Mark::Major, false);
                let (old, fresh) = arena_mark
                    .or_else(|| self.large.mark(addr, Mark::Major))
                    .unwrap_or((false, false));
                if !fresh {
                    continue;
                }
                marked += 1;
                tracer.wake(object);
                self.scan_marked_object::<true>(
                    object,
                    old,
                    arena_mark.is_some(),
                    Mark::Major,
                    false,
                    tracer,
                    &mut last_types,
                    &mut last_leaf_type,
                    &mut old_leaf_type,
                    &mut fieldless_survivors,
                );
                continue;
            }

            // Phase 3: Pop the oldest (ripest) `8 KiB` Green Tea span from the FIFO queue.
            let Some(mut span_ptr) = self.span_queue.pop_front() else {
                break;
            };
            let (mut is_hit, rep, words, sub, base, slot_size, chunk_ptr) = {
                // SAFETY: `span_ptr` is an active `GtSpan` inside a live `GtChunk`.
                let span = unsafe { span_ptr.as_mut() };
                span.set_queued(false);
                (
                    span.is_hit(),
                    span.representative(),
                    span.word_count(),
                    span.sub_index(),
                    span.base(),
                    span.slot_size(),
                    span.chunk_ptr(),
                )
            };

            // Intra-span L1 drain loop.
            loop {
                let mut unfinished = false;
                if is_hit {
                    for word in 0..words {
                        let mut delta = {
                            // SAFETY: exclusive serial access to `GtChunk` bitmaps.
                            let gt = unsafe { &mut *chunk_ptr };
                            *gt.seen[sub][word].get_mut() & !*gt.scanned[sub][word].get_mut()
                        };
                        while delta != 0 {
                            if marked >= budget {
                                unfinished = true;
                                break;
                            }
                            let tz = delta.trailing_zeros() as usize;
                            let bit = 1_u64 << tz;
                            delta &= delta - 1;
                            // SAFETY: exclusive serial access to `GtChunk` bitmaps.
                            unsafe { *(*chunk_ptr).scanned[sub][word].get_mut() |= bit };
                            let slot = word * 64 + tz;
                            // SAFETY: `slot < slot_count`.
                            let object = unsafe { base.add(slot * slot_size) }.cast();
                            marked += 1;
                            self.scan_marked_object::<true>(
                                object,
                                false,
                                true,
                                Mark::Major,
                                false,
                                tracer,
                                &mut last_types,
                                &mut last_leaf_type,
                                &mut old_leaf_type,
                                &mut fieldless_survivors,
                            );
                        }
                        if unfinished {
                            break;
                        }
                    }
                } else {
                    let word = rep >> 6;
                    let bit = 1_u64 << (rep & 63);
                    let claimed = {
                        // SAFETY: exclusive serial access to `GtChunk` bitmaps.
                        let gt = unsafe { &mut *chunk_ptr };
                        let seen = *gt.seen[sub][word].get_mut();
                        let scanned = gt.scanned[sub][word].get_mut();
                        if (seen & !*scanned & bit) != 0 {
                            *scanned |= bit;
                            true
                        } else {
                            false
                        }
                    };
                    if claimed {
                        // SAFETY: `rep < slot_count`.
                        let object = unsafe { base.add(rep * slot_size) }.cast();
                        marked += 1;
                        self.scan_marked_object::<true>(
                            object,
                            false,
                            true,
                            Mark::Major,
                            false,
                            tracer,
                            &mut last_types,
                            &mut last_leaf_type,
                            &mut old_leaf_type,
                            &mut fieldless_survivors,
                        );
                    }
                }

                if unfinished {
                    // SAFETY: active `GtSpan`.
                    let span = unsafe { span_ptr.as_mut() };
                    if span.is_queued() {
                        span.set_hit(true);
                    } else {
                        span.set_queued(true);
                        span.set_hit(true);
                        self.span_queue.push_front(span_ptr);
                    }
                    break;
                }

                let mut self_hit = false;
                while let Some(object) = tracer.pop() {
                    let addr = object.addr().get();
                    match self.arenas.mark_gt_major(addr, Some(span_ptr)) {
                        GtMajorEdge::Skip => {}
                        GtMajorEdge::NoscanOld => {
                            marked += 1;
                            tracer.wake(object);
                        }
                        GtMajorEdge::NoscanYoung => {
                            marked += 1;
                            tracer.wake(object);
                            // SAFETY: newly marked young leaf; collector owns its flags.
                            unsafe {
                                let byte = super::gc_byte(object);
                                let flags = GcFlags::from_bits(byte.read());
                                if !flags.contains(GcFlags::OLD) {
                                    byte.write(promoted(flags).bits());
                                }
                            }
                        }
                        GtMajorEdge::GtMarked => {
                            tracer.wake(object);
                        }
                        GtMajorEdge::GtSelfHit => {
                            tracer.wake(object);
                            self_hit = true;
                        }
                        GtMajorEdge::GtEnqueue(span) => {
                            tracer.wake(object);
                            self.span_queue.push_back(span);
                        }
                        GtMajorEdge::NonGt => {
                            self.medium_work.push(object);
                        }
                    }
                }

                if !self_hit {
                    break;
                }
                if marked >= budget {
                    // SAFETY: active `GtSpan` with newly-marked intra-span slots.
                    let span = unsafe { span_ptr.as_mut() };
                    if span.is_queued() {
                        span.set_hit(true);
                    } else {
                        span.set_queued(true);
                        span.set_hit(true);
                        self.span_queue.push_front(span_ptr);
                    }
                    break;
                }
                is_hit = true;
            }
        }

        tracer.end_shared_owner_dedup();
        tracer.is_empty() && self.medium_work.is_empty() && self.span_queue.is_empty()
    }

    /// Promotes header flags as needed and traces `object`'s type and outgoing fields into
    /// `tracer`.
    #[inline(always)]
    #[expect(clippy::too_many_arguments, reason = "hot mark-loop state passed in registers")]
    fn scan_marked_object<const MAJOR: bool>(
        &mut self,
        object: NonNull<GcHeader>,
        old: bool,
        in_arena: bool,
        walk: Mark,
        aging: bool,
        tracer: &mut Tracer,
        last_types: &mut [*mut abi::OpaqueType; 32],
        last_leaf_type: &mut *mut abi::OpaqueType,
        old_leaf_type: &mut *mut abi::OpaqueType,
        fieldless_survivors: &mut usize,
    ) {
        if !old && walk != Mark::Rescue {
            // SAFETY: the newly scanned object is allocated and the collector owns its flags.
            unsafe {
                if MAJOR {
                    let byte = super::gc_byte(object);
                    let flags = GcFlags::from_bits(byte.read());
                    if !flags.contains(GcFlags::OLD) {
                        byte.write(promoted(flags).bits());
                    }
                } else {
                    update_flags(object, promoted);
                }
            }
        }
        // SAFETY: allocated objects start with a header written at allocation.
        let header = unsafe { object.as_ref() };
        let ty = header.ty();
        let fieldless = header.flags().contains(GcFlags::NO_FIELDS);
        if !MAJOR && fieldless && in_arena && walk == Mark::Minor {
            *fieldless_survivors += 1;
        }
        if aging {
            if old {
                self.kept.push(object);
            } else if fieldless {
                if ty != *old_leaf_type {
                    if self.is_old(ty.addr()) {
                        *old_leaf_type = ty;
                    } else {
                        self.carried.push(object);
                    }
                }
            } else {
                self.carried.push(object);
            }
        }
        if MAJOR && fieldless {
            if ty != *last_leaf_type {
                tracer.object(ty);
                *last_leaf_type = ty;
            }
            return;
        }
        let slot = header.kind() as usize & (last_types.len() - 1);
        let last = &mut last_types[slot];
        if ty != *last {
            tracer.object(ty);
            *last = ty;
        }
        if !fieldless {
            self.trace_fields(object, tracer);
        }
    }

    /// Whether this minor may age fieldless arena objects, after any measurement override.
    const fn ages_arena_leaves(&self) -> bool {
        match self.arena_aging {
            Some(aging) => aging,
            None => self.nursery.age_leaves,
        }
    }

    /// Whether this minor may retain ordinary survivors young.
    pub(super) const fn ages_young(&self) -> bool {
        self.ages_arena_leaves() || self.large.is_aging()
    }

    /// Whether a dirty card may still point to a young object after ordinary marking.
    /// Cards are scanned before the first mark, after non-repeating roots are pinned.
    pub(super) fn stays_young(&self, object: NonNull<GcHeader>) -> bool {
        let addr = object.addr().get();
        if self.arenas.span().contains(&addr) {
            // SAFETY: trace functions report only allocated object starts. A registered
            // object may actually promote; conservatively retaining its scan is safe.
            self.ages_arena_leaves() && fresh_leaf(unsafe { object.as_ref() }.flags())
        } else {
            self.large.stays_young(addr)
        }
    }

    /// Settles the weak-key tables marking reported ([`EphemeronOps`]) once `tracer` has
    /// drained. Each table is visited once per collection: it reports every entry with
    /// [`Tracer::ephemeron`], which reports the value at once when the key is live and
    /// otherwise holds it until marking marks the key ([`Self::mark`] wakes it). `walk` marks
    /// what they reach; marking can report more tables, settled in turn, so this ends once
    /// marking drains with every reported table settled. Its cost is one visit per entry and
    /// one lookup per object marked while entries wait, however long the chains of keys
    /// reached only through other entries' values are. Later calls in the same collection
    /// (after finalizers rescued objects) settle only the tables reported since.
    fn settle_ephemerons(&mut self, tracer: &mut Tracer, walk: Mark, scope: Scope) {
        loop {
            let liveness = Liveness { heap: self, scope };
            while let Some((owner, ops)) = tracer.next_unsettled_table() {
                // SAFETY: a reported table was traced in this collection, so it is marked
                // (or old, in a minor) and stays allocated until the sweep; `ops` is the
                // operations its kind reported it with.
                unsafe { (ops.trace)(owner, &liveness, tracer) };
            }
            if tracer.is_empty() {
                #[cfg(debug_assertions)]
                tracer.for_each_waiting_key(|key| {
                    debug_assert!(!liveness.is_object_live(key), "a live key's value still waits");
                });
                return;
            }
            self.mark(tracer, walk, usize::MAX);
        }
    }

    /// Lets every weak-key table reported in this collection drop the entries of dead keys,
    /// before the sweep frees them (and their slots can hold new objects), and forgets the
    /// tables, returning them.
    fn sweep_ephemerons(
        &self,
        tracer: &mut Tracer,
        scope: Scope,
    ) -> Vec<(NonNull<GcHeader>, &'static EphemeronOps)> {
        let tables = tracer.take_ephemeron_tables();
        let liveness = Liveness { heap: self, scope };
        for &(owner, ops) in &tables {
            // SAFETY: as in `settle_ephemerons`; marking is complete, so `liveness` is final.
            unsafe { (ops.sweep)(owner, &liveness) };
        }
        tables
    }

    /// Gives back the pages of the live large buffers past what their owners can still read
    /// (`extents`, the [`Tracer::buffer_extent`] reports of this major cycle's marking): the
    /// greatest extent reported for each. An owner that may still use the whole buffer
    /// reports all of it, so this only trims buffers whose owners all read less (an append
    /// buffer whose latest string died, kept by shorter strings and slices of them).
    fn trim_buffers(&mut self, mut extents: Vec<(usize, usize)>) {
        if extents.is_empty() {
            return;
        }
        extents.sort_unstable();
        let mut released = 0;
        let mut at = 0;
        while let Some(&(addr, _)) = extents.get(at) {
            let mut extent = 0;
            while let Some(&(next, bytes)) = extents.get(at).filter(|entry| entry.0 == addr) {
                debug_assert_eq!(next, addr);
                extent = extent.max(bytes);
                at += 1;
            }
            if self.large.is_marked(addr) == Some(true) {
                released += self.large.trim(addr, GcHeader::SIZE.saturating_add(extent));
            }
        }
        if released != 0 {
            self.note_committed();
        }
    }

    /// Whether the object starting at `addr` is marked (`seen`); addresses outside the heap
    /// count as marked because they are never collected.
    pub(super) fn is_marked(&self, addr: usize) -> bool {
        self.arenas
            .is_marked(addr)
            .or_else(|| self.large.is_marked(addr))
            .unwrap_or(true)
    }

    /// Whether the object starting at `addr` is fully scanned (black: `scanned` in Green Tea
    /// spans, `MARKS` in medium arenas and large objects).
    pub(super) fn is_black(&self, addr: usize) -> bool {
        self.arenas
            .is_black(addr)
            .or_else(|| self.large.is_marked(addr))
            .unwrap_or(true)
    }

    /// Whether the object starting at `addr` survives a collection of `scope` as marking
    /// stands: marked, or old in a minor collection.
    pub(super) fn survives(&self, addr: usize, scope: Scope) -> bool {
        let minor = scope == Scope::Young;
        self.arenas
            .survives(addr, minor)
            .or_else(|| self.large.survives(addr, minor))
            .unwrap_or(true)
    }

    /// Frees every object `scope` frees after running its kind's release function.
    fn sweep(&mut self, scope: Scope) -> Census {
        let poison = self.poisons();
        self.always_poisoned &= poison;
        let kinds = &self.kinds;
        let observer = self.observer;
        let mut released = 0;
        let mut release = |object: NonNull<GcHeader>| {
            if let Some(observer) = observer {
                (observer.freed)(object);
            }
            // SAFETY: the sweep hands each dead object over exactly once, before freeing it.
            released += unsafe { kinds.release(object) };
        };
        let cache_chunks = if self.cyclic_census.is_some() {
            0
        } else {
            self.nursery.bytes / ARENA_SIZE
        };
        let allow_parallel = !self.config.stress && self.observer.is_none();
        let small = self
            .arenas
            .sweep(scope, poison, cache_chunks, allow_parallel, &mut release);
        let large = self.large.sweep(scope, poison, &mut release);
        if scope == Scope::Full {
            // Every survivor is old now, and objects the list held may have died.
            self.held.clear();
        }
        self.stats.external_bytes = self.stats.external_bytes.saturating_sub(released);
        small.plus(large)
    }
}

/// Flags of a young object that becomes old: watched from now on.
const fn promoted(flags: GcFlags) -> GcFlags {
    flags.without(GcFlags::AGED).with(GcFlags::OLD).with(GcFlags::WATCH)
}

/// Flags of a remembered owner once the remembered set is emptied: old and watched again.
const fn rewatch(flags: GcFlags) -> GcFlags {
    flags.without(GcFlags::REMEMBERED).with(GcFlags::WATCH)
}

/// Capacity of the list of objects an aging minor promotes, kept
/// between minors (16 KiB).
const CARRIED_KEPT: usize = 2048;

/// The most objects a minor holds for the next one to rescan (`Heap::held`); past it, it
/// promotes the ordinary survivors it would keep young instead.
const HELD_LIMIT: usize = 4096;

/// The [`HeapStats::pause_histogram`](super::HeapStats::pause_histogram) bucket of `pause`:
/// `floor(log2(microseconds))`, clamped to the bucket range.
fn pause_bucket(pause: Duration) -> usize {
    let micros = pause.as_micros().max(1);
    (micros.ilog2() as usize).min(PAUSE_BUCKETS - 1)
}

/// A conservative root found by the last collection's native-stack scan (debug builds only),
/// so tests can name the word that kept an object alive ([`Heap::conservative_hits`]).
#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug)]
pub struct ConservativeHit {
    /// Address of the stack word, or of its slot in the register spill buffer.
    pub location: usize,
    /// Whether the word came from a spilled callee-saved register.
    pub register: bool,
    /// The word itself.
    pub word: usize,
    /// The object it resolved to.
    pub object: usize,
}

#[cfg(test)]
#[path = "ephemeron_tests.rs"]
mod ephemeron_tests;

#[cfg(test)]
#[path = "buffer_trim_tests.rs"]
mod buffer_trim_tests;

#[cfg(test)]
mod tests {
    use core::hint::black_box;
    use core::num::NonZeroU64;
    use core::ptr::{self, NonNull};
    use core::slice;

    use abi::{GcFlags, GcHeader, Kind, ObjKind, Value};

    use crate::arena::{ARENA_SIZE, POISON};
    use crate::error::{HeapError, VerifyError};
    use crate::heap::{CollectionKind, HeapConfig, Stress};
    use crate::kind::KindOps;
    use crate::size_class::MAX_SMALL_SIZE;
    use crate::test_fixture::{
        Fixture, Holder, NODE, Node, PAIR, Pair, Parked, hide, int, released_nodes, scrub_stack,
        unhide, value,
    };

    use super::MIN_SLICE;

    /// Allocates a pair that nothing refers to and returns its hidden address.
    #[inline(never)]
    fn garbage_pair(fixture: &mut Fixture, size: usize) -> usize {
        let pair = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), size)
            .expect("pair");
        hide(pair.addr().get())
    }

    /// Roots a pair in stack slot 0 and returns its hidden address.
    #[inline(never)]
    fn root_pair(fixture: &mut Fixture, first: Value) -> usize {
        let pair = fixture.pair(first, Value::NONE);
        let roots = fixture.roots();
        roots.stack[0] = value(pair);
        roots.top = 1;
        roots.high_water = 1;
        hide(pair.addr().get())
    }

    /// Allocates two pairs and records the first by an interior raw address and the second as
    /// a NaN-boxed value in the fixture's conservative range; returns both hidden.
    #[inline(never)]
    fn pairs_in_conservative_range(fixture: &mut Fixture) -> (usize, usize) {
        let raw = fixture.pair(int(1), Value::NONE);
        let boxed = fixture.pair(int(2), Value::NONE);
        let words = vec![raw.addr().get() + 8, value(boxed).to_bits() as usize];
        fixture.roots().conservative = words;
        (hide(raw.addr().get()), hide(boxed.addr().get()))
    }

    #[test]
    fn a_conservative_range_keeps_what_its_words_point_into() {
        let mut fixture = Fixture::small();
        let (raw, boxed) = pairs_in_conservative_range(&mut fixture);
        collect(&mut fixture);
        assert_eq!(first_of(&fixture, raw), int(1));
        assert_eq!(first_of(&fixture, boxed), int(2));
        fixture.roots().conservative.clear();
        collect(&mut fixture);
        assert_reclaimed(&fixture, raw);
        assert_reclaimed(&fixture, boxed);
    }

    /// Parks two more mutators: one holds a fresh pair in its saved value stack, the other a
    /// fresh pair's interior address on its native stack. Returns both pairs hidden.
    #[inline(never)]
    fn two_parked_mutators(fixture: &mut Fixture) -> (usize, usize) {
        let precise = fixture.pair(int(1), Value::NONE);
        let native = fixture.pair(int(2), Value::NONE);
        fixture.roots().parked = vec![
            Parked {
                stack: vec![value(precise)],
                native: Vec::new(),
            },
            Parked {
                stack: Vec::new(),
                native: vec![native.addr().get() + 8],
            },
        ];
        (hide(precise.addr().get()), hide(native.addr().get()))
    }

    #[test]
    fn every_parked_mutator_is_a_root_in_minors_and_majors() {
        let mut fixture = Fixture::small();
        let (precise, native) = two_parked_mutators(&mut fixture);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, precise) && is_old(&fixture, native));
        collect(&mut fixture);
        assert_eq!(first_of(&fixture, precise), int(1));
        assert_eq!(first_of(&fixture, native), int(2));
        // The first parked thread exits: its roots go with it.
        fixture.roots().parked.remove(0);
        collect(&mut fixture);
        assert_reclaimed(&fixture, precise);
        assert_eq!(first_of(&fixture, native), int(2));
        fixture.roots().parked.clear();
        collect(&mut fixture);
        assert_reclaimed(&fixture, native);
    }

    /// Parks a mutator whose saved stack holds a fresh pair; returns the pair hidden.
    #[inline(never)]
    fn park_fresh_pair(fixture: &mut Fixture) -> usize {
        let pair = fixture.pair(int(7), Value::NONE);
        fixture.roots().parked = vec![Parked {
            stack: vec![value(pair)],
            native: Vec::new(),
        }];
        hide(pair.addr().get())
    }

    #[test]
    fn the_final_remark_rescans_every_parked_mutator() {
        let mut fixture = Fixture::small();
        root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        mark_to_completion(&mut fixture);
        assert!(fixture.heap.marking);
        // Another thread ran between slices and parked again: stack stores have no barrier.
        let stored = park_fresh_pair(&mut fixture);
        assert_eq!(fixture.heap.verify(), Ok(()));
        finish_cycle(&mut fixture);
        assert!(!fixture.heap.marking);
        assert_eq!(first_of(&fixture, stored), int(7));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Clears the dead stack below the caller, then collects. Tests keep only hidden
    /// addresses in their own frames and reveal them only inside `#[inline(never)]` helpers
    /// that have returned by now, so no stale word of theirs can act as a conservative root.
    #[inline(never)]
    fn collect(fixture: &mut Fixture) {
        scrub_stack();
        fixture.heap.collect();
    }

    /// The first field of the pair hidden as `hidden`, which must be allocated.
    #[inline(never)]
    fn first_of(fixture: &Fixture, hidden: usize) -> Value {
        let pair = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        let pair = pair.cast::<Pair>();
        // SAFETY: the pair is allocated.
        let pair = unsafe { pair.as_ref() };
        assert_eq!(pair.header.kind(), PAIR);
        pair.first
    }

    /// Asserts that the object hidden as `hidden` was reclaimed, naming the conservative
    /// roots that kept it alive if it was not.
    #[inline(never)]
    fn assert_reclaimed(fixture: &Fixture, hidden: usize) {
        #[cfg(not(debug_assertions))]
        let retainers: [String; 0] = [];
        #[cfg(debug_assertions)]
        let retainers: Vec<String> = fixture
            .heap
            .conservative_hits
            .iter()
            .filter(|hit| hide(hit.object) == hidden)
            .map(|hit| {
                let place = if hit.register {
                    "spilled register"
                } else {
                    "stack word"
                };
                format!("{place} {:#x} at {:#x}", hit.word, hit.location)
            })
            .collect();
        assert!(
            fixture.heap.object_containing(unhide(hidden)).is_none(),
            "object {:#x} survived; conservative roots: {retainers:?}",
            unhide(hidden)
        );
    }

    #[test]
    fn stack_roots_survive_and_garbage_slots_are_reused() {
        let mut fixture = Fixture::small();
        let rooted = root_pair(&mut fixture, int(1));
        let garbage = garbage_pair(&mut fixture, size_of::<Pair>());
        collect(&mut fixture);
        assert_eq!(first_of(&fixture, rooted), int(1));
        assert_reclaimed(&fixture, garbage);
        assert_eq!(fixture.heap.stats().live_objects, 1);
        let reused = fixture.pair(int(2), int(3));
        assert_eq!(
            hide(reused.addr().get()),
            garbage,
            "the freed slot is handed out again"
        );
        assert_eq!(first_of(&fixture, garbage), int(2));
    }

    /// Allocates two large pairs, roots only the first, and returns both addresses hidden.
    #[inline(never)]
    fn large_pairs(fixture: &mut Fixture) -> (usize, usize) {
        let size = MAX_SMALL_SIZE + 1;
        let rooted = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), size)
            .expect("large pair");
        fixture.roots().extra.push(value(rooted));
        (hide(rooted.addr().get()), garbage_pair(fixture, size))
    }

    #[test]
    fn large_objects_are_swept_like_small_ones() {
        let mut fixture = Fixture::small();
        let (rooted, garbage) = large_pairs(&mut fixture);
        // Scrub here, before calling collect can reuse any of the dead setup frames.
        scrub_stack();
        fixture.heap.collect();
        assert!(fixture.heap.is_allocated_at(unhide(rooted)));
        assert_reclaimed(&fixture, garbage);
        assert_eq!(fixture.heap.stats().live_objects, 1);
    }

    /// Builds a two-pair cycle rooted from stack slot 0 and returns the hidden addresses.
    #[inline(never)]
    fn rooted_cycle(fixture: &mut Fixture) -> (usize, usize) {
        let a = fixture.pair(int(1), Value::NONE);
        let b = fixture.pair(int(2), value(a));
        fixture.heap.barrier(a.cast());
        // SAFETY: `a` is allocated and nothing else refers to its fields.
        unsafe {
            (*a.as_ptr()).second = value(b);
        }
        let roots = fixture.roots();
        roots.stack[0] = value(a);
        roots.top = 1;
        roots.high_water = 1;
        (hide(a.addr().get()), hide(b.addr().get()))
    }

    #[test]
    fn an_unreachable_cycle_is_reclaimed() {
        let mut fixture = Fixture::small();
        let (a, b) = rooted_cycle(&mut fixture);
        collect(&mut fixture);
        assert_eq!(first_of(&fixture, a), int(1));
        assert_eq!(first_of(&fixture, b), int(2));
        fixture.roots().top = 0;
        collect(&mut fixture);
        assert_reclaimed(&fixture, a);
        assert_reclaimed(&fixture, b);
        assert_eq!(
            fixture.roots().stack[0],
            Value::NONE,
            "the dead stack slot is cleared"
        );
        assert_eq!(fixture.heap.stats().live_objects, 0);
    }

    #[test]
    fn an_ordinary_collection_at_a_floor_ignores_saveall() {
        let mut fixture = Fixture::small();
        let (a, b) = rooted_cycle(&mut fixture);
        fixture.roots().top = 0;
        fixture.heap.set_save_cyclic_garbage(true);

        let floor = crate::NativeFloor::capture();
        scrub_stack();
        // SAFETY: no live heap references exist below this snapshot. The test only
        // keeps hidden addresses of the cycle, which is no longer in the value stack.
        unsafe { fixture.heap.collect_at_native_floor(floor.address()) };
        black_box(&floor);

        assert_reclaimed(&fixture, a);
        assert_reclaimed(&fixture, b);
        assert!(fixture.heap.take_saved_garbage().is_empty());
        assert!(fixture.heap.native_floor.is_none());
    }

    #[test]
    fn objects_held_only_by_native_locals_survive() {
        let mut fixture = Fixture::small();
        let raw = black_box(fixture.pair(int(7), Value::NONE));
        let boxed = black_box(value(fixture.pair(int(8), Value::NONE)));
        let third = fixture.pair(int(9), Value::NONE);
        let interior = black_box(third.cast::<u8>().as_ptr().wrapping_add(20));
        fixture.heap.collect();
        assert_eq!(fixture.heap.stats().live_objects, 3);
        assert_eq!(first_of(&fixture, hide(raw.addr().get())), int(7));
        assert_eq!(first_of(&fixture, hide(boxed.addr())), int(8));
        assert_eq!(first_of(&fixture, hide(interior.addr())), int(9));
        black_box((raw, boxed, interior));
    }

    /// Fills the stack with a kept pair below `top` and a stale pair above it; returns the
    /// hidden addresses of both.
    #[inline(never)]
    fn stack_with_stale_slots(fixture: &mut Fixture) -> (usize, usize) {
        let kept = fixture.pair(int(1), Value::NONE);
        let stale = fixture.pair(int(2), Value::NONE);
        let roots = fixture.roots();
        let slots = [
            value(kept),
            int(5),
            value(stale),
            int(6),
            Value::TRUE,
            int(99),
        ];
        roots.stack[..6].copy_from_slice(&slots);
        roots.top = 2;
        roots.high_water = 5;
        (hide(kept.addr().get()), hide(stale.addr().get()))
    }

    #[test]
    fn slots_between_top_and_high_water_become_none() {
        let mut fixture = Fixture::small();
        let (kept, stale) = stack_with_stale_slots(&mut fixture);
        collect(&mut fixture);
        let stack = &fixture.roots().stack;
        assert_eq!(hide(stack[0].addr()), kept);
        assert_eq!(stack[1], int(5));
        assert_eq!(stack[2..5], [Value::NONE; 3]);
        assert_eq!(stack[5], int(99), "slots above high_water are not touched");
        assert_eq!(first_of(&fixture, kept), int(1));
        assert_reclaimed(&fixture, stale);
    }

    /// Roots one pair, and lists it and an unrooted pair in the weak table; returns their
    /// hidden addresses.
    #[inline(never)]
    fn weak_entries(fixture: &mut Fixture) -> (usize, usize) {
        let live = fixture.pair(int(10), Value::NONE);
        let dead = fixture.pair(int(20), Value::NONE);
        let roots = fixture.roots();
        roots.extra.push(value(live));
        roots.weak = vec![value(live), value(dead)];
        (hide(live.addr().get()), hide(dead.addr().get()))
    }

    #[test]
    fn weak_hooks_see_dead_objects_before_they_are_freed() {
        let mut fixture = Fixture::small();
        let (live, dead) = weak_entries(&mut fixture);
        collect(&mut fixture);
        let roots = fixture.roots();
        let seen: Vec<_> = roots
            .weak_seen
            .iter()
            .map(|&(addr, is_live, first)| (hide(addr), is_live, first))
            .collect();
        assert_eq!(seen, [(live, true, int(10)), (dead, false, int(20))]);
        assert_eq!(roots.weak.len(), 1);
        assert_eq!(hide(roots.weak[0].addr()), live);
        assert_reclaimed(&fixture, dead);
        assert_eq!(first_of(&fixture, live), int(10));
    }

    /// Allocates `count` nodes with buffers of 100, 101, … bytes, rooting the first `rooted`.
    #[inline(never)]
    fn nodes(fixture: &mut Fixture, count: usize, rooted: usize) {
        for i in 0..count {
            let node = fixture.node(Value::NONE, 100 + i);
            if i < rooted {
                fixture.roots().extra.push(value(node));
            }
        }
    }

    #[test]
    fn external_buffers_are_released_exactly_once() {
        let before = released_nodes();
        let mut fixture = Fixture::small();
        nodes(&mut fixture, 10, 4);
        assert_eq!(
            fixture.heap.stats().external_bytes,
            (100..110).sum::<usize>()
        );
        collect(&mut fixture);
        assert_eq!(released_nodes() - before, 6);
        assert_eq!(fixture.heap.stats().external_bytes, 100 + 101 + 102 + 103);
        collect(&mut fixture);
        assert_eq!(
            released_nodes() - before,
            6,
            "a second collection releases nothing more"
        );
        let survivor = fixture.roots().extra[0];
        let node = fixture
            .heap
            .object_containing(survivor.addr())
            .expect("allocated");
        // SAFETY: the node is allocated.
        let node = unsafe { node.cast::<Node>().as_ref() };
        assert_eq!((node.header.kind(), node.len), (NODE, 100));
        drop(fixture);
        assert_eq!(
            released_nodes() - before,
            10,
            "dropping the heap releases the survivors"
        );
    }

    #[test]
    fn a_million_node_list_marks_without_recursion() {
        const LENGTH: i64 = 1_000_000;
        let config = HeapConfig {
            reserve_bytes: 1024 * ARENA_SIZE,
            ..HeapConfig::default()
        };
        let mut fixture = Fixture::new(config);
        fixture.roots().top = 1;
        fixture.roots().high_water = 1;
        for i in 0..LENGTH {
            let head = fixture.roots().stack[0];
            let node = fixture.pair(int(i), head);
            fixture.roots().stack[0] = value(node);
        }
        fixture.heap.collect();
        let stats = fixture.heap.stats();
        assert!(
            stats.collections >= 2,
            "the budget triggered collections while building"
        );
        assert!(stats.live_objects >= LENGTH as usize);
        let mut cursor = fixture.roots().stack[0];
        let mut expected = LENGTH;
        while cursor.is_heap() {
            expected -= 1;
            // SAFETY: every node of the rooted list survived.
            let pair = unsafe { &*cursor.as_ptr::<Pair>() };
            assert_eq!(pair.first, int(expected));
            cursor = pair.second;
        }
        assert_eq!(expected, 0, "the whole list survived");
    }

    #[test]
    fn exceeding_the_budget_collects() {
        let config = HeapConfig {
            reserve_bytes: 16 * ARENA_SIZE,
            budget_bytes: 1024,
            max_budget_bytes: 1024,
            ..HeapConfig::default()
        };
        let mut fixture = Fixture::new(config);
        for _ in 0..100 {
            fixture.pair(int(0), Value::NONE);
        }
        assert!(fixture.heap.stats().collections >= 2);
        assert_eq!(fixture.heap.stats().objects_allocated, 100);
    }

    /// The start-up nursery spares the first nursery's allocation a collection; from the
    /// first collection on, the ordinary budget paces collections again.
    #[test]
    fn startup_nursery_holds_until_the_first_collection() {
        let mut fixture = Fixture::new(HeapConfig {
            reserve_bytes: 16 * ARENA_SIZE,
            budget_bytes: 1024,
            max_budget_bytes: 4096,
            ..HeapConfig::default()
        });
        fixture.heap.set_startup_nursery(64 << 10);
        while fixture.heap.stats().bytes_allocated < 32 << 10 {
            fixture.pair(int(0), Value::NONE);
        }
        assert_eq!(fixture.heap.stats().collections, 0);
        fixture.heap.collect();
        let start = fixture.heap.stats().bytes_allocated;
        while fixture.heap.stats().bytes_allocated - start < 32 << 10 {
            fixture.pair(int(0), Value::NONE);
        }
        assert!(fixture.heap.stats().minor_collections >= 2);
    }

    #[test]
    fn gc_at_collects_once_at_the_absolute_allocation() {
        let ordinal = NonZeroU64::new(5).expect("positive ordinal");
        let mut fixture = Fixture::new(HeapConfig {
            reserve_bytes: 16 * ARENA_SIZE,
            budget_bytes: 1,
            collect_at: Some(ordinal),
            ..HeapConfig::default()
        });
        fixture.heap.set_allocation_threshold(1);
        fixture.pair(Value::NONE, Value::NONE);
        assert_eq!(fixture.heap.stats().collections, 0);

        fixture.heap.collect();
        fixture.heap.set_automatic_collection(false);
        fixture.pair(Value::NONE, Value::NONE);
        garbage_pair(&mut fixture, MAX_SMALL_SIZE + 1);
        fixture.pair(Value::NONE, Value::NONE);
        assert_eq!(fixture.heap.stats().objects_allocated, 4);
        assert_eq!(fixture.heap.stats().collections, 1);
        assert_eq!(fixture.heap.collect_at_status(), Some((ordinal, false)));

        fixture.pair(Value::NONE, Value::NONE);
        assert_eq!(fixture.heap.stats().major_collections, 2);
        assert_eq!(fixture.heap.collect_at_status(), Some((ordinal, true)));
        assert_eq!(fixture.heap.allocations_since_collection(), 1);

        fixture.heap.set_automatic_collection(true);
        fixture.heap.set_stress(Stress::On);
        for _ in 0..3 {
            fixture.pair(Value::NONE, Value::NONE);
        }
        assert_eq!(fixture.heap.stats().collections, 2);
        assert_eq!(fixture.heap.stats().objects_allocated, 8);
    }

    #[test]
    fn gc_at_caps_a_multiword_allocation_grant() {
        let ordinal = NonZeroU64::new(67).expect("positive ordinal");
        let mut fixture = Fixture::new(HeapConfig {
            budget_bytes: 2 << 20,
            collect_at: Some(ordinal),
            ..HeapConfig::default()
        });
        for _ in 0..66 {
            fixture.pair(Value::NONE, Value::NONE);
        }
        assert_eq!(fixture.heap.stats().objects_allocated, 66);
        assert_eq!(fixture.heap.collect_at_status(), Some((ordinal, false)));
        fixture.pair(Value::NONE, Value::NONE);
        assert_eq!(fixture.heap.stats().objects_allocated, 67);
        assert_eq!(fixture.heap.stats().major_collections, 1);
        assert_eq!(fixture.heap.collect_at_status(), Some((ordinal, true)));
    }

    #[test]
    fn stress_mode_collects_at_every_allocation() {
        let config = HeapConfig {
            reserve_bytes: 16 * ARENA_SIZE,
            stress: true,
            ..HeapConfig::default()
        };
        let mut fixture = Fixture::new(config);
        fixture.roots().top = 1;
        fixture.roots().high_water = 1;
        for i in 0..200 {
            let head = fixture.roots().stack[0];
            let node = fixture.pair(int(i), head);
            fixture.roots().stack[0] = value(node);
        }
        let stats = fixture.heap.stats();
        assert_eq!(stats.minor_collections + stats.mark_slices, 200);
        assert!(
            stats.major_collections > 0,
            "every eighth minor starts a major cycle"
        );
        assert!(stats.max_pause >= stats.last_pause && stats.total_pause >= stats.max_pause);
        let mut cursor = fixture.roots().stack[0];
        let mut length = 0;
        while cursor.is_heap() {
            length += 1;
            // SAFETY: every node of the rooted list survived.
            cursor = unsafe { (*cursor.as_ptr::<Pair>()).second };
        }
        assert_eq!(length, 200);
        assert_eq!(
            stats.pause_histogram.iter().sum::<u64>(),
            200,
            "every pause is binned"
        );
    }

    #[test]
    fn stress_mode_switches_at_run_time() {
        let mut fixture = Fixture::small();
        assert_eq!(fixture.heap.stress(), Stress::Off);
        fixture.pair(int(0), Value::NONE);
        assert_eq!(fixture.heap.stats().collections, 0);
        fixture.heap.set_stress(Stress::On);
        assert_eq!(fixture.heap.stress(), Stress::On);
        for _ in 0..3 {
            fixture.pair(int(0), Value::NONE);
        }
        assert_eq!(fixture.heap.stats().collections, 3);
        fixture.heap.set_stress(Stress::Off);
        for _ in 0..3 {
            fixture.pair(int(0), Value::NONE);
        }
        assert_eq!(
            fixture.heap.stats().collections,
            3,
            "the normal budget is back"
        );
    }

    #[test]
    fn a_full_reservation_collects_then_reports_exhaustion() {
        let config = HeapConfig {
            reserve_bytes: ARENA_SIZE,
            ..HeapConfig::default()
        };
        let mut fixture = Fixture::new(config);
        for _ in 0..ARENA_SIZE / MAX_SMALL_SIZE {
            let pair = fixture
                .heap
                .alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE)
                .expect("pair");
            fixture.roots().extra.push(value(pair));
        }
        let collections = fixture.heap.stats().collections;
        let full = fixture.heap.alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE);
        assert_eq!(
            full,
            Err(HeapError::ReservationFull {
                reserved: ARENA_SIZE
            })
        );
        assert_eq!(fixture.heap.stats().collections, collections + 1);
        let large = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE + 1);
        assert!(large.is_ok(), "large objects do not use arenas");
    }

    /// Fills the single arena of `fixture` with unreachable pairs.
    #[inline(never)]
    fn fill_with_garbage(fixture: &mut Fixture) {
        for _ in 0..ARENA_SIZE / MAX_SMALL_SIZE {
            garbage_pair(fixture, MAX_SMALL_SIZE);
        }
    }

    #[test]
    fn a_full_reservation_is_relieved_by_collecting_garbage() {
        let config = HeapConfig {
            reserve_bytes: ARENA_SIZE,
            ..HeapConfig::default()
        };
        let mut fixture = Fixture::new(config);
        fill_with_garbage(&mut fixture);
        scrub_stack();
        let pair = fixture.heap.alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE);
        assert!(pair.is_ok(), "collecting freed room in the full arena");
        assert_eq!(fixture.heap.stats().collections, 1);
    }

    /// Allocates three unreachable pairs.
    #[inline(never)]
    fn three_garbage_pairs(fixture: &mut Fixture) {
        for _ in 0..3 {
            garbage_pair(fixture, size_of::<Pair>());
        }
    }

    #[test]
    fn collections_count_what_they_free_and_notify_the_embedder() {
        let mut fixture = Fixture::small();
        root_pair(&mut fixture, int(1));
        three_garbage_pairs(&mut fixture);
        collect(&mut fixture);
        let stats = fixture.heap.stats();
        assert_eq!((stats.collections, stats.objects_collected), (1, 3));
        // A pair is 32 bytes, exactly a size class.
        assert_eq!(stats.bytes_collected, 3 * size_of::<Pair>() as u64);
        assert_eq!(fixture.heap.allocations_since_collection(), 0);
        assert_eq!(fixture.heap.bytes_since_collection(), 0);
        collect(&mut fixture);
        assert_eq!(fixture.roots().finished, [(1, 3), (2, 3)]);
    }

    /// Builds `a -> b` with nothing referring to `a`, and returns both hidden.
    #[inline(never)]
    fn unrooted_chain(fixture: &mut Fixture) -> (usize, usize) {
        let b = fixture.pair(int(2), Value::NONE);
        let a = fixture.pair(int(1), value(b));
        (hide(a.addr().get()), hide(b.addr().get()))
    }

    #[test]
    fn frozen_objects_and_their_referents_survive_until_unfrozen() {
        let mut fixture = Fixture::small();
        let (a, b) = unrooted_chain(&mut fixture);
        fixture.heap.freeze();
        assert_eq!(fixture.heap.frozen_objects(), 2);
        let later = garbage_pair(&mut fixture, size_of::<Pair>());
        collect(&mut fixture);
        assert_eq!(first_of(&fixture, a), int(1));
        assert_eq!(first_of(&fixture, b), int(2));
        assert_reclaimed(&fixture, later);
        assert_eq!(fixture.heap.frozen_objects(), 2);
        assert_eq!(fixture.heap.verify(), Ok(()));
        fixture.heap.unfreeze();
        assert_eq!(fixture.heap.frozen_objects(), 0);
        collect(&mut fixture);
        assert_reclaimed(&fixture, a);
        assert_reclaimed(&fixture, b);
    }

    /// Whether the object hidden as `hidden` is frozen.
    #[inline(never)]
    fn is_frozen(fixture: &Fixture, hidden: usize) -> bool {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        fixture.heap.is_frozen(object)
    }

    #[test]
    fn is_frozen_reports_exactly_the_objects_the_last_freeze_covered() {
        let mut fixture = Fixture::small();
        let before = mixed_objects(&mut fixture);
        fixture.heap.freeze();
        let after = mixed_objects(&mut fixture);
        for hidden in before {
            assert!(is_frozen(&fixture, hidden), "{:#x}", unhide(hidden));
        }
        for hidden in after {
            assert!(!is_frozen(&fixture, hidden), "{:#x}", unhide(hidden));
        }
        fixture.heap.unfreeze();
        for hidden in before {
            assert!(!is_frozen(&fixture, hidden), "{:#x}", unhide(hidden));
        }
    }

    #[test]
    #[should_panic(expected = "is not the start of an allocated object")]
    fn is_frozen_rejects_interior_pointers() {
        let mut fixture = Fixture::small();
        let pair = fixture.pair(int(1), Value::NONE);
        fixture.heap.freeze();
        let inside = pair
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(16)
            .cast::<GcHeader>();
        fixture
            .heap
            .is_frozen(NonNull::new(inside).expect("non-null"));
    }

    /// Allocates a small pair, a node and a large pair, rooted, and returns them hidden.
    #[inline(never)]
    fn mixed_objects(fixture: &mut Fixture) -> [usize; 3] {
        let pair = fixture.pair(int(1), Value::NONE);
        let node = fixture.node(value(pair), 8);
        let large = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE + 1)
            .expect("large pair");
        let objects = [value(pair), value(node), value(large)];
        fixture.roots().extra.extend(objects);
        objects.map(|object| hide(object.addr()))
    }

    #[test]
    fn visit_objects_sees_every_allocated_object_once() {
        let mut fixture = Fixture::small();
        let mut expected = mixed_objects(&mut fixture).to_vec();
        let mut seen = Vec::new();
        fixture
            .heap
            .visit_objects(|object| seen.push(hide(object.addr().get())));
        expected.sort_unstable();
        seen.sort_unstable();
        assert_eq!(seen, expected);
    }

    /// Builds a pair `a`, a pair `b = (a, a)`, a node `n -> b` and a pair `c` whose second
    /// field points inside `a`; returns them hidden.
    #[inline(never)]
    fn referent_graph(fixture: &mut Fixture) -> [usize; 4] {
        let a = fixture.pair(int(1), Value::NONE);
        let b = fixture.pair(value(a), value(a));
        let n = fixture.node(value(b), 8);
        let inside_a = a.cast::<u8>().as_ptr().wrapping_add(16);
        let c = fixture.pair(value(b), Value::heap(Kind::Obj, inside_a));
        let objects = [value(a), value(b), value(n), value(c)];
        fixture.roots().extra.extend(objects);
        objects.map(|object| hide(object.addr()))
    }

    /// The hidden referents of the object hidden as `hidden`, in visiting order.
    #[inline(never)]
    fn referents_of(fixture: &Fixture, hidden: usize) -> Vec<usize> {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        let mut referents = Vec::new();
        fixture.heap.visit_referents(object, |referent| {
            referents.push(hide(referent.addr().get()));
        });
        referents
    }

    #[test]
    fn visit_referents_reports_heap_references_in_trace_order() {
        let mut fixture = Fixture::small();
        let [a, b, n, c] = referent_graph(&mut fixture);
        assert!(referents_of(&fixture, a).is_empty());
        assert_eq!(referents_of(&fixture, b), [a, a]);
        assert_eq!(referents_of(&fixture, n), [b]);
        assert_eq!(
            referents_of(&fixture, c),
            [b],
            "a pointer into the middle of an object is skipped"
        );
    }

    #[test]
    #[should_panic(expected = "is not the start of an allocated object")]
    fn visit_referents_rejects_interior_pointers() {
        let mut fixture = Fixture::small();
        let pair = fixture.pair(int(1), Value::NONE);
        let inside = pair
            .cast::<u8>()
            .as_ptr()
            .wrapping_add(16)
            .cast::<GcHeader>();
        fixture
            .heap
            .visit_referents(NonNull::new(inside).expect("non-null"), |_| {});
    }

    /// Clears the dead stack below the caller, then runs a minor collection.
    #[inline(never)]
    fn collect_young(fixture: &mut Fixture) {
        scrub_stack();
        fixture.heap.collect_young();
    }

    /// Whether the object hidden as `hidden` is old.
    #[inline(never)]
    fn is_old(fixture: &Fixture, hidden: usize) -> bool {
        fixture.heap.is_old(unhide(hidden))
    }

    /// The collector flags of the allocated object hidden as `hidden`.
    #[inline(never)]
    fn flags_of(fixture: &Fixture, hidden: usize) -> GcFlags {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        // SAFETY: the object is allocated.
        unsafe { object.as_ref() }.flags()
    }

    /// The collector flags of an object promoted by a collection.
    const PROMOTED: GcFlags = GcFlags::OLD.with(GcFlags::WATCH);

    /// Whether each allocated object of `hidden` is old, with its collector flags.
    #[inline(never)]
    fn ages<const N: usize>(fixture: &Fixture, hidden: [usize; N]) -> [(bool, GcFlags); N] {
        hidden.map(|hidden| (is_old(fixture, hidden), flags_of(fixture, hidden)))
    }

    /// How a test store into a heap object treats the write barrier.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Store {
        /// Calls the barrier, as rule G3 requires.
        Barriered,
        /// Skips it, as a buggy store path would.
        Raw,
    }

    /// Allocates a pair `(42, None)` and stores it into the second field of the pair hidden
    /// as `owner`; returns the new pair hidden.
    #[inline(never)]
    fn store_new_pair(fixture: &mut Fixture, owner: usize, store: Store) -> usize {
        let young = fixture.pair(int(42), Value::NONE);
        let owner = fixture
            .heap
            .object_containing(unhide(owner))
            .expect("allocated");
        // SAFETY: the owner is an allocated pair and nothing else refers to its fields.
        unsafe {
            (*owner.cast::<Pair>().as_ptr()).second = value(young);
        }
        if store == Store::Barriered {
            fixture.heap.barrier(owner);
        }
        hide(young.addr().get())
    }

    /// The pair has no heap edges; certify its initialized, immediate-only payload.
    #[inline(never)]
    fn certify_test_leaf(fixture: &Fixture, hidden: usize) {
        let mut object = fixture.heap.object_containing(unhide(hidden)).expect("leaf");
        // SAFETY: the tests construct these pairs with immediate-only fields and do
        // not mutate their payload afterward. The collector owns the flags.
        unsafe { object.as_mut() }.set_flags(GcFlags::NO_FIELDS);
    }

    /// The flags on a certified leaf immediately after promotion.
    const PROMOTED_LEAF: GcFlags = PROMOTED.with(GcFlags::NO_FIELDS);
    /// The flags on a certified leaf after its first minor survival.
    const AGED_LEAF: GcFlags = GcFlags::AGED.with(GcFlags::NO_FIELDS);

    #[test]
    fn a_stably_rooted_arena_survivor_promotes_on_its_second_minor() {
        let mut fixture = Fixture::small();
        fixture.heap.arena_aging = Some(true);
        let rooted = root_pair(&mut fixture, int(13));
        certify_test_leaf(&fixture, rooted);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [rooted]), [(false, AGED_LEAF)]);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [rooted]), [(true, PROMOTED_LEAF)]);
        assert_eq!(first_of(&fixture, rooted), int(13));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Records a stack value as weak without leaving it in the test's native registers.
    #[inline(never)]
    fn watch_stack_leaf(fixture: &mut Fixture) {
        let roots = fixture.roots();
        roots.weak.push(roots.stack[0]);
    }

    /// Compares the weak entry without spilling the raw target address into the caller.
    #[inline(never)]
    fn expect_weak_leaf(fixture: &mut Fixture, leaf: usize, live: bool) {
        assert_eq!(fixture.roots().weak_seen, [(unhide(leaf), live, int(13))]);
    }

    #[test]
    fn a_weak_entry_clears_when_an_aged_leaf_dies_in_the_next_minor() {
        let mut fixture = Fixture::small();
        fixture.heap.arena_aging = Some(true);
        let leaf = root_pair(&mut fixture, int(13));
        certify_test_leaf(&fixture, leaf);
        watch_stack_leaf(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [leaf]), [(false, AGED_LEAF)]);
        expect_weak_leaf(&mut fixture, leaf, true);
        let roots = fixture.roots();
        roots.weak_seen.clear();
        roots.stack[0] = Value::NONE;
        collect_young(&mut fixture);
        expect_weak_leaf(&mut fixture, leaf, false);
        assert!(fixture.roots().weak.is_empty());
        assert_reclaimed(&fixture, leaf);
    }

    #[test]
    fn a_registered_leaf_promotes_on_its_first_minor() {
        let mut fixture = Fixture::small();
        fixture.heap.arena_aging = Some(true);
        let leaf = root_pair(&mut fixture, int(13));
        certify_test_leaf(&fixture, leaf);
        register_finalizer(&mut fixture, leaf);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [leaf]), [(true, PROMOTED_LEAF)]);
        fixture.roots().stack[0] = Value::NONE;
        collect(&mut fixture);
        assert_eq!(pop_finalizer(&mut fixture), Some(leaf));
    }

    #[test]
    fn a_traced_owner_promotes_even_when_its_leaf_target_ages() {
        let mut fixture = Fixture::small();
        fixture.heap.arena_aging = Some(true);
        let owner = root_pair(&mut fixture, int(13));
        let leaf = store_new_pair(&mut fixture, owner, Store::Barriered);
        certify_test_leaf(&fixture, leaf);
        collect_young(&mut fixture);
        // A weak-reference table relies on this immediate promotion of traced
        // owners. Retaining them would let a later minor free one unreported.
        assert_eq!(ages(&fixture, [owner, leaf]), [(true, PROMOTED), (false, AGED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect(&mut fixture);
        assert_eq!(ages(&fixture, [leaf]), [(true, PROMOTED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn a_major_promotes_an_aged_arena_survivor_without_carrying_its_age_bit() {
        let mut fixture = Fixture::small();
        fixture.heap.arena_aging = Some(true);
        let rooted = root_pair(&mut fixture, int(13));
        certify_test_leaf(&fixture, rooted);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [rooted]), [(false, AGED_LEAF)]);
        collect(&mut fixture);
        assert_eq!(ages(&fixture, [rooted]), [(true, PROMOTED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn a_whole_remembered_owner_keeps_its_aged_target_for_the_next_minor() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        fixture.heap.arena_aging = Some(true);
        let child = store_new_pair(&mut fixture, owner, Store::Barriered);
        certify_test_leaf(&fixture, child);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [child]), [(false, AGED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [child]), [(true, PROMOTED_LEAF)]);
        assert_eq!(first_of(&fixture, child), int(42));
    }

    #[test]
    fn a_held_owner_that_is_written_again_is_replayed_once() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        fixture.heap.arena_aging = Some(true);
        for _ in 0..4 {
            let child = store_new_pair(&mut fixture, owner, Store::Barriered);
            certify_test_leaf(&fixture, child);
            collect_young(&mut fixture);
            assert_eq!(ages(&fixture, [child]), [(false, AGED_LEAF)]);
        }
        let owner = fixture.heap.object_containing(unhide(owner)).expect("owner");
        assert_eq!(fixture.heap.held, [owner]);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Writes a small object only through a cached indexed store; hides it from the stack.
    #[inline(never)]
    fn store_aged_pair_on_card(fixture: &mut Fixture, owner: NonNull<Holder>, at: usize) -> usize {
        let pair = fixture.pair(int(23), Value::NONE);
        // SAFETY: the owner is a rooted holder and the slot lies in its initialized buffer.
        unsafe {
            let holder = owner.as_ref();
            holder.items.add(at).write(value(pair));
            super::Heap::barrier_cached_for(owner.cast(), holder.len, at..at + 1, || &fixture.heap);
        }
        let hidden = hide(pair.addr().get());
        certify_test_leaf(fixture, hidden);
        hidden
    }

    #[test]
    fn a_retained_card_rescans_aged_targets_and_can_cache_new_stores() {
        let mut fixture = Fixture::small();
        let owner = fixture.holder(&vec![Value::NONE; 4096]);
        fixture.roots().extra.push(value(owner));
        collect(&mut fixture);
        fixture.heap.arena_aging = Some(true);
        let first = store_aged_pair_on_card(&mut fixture, owner, 3002);
        let same_card = store_aged_pair_on_card(&mut fixture, owner, 3003);
        assert!(fixture.heap.remembered.borrow().is_empty());
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [first, same_card]), [(false, AGED_LEAF); 2]);
        assert_eq!(fixture.heap.verify(), Ok(()));
        let new = store_aged_pair_on_card(&mut fixture, owner, 3004);
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [first, same_card]), [(true, PROMOTED_LEAF); 2]);
        assert_eq!(ages(&fixture, [new]), [(false, AGED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(ages(&fixture, [new]), [(true, PROMOTED_LEAF)]);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn minor_collections_free_young_garbage_and_promote_survivors() {
        let mut fixture = Fixture::small();
        let rooted = root_pair(&mut fixture, int(1));
        let garbage = garbage_pair(&mut fixture, size_of::<Pair>());
        collect_young(&mut fixture);
        let stats = fixture.heap.stats();
        assert_eq!((stats.minor_collections, stats.major_collections), (1, 0));
        assert_eq!((stats.objects_collected, stats.promoted_objects), (1, 1));
        assert_reclaimed(&fixture, garbage);
        assert_eq!(first_of(&fixture, rooted), int(1));
        assert!(is_old(&fixture, rooted));
        assert_eq!(
            flags_of(&fixture, rooted),
            GcFlags::OLD.with(GcFlags::WATCH)
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Allocates a large buffer and roots it in stack slot `slot`; returns it hidden.
    #[inline(never)]
    fn root_large_buffer(fixture: &mut Fixture, slot: usize) -> usize {
        let data = fixture.heap.alloc_buffer(16 << 10).expect("buffer");
        // SAFETY: a buffer's header precedes its data in the same allocation.
        let header = unsafe { data.sub(GcHeader::SIZE) }.cast::<GcHeader>();
        let roots = fixture.roots();
        roots.stack[slot] = value(header);
        roots.top = roots.top.max(slot + 1);
        roots.high_water = roots.top;
        hide(header.addr().get())
    }

    /// A large buffer alive at a minor is promoted by it, whether only roots or a heap
    /// object reach it; one nothing reaches is freed.
    #[test]
    fn large_buffers_alive_at_a_minor_are_promoted() {
        let mut fixture = Fixture::small();
        let dropped = root_large_buffer(&mut fixture, 0);
        let rooted = root_large_buffer(&mut fixture, 1);
        let held = root_large_buffer(&mut fixture, 2);
        let buffer = fixture.roots().stack[2];
        let holder = fixture.pair(buffer, Value::NONE);
        fixture.roots().stack[2] = value(holder);
        fixture.roots().stack[0] = Value::NONE;
        collect_young(&mut fixture);
        assert_reclaimed(&fixture, dropped);
        assert!(is_old(&fixture, rooted), "only a root reaches it");
        assert_eq!(
            flags_of(&fixture, rooted),
            GcFlags::OLD.with(GcFlags::WATCH)
        );
        assert!(is_old(&fixture, held), "a heap object reaches it");
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// In a debug build or verify mode a sweep fills every slot it frees with the poison, and
    /// `verify` reports a free slot written after that: a read through a dangling reference
    /// sees the poison, a write through one fails verification.
    #[test]
    fn freed_slots_are_poisoned_and_writes_to_them_fail_verification() {
        let mut fixture = Fixture::small();
        // Release builds poison only in verify mode.
        fixture.heap.set_verify(true);
        // A survivor keeps the arena open, so the freed slot stays mapped.
        root_pair(&mut fixture, int(1));
        let garbage = garbage_pair(&mut fixture, size_of::<Pair>());
        scrub_stack();
        collect_young(&mut fixture);
        assert_reclaimed(&fixture, garbage);
        let slot = unhide(garbage) as *mut u8;
        // SAFETY: the freed slot lies in the open arena chunk of the survivor's class.
        let bytes = unsafe { slice::from_raw_parts(slot, size_of::<Pair>()) };
        assert!(bytes.iter().all(|&byte| byte == POISON));
        assert_eq!(fixture.heap.verify(), Ok(()));
        // SAFETY: as above; the write is the bug the check exists for.
        unsafe { slot.add(8).write(0) };
        assert_eq!(
            fixture.heap.verify(),
            Err(VerifyError::FreedSlotWritten {
                slot: unhide(garbage),
                at: unhide(garbage) + 8,
            })
        );
        // SAFETY: as above; restores the poison.
        unsafe { slot.add(8).write(POISON) };
    }

    /// Ordinary minor roots always promote: a caller that allocated an owner before a minor
    /// stores an object it also held across that minor into the owner without a barrier (it
    /// believes the owner young). The minor promoted both, so the next minor, with the owner
    /// unremembered, keeps the stored object. A collector that kept the root-only large
    /// buffer young through the first minor (the Nov 18 05:00–06:53 keep-young rule) frees it
    /// at the second and leaves the owner pointing at freed memory.
    #[test]
    fn a_store_elided_across_a_minor_keeps_its_value_alive() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        let buffer = root_large_buffer(&mut fixture, 1);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, owner));
        assert!(
            is_old(&fixture, buffer),
            "only a root reached it, and it is old"
        );
        store_object(&fixture, owner, buffer, Store::Raw);
        fixture.roots().stack[1] = Value::NONE;
        scrub_stack();
        collect_young(&mut fixture);
        assert!(
            fixture.heap.object_containing(unhide(buffer)).is_some(),
            "the owner still refers to it"
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Stores the object hidden as `stored` into the second field of the pair hidden as
    /// `owner`, through the write barrier or, as code that believes the owner young does,
    /// without it, as `store` says.
    #[inline(never)]
    fn store_object(fixture: &Fixture, owner: usize, stored: usize, store: Store) {
        let owner = fixture
            .heap
            .object_containing(unhide(owner))
            .expect("allocated");
        let stored = fixture
            .heap
            .object_containing(unhide(stored))
            .expect("allocated");
        // SAFETY: the owner is an allocated pair and nothing else refers to its fields.
        unsafe {
            (*owner.cast::<Pair>().as_ptr()).second = value(stored);
        }
        if store == Store::Barriered {
            fixture.heap.barrier(owner);
        }
    }

    /// Stores a fresh large buffer, or `None`, into the second field of the old pair hidden
    /// as `owner`, through the write barrier; returns the buffer hidden (0 for `None`).
    #[inline(never)]
    fn store_large_buffer(fixture: &mut Fixture, owner: usize, buffer: bool) -> usize {
        let stored = if buffer {
            let data = fixture.heap.alloc_buffer(16 << 10).expect("buffer");
            // SAFETY: a buffer's header precedes its data in the same allocation.
            Some(unsafe { data.sub(GcHeader::SIZE) }.cast::<GcHeader>())
        } else {
            None
        };
        let owner = fixture
            .heap
            .object_containing(unhide(owner))
            .expect("allocated");
        // SAFETY: the owner is an allocated pair and nothing else refers to its fields.
        unsafe {
            (*owner.cast::<Pair>().as_ptr()).second = stored.map_or(Value::NONE, value);
        }
        fixture.heap.barrier(owner);
        stored.map_or(0, |header| hide(header.addr().get()))
    }

    /// A large buffer stored into an old owner (through the write barrier) while a root
    /// also holds it is promoted by the next minor, so the owner need not stay remembered:
    /// a later minor, after the root dropped it, still finds the buffer alive and old.
    #[test]
    fn large_buffers_of_remembered_owners_are_promoted_with_them() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        assert!(is_old(&fixture, owner));
        let stored = store_large_buffer(&mut fixture, owner, true);
        let header = fixture
            .heap
            .object_containing(unhide(stored))
            .expect("allocated");
        fixture.roots().stack[1] = value(header);
        fixture.roots().top = 2;
        fixture.roots().high_water = 2;
        collect_young(&mut fixture);
        assert!(is_old(&fixture, stored), "promoted with its owner");
        assert_eq!(flags_of(&fixture, owner), GcFlags::OLD.with(GcFlags::WATCH));
        fixture.roots().stack[1] = Value::NONE;
        fixture.roots().top = 1;
        scrub_stack();
        collect_young(&mut fixture);
        assert!(
            is_old(&fixture, stored),
            "alive through its unremembered old owner"
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Roots a chain of 40 pairs whose header types are two young pairs (runs of six of the
    /// first, then two of the second) that nothing else refers to; returns the types and the
    /// chain, hidden.
    #[inline(never)]
    fn typed_chain(fixture: &mut Fixture) -> ([usize; 2], Vec<usize>) {
        let types = [
            fixture.pair(int(1), Value::NONE),
            fixture.pair(int(2), Value::NONE),
        ];
        let mut items = Vec::new();
        let mut next = Value::NONE;
        for index in 0..40 {
            let ty = types[usize::from(index % 8 >= 6)];
            let item = fixture
                .heap
                .alloc(PAIR, ty.as_ptr().cast(), size_of::<Pair>())
                .expect("item");
            // SAFETY: a fresh pair that nothing else refers to; nothing allocated since.
            unsafe { (*item.cast::<Pair>().as_ptr()).first = next };
            next = value(item);
            items.push(hide(item.addr().get()));
        }
        let roots = fixture.roots();
        roots.stack[0] = next;
        roots.top = 1;
        roots.high_water = 1;
        (types.map(|ty| hide(ty.addr().get())), items)
    }

    #[test]
    fn young_types_reached_only_through_headers_survive_and_are_marked_once() {
        let mut fixture = Fixture::small();
        let (types, items) = typed_chain(&mut fixture);
        collect_young(&mut fixture);
        let stats = fixture.heap.stats();
        assert_eq!(stats.objects_collected, 0, "every object is reachable");
        assert_eq!(
            stats.promoted_objects, 42,
            "the 40 items and their two types"
        );
        for hidden in types.into_iter().chain(items) {
            assert!(is_old(&fixture, hidden), "{hidden:#x}");
        }
        assert_eq!(first_of(&fixture, types[0]), int(1));
        assert_eq!(first_of(&fixture, types[1]), int(2));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn old_objects_die_only_in_major_collections() {
        let mut fixture = Fixture::small();
        let pair = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        fixture.roots().top = 0;
        collect_young(&mut fixture);
        assert_eq!(
            first_of(&fixture, pair),
            int(1),
            "a minor keeps every old object"
        );
        collect(&mut fixture);
        assert_reclaimed(&fixture, pair);
    }

    #[test]
    fn a_barriered_store_into_an_old_object_keeps_the_young_target() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        let young = store_new_pair(&mut fixture, owner, Store::Barriered);
        assert_eq!(
            flags_of(&fixture, owner),
            GcFlags::OLD.with(GcFlags::REMEMBERED)
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(first_of(&fixture, young), int(42));
        assert!(is_old(&fixture, young));
        assert_eq!(
            flags_of(&fixture, owner),
            GcFlags::OLD.with(GcFlags::WATCH),
            "the remembered set is emptied by the minor"
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Write two distinct edges in one bulk barrier, returning no conservative root.
    #[inline(never)]
    fn store_card_pair(fixture: &mut Fixture, owner: NonNull<Holder>, at: usize) -> [usize; 2] {
        let pair = [int(at as i64), int(at as i64 + 1)].map(|n| fixture.pair(n, Value::NONE));
        // SAFETY: the holder is rooted and both slots are initialised and in bounds.
        unsafe {
            let holder = owner.as_ref();
            assert!(at + 2 <= holder.len);
            holder
                .items
                .add(at)
                .cast::<[Value; 2]>()
                .write(pair.map(value));
            fixture
                .heap
                .barrier_range(owner.cast(), holder.len, at..at + 2);
        }
        pair.map(|p| hide(p.addr().get()))
    }

    #[test]
    fn dirty_cards_keep_disjoint_and_boundary_crossing_writes() {
        let mut fixture = Fixture::small();
        let owner = fixture.holder(&vec![Value::NONE; 17_000]);
        fixture.roots().extra.push(value(owner));
        collect_young(&mut fixture);
        for kind in [CollectionKind::Minor, CollectionKind::Major] {
            if kind == CollectionKind::Major {
                mark_to_completion(&mut fixture);
            }
            let starts = [127, 8191, 16_700, 1023];
            let children = starts.map(|at| store_card_pair(&mut fixture, owner, at));
            assert_eq!(fixture.heap.verify(), Ok(()));
            match kind {
                CollectionKind::Minor => collect_young(&mut fixture),
                CollectionKind::Major => finish_cycle(&mut fixture),
            }
            for (at, [left, right]) in starts.into_iter().zip(children) {
                assert_eq!(first_of(&fixture, left), int(at as i64));
                assert_eq!(first_of(&fixture, right), int(at as i64 + 1));
            }
            assert_eq!(fixture.heap.verify(), Ok(()));
        }
    }

    #[inline(never)]
    fn root_card_owner(fixture: &mut Fixture) -> usize {
        let owner = fixture.holder(&vec![Value::NONE; 4096]);
        fixture.roots().extra.push(value(owner));
        hide(owner.addr().get())
    }

    #[inline(never)]
    fn store_cached_card(fixture: &mut Fixture, hidden: usize, n: i64) -> usize {
        let child = fixture.pair(int(n), Value::NONE);
        let owner = fixture.heap.object_containing(unhide(hidden)).expect("owner");
        // SAFETY: this test allocates only `Holder` owners with an initialized slot 128.
        unsafe {
            let holder = owner.cast::<Holder>().as_ref();
            holder.items.add(128).write(value(child));
            crate::Heap::barrier_cached_for(owner, holder.len, 128..129, || &fixture.heap);
        }
        hide(child.addr().get())
    }

    #[test]
    fn a_reused_owner_address_does_not_inherit_its_dirty_cards() {
        let mut fixture = Fixture::small();
        let first = root_card_owner(&mut fixture);
        collect_young(&mut fixture);
        store_cached_card(&mut fixture, first, 1);
        fixture.roots().extra.clear();
        collect(&mut fixture);
        assert_reclaimed(&fixture, first);

        let second = root_card_owner(&mut fixture);
        assert_eq!(second, first, "replacement must reuse the released owner slot");
        collect_young(&mut fixture);
        let child = store_cached_card(&mut fixture, second, 2);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(first_of(&fixture, child), int(2));
    }

    #[test]
    fn a_partial_barrier_neither_covers_clean_cards_nor_masks_a_full_barrier() {
        let mut fixture = Fixture::small();
        let owner = fixture.holder(&vec![Value::NONE; 4096]);
        fixture.roots().extra.push(value(owner));
        collect_young(&mut fixture);
        store_card_pair(&mut fixture, owner, 0);
        let young = fixture.pair(int(42), Value::NONE);
        // SAFETY: slot 4095 exists. Intentionally omit its barrier until after verification.
        unsafe { owner.as_ref().items.add(4095).write(value(young)) };
        assert_eq!(
            fixture.heap.verify(),
            Err(VerifyError::UnrecordedEdge {
                object: owner.addr().get(),
                target: young.addr().get(),
            })
        );
        fixture.heap.barrier(owner.cast());
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn a_store_that_skips_the_barrier_is_an_unrecorded_edge() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        let young = store_new_pair(&mut fixture, owner, Store::Raw);
        let expected = VerifyError::UnrecordedEdge {
            object: unhide(owner),
            target: unhide(young),
        };
        assert_eq!(fixture.heap.verify(), Err(expected));
    }

    #[test]
    #[should_panic(expected = "without being remembered")]
    fn verify_mode_catches_a_missed_barrier_at_the_next_minor() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        fixture.heap.set_verify(true);
        store_new_pair(&mut fixture, owner, Store::Raw);
        collect_young(&mut fixture);
    }

    /// Starts a major cycle and runs one-object slices until marking is complete, without
    /// finishing the cycle.
    #[inline(never)]
    fn mark_to_completion(fixture: &mut Fixture) -> u32 {
        fixture.heap.release_cursor_slots();
        scrub_stack();
        fixture.heap.start_major();
        let mut slices = 0;
        while !fixture.heap.mark_slice(1) {
            slices += 1;
        }
        slices
    }

    /// Finishes the major cycle in progress.
    #[inline(never)]
    fn finish_cycle(fixture: &mut Fixture) {
        scrub_stack();
        fixture.heap.finish_cycle();
    }

    #[test]
    fn marking_keeps_pace_with_bytes_allocated() {
        let mut fixture = Fixture::small();
        let heap = &mut fixture.heap;
        let budget = heap.config.budget_bytes;
        heap.stats.live_objects = 100_000;
        heap.objects_at_slice = heap.stats.objects_allocated;
        heap.bytes_at_slice = heap.stats.bytes_allocated;
        assert_eq!(
            heap.slice_budget(0),
            MIN_SLICE,
            "nothing allocated: the minimum"
        );
        assert!(
            heap.slice_budget(budget) >= 100_000,
            "a budget-sized allocation finishes the marking"
        );
        let quarter = heap.slice_budget(budget / 4);
        assert!((25_000..=25_001).contains(&quarter), "{quarter}");
        heap.stats.objects_allocated += 50_000;
        assert_eq!(
            heap.slice_budget(0),
            200_000,
            "small objects keep the object rate"
        );
    }

    #[test]
    fn large_live_heap_triggers_earlier_without_deferring_mark_work() {
        let mut fixture = Fixture::small();
        let heap = &mut fixture.heap;
        heap.marking = true;
        heap.stats.live_objects = 2_000_000;
        heap.slice_work = 8_192;
        heap.set_slice_interval();
        heap.refresh_limits();
        assert!(heap.slice_bytes < heap.nursery.bytes.div_ceil(4) as u64);
        assert!(heap.collection_due(heap.slice_bytes as usize + 1));
        assert!(heap.slice_budget(heap.slice_bytes as usize + 1) >= heap.slice_work);
        assert!(heap.slice_budget(heap.nursery.bytes) >= heap.stats.live_objects);
        heap.marking = false;
    }

    #[test]
    fn external_memory_noted_during_marking_paces_the_slices() {
        let mut fixture = Fixture::small();
        let heap = &mut fixture.heap;
        let budget = heap.config.budget_bytes;
        heap.stats.live_objects = 100_000;
        heap.marking = true;
        heap.objects_at_slice = heap.stats.objects_allocated;
        heap.bytes_at_slice = heap.stats.bytes_allocated;
        heap.external_at_slice = heap.external_since_collection;
        heap.refresh_limits();
        assert!(!heap.collection_due(16), "nothing noted since the slice");
        heap.note_external_alloc(budget);
        assert!(
            heap.collection_due(16),
            "a budget of external memory is due for a slice"
        );
        assert!(
            heap.slice_budget(0) >= 100_000,
            "a budget of external memory finishes the marking"
        );
        heap.marking = false;
    }

    #[test]
    fn incremental_marking_keeps_objects_stored_during_the_cycle() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        let child = store_new_pair(&mut fixture, owner, Store::Barriered);
        collect_young(&mut fixture);
        assert!(
            mark_to_completion(&mut fixture) >= 1,
            "marking took several slices"
        );
        assert!(fixture.heap.marking);
        assert!(fixture.heap.is_marked(unhide(owner)));
        let young = store_new_pair(&mut fixture, owner, Store::Barriered);
        let garbage = garbage_pair(&mut fixture, size_of::<Pair>());
        assert_eq!(fixture.heap.verify(), Ok(()));
        finish_cycle(&mut fixture);
        assert!(!fixture.heap.marking);
        assert_eq!(fixture.heap.stats().major_collections, 1);
        assert_eq!(first_of(&fixture, young), int(42));
        assert!(is_old(&fixture, young));
        // `child` was marked before the store replaced it: floating garbage, kept by this
        // cycle and freed by the next. `garbage` was never reached.
        assert_eq!(first_of(&fixture, child), int(42));
        assert_reclaimed(&fixture, garbage);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect(&mut fixture);
        assert_reclaimed(&fixture, child);
        assert_eq!(first_of(&fixture, young), int(42));
    }

    #[test]
    fn deferred_remark_retains_gray_and_rechecks_later_stores_before_sweeping() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        mark_to_completion(&mut fixture);
        let mut chain = Value::NONE;
        for _ in 0..16 {
            chain = value(fixture.pair(chain, Value::NONE));
        }
        fixture.roots().extra.push(chain);
        fixture.heap.slice_work = 1;
        fixture.heap.finish_major(Some(0));
        assert!(fixture.heap.marking && fixture.heap.remark_deferred);
        assert_eq!(fixture.heap.verify(), Ok(()));
        let late = store_new_pair(&mut fixture, owner, Store::Barriered);
        collect_young(&mut fixture);
        assert!(!fixture.heap.marking);
        assert_eq!(first_of(&fixture, late), int(42));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn an_explicit_collection_abandons_the_cycle_in_progress() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        let child = store_new_pair(&mut fixture, owner, Store::Barriered);
        collect_young(&mut fixture);
        // Young when the cycle starts: marking flags it old, and a store then remembers it.
        let marked_young = store_new_pair(&mut fixture, owner, Store::Barriered);
        mark_to_completion(&mut fixture);
        assert!(fixture.heap.marking);
        let grandchild = store_new_pair(&mut fixture, marked_young, Store::Barriered);
        fixture.heap.set_verify(true);
        collect(&mut fixture);
        fixture.heap.set_verify(false);
        assert!(!fixture.heap.marking);
        assert_eq!(fixture.heap.stats().major_collections, 1);
        // The abandoned cycle had marked `child`; the collection marks from today's roots.
        assert_reclaimed(&fixture, child);
        assert_eq!(first_of(&fixture, marked_young), int(42));
        assert_eq!(first_of(&fixture, grandchild), int(42));
        assert!(is_old(&fixture, grandchild));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn a_store_into_a_marked_object_that_skips_the_barrier_is_a_lost_edge() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        mark_to_completion(&mut fixture);
        let young = store_new_pair(&mut fixture, owner, Store::Raw);
        let expected = VerifyError::LostEdge {
            object: unhide(owner),
            target: unhide(young),
        };
        assert_eq!(fixture.heap.verify(), Err(expected));
        finish_cycle(&mut fixture);
    }

    #[test]
    fn objects_allocated_during_a_cycle_survive_it_when_rooted() {
        let mut fixture = Fixture::small();
        root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        mark_to_completion(&mut fixture);
        let late = root_second_slot(&mut fixture);
        finish_cycle(&mut fixture);
        assert_eq!(first_of(&fixture, late), int(7));
    }

    /// Roots a fresh pair `(7, None)` in stack slot 1 and returns it hidden.
    #[inline(never)]
    fn root_second_slot(fixture: &mut Fixture) -> usize {
        let pair = fixture.pair(int(7), Value::NONE);
        let roots = fixture.roots();
        roots.stack[1] = value(pair);
        roots.top = 2;
        roots.high_water = 2;
        hide(pair.addr().get())
    }

    /// Allocates a parent pair holding a fresh child pair, registers the parent for
    /// finalization and lists it in the weak table; nothing roots either. Returns both hidden.
    #[inline(never)]
    fn finalizable_pair(fixture: &mut Fixture) -> (usize, usize) {
        let child = fixture.pair(int(2), Value::NONE);
        let parent = fixture.pair(int(1), value(child));
        fixture.heap.register_finalizer(parent.cast());
        fixture.roots().weak = vec![value(parent)];
        (hide(parent.addr().get()), hide(child.addr().get()))
    }

    /// Pops the next object to finalize, hidden.
    #[inline(never)]
    fn pop_finalizer(fixture: &mut Fixture) -> Option<usize> {
        fixture
            .heap
            .pop_finalizer()
            .map(|object| hide(object.addr().get()))
    }

    /// Registers the allocated object hidden as `hidden` for finalization.
    #[inline(never)]
    fn register_finalizer(fixture: &mut Fixture, hidden: usize) {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        fixture.heap.register_finalizer(object);
    }

    /// Withdraws the allocated object hidden as `hidden` from finalization.
    #[inline(never)]
    fn unregister_finalizer(fixture: &mut Fixture, hidden: usize) {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        fixture.heap.unregister_finalizer(object);
    }

    #[test]
    fn a_withdrawn_finalizable_object_dies_in_the_first_collection() {
        let mut fixture = Fixture::small();
        let young = garbage_pair(&mut fixture, size_of::<Pair>());
        register_finalizer(&mut fixture, young);
        unregister_finalizer(&mut fixture, young);
        collect_young(&mut fixture);
        assert_eq!(pop_finalizer(&mut fixture), None);
        assert_reclaimed(&fixture, young);
        // An old one, withdrawn while alive, dies in the next major without being queued.
        let old = root_pair(&mut fixture, int(3));
        register_finalizer(&mut fixture, old);
        collect(&mut fixture);
        unregister_finalizer(&mut fixture, old);
        fixture.roots().top = 0;
        collect(&mut fixture);
        assert_eq!(pop_finalizer(&mut fixture), None);
        assert_reclaimed(&fixture, old);
        assert_eq!(fixture.heap.stats().finalizers_queued, 0);
    }

    #[test]
    fn a_finalizable_object_registered_again_is_queued_once() {
        let mut fixture = Fixture::small();
        let pair = root_pair(&mut fixture, int(4));
        register_finalizer(&mut fixture, pair);
        unregister_finalizer(&mut fixture, pair);
        register_finalizer(&mut fixture, pair);
        fixture.roots().top = 0;
        collect_young(&mut fixture);
        assert_eq!(pop_finalizer(&mut fixture), Some(pair));
        assert_eq!(pop_finalizer(&mut fixture), None);
        assert_eq!(fixture.heap.stats().finalizers_queued, 1);
    }

    /// Roots and registers, in this order: `inner`, `outer` (which refers to `inner`), an
    /// unrelated `other`, and a two-pair cycle `x` <-> `y`; returns them hidden.
    #[inline(never)]
    fn live_registered_graph(fixture: &mut Fixture) -> [usize; 5] {
        let inner = fixture.pair(int(1), Value::NONE);
        let outer = fixture.pair(value(inner), Value::NONE);
        let other = fixture.pair(int(3), Value::NONE);
        let x = fixture.pair(int(4), Value::NONE);
        let y = fixture.pair(value(x), Value::NONE);
        // SAFETY: `x` is allocated; the store closes the cycle before anything collects.
        unsafe { (*x.as_ptr()).second = value(y) };
        let all = [inner, outer, other, x, y];
        let roots = fixture.roots();
        for (slot, &pair) in all.iter().enumerate() {
            roots.stack[slot] = value(pair);
        }
        roots.top = all.len();
        roots.high_water = all.len();
        let hidden = all.map(|pair| hide(pair.addr().get()));
        for &pair in &hidden {
            register_finalizer(fixture, pair);
        }
        hidden
    }

    #[test]
    fn shutdown_queues_referrers_before_what_they_reach() {
        let mut fixture = Fixture::small();
        let [inner, outer, other, x, y] = live_registered_graph(&mut fixture);
        fixture.heap.queue_all_finalizers();
        let order: Vec<usize> = core::iter::from_fn(|| pop_finalizer(&mut fixture)).collect();
        // `outer` reaches `inner`; `other` is unrelated and keeps its registration rank; the
        // cycle's members go in registration order.
        assert_eq!(order, [outer, inner, other, x, y]);
    }

    #[test]
    fn shutdown_skips_withdrawn_objects() {
        let mut fixture = Fixture::small();
        let kept = root_pair(&mut fixture, int(5));
        register_finalizer(&mut fixture, kept);
        unregister_finalizer(&mut fixture, kept);
        fixture.heap.queue_all_finalizers();
        assert_eq!(pop_finalizer(&mut fixture), None);
    }

    #[test]
    fn dead_finalizable_objects_are_resurrected_once_and_queued() {
        let mut fixture = Fixture::small();
        let (parent, child) = finalizable_pair(&mut fixture);
        collect(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 1);
        assert_eq!(fixture.heap.stats().finalizers_pending, 1);
        assert_eq!(first_of(&fixture, parent), int(1));
        assert_eq!(first_of(&fixture, child), int(2));
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(true, PROMOTED.with(GcFlags::FINALIZED)), (true, PROMOTED)],
            "a major promotes what its finalizers resurrect"
        );
        let seen: Vec<_> = fixture
            .roots()
            .weak_seen
            .iter()
            .map(|&(addr, is_live, first)| (hide(addr), is_live, first))
            .collect();
        assert_eq!(
            seen,
            [(parent, false, int(1))],
            "the weak sweep saw it dead"
        );
        assert!(fixture.roots().weak.is_empty());
        collect(&mut fixture);
        assert_eq!(
            first_of(&fixture, parent),
            int(1),
            "queued objects are roots"
        );
        assert_eq!(pop_finalizer(&mut fixture), Some(parent));
        assert_eq!(pop_finalizer(&mut fixture), None);
        register_finalizer(&mut fixture, parent);
        collect(&mut fixture);
        assert_eq!(
            fixture.heap.finalizers_pending(),
            0,
            "a finalized object is never queued again"
        );
        assert_reclaimed(&fixture, parent);
        assert_reclaimed(&fixture, child);
        assert_eq!(fixture.heap.stats().finalizers_queued, 1);
    }

    /// A minor queues a dead young registered object and keeps it, and what it reaches,
    /// young: only the finalizer rescue reached them. The weak sweep saw it dead first.
    #[test]
    fn minor_collections_queue_dead_young_finalizable_objects_and_keep_them_young() {
        let mut fixture = Fixture::small();
        let (parent, child) = finalizable_pair(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 1);
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(false, GcFlags::FINALIZED), (false, GcFlags::EMPTY)]
        );
        assert_eq!(first_of(&fixture, parent), int(1));
        assert_eq!(first_of(&fixture, child), int(2));
        let seen: Vec<_> = fixture
            .roots()
            .weak_seen
            .iter()
            .map(|&(addr, is_live, first)| (hide(addr), is_live, first))
            .collect();
        assert_eq!(
            seen,
            [(parent, false, int(1))],
            "the weak sweep saw it dead"
        );
        assert!(fixture.roots().weak.is_empty());
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Allocates, with nothing referring to them, a small pair `leaf = (3, None)`, a large
    /// pair `big = (leaf, None)`, a large buffer `buffer` and a small pair
    /// `parent = (big, buffer)`, and registers `big`, then `parent`, for finalization. Returns
    /// `[parent, big, leaf, buffer]` hidden.
    #[inline(never)]
    fn rescuable_graph(fixture: &mut Fixture) -> [usize; 4] {
        let data = fixture.heap.alloc_buffer(16 << 10).expect("large buffer");
        // SAFETY: the buffer header precedes the payload in the same allocation.
        let buffer = unsafe { data.sub(GcHeader::SIZE) }.cast::<GcHeader>();
        let leaf = fixture.pair(int(3), Value::NONE);
        let big = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), MAX_SMALL_SIZE + 1)
            .expect("large pair")
            .cast::<Pair>();
        link(fixture, big, value(leaf), Value::NONE);
        let parent = fixture.pair(value(big), value(buffer));
        fixture.heap.register_finalizer(big.cast());
        fixture.heap.register_finalizer(parent.cast());
        [parent.cast(), big.cast(), leaf.cast(), buffer]
            .map(|object: NonNull<GcHeader>| hide(object.addr().get()))
    }

    /// What only a minor's finalizer rescue reaches, small and large alike, survives it
    /// young: live, but not promoted. Once the embedder has popped
    /// and dropped the queued objects, the next minor frees all of it, though nothing was
    /// allocated from its arena since.
    #[test]
    fn what_a_minor_rescues_stays_young_and_dies_in_the_minor_after_the_pop() {
        let mut fixture = Fixture::small();
        let [parent, big, leaf, buffer] = rescuable_graph(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 2);
        assert_eq!(
            ages(&fixture, [parent, big, leaf, buffer]),
            [
                (false, GcFlags::FINALIZED),
                (false, GcFlags::FINALIZED),
                (false, GcFlags::EMPTY),
                (false, GcFlags::EMPTY),
            ]
        );
        assert_eq!(referents_of(&fixture, parent), [big, buffer]);
        assert_eq!(referents_of(&fixture, big), [leaf]);
        assert_eq!(first_of(&fixture, leaf), int(3));
        let stats = fixture.heap.stats();
        assert_eq!((stats.objects_collected, stats.promoted_objects), (0, 0));
        assert_eq!((stats.live_objects, stats.minor_candidates), (4, 4));
        assert!(stats.live_bytes >= 16 << 10);
        assert_eq!(fixture.heap.verify(), Ok(()));
        assert_eq!(pop_finalizer(&mut fixture), Some(parent), "referrer first");
        assert_eq!(pop_finalizer(&mut fixture), Some(big));
        assert_eq!(pop_finalizer(&mut fixture), None);
        collect_young(&mut fixture);
        for hidden in [parent, big, leaf, buffer] {
            assert_reclaimed(&fixture, hidden);
        }
        let stats = fixture.heap.stats();
        assert_eq!((stats.objects_collected, stats.promoted_objects), (4, 0));
        assert_eq!((stats.live_objects, stats.minor_candidates), (0, 8));
        assert_eq!(stats.live_bytes, 0);
        assert_eq!(fixture.heap.stats().finalizers_queued, 2);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// A rescued object still queued at the next minor is one of its roots: that minor
    /// promotes it and what it reaches, as it promotes everything its ordinary marking
    /// finds, without queueing it again. Popped, it dies in the next major.
    #[test]
    fn a_rescued_object_still_queued_at_the_next_minor_is_promoted() {
        let mut fixture = Fixture::small();
        let (parent, child) = finalizable_pair(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(false, GcFlags::FINALIZED), (false, GcFlags::EMPTY)]
        );
        collect_young(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 1);
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(true, PROMOTED.with(GcFlags::FINALIZED)), (true, PROMOTED)]
        );
        assert_eq!(referents_of(&fixture, parent), [child]);
        assert_eq!(first_of(&fixture, child), int(2));
        let stats = fixture.heap.stats();
        assert_eq!(
            (
                stats.objects_collected,
                stats.promoted_objects,
                stats.live_objects
            ),
            (0, 2, 2)
        );
        assert_eq!(stats.finalizers_queued, 1);
        assert_eq!(fixture.heap.verify(), Ok(()));
        assert_eq!(pop_finalizer(&mut fixture), Some(parent));
        collect_young(&mut fixture);
        assert_eq!(
            first_of(&fixture, child),
            int(2),
            "old objects die in majors"
        );
        collect(&mut fixture);
        assert_reclaimed(&fixture, parent);
        assert_reclaimed(&fixture, child);
        assert_eq!(fixture.heap.stats().finalizers_queued, 1);
    }

    /// Allocates a registered pair `parent = (shared, private)` that nothing refers to, with
    /// `shared = (2, None)` and `private = (3, None)`, and roots `owner = (shared, None)` in
    /// stack slot 0. Returns `[owner, shared, private, parent]` hidden.
    #[inline(never)]
    fn rescuable_with_rooted_child(fixture: &mut Fixture) -> [usize; 4] {
        let shared = fixture.pair(int(2), Value::NONE);
        let private = fixture.pair(int(3), Value::NONE);
        let parent = fixture.pair(value(shared), value(private));
        fixture.heap.register_finalizer(parent.cast());
        let owner = root_pair(fixture, value(shared));
        [
            owner,
            hide(shared.addr().get()),
            hide(private.addr().get()),
            hide(parent.addr().get()),
        ]
    }

    /// A child a root reaches is promoted though a rescued object refers to it too; the
    /// rescued object and what only it reaches stay young and die in the minor after the pop.
    #[test]
    fn a_rooted_child_of_a_rescued_object_is_promoted() {
        let mut fixture = Fixture::small();
        let [owner, shared, private, parent] = rescuable_with_rooted_child(&mut fixture);
        // The fixture's frame held `private`; the helper's frame sits there next, and a slot
        // it never writes (x86-64 debug) would keep that copy as a conservative root.
        scrub_stack();
        collect_young(&mut fixture);
        assert_eq!(
            ages(&fixture, [owner, shared, private, parent]),
            [
                (true, PROMOTED),
                (true, PROMOTED),
                (false, GcFlags::EMPTY),
                (false, GcFlags::FINALIZED),
            ]
        );
        assert_eq!(referents_of(&fixture, parent), [shared, private]);
        let stats = fixture.heap.stats();
        assert_eq!((stats.promoted_objects, stats.live_objects), (2, 4));
        assert_eq!(fixture.heap.verify(), Ok(()));
        assert_eq!(pop_finalizer(&mut fixture), Some(parent));
        collect_young(&mut fixture);
        assert_reclaimed(&fixture, parent);
        assert_reclaimed(&fixture, private);
        assert_eq!(referents_of(&fixture, owner), [shared]);
        assert_eq!(first_of(&fixture, shared), int(2));
        let stats = fixture.heap.stats();
        assert_eq!(
            (
                stats.objects_collected,
                stats.promoted_objects,
                stats.live_objects
            ),
            (2, 2, 2)
        );
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// A popped object the embedder stores into an old one, through the barrier, is
    /// resurrected: the next minor promotes it and the young objects it reaches, one stored
    /// into its young referent after the rescue without a barrier included (a young owner
    /// needs none). Dropped again, it dies in a major without a second finalization.
    #[test]
    fn a_resurrected_object_is_promoted_with_its_referents() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, int(1));
        collect_young(&mut fixture);
        let (parent, child) = finalizable_pair(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(false, GcFlags::FINALIZED), (false, GcFlags::EMPTY)]
        );
        assert_eq!(pop_finalizer(&mut fixture), Some(parent));
        store_object(&fixture, owner, parent, Store::Barriered);
        let fresh = store_new_pair(&mut fixture, child, Store::Raw);
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(
            ages(&fixture, [parent, child, fresh]),
            [
                (true, PROMOTED.with(GcFlags::FINALIZED)),
                (true, PROMOTED),
                (true, PROMOTED),
            ]
        );
        assert_eq!(referents_of(&fixture, owner), [parent]);
        assert_eq!(referents_of(&fixture, parent), [child]);
        assert_eq!(referents_of(&fixture, child), [fresh]);
        assert_eq!(first_of(&fixture, fresh), int(42));
        let stats = fixture.heap.stats();
        assert_eq!(
            (
                stats.objects_collected,
                stats.promoted_objects,
                stats.live_objects
            ),
            (0, 4, 4)
        );
        assert_eq!(fixture.heap.finalizers_pending(), 0);
        assert_eq!(fixture.heap.verify(), Ok(()));
        fixture.roots().top = 0;
        collect(&mut fixture);
        for hidden in [owner, parent, child, fresh] {
            assert_reclaimed(&fixture, hidden);
        }
        assert_eq!(fixture.heap.finalizers_pending(), 0);
        assert_eq!(fixture.heap.stats().finalizers_queued, 1);
    }

    /// Freezing promotes what a minor rescued young, as it promotes every young object, and
    /// counts it live once.
    #[test]
    fn freezing_promotes_rescued_objects() {
        let mut fixture = Fixture::small();
        let (parent, child) = finalizable_pair(&mut fixture);
        collect_young(&mut fixture);
        assert!(!is_old(&fixture, parent) && !is_old(&fixture, child));
        fixture.heap.freeze();
        assert_eq!(
            ages(&fixture, [parent, child]),
            [(true, PROMOTED.with(GcFlags::FINALIZED)), (true, PROMOTED)]
        );
        assert!(is_frozen(&fixture, parent) && is_frozen(&fixture, child));
        assert_eq!(fixture.heap.frozen_objects(), 2);
        assert_eq!(fixture.heap.stats().live_objects, 2);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    #[test]
    fn surviving_finalizable_objects_are_queued_at_shutdown() {
        let mut fixture = Fixture::small();
        let first = root_pair(&mut fixture, int(1));
        register_finalizer(&mut fixture, first);
        let second = root_second_slot(&mut fixture);
        register_finalizer(&mut fixture, second);
        collect(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 0, "both are alive");
        fixture.heap.queue_all_finalizers();
        assert_eq!(pop_finalizer(&mut fixture), Some(first));
        assert_eq!(pop_finalizer(&mut fixture), Some(second));
        assert_eq!(pop_finalizer(&mut fixture), None);
    }

    #[test]
    fn minor_collections_sweep_weak_tables_with_old_objects_live() {
        let mut fixture = Fixture::small();
        let (live, dead) = weak_entries(&mut fixture);
        collect_young(&mut fixture);
        let seen: Vec<_> = fixture
            .roots()
            .weak_seen
            .iter()
            .map(|&(addr, is_live, first)| (hide(addr), is_live, first))
            .collect();
        assert_eq!(seen, [(live, true, int(10)), (dead, false, int(20))]);
        fixture.roots().weak_seen.clear();
        fixture.roots().extra.clear();
        collect_young(&mut fixture);
        assert_eq!(
            fixture.roots().weak_seen,
            [(unhide(live), true, int(10))],
            "an old referent stays live in a minor"
        );
    }

    #[test]
    fn freezing_makes_every_object_old() {
        let mut fixture = Fixture::small();
        let (a, b) = unrooted_chain(&mut fixture);
        fixture.heap.freeze();
        assert!(is_old(&fixture, a) && is_old(&fixture, b));
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert_eq!(first_of(&fixture, a), int(1));
    }

    /// Overwrites both fields of `pair`, through the barrier.
    fn link(fixture: &Fixture, pair: NonNull<Pair>, first: Value, second: Value) {
        // SAFETY: the pair is allocated and nothing else refers to its fields.
        unsafe {
            (*pair.as_ptr()).first = first;
            (*pair.as_ptr()).second = second;
        }
        fixture.heap.barrier(pair.cast());
    }

    /// Allocates `count` unreachable pairs, registers them for finalization in the order
    /// `registration` lists their indices, lets `wire` link them, and returns them hidden.
    #[inline(never)]
    fn finalizable_graph(
        fixture: &mut Fixture,
        count: usize,
        registration: &[usize],
        wire: impl Fn(&Fixture, &[NonNull<Pair>]),
    ) -> Vec<usize> {
        let pairs: Vec<NonNull<Pair>> = (0..count)
            .map(|index| fixture.pair(int(index as i64), Value::NONE))
            .collect();
        wire(fixture, &pairs);
        for &index in registration {
            fixture.heap.register_finalizer(pairs[index].cast());
        }
        pairs.iter().map(|pair| hide(pair.addr().get())).collect()
    }

    /// Collects, then pops every queued object, hidden, in queue order. Inlined into the
    /// test, so the scrub runs from the test's frame: the frames below, the drain's
    /// included, then never reuse a stale word of the dead setup frames.
    #[inline(always)]
    fn finalization_order(fixture: &mut Fixture) -> Vec<usize> {
        scrub_stack();
        drain_finalizers(fixture)
    }

    /// [`finalization_order`] after the scrub.
    #[inline(never)]
    fn drain_finalizers(fixture: &mut Fixture) -> Vec<usize> {
        collect(fixture);
        let mut order = Vec::new();
        while let Some(object) = pop_finalizer(fixture) {
            order.push(object);
        }
        order
    }

    #[test]
    fn a_chain_is_finalized_referrer_first() {
        let mut fixture = Fixture::small();
        // 0 -> 1 -> 2, registered innermost first, as a raw file under a buffered writer.
        let pairs = finalizable_graph(&mut fixture, 3, &[2, 1, 0], |fixture, pairs| {
            link(fixture, pairs[0], int(0), value(pairs[1]));
            link(fixture, pairs[1], int(1), value(pairs[2]));
        });
        assert_eq!(
            finalization_order(&mut fixture),
            [pairs[0], pairs[1], pairs[2]]
        );
    }

    #[test]
    fn a_chain_through_an_unregistered_object_keeps_its_order() {
        let mut fixture = Fixture::small();
        // 0 -> 1 -> 2 with only 0 and 2 registered: 1 is an intermediate container.
        let pairs = finalizable_graph(&mut fixture, 3, &[2, 0], |fixture, pairs| {
            link(fixture, pairs[0], int(0), value(pairs[1]));
            link(fixture, pairs[1], int(1), value(pairs[2]));
        });
        assert_eq!(finalization_order(&mut fixture), [pairs[0], pairs[2]]);
    }

    #[test]
    fn a_diamond_is_finalized_top_first_and_bottom_last() {
        let mut fixture = Fixture::small();
        // 0 -> {1, 2} -> 3, registered bottom first: 2 before 1, so 2 goes first of the two.
        let pairs = finalizable_graph(&mut fixture, 4, &[3, 2, 1, 0], |fixture, pairs| {
            link(fixture, pairs[0], value(pairs[1]), value(pairs[2]));
            link(fixture, pairs[1], int(1), value(pairs[3]));
            link(fixture, pairs[2], int(2), value(pairs[3]));
        });
        assert_eq!(
            finalization_order(&mut fixture),
            [pairs[0], pairs[2], pairs[1], pairs[3]]
        );
    }

    #[test]
    fn a_cycle_is_finalized_in_registration_order_between_its_referrers_and_referents() {
        let mut fixture = Fixture::small();
        // 3 -> 2 <-> 1 -> 0, registered 0, 1, 2, 3.
        let pairs = finalizable_graph(&mut fixture, 4, &[0, 1, 2, 3], |fixture, pairs| {
            link(fixture, pairs[3], int(3), value(pairs[2]));
            link(fixture, pairs[2], int(2), value(pairs[1]));
            link(fixture, pairs[1], value(pairs[0]), value(pairs[2]));
        });
        assert_eq!(
            finalization_order(&mut fixture),
            [pairs[3], pairs[1], pairs[2], pairs[0]]
        );
    }

    #[test]
    fn unrelated_objects_are_finalized_in_registration_order() {
        let mut fixture = Fixture::small();
        let pairs = finalizable_graph(&mut fixture, 3, &[1, 2, 0], |_, _| {});
        assert_eq!(
            finalization_order(&mut fixture),
            [pairs[1], pairs[2], pairs[0]]
        );
    }

    /// Allocates a buffer, a kind that refers to nothing, and returns its hidden address.
    #[inline(never)]
    fn garbage_leaf(fixture: &mut Fixture) -> usize {
        let data = fixture.heap.alloc_buffer(16).expect("buffer");
        hide(data.addr().get() - GcHeader::SIZE)
    }

    /// The allocated object hidden as `hidden`, as a value.
    fn value_of(fixture: &Fixture, hidden: usize) -> Value {
        value(
            fixture
                .heap
                .object_containing(unhide(hidden))
                .expect("allocated"),
        )
    }

    #[test]
    fn referrers_of_dead_unregistered_leaves_keep_registration_order() {
        let mut fixture = Fixture::small();
        let leaves = [garbage_leaf(&mut fixture), garbage_leaf(&mut fixture)];
        let pairs = finalizable_graph(&mut fixture, 2, &[1, 0], |fixture, pairs| {
            link(fixture, pairs[0], value_of(fixture, leaves[0]), int(0));
            link(fixture, pairs[1], value_of(fixture, leaves[1]), int(1));
        });
        assert_eq!(finalization_order(&mut fixture), [pairs[1], pairs[0]]);
    }

    #[test]
    fn a_registered_leaf_is_finalized_after_its_referrer() {
        let mut fixture = Fixture::small();
        let leaf = garbage_leaf(&mut fixture);
        register_finalizer(&mut fixture, leaf);
        let pairs = finalizable_graph(&mut fixture, 1, &[0], |fixture, pairs| {
            link(fixture, pairs[0], value_of(fixture, leaf), int(0));
        });
        assert_eq!(finalization_order(&mut fixture), [pairs[0], leaf]);
    }

    #[test]
    fn per_generation_counters_and_the_growth_policy() {
        let mut fixture = Fixture::small();
        garbage_pair(&mut fixture, size_of::<Pair>());
        collect_young(&mut fixture);
        garbage_pair(&mut fixture, size_of::<Pair>());
        collect_young(&mut fixture);
        let stats = fixture.heap.stats();
        assert_eq!(stats.minor_collections_since_major, 2);
        assert_eq!(stats.minor_objects_collected, 2);
        garbage_pair(&mut fixture, size_of::<Pair>());
        collect(&mut fixture);
        let stats = fixture.heap.stats();
        assert_eq!(stats.minor_collections_since_major, 0);
        assert_eq!(stats.major_objects_collected, 1);
        assert_eq!(stats.objects_collected, 3);
        assert_eq!(fixture.heap.major_growth_percent(), 50);
        fixture.heap.set_major_growth_percent(200);
        assert_eq!(fixture.heap.major_growth_percent(), 200);
        fixture.heap.size_after_major = 100 << 20;
        assert_eq!(fixture.heap.major_limit(), 300 << 20);
    }

    #[test]
    fn startup_major_floor_lasts_until_old_garbage_or_explicit_tuning() {
        let mut fixture = Fixture::small();
        fixture.heap.set_startup_major_floor(128 << 20);
        let owner = root_pair(&mut fixture, Value::NONE);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, owner));
        collect(&mut fixture);
        assert_eq!(fixture.heap.major_limit(), 128 << 20, "live startup graph");
        fixture.heap.size_after_major = 100 << 20;
        assert_eq!(fixture.heap.major_limit(), 200 << 20, "startup growth is doubled");
        fixture.roots().top = 0;
        collect(&mut fixture);
        assert_reclaimed(&fixture, owner);
        assert_eq!(fixture.heap.major_limit(), super::super::MAJOR_FLOOR, "old garbage");
        fixture.heap.set_startup_major_floor(128 << 20);
        fixture.heap.set_major_growth_percent(50);
        assert_eq!(fixture.heap.major_limit(), super::super::MAJOR_FLOOR, "explicit policy wins");
        fixture.heap.size_after_major = 100 << 20;
        assert_eq!(fixture.heap.major_limit(), 150 << 20, "ordinary growth");
    }

    /// Runs a whole major cycle as an automatic step would, pretends it left 100 MiB and that
    /// a minor since promoted `promoted` of the 4 MiB it examined; returns the limit the next
    /// cycle waits for.
    #[inline(never)]
    fn automatic_major(fixture: &mut Fixture, promoted: usize) -> usize {
        mark_to_completion(fixture);
        scrub_stack();
        fixture.heap.finish_major(Some(usize::MAX));
        assert!(!fixture.heap.marking);
        fixture.heap.size_after_major = 100 << 20;
        fixture.heap.nursery.note_promotions(promoted);
        fixture.heap.nursery.note_examined(4 << 20);
        fixture.heap.major_limit()
    }

    /// From the second automatic major in a row that frees under an eighth of the old
    /// bytes, each doubles the growth the next cycle waits for, twice at most and only
    /// while the minors since kept at least half of what they examined; one that frees an
    /// eighth restores it, and an explicit collection does not train it.
    #[test]
    fn unproductive_automatic_majors_back_off_the_growth_of_a_surviving_heap() {
        let mut fixture = Fixture::small();
        let owner = root_pair(&mut fixture, Value::NONE);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, owner));
        fixture.heap.size_after_major = 100 << 20;
        assert_eq!(fixture.heap.major_limit(), 150 << 20);
        assert_eq!(automatic_major(&mut fixture, 2 << 20), 150 << 20, "one is ordinary");
        assert_eq!(automatic_major(&mut fixture, 2 << 20), 200 << 20, "nothing old died");
        assert_eq!(automatic_major(&mut fixture, 2 << 20), 300 << 20);
        assert_eq!(automatic_major(&mut fixture, 2 << 20), 300 << 20, "at most two doublings");
        fixture.heap.nursery.note_examined(1);
        assert_eq!(fixture.heap.major_limit(), 150 << 20, "most young bytes die");
        collect(&mut fixture);
        fixture.heap.size_after_major = 100 << 20;
        fixture.heap.nursery.note_promotions(1);
        assert_eq!(fixture.heap.major_limit(), 300 << 20, "explicit collections do not train");
        for _ in 0..8 {
            garbage_pair(&mut fixture, size_of::<Pair>());
        }
        fixture.heap.promote_all();
        assert_eq!(automatic_major(&mut fixture, 4 << 20), 150 << 20, "old garbage");
    }

    /// A turn's end collects when another turn like the one that ended would not fit
    /// the budget, so small turns collect where the budget would and a burst at its end.
    #[test]
    fn a_turns_end_collects_when_the_next_turn_would_not_fit() {
        let turn = |fixture: &mut Fixture, bytes: usize| {
            let from = fixture.heap.stats().bytes_allocated;
            while ((fixture.heap.stats().bytes_allocated - from) as usize) < bytes {
                garbage_pair(fixture, 1024);
            }
            scrub_stack();
            fixture.heap.note_turn() && fixture.heap.collect_at_turn(ptr::null())
        };
        let mut fixture = Fixture::small();
        collect_young(&mut fixture);
        let budget = fixture.heap.nursery.bytes;
        // Burst turns: none collects until one more would pass the budget.
        let mut turns = 0;
        while !turn(&mut fixture, budget / 10 * 3) {
            turns += 1;
            assert!(turns < 3, "the budget's own minor came first");
        }
        assert_eq!(turns, 2, "three turns of three tenths fit, a fourth would not");
        assert_eq!(fixture.heap.stats().minor_collections, 2);
        assert_eq!(fixture.heap.bytes_since_collection(), 0);
        // A burst of most of the budget is collected at its own end.
        let budget = fixture.heap.nursery.bytes;
        assert!(turn(&mut fixture, budget / 4 * 3));
        assert_eq!(fixture.heap.stats().minor_collections, 3);
        // Under an eighth of the budget in use, even a turn that would not fit waits.
        fixture.heap.turn_bytes = 2 * fixture.heap.nursery.bytes as u64;
        garbage_pair(&mut fixture, 1024);
        assert!(!fixture.heap.collect_at_turn(ptr::null()));
    }

    /// The turn rules hold in burst mode alone: a turn of an eighth of the budget enters
    /// it, and a few small turns in a row leave it and drop what the rules left pending.
    #[test]
    fn a_burst_turn_enters_burst_mode_and_small_turns_leave_it() {
        let mut fixture = Fixture::small();
        let burst = |fixture: &mut Fixture| {
            let from = fixture.heap.stats().bytes_allocated;
            // Twice the share: the heap discounts the grants still unused.
            while ((fixture.heap.stats().bytes_allocated - from) as usize) < fixture.heap.nursery.bytes / 4 {
                garbage_pair(fixture, 1024);
            }
            fixture.heap.note_turn();
        };
        burst(&mut fixture);
        assert!(!fixture.heap.burst, "start-up, before the first collection, is no burst");
        collect_young(&mut fixture);
        fixture.heap.size_after_major = 100 << 20;
        for _ in 0..64 {
            garbage_pair(&mut fixture, 1024);
            assert!(!fixture.heap.note_turn(), "small turns only count bytes");
        }
        assert!(!fixture.heap.burst);
        assert_eq!(fixture.heap.major_limit(), 150 << 20);
        fixture.heap.stats.live_bytes = 200 << 20;
        assert!(!fixture.heap.due_at_turn());

        burst(&mut fixture);
        assert!(fixture.heap.burst);
        assert_eq!(fixture.heap.major_limit(), 300 << 20, "inside a turn");
        assert!(fixture.heap.due_at_turn());
        fixture.heap.turn_major = true;
        fixture.heap.turn_forced = true;

        for _ in 1..super::TURN_BURST_TURNS {
            garbage_pair(&mut fixture, 1024);
            assert!(fixture.heap.note_turn(), "the pending cycle still asks for a turn's end");
            assert!(fixture.heap.burst);
        }
        garbage_pair(&mut fixture, 1024);
        assert!(!fixture.heap.note_turn());
        assert!(!fixture.heap.burst && !fixture.heap.turn_major && !fixture.heap.turn_forced);
        assert_eq!(fixture.heap.major_limit(), 150 << 20, "the ordinary limit again");
        assert!(!fixture.heap.due_at_turn());
    }

    /// Puts `heap` in burst mode with a turn's end seen.
    fn in_burst(heap: &mut super::Heap) {
        heap.burst = true;
        heap.turns += 1;
    }

    /// A heap whose turns end starts its major cycle at a turn's end, where the turn's
    /// burst is dead: inside a turn the growth is four times as large, and the state ends
    /// with the second major in a row that saw no turn end.
    #[test]
    fn a_heap_with_turns_defers_its_major_cycle_to_a_turns_end() {
        let mut fixture = Fixture::small();
        fixture.heap.size_after_major = 100 << 20;
        assert_eq!(fixture.heap.major_limit(), 150 << 20, "no turn has ended");
        in_burst(&mut fixture.heap);
        assert_eq!(fixture.heap.major_limit(), 300 << 20, "inside a turn");
        fixture.heap.stats.live_bytes = 200 << 20;
        assert!(!fixture.heap.major_due());
        assert!(fixture.heap.due_at_turn(), "the limit of a turn's end is the ordinary one");
        for limit in [300, 150] {
            collect(&mut fixture);
            fixture.heap.size_after_major = 100 << 20;
            assert_eq!(fixture.heap.major_limit(), limit << 20);
        }
        assert!(!fixture.heap.due_at_turn(), "the program stopped having turns");
    }

    /// The cycle a minor inside a turn left for the turn's end runs there, in that pause
    /// when the last major left a small heap and incrementally otherwise.
    #[test]
    fn a_turns_end_runs_the_major_a_minor_inside_the_turn_left_for_it() {
        let wanted = |fixture: &mut Fixture, after_major: usize| {
            in_burst(&mut fixture.heap);
            fixture.heap.size_after_major = after_major;
            fixture.heap.stats.live_bytes = 3 * after_major;
            fixture.heap.turn_major = true;
            fixture.heap.turn_forced = true;
            assert!(fixture.heap.note_turn());
            scrub_stack();
            assert!(fixture.heap.collect_at_turn(ptr::null()));
        };
        let mut fixture = Fixture::small();
        root_pair(&mut fixture, Value::NONE);
        collect_young(&mut fixture);
        wanted(&mut fixture, super::TURN_MAJOR_BYTES);
        assert!(!fixture.heap.marking, "a small heap is collected in the pause");
        assert_eq!(fixture.heap.stats().major_collections, 1);
        assert!(!fixture.heap.turn_major);

        wanted(&mut fixture, super::TURN_MAJOR_BYTES + 1);
        assert!(fixture.heap.marking, "a larger heap gets the incremental cycle");
        assert_eq!(fixture.heap.stats().major_collections, 1);
        collect(&mut fixture);
    }

    /// A budget minor inside a turn that keeps an appreciable part of what it examined asks
    /// the turn's end to size the nursery; one that frees nearly all does not.
    #[test]
    fn a_budget_minor_that_keeps_most_inside_a_turn_asks_for_the_turns_end() {
        let mut fixture = Fixture::small();
        in_burst(&mut fixture.heap);
        let minors = fixture.heap.stats().minor_collections;
        while fixture.heap.stats().minor_collections == minors {
            garbage_pair(&mut fixture, 1024);
        }
        assert!(!fixture.heap.turn_kept, "the minor freed most");
        assert!(!fixture.heap.turn_forced);

        let minors = fixture.heap.stats().minor_collections;
        let mut head = Value::NONE;
        while fixture.heap.stats().minor_collections == minors {
            head = value(fixture.pair(head, Value::NONE));
            let roots = fixture.roots();
            roots.stack[0] = head;
            roots.top = 1;
            roots.high_water = 1;
        }
        assert!(fixture.heap.turn_kept, "the list was live");
        assert!(fixture.heap.turn_forced);
    }

    /// An automatic cycle that an explicit collection supersedes freed nothing: it counts
    /// like one that ran to its end without freeing an eighth.
    #[test]
    fn a_superseded_automatic_cycle_counts_as_unproductive() {
        let mut fixture = Fixture::small();
        root_pair(&mut fixture, Value::NONE);
        collect_young(&mut fixture);
        for limit in [150, 200, 300, 300] {
            mark_to_completion(&mut fixture);
            collect(&mut fixture);
            fixture.heap.size_after_major = 100 << 20;
            fixture.heap.nursery.note_promotions(1);
            assert_eq!(fixture.heap.major_limit(), limit << 20);
        }
    }

    #[test]
    fn startup_floor_ends_once_minors_find_mostly_garbage() {
        let quiet_minor = |fixture: &mut Fixture| {
            for n in 0..64 {
                fixture.pair(int(n), Value::NONE);
            }
            collect_young(fixture);
        };
        let mut fixture = Fixture::small();
        fixture.heap.set_startup_major_floor(128 << 20);
        for _ in 1..super::super::STARTUP_QUIET_MINORS {
            quiet_minor(&mut fixture);
        }
        assert_eq!(fixture.heap.major_limit(), 128 << 20, "a startup graph may still grow");
        // A minor that keeps what it examines restarts the count.
        let kept = root_pair(&mut fixture, Value::NONE);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, kept));
        for _ in 1..super::super::STARTUP_QUIET_MINORS {
            quiet_minor(&mut fixture);
        }
        assert_eq!(fixture.heap.major_limit(), 128 << 20, "the count restarted");
        quiet_minor(&mut fixture);
        assert_eq!(fixture.heap.major_limit(), super::super::MAJOR_FLOOR, "the program churns");
    }

    #[test]
    fn major_floor_defers_small_old_heaps_and_growth_still_applies_above_it() {
        let mut fixture = Fixture::new(HeapConfig {
            reserve_bytes: ARENA_SIZE,
            budget_bytes: 2 << 20,
            max_budget_bytes: 8 << 20,
            ..HeapConfig::default()
        });
        let heap = &mut fixture.heap;
        let floor = super::super::MAJOR_FLOOR;
        assert_eq!(heap.major_limit(), floor);
        heap.stats.live_bytes = floor;
        assert!(!heap.major_due(), "the old heap has not passed the floor");
        heap.stats.live_bytes += 1;
        assert!(heap.major_due());
        heap.nursery.bytes = 8 << 20;
        assert_eq!(heap.major_limit(), floor, "nursery feedback is independent");
        // Under the floor, but grown by half above it.
        let after = 15_000_000;
        assert!(after < floor && after * 3 / 2 > floor + 1);
        heap.size_after_major = after;
        assert_eq!(heap.major_limit(), after * 3 / 2);
        assert!(!heap.major_due(), "now the growth threshold is higher");
        heap.set_major_growth_percent(0);
        assert!(
            heap.major_due(),
            "the configured growth now leaves only the floor"
        );
    }

    /// Leaf and external bytes are weighed against what a major would mark now, so a growing
    /// old graph does not start a major before its first one just because external memory
    /// passed four nurseries.
    #[test]
    fn leaf_trigger_weighs_against_the_current_old_generation() {
        let mut fixture = Fixture::new(HeapConfig {
            reserve_bytes: ARENA_SIZE,
            budget_bytes: 2 << 20,
            max_budget_bytes: 8 << 20,
            ..HeapConfig::default()
        });
        let heap = &mut fixture.heap;
        heap.set_startup_major_floor(128 << 20);
        heap.stats.external_bytes = 9 << 20;
        assert!(heap.major_due(), "past four nurseries with nothing else to mark");
        heap.stats.live_bytes = 40 << 20;
        assert!(!heap.major_due(), "a major would mark more than it could free");
        heap.stats.external_bytes = (40 << 20) + 1;
        assert!(heap.major_due());
    }

    /// Old large objects without references start a major once they outgrow what the last
    /// major left by its allowance (here the four-nursery floor), however small the rest of
    /// the old generation is.
    #[test]
    fn promoted_leaf_bytes_start_a_major() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let owner = root_pair(&mut fixture, int(1));
        collect(&mut fixture);
        assert_eq!(fixture.heap.large.old_leaf_bytes(), 0);
        assert!(!fixture.heap.major_due());
        let leaf = store_large_str(&mut fixture, owner);
        collect_young(&mut fixture);
        assert!(!is_old(&fixture, leaf), "the first minor keeps a fresh leaf young");
        assert_eq!(fixture.heap.large.old_leaf_bytes(), 0);
        assert!(!fixture.heap.major_due());
        collect_young(&mut fixture);
        assert!(is_old(&fixture, leaf));
        assert_eq!(fixture.heap.large.old_leaf_bytes(), LEAF);
        assert!(
            fixture.heap.major_due(),
            "9 MiB promoted past four nurseries"
        );
        collect(&mut fixture);
        assert_eq!(
            fixture.heap.large.old_leaf_bytes(),
            LEAF,
            "held by the owner"
        );
        assert_eq!(fixture.heap.large_after_major, LEAF);
        assert!(!fixture.heap.major_due());
        let marked = fixture.heap.size_after_major - LEAF;
        assert_eq!(fixture.heap.old_marked_bytes(), marked);
        assert_eq!(
            fixture.heap.large_limit(marked),
            LEAF + marked
                .max(LEAF / 200 * 50)
                .max(4 * fixture.heap.config.budget_bytes)
        );
        store_large_buffer(&mut fixture, owner, false);
        collect(&mut fixture);
        assert_eq!(fixture.heap.large.old_leaf_bytes(), 0);
    }

    /// A large leaf object a minor reaches for the first time through a barriered store into
    /// an old object stays young once, and the next minor rescans that object, so it still
    /// sees the reference: it promotes the leaf then.
    #[test]
    fn a_fresh_leaf_in_an_old_object_stays_young_once_and_its_owner_is_rescanned() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let owner = root_pair(&mut fixture, int(1));
        collect(&mut fixture);
        let leaf = store_large_str(&mut fixture, owner);
        collect_young(&mut fixture);
        assert!(!is_old(&fixture, leaf), "kept young once");
        assert_eq!(flags_of(&fixture, owner), PROMOTED, "watched again");
        assert!(is_held(&fixture, owner), "the next minor rescans the old referrer");
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert!(is_old(&fixture, leaf), "reached again through the held owner");
        assert_eq!(flags_of(&fixture, leaf), PROMOTED);
        assert!(fixture.heap.held.is_empty(), "nothing stayed young");
        assert_eq!(fixture.heap.large.old_leaf_bytes(), LEAF);
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Stores a fresh [`LEAF`]-byte str into slot `at` of the holder `owner` with the range
    /// barrier, which dirties a card of a big holder; returns the str hidden.
    #[inline(never)]
    fn store_large_str_at(fixture: &mut Fixture, owner: NonNull<Holder>, at: usize) -> usize {
        let leaf = fixture
            .heap
            .alloc(ObjKind::Str, ptr::null_mut(), LEAF)
            .expect("large str");
        // SAFETY: the holder is rooted and slot `at` is initialised and in bounds.
        unsafe {
            let holder = owner.as_ref();
            holder.items.add(at).write(value(leaf));
            fixture.heap.barrier_range(owner.cast(), holder.len, at..at + 1);
        }
        hide(leaf.addr().get())
    }

    /// A store of a fresh large leaf into an old object big enough for cards dirties one: a
    /// minor that keeps the leaf young keeps that card dirty, and the next one promotes it.
    #[test]
    fn a_card_referring_to_a_leaf_kept_young_stays_dirty_for_the_next_minor() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let owner = fixture.holder(&vec![Value::NONE; 4096]);
        fixture.roots().extra.push(value(owner));
        collect(&mut fixture);
        let leaf = store_large_str_at(&mut fixture, owner, 3000);
        assert!(fixture.heap.remembered.borrow().is_empty(), "a card, not the whole owner");
        collect_young(&mut fixture);
        assert!(!is_old(&fixture, leaf), "kept young once");
        assert_eq!(fixture.heap.verify(), Ok(()), "the card still records the edge");
        collect_young(&mut fixture);
        assert!(is_old(&fixture, leaf));
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Allocates a fresh [`LEAF`]-byte str and roots it in stack slot `slot`, a stable root;
    /// returns it hidden.
    #[inline(never)]
    fn root_large_str(fixture: &mut Fixture, slot: usize) -> usize {
        let leaf = fixture
            .heap
            .alloc(ObjKind::Str, ptr::null_mut(), LEAF)
            .expect("large str");
        let roots = fixture.roots();
        roots.stack[slot] = value(leaf);
        roots.top = roots.top.max(slot + 1);
        roots.high_water = roots.top;
        hide(leaf.addr().get())
    }

    /// The store barrier elision makes across a minor that kept a large leaf young: an owner
    /// young before the minor and a leaf only a stable root held across it, stored without
    /// a barrier after it (as a list's growth does after allocating), keep the leaf alive,
    /// because the next minor rescans everything that minor promoted.
    #[test]
    fn a_store_elided_across_a_minor_that_kept_a_leaf_young_keeps_it_alive() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let leaf = root_large_str(&mut fixture, 1);
        let pair = fixture.pair(int(1), Value::NONE);
        fixture.roots().stack[0] = value(pair);
        let owner = hide(pair.addr().get());
        collect_young(&mut fixture);
        assert!(!is_old(&fixture, leaf), "only a stable root held it: kept young once");
        assert_eq!(flags_of(&fixture, owner), PROMOTED);
        assert!(is_held(&fixture, owner), "promoted by a minor that kept a leaf young");
        let stored = fixture.roots().stack[1];
        let pair = fixture
            .heap
            .object_containing(unhide(owner))
            .expect("allocated")
            .cast::<Pair>();
        // SAFETY: the pair is allocated; this is the store an elided barrier skips.
        unsafe { (*pair.as_ptr()).second = stored };
        fixture.roots().stack[1] = Value::NONE;
        assert_eq!(fixture.heap.verify(), Ok(()));
        collect_young(&mut fixture);
        assert!(is_old(&fixture, leaf), "reached through the held owner");
        assert_eq!(fixture.heap.verify(), Ok(()));
    }

    /// Whether the next minor rescans the object hidden as `hidden` (`Heap::held`).
    #[inline(never)]
    fn is_held(fixture: &Fixture, hidden: usize) -> bool {
        let object = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated");
        fixture.heap.held.contains(&object)
    }

    /// A loop replacing a large str held by an old object (`s = b * n` in a module): each
    /// allocation runs a minor, which keeps the newest str young and frees the one before
    /// it young, so nothing is promoted, no major runs and memory stays at a few strs.
    #[test]
    fn replacing_a_large_leaf_in_a_loop_runs_no_major_and_bounds_memory() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let owner = root_pair(&mut fixture, int(1));
        collect(&mut fixture);
        let majors = fixture.heap.stats().major_collections;
        let minors = fixture.heap.stats().minor_collections;
        for _ in 0..16 {
            scrub_stack();
            store_large_str(&mut fixture, owner);
            assert_eq!(fixture.heap.verify(), Ok(()));
        }
        let stats = fixture.heap.stats();
        assert!(stats.minor_collections >= minors + 15, "every allocation ran a minor");
        assert_eq!(stats.major_collections, majors, "no leaf was promoted");
        assert_eq!(fixture.heap.large.old_leaf_bytes(), 0);
        assert!(
            stats.peak_committed_bytes < 4 * LEAF + (8 << 20),
            "a few strs, not one per iteration: {}",
            stats.peak_committed_bytes
        );
    }

    /// The mapping of a large object a sweep freed stays cached for the next large object,
    /// but committing new arena pages gives it back first, so the cache never adds to the
    /// peak.
    #[test]
    fn new_arena_pages_give_back_cached_large_mappings() {
        // A nursery big enough that filling the committed arenas runs no collection.
        let mut fixture = Fixture::new(HeapConfig {
            reserve_bytes: 256 * ARENA_SIZE,
            budget_bytes: 64 << 20,
            max_budget_bytes: 64 << 20,
            ..HeapConfig::default()
        });
        register_str(&mut fixture);
        let owner = root_pair(&mut fixture, int(1));
        store_large_str(&mut fixture, owner);
        store_large_buffer(&mut fixture, owner, false);
        collect_young(&mut fixture);
        assert_eq!(fixture.heap.large.cached_bytes(), LEAF, "the dead str's mapping");
        let minors = fixture.heap.stats().minor_collections;
        let committed = fixture.heap.arenas.committed_bytes();
        while fixture.heap.arenas.committed_bytes() == committed {
            fixture.pair(int(2), Value::NONE);
        }
        assert_eq!(
            fixture.heap.stats().minor_collections,
            minors,
            "no sweep trimmed it"
        );
        assert!(fixture.heap.large.cached_bytes() <= 1 << 20);
    }

    /// A minor that starts a major cycle before an allocation of a nursery or more finishes
    /// the cycle at once, so the garbage it finds is freed before that allocation.
    #[test]
    fn a_major_started_before_a_nursery_sized_allocation_finishes_at_once() {
        let mut fixture = Fixture::small();
        register_str(&mut fixture);
        let owner = root_pair(&mut fixture, int(1));
        collect(&mut fixture);
        let leaf = store_large_str(&mut fixture, owner);
        collect_young(&mut fixture);
        collect_young(&mut fixture);
        assert!(is_old(&fixture, leaf));
        store_large_buffer(&mut fixture, owner, false);
        let majors = fixture.heap.stats().major_collections;
        let budget = fixture.heap.config.budget_bytes;
        scrub_stack();
        fixture.heap.alloc_buffer(budget).expect("buffer");
        assert_eq!(fixture.heap.stats().major_collections, majors + 1);
        assert!(!fixture.heap.marking);
        // The str was the only old leaf object (its mapping may hold the new buffer now).
        assert_eq!(
            fixture.heap.large.old_leaf_bytes(),
            0,
            "freed before the allocation"
        );
    }

    /// The size of the strs of [`store_large_str`]: past the leaf trigger's four-nursery
    /// floor.
    const LEAF: usize = 9 << 20;

    /// Registers `Str`, a kind without references, for the strs of [`store_large_str`].
    fn register_str(fixture: &mut Fixture) {
        const unsafe fn size(_: NonNull<GcHeader>) -> usize {
            LEAF
        }
        let ops = KindOps {
            trace: None,
            size,
            release: None,
        };
        fixture.heap.register_kind(ObjKind::Str, ops);
    }

    /// Stores a fresh [`LEAF`]-byte str (a kind without references) in the second field of
    /// the pair `owner`; returns it hidden.
    #[inline(never)]
    fn store_large_str(fixture: &mut Fixture, owner: usize) -> usize {
        let leaf = fixture
            .heap
            .alloc(ObjKind::Str, ptr::null_mut(), LEAF)
            .expect("large str");
        let owner = fixture
            .heap
            .object_containing(unhide(owner))
            .expect("allocated");
        // SAFETY: the owner is an allocated pair and nothing else refers to its fields.
        unsafe {
            (*owner.cast::<Pair>().as_ptr()).second = value(leaf);
        }
        fixture.heap.barrier(owner);
        hide(leaf.addr().get())
    }

    #[test]
    fn registering_an_object_twice_queues_it_once() {
        let mut fixture = Fixture::small();
        let (parent, _) = finalizable_pair(&mut fixture);
        register_finalizer(&mut fixture, parent);
        collect(&mut fixture);
        assert_eq!(fixture.heap.finalizers_pending(), 1);
        assert_eq!(pop_finalizer(&mut fixture), Some(parent));
        assert_eq!(pop_finalizer(&mut fixture), None);
        fixture.heap.queue_all_finalizers();
        assert_eq!(
            fixture.heap.finalizers_pending(),
            0,
            "a finalized object is never queued again"
        );
    }

    /// Allocates a pair held only by an array in this frame and collects with `floor`;
    /// returns the pair hidden.
    #[inline(never)]
    fn collect_with_floor_below(fixture: &mut Fixture, floor: *const u8) -> usize {
        let pair = fixture.pair(int(5), Value::NONE);
        let held = black_box([pair.addr().get()]);
        let hidden = hide(held[0]);
        scrub_stack();
        fixture.heap.collect_with_native_floor(floor);
        black_box(&held);
        hidden
    }

    #[test]
    fn a_native_floor_hides_the_stack_below_it_from_the_scan() {
        let mut fixture = Fixture::small();
        let floor_local = black_box(0_u8);
        let floor = &raw const floor_local;
        collect_with_floor_below(&mut fixture, floor);
        #[cfg(debug_assertions)]
        for hit in &fixture.heap.conservative_hits {
            assert!(
                hit.register || hit.location >= floor.addr(),
                "stack word {:#x} at {:#x}, below the floor {:#x}, was scanned",
                hit.word,
                hit.location,
                floor.addr()
            );
        }
        assert!(
            fixture.heap.native_floor.is_none(),
            "the floor applies to one collection"
        );
        black_box(&floor_local);
    }

    #[test]
    fn a_floor_off_the_stack_falls_back_to_the_full_scan() {
        let mut fixture = Fixture::small();
        let kept = collect_with_floor_below(&mut fixture, ptr::null());
        assert_eq!(
            first_of(&fixture, kept),
            int(5),
            "a local kept its object alive"
        );
    }

    #[test]
    fn the_weak_sweep_is_told_the_collection_kind() {
        let mut fixture = Fixture::small();
        collect_young(&mut fixture);
        collect(&mut fixture);
        mark_to_completion(&mut fixture);
        collect_young(&mut fixture);
        assert_eq!(
            fixture.roots().sweep_kinds,
            [
                CollectionKind::Minor,
                CollectionKind::Major,
                CollectionKind::Major
            ],
            "finishing a cycle from collect_young is a major sweep"
        );
    }

    /// Allocates an unreachable pair with both fields set and returns it hidden.
    #[inline(never)]
    fn dirty_garbage_pair(fixture: &mut Fixture) -> usize {
        let pair = fixture.pair(int(9), int(9));
        hide(pair.addr().get())
    }

    /// Allocates a pair through `Heap::alloc` alone and returns it hidden.
    #[inline(never)]
    fn fresh_pair(fixture: &mut Fixture) -> usize {
        let pair = fixture
            .heap
            .alloc(PAIR, ptr::null_mut(), size_of::<Pair>())
            .expect("pair");
        hide(pair.addr().get())
    }

    #[test]
    fn a_reused_slot_is_zeroed_by_allocation() {
        let mut fixture = Fixture::small();
        let garbage = dirty_garbage_pair(&mut fixture);
        collect(&mut fixture);
        assert_reclaimed(&fixture, garbage);
        let fresh = fresh_pair(&mut fixture);
        assert_eq!(fresh, garbage, "the freed slot is reused");
        assert_eq!(first_of(&fixture, fresh), Value::from_bits(0));
    }

    /// Whether the object hidden as `hidden` is still allocated.
    #[inline(never)]
    fn is_allocated(fixture: &Fixture, hidden: usize) -> bool {
        fixture.heap.object_containing(unhide(hidden)).is_some()
    }

    /// The buffer of the holder hidden as `hidden`, hidden.
    #[inline(never)]
    fn buffer_of(fixture: &Fixture, hidden: usize) -> usize {
        let holder = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated")
            .cast::<Holder>();
        // SAFETY: the holder is allocated.
        let items = unsafe { holder.as_ref() }.items;
        hide(items.addr() - GcHeader::SIZE)
    }

    /// The values of the holder hidden as `hidden`.
    #[inline(never)]
    fn values_of(fixture: &Fixture, hidden: usize) -> Vec<Value> {
        let holder = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated")
            .cast::<Holder>();
        // SAFETY: the holder is allocated and its first `len` items are initialised.
        unsafe {
            let holder = holder.as_ref();
            slice::from_raw_parts(holder.items, holder.len).to_vec()
        }
    }

    /// Roots, in stack slot 0, a holder whose buffer keeps two fresh pairs and an int;
    /// returns the holder and the first pair, hidden.
    #[inline(never)]
    fn rooted_holder(fixture: &mut Fixture) -> (usize, usize) {
        let first = fixture.pair(int(1), Value::NONE);
        let second = fixture.pair(int(2), Value::NONE);
        let holder = fixture.holder(&[value(first), value(second), int(3)]);
        let roots = fixture.roots();
        roots.stack[0] = value(holder);
        roots.top = 1;
        roots.high_water = 1;
        (hide(holder.addr().get()), hide(first.addr().get()))
    }

    #[test]
    fn heap_buffers_live_and_die_with_their_owner() {
        let mut fixture = Fixture::small();
        let (holder, first) = rooted_holder(&mut fixture);
        let buffer = buffer_of(&fixture, holder);
        collect(&mut fixture);
        assert_eq!(fixture.heap.verify(), Ok(()));
        assert!(is_allocated(&fixture, buffer));
        assert_eq!(first_of(&fixture, first), int(1));
        assert_eq!(values_of(&fixture, holder)[2], int(3));
        fixture.roots().top = 0;
        // Clears the region the helper frames used, where the next helper's frame will sit.
        scrub_stack();
        collect(&mut fixture);
        assert_reclaimed(&fixture, holder);
        assert_reclaimed(&fixture, buffer);
        assert_reclaimed(&fixture, first);
    }

    /// Grows the buffer of the holder hidden as `hidden` to room for `capacity` values,
    /// through `Heap::resize_buffer`, and stores it into the holder behind the barrier.
    #[inline(never)]
    fn grow_holder(fixture: &mut Fixture, hidden: usize, capacity: usize) {
        let holder = fixture
            .heap
            .object_containing(unhide(hidden))
            .expect("allocated")
            .cast::<Holder>();
        // SAFETY: the holder is allocated and rooted, so its buffer stays alive.
        let (items, len) = unsafe { ((*holder.as_ptr()).items, (*holder.as_ptr()).len) };
        let items = NonNull::new(items.cast::<u8>()).expect("a buffer");
        let used = len * size_of::<Value>();
        // SAFETY: the buffer came from `alloc_buffer` and holds `used` bytes.
        let grown = unsafe {
            fixture
                .heap
                .resize_buffer(items, used, capacity * size_of::<Value>())
        }
        .expect("buffer");
        // SAFETY: as above; the barrier records the new edge.
        unsafe {
            (*holder.as_ptr()).items = grown.cast::<Value>().as_ptr();
        }
        fixture.heap.barrier(holder.cast());
    }

    #[test]
    fn a_resized_buffer_keeps_its_values_and_the_old_one_dies() {
        let mut fixture = Fixture::small();
        let (holder, first) = rooted_holder(&mut fixture);
        collect_young(&mut fixture);
        let old_buffer = buffer_of(&fixture, holder);
        grow_holder(&mut fixture, holder, 8);
        let new_buffer = buffer_of(&fixture, holder);
        assert_ne!(new_buffer, old_buffer);
        assert_eq!(
            fixture.heap.verify(),
            Ok(()),
            "the barrier recorded the young buffer"
        );
        collect_young(&mut fixture);
        assert!(is_allocated(&fixture, new_buffer));
        assert_eq!(values_of(&fixture, holder)[0].addr(), unhide(first));
        assert_eq!(values_of(&fixture, holder)[2], int(3));
        scrub_stack();
        collect(&mut fixture);
        assert_reclaimed(&fixture, old_buffer);
        assert_eq!(first_of(&fixture, first), int(1));
    }

    #[test]
    fn small_buffers_grow_in_place_within_their_slot() {
        let mut fixture = Fixture::small();
        // 4500 bytes plus the header take a 5120-byte slot.
        let buffer = fixture.heap.alloc_buffer(4500).expect("buffer");
        // SAFETY: the fresh buffer holds 4500 writable bytes.
        unsafe { buffer.as_ptr().write_bytes(7, 4500) };
        // SAFETY: `buffer` is alive (a local holds it) and holds 4500 bytes.
        let grown = unsafe { fixture.heap.resize_buffer(buffer, 4500, 5000) }.expect("grown");
        assert_eq!(grown, buffer, "the slot already holds the new size");
        // SAFETY: as above; 6000 bytes need the next class.
        let moved = unsafe { fixture.heap.resize_buffer(grown, 4500, 6000) }.expect("moved");
        assert_ne!(moved, grown, "past the slot the buffer is copied");
        // SAFETY: the copy holds the first 4500 bytes.
        unsafe { assert_eq!(moved.as_ptr().add(4499).read(), 7) };
        black_box(moved);
    }

    #[test]
    fn large_buffers_grow_in_place_within_their_reservation() {
        let mut fixture = Fixture::small();
        let size = 1 << 20;
        let buffer = fixture.heap.alloc_buffer(size).expect("buffer");
        // SAFETY: the fresh buffer holds `size` writable bytes.
        unsafe { buffer.as_ptr().write_bytes(7, size) };
        let before = fixture.heap.stats().bytes_allocated;
        // SAFETY: `buffer` is alive (a local holds it) and holds `size` bytes.
        let grown =
            unsafe { fixture.heap.resize_buffer(buffer, size, size + size / 8) }.expect("grown");
        assert_eq!(grown, buffer, "grown in place");
        assert!(
            fixture.heap.stats().bytes_allocated > before,
            "growth counts as allocation"
        );
        // SAFETY: the grown buffer holds the old bytes and the new zeroed ones.
        unsafe {
            assert_eq!(grown.as_ptr().add(size - 1).read(), 7);
            assert_eq!(grown.as_ptr().add(size + size / 8 - 1).read(), 0);
        }
        // SAFETY: as above; four times the size exceeds the doubled reservation.
        let moved = unsafe { fixture.heap.resize_buffer(grown, size, 4 * size) }.expect("moved");
        assert_ne!(moved, grown, "past the reservation the buffer is copied");
        // SAFETY: the copy holds the first `size` bytes.
        unsafe { assert_eq!(moved.as_ptr().add(size - 1).read(), 7) };
        black_box(moved);
    }

    /// Allocates a large buffer, makes it old, moves it past its reservation and returns the
    /// hidden header address of the buffer left behind.
    #[inline(never)]
    fn moved_old_buffer(fixture: &mut Fixture) -> usize {
        let size = 1 << 20;
        let buffer = fixture.heap.alloc_buffer(size).expect("buffer");
        fixture.heap.promote_all();
        // SAFETY: a local holds `buffer`, which holds `size` bytes; four times the size
        // exceeds its reservation.
        let moved = unsafe { fixture.heap.resize_buffer(buffer, size, 4 * size) }.expect("moved");
        assert_ne!(moved, buffer, "past the reservation the buffer is copied");
        black_box(moved);
        hide(buffer.as_ptr().wrapping_sub(GcHeader::SIZE).addr())
    }

    #[test]
    fn a_regrown_large_buffer_reserves_room_to_keep_growing() {
        let mut fixture = Fixture::small();
        let size = 1 << 20;
        let buffer = fixture.heap.alloc_buffer(size).expect("buffer");
        // SAFETY: a local holds `buffer`, which holds `size` bytes; three times the size
        // exceeds its doubled reservation.
        let moved = unsafe { fixture.heap.resize_buffer(buffer, size, 3 * size) }.expect("moved");
        assert_ne!(moved, buffer, "past the reservation the buffer is copied");
        // SAFETY: `moved` holds `3 * size` bytes; seven times the size fits eight times its
        // pages.
        let grown =
            unsafe { fixture.heap.resize_buffer(moved, 3 * size, 7 * size) }.expect("grown");
        assert_eq!(
            grown, moved,
            "a replacement reserves room to keep growing in place"
        );
        black_box(grown);
    }

    #[test]
    fn a_moved_large_buffer_is_freed_by_the_next_minor() {
        let mut fixture = Fixture::small();
        let old = moved_old_buffer(&mut fixture);
        assert!(
            !is_old(&fixture, old),
            "the copy left behind is young again"
        );
        assert_eq!(flags_of(&fixture, old), GcFlags::EMPTY);
        collect_young(&mut fixture);
        assert_reclaimed(&fixture, old);
    }

    /// Roots a large buffer in stack slot 0 (its owner), makes it old, marks it in a major
    /// cycle left running, moves it past its reservation with the root moved to the copy, and
    /// returns the hidden header address of the buffer left behind.
    #[inline(never)]
    fn buffer_moved_while_marked(fixture: &mut Fixture) -> usize {
        let old = root_large_buffer(fixture, 0);
        fixture.heap.promote_all();
        mark_to_completion(fixture);
        let size = 16 << 10;
        let header = fixture
            .heap
            .object_containing(unhide(old))
            .expect("allocated");
        // SAFETY: a buffer's data follows its header in the same allocation.
        let buffer = unsafe { header.cast::<u8>().add(GcHeader::SIZE) };
        // SAFETY: the root keeps `buffer`, which holds `size` bytes; a megabyte exceeds what a
        // buffer in a pool chunk may grow to in place.
        let moved = unsafe { fixture.heap.resize_buffer(buffer, size, 1 << 20) }.expect("moved");
        assert_ne!(moved, buffer, "past the reservation the buffer is copied");
        // SAFETY: as above, for the copy.
        let copy = unsafe { moved.sub(GcHeader::SIZE) }.cast::<GcHeader>();
        fixture.roots().stack[0] = value(copy);
        old
    }

    #[test]
    fn a_buffer_the_running_major_marked_stays_old_when_moved() {
        // float_ops under `--jit=on --gc-verify` (Nov 18): the cycle's sweep kept the demoted
        // buffer (marked) and made it old again without `OLD`/`WATCH` in its header.
        let mut fixture = Fixture::small();
        fixture.heap.set_verify(true);
        let old = buffer_moved_while_marked(&mut fixture);
        assert!(is_old(&fixture, old), "marked by the cycle: not demoted");
        assert_eq!(flags_of(&fixture, old), PROMOTED);
        finish_cycle(&mut fixture);
        assert!(is_old(&fixture, old), "survives the cycle that marked it");
        assert_eq!(flags_of(&fixture, old), PROMOTED);
    }

    #[test]
    fn buffers_count_as_heap_allocation() {
        let mut fixture = Fixture::small();
        let before = fixture.heap.stats().bytes_allocated;
        let buffer = fixture.heap.alloc_buffer(1000).expect("buffer");
        assert!(buffer.addr().get().is_multiple_of(16));
        assert_eq!(fixture.heap.stats().bytes_allocated - before, 1024);
        black_box(buffer);
    }
}
