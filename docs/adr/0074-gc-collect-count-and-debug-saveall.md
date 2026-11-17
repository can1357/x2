# 0074 — `gc.collect()` counts cyclic garbage; `DEBUG_SAVEALL` keeps it in `gc.garbage`

## Context

CPython frees acyclic garbage by reference counting, so `gc.collect()` returns the number of
objects its cycle collector found unreachable: the members of garbage cycles and the
containers reachable only from them. A program without reference cycles gets 0. With
`gc.DEBUG_SAVEALL`, `delete_garbage` appends those objects to `gc.garbage` instead of
clearing them. By then `handle_weakrefs` has cleared their weak references and
`finalize_garbage` has run their `tp_finalize`. numpy's `assert_no_gc_cycles` relies on
both: it loops `gc.collect()` until it returns 0, sets `DEBUG_SAVEALL`, runs the code under
test, and reports what the next collection put in `gc.garbage`.

x2's tracing collector frees cyclic and acyclic garbage together, and returned the number
of freed objects, which is never 0. `gc.set_debug` rejected `DEBUG_SAVEALL`,
`DEBUG_COLLECTABLE`, `DEBUG_UNCOLLECTABLE` and `DEBUG_LEAK` with `NotImplementedError`.

## Decision

- **The count.** An explicit full collection (`Heap::collect_with_native_floor`) takes a
  census of the dead objects before the sweep (`crates/gc/src/heap/cycles.rs`). It computes
  the strongly connected components of their reference graph with an iterative Tarjan, then
  counts the Python objects that refer to something and lie on a cycle or are reachable
  from one. `gc.collect()` returns the census, summed over the fixpoint passes
  (`docs/contracts/gc.md`). The "stop" callback's `collected` reports the same number.
  `gc.get_stats()` keeps counting freed objects. Automatic collections take no census.
- **Borrowed edges.** A trace function reports with `Tracer::borrowed` the references CPython
  frees before counting: a generator's, coroutine's or async generator's frame object and
  frame slots (`vm::generator::GenCore::trace`). Its finalizer (`close()`) clears the frame
  before CPython's count, so no cycle through it counts; slot 0 is the object itself. A
  never-started coroutine is the exception: its finalizer only warns, so its slots stay
  strong. Borrowed references keep their referents alive like any other; only the census
  ignores them.
- **`DEBUG_SAVEALL`.** On an explicit full collection, the census runs right after the final
  marking, before the weak sweep. The counted objects are marked live together with what
  they refer to, and the heap roots them until the `gc` module appends them to `gc.garbage`
  (`Heap::set_save_cyclic_garbage`, `Heap::take_saved_garbage`). The return value still
  counts them. Automatic collections ignore the flag.
- **Deviation.** Saved objects keep their weak references, and their finalizers do not run;
  CPython clears and finalizes them before saving. Saving them before the weak sweep keeps
  every runtime and C API weak table (interned strings, the subclass table, C mirrors)
  consistent with objects that stay alive. Clearing weak references to objects that
  survive would leave C mirrors released under live objects.
- **The other flags.**
  - `DEBUG_STATS` prints CPython's two summary lines, as before.
  - `DEBUG_COLLECTABLE` prints CPython's `gc: collectable <type address>` line for each object
    `DEBUG_SAVEALL` saves; without `DEBUG_SAVEALL` it prints nothing (the objects are freed
    before Python code can name them).
  - `DEBUG_UNCOLLECTABLE` is accepted and never prints: there is no uncollectable garbage.
  - `DEBUG_LEAK` is the union of `DEBUG_COLLECTABLE`, `DEBUG_UNCOLLECTABLE` and
    `DEBUG_SAVEALL`.

## Evidence

- CPython 3.15.2: `gc.collect()` after a function built a two-list cycle returns 2. After a
  self-referencing instance with `DEBUG_SAVEALL` it returns 1, and `gc.garbage` holds the
  instance with its attributes intact. Three further `gc.collect()` calls on a cycle-free
  heap return `[0, 0, 0]`.
- These cases are asserted by
  `crates/builtins/tests/stdlib_gc.rs::dropped_classes_are_collected_and_collect_counts_cyclic_garbage`.
- numpy's `TestAssertNoGcCycles`, `test_ctypeslib::test_reference_cycles` and
  `test_io::test_load_refcount` use this path.
