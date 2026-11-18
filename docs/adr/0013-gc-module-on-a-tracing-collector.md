# 0013 — The `gc` module on a generational tracing collector

> **Superseded in part by [ADR 0074](0074-gc-collect-count-and-debug-saveall.md):** `DEBUG_SAVEALL` and the counts `gc.collect()` returns follow ADR 0074.

## Context

Python's `gc` module assumes CPython's generational cycle collector layered over reference
counting: three statistics entries, per-generation thresholds and counts, uncollectable
garbage, and debug flags that print per-object diagnostics. Since Phase 7, x2's non-moving
tracing heap has a young generation, an old generation, incremental major marking, and a
deferred finalizer queue. It reclaims unreachable cycles without Python running inside the
collector.

## Decision

The native `gc` module maps the interface onto the heap:
- `enable`/`disable`/`isenabled` really gate automatic collection.
- `collect(0)` requests a young collection; `collect()` and `collect(1|2)` request a full
  major collection. A young request finishes an already-active major cycle instead.
  The return value counts objects actually freed.
- `get_threshold`/`set_threshold`: importing `gc` reports the Python defaults without
  changing heap pacing. An explicit first threshold below the default can tighten the
  nursery's pacing or turn it off; the default and higher values use the byte nursery
  alone. See [Collection triggers](../contracts/gc.md#collection-triggers).
  Threshold one tunes major growth: five percentage points per unit, so its default
  value of 10 preserves the heap's 50% old-space growth policy. Higher values collect the
  old generation less frequently. Threshold two is retained for interface compatibility;
  there is no third physical generation.
- `get_count` returns nursery allocations since the last completed collection, young
  collections since the last major, and a reserved zero. These are real heap counters,
  not reference-counted allocation-minus-deallocation counts.
- `get_stats` keeps CPython's three dictionaries with `collections`, `collected`, and
  `uncollectable` keys. Entry zero reports minor collections and their reclaimed objects;
  entry one is empty; entry two reports major collections and their reclaimed objects.
  Promotions are counted by the heap's `promoted_objects` counter and reflected in object
  ages, not exposed as a non-CPython statistics key.
- `get_objects(0|2)` filters young/old objects using their actual age; generation one is
  empty. Frozen objects are omitted. A surviving young object is promoted after one
  collection.
- `is_finalized` reads the collector's once-only `FINALIZED` flag, including after
  resurrection.
- `freeze`/`unfreeze`/`get_freeze_count` make objects permanent roots (`Heap::freeze`,
  `Heap::is_frozen`).
- `gc.callbacks` run immediately around an explicit collection. Before it returns, the
  interpreter services collector queues: weak-reference callbacks first, then finalizers.
  Weak references are cleared before finalizer resurrection and stay cleared afterwards.
  Errors are unraisable, and each registered object is finalized at most once.
  Automatic callbacks are a deliberate timing/coalescing deviation: both `"start"` and
  `"stop"` run after collection, at the next safe point, never while the collector is
  marking or sweeping. Each delivery emits at most two completion batches: one pair with
  generation zero for all completed minors since the previous snapshot, then one pair
  with generation two for all completed majors. A batch's `"start"` reports zero
  collected objects; its `"stop"` reports the sum reclaimed by that generation alone.
  An incremental major contributes only when its final remark/sweep completes; individual
  marking slices never emit pairs. There is no notification for an empty generation batch,
  nor a fixed relation between allocations, marking slices, completed cycles and deliveries
  (`docs/contracts/vm.md` §5.4).
- `DEBUG_STATS` is supported. Per-object debug flags and `DEBUG_SAVEALL` raise, because there
  is never uncollectable garbage.
- `get_referrers`/`get_referents` walk the heap.

## Evidence

The collector never leaves uncollectable cycles, so it does not append to `gc.garbage`.
Finalizable objects are retained for finalization and may be reclaimed on a later
collection if they were not resurrected. Weak callbacks run before finalizers, matching
CPython's cyclic-GC ordering; finalization is not prompt reference-counted destruction.

Under `--gc-stress`, every allocation runs a minor collection or an incremental marking
slice, and every eighth minor starts a major cycle. Focused native-module tests use this
mode and heap verification; stdlib-import tests use normal collection to avoid spending
their budget repeatedly scanning import-time live objects.

## Consequences

- Young and old generation knobs control real collection policy, but the middle generation
  and reference-counted accounting are not emulated.
- Minor collections do not reclaim unreachable old objects. A full collection is required
  to make their weak-reference clearing observable.
- Explicit collection needs neither native-stack scrubbing nor repeated collections:
  dead interpreter registers are excluded by live stack tops. A Python-requested full
  collection also starts conservative native scanning at the active interpreter driver's
  stack floor, excluding stale copies in the intervening native call frames. Consequently,
  `gc.collect` explicitly registers its arguments, keywords, module receiver, state and
  callback-info dictionaries as roots before any helper can allocate. No needed heap value
  may live only in its Rust locals or helpers when that bounded collection runs.
  Conservative roots in older native callers can still defer reclamation.
- Speed: minor work scales with roots, young survivors, and remembered owners; incremental
  major slices bound old-space marking pauses. The allocation fast path stays unchanged.
- JIT: callbacks run only at safe points, so compiled code needs nothing beyond its poll
  checks.

## Alternatives rejected

- Emulating three generations with counters: numbers with no relation to the heap.
- Running callbacks inside the collection: Python while the heap is inconsistent.
- Accepting the debug flags as no-ops: silently missing diagnostics.
