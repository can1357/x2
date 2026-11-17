# 0110 — C types over x2's Python `tzinfo`: C-block instances, a static face, `fold` written from C

## Context

`TODO.md` §5 refused `_zoneinfo` (ADR 0087): its `ZoneInfo` is a `PyType_FromModuleAndSpec` type
whose base is the datetime C API's `TZInfoType`, which in x2 is the type object of the Python
class `_pydatetime.tzinfo` (x2's `_datetime` re-exports `_pydatetime`). Three gaps showed:

1. A C type whose best base is a Python class got that class's `Instance` layout, so its
   `PyZoneInfo_ZoneInfo` struct had no room, and `tp_alloc` went through `object.__new__`,
   which refuses a type with its own `tp_new` ("is not safe").
2. The mirror of a Python class carries `Py_TPFLAGS_HEAPTYPE`, so a *static* C type deriving
   from `tzinfo` failed `PyType_Ready` ("not dynamically allocated but its base type ... is"),
   and `tp_name` was `tzinfo` where CPython's static type says `datetime.tzinfo`.
3. `zoneinfo_fromutc` writes `((PyDateTime_DateTime *)tmp)->fold = 1` into the fresh result of
   `dt + utcoff`; in x2 that struct is a mirror filled once from the instance's slots, so the
   write never reached Python.

Also, CPython's capsule comes from `_datetime`: with `sys.modules['_datetime'] = None`,
`datetime` runs on `_pydatetime`, has no `datetime_CAPI`, and `import _zoneinfo` fails with
`AttributeError` so `zoneinfo` falls back to its Python class. x2 installed the capsule on any
`datetime`.

## Decision

- **C types over a Python class whose solid base is `object`** (a class adding at most a
  `__dict__`, as `tzinfo` with `__slots__ = ()`) lay out instances as `CObject` blocks of
  `tp_basicsize`, as over `object` (`types/ready.rs` `foreign_layout`); a C type adding no C
  fields keeps its base's layout, as before. Python subclasses of such a type append fields as
  for any C type.
- **`PyType_GenericAlloc` of an `Instance`-family type over `object` allocates the instance
  directly** (`instance::new`) instead of calling `object.__new__`: CPython's `tp_alloc` runs no
  `__new__` (`alloc.rs` `x2_instance`).
- **The types the datetime C API publishes have the face of CPython's static types**
  (`types::mirror::present_as_static`, called by `datetime::install` for `date`, `datetime`,
  `time`, `timedelta`, `tzinfo`, `timezone`): no `Py_TPFLAGS_HEAPTYPE` (kept across refills by
  the type record's `static_face`) and `tp_name` `datetime.<name>`. The x2 classes stay heap
  classes for Python (making them non-heap would make `tzinfo()` and its Python subclasses
  uninstantiable under x2's `tp_new == NULL` rule).
- **A C write to `fold` reaches Python at the object's next crossing**: datetime/time mirrors
  keep the `fold` they were filled with in a private byte; `mirror::value` of a bound
  `MirrorKind::DateTime` mirror compares and, on change, sets `_fold` and resets the cached
  `_hashcode` (`datetime::sync`). Only `fold` is synced: CPython's C code writes no other field
  of a datetime after creating it.
- **The capsule is installed only on a `datetime` that re-exports `_datetime`'s classes**
  (`datetime::accelerated`); otherwise `PyCapsule_Import` raises CPython's `AttributeError`.
- `gc.is_tracked` reports C heap types (`Py_TPFLAGS_HEAPTYPE` in `Type::c_flags`) as tracked.
- `_zoneinfo` is CPython's `Modules/_zoneinfo.c`, unmodified, built by `build_cext.rs`.

## Consequences

`zoneinfo.ZoneInfo` is the C type; CPython's `test_zoneinfo` passes as on the oracle (279 run,
30 skipped). A C write to a datetime field other than `fold`, or a write C code makes and reads
back itself without the object crossing to Python, is not seen by Python. The capsule types
report `__flags__` without `HEAPTYPE` only to C (`PyType_GetFlags`); Python's `__flags__` of the
`_pydatetime` classes keeps the heap bit.
