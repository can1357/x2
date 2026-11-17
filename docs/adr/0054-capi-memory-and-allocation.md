# 0054 — C API memory and object allocation: head blocks, process-wide allocators, finalizer flags

## Context

C extensions allocate objects through `PyObject_Malloc` + `PyObject_Init`, `_PyObject_New`,
`_PyObject_GC_New` and `tp_alloc = PyType_GenericAlloc`, raw memory through `PyMem_*`, and
report large buffers with `PyTraceMalloc_Track` (numpy's array data). In x2 every C object
needs a 32-byte head before it (`docs/contracts/capi.md` §4.1), C memory must pace the tracing
collector, and finalizers of extension objects may already have run before `tp_dealloc`
(contract §10, ADR 0051).

## Decision

- **Head blocks.** The OBJ domain's default allocator hands out head blocks tagged RAW (heads
  are part of the allocation; counted with `Heap::note_external_alloc`). `PyObject_Init` turns
  one into a C-primary object whose mirror kind follows the type's best builtin base (`Native`
  over `object`, `Float`/`Complex`/`Tuple` for C subtypes of those builtins, `Type` for
  metatypes) and sets `NATIVE` when `tp_basicsize` exceeds the builtin base's. `PyObject_Init`
  on memory without a head (a C struct or stack object) makes it a statically allocated
  immortal object. `PyObject_Realloc` of a bound object rebinds it (and its companion) at the
  new address. `PyType_GenericAlloc` for C subtypes of the other builtin families (list, dict,
  str, bytes, exceptions, Instance-family classes) creates the x2 object with the builtin
  base's `__new__` and returns its mirror (bytes get `nitems` zero bytes C fills in place).
- **Process-wide allocator tables.** The three `PyMemAllocatorEx` tables, the arena allocator
  and the `PyTraceMalloc_Track` block table are process statics (CPython keeps them in
  `_PyRuntime`), not `CapiState` fields: the RAW domain is used before the C API binds and from
  any thread.
- **Debug hooks.** `PyMem_SetupDebugHooks` (and `PYTHONMALLOC=debug`/`*_debug`, read when the C
  API binds) installs CPython's RAW and MEM hooks exactly (size/API-id prefix, pads, clean and
  dead bytes, the same fatal errors). The OBJ hook checks the interpreter thread and fills new
  blocks with `0xCD` but adds no prefix, because an OBJ block must keep its head at `op - 32`.
- **tracemalloc.** `PyTraceMalloc_Track`/`Untrack` trace the block in its domain with the
  current traceback and return 0 while `tracemalloc` traces (ADR 0024), `-2` otherwise; either
  way they add and remove the reported bytes from the heap's external bytes, so large numpy
  buffers trigger collections.
- **Finalized flag.** x2's finalizer queue runs `tp_finalize` through its `__del__` wrapper when
  a companion dies (CPython's collector calls `tp_finalize` there), before `tp_dealloc`. The
  wrapper sets `FINALIZED` (`alloc::finalize_once`), and the runtime also sets it after a Python
  subclass's `__del__`, as CPython's `slot_tp_finalize` path does, so the deallocator's
  `PyObject_CallFinalizerFromDealloc` does not repeat the finalizer. For GC types the flag lasts
  for the object's life, as CPython's (an explicit second `obj.__del__()` is therefore a no-op).
  For other types CPython keeps no flag and runs the finalizer at every death, so there the flag
  covers one death only: the deallocator consumes it and the runtime clears it when the
  finalizer resurrected the object; `PyObject_CallFinalizer` ignores it.
- **Collector entry points.** `PyGC_Collect` runs a full collection and the collector queues
  with the pending exception saved; `gc.callbacks` are notified through the gc module's
  automatic-collection path, not synchronously. `PyUnstable_GC_VisitObjects` visits what
  `gc.get_objects()` lists (x2 objects, extension instances with companions); C-primary blocks
  that never crossed into Python are not visited.

## Evidence

CPython 3.15.2 `Objects/obmalloc.c`, `Objects/object.c`, `Objects/typeobject.c`
(`_PyType_AllocNoTrack`), `Python/gc.c`; dquickts solved the same problems
(`python/capi_mirror.c:2276-3200`, `capi_type.c:4830-4955`). `capi/tests/w2_alloc.c` is
validated against the oracle.
