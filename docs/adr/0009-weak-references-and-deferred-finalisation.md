# 0009 — Weak references on a tracing collector

## Context

x2 has a tracing collector with no reference counting and defers finalizers to a later
finalizer queue. CPython clears weak references and runs their callbacks the moment the referent's
count reaches zero, and many observable behaviours follow from reference counting:
`__del__` runs at `del`, a dropped `memoryview` releases its export at once, unclosed files warn
immediately.

## Decision

Weak references are their own object family, `ObjKind::WeakRef` (`objects::weakref`), behind
`weakref.ref`, `proxy`, `CallableProxyType` and `ref` subclasses. The referent sits in an
untraced word. `Rt` keeps a weak table keyed by referent address (objects never move) in
CPython's order. Each collection's weak sweep, after marking and before freeing, drops
unreachable references, writes `None` into references to dead referents, moves their callbacks
into a queue (no allocation: the queue slot is reserved at registration) and raises
`Thread::POLL_WEAKREF`. The vm's poll service, or `gc.collect()`, runs the queued callbacks
with the reference as argument. The `_weakref` module installs the callback runner, which
reports errors as unraisable.

## Evidence

The weak table needs no roots and the sweep never allocates (`objects/src/weakref.rs`). Callbacks receive the
reference, never the referent, so nothing is resurrected.

## Consequences

- Observable differences, all due to the absence of reference counting:
  - A weak reference stays alive until the next collection after its referent becomes
    unreachable, and its callback runs at the next poll after that.
  - A dropped `memoryview` keeps its exporter pinned until `release()` or the collection that
    finds the view unreachable: the native lease (the `bytearray` resize lock) is dropped when
    the view is swept, and a Python exporter's `__release_buffer__` runs at the next poll after
    that collection (memoryviews over Python exporters register for finalization at
    export, `objects::finalize`). This is as close to CPython's immediate release as a tracing
    collector gets; it is no longer unbounded. An explicit `release()` of an export with a
    shared lease still triggers a collection.
  - `__del__`, `ResourceWarning` and `__release_buffer__` run at the first poll after the
    collection that finds the object unreachable (finalizer queue), not at `del`.
- With the finalizer queue, weak references are cleared with the liveness before finalizers resurrect anything
  (CPython's `handle_weakrefs` order), including references to objects whose `__del__` is
  about to run; a dropped, dead reference object also has its target cleared, because a
  finalizer may resurrect it. The weak sweep runs after minor collections too.
- Corpus tests that depend on prompt reclamation are not admitted (refcount-visible behaviour is a non-goal).
- Speed: weak tables cost one hash probe per reference creation and nothing per
  allocation; sweep cost is proportional to weakly referenced objects.
- JIT: compiled code must treat a weak target read as a field load that a collection can change,
  so no reuse across a safe point.

## Alternatives rejected

- Reference counting alongside tracing: doubles the store cost of every value move and
  contradicts the value rules of `docs/contracts/value.md`.
- Running callbacks inside the collection: Python code would run while the heap is
  inconsistent.
- Weak references as ordinary instances with a traced field and post-hoc clearing: the
  referent would be kept alive by its own weak reference.
