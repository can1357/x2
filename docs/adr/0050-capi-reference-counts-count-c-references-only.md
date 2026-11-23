# 0050 — C API reference counts count C references only

## Context

PLAN-2 E4/E5 give every x2 value a C-side mirror (`docs/contracts/capi.md` §4). CPython's
`ob_refcnt` counts every reference; x2's heap is traced, so references held by x2 objects,
frames and the value stack are not counted anywhere. numpy and Cython read the count
(`Py_REFCNT`, `PyUnstable_Object_IsUniquelyReferenced` in `ndarray.resize`, temporary elision
through `PyUnstable_Object_IsUniqueReferencedTemporary`).

## Decision

- `ob_refcnt` counts C references only: references held by C code, by other C objects (`ob_item`
  of tuple mirrors, kind fields, `ob_type` of instances) and by pins (borrowed results an owner
  handed out, `capi.md` §5.1). `Py_REFCNT` is that count.
- `PyUnstable_Object_IsUniquelyReferenced` is true only for count 1 *and* no x2 identity (never
  for an object bound to an x2 value); `PyUnstable_Object_IsUniqueReferencedTemporary` is
  always 0; `PyUnstable_Object_EnableDeferredRefcount` returns 0.
- A pinned borrowed result stays alive while its owner lives, which can be later than CPython
  frees it (when the slot is overwritten); `Hash`-keyed pins keep at most 8 entries per hash.

## Evidence

dquickts adds JS refcounts to `Py_REFCNT` (`python/capi_mirror.c:1535-1557`); a tracing heap
has no such counts. PyPy's numpy refuses `resize(refcheck=True)` for the same reason. numpy
tests that need exact counts skip when `sys.getrefcount` is absent. x2's `sys.getrefcount`
reports an estimate based on the C count but excludes synthetic borrow pins and the binding's
own hand-over reference; it does not count Python references (ADR 0047). `Py_REFCNT` and
the collector still count borrow pins.
