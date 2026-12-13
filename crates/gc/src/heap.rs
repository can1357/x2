//! [`Heap`]: allocation, the address-to-object lookup, the write barrier, collection
//! triggers and the introspection the Python `gc` module needs.
//!
//! The interpreter owns one `Heap` and passes `&mut Heap` to every allocating helper; there
//! is no hidden global heap. The handle is `!Send` and `!Sync`: one mutator at a time uses
//! it, the thread holding the interpreter's GIL (ADR 0088), and the root source reports the
//! other threads' saved roots and parked native-stack ranges ([`Roots::conservative`]).
//! Collection lives in [`collect`],
//! finalizer registration in [`finalize`] and the verifier in [`verify`].
//!
//! The fast path bumps a size-class cursor inside a grant approved against the byte and object
//! limits. Slow paths count grants up front; exact snapshots subtract their unused tails.

mod cards;
mod collect;
mod cycles;
mod finalize;
mod image;
mod log;
mod pacing;
mod verify;

pub use log::{CollectionLog, CollectionRecord};

#[cfg(not(target_os = "emscripten"))]
use core::arch::naked_asm;
use core::cell::{Cell, RefCell};
use core::ffi::c_void;
use core::hint::cold_path;
use core::mem::MaybeUninit;
use core::num::NonZeroU64;
use core::ptr::{self, NonNull};
use core::time::Duration;
use std::collections::HashSet;

use abi::{GcFlags, GcHeader, ObjKind, OpaqueType};

pub use collect::{CollectionKind, Liveness, RootSource, Roots, ValueStack};

#[cfg(debug_assertions)]
pub use collect::ConservativeHit;
use finalize::Finalizers;
use pacing::{DEFAULT_BUDGET, DEFAULT_MAX_BUDGET, MAJOR_FLOOR, Nursery, STARTUP_QUIET_MINORS};

use crate::arena::{
    Arenas, Cursor, Cursors, FunctionCursors, NoscanCursors, Release, SharedCursors, Space,
};
use crate::error::HeapError;
use crate::kind::{KindOps, KindTable};
use crate::large::{self, LargeObjects};
use crate::native_stack::{NativeFloor, StackBase};
use crate::size_class::{CLASS_COUNT, GT_CLASS_COUNT, LARGE_LAYOUT, SizeClass};
use crate::span::SpanQueue;
use crate::trace::Tracer;

/// Sizing and debugging knobs fixed at heap creation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HeapConfig {
    /// Address space reserved for small-object arenas; the small-object heap cannot grow
    /// beyond it. Reserved space costs no memory until arenas are opened in it.
    pub reserve_bytes: usize,
    /// Starting and minimum nursery size: heap bytes (plus external bytes noted) allocated
    /// between minor collections. During a major cycle, a slice runs every quarter of the
    /// active nursery.
    pub budget_bytes: usize,
    /// Maximum adaptive nursery size. Set no higher than `budget_bytes` for a fixed nursery.
    pub max_budget_bytes: usize,
    /// How far the old generation may grow past its size after the last major collection
    /// before the next major cycle starts, in percent (50: to 1.5 times). The general
    /// threshold is never below 32 MiB or the starting nursery, whichever is larger.
    pub major_growth_percent: u32,
    /// Start in stress mode: collect at every allocation (`--gc-stress`), to expose missing
    /// roots and barriers quickly. Switchable later with [`Heap::set_stress`].
    pub stress: bool,
    /// Replaces normal pacing with one full collection before this 1-based heap allocation.
    pub collect_at: Option<NonZeroU64>,
    /// Run [`Heap::verify`] around every collection step and panic on the first error
    /// (`--gc-verify`, Gate 7). Switchable later with [`Heap::set_verify`].
    pub verify: bool,
    /// Take the arena reservation of a dropped recycling heap of the same `reserve_bytes`,
    /// its used pages still committed, and leave this one's for the next on drop: for
    /// interpreter heaps that start and exit together (workers), which then skip the
    /// `munmap` at exit and the page faults at the next start.
    pub recycle: bool,
}

/// Buckets of [`HeapStats::pause_histogram`].
pub const PAUSE_BUCKETS: usize = 32;

/// How many times its pages a large buffer that replaces an outgrown one reserves: a buffer
/// that keeps growing (a list being filled) then grows in place up to eight times its size,
/// leaving no dead copy behind on the way. Untouched pages are address space only; in a pool
/// chunk the reservation is a preference, and `large.rs` keeps one of an object under 1 MiB
/// below a huge page.
#[cfg(not(target_os = "emscripten"))]
const GROWN_RESERVE: usize = 8;

/// The cursor small objects of one kind and size come from ([`Heap::alloc_site`]), with
/// what their header needs.
#[derive(Clone, Copy, Debug)]
pub struct AllocSite {
    /// Byte offset of the cursor in its heap.
    cursor: u32,
    /// Slot size of the class.
    bytes: u16,
    /// The header's `layout`: the class index.
    layout: u8,
    release: Release,
    kind: ObjKind,
}

/// Maximum size of one contiguous refill grant, in slots.
const MAX_RUN_SLOTS: usize = 512;

/// Whether every allocation collects; the argument of [`Heap::set_stress`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stress {
    /// Collect when the nursery or the object threshold runs out.
    Off,
    /// Run a collection step at every allocation: a minor collection, or a small marking
    /// slice while a major cycle is in progress; every eighth minor starts a major cycle.
    On,
}

/// `X2_NURSERY_KB` is a fixed-size measurement knob; without it, start at 2 MiB.
/// Starting larger raised peak RSS above CPython's on most benchmark kernels.
fn fixed_budget_bytes() -> Option<usize> {
    std::env::var("X2_NURSERY_KB")
        .ok()
        .and_then(|kib| kib.trim().parse::<usize>().ok())
        .filter(|&kib| kib > 0)
        .and_then(|kib| kib.checked_mul(1024))
}

impl Default for HeapConfig {
    fn default() -> Self {
        let fixed = fixed_budget_bytes();
        Self {
            #[cfg(not(target_os = "emscripten"))]
            reserve_bytes: 64 << 30,
            #[cfg(target_os = "emscripten")]
            reserve_bytes: 64 << 20,
            budget_bytes: fixed.unwrap_or(DEFAULT_BUDGET),
            max_budget_bytes: fixed.unwrap_or(DEFAULT_MAX_BUDGET),
            major_growth_percent: 50,
            stress: false,
            collect_at: None,
            verify: false,
            recycle: false,
        }
    }
}

/// Allocation and collection counters.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct HeapStats {
    /// Bytes handed out since the heap was created: slot sizes for small objects, whole
    /// pages for large ones.
    pub bytes_allocated: u64,
    /// Objects allocated since the heap was created.
    pub objects_allocated: u64,
    /// Bytes live objects currently own outside the heap, as reported to
    /// [`Heap::note_external_alloc`] and [`Heap::note_external_free`] and returned by
    /// release functions.
    pub external_bytes: usize,
    /// Collections completed: minor plus major.
    pub collections: u64,
    /// Minor collections completed.
    pub minor_collections: u64,
    /// Major collections completed, incremental or not.
    pub major_collections: u64,
    /// Incremental marking slices run.
    pub mark_slices: u64,
    /// Minor collections completed since the last major collection.
    pub minor_collections_since_major: u64,
    /// Objects freed by collections or retired immediately.
    pub objects_collected: u64,
    /// Objects freed by minor collections so far.
    pub minor_objects_collected: u64,
    /// Objects freed by major collections so far.
    pub major_objects_collected: u64,
    /// Young objects examined by minor collections, including those retained for finalizers.
    pub minor_candidates: u64,
    /// Objects examined by major collections so far: every object each final phase swept.
    pub major_candidates: u64,
    /// Time spent in minor collections so far.
    pub minor_time: Duration,
    /// Time spent in major cycles so far: marking slices and final phases.
    pub major_time: Duration,
    /// Bytes freed by collections or immediate retirement, counted like `bytes_allocated`.
    pub bytes_collected: u64,
    /// Young objects that survived a collection and became old, so far.
    pub promoted_objects: u64,
    /// Objects left allocated by the last collection.
    pub live_objects: usize,
    /// Heap bytes those objects occupy.
    pub live_bytes: usize,
    /// Objects found dead and queued for finalization, so far.
    pub finalizers_queued: u64,
    /// Objects queued for finalization and not yet taken by [`Heap::pop_finalizer`].
    pub finalizers_pending: usize,
    /// Memory the heap has committed, including cached arena chunks and large mappings.
    pub committed_bytes: usize,
    /// The highest `committed_bytes` so far.
    pub peak_committed_bytes: usize,
    /// Duration of the last pause: a minor collection, a marking slice or a major
    /// collection's final phase.
    pub last_pause: Duration,
    /// Longest pause so far.
    pub max_pause: Duration,
    /// Sum of all pauses.
    pub total_pause: Duration,
    /// Every pause, by duration: bucket `i` counts pauses of `2**i` to `2**(i + 1)`
    /// microseconds; bucket 0 also counts shorter ones and the last bucket longer ones.
    pub pause_histogram: [u64; PAUSE_BUCKETS],
}

/// Where the heap's memory lies ([`Heap::usage`]): arena slots by size class, large objects
/// and the collector's own bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HeapUsage {
    /// Per size class (index of [`SizeClass::from_index`]): the arenas open, each one
    /// committed chunk.
    pub class_arenas: [usize; CLASS_COUNT],
    /// Per size class: bytes of the allocated slots in those arenas.
    pub class_used_bytes: [usize; CLASS_COUNT],
    /// Large objects allocated.
    pub large_objects: usize,
    /// Bytes mapped for them.
    pub large_bytes: usize,
    /// Touched bytes of freed large mappings and idle pool pages kept for reuse.
    pub large_cached_bytes: usize,
    /// Rust-heap bytes of arena descriptors, side bitmaps and chunk lists.
    pub side_bytes: usize,
    /// Rust-heap bytes reserved by the mark stack, the weak-key entries waiting for their
    /// keys and the remembered set.
    pub collector_bytes: usize,
}

/// Sees every allocation and the death of every object allocated while it is installed
/// ([`Heap::set_alloc_observer`]; `tracemalloc`). Neither function may use the heap.
#[derive(Clone, Copy, Debug)]
pub struct AllocObserver {
    /// Called after each allocation with the new object and the size asked for.
    pub allocated: fn(NonNull<GcHeader>, usize),
    /// Called before the slot is freed, by sweep or when a discarded bytes object retires.
    pub freed: fn(NonNull<GcHeader>),
}

/// Checkpoint for `bytes::from_filled` to retire unused allocations without charging the nursery.
pub struct UnpublishedAllocation {
    epoch: u64,
    allocated: u64,
}

