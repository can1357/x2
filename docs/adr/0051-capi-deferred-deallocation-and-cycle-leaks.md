# 0051 — C API: deferred deallocation of Python-visible C objects; cycles through C leak

## Context

A C extension instance that crossed into Python has an x2 companion (`ObjKind::CObject`,
`docs/contracts/capi.md` §9). Its block must live as long as either C references it or the
companion is reachable. The collector never runs C or Python code during a collection.

## Decision

- A block with count 0 that is still bound to a live companion is not deallocated at its last
  `Py_DECREF`. Every companion is registered for finalization; when the collector finds it
  unreachable, the finalizer queue (served at the next poll, `gc.collect()` and exit) calls the
  C API hook, which unbinds the block and runs `tp_dealloc` unless C took a reference again.
  A Python `__del__` of a Python subclass runs first; resurrection by `__del__` does not stop
  the C deallocation.
- Mirrors of x2 objects are released by a safe-point service after their objects die (the
  weak sweep queues them).
- C objects with count > 0 are roots, so reference cycles through C references are never
  collected (PLAN-2 E5). `tp_traverse`-based collection is Phase 15 work.

## Evidence

gc.md "Phase 7 design" (d) (finalizer queue order and safe points) and the weak-table rules;
dquickts defers natives to its companion the same way (`python/capi_mirror.c:1367-1421`).
