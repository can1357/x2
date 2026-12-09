# 0053 — `PyTupleObject` keeps CPython's layout

## Context

The C API design makes the concrete object layouts opaque, `PyTupleObject` among them. C code takes
`&PyTuple_GET_ITEM(t, 0)` and `_PyTuple_ITEMS(t)` as arrays, and `METH_VARARGS` argument tuples
are read item by item in every extension.

## Decision

The patched headers keep `PyTupleObject` with `ob_size` and `ob_item[]`; `PyTuple_GET_ITEM`
stays an inline read. A tuple mirror materializes `ob_item` with owned references to the item
mirrors when it is created (x2 tuples are immutable, so it never goes stale);
`PyTuple_SET_ITEM` becomes the call `_PyX2_TupleSetItem`, which also updates the x2 tuple of
an already bound tuple.

## Evidence

dquickts keeps the same layout (`capi/include/PATCHES`, `cpython/tupleobject.h`) and builds
numpy, Pillow and matplotlib unchanged; Tools' headers (ADR 0055) implement it.