/// The garbage-collected heap of one interpreter.
pub struct Heap {
    /// One outstanding grant per size class and release policy.
    cursors: SharedCursors,
    /// Size classes with grants to inspect or retire, by release policy.
    grants: [u64; 2],
    bytes_limit: u64,
    objects_limit: u64,
    /// Allocation totals include reserved but unconsumed slots; [`Self::stats`] subtracts
    /// those slots. All other counters are exact here as well as in snapshots.
    stats: HeapStats,
    arenas: Arenas,
    large: LargeObjects,
    kinds: KindTable,
    /// The embedder's precise roots and weak tables; see [`Heap::set_root_source`].
    roots: Option<NonNull<dyn RootSource>>,
    /// The mark stack. Gray objects stay on it between the slices of a major cycle; the
    /// buffer is reused between collections.
    tracer: Tracer,
    /// Green Tea FIFO queue of `8 KiB` spans containing gray (`seen & !scanned`) slots.
    span_queue: SpanQueue,
    /// Unmarked medium-arena (`> 512 B`) and large-object worklist (Green Tea fallback).
    medium_work: Vec<NonNull<GcHeader>>,
    /// Old objects stored into since the last collection: every object with `REMEMBERED`.
    /// The barrier's slow path appends through a shared reference.
    remembered: RefCell<Vec<NonNull<GcHeader>>>,
    /// Partial writes on old, watched owners; a whole-owner barrier supersedes these cards.
    cards: RefCell<cards::DirtyCards>,
    card_cache_base: Cell<*const u64>,
    /// Set while a major marking cycle is in progress.
    marking: bool,
    stack_base: StackBase,
    /// The native-stack floor of the collection in progress: stack words below it are not scanned.
    native_floor: Option<usize>,
    /// Native roots saved before entering a collecting operation.
    entry_roots: Option<EntryRoots>,
    /// The cyclic-garbage census of an explicit collection in progress
    /// ([`Heap::collect_with_native_floor`]): `Some` while one is wanted, accumulating
    /// what each major collection's census finds; `None` otherwise (automatic collections
    /// never take one).
    cyclic_census: Option<usize>,
    /// Addresses of objects a census counted that the finalizers kept for one more cycle:
    /// the next census does not count them again. Freed objects leave it after every sweep.
    census_counted: HashSet<usize>,
    /// Whether an explicit collection keeps the cyclic garbage its census counts
    /// ([`Heap::set_save_cyclic_garbage`]).
    save_garbage: bool,
    /// Cyclic garbage explicit collections kept, rooted until
    /// [`Heap::take_saved_garbage`] takes it.
    saved: Vec<NonNull<GcHeader>>,
    /// Set while a collection step runs; allocating then is a bug.
    collecting: bool,
    /// Whether every sweep so far poisoned what it freed ([`Self::poisons`]), so that every
    /// free slot holds zeros or `arena::POISON` and [`Self::verify`] may check them.
    always_poisoned: bool,
    /// Set while [`Heap::resize_buffer`] allocates the replacement of a buffer that outgrew
    /// its slot or reservation: a large replacement then reserves [`GROWN_RESERVE`] times
    /// its pages instead of twice.
    regrowing: bool,
    config: HeapConfig,
    nursery: Nursery,
    /// Whether the nursery, the object threshold and stress mode may trigger collections.
    automatic: bool,
    /// Objects allocated between minor collections that trigger one; 0 disables every
    /// automatic trigger except stress mode.
    allocation_threshold: usize,
    /// Whether the one-shot diagnostic collection has already run.
    collect_at_fired: bool,
    /// `stats.bytes_allocated` when the last collection finished.
    bytes_at_collection: u64,
    /// `stats.objects_allocated` when the last collection finished.
    objects_at_collection: u64,
    /// `stats.bytes_allocated` when the last marking slice (or the cycle start) finished.
    bytes_at_slice: u64,
    /// Desired fresh marks per normal slice, estimated from timed, nonterminal slices.
    slice_work: usize,
    /// Allocation interval that buys `slice_work` marks at the current cycle's byte rate.
    slice_bytes: u64,
    /// One automatic remark may return its remaining gray work to the incremental marker.
    remark_deferred: bool,
    /// `stats.objects_allocated` when the last marking slice (or the cycle start) finished.
    objects_at_slice: u64,
    /// Charges already retired in this collection or marking-slice interval (bytes, objects).
    reclaimed: (u64, u64),
    /// External bytes noted since the last collection; they count against the nursery.
    external_since_collection: usize,
    /// `external_since_collection` when the last marking slice (or the cycle start) finished:
    /// external bytes noted since then count against the slice allowance.
    external_at_slice: usize,
    /// Old bytes (heap plus external) left by the last major collection; the next major
    /// cycle starts once the old generation outgrows it by `major_growth_percent`.
    size_after_major: usize,
    /// Startup allowance, withdrawn once a major finds appreciable old garbage or minors
    /// find mostly garbage for a while ([`STARTUP_QUIET_MINORS`]).
    major_floor: usize,
    /// Automatic majors in a row that freed under an eighth of the old managed bytes, up to
    /// [`pacing::MAJOR_BACKOFF_LIMIT`]: each after the first doubles the growth the next
    /// cycle waits for ([`Self::major_limit`]).
    major_backoff: u32,
    /// Minors in a row, while a startup allowance holds, that kept under an eighth of the
    /// young bytes they examined.
    quiet_minors: u32,
    /// The first nursery's size when larger than the budget ([`Heap::set_startup_nursery`]);
    /// it lapses with the first collection.
    startup_nursery: usize,
    /// Objects and bytes in `stats.live_*` last counted as young survivors: those only a
    /// finalizer rescue reached, and the leaf objects a minor keeps young once.
    rescued: (usize, usize),
    /// Explicit measurement override for adaptive arena survivor aging.
    arena_aging: Option<bool>,
    /// The ordinary survivors the minor in progress keeps young.
    kept: Vec<NonNull<GcHeader>>,
    /// The objects the minor in progress promotes while it may keep objects
    /// young: the next minor rescans them if it does (`Heap::minor`).
    carried: Vec<NonNull<GcHeader>>,
    /// Old objects the next minor rescans, as it does remembered ones, because the last
    /// minor kept an object young: what it promoted or rescanned. They keep `WATCH`.
    /// Only old objects, which only a major frees; its sweep empties the list.
    held: Vec<NonNull<GcHeader>>,
    /// Bytes of large objects without references and of external memory the last major
    /// collection left alive ([`Heap::large_limit`]).
    large_after_major: usize,
    /// Minor collections run in stress mode since the last major cycle started.
    stress_minors: u32,
    /// [`Heap::verify`] calls so far (paces the freed-slot scan in stress mode).
    verifications: Cell<u32>,
    /// Objects frozen by the last [`Heap::freeze`]: permanent roots.
    frozen_objects: usize,
    /// Objects registered for finalization and the queue of dead ones.
    finalizers: Finalizers,
    /// The allocation observer, if any ([`Heap::set_alloc_observer`]).
    observer: Option<AllocObserver>,
    /// A directly loadable byte for JIT guards; `Option<AllocObserver>` has no stable tag.
    observer_active: u8,
    /// The conservative roots the last collection found (debug builds).
    #[cfg(debug_assertions)]
    conservative_hits: Vec<ConservativeHit>,
    /// The per-generation records of past collections ([`Heap::collection_log`]).
    log: CollectionLog,
    /// The generation a major collection is logged as ([`Heap::set_major_generation`]).
    major_generation: usize,
    /// `stats.major_time` when the last major collection was logged.
    major_time_logged: Duration,
    /// Whether a minor inside the turn left work for its end ([`Self::note_turn`]).
    turn_forced: bool,
    /// Whether the heap is in burst mode, where the turn rules hold ([`Self::note_turn`]).
    burst: bool,
    /// Turns in a row, in burst mode, under an eighth of the nursery budget.
    small_turns: u8,
    /// Turn ends the event loop reported ([`Self::note_turn`]).
    turns: u32,
    /// `turns` at the last major collection and at the one before it: a heap whose turns
    /// ended since then starts its cycles at a turn's end.
    turns_at_major: u32,
    turns_before_major: u32,
    /// Whether a minor inside a turn left old growth past the limit of a turn's end.
    turn_major: bool,
    /// Whether a budget minor inside the turn kept most of what it examined.
    turn_kept: bool,
    /// `stats.bytes_allocated` at the last turn end, and its growth over the turn that
    /// ended there: the turn's bytes, give or take the change of the unused grants.
    turn_start: u64,
    turn_bytes: u64,
    /// Whether the limit of a turn's end applies ([`Self::major_limit`]).
    at_turn: bool,
    /// The function space's cursors ([`Space::Functions`]): out of line and declared last,
    /// so the fields the generic allocation paths use lie as they did without the space.
    function_cursors: Box<FunctionCursors>,
    /// Size classes of `function_cursors` with grants to inspect or retire.
    function_grants: u64,
    /// The `noscan` leaf space's cursors ([`Space::Noscan`]), for Green Tea classes (`<= 512 B`).
    noscan_cursors: Box<NoscanCursors>,
    /// Size classes of `noscan_cursors` with grants to inspect or retire.
    noscan_grants: u64,
}

impl Heap {
    /// Creates an empty heap, reserving its arena address space below `2**47`. The first
    /// heap of the process also fixes glibc's mmap threshold (`scratch::fix_mmap_threshold`).
    pub fn new(config: HeapConfig) -> Result<Self, HeapError> {
        #[cfg(not(target_os = "emscripten"))]
        crate::scratch::fix_mmap_threshold();
        let mut heap = Self {
            cursors: [[Cursor::EMPTY; CLASS_COUNT]; 2],
            grants: [0; 2],
            bytes_limit: 0,
            objects_limit: 0,
            stats: HeapStats::default(),
            arenas: if config.recycle {
                Arenas::recycled(config.reserve_bytes)?
            } else {
                Arenas::reserve(config.reserve_bytes)?
            },
            large: LargeObjects::default(),
            kinds: KindTable::EMPTY,
            roots: None,
            tracer: Tracer::new(),
            span_queue: SpanQueue::new(),
            medium_work: Vec::new(),
            remembered: RefCell::new(Vec::new()),
            cards: RefCell::default(),
            card_cache_base: Cell::new(core::ptr::null()),
            marking: false,
            stack_base: StackBase::default(),
            native_floor: None,
            entry_roots: None,
            cyclic_census: None,
            census_counted: HashSet::new(),
            save_garbage: false,
            saved: Vec::new(),
            collecting: false,
            always_poisoned: true,
            regrowing: false,
            config,
            nursery: Nursery::new(config.budget_bytes, config.max_budget_bytes),
            automatic: true,
            allocation_threshold: usize::MAX,
            collect_at_fired: false,
            bytes_at_collection: 0,
            objects_at_collection: 0,
            bytes_at_slice: 0,
            slice_work: 8192,
            slice_bytes: config.budget_bytes.div_ceil(4) as u64,
            remark_deferred: false,
            objects_at_slice: 0,
            reclaimed: (0, 0),
            external_since_collection: 0,
            external_at_slice: 0,
            size_after_major: 0,
            major_floor: MAJOR_FLOOR,
            major_backoff: 0,
            quiet_minors: 0,
            startup_nursery: 0,
            rescued: (0, 0),
            arena_aging: match std::env::var("X2_MINOR_AGING").as_deref() {
                Ok("leaves") => Some(true),
                Ok("off") => Some(false),
                _ => None,
            },
            kept: Vec::new(),
            carried: Vec::new(),
            held: Vec::new(),
            large_after_major: 0,
            stress_minors: 0,
            verifications: Cell::new(0),
            frozen_objects: 0,
            finalizers: Finalizers::default(),
            observer: None,
            observer_active: 0,
            #[cfg(debug_assertions)]
            conservative_hits: Vec::new(),
            log: CollectionLog::default(),
            major_generation: 2,
            major_time_logged: Duration::ZERO,
            turn_forced: false,
            burst: false,
            small_turns: 0,
            turns: 0,
            turns_at_major: 0,
            turns_before_major: 0,
            turn_major: false,
            turn_kept: false,
            turn_start: 0,
            turn_bytes: 0,
            at_turn: false,
            function_cursors: Box::new([Cursor::EMPTY; CLASS_COUNT]),
            function_grants: 0,
            noscan_cursors: Box::new([Cursor::EMPTY; GT_CLASS_COUNT]),
            noscan_grants: 0,
        };
        heap.kinds.register(ObjKind::Buffer, BUFFER_OPS);
        heap.refresh_limits();
        // An inherited chunk's free slots hold the dropped heap's bytes, not zeros or poison.
        if heap.arenas.has_spare_chunks() {
            if heap.poisons() {
                heap.arenas.poison_spare_chunks();
            } else {
                heap.always_poisoned = false;
            }
        }
        Ok(heap)
    }

    /// Installs (or removes) the allocation observer. While one is installed every
    /// allocation, inlined fast paths included, takes the slow path (each cursor refill
    /// grants one slot), which reports it; small objects get the release bit so that the
    /// sweep reports their death.
    pub fn set_alloc_observer(&mut self, observer: Option<AllocObserver>) {
        self.observer = observer;
        self.observer_active = u8::from(observer.is_some());
        self.release_cursor_slots();
    }

    /// Whether an allocation observer is installed.
    pub const fn alloc_observed(&self) -> bool {
        self.observer_active != 0
    }

    /// Address of the allocation-observation flag (zero or one). A trace may retain this
    /// while its runtime keeps the heap at its final address and serializes access under the GIL.
    pub const fn alloc_observed_addr(&self) -> *const u8 {
        &raw const self.observer_active
    }

    /// The configured one-shot allocation ordinal and whether its collection ran.
    pub const fn collect_at_status(&self) -> Option<(NonZeroU64, bool)> {
        match self.config.collect_at {
            Some(ordinal) => Some((ordinal, self.collect_at_fired)),
            None => None,
        }
    }

    /// Switches stress mode at run time: with [`Stress::On`] every allocation runs a
    /// collection step while automatic collection is enabled and `collect_at` is not set.
    pub fn set_stress(&mut self, stress: Stress) {
        self.config.stress = matches!(stress, Stress::On);
        self.refresh_limits();
        self.release_cursor_slots();
    }

    /// Whether stress mode is configured.
    pub const fn stress(&self) -> Stress {
        if self.config.stress {
            Stress::On
        } else {
            Stress::Off
        }
    }

    /// Whether sweeps fill what they free with `arena::POISON`: in debug builds and in
    /// verify mode. [`Self::verify`] checks the free slots while every sweep so far did.
    const fn poisons(&self) -> bool {
        cfg!(debug_assertions) || self.config.verify
    }

    /// Switches verify mode: [`Self::verify`] runs before and after every minor collection,
    /// after every marking slice and around every major collection's final phase, and the
    /// first error panics.
    pub const fn set_verify(&mut self, enabled: bool) {
        self.config.verify = enabled;
    }

    /// Enables or disables every automatic collection: the nursery, the object threshold,
    /// stress mode and the slices of an active major cycle (`gc.enable()` /
    /// `gc.disable()`).
    ///
    /// While disabled, allocation counts on as usual but never collects, except for the
    /// `collect_at` diagnostic and the retry on memory exhaustion. [`Self::collect`] still works.
    /// Re-enabling measures the standard triggers from the last collection, so if the nursery
    /// or threshold was passed while disabled the next allocation collects.
    pub fn set_automatic_collection(&mut self, enabled: bool) {
        self.automatic = enabled;
        self.refresh_limits();
        self.release_cursor_slots();
    }

    /// Whether allocation may trigger collections (`gc.isenabled()`).
    pub const fn automatic_collection(&self) -> bool {
        self.automatic
    }

    /// Sets an optional allocation cap in addition to the byte nursery: a minor collection
    /// runs at the first allocation after `threshold` heap objects have been allocated since
    /// the last collection. `0` disables automatic collection except in stress mode;
    /// `usize::MAX` (the default) leaves byte pacing alone. Python's `gc.set_threshold`
    /// maps its first argument to this heap setting.
    pub fn set_allocation_threshold(&mut self, threshold: usize) {
        self.allocation_threshold = threshold;
        self.refresh_limits();
        self.release_cursor_slots();
    }

    /// The object-count trigger set by [`Self::set_allocation_threshold`].
    pub const fn allocation_threshold(&self) -> usize {
        self.allocation_threshold
    }

    /// Objects allocated since the last collection finished (`gc.get_count()`).
    pub fn allocations_since_collection(&self) -> usize {
        (self.stats.objects_allocated - self.unused().0 - self.objects_at_collection) as usize
    }

    /// Heap bytes allocated since the last collection finished, counted like
    /// [`HeapStats::bytes_allocated`].
    pub fn bytes_since_collection(&self) -> usize {
        (self.stats.bytes_allocated - self.unused().1 - self.bytes_at_collection) as usize
    }

    /// Sets how far the old generation may grow past its size after the last major
    /// collection before the next major cycle starts, in percent (`gc.set_threshold`'s second
    /// value). Takes effect at the next minor collection.
    pub const fn set_major_growth_percent(&mut self, percent: u32) {
        self.config.major_growth_percent = percent;
        self.major_floor = MAJOR_FLOOR;
        self.major_backoff = 0;
    }

    /// The major growth policy set by [`Self::set_major_growth_percent`].
    pub const fn major_growth_percent(&self) -> u32 {
        self.config.major_growth_percent
    }

    /// Gives a growing startup graph more room until a major finds that at least an
    /// eighth of its old managed bytes died, or [`STARTUP_QUIET_MINORS`] minors in a row
    /// keep under an eighth of what they examine: the program has stopped building its graph
    /// and churns, and what it promotes now mostly dies old, where only a major frees it.
    /// Does not relax the independent leaf limit.
    pub fn set_startup_major_floor(&mut self, bytes: usize) {
        self.major_floor = bytes.max(MAJOR_FLOOR);
        self.quiet_minors = 0;
    }

    /// Lets the first nursery hold `bytes` (when more than the budget), so that a start-up
    /// which allocates a few MiB of mostly permanent objects (types, prototypes, library
    /// modules) runs before any collection; the budget applies again from the first
    /// collection on. A fixed nursery (`X2_NURSERY_KB`) keeps its size.
    pub const fn set_startup_nursery(&mut self, bytes: usize) {
        if self.config.budget_bytes < self.config.max_budget_bytes {
            self.startup_nursery = bytes;
            self.refresh_limits();
        }
    }

    /// Old bytes (heap plus external) past which a minor starts a major: the size after
    /// the last major grown by `major_growth_percent`, with a floor of `major_floor`
    /// or the starting nursery if larger. Nursery adaptation does not move this floor.
    ///
    /// While a startup floor holds (no major has freed an eighth of the old managed bytes
    /// since [`Self::set_startup_major_floor`]), the growth is doubled: a startup graph that
    /// is still mostly live would otherwise be traced again every 1.5× of growth for little
    /// garbage (omp's launch: majors at 128, 172 and 233 MiB of old bytes freed 11–13% each).
    ///
    /// The same holds after startup: from the second automatic major in a row that freed
    /// under an eighth of the old managed bytes, each doubles the growth (twice at most,
    /// [`pacing::MAJOR_BACKOFF_LIMIT`]), and one that frees an eighth restores it. A cycle
    /// that an explicit collection supersedes freed nothing and counts with them. One such
    /// major is ordinary (a program still building its first structures) and changes
    /// nothing. The doubled growth applies only
    /// while the minors since the last major kept at least half the young bytes they
    /// examined: a program that goes on to churn short-lived objects (binary_trees after
    /// building its long-lived tree) gets the ordinary limit back at once. A burst that
    /// keeps what it allocates until it ends (50k pending async calls: 56 to 147 MiB) was
    /// otherwise marked in full halfway for 0.1% of its old bytes, 290M of the 500M
    /// instructions the collector spent on it.
    const fn major_limit(&self) -> usize {
        let percent = self.config.major_growth_percent as usize;
        let startup = if self.major_floor > MAJOR_FLOOR { 2 } else { 1 };
        let backoff = if self.nursery.old_growth_survives() {
            1 << self.major_backoff.saturating_sub(1)
        } else {
            1
        };
        // A heap whose turns end starts its cycle at a turn's end, where the turn's burst
        // is dead: inside a turn the growth is doubled.
        let turn = if self.burst && self.turns != self.turns_before_major && !self.at_turn { 4 } else { 1 };
        let backoff = if backoff > turn { backoff } else { turn };
        let percent = percent.saturating_mul(if startup > backoff { startup } else { backoff });
        let growth = 100 + percent;
        let grown = (self.size_after_major / 100).saturating_mul(growth);
        let start = self.config.budget_bytes;
        let floor = if start > self.major_floor {
            start
        } else {
            self.major_floor
        };
        if grown > floor { grown } else { floor }
    }

