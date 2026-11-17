# 0058 — C API containers: unfilled list slots, frozenset filling, macro stores

## Context

The container API (area W11, `crates/capi/src/{tuple,list,dict,set,cell}.rs`) keeps every
list, dict, set and cell in its x2 object; the C struct after the header is CPython-sized
but private (`docs/contracts/capi.md` §4.3). Three CPython behaviours rely on C seeing the
real storage or the real reference count:

1. `PyList_New(n)` creates `n` NULL slots that C fills with `PyList_SET_ITEM`;
   `PyList_SetItem(list, i, NULL)` stores NULL. Python code that sees such a list crashes
   CPython or sees `<NULL>` through C.
2. `PySet_Add` may fill a frozenset while it is "uniquely referenced" (C just created it).
3. `PyList_SET_ITEM` and `PyCell_SET` overwrite the slot without releasing the old item: the
   list's or cell's reference to it silently passes to the caller.

## Decision

1. An unfilled list slot holds `None` in the x2 list (the list's items are x2 values and
   have no NULL). `PyList_GET_ITEM` and `PyList_GetItem` of such a slot return `None`, not
   NULL; Python code sees `None`.
2. `PySet_Add` accepts a frozenset whose C reference count is 1, as CPython's
   `_PyObject_IsUniquelyReferenced`; x2 cannot see references Python code holds
   (ADR 0050), so a frozenset Python code also holds is accepted when C holds exactly one
   reference. `PyFrozenSet_New` always returns a new object (even for a frozenset argument),
   so the documented fill pattern works.
3. The reference the list or cell held to the old item is the pin a borrowed read made
   (`PyList_GET_ITEM`, `PyCell_GET`, §5.1). `PyList_SET_ITEM`/`PyCell_SET` hand that pin's
   reference to the caller; when C never borrowed the old item there is no C reference to
   hand over, which matches every correct CPython caller (they can only release what they
   borrowed).

## Consequences

- Correct extensions behave as on CPython; only misuse (reading an unfilled slot, adding to a
  shared frozenset) differs. The harness test `capi/tests/w11_containers.c` leaves those
  cases out.
- Borrowed container results live as long as their container (pins, ADR 0050), longer than
  on CPython.
