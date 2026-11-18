# 0125 — C API per-object cost: results freed at return, fresh numbers, extension blocks off the binding map

## Context

capibench (`capi/tools/capibench.py`, instructions per operation, `--jit=off`, Linux x86-64)
on w38-linux against CPython: C object creation 3388 / 636, `o.method()` through a C
`tp_getattro` 3962 / 798, `PyObject_GetBuffer` + release 1928 / 102, `PyLong_FromLong` in a C
loop 1178 / 116, numpy `a[i]` 2729 / 889, `x * x` on `float64` 2850 / 705, `a.shape` 2152 / 584.

Most of the gap was bookkeeping around objects whose life CPython ends at once:

- a mirror bound for one call's result (the bound method `PyObject_GenericGetAttr` makes, a
  scalar or tuple C builds) stayed bound until the next collection: a `bindings` insert, a
  sweep visit, a queued release and a service pass per object;
- an immediate C made with `PyLong_FromLong` and released at once waited on the drain list
  until the outermost C call returned (300,000 blocks for one C loop);
- every extension instance's block was inserted into and removed from the `bindings` hash
  map although its companion already holds the block;
- the binding map's hash left a multiply's poorly mixed low bits as bucket index (16-byte
  aligned keys), the block cache held 512 blocks per class against a 2 MiB nursery's worth of
  releases, and the type bridge looked builtin types up in the map.

## Decision

1. **Results of C calls** (`mirror::steal_result`, used by the trampolines inside the call's
   `CallScope`): when the result's mirror was bound during this C call (it is on `young` past
   the mark the innermost scope recorded, in the same epoch: every weak sweep and every switch
   of the scope-owning thread advances it), C holds no counted reference after the hand-over,
   and the mirror only reflects its x2 value (not an extension block, `NATIVE`, an instance
   of a C subtype that adds fields, a type, module, memoryview or bytearray, `X2_REF` or
   immortal), it is unbound and freed when the result is converted. An unbound C-primary
   int, float or complex whose only reference is the handed-over one is not bound at all.
2. **Fresh numbers**: an immediate mirror made by `PyLong_From*` or `PyFloat_FromDouble` for
   its C caller is flagged `FRESH`; `mirror::value` clears the flag (x2 may keep the value
   from then on); `_Py_Dealloc` frees a `FRESH` mirror at count 0 instead of draining it.
3. **Extension blocks** bound to their companions are not in `bindings`: they are listed on
   `young` until their first weak sweep, then on `CapiState::natives`; `lookup` of a companion
   reads its block; every walk over all bound objects covers both lists.
4. **Lookups**: the hash folds its high half into the low bits; a 256-entry direct-mapped
   cache fronts `bindings` (kept exact by its two writers); builtin types map to their statics;
   the instance shape of a C type and the class whose `tp_new` a `__new__` builtin calls are
   cached in the type's record, guarded by the x2 type's version; the block cache is bounded
   by bytes (2 MiB) instead of 512 blocks per class; a buffer view's hold is recycled and points
   into its export's layout instead of copying it; `type.__call__`'s direct constructor calls a
   C `tp_new` body without the generic call path.

## Consequences

Deviation (contract §5.3, §15): C code that keeps an *uncounted* pointer to an object it
returned to Python — valid in CPython for as long as Python holds the object — or to a fresh
number it created and released, finds a freed block (under `--gc-verify` a poisoned one, so the
next C API call aborts naming its caller). ADR 0119's withdrawn variant freed objects at every
`steal`, including references C hands to exported functions while it still uses them
(`PyList_SetItem` then `use(v)`); this decision frees only results returned from a C function
to x2, and immediates nothing but their constructor's caller saw. getargs' borrowed keyword
values (`_decimal`'s `Context(Emin=-9)`) are mirrors `new_ref` made, never `FRESH`.

## Evidence

Tables `target/scratch/CapiSub3/capibench_w*.txt`; `capi/tests/t_handover.c` (numbers kept by a
list after their release, tuple items read back, bound methods made by a C `tp_getattro` and
kept or dropped) matches CPython in plain, `--gc-stress` and `--gc-verify`, with the rest of the
C suite, Cython and abi3 tests, corpus `t6/{interpreters,decimal_mod,zoneinfo_c,py315_ctypes}`
with `--jit off`, `--jit on` and `--gc-verify`, and the numpy gate.