    /// Bytes of old large objects without references (byte strings, strs, big ints) plus
    /// external memory past which a minor collection starts a major cycle: those the last
    /// major left plus an allowance, the largest of four starting nurseries, `marked` (the
    /// old bytes besides them that a major would mark now, [`Self::old_marked_bytes`]), and
    /// half `major_growth_percent` of the leaf and external bytes it left.
    ///
    /// Such memory costs a major no marking, so its garbage is weighed against the marking
    /// work a major costs: a major runs once it can free at least as many leaf bytes as it
    /// marks. The marking work is the current old generation's, not the last major's: before
    /// the first major, the last major marked nothing, and a growing module graph whose
    /// external buffers passed four nurseries started a major that found almost nothing
    /// dead (omp's launch: at 52 MiB of old bytes, 96% live). A loop that replaces a 16 MiB
    /// `pickle.dumps` result on a small heap then frees the dead results at the next major
    /// instead of piling up half the live bytes of them
    /// first (the io micros' pickle loop: 182 → 114 MB peak RSS); live leaf or external memory
    /// that keeps growing (a C extension's tracked arrays) still gets geometrically spaced
    /// majors, 1.25× apart; the four-nursery floor keeps a loop rebuilding a 100 KB byte
    /// string from running a major every few minors.
    const fn large_limit(&self, marked: usize) -> usize {
        let growth = self.config.major_growth_percent as usize;
        let by_leaf = (self.large_after_major / 200).saturating_mul(growth);
        let floor = self.config.budget_bytes.saturating_mul(4);
        let allowance = if marked > by_leaf { marked } else { by_leaf };
        let allowance = if allowance > floor { allowance } else { floor };
        self.large_after_major.saturating_add(allowance)
    }

    /// Old heap bytes besides the old leaf objects: what a major would mark now.
    const fn old_marked_bytes(&self) -> usize {
        (self.stats.live_bytes - self.rescued.1).saturating_sub(self.large.old_leaf_bytes())
    }

    /// Recomputes the two collection limits from the trigger settings and the counters at
    /// the last collection or marking slice.
    const fn refresh_limits(&mut self) {
        let budget = if self.stats.collections == 0 && self.startup_nursery > self.nursery.bytes {
            self.startup_nursery
        } else {
            self.nursery.bytes
        } as u64;
        if let Some(at) = self.config.collect_at {
            cold_path();
            self.bytes_limit = u64::MAX;
            self.objects_limit = if self.collect_at_fired {
                u64::MAX
            } else {
                at.get() - 1
            };
        } else if !self.automatic || (self.allocation_threshold == 0 && !self.config.stress) {
            self.bytes_limit = u64::MAX;
            self.objects_limit = u64::MAX;
        } else if self.config.stress {
            cold_path();
            self.bytes_limit = 0;
            self.objects_limit = 0;
        } else if self.marking {
            self.bytes_limit = (self.bytes_at_slice + self.slice_bytes)
                .saturating_add(self.reclaimed.0)
                .saturating_sub(self.external_since_slice());
            self.objects_limit = self.objects_at_slice
                .saturating_add((self.slice_work / collect::SLICE_RATE) as u64)
                .saturating_add(self.reclaimed.1);
        } else {
            self.bytes_limit = (self.bytes_at_collection + budget)
                .saturating_add(self.reclaimed.0)
                .saturating_sub(self.external_since_collection as u64);
            self.objects_limit = self
                .objects_at_collection
                .saturating_add(self.allocation_threshold as u64)
                .saturating_add(self.reclaimed.1);
        }
    }

    /// External bytes noted since the last marking slice (or the cycle start).
    const fn external_since_slice(&self) -> u64 {
        self.external_since_collection
            .saturating_sub(self.external_at_slice) as u64
    }

    /// Counts the `bytes` whose allocation just ran a collection step as allocated before
    /// it: the step already paid for them, so they open the next nursery (or slice interval)
    /// instead of overfilling it. Otherwise an allocation of a nursery or more would make the
    /// very next slow-path allocation collect again, promoting what was just allocated (the
    /// buffer itself, or the owner that is about to store it) on a near-empty nursery.
    const fn charge_to_last_step(&mut self, bytes: usize) {
        if self.marking {
            self.bytes_at_slice += bytes as u64;
        } else {
            self.bytes_at_collection += bytes as u64;
        }
        self.refresh_limits();
    }

    /// Whether allocating `bytes` more is due. The charged totals are an upper bound;
    /// inspect outstanding grants only when the bound cannot answer.
    fn collection_due(&self, bytes: usize) -> bool {
        let due = |objects, allocated: u64| {
            allocated.saturating_add(bytes as u64) > self.bytes_limit
                || objects >= self.objects_limit
        };
        due(self.stats.objects_allocated, self.stats.bytes_allocated) && {
            let (objects, bytes) = self.unused();
            due(
                self.stats.objects_allocated - objects,
                self.stats.bytes_allocated - bytes,
            )
        }
    }

    /// Registers how objects of `kind` are traced, sized and released.
    ///
    /// # Panics
    /// If `kind` is already registered.
    pub fn register_kind(&mut self, kind: ObjKind, ops: KindOps) {
        self.kinds.register(kind, ops);
    }

    /// Marks `kind`'s registered trace function as safe for concurrent read-only execution on
    /// stop-the-world parallel marking worker threads (`docs/contracts/gc.md`).
    pub const fn set_kind_parallel_safe(&mut self, kind: ObjKind, safe: bool) {
        self.kinds.set_parallel_safe(kind, safe);
    }

    /// Installs (or with `None` removes) the source of precise roots and weak-table hooks
    /// that every collection consults.
    ///
    /// # Safety
    /// While installed, `source` must stay valid, and nothing else may access it during the
    /// heap calls that use it: [`Self::alloc`], [`Self::collect`], [`Self::collect_young`]
    /// and [`Self::verify`].
    pub const unsafe fn set_root_source(&mut self, source: Option<NonNull<dyn RootSource>>) {
        self.roots = source;
    }

    /// Allocates an object of `size` bytes, header included, and initialises its header
    /// with `ty`, `kind`, no GC flags, the size class as `layout`, and zero `aux`.
    ///
    /// The object is 16-byte aligned, below `2**47`, young, and every byte after the header
    /// is zero. The fast path pops a free slot from the class cursor, writes the header and
    /// clears the payload; collection triggers are checked only when the cursor runs dry
    /// (the slow path), which may run a collection step first (rule G4) and collects fully
    /// once more before reporting that memory is exhausted.
    #[inline(always)]
    pub fn alloc(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let release = self.kinds.release_of(kind);
        self.allocate(kind, ty, size, Payload::Zeroed, release, Space::Shared)
    }

