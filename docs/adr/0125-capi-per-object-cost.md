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
   from then on); `_Py_Dealloc` ends a `FRESH` mirror at count 0 instead of draining it. An
   immediate mirror that ends (drained or fresh) is kept in a 64-entry cache by value and
   handed out again at the next crossing of the same value (CPython keeps its constants'
   objects; x2's are immediates); with poisoning on it is freed as before.
3. **Extension blocks** bound to their companions are not in `bindings`: they are listed on
   `young` until their first weak sweep, then on `CapiState::natives`; `lookup` of a companion
   reads its block; every walk over all bound objects covers both lists.
4. **Lookups**: the hash folds its high half into the low bits; a 256-entry direct-mapped
   cache fronts `bindings` (kept exact by its two writers); builtin types map to their statics;
   the instance shape of a C type and the class whose `tp_new` a `__new__` builtin calls are
   cached in the type's record, guarded by the x2 type's version; the block cache is bounded
   by bytes (2 MiB) instead of 512 blocks per class; a buffer view's hold is recycled and points
   into its export's layout instead of copying it; `type.__call__`'s direct constructor calls a
   C `tp_new` body without the generic call path, and `object.__new__` of an extension type
   called without arguments goes straight to `tp_alloc` (what `object_new` does then).

5. **C calls from traces** (`docs/design/jit-c-calls.md`): a traced call of a C API
   definition with at most three arguments runs its shared body through the helper
   `TRACE_FOREIGN` instead of stepping the interpreter (`CALLG`); the helper never declines
   once it called the body (an error is a raise exit) and has every effect (C code may run
   Python and write anything). A first version reused `TRACE_NATIVE` with dict-only store
   effects, which let a trace keep a list item or attribute across a C call that changed it;
   `capi/tests/t_trace_foreign.c` catches that. Both helpers decline while a profile or
   trace function or monitoring tool is active, and a `TRACE_FOREIGN` call is followed by an
   exit after it when its C code turned one on (helper `TRACING_OFF`), so `c_call`/`c_return`
   and Python events match CPython's from the call on.
6. **Direct C call sites** (Nov 18, CapiSub4): a traced call of a C method definition
   (`call_c_method` body) without keywords whose arity fits its convention records as
   `TRACE_CDIRECT(site, callee, args…)`: the C API makes a site (`objects::descr::ForeignDirect`,
   `cfunction::DirectSite`) from the callee alone — definition, convention, how `self` is found
   — interned and never freed, so a trace may embed its address; the trace guards the callee's
   identity and, for a method descriptor, its receiver's type version (the receiver check is
   then the recorder's). A module function's `self` is the module's mirror pinned in the site
   (a module's mirror is never freed early and the guarded callee holds the module; a module
   whose class changed takes the generic handle). Effects stay every effect; the decline while
   a tool is active and the `TRACING_OFF` exit after the call stay.
7. **Buffers of `bytes` and `bytearray`** (Nov 18): `PyObject_GetBuffer` fills the view
   directly (`PyBuffer_FillInfo`) and counts a `bytearray`'s export in the array's own counter
   (contract §4.8), without a `HeldExport`/hold.
8. **Pickler memo** (`_pickle`): the memo's objects are kept in insertion order and written
   under a card barrier, so a collection during a long dump traces the objects stored since
   the last one instead of the whole memo (numpy's `test_large_zip` pickles 800,000 arrays).
9. **Nested C tuples handed over** (`tuple::bind_unshared`): a C-primary exact tuple returned
   with its only reference copies the items only it holds (nested tuples, numbers) instead of
   binding them, so they go with its block; a bound nested tuple kept its items counted, hence
   rooted, until the next minor collection, which promoted them (numpy's `__reduce__` results:
   majors 30 → 7 in a 100,000-call loop).
10. **Spare immediate mirrors**: up to 32 unreferenced int and float mirrors per kind are
    reused for any value (contract §4.5); `PyLong_FromLong` in a C loop no longer allocates.
11. **Call-scope exit**: the outermost `CallScope` calls the service only when it has work
    (`gc_hooks::service_due`).
12. **`METH_VARARGS` argument tuples** (Nov 18, CapiSub5): the tuple is made in C from the
    arguments' C objects (`tuple::from_values`, CPython's `_PyTuple_FromArray`) instead of an
    x2 tuple and its bound mirror. *Lifetime:* count 1 while the call runs (C may test
    `Py_REFCNT(args) == 1` as on CPython); the trampoline releases its reference after the
    call, which frees the tuple and its item references when C kept none; a tuple C kept
    (stored, returned, appended) is an ordinary C-primary tuple, bound at its first crossing
    into Python, so its identity is stable from then on. `PyTuple_GET_ITEM` pointers into it
    stay valid while C holds the tuple (they are its owned item references).
13. **Bound methods `PyObject_GenericGetAttr` makes** (CapiSub5): for a `method_descriptor`
    of a C definition found on the type of an extension instance that has no instance dict,
    `PyObject_GenericGetAttr` makes CPython's `method_get` result in C
    (`cfunction::bound_method`): a C-primary `PyCMethodObject` (`m_ml`, `m_self` = the
    instance, counted, `mm_class` for `METH_METHOD`) followed by x2's `descriptor` word, a
    counted reference to the descriptor's mirror; no x2 object. *Lifetime:* C may hold it,
    call it (`PyObject_Call`, vectorcall: it binds first), read its fields and keep it for any
    time; its kind `bind` makes the x2 bound method (`descr::native_get` of the descriptor on
    `m_self`) the first time it crosses into Python, after which it is an ordinary bound
    mirror; a result handed straight back to x2 with its only reference (a C `tp_getattro`
    returning it) is converted and freed at once (`mirror::unshared_copy`). The block holds
    the instance and the descriptor until it is freed, so neither dies under C. Instances
    with an instance dict, x2 objects, other descriptors and `_PyObject_GenericGetAttrWithDict`
    keep the generic path. A subclass's or a late `__getattribute__` never reaches
    `PyObject_GenericGetAttr` unless it calls `object.__getattribute__`/`super()`, which takes
    the same path.
14. **Small handed-over tuples** (CapiSub5): the copy of a C-primary tuple handed to x2
    (`tuple::plain_items`) keeps up to eight values on the stack (rooted) instead of a heap
    vector (numpy's shapes).
15. **`PyObject_CallMethod` names** (CapiSub5): the method name is interned, as
    `PyObject_GetAttrString` does. A fresh name per call was stored as the key of the global
    method cache (`mro::lookup_cached`), whose young names are roots of the next minor
    collection, so every call promoted its name string (numpy's `str(dtype)` and
    `dtype.__reduce__` loops: the "1–2 objects per call kept past a collection").
16. **`tp_alloc` of class statements** (CapiSub5): the C mirror of a Python class allocates
    with `PyType_GenericAlloc` whatever its C base's `tp_alloc` is, as CPython's `type_new`
    sets it; an extension's own `tp_alloc` runs only for its own type and C subtypes.
17. **Buffers of `memoryview`** (CapiSub5): `PyObject_GetBuffer` of an exact memoryview for
    `PyBUF_SIMPLE`/`PyBUF_WRITABLE` (at most one-dimensional, C-contiguous) fills the view from
    the memoryview's own export and counts the acquisition in the memoryview's
    `ExportCounter` (`objects::buffer::memoryview_exports`), as CPython's `memory_getbuf`
    counts `exports`, instead of cloning the export into a `HeldExport`/hold. *Lifetime:* `buf`
    stays valid while the count is raised: the memoryview refuses `release()` (and the `with`
    exit) with CPython's `BufferError`, its own export keeps the exporter under it pinned, and
    `view->obj`'s counted reference keeps the memoryview alive (a root) through collections;
    `PyBuffer_Release` lowers the count.
18. **Buffers of `array.array`**: `PyObject_GetBuffer` uses an optional `BufferProcs` hook
    for exact static native providers of writable, one-dimensional contiguous buffers. Like
    CPython it points the requested shape at the array's element count, the stride at the
    view's `itemsize`, and the format at a static string. The view's counted reference roots
    the array and the tagged pointer in `internal` identifies the one counter to lower on
    release. No hold or lease allocation is needed. The ordinary provider, used by memoryview
    and by native subclasses without an override, uses one shared lease on the same counter
    and stores the shape, stride and static format without allocating them.
19. **Forward operators, method calls and allocation**: unary, binary and rich comparison
    wrappers dispatch directly to their C signature from the resolved slot, with counted
    argument references and result conversion inside the thread's `CallScope`. Binary operand
    selection and the receiver check still honour Python overrides, reflected priority and
    `NotImplemented`. `LOAD_METHOD` can use the unbound method descriptor when the resolved
    `__getattribute__` wraps exactly `PyObject_GenericGetAttr` and the instance doesn't shadow
    it; an extension's own attribute hook still runs. `METH_O` needs no argument vector and a
    C-to-C `PyObject_Call` of a bound varargs builtin passes the caller's tuple and keyword
    dict directly. For `tp_new`, `tp_init` and `tp_call`, newly packed argument tuples start
    C-primary like §12. `PyType_GenericNew` goes directly to the installed `tp_alloc`;
    generic allocation with the stock OBJ allocator writes the final head in one pass, while
    custom allocators and debug hooks retain the raw-block path. A native result creates its
    companion without checking whether the native block can be discarded as a temporary.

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

The Nov 18 batch (§12–§17) on the box build `target/opt-s/P/x2`: numpy's gate 137/137
modules, 50,673 tests, no failure in interpreter, JIT and default modes;
`lib/tests/test_io.py` 11.9 s on CPython against 24.9–26.7 s on x2 in the same run.
