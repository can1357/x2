# 0051 — C API: deferred deallocation of Python-visible C objects; cycles through C objects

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
- ~~C objects with count > 0 are roots, so reference cycles through C references are never
  collected (PLAN-2 E5).~~ Superseded (Phase 15, below).
- Companions without a finalizer are not registered for finalization: the C API's binding
  sweep, which runs after finalizer resurrection, deallocates their blocks (only companions
  whose type has `__del__`/`tp_finalize` go through the finalizer queue).

## Update (Phase 15): cycles through C objects are collected

- At every major collection the C API runs CPython's trial deletion over the C objects: each
  counted object starts at its count, the references owned by tracked GC blocks
  (`tp_traverse`), by pins and by bound tuple mirrors are subtracted, and only objects still
  referenced from outside are roots. The rest live through edges the collector follows: a
  companion's trace reports the values its block's `tp_traverse` visits, and C-only tracked
  blocks reached so are marked and traversed in turn. The final phase re-traverses every live
  tracked block, since C stores have no write barrier.
- After finalizer resurrection, counted objects whose value died and C-only blocks never
  reached are cyclic garbage. The next safe-point service runs their `tp_finalize` (once; a
  pass that ran one retries at the next collection), then `tp_clear` and pin release, then
  drops its holds, so counts reach zero and `tp_dealloc` runs. `gc.collect()` counts them as
  CPython does: x2 companions and objects through the census (which follows the C edges),
  C-only blocks through `Rt::note_capi_cyclic`.
- Not collected: cycles through untracked or non-GC C objects (as in CPython). Cycles through
  mirror storage (pins, tuple items, slices, builtin methods, descriptors, datetimes, code,
  modules) are collected: trial deletion subtracts those references (Nov 18). `DEBUG_SAVEALL`
  saves C-only members too, with their companions. Contract: `docs/contracts/capi.md` §10.4;
  test `capi/tests/t_cycles.c`.

## Evidence

gc.md "Phase 7 design" (d) (finalizer queue order and safe points) and the weak-table rules;
dquickts defers natives to its companion the same way (`python/capi_mirror.c:1367-1421`).