    /// Like [`Self::alloc`], but only consumes an already charged size-class grant.
    /// A miss changes nothing. Never refills, collects, reports an allocation, or raises;
    /// installing an observer revokes grants and limits subsequent refills to one object.
    #[inline(always)]
    pub fn try_alloc_granted(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Option<NonNull<GcHeader>> {
        let release = self.kinds.release_of(kind);
        self.allocate_granted(kind, ty, size, Payload::Zeroed, release, Space::Shared)
    }

    /// [`Self::alloc`] for an object of a kind with a release function that this object never
    /// needs (an `int` whose digits are inline): its release bit stays clear, so the sweep
    /// frees a small object without calling the function. While an allocation observer is
    /// installed the bit is set as usual, because the observer needs every death reported.
    ///
    /// # Safety
    /// Until the object dies, nothing gives it memory its kind's release function would have
    /// to free.
    #[inline(always)]
    pub unsafe fn alloc_unreleased(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        self.allocate(kind, ty, size, Payload::Zeroed, Release::NotNeeded, Space::Shared)
    }

    /// Allocates fully overwritten, unreleased storage; poisons the content for verification.
    ///
    /// # Safety
    /// The caller initializes every byte the tracer, finalizer, verifier or heap walker
    /// can read before the next allocation, safepoint or other heap observation.
    /// No later value in the object may require its family's release callback.
    #[inline(always)]
    pub unsafe fn alloc_uninit_unreleased(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let object = self.allocate(kind, ty, size, Payload::Uninitialised, Release::NotNeeded, Space::Shared)?;
        if cfg!(debug_assertions) || self.config.verify {
            // SAFETY: this new allocation has `size` bytes, including its initialized header.
            unsafe { object.as_ptr().cast::<u8>().add(GcHeader::SIZE).write_bytes(0xa5, size - GcHeader::SIZE) };
        }
        Ok(object)
    }

    /// [`Self::alloc`] without clearing the payload: every byte after the header holds
    /// whatever a dead object left there.
    ///
    /// # Safety
    /// Before the next call that can allocate on this heap (or collect, or verify), the
    /// caller initialises every byte of the object that its kind's trace and size functions
    /// read. Until then the object must not be reachable from anything another function
    /// could trace.
    #[inline(always)]
    pub unsafe fn alloc_uninit(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let release = self.kinds.release_of(kind);
        self.allocate(kind, ty, size, Payload::Uninitialised, release, Space::Shared)
    }

    /// [`Self::alloc_uninit`] for an [`ObjKind::Function`] object, in the function space
    /// ([`Space::Functions`]). The generic entries put a function in the shared arenas
    /// like any other object: the space holds only functions, not every function.
    ///
    /// # Safety
    /// As [`Self::alloc_uninit`].
    #[inline(always)]
    pub unsafe fn alloc_function_uninit(
        &mut self,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let release = self.kinds.release_of(ObjKind::Function);
        self.allocate(ObjKind::Function, ty, size, Payload::Uninitialised, release, Space::Functions)
    }

    /// [`Self::alloc_uninit`] for an immutable, exact-builtin, fieldless leaf object
    /// (`NO_FIELDS`, no `ReleaseFn`, permanent rooted `ty`), routed to [`Space::Noscan`] for
    /// Green Tea classes (`<= 512 B`). Major marking marks old `noscan` leaves black in the
    /// side bitmap without loading their cache line or enqueuing their span.
    ///
    /// # Safety
    /// As [`Self::alloc_uninit`]; additionally, the object must hold no outgoing heap fields
    /// (certified `GcFlags::NO_FIELDS`), own no out-of-line memory requiring a release
    /// callback, and carry a type pointer `ty` that is permanently kept alive by roots.
    #[inline(always)]
    pub unsafe fn alloc_noscan_uninit(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let object = if size <= 512 {
            // SAFETY: `size <= 512` always maps to a Green Tea class (`0..GT_CLASS_COUNT`).
            let class = unsafe { SizeClass::for_size(size).unwrap_unchecked() };
            if let Some(slot) =
                self.noscan_cursors[class.index()].take(class.bytes(), Release::NotNeeded)
            {
                Self::write_header(slot, kind, ty, class.layout())
            } else {
                self.allocate_miss(
                    kind,
                    ty,
                    size,
                    Payload::Uninitialised,
                    Release::NotNeeded,
                    Space::Noscan,
                )?
            }
        } else {
            self.alloc_noscan_over_512(kind, ty, size)?
        };
        // SAFETY: freshly allocated unpublished leaf; collector flags are exclusive here.
        unsafe { (*object.as_ptr()).set_flags(GcFlags::NO_FIELDS) };
        Ok(object)
    }

    #[cold]
    #[inline(never)]
    fn alloc_noscan_over_512(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        self.allocate(
            kind,
            ty,
            size,
            Payload::Uninitialised,
            Release::NotNeeded,
            Space::Shared,
        )
    }

    /// [`Self::try_alloc_granted`] for an [`ObjKind::Function`] object, in the function
    /// space ([`Self::alloc_function_uninit`]).
    #[inline(always)]
    pub fn try_alloc_function_granted(
        &mut self,
        ty: *mut OpaqueType,
        size: usize,
    ) -> Option<NonNull<GcHeader>> {
        let release = self.kinds.release_of(ObjKind::Function);
        self.allocate_granted(ObjKind::Function, ty, size, Payload::Zeroed, release, Space::Functions)
    }

    /// Where small `kind` objects of `size` bytes are allocated, for a caller that makes
    /// many of them ([`Self::try_alloc_uninit_at`]); `None` for a large object.
    pub fn alloc_site(&self, kind: ObjKind, size: usize) -> Option<AllocSite> {
        let class = SizeClass::for_size(size)?;
        let release = self.kinds.release_of(kind);
        let cursor = &raw const self.cursors[release.index()][class.index()];
        let offset = cursor.addr() - ptr::from_ref(self).addr();
        Some(AllocSite {
            cursor: u32::try_from(offset).ok()?,
            bytes: class.bytes() as u16,
            layout: class.layout() as u8,
            release,
            kind,
        })
    }

    /// [`Self::try_alloc_granted`] at a site found once, without the size-class and
    /// release-policy lookups and without clearing the payload: only the header is written.
    /// A miss changes nothing; the caller then takes [`Self::alloc_uninit`].
    ///
    /// # Safety
    /// `site` is this heap's [`Self::alloc_site`] for the object's kind and size; then as
    /// [`Self::alloc_uninit`].
    #[inline(always)]
    pub unsafe fn try_alloc_uninit_at(
        &mut self,
        site: AllocSite,
        ty: *mut OpaqueType,
    ) -> Option<NonNull<GcHeader>> {
        // SAFETY: the byte offset of one of this heap's cursors (`alloc_site`).
        let cursor = unsafe { &mut *ptr::from_mut(self).byte_add(site.cursor as usize).cast::<Cursor>() };
        let slot = cursor.take(usize::from(site.bytes), site.release)?;
        Some(Self::write_header(slot, site.kind, ty, u16::from(site.layout)))
    }

    /// Stable address of the class and kind's release-policy cursor for compiled allocation.
    ///
    /// If `top < limit` (unsigned), take `top` and store `top + class.bytes()` back.
    /// Otherwise pop a slot from the sparse grant at [`Cursor::FREE_OFFSET`], publishing
    /// its allocation and, when [`Self::needs_release`] holds, release bit. If neither grant
    /// has a slot, call the normal allocating helper. Write [`Self::header_words`] and
    /// initialise the payload. Neither fast path writes allocation counters.
    /// Any call may change the grant; always reload the cursor through memory.
    pub const fn cursor_addr(&self, class: SizeClass, kind: ObjKind) -> *const Cursor {
        let release = self.kinds.release_of(kind);
        &raw const self.cursors[release.index()][class.index()]
    }

    /// [`Self::cursor_addr`] of the function space's cursor ([`Space::Functions`]), for
    /// compiled code that allocates what [`Self::alloc_function_uninit`] does.
    pub const fn function_cursor_addr(&self, class: SizeClass) -> *const Cursor {
        &raw const self.function_cursors[class.index()]
    }

    /// [`Self::cursor_addr`] of the `noscan` leaf space's cursor ([`Space::Noscan`]), for
    /// compiled code allocating immutable `NO_FIELDS` builtin leaves (`<= 512 B`).
    pub const fn noscan_cursor_addr(&self, class: SizeClass) -> *const Cursor {
        &raw const self.noscan_cursors[class.index()]
    }

    /// [`Self::cursor_addr`] of the cursor whose sparse pops set no release bit, for an
    /// object of any kind that owns nothing outside the heap (as [`Self::alloc_unreleased`]
    /// allocates it).
    pub const fn unreleased_cursor_addr(&self, class: SizeClass) -> *const Cursor {
        &raw const self.cursors[Release::NotNeeded.index()][class.index()]
    }

    /// Whether the kind uses the cursor whose sparse pops set release bits.
    pub const fn needs_release(&self, kind: ObjKind) -> bool {
        matches!(self.kinds.release_of(kind), Release::Needed)
    }

    /// The two words of a fresh object's header, as [`Self::cursor_addr`]'s fast path
    /// writes them: type `ty`, family `kind`, the size class's `layout`, no flags, `aux` 0.
    pub const fn header_words(ty: *mut OpaqueType, kind: ObjKind, layout: u16) -> [u64; 2] {
        let header = GcHeader::new(ty, kind, layout, 0);
        let mut words = [0_u64; 2];
        // SAFETY: `GcHeader` is 16 bytes of plain data (asserted in `abi`); copying its bytes
        // into two words reads nothing uninitialised (it has no padding).
        unsafe {
            ptr::copy_nonoverlapping(
                (&raw const header).cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                GcHeader::SIZE,
            );
        }
        words
    }

    /// The allocation fast path shared by [`Self::alloc`], [`Self::alloc_uninit`] and
    /// [`Self::alloc_unreleased`]; `release` is whether a small object gets its release bit.
    #[inline(always)]
    fn allocate(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
        payload: Payload,
        release: Release,
        space: Space,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        if let Some(object) = self.allocate_granted(kind, ty, size, payload, release, space) {
            return Ok(object);
        }
        self.allocate_miss(kind, ty, size, payload, release, space)
    }

    /// Cold cursor-miss handler: tries a fast non-collecting refill first (skipping the
    /// callee-saved register-spill trampoline on ~99.6% of refills) and only enters
    /// [`Self::alloc_slow`] when a collection, observer, large allocation, or OOM requires it.
    #[cold]
    #[inline(never)]
    fn allocate_miss(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
        payload: Payload,
        release: Release,
        space: Space,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        if let Some(object) = self.refill_no_collect(kind, ty, size, payload, release, space) {
            return Ok(object);
        }
        self.alloc_slow(kind, ty, size, payload, release, space)
    }

    /// Refills an exhausted small-object cursor without the callee-saved register-spill
    /// trampoline whenever no collection can possibly trigger (~99.6% of refills).
    /// Returns `None` if a collection is due, an observer/stress/`collect_at` hook is active,
    /// the object is large, or refilling hits OOM (caller then enters `alloc_slow`).
    #[inline(always)]
    fn refill_no_collect(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
        payload: Payload,
        release: Release,
        space: Space,
    ) -> Option<NonNull<GcHeader>> {
        if self.observer.is_some() || self.config.collect_at.is_some() || self.collecting {
            return None;
        }
        let class = SizeClass::for_size(size)?;
        let bytes = class.bytes();
        // Fast upper-bound check: if even including outstanding grants we are strictly below
        // both limits, `collection_due(bytes)` is guaranteed false.
        if self.stats.bytes_allocated.saturating_add(bytes as u64) > self.bytes_limit
            || self.stats.objects_allocated >= self.objects_limit
        {
            return None;
        }
        // Fast path: the caller just saw `cursor.take() == None`, so `cursor.held() == 0`
        // (no unused charge to refund). Publish, refill, and take a slot in one lookup.
        let allowed = self.slots_allowed(bytes);
        let committed = self.arenas.committed_bytes();
        let bit = 1_u64 << class.index();
        let (cursor, grants) = match space {
            Space::Shared => (
                &mut self.cursors[release.index()][class.index()],
                &mut self.grants[release.index()],
            ),
            Space::Functions => (
                &mut self.function_cursors[class.index()],
                &mut self.function_grants,
            ),
            Space::Noscan => (
                &mut self.noscan_cursors[class.index()],
                &mut self.noscan_grants,
            ),
        };
        if (*grants & bit) != 0 {
            debug_assert_eq!(cursor.held(), 0);
            self.arenas.publish(cursor);
            cursor.revoke();
        }
        if self.arenas.refill(cursor, space, class, allowed, release).is_err() {
            *grants &= !bit;
            return None;
        }
        *grants |= bit;
        let granted = cursor.held();
        let slot = cursor
            .take(bytes, release)
            .expect("a refilled cursor has a free slot");
        if self.arenas.committed_bytes() > committed {
            self.large.trim_mappings();
        }
        self.stats.bytes_allocated += (granted * bytes) as u64;
        self.stats.objects_allocated += granted as u64;
        let object = Self::write_header(slot, kind, ty, class.layout());
        if matches!(payload, Payload::Zeroed) {
            zero_payload(object, size);
        }
        Some(object)
    }

    #[inline(always)]
    fn allocate_granted(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
        payload: Payload,
        release: Release,
        space: Space,
    ) -> Option<NonNull<GcHeader>> {
        let class = SizeClass::for_size(size)?;
        let cursor = match space {
            Space::Shared => &mut self.cursors[release.index()][class.index()],
            Space::Functions => &mut self.function_cursors[class.index()],
            Space::Noscan => &mut self.noscan_cursors[class.index()],
        };
        let slot = cursor.take(class.bytes(), release)?;
        let object = Self::write_header(slot, kind, ty, class.layout());
        if matches!(payload, Payload::Zeroed) {
            zero_payload(object, size);
        }
        Some(object)
    }

    /// Passes the cold allocation path its caller's native roots.
    #[inline(always)]
    fn alloc_slow(
        &mut self,
        kind: ObjKind,
        ty: *mut OpaqueType,
        size: usize,
        payload: Payload,
        release: Release,
        space: Space,
    ) -> Result<NonNull<GcHeader>, HeapError> {
        let mut out = MaybeUninit::<SlowAllocation>::uninit();
        // SAFETY: the heap and result slot are valid for the call; the shim writes `out`.
        unsafe {
            Self::alloc_slow_entry(
                ptr::from_mut(self).cast(),
                ty,
                size,
                AllocationFlags {
                    kind,
                    payload,
                    release,
                    space,
                },
                out.as_mut_ptr().cast(),
            );
            out.assume_init()
        }
    }

    /// Spills the mutator's callee-saved registers in a contiguous extension of its
    /// native stack, before Rust can reuse them or spill them in allocator frames.
    #[unsafe(naked)]
    #[cold]
    #[cfg(all(target_arch = "x86_64", not(windows)))]
    unsafe extern "C-unwind" fn alloc_slow_entry(
        _heap: *mut c_void,
        _ty: *mut OpaqueType,
        _size: usize,
        _flags: AllocationFlags,
        _out: *mut c_void,
    ) {
        // SAFETY: the first five SysV arguments are forwarded unchanged in registers;
        // r9 is the sixth. The pushes both align the call and pack the saved registers
        // next to the caller's return address. CFI describes the wrapper for unwinding.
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
            "lea r9, [rsp + 8]",
            "call {slow}",
            "add rsp, 56",
            ".cfi_adjust_cfa_offset -56",
            "ret",
            ".cfi_endproc",
            slow = sym Self::alloc_slow_at,
        )
    }

    #[unsafe(naked)]
    #[cold]
    #[cfg(all(target_arch = "aarch64", not(windows)))]
    unsafe extern "C-unwind" fn alloc_slow_entry(
        _heap: *mut c_void,
        _ty: *mut OpaqueType,
        _size: usize,
        _flags: AllocationFlags,
        _out: *mut c_void,
    ) {
        // SAFETY: x0..x4 are passed unchanged and x5 is the snapshot. SP stays aligned;
        // restore the return address destroyed by `bl`. The other saved registers are
        // not modified by the shim and the Rust callee preserves them.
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
            "mov x5, sp",
            "bl {slow}",
            "ldr x30, [sp, #88]",
            ".cfi_restore 30",
            "add sp, sp, #160",
            ".cfi_def_cfa_offset 0",
            "ret",
            ".cfi_endproc",
            slow = sym Self::alloc_slow_at,
        )
    }

    #[unsafe(naked)]
    #[cold]
    #[cfg(all(target_arch = "x86_64", windows))]
    unsafe extern "C-unwind" fn alloc_slow_entry(
        _heap: *mut c_void,
        _ty: *mut OpaqueType,
        _size: usize,
        _flags: AllocationFlags,
        _out: *mut c_void,
    ) {
        // SAFETY: rcx, rdx, r8 and r9 (the flags, or the address of the caller's copy) are
        // forwarded unchanged; the fifth argument moves from the caller's stack to this
        // frame's outgoing area and the snapshot address becomes the sixth. The frame is the
        // callee's 32-byte home area, those two stack arguments, the 28-word spill of every
        // Win64 callee-saved register, and 8 bytes of padding that align the call. Only rax
        // is modified; the Rust callee preserves the saved registers. SEH codes describe the
        // single stack allocation for the unwinder.
        naked_asm!(
            ".seh_proc {this}",
            "sub rsp, 280",
            ".seh_stackalloc 280",
            ".seh_endprologue",
            "mov [rsp + 48], rbx",
            "mov [rsp + 56], rbp",
            "mov [rsp + 64], rdi",
            "mov [rsp + 72], rsi",
            "mov [rsp + 80], r12",
            "mov [rsp + 88], r13",
            "mov [rsp + 96], r14",
            "mov [rsp + 104], r15",
            "movaps [rsp + 112], xmm6",
            "movaps [rsp + 128], xmm7",
            "movaps [rsp + 144], xmm8",
            "movaps [rsp + 160], xmm9",
            "movaps [rsp + 176], xmm10",
            "movaps [rsp + 192], xmm11",
            "movaps [rsp + 208], xmm12",
            "movaps [rsp + 224], xmm13",
            "movaps [rsp + 240], xmm14",
            "movaps [rsp + 256], xmm15",
            "mov rax, [rsp + 320]",
            "mov [rsp + 32], rax",
            "lea rax, [rsp + 48]",
            "mov [rsp + 40], rax",
            "call {slow}",
            "add rsp, 280",
            "ret",
            ".seh_endproc",
            this = sym Self::alloc_slow_entry,
            slow = sym Self::alloc_slow_at,
        )
    }

    #[unsafe(naked)]
    #[cold]
    #[cfg(all(target_arch = "aarch64", windows))]
    unsafe extern "C-unwind" fn alloc_slow_entry(
        _heap: *mut c_void,
        _ty: *mut OpaqueType,
        _size: usize,
        _flags: AllocationFlags,
        _out: *mut c_void,
    ) {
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
            "mov x5, sp",
            "bl {slow}",
            ".seh_startepilogue",
            "ldp x29, x30, [sp, #80]",
            ".seh_save_fplr 80",
            "add sp, sp, #160",
            ".seh_stackalloc 160",
            ".seh_endepilogue",
            "ret",
            ".seh_endproc",
            this = sym Self::alloc_slow_entry,
            slow = sym Self::alloc_slow_at,
        )
    }

    #[cfg(target_os = "emscripten")]
    #[cold]
    #[inline(never)]
    unsafe extern "C-unwind" fn alloc_slow_entry(
        heap: *mut c_void,
        ty: *mut OpaqueType,
        size: usize,
        flags: AllocationFlags,
        out: *mut c_void,
    ) {
        let floor = NativeFloor::capture();
        // SAFETY: caller supplies the heap and result slot; the stack anchor lives through
        // the slow allocation and any Asyncify scans it performs.
        unsafe { Self::alloc_slow_at(heap, ty, size, flags, out, floor.address().cast()) };
    }

    #[cold]
    unsafe extern "C-unwind" fn alloc_slow_at(
        heap: *mut c_void,
        ty: *mut OpaqueType,
        size: usize,
        flags: AllocationFlags,
        out: *mut c_void,
        floor: *const NativeFloor,
    ) {
        // SAFETY: forwarded directly from `alloc_slow`, with a snapshot from the shim.
        let heap = unsafe { &mut *heap.cast::<Self>() };
        let roots = EntryRoots {
            floor: floor.addr(),
            ty,
        };
        let result = heap.reserve_slow(size, flags, roots);
        // SAFETY: the caller allocated an uninitialised result slot for this call.
        unsafe { out.cast::<SlowAllocation>().write(result) };
    }

    /// The allocation path for empty cursors and large objects.
    fn reserve_slow(
        &mut self,
        size: usize,
        flags: AllocationFlags,
        roots: EntryRoots,
    ) -> SlowAllocation {
        let AllocationFlags {
            kind,
            payload,
            release,
            space,
        } = flags;
        let ty = roots.ty;
        assert!(!self.collecting, "allocation during a collection");
        let class = SizeClass::for_size(size);
        let release = if self.observer.is_some() {
            cold_path();
            Release::Needed
        } else {
            release
        };
        let bytes = if let Some(class) = class {
            self.revoke_cursor(space, release.index(), class);
            class.bytes()
        } else {
            large::mapped_size(size)?
        };
        if self.collection_due(bytes) {
            cold_path();
            self.entry_roots = Some(roots);
            if self.config.collect_at.is_some() {
                self.collect_at_fired = true;
                self.collect();
            } else {
                self.collection_step(bytes);
                self.charge_to_last_step(bytes);
            }
            self.entry_roots = None;
        }
        let mut collected = false;
        loop {
            let reserved = if let Some(class) = class {
                self.take_slot(space, class, release)
                    .map(|slot| (slot, class.layout()))
            } else {
                // A large buffer reserves twice its pages of address space, so that
                // growing it (a list's storage) mostly happens in place (`resize_buffer`)
                // instead of leaving a dead copy behind; one that already outgrew a
                // reservation is growing for real and reserves `GROWN_RESERVE` times. Untouched
                // pages cost no memory.
                #[cfg(not(target_os = "emscripten"))]
                let reserve = match kind {
                    ObjKind::Buffer if self.regrowing => bytes.saturating_mul(GROWN_RESERVE),
                    ObjKind::Buffer => bytes.saturating_mul(2),
                    _ => bytes,
                };
                #[cfg(target_os = "emscripten")]
                let reserve = bytes;
                // Byte strings, strs and big ints hold no references in their content
                // (at most a subclass instance's few trailing fields): marking costs nothing.
                let leaf = matches!(kind, ObjKind::Str | ObjKind::Bytes | ObjKind::BigInt);
                self.large
                    .alloc(size, bytes, reserve, leaf)
                    .map(|(slot, dirty)| {
                        if matches!(payload, Payload::Zeroed) {
                            // SAFETY: the object's pages hold at least `bytes >= size`
                            // writable bytes that nothing refers to yet; past `dirty` they
                            // are still zero.
                            unsafe { slot.as_ptr().write_bytes(0, size.min(dirty)) };
                        }
                        (slot, LARGE_LAYOUT)
                    })
            };
            match reserved {
                Ok((slot, layout)) => {
                    self.note_committed();
                    if class.is_none() {
                        self.stats.bytes_allocated += bytes as u64;
                        self.stats.objects_allocated += 1;
                    }
                    let object = Self::write_header(slot, kind, ty, layout);
                    self.trim_cursors();
                    if let Some(observer) = self.observer {
                        cold_path();
                        (observer.allocated)(object, size);
                    }
                    // Large objects were zeroed above when their pages were reused.
                    if class.is_some() && matches!(payload, Payload::Zeroed) {
                        zero_payload(object, size);
                    }
                    return Ok(object);
                }
                Err(_) if !collected => {
                    cold_path();
                    self.entry_roots = Some(roots);
                    self.collect();
                    self.entry_roots = None;
                    self.arenas.trim_cache(0);
                    self.note_committed();
                    collected = true;
                }
                Err(error) => {
                    cold_path();
                    return Err(error);
                }
            }
        }
    }

    /// Every cursor, for an arena walk.
    fn all_cursors(&self) -> Cursors<'_> {
        Cursors {
            shared: &self.cursors,
            functions: &self.function_cursors,
            noscan: &self.noscan_cursors,
        }
    }

    /// Refills the class cursor of `space` and charges the grant against the allocation
    /// limits.
    fn take_slot(
        &mut self,
        space: Space,
        class: SizeClass,
        release: Release,
    ) -> Result<NonNull<u8>, HeapError> {
        let bytes = class.bytes();
        let allowed = self.slots_allowed(bytes);
        let committed = self.arenas.committed_bytes();
        let (cursor, grants) = match space {
            Space::Shared => (
                &mut self.cursors[release.index()][class.index()],
                &mut self.grants[release.index()],
            ),
            Space::Functions => (
                &mut self.function_cursors[class.index()],
                &mut self.function_grants,
            ),
            Space::Noscan => (
                &mut self.noscan_cursors[class.index()],
                &mut self.noscan_grants,
            ),
        };
        self.arenas.refill(cursor, space, class, allowed, release)?;
        if self.arenas.committed_bytes() > committed {
            // New arena pages: give back cached large mappings first, so that cache never
            // adds to the peak.
            self.large.trim_mappings();
        }
        *grants |= 1 << class.index();
        let granted = cursor.held();
        self.stats.bytes_allocated += (granted * bytes) as u64;
        self.stats.objects_allocated += granted as u64;
        Ok(cursor
            .take(bytes, release)
            .expect("a refilled cursor has a free slot"))
    }

    /// Maximum additional grant within both limits, always allowing the pending object.
    #[inline]
    fn slots_allowed(&self, slot_bytes: usize) -> usize {
        if self.observer.is_some() {
            cold_path();
            return 1;
        }
        let rem_bytes = self.bytes_limit.saturating_sub(self.stats.bytes_allocated);
        let rem_objects = self.objects_limit.saturating_sub(self.stats.objects_allocated);
        if rem_bytes >= (MAX_RUN_SLOTS * slot_bytes) as u64 && rem_objects >= MAX_RUN_SLOTS as u64 {
            return MAX_RUN_SLOTS;
        }
        let by_bytes = rem_bytes / slot_bytes as u64;
        by_bytes.min(rem_objects).clamp(1, MAX_RUN_SLOTS as u64) as usize
    }

    /// A large allocation, external bytes or a one-slot grant may exceed the amount still
    /// unreserved. Drop the grants if they would let the mutator run past the new limits.
    fn trim_cursors(&mut self) {
        if self.stats.bytes_allocated > self.bytes_limit
            || self.stats.objects_allocated > self.objects_limit
        {
            cold_path();
            self.release_cursor_slots();
        }
    }

    /// Retires a grant, publishing the consumed prefix and returning its unused charge.
    fn revoke_cursor(&mut self, space: Space, policy: usize, class: SizeClass) {
        let bit = 1 << class.index();
        let (cursor, grants) = match space {
            Space::Shared => (
                &mut self.cursors[policy][class.index()],
                &mut self.grants[policy],
            ),
            Space::Functions => (
                &mut self.function_cursors[class.index()],
                &mut self.function_grants,
            ),
            Space::Noscan => (
                &mut self.noscan_cursors[class.index()],
                &mut self.noscan_grants,
            ),
        };
        if *grants & bit == 0 {
            return;
        }
        *grants &= !bit;
        let unused = cursor.held();
        self.arenas.publish(cursor);
        cursor.revoke();
        self.stats.bytes_allocated -= (unused * class.bytes()) as u64;
        self.stats.objects_allocated -= unused as u64;
    }

    /// Publishes all grants and refunds the unused parts; the cursor keeps its arena.
    fn release_cursor_slots(&mut self) {
        for policy in 0..self.grants.len() {
            while self.grants[policy] != 0 {
                let index = self.grants[policy].trailing_zeros() as usize;
                self.revoke_cursor(Space::Shared, policy, SizeClass::from_index(index));
            }
        }
        while self.function_grants != 0 {
            let index = self.function_grants.trailing_zeros() as usize;
            self.revoke_cursor(Space::Functions, 0, SizeClass::from_index(index));
        }
        while self.noscan_grants != 0 {
            let index = self.noscan_grants.trailing_zeros() as usize;
            self.revoke_cursor(Space::Noscan, 0, SizeClass::from_index(index));
        }
    }

    /// Empties every cursor before a sweep or promotion can change arena ownership.
    fn reset_cursors(&mut self) {
        self.release_cursor_slots();
        self.cursors = [[Cursor::EMPTY; CLASS_COUNT]; 2];
        *self.function_cursors = [Cursor::EMPTY; CLASS_COUNT];
        *self.noscan_cursors = [Cursor::EMPTY; GT_CLASS_COUNT];
    }

    /// Unconsumed slots charged to `stats`, by object count and bytes.
    fn unused(&self) -> (u64, u64) {
        let mut objects = 0;
        let mut bytes = 0;
        for (mut grants, cursors) in self.grants.into_iter().zip(&self.cursors) {
            while grants != 0 {
                let index = grants.trailing_zeros() as usize;
                grants &= grants - 1;
                let unused = cursors[index].held();
                bytes += (unused * SizeClass::from_index(index).bytes()) as u64;
                objects += unused as u64;
            }
        }
        let mut grants = self.function_grants;
        while grants != 0 {
            let index = grants.trailing_zeros() as usize;
            grants &= grants - 1;
            let unused = self.function_cursors[index].held();
            bytes += (unused * SizeClass::from_index(index).bytes()) as u64;
            objects += unused as u64;
        }
        let mut grants = self.noscan_grants;
        while grants != 0 {
            let index = grants.trailing_zeros() as usize;
            grants &= grants - 1;
            let unused = self.noscan_cursors[index].held();
            bytes += (unused * SizeClass::from_index(index).bytes()) as u64;
            objects += unused as u64;
        }
        (objects, bytes)
    }

    /// Records an allocation of at most one nursery for `bytes::from_filled` to reclaim.
    pub fn unpublished_allocation(&self, size: usize) -> Option<UnpublishedAllocation> {
        let budget = self.nursery.bytes;
        if size > budget {
            return None;
        }
        let bytes = match SizeClass::for_size(size) {
            Some(class) => class.bytes(),
            None => large::mapped_size(size).ok()?,
        };
        if bytes > budget {
            return None;
        }
        Some(UnpublishedAllocation {
            epoch: self.allocation_epoch(),
            allocated: self.stats.bytes_allocated - self.unused().1,
        })
    }

    /// Changes at every completed collection or marking slice.
    const fn allocation_epoch(&self) -> u64 {
        self.stats.collections.wrapping_add(self.stats.mark_slices)
    }

    /// Retires an unpublished `bytes` allocation immediately rather than waiting for GC.
    ///
    /// # Safety
    /// `object` is an exact `bytes`, unregistered for finalization and never published even
    /// indirectly; no caller, root or other thread will use it again. `allocation` was taken
    /// with the object's size immediately after allocating it, before any other allocation
    /// or collection; allocations and collections may happen between that and this call
    /// (they only shift the nursery credit by at most one object).
    pub unsafe fn discard_unpublished_bytes(
        &mut self,
        object: NonNull<GcHeader>,
        allocation: UnpublishedAllocation,
    ) {
        // SAFETY: the caller supplies a live exact bytes and relinquishes it.
        let header = unsafe { object.as_ref() };
        debug_assert_eq!(header.kind(), ObjKind::Bytes);
        debug_assert!(!header.flags().contains(GcFlags::REMEMBERED));
        let layout = header.layout();
        let same_epoch = allocation.epoch == self.allocation_epoch();
        if self.marking && !same_epoch {
            // A collection during the fill can have pushed it as a root. Remove all
            // entries before its address is reusable.
            self.tracer.remove_pending(object);
            self.medium_work.retain(|&pending| pending != object);
        }
        if let Some(observer) = self.observer {
            (observer.freed)(object);
        }
        // A minor that kept a leaf young may have promoted it and held it for the next one.
        self.held.retain(|&held| held != object);
        let addr = object.addr().get();
        let (bytes, old, frozen, reissued) = if layout == LARGE_LAYOUT {
            let poison = self.poisons();
            let (bytes, old, frozen) = self.large.discard_unpublished(addr, poison);
            self.note_committed();
            (bytes, old, frozen, false)
        } else {
            let reuse = !self.config.stress && self.observer.is_none();
            let poison = cfg!(debug_assertions) || self.config.verify;
            // SAFETY: the header of a live arena object names its cursor.
            unsafe {
                self.arenas
                    .discard(addr, &mut self.cursors, &mut self.noscan_cursors, reuse, poison)
            }
        };
        self.stats.objects_collected += 1;
        self.stats.bytes_collected += bytes as u64;
        if old {
            self.stats.live_objects -= 1;
            self.stats.live_bytes -= bytes;
        }
        if frozen {
            self.frozen_objects -= 1;
        }
        if same_epoch {
            // The first allocation after a triggered step may already have been charged
            // to that step. Never credit those bytes, or ones from any earlier interval.
            let baseline = if self.marking {
                self.bytes_at_slice
            } else {
                self.bytes_at_collection
            };
            self.reclaimed.0 += (bytes as u64).min(allocation.allocated.saturating_sub(baseline));
            self.reclaimed.1 += 1;
            self.refresh_limits();
        }
        if reissued {
            self.stats.objects_allocated += 1;
            self.stats.bytes_allocated += bytes as u64;
            self.trim_cursors();
        }
    }

    /// Allocates an uninitialised buffer of `bytes` bytes for another object's out-of-line
    /// storage (list items, dict tables, string builders) and returns its first byte,
    /// 16-byte aligned. Small buffers come from the size-class arenas, large ones are large
    /// objects (`large.rs`); either way they count as heap allocation.
    ///
    /// A buffer is a heap object of kind [`ObjKind::Buffer`] that the collector never reads:
    /// it lives as long as some traced object reports it with [`Tracer::buffer`] (or a native
    /// local points into it) and needs no release function. Storing a buffer pointer into an
    /// object is a heap store: run [`Self::barrier`] on that object. The owner's trace
    /// function reports the `Value`s it keeps in the buffer, as before.
    pub fn alloc_buffer(&mut self, bytes: usize) -> Result<NonNull<u8>, HeapError> {
        let size = bytes
            .checked_add(GcHeader::SIZE)
            .ok_or(HeapError::TooLarge { bytes })?;
        // SAFETY: the collector never reads a buffer's payload: its kind has no trace
        // function and a constant size.
        let header = unsafe { self.alloc_uninit(ObjKind::Buffer, ptr::null_mut(), size)? };
        // SAFETY: the payload starts right after the header, inside the allocation.
        Ok(unsafe { header.cast::<u8>().add(GcHeader::SIZE) })
    }

    /// [`Self::alloc_buffer`] for storage expected to keep growing (an append buffer that
    /// outgrew its predecessor): a large one reserves [`GROWN_RESERVE`] times its pages of
    /// address space (just under a huge page while it fills less than half of one), as a
    /// buffer [`Self::resize_buffer`] had to move does, so that [`Self::try_grow_buffer`]
    /// can grow it in place for longer.
    pub fn alloc_growable_buffer(&mut self, bytes: usize) -> Result<NonNull<u8>, HeapError> {
        self.regrowing = true;
        let fresh = self.alloc_buffer(bytes);
        self.regrowing = false;
        fresh
    }

    /// Grows the large buffer `buffer` to `new_bytes` bytes where it is, when its reserved
    /// address space holds them: whether it did. Never moves or copies it, so every pointer
    /// into it stays valid; the new bytes count as allocation. A small buffer, or one without
    /// room, stays as it was (`false`).
    pub fn try_grow_buffer(&mut self, buffer: NonNull<u8>, new_bytes: usize) -> bool {
        let header = buffer.as_ptr().wrapping_sub(GcHeader::SIZE).addr();
        let Some(size) = new_bytes.checked_add(GcHeader::SIZE) else { return false };
        if SizeClass::for_size(size).is_some() {
            return false;
        }
        let Some(added) = self.large.try_grow(header, size) else { return false };
        if added != 0 {
            self.stats.bytes_allocated += added as u64;
            self.note_committed();
            self.trim_cursors();
        }
        true
    }

    /// Resizes out-of-line storage to `new_bytes` bytes, keeping its first `used` bytes (at
    /// most `new_bytes`).
    ///
    /// A small buffer whose slot already holds `new_bytes`, and a large buffer whose reserved
    /// address space (in a pool chunk: the unused pages after it) holds them, stay in place:
    /// the same pointer comes back (its contents untouched). Otherwise a new buffer is
    /// allocated and the bytes are copied; the old buffer becomes garbage once its owner
    /// stops reporting it. Either way the caller stores the returned pointer into the owner
    /// and runs [`Self::barrier`] on the owner.
    ///
    /// An old large buffer left behind becomes young again, so the next minor collection
    /// frees it (gc.md, "Moved buffers"): its owner reports the copy from now on, so only a
    /// native frame that still points into it can keep it, through the conservative stack
    /// scan, exactly as for any young object.
    ///
    /// # Safety
    /// `buffer` came from [`Self::alloc_buffer`] or this function, its owner (or a native
    /// local) keeps it alive across this call, which can collect, and its first `used` bytes
    /// lie inside it.
    pub unsafe fn resize_buffer(
        &mut self,
        buffer: NonNull<u8>,
        used: usize,
        new_bytes: usize,
    ) -> Result<NonNull<u8>, HeapError> {
        // A large buffer grows in place within its reservation: same address, no copy, no
        // dead buffer for the collector. The new bytes count as allocation.
        let header = buffer.as_ptr().wrapping_sub(GcHeader::SIZE).addr();
        // A small buffer whose slot already holds `new_bytes` (its size class rounds up)
        // stays where it is.
        if let Some(size) = new_bytes.checked_add(GcHeader::SIZE)
            && let Some(slot) = self.arenas.capacity(header)
            && size <= slot
        {
            return Ok(buffer);
        }
        if let Some(size) = new_bytes.checked_add(GcHeader::SIZE)
            && SizeClass::for_size(size).is_none()
            && let Some(added) = self.large.try_grow(header, size)
        {
            if added != 0 {
                self.stats.bytes_allocated += added as u64;
                self.note_committed();
                self.trim_cursors();
            }
            return Ok(buffer);
        }
        self.regrowing = true;
        let fresh = self.alloc_buffer(new_bytes);
        self.regrowing = false;
        let fresh = fresh?;
        // SAFETY: the old buffer is alive and holds `used` bytes; the fresh one has room for
        // `new_bytes`; distinct allocations never overlap.
        unsafe {
            ptr::copy_nonoverlapping(buffer.as_ptr(), fresh.as_ptr(), used.min(new_bytes));
        }
        // The live counts keep the old buffer until the next major recounts them, as before
        // demotion existed: lowering them here would postpone majors whenever a native frame
        // pins the old buffer through the next minor.
        if self.large.demote(header) {
            cold_path();
            // SAFETY: the old buffer is still allocated; it is young from now on, so it
            // carries neither `OLD` nor `WATCH` (buffers are never remembered).
            unsafe {
                let object = NonNull::new_unchecked(buffer.as_ptr().sub(GcHeader::SIZE)).cast();
                update_flags(object, |flags| {
                    flags.without(GcFlags::OLD).without(GcFlags::WATCH)
                });
            }
        }
        Ok(fresh)
    }

    /// Refreshes the committed-memory statistics.
    const fn note_committed(&mut self) {
        let committed =
            self.arenas.committed_bytes() + self.large.mapped_bytes() + self.large.cached_bytes();
        self.stats.committed_bytes = committed;
        if committed > self.stats.peak_committed_bytes {
            self.stats.peak_committed_bytes = committed;
        }
    }

    /// Writes a new object's header over any old header in `slot`.
    #[inline(always)]
    const fn write_header(
        slot: NonNull<u8>,
        kind: ObjKind,
        ty: *mut OpaqueType,
        layout: u16,
    ) -> NonNull<GcHeader> {
        let object = slot.cast::<GcHeader>();
        // SAFETY: `slot` is a freshly reserved, 16-byte aligned, writable region of at least
        // `GcHeader::SIZE` bytes that nothing else refers to.
        unsafe {
            object.write(GcHeader::new(ty, kind, layout, 0));
        }
        object
    }

    /// The write barrier: every store of a `Value` or object pointer into a heap object
    /// calls it with the object that owns the field, never a backing buffer (rule G3), with
    /// no allocation, Python call or safepoint between the store and the call. It may come
    /// before or after the store.
    ///
    /// The fast path loads the owner's `gc` byte and tests `WATCH`, which is set exactly on
    /// old objects not yet remembered; young owners and remembered owners return at once.
    /// The cold path remembers the owner, so the next collection rescans it.
    #[inline(always)]
    pub fn barrier(&self, owner: NonNull<GcHeader>) {
        // SAFETY: a barrier owner is a live object on this heap.
        unsafe { Self::barrier_for(owner, || self) };
    }

    /// Runs the write barrier without resolving the heap for an unwatched object in release.
    ///
    /// # Safety
    /// `owner` is a live object on the heap returned by `heap`; obtaining the heap does
    /// not allocate or run Python.
    #[inline(always)]
    pub unsafe fn barrier_for<'a>(owner: NonNull<GcHeader>, heap: impl FnOnce() -> &'a Self) {
        // SAFETY: the caller guarantees a live owner.
        let watched = unsafe { Self::needs_barrier(owner) };
        if cfg!(debug_assertions) || watched {
            let heap = heap();
            debug_assert!(
                heap.is_object_start(owner),
                "barrier owner {owner:p} is not the start of a live heap object"
            );
            if watched {
                heap.remember(owner);
            }
        }
    }

    /// Whether a store into `owner` must take [`Self::barrier`]'s slow path: its `gc` byte
    /// has `WATCH` (an old object not yet remembered).
    ///
    /// A store whose owner answers false needs no barrier call until the next allocation,
    /// collection step or safepoint, so a leaf handler can test this once, bail to its
    /// generic variant when it is true, and skip the barrier otherwise.
    ///
    /// # Safety
    /// `owner` is the start of a live heap object.
    #[inline(always)]
    #[must_use]
    pub const unsafe fn needs_barrier(owner: NonNull<GcHeader>) -> bool {
        // SAFETY: caller contract: the owner is live, so its header byte is readable.
        let flags = unsafe { gc_byte(owner).read() };
        flags & GcFlags::WATCH.bits() != 0
    }

    /// The barrier's slow path: records `owner` in the remembered set, sets `REMEMBERED` and
    /// clears `WATCH`. Never collects, never allocates on the heap, never runs Python.
    #[cold]
    #[inline(never)]
    fn remember(&self, owner: NonNull<GcHeader>) {
        // SAFETY: the owner is a live object; the collector owns its `gc` byte.
        unsafe {
            update_flags(owner, |flags| {
                flags.without(GcFlags::WATCH).with(GcFlags::REMEMBERED)
            });
        }
        self.remembered.borrow_mut().push(owner);
    }

    /// The allocated object whose slot contains `addr`, if any: the lookup conservative
    /// scanning uses. Addresses in free slots, arena tails and foreign memory give `None`.
    #[inline]
    pub fn object_containing(&self, addr: usize) -> Option<NonNull<GcHeader>> {
        self.arenas
            .object_containing(addr, self.all_cursors())
            .or_else(|| self.large.object_containing(addr))
    }

    /// Whether `object` is the start of an allocated object.
    fn is_object_start(&self, object: NonNull<GcHeader>) -> bool {
        self.object_containing(object.addr().get()) == Some(object)
    }

    /// Whether the object starting at `addr` is old; false outside the heap.
    fn is_old(&self, addr: usize) -> bool {
        self.arenas
            .is_old(addr)
            .or_else(|| self.large.is_old(addr))
            .unwrap_or(false)
    }

    /// Whether the object starting at `addr` is young; false outside the heap.
    fn is_young(&self, addr: usize) -> bool {
        self.arenas
            .is_old(addr)
            .or_else(|| self.large.is_old(addr))
            .is_some_and(|old| !old)
    }

    /// Calls `visitor` with every allocated object, in unspecified order (`gc.get_objects()`).
    ///
    /// That is every object not reclaimed yet: the survivors of the last collection
    /// (frozen ones included) and everything allocated since, including objects that have
    /// become unreachable but were not collected yet and objects whose constructor has not
    /// finished (their fields are zero or complete, as the allocation rules require). All of
    /// them stay valid while the heap is borrowed, and the visitor cannot allocate or collect
    /// because the heap is. A pointer kept past the call must be rooted before the next
    /// allocation.
    pub fn visit_objects(&self, mut visitor: impl FnMut(NonNull<GcHeader>)) {
        for object in self
            .arenas
            .objects(self.all_cursors())
            .chain(self.large.objects())
        {
            visitor(object);
        }
    }

    /// Calls `visitor` with every heap object `object` refers to, as its kind's registered
    /// trace function reports them, in report order and with repeats (`gc.get_referents()`).
    ///
    /// The header's type pointer is not included (the collector traces it separately), and
    /// neither are reported pointers that are not the start of an allocated object. Every
    /// object passed to `visitor` is allocated, as for [`Self::visit_objects`].
    ///
    /// # Panics
    /// If `object` is not the start of an allocated object, or its kind is not registered.
    pub fn visit_referents(
        &self,
        object: NonNull<GcHeader>,
        mut visitor: impl FnMut(NonNull<GcHeader>),
    ) {
        assert!(
            self.is_object_start(object),
            "{object:p} is not the start of an allocated object"
        );
        let mut tracer = Tracer::new();
        self.trace_fields(object, &mut tracer);
        for referent in tracer.drain() {
            if self.is_object_start(referent) {
                visitor(referent);
            }
        }
    }

    /// Walks every allocation and its full list of traced field pointers, reusing one
    /// scratch stack across the walk. Includes internal backing storage; excludes header
    /// type pointers (available from the object), weak targets and ephemeron entries.
    /// A field can point outside this heap; a heap graph should resolve it against the
    /// allocation set from [`Self::visit_objects`], not dereference it.
    pub fn visit_graph(&self, mut visitor: impl FnMut(NonNull<GcHeader>, &[NonNull<GcHeader>])) {
        let mut tracer = Tracer::for_snapshot();
        self.visit_objects(|object| {
            self.trace_fields(object, &mut tracer);
            visitor(object, tracer.pending());
            tracer.clear();
        });
    }

    /// Reports the outgoing references of `object` as its kind's trace function reports
    /// them, without the header's type pointer.
    ///
    /// # Panics
    /// If the object's kind is not registered.
    fn trace_fields(&self, object: NonNull<GcHeader>, tracer: &mut Tracer) {
        // SAFETY: allocated objects start with a header written at allocation.
        let kind = unsafe { object.as_ref() }.kind();
        let ops = self
            .kinds
            .get(kind)
            .unwrap_or_else(|| panic!("{kind:?} object at {object:p} has no registered kind"));
        if let Some(trace) = ops.trace {
            // SAFETY: the object is allocated and of the kind `trace` was registered for.
            unsafe {
                trace(object, tracer);
            }
        }
    }

    /// Reports every outgoing reference of `object`, its type pointer included.
    fn trace_children(&self, object: NonNull<GcHeader>, tracer: &mut Tracer) {
        // SAFETY: allocated objects start with a header written at allocation.
        tracer.object(unsafe { object.as_ref() }.ty());
        self.trace_fields(object, tracer);
    }

    /// Makes every allocated object a permanent root (`gc.freeze()`): frozen objects, and
    /// everything they refer to, survive every collection until [`Self::unfreeze`]. Objects
    /// allocated later are not frozen; freezing again adds them.
    ///
    /// Freezing finishes an active major cycle and makes every object old, so minor
    /// collections never trace frozen objects again.
    pub fn freeze(&mut self) {
        if self.marking {
            self.finish_cycle();
        }
        self.promote_all();
        self.frozen_objects = self.arenas.freeze() + self.large.freeze();
    }

    /// Makes every frozen object collectable again (`gc.unfreeze()`).
    pub fn unfreeze(&mut self) {
        self.arenas.unfreeze();
        self.large.unfreeze();
        self.frozen_objects = 0;
    }

    /// Objects frozen by the last [`Self::freeze`] (`gc.get_freeze_count()`). Frozen objects
    /// are never freed, so the count stays exact until [`Self::unfreeze`].
    pub const fn frozen_objects(&self) -> usize {
        self.frozen_objects
    }

    /// Whether `object` is frozen (`gc.get_objects()` leaves frozen objects out, as CPython
    /// does).
    ///
    /// # Panics
    /// If `object` is not the start of an allocated object.
    pub fn is_frozen(&self, object: NonNull<GcHeader>) -> bool {
        assert!(
            self.is_object_start(object),
            "{object:p} is not the start of an allocated object"
        );
        let addr = object.addr().get();
        self.arenas
            .is_frozen(addr)
            .or_else(|| self.large.is_frozen(addr))
            .unwrap_or(false)
    }

    /// Records `bytes` of memory a live object obtained outside the heap; it counts toward
    /// the nursery like heap allocation. Cursors holding more slots than the triggers now
    /// allow give them up, so the next allocation sees the lowered limit. Only a substantial
    /// external allocation also shrinks the cache of freed large mappings to its reserve.
    pub fn note_external_alloc(&mut self, bytes: usize) {
        if bytes >= 1 << 20 {
            self.large.trim_cache();
        }
        self.stats.external_bytes += bytes;
        self.external_since_collection += bytes;
        self.refresh_limits();
        self.trim_cursors();
    }

    /// Records that a live object gave back `bytes` of memory it owned outside the heap. A
    /// collection cannot reclaim memory already given back, so it stops counting toward the
    /// nursery: a stream that allocates its buffer and closes it between two collections
    /// does not bring the next one closer.
    pub const fn note_external_free(&mut self, bytes: usize) {
        self.stats.external_bytes = self.stats.external_bytes.saturating_sub(bytes);
        self.external_since_collection = self.external_since_collection.saturating_sub(bytes);
        self.refresh_limits();
    }

    /// The conservative roots the last collection's native-stack scan found: each stack word
    /// or spilled register that resolved to an object, so a test can name what kept an
    /// object alive (debug builds only).
    #[cfg(debug_assertions)]
    pub fn conservative_hits(&self) -> &[ConservativeHit] {
        &self.conservative_hits
    }

    /// Exact allocation and collection counters; excludes the unused parts of grants.
    pub fn stats(&self) -> HeapStats {
        let (objects, bytes) = self.unused();
        HeapStats {
            bytes_allocated: self.stats.bytes_allocated - bytes,
            objects_allocated: self.stats.objects_allocated - objects,
            ..self.stats
        }
    }

    /// Completed collections, without inspecting any allocation cursors.
    #[inline(always)]
    pub const fn collection_count(&self) -> u64 {
        self.stats.collections
    }

    /// Completed minor collections since the last major.
    pub const fn minor_collections_since_major(&self) -> u64 {
        self.stats.minor_collections_since_major
    }

    /// The per-generation records of past collections, as `_remote_debugging.get_gc_stats`
    /// reports them (CPython's `gc_stats`).
    pub const fn collection_log(&self) -> &CollectionLog {
        &self.log
    }

    /// Logs the major collections that follow as `generation` (1 or 2; 2 by default), as an
    /// explicit `gc.collect(1)` asks.
    pub const fn set_major_generation(&mut self, generation: usize) {
        self.major_generation = generation;
    }

    /// Where the heap's memory lies now: arenas and their used slots per size class, large
    /// objects and the bookkeeping beside them.
    pub fn usage(&self) -> HeapUsage {
        let classes = self.arenas.class_usage(self.all_cursors());
        HeapUsage {
            class_arenas: classes.map(|(arenas, _)| arenas),
            class_used_bytes: classes.map(|(_, used)| used),
            large_objects: self.large.object_count(),
            large_bytes: self.large.mapped_bytes(),
            large_cached_bytes: self.large.cached_bytes(),
            side_bytes: self.arenas.side_bytes(),
            collector_bytes: self.tracer.reserved_bytes()
                + self.span_queue.reserved_bytes()
                + self.medium_work.capacity() * size_of::<NonNull<GcHeader>>()
                + self.remembered.borrow().capacity() * size_of::<NonNull<GcHeader>>(),
        }
    }

    /// The bytes `object`'s slot occupies: its size class, or the pages of a large object;
    /// `None` if `object` is not an allocated object.
    pub fn allocated_size(&self, object: NonNull<GcHeader>) -> Option<usize> {
        if !self.is_object_start(object) {
            return None;
        }
        let addr = object.addr().get();
        self.arenas
            .capacity(addr)
            .or_else(|| self.large.capacity(addr))
    }
}

/// The `gc` byte of `object`'s header.
#[inline(always)]
const fn gc_byte(object: NonNull<GcHeader>) -> *mut u8 {
    object
        .cast::<u8>()
        .as_ptr()
        .wrapping_add(GcHeader::GC_OFFSET)
}

/// Rewrites the collector flags of `object` with `update`.
///
/// # Safety
/// `object` is a live heap object. The `gc` byte belongs to the collector: no Rust reference
/// to it may be held, and nothing else writes it.
unsafe fn update_flags(object: NonNull<GcHeader>, update: impl FnOnce(GcFlags) -> GcFlags) {
    let byte = gc_byte(object);
    // SAFETY: guaranteed by the caller.
    unsafe {
        byte.write(update(GcFlags::from_bits(byte.read())).bits());
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        for object in self
            .arenas
            .objects(self.all_cursors())
            .chain(self.large.objects())
        {
            // SAFETY: every allocated slot holds an object whose header was written at
            // allocation; it is released exactly once, here, and its memory stays mapped
            // until the fields drop.
            unsafe {
                self.kinds.release(object);
            }
        }
    }
}

type SlowAllocation = Result<NonNull<GcHeader>, HeapError>;

/// Scalar slow-path arguments passed through the native entry stub.
#[repr(C)]
struct AllocationFlags {
    kind: ObjKind,
    payload: Payload,
    release: Release,
    space: Space,
}

/// The mutator stack snapshot and a pending allocation's type, if any.
#[derive(Clone, Copy)]
struct EntryRoots {
    floor: usize,
    ty: *mut OpaqueType,
}

/// Whether an allocation clears the payload.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Payload {
    /// Every byte after the header is zero.
    Zeroed,
    /// The caller initialises the payload ([`Heap::alloc_uninit`]).
    Uninitialised,
}

/// Clears the payload of a fresh small object: `size` bytes rounded up to 16, header
/// excluded, in 16-byte stores. The stores are volatile so the loop stays inline instead of
/// becoming a `memset` call, which costs more than the two or three stores a typical object
/// needs.
#[inline(always)]
fn zero_payload(object: NonNull<GcHeader>, size: usize) {
    let end = size.next_multiple_of(16);
    let mut offset = GcHeader::SIZE;
    while offset < end {
        // SAFETY: the slot holds at least `size` rounded up to 16 bytes (every class size
        // is a multiple of 16) and is 16-byte aligned; nothing else refers to it yet.
        unsafe {
            object
                .cast::<u8>()
                .as_ptr()
                .add(offset)
                .cast::<u128>()
                .write_volatile(0);
        }
        offset += 16;
    }
}

/// The size of a buffer for the verifier: buffers have no size of their own beyond the
/// header, since only their owner knows how much they hold.
const unsafe fn buffer_size(_: NonNull<GcHeader>) -> usize {
    GcHeader::SIZE
}

/// How the collector treats [`ObjKind::Buffer`] objects: nothing to trace, nothing to
/// release.
const BUFFER_OPS: KindOps = KindOps {
    trace: None,
    size: buffer_size,
    release: None,
};

#[cfg(test)]
mod tests {
    use core::ptr::{self, NonNull};
    use core::slice;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use abi::{GcFlags, GcHeader, ObjKind, OpaqueType};

    use super::{Heap, HeapConfig, Stress};
    use crate::arena::{ARENA_SIZE, Scope};
    use crate::kind::KindOps;
    use crate::mapping::{ADDRESS_LIMIT, page_size};
    use crate::size_class::{LARGE_LAYOUT, MAX_SMALL_SIZE, SizeClass};
    use crate::test_fixture::scrub_stack;

    /// Behaviour of the `Tuple` objects these tests allocate: no references.
    const TUPLE_OPS: KindOps = KindOps {
        trace: None,
        size: size_16,
        release: None,
    };

    /// A heap with 256 arenas of room and the default byte budget.
    fn heap() -> Heap {
        heap_with_budget(HeapConfig::default().budget_bytes)
    }

    /// A heap with 256 arenas of room and a byte budget of `budget_bytes`.
    fn heap_with_budget(budget_bytes: usize) -> Heap {
        let config = HeapConfig {
            reserve_bytes: 256 * ARENA_SIZE,
            budget_bytes,
            max_budget_bytes: budget_bytes,
            ..HeapConfig::default()
        };
        let mut heap = Heap::new(config).expect("heap");
        heap.register_kind(ObjKind::Tuple, TUPLE_OPS);
        heap
    }

    const fn ty() -> *mut OpaqueType {
        ptr::without_provenance_mut(0x7_0000)
    }

    fn alloc(heap: &mut Heap, size: usize) -> NonNull<GcHeader> {
        heap.alloc(ObjKind::Tuple, ty(), size).expect("allocation")
    }

    fn addr(object: NonNull<GcHeader>) -> usize {
        object.addr().get()
    }

    /// The bytes of `object` after its header, up to `size`.
    const fn payload<'a>(object: NonNull<GcHeader>, size: usize) -> &'a mut [u8] {
        let len = size.saturating_sub(GcHeader::SIZE);
        // SAFETY: the object owns at least `size` bytes and the test holds no other view.
        unsafe { slice::from_raw_parts_mut(object.cast::<u8>().as_ptr().add(GcHeader::SIZE), len) }
    }

    const SIZES: [usize; 15] = [
        0, 1, 15, 16, 17, 48, 255, 256, 257, 1000, 8191, 8192, 8193, 20_000, 100_000,
    ];

    #[test]
    fn a_reopened_chunk_exposes_only_initialised_objects_to_heap_walks() {
        let mut heap = heap_with_budget(ARENA_SIZE);
        let old = heap
            .alloc(ObjKind::Tuple, ptr::null_mut(), 48)
            .expect("first class");
        payload(old, 48).fill(0x5a);
        heap.reset_cursors();
        let census = heap.arenas.sweep(Scope::Full, true, 1, false, &mut |_| {});
        assert_eq!(census.freed_objects, 1);
        heap.visit_objects(|_| panic!("a cached chunk has no published objects"));
        heap.verify().expect("the cached chunk is not an arena");

        let fresh = heap
            .alloc(ObjKind::Tuple, ptr::null_mut(), 80)
            .expect("different class");
        assert_eq!(addr(fresh), addr(old));
        assert!(payload(fresh, 80).iter().all(|&byte| byte == 0));
        let mut seen = 0;
        heap.visit_objects(|object| {
            assert_eq!(object, fresh);
            seen += 1;
        });
        assert_eq!(seen, 1);
        heap.verify()
            .expect("the new header and free slots are valid");
    }

    #[test]
    fn a_recycling_heap_reopens_a_dropped_heaps_pages_without_their_bytes() {
        // No other test reserves this size, so no other heap takes the spare.
        let config = HeapConfig {
            reserve_bytes: 37 * ARENA_SIZE,
            recycle: true,
            verify: true,
            ..HeapConfig::default()
        };
        let mut first = Heap::new(config).expect("first heap");
        first.register_kind(ObjKind::Tuple, TUPLE_OPS);
        let old = first
            .alloc(ObjKind::Tuple, ptr::null_mut(), 48)
            .expect("old object");
        payload(old, 48).fill(0x5a);
        // Past the first 80-byte slot: stale bytes in a slot the second heap leaves free.
        let next = first
            .alloc(ObjKind::Tuple, ptr::null_mut(), 48)
            .expect("old object");
        payload(next, 48).fill(0x5a);
        let old = addr(old);
        drop(first);

        let mut second = Heap::new(config).expect("second heap");
        second.register_kind(ObjKind::Tuple, TUPLE_OPS);
        let fresh = second
            .alloc(ObjKind::Tuple, ptr::null_mut(), 80)
            .expect("fresh object");
        assert_eq!(addr(fresh) & !(ARENA_SIZE - 1), old & !(ARENA_SIZE - 1));
        assert!(payload(fresh, 80).iter().all(|&byte| byte == 0));
        second.reset_cursors();
        second.verify().expect("inherited free slots hold poison");
    }

    #[test]
    fn grant_only_allocation_stops_at_the_collection_boundary() {
        let mut heap = heap_with_budget(96);
        let try_grant = |heap: &mut Heap| heap.try_alloc_granted(ObjKind::Tuple, ty(), 48);
        assert!(try_grant(&mut heap).is_none(), "no refill on a cold cursor");
        alloc(&mut heap, 48);
        let second = try_grant(&mut heap).expect("second slot in the grant");
        assert_eq!(payload(second, 48), &[0; 32]);
        assert!(try_grant(&mut heap).is_none(), "no refill beyond the grant");
        assert_eq!(heap.stats().objects_allocated, 2);
        assert_eq!(heap.stats().collections, 0);
        alloc(&mut heap, 48);
        assert_eq!(heap.stats().collections, 1);
    }

    #[test]
    fn stats_exclude_outstanding_tails_across_classes() {
        let mut heap = heap_with_budget(ARENA_SIZE);
        let plain = alloc(&mut heap, 48);
        alloc(&mut heap, 128);
        alloc(&mut heap, 48);
        assert_eq!(heap.stats().objects_allocated, 3);
        assert_eq!(heap.stats().bytes_allocated, 224);
        assert_eq!(heap.allocations_since_collection(), 3);
        assert_eq!(heap.bytes_since_collection(), 224);
        assert_eq!(heap.object_containing(addr(plain) + 8), Some(plain));
        let mut seen = 0;
        heap.visit_objects(|_| seen += 1);
        assert_eq!(seen, 3);
        heap.release_cursor_slots();
        assert_eq!(heap.stats().objects_allocated, 3);
        assert_eq!(heap.stats().bytes_allocated, 224);
    }

    #[test]
    fn unpublished_bytes_return_slots_and_mappings_without_using_the_nursery() {
        let mut heap = heap_with_budget(512 * 1024);
        heap.register_kind(ObjKind::Bytes, TUPLE_OPS);
        heap.set_allocation_threshold(2);
        for size in [5120, MAX_SMALL_SIZE, 64 * 1024, 256 * 1024] {
            for _ in 0..1000 {
                let object = heap.alloc(ObjKind::Bytes, ty(), size).expect("bytes");
                let allocation = heap.unpublished_allocation(size).expect("within budget");
                // SAFETY: `object` never escaped and the checkpoint immediately followed it.
                unsafe { heap.discard_unpublished_bytes(object, allocation) };
                assert!(heap.object_containing(addr(object)).is_none());
            }
        }
        assert_eq!(heap.stats().objects_allocated, 4000);
        assert_eq!(heap.stats().objects_collected, 4000);
        assert_eq!(heap.stats().minor_collections, 0);
    }

    #[test]
    fn unpublished_bytes_above_the_nursery_defer_to_sweep() {
        let budget = 512 * 1024;
        let heap = heap_with_budget(budget);
        assert!(heap.unpublished_allocation(budget).is_some());
        assert!(heap.unpublished_allocation(budget + 1).is_none());
    }

    #[test]
    fn unpublished_bytes_can_be_discarded_after_promotion_and_freezing() {
        let mut heap = heap();
        heap.register_kind(ObjKind::Bytes, TUPLE_OPS);
        for (size, freeze) in [(5120, false), (5120, true), (64 * 1024, true)] {
            let object = heap.alloc(ObjKind::Bytes, ty(), size).expect("bytes");
            let allocation = heap.unpublished_allocation(size).expect("within budget");
            heap.collect_young();
            if freeze {
                heap.freeze();
                assert!(heap.is_frozen(object));
            }
            // SAFETY: no reference other than this test's conservative stack root existed.
            unsafe { heap.discard_unpublished_bytes(object, allocation) };
            assert!(heap.object_containing(addr(object)).is_none());
            assert_eq!(heap.frozen_objects(), 0);
            assert_eq!(heap.stats().live_objects, 0);
            assert_eq!(heap.reclaimed, (0, 0), "the charging epoch ended");
        }
    }

    #[test]
    fn grant_charging_stays_exact_through_interleaved_refills_and_collections() {
        let mut heap = heap_with_budget(64 * 1024);
        let mut expected_bytes = 0;
        for round in 0..4000 {
            let size = [16, 48, 200, 1000][round % 4];
            let _ = alloc(&mut heap, size);
            expected_bytes += SizeClass::for_size(size).expect("small").bytes() as u64;
            let stats = heap.stats();
            assert_eq!(stats.objects_allocated, round as u64 + 1);
            assert_eq!(stats.bytes_allocated, expected_bytes);
        }
        assert!(heap.stats().collections > 0, "the budget was crossed");
    }

    #[test]
    fn needs_barrier_is_the_barriers_watch_test() {
        let mut heap = heap();
        let object = alloc(&mut heap, 32);
        // SAFETY: a live object of this heap.
        assert!(!unsafe { Heap::needs_barrier(object) }, "a young owner");
        // SAFETY: the object is live and the test is the only mutator of its flags.
        unsafe {
            super::update_flags(object, |flags| {
                flags.with(GcFlags::OLD).with(GcFlags::WATCH)
            });
        }
        // SAFETY: as above.
        let watched = unsafe { Heap::needs_barrier(object) };
        assert!(watched, "an old, unremembered owner");
        heap.barrier(object);
        // SAFETY: as above.
        let watched = unsafe { Heap::needs_barrier(object) };
        assert!(!watched, "a remembered owner");
        assert_eq!(heap.remembered.borrow().as_slice(), &[object]);
        // Back to a plain young object, so the heap's teardown sees ordinary state.
        heap.remembered.borrow_mut().clear();
        // SAFETY: as above.
        unsafe {
            super::update_flags(object, |flags| {
                flags.without(GcFlags::OLD).without(GcFlags::REMEMBERED)
            });
        }
    }

    #[test]
    fn allocations_are_aligned_low_zeroed_and_initialised() {
        let mut heap = heap();
        for size in SIZES {
            let object = alloc(&mut heap, size);
            assert!(addr(object).is_multiple_of(16), "size {size}");
            assert!(addr(object) + size.max(16) <= ADDRESS_LIMIT, "size {size}");
            // SAFETY: the header was just initialised.
            let header = unsafe { object.as_ref() };
            assert_eq!(header.kind(), ObjKind::Tuple);
            assert_eq!(header.ty(), ty());
            assert_eq!(header.flags(), GcFlags::EMPTY);
            assert_eq!(header.aux(), 0);
            let layout = SizeClass::for_size(size).map_or(LARGE_LAYOUT, SizeClass::layout);
            assert_eq!(header.layout(), layout, "size {size}");
            assert!(
                payload(object, size).iter().all(|&byte| byte == 0),
                "size {size}"
            );
        }
    }

    #[test]
    fn distinct_live_allocations_never_overlap() {
        // Nothing is rooted, so the budget must exceed everything allocated here.
        let mut heap = heap_with_budget(64 << 20);
        let mut objects = Vec::new();
        for i in 0..6000_usize {
            let size = if i % 997 == 0 {
                MAX_SMALL_SIZE + 1 + i
            } else {
                (i * 37) % 700
            };
            let object = alloc(&mut heap, size);
            payload(object, size).fill(i as u8);
            objects.push((addr(object), size.max(16), object, i as u8));
        }
        for &(_, size, object, fill) in &objects {
            assert!(payload(object, size).iter().all(|&byte| byte == fill));
        }
        objects.sort_unstable_by_key(|&(start, ..)| start);
        for pair in objects.windows(2) {
            let ((start, size, ..), (next, ..)) = (pair[0], pair[1]);
            assert!(start + size <= next, "{start:#x}+{size} overlaps {next:#x}");
        }
    }

    #[test]
    fn size_class_boundaries_set_slot_spacing() {
        // In a fresh heap each class fills its first arena slot by slot, so the distance
        // between two consecutive allocations of one size is the class size.
        let cases = [
            (0, 16),
            (1, 16),
            (16, 16),
            (17, 32),
            (256, 256),
            (257, 320),
            (8192, 8192),
        ];
        for (size, spacing) in cases {
            let mut heap = heap();
            let first = alloc(&mut heap, size);
            let second = alloc(&mut heap, size);
            assert_eq!(addr(second) - addr(first), spacing, "size {size}");
        }
    }

    #[test]
    fn objects_above_the_threshold_are_large() {
        let mut heap = heap();
        let small = alloc(&mut heap, MAX_SMALL_SIZE);
        let large = alloc(&mut heap, MAX_SMALL_SIZE + 1);
        // SAFETY: both headers were just initialised.
        let (small_layout, large_layout) =
            unsafe { (small.as_ref().layout(), large.as_ref().layout()) };
        assert_ne!(small_layout, LARGE_LAYOUT);
        assert_eq!(large_layout, LARGE_LAYOUT);
        assert!(addr(large).is_multiple_of(page_size()));
        let mapped = (MAX_SMALL_SIZE + 1).next_multiple_of(page_size());
        assert_eq!(
            heap.stats().bytes_allocated,
            (MAX_SMALL_SIZE + mapped) as u64
        );
        assert_eq!(heap.stats().objects_allocated, 2);
    }

    #[test]
    fn lookup_maps_every_byte_of_a_small_slot_to_its_object() {
        let mut heap = heap();
        let a = alloc(&mut heap, 40);
        let b = alloc(&mut heap, 40);
        assert_eq!(addr(b), addr(a) + 48);
        assert_eq!(heap.object_containing(addr(a)), Some(a), "first byte");
        assert_eq!(
            heap.object_containing(addr(a) + 17),
            Some(a),
            "interior byte"
        );
        assert_eq!(heap.object_containing(addr(a) + 47), Some(a), "last byte");
        assert_eq!(
            heap.object_containing(addr(a) + 48),
            Some(b),
            "one past the end"
        );
        assert_eq!(
            heap.object_containing(addr(b) + 48),
            None,
            "free slot, first byte"
        );
        assert_eq!(
            heap.object_containing(addr(b) + 95),
            None,
            "free slot, last byte"
        );
    }

    #[test]
    fn lookup_rejects_arena_tails_and_foreign_addresses() {
        let mut heap = heap();
        // 320-byte slots live in 8 KiB Green Tea spans (8192 / 320 = 25 slots, 192-byte tail).
        let first_gt = alloc(&mut heap, 300);
        let gt_slots = crate::span::SPAN_SIZE / 320;
        for _ in 1..gt_slots {
            alloc(&mut heap, 300);
        }
        let last_gt_slot = addr(first_gt) + (gt_slots - 1) * 320;
        assert!(heap.object_containing(last_gt_slot + 319).is_some());
        assert_eq!(
            heap.object_containing(last_gt_slot + 320),
            None,
            "Green Tea span tail"
        );
        let span_end = addr(first_gt) + crate::span::SPAN_SIZE;
        assert_eq!(
            heap.object_containing(span_end - 1),
            None,
            "last byte of the Green Tea span"
        );
        // 640-byte slots live in 256 KiB medium arenas and leave a 384-byte tail.
        let first = alloc(&mut heap, 600);
        let slots = ARENA_SIZE / 640;
        for _ in 1..slots {
            alloc(&mut heap, 600);
        }
        let last_slot = addr(first) + (slots - 1) * 640;
        assert!(heap.object_containing(last_slot + 639).is_some());
        assert_eq!(heap.object_containing(last_slot + 640), None, "arena tail");
        let arena_end = addr(first) + ARENA_SIZE;
        assert_eq!(
            heap.object_containing(arena_end - 1),
            None,
            "last byte of the arena"
        );
        let local = 0_u64;
        for foreign in [
            0,
            16,
            ADDRESS_LIMIT - 16,
            usize::MAX,
            (&raw const local).addr(),
        ] {
            assert_eq!(heap.object_containing(foreign), None, "{foreign:#x}");
        }
    }

    #[test]
    fn lookup_maps_every_byte_of_a_large_object_to_it() {
        let mut heap = heap();
        let size = MAX_SMALL_SIZE + 20_000;
        let object = alloc(&mut heap, size);
        assert_eq!(
            heap.object_containing(addr(object)),
            Some(object),
            "first byte"
        );
        assert_eq!(
            heap.object_containing(addr(object) + 12_345),
            Some(object),
            "interior byte"
        );
        assert_eq!(
            heap.object_containing(addr(object) + size - 1),
            Some(object),
            "last byte"
        );
        assert_eq!(
            heap.object_containing(addr(object) + size),
            None,
            "one past the end"
        );
        assert_eq!(
            heap.object_containing(addr(object) - 1),
            None,
            "one before the start"
        );
    }

    /// Functions next to hot objects of their size would spread those over more cache
    /// lines: the function entries give them arenas that hold nothing else.
    #[test]
    fn the_function_space_holds_only_functions() {
        let mut heap = heap();
        heap.register_kind(ObjKind::Function, TUPLE_OPS);
        let base = heap.arenas.span().start;
        let span = |object: NonNull<GcHeader>| (addr(object) - base) / crate::span::SPAN_SIZE;
        // SAFETY: the test never traces the objects.
        let function = |heap: &mut Heap| unsafe { heap.alloc_function_uninit(ty(), 80) }.expect("allocation");
        let tuples: Vec<_> = (0..4).map(|_| alloc(&mut heap, 80)).collect();
        let functions: Vec<_> = (0..4).map(|_| function(&mut heap)).collect();
        let tuple = alloc(&mut heap, 80);
        assert!(tuples.iter().all(|&object| span(object) == span(tuple)));
        assert!(functions.iter().all(|&object| span(object) == span(functions[0])));
        assert_ne!(span(functions[0]), span(tuple));
        let granted = heap.try_alloc_function_granted(ty(), 80).expect("a granted slot");
        assert_eq!(span(granted), span(functions[0]));
        let class = crate::size_class::SizeClass::for_size(80).expect("small");
        assert_ne!(
            heap.function_cursor_addr(class),
            heap.cursor_addr(class, ObjKind::Function),
            "compiled allocation"
        );
        // A generic entry allocates a function like any other object.
        let generic = heap.alloc(ObjKind::Function, ty(), 80).expect("allocation");
        assert_eq!(span(generic), span(tuple));
    }

    #[test]
    fn budget_and_external_memory_are_accounted() {
        let mut heap = heap();
        for _ in 0..10 {
            alloc(&mut heap, 40);
        }
        heap.note_external_alloc(1000);
        heap.note_external_free(400);
        let stats = heap.stats();
        assert_eq!(stats.bytes_allocated, 480);
        assert_eq!(stats.objects_allocated, 10);
        assert_eq!(stats.external_bytes, 600);
        assert_eq!(heap.bytes_since_collection(), 480);
        assert_eq!(heap.allocations_since_collection(), 10);
    }

    #[test]
    fn the_byte_budget_triggers_at_the_allocation_that_would_pass_it() {
        let mut heap = heap_with_budget(64);
        alloc(&mut heap, 40);
        assert_eq!(heap.stats().collections, 0, "48 of 64 bytes used");
        alloc(&mut heap, 40);
        assert_eq!(
            heap.stats().collections,
            1,
            "96 bytes would pass the budget"
        );
        assert_eq!(heap.allocations_since_collection(), 1);
        assert_eq!(
            heap.bytes_since_collection(),
            0,
            "the collection ran for the allocation, so its bytes closed the old nursery"
        );
    }

    #[test]
    fn an_allocation_past_the_nursery_collects_once_not_again_at_the_next() {
        let mut heap = heap_with_budget(4096);
        alloc(&mut heap, 16);
        alloc(&mut heap, 64 << 10);
        assert_eq!(
            heap.stats().collections,
            1,
            "the large object collects first"
        );
        alloc(&mut heap, 16);
        assert_eq!(
            heap.stats().collections,
            1,
            "the large object does not overfill the next nursery"
        );
    }

    #[test]
    fn external_memory_counts_against_the_byte_budget() {
        let mut heap = heap_with_budget(64);
        heap.note_external_alloc(60);
        alloc(&mut heap, 16);
        assert_eq!(heap.stats().collections, 1);
    }

    #[test]
    fn external_memory_given_back_before_a_collection_does_not_count_against_the_budget() {
        let mut heap = heap_with_budget(64);
        heap.note_external_alloc(60);
        heap.note_external_free(60);
        alloc(&mut heap, 16);
        assert_eq!(heap.stats().collections, 0);
    }

    #[test]
    fn external_memory_noted_while_a_cursor_holds_slots_triggers_the_next_allocation() {
        let mut heap = heap_with_budget(4096);
        alloc(&mut heap, 16);
        assert_eq!(
            heap.stats().collections,
            0,
            "the refill took slots for later allocations"
        );
        heap.note_external_alloc(4096);
        alloc(&mut heap, 16);
        assert_eq!(heap.stats().collections, 1);
    }

    #[test]
    fn the_object_threshold_counts_allocations_since_the_last_collection() {
        let mut heap = heap();
        assert_eq!(heap.allocation_threshold(), usize::MAX);
        heap.set_allocation_threshold(3);
        assert_eq!(heap.allocation_threshold(), 3);
        for _ in 0..3 {
            alloc(&mut heap, 16);
        }
        assert_eq!(heap.stats().collections, 0);
        assert_eq!(heap.allocations_since_collection(), 3);
        alloc(&mut heap, 16);
        assert_eq!(
            heap.stats().collections,
            1,
            "the fourth allocation collects"
        );
        assert_eq!(heap.allocations_since_collection(), 1);
        alloc(&mut heap, MAX_SMALL_SIZE + 1);
        alloc(&mut heap, 16);
        assert_eq!(heap.stats().collections, 1, "large objects count too");
        alloc(&mut heap, 16);
        assert_eq!(heap.stats().collections, 2);
    }

    #[test]
    fn a_zero_threshold_turns_off_budget_collections() {
        let mut heap = heap_with_budget(64);
        heap.set_allocation_threshold(0);
        for _ in 0..100 {
            alloc(&mut heap, 40);
        }
        assert_eq!(heap.stats().collections, 0);
        heap.set_stress(Stress::On);
        alloc(&mut heap, 40);
        assert_eq!(heap.stats().collections, 1, "stress mode still collects");
        heap.set_stress(Stress::Off);
        heap.set_allocation_threshold(usize::MAX);
        // At most the 101 objects allocated so far survive, so the budget is below 101 * 48
        // bytes and 200 more allocations of 48 bytes pass it.
        for _ in 0..200 {
            alloc(&mut heap, 40);
        }
        assert!(heap.stats().collections >= 2, "the byte budget is back");
    }

    #[test]
    fn disabling_automatic_collection_gates_every_trigger_until_re_enabled() {
        let mut heap = heap_with_budget(64);
        assert!(heap.automatic_collection());
        heap.set_automatic_collection(false);
        assert!(!heap.automatic_collection());
        heap.set_stress(Stress::On);
        heap.set_allocation_threshold(2);
        for _ in 0..50 {
            alloc(&mut heap, 40);
        }
        assert_eq!(heap.stats().collections, 0);
        heap.collect();
        assert_eq!(
            heap.stats().collections,
            1,
            "explicit collections still run"
        );
        heap.set_stress(Stress::Off);
        for _ in 0..3 {
            alloc(&mut heap, 16);
        }
        assert_eq!(heap.stats().collections, 1);
        heap.set_automatic_collection(true);
        alloc(&mut heap, 16);
        assert_eq!(
            heap.stats().collections,
            2,
            "a threshold passed while disabled collects at the next allocation"
        );
    }

    #[test]
    fn running_out_of_memory_collects_even_when_disabled() {
        let config = HeapConfig {
            reserve_bytes: ARENA_SIZE,
            ..HeapConfig::default()
        };
        let mut heap = Heap::new(config).expect("heap");
        heap.register_kind(ObjKind::Tuple, TUPLE_OPS);
        heap.set_automatic_collection(false);
        fill_arena_with_garbage(&mut heap);
        scrub_stack();
        assert!(heap.alloc(ObjKind::Tuple, ty(), MAX_SMALL_SIZE).is_ok());
        assert_eq!(heap.stats().collections, 1);
    }

    /// Fills the only arena with unreachable objects.
    #[inline(never)]
    fn fill_arena_with_garbage(heap: &mut Heap) {
        for _ in 0..ARENA_SIZE / MAX_SMALL_SIZE {
            alloc(heap, MAX_SMALL_SIZE);
        }
    }

    static RELEASED: AtomicUsize = AtomicUsize::new(0);

    const unsafe fn size_16(_: NonNull<GcHeader>) -> usize {
        16
    }

    unsafe fn count_release(_: NonNull<GcHeader>) -> usize {
        RELEASED.fetch_add(1, Ordering::Relaxed);
        0
    }

    #[test]
    fn dropping_the_heap_releases_every_object_once() {
        let mut heap = heap();
        let ops = KindOps {
            trace: None,
            size: size_16,
            release: Some(count_release),
        };
        heap.register_kind(ObjKind::Bytes, ops);
        for size in [16, 500, 50_000] {
            heap.alloc(ObjKind::Bytes, ty(), size).expect("allocation");
        }
        alloc(&mut heap, 16);
        drop(heap);
        assert_eq!(RELEASED.load(Ordering::Relaxed), 3);
    }

    #[test]
    #[should_panic(expected = "registered twice")]
    fn registering_a_kind_twice_panics() {
        let mut heap = heap();
        let ops = KindOps {
            trace: None,
            size: size_16,
            release: None,
        };
        heap.register_kind(ObjKind::Str, ops);
        heap.register_kind(ObjKind::Str, ops);
    }

    /// Allocates `rounds` rounds of unreachable objects of several size classes.
    #[inline(never)]
    fn churn(heap: &mut Heap, rounds: usize) {
        for _ in 0..rounds {
            for size in [16, 48, 200, 1000, 4000, 8000] {
                alloc(heap, size);
            }
        }
    }

    #[test]
    fn committed_memory_stays_bounded_by_live_data_and_the_nursery() {
        let budget = 1 << 20;
        let mut heap = heap_with_budget(budget);
        churn(&mut heap, 3000);
        let stats = heap.stats();
        assert!(
            stats.minor_collections >= 30,
            "the churn spans many nurseries"
        );
        // One arena per class in use, the nursery twice over (a cursor's arena of the
        // previous period plus the current one), and a little slack.
        let bound = (6 + 2 * budget / ARENA_SIZE + 2) * ARENA_SIZE;
        assert!(
            stats.peak_committed_bytes <= bound,
            "peak committed {} above the bound {bound}",
            stats.peak_committed_bytes
        );
    }
}
