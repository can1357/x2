# C API design study: CPython 3.15 C API for x2 (numpy first)

Status: design study for PLAN-2 Phases 11–12 (E2–E6, T1). Marks: **[F]** fact read from a cited
source, **[M]** measured here, **[I]** inference / proposal. "dq" = `/work/dquickts`, "x2" =
`/work/x2`. Line ranges are `file:a-b`.

Artifacts: `target/design/scratch/numpy-imports.txt` (raw inventory, grouped),
`scratch/all-pairs.txt` (symbol × module), `scratch/classify.py` (the grouping script),
`scratch/dq-header-decls.txt` (1,399 `PyAPI_FUNC/DATA` names declared by dq's headers).

---

## 0. Summary

- **Recommended object model: (A) mirrors**, as PLAN-2 E4/E5 already fix, with x2-specific
  choices: a 32-byte mirror head *before* every C-visible `PyObject` (Value, pins, kind, flags,
  tag), a weak address-keyed mirror table swept by `Rt::sweep_weak`, C-held references
  (`ob_refcnt > 0`) reported from `Rt::report_roots`, deferred (safe-point) release of mirrors
  and `tp_dealloc` of extension instances, extension instances as malloc'd C blocks with a new
  `ObjKind::CObject` companion. Main reason: x2's 16-byte `GcHeader` puts `ty` where CPython
  expects `ob_refcnt`, so a direct model (B) forces every refcount/type macro to be a call *and*
  a refcount side table, still needs mirrors for immediates, types and statically allocated C
  instances (numpy's builtin descriptors and `np.True_`), and cannot load classic `abi3`.
- **numpy surface [M]:** the numpy 2.5.5 cp315 macOS-arm64 wheel's 19 extension modules import
  **405 distinct `Py*`/`_Py*` symbols** (26 private `_Py*`, ~64 data); 329 are used by the
  hand-written C modules, 76 only by the Cython-generated `random/*` modules (built in
  Cython's CPython mode; under `CYTHON_LIMITED_API` that set changes). `_multiarray_umath`
  alone imports 320.
- **Variadics [F]:** `c_variadic` is **stable** in the pinned toolchain (`VaList` is
  `#[stable(feature = "c_variadic", since = "1.99.0")]`, rustc 1.102.0-nightly 2026-11-07),
  with a `char *` `va_list` on aarch64-apple and the SysV struct on x86-64 Linux. Variadic C API
  functions can be defined in Rust; no C shim is needed.
- **Symbol export [I]:** the release profile is `lto = "fat"`, `codegen-units = 1`
  (`Cargo.toml`). Fat LTO internalizes everything an executable does not export, so
  `#[no_mangle]` functions in `crates/capi` are dropped or localized unless rustc is told to
  export them. Proposal: generated `capi/exports.txt` + `-Zexport-executable-symbols` + a
  generated `#[used]` keep-table, verified by `nm -gU x2 | grep -c ' _Py'` in the gate.
  Fallback: the runtime as a `cdylib` (`libx2`) behind a thin launcher.
- **Gaps:** `Py_REFCNT`/`IsUniquelyReferenced` cannot see x2 heap references (numpy
  `resize(refcheck=True)`, temporary elision); C cycles leak (E5); `tp_dealloc` of
  Python-visible objects runs at safe points; datetime needs CPython's `_datetimemodule.c`
  built against the new headers.

---

## 1. dquickts as built (facts)

### 1.1 Shape and sizes [F]

C API implementation (`python/capi_*.c`, `capi.h`), 48,196 lines total, `#include`d into the
single `quickjs.c` translation unit (`python/capi.h:6-24`):

| File | Lines | Unit / role |
|---|---|---|
| `capi.h` | 662 | internal contract: mirror head, kinds, pins, state, hooks |
| `capi_mirror.c` | 3,334 | A: heads, maps, pins, crossings, refcount transitions, GC hooks, PyMem/PyObject_Malloc |
| `capi_object.c` | 1,920 | A: attribute/call/compare protocol |
| `capi_type.c` (+`capi_type_slots.h` 1,075, generated) | 7,234 | B: PyType_Ready, FromSpec, slot bridges both ways, descriptors, structseq |
| `capi_module.c` | 1,099 | B: PyModule_*, inittab bridge, multi/single-phase exec |
| `capi_number.c` / `capi_abstract.c` | 2,722 / 1,343 | C: numbers, small ints, PyNumber/PySequence/PyMapping |
| `capi_unicode.c` / `capi_bytes.c` | 3,626 / 2,165 | D: str (CPython layout, materialized), bytes, buffers |
| `capi_tuple.c` / `capi_dict.c` / `capi_errors.c` | 1,495 / 1,656 / 2,341 | E1: containers, error indicator, PyExc_* |
| `capi_getargs.c` | 3,697 | E2: getargs.c/modsupport.c ports (C variadics) |
| `capi_runtime.c` | 7,888 | E2: thread states/GIL, code/frame, pytime, OS utils |
| `capi_stable.c` | 2,106 | rest of the stable ABI (Tier B) |
| `capi_dynload.c` | 592 | dlopen, suffix policy, PyModExport/PyInit |
| `capi_tracemalloc.c`, `capi_snapshot.c`, `capi_testinternal.c` | 1,081 / 1,764 / 396 | tracemalloc, heap snapshots, tests |

Headers: CPython 3.15.2 `Include/` vendored in `capi/include` (81 top-level files, 63 in
`cpython/`) with a 785-line `PATCHES`; `capi/compat` (69 files: `pycore_*` shims for
vendored CPython modules + `qp_internals.c`, 223 lines); `capi/modules` (CPython `Modules/*.c`
listed in `capi/Setup.qp`, 67 module lines, patched by a 582-line `PATCHES`). `qpy` exports
**1,666** `Py*`/`_Py*` symbols [M: `nm -gU qpy`].

### 1.2 Mirror model

**Head [F]** (`capi.h:117-158`): every dynamically allocated `PyObject` (mirror, extension
instance, even a raw `PyObject_Malloc` block) is preceded in the same allocation by
`QPCapiHead { JSGCObjectHeader gc; list_head live_link; JSValue v; QPCapiPins *pins;
u16 kind; u16 flags; u32 tag }` — `tag` last so it is at `op-4` (`OBJECT`/`RAW`/`FREED`),
`flags` at `op-6` (static-asserted, read by patched inline header code). Statically allocated
objects (builtin type objects, singletons, extension static types) have no head and carry
`_Py_STATICALLY_ALLOCATED_FLAG` in `ob_flags` (`capi.h:159-161`).

**Kinds [F]** (`capi.h:174-211`): RAW, NATIVE, OBJECT (plain header), TYPE (full
`PyHeapTypeObject`), MODULE, CFUNCTION, METHOD, FUNCTION, DESCR, LONG (CPython digits), FLOAT,
COMPLEX, STR (CPython `PyUnicodeObject` layout with a copy of the characters), BYTES (pointer to
the JS ArrayBuffer), BYTEARRAY (live size), MEMORYVIEW, TUPLE (`ob_item` materialized, nested
tuples eagerly), LIST (live size + item pins), DICT, SET, SLICE, EXCEPTION/CELL/WEAKREF (size
only), CODE. Per-kind ops `size/init/to_js/refresh/traverse/clear/gc_clear`
(`capi.h:213-240`). Builtin kinds may also carry `NATIVE` when a C type extends the builtin
(`defaultdict` = DICT+NATIVE).

**Creation and caching [F]** (`capi_mirror.c:985-1070`): `qp_capi_new_ref(v)` returns static
mirrors for None/bools/NotImplemented/Ellipsis and small ints, the static type object for a
type, the native block for a `PY_NATIVE` companion, the cached mirror (obj_map for objects,
str_map for strings) otherwise; **ints and floats get a fresh unregistered mirror per crossing**
("no identity", `:1066-1069`; README "Known deviations": `x is y` may be false).

**Lifetime / borrowed references [F]**: flags `LIVE` (refcnt > 0, GC node, owns a JS ref),
`PERSIST`, `NATIVE`, `TRACKED`, `FINALIZED`, `ORPHAN`, `INTERNED`, `DEALLOC` (`capi.h:163-174`).
Invariant: every `PyObject*` C can observe has `ob_refcnt >= 1`, owned by the observer or by a
**pin** of a live owner, so inline `Py_INCREF` never does 0→1 except on *weak* mirrors
(`capi.h:41-48`). Pins: an owner mirror keeps one counted reference per handed-out borrowed
object keyed by index / role / hash, replaced when the slot is read again with another value,
dropped with the owner (`capi.h:242-262`, `capi_mirror.c:1111-1156`). `_Py_Dealloc` at 0
(`capi_mirror.c:1367-1421`): static → nothing; bound native → stays with its companion
(WEAK+PERSIST, drops its JS ref); bound mirror whose JS object is still referenced elsewhere →
kept WEAK ("C keeps using the pointer it stored and released: `PyDict_SetItem(d,k,v);
Py_DECREF(v); use v`"); otherwise freed. A bare `Py_INCREF` on a weak mirror "revives" it;
the revival is noticed at the next GC sync or when the JS object loses its last reference
(`capi_mirror.c:1713-1734`, `1776-1787`).

**`Py_REFCNT` [F]** (`capi_mirror.c:1535-1557`, `PATCHES` refcount.h): inline header calls
`_PyQp_RefcntBound` when `_Py_QP_BOUND_FLAG`; it returns `ob_refcnt + JS refcount − own ref −
references CPython would borrow` (the bridge's refs to self/args and the caller's operand-stack
copy of a frame local, `qp_capi_calls_borrowed`, `:1483-1500`), so numpy's
`a.resize(n)` on a local sees 1.

**GC/cycles [F]** (`capi.h:126-137`, `capi_mirror.c:1688-1850`): heads are QuickJS GC nodes;
at each collection `qp_capi_gc_sync` sets node refcount = `ob_refcnt` (+1 for the JS-object →
mirror edge); children = bound JS object, pins, kind-owned C refs and `tp_traverse` of tracked
natives. Garbage nodes get `tp_clear` + kind clear; nodes that survive (wrong `tp_traverse`) are
leaked. JS objects freed by the cycle collector while C holds the mirror become `ORPHAN`.
`tp_finalize/__del__` is skipped for objects in a garbage cycle (README deviations).

### 1.3 Extension instances, builtin-layout bases, subclasses [F]

- Extension instances = head + `tp_basicsize` block (kind NATIVE) + a `PY_NATIVE` JS companion
  created lazily at the first crossing (`capi_type.c:3657-3686`). A C-primary (never crossed)
  native at refcnt 0 runs `tp_dealloc` immediately; a bound one waits for the companion
  (`capi_mirror.c:1323-1338`, `1381-1394`, `1869-1926`).
- `__dict__` of natives with `tp_dictoffset`: the C slot is the source of truth; the companion
  is in dict mode from the start and syncs with the slot (`capi_type.c:3665-3740`; numpy's ufunc
  stores `ufunc->dict` in its constructor).
- **Builtin solid base** (`capi_type.c:4830-4930`): `qp_capi_builtin_solid` follows the
  *runtime's best base*, not `tp_base` — "numpy.float64 has tp_base numpy.floating but the layout
  of its other base, float". `PyType_GenericAlloc`/`_PyType_AllocNoTrack` dispatch: tuple base →
  C-primary tuple mirror; float/complex base → C-primary FLOAT/COMPLEX mirror (C fills
  `ob_fval`/`cval`, JS value built at first crossing; NATIVE|PERSIST if `tp_basicsize` larger);
  bytes base → JS bytes of n zero bytes filled in place through `PyBytes_AS_STRING` before
  sharing ("numpy's PyArray_Scalar for numpy.bytes_"); other builtin bases (dict, list,
  BaseException, str) → the builtin's own `tp_new` with the subtype. Layout table of builtin
  types with their CPython sizes: `capi_type.c:1811-1890`.
- Python subclasses of C types: heap type mirror; `tp_basicsize`/`tp_itemsize`/`tp_dictoffset`
  from the C layout base, `tp_dealloc/traverse/clear` = subtype functions, vectorcall offset
  kept only if `tp_call` is still the C one (`capi_type.c:3290-3320`).
  `PyType_Ready` of a pybind11 metatype instance binds like a FromSpec type
  (`doc/python-plan.md` D5).

### 1.4 Types [F]

`capi_type.c:1-25`: four origins — BUILTIN (static `PyTypeObject` bound to the runtime type;
slots are reverse bridges, *dedicated* per type for C code that calls a slot on an explicit
base, 192 slots of them, `:38`), CSTATIC (`PyType_Ready` of a C static type), CHEAP
(`PyType_FromSpec*`), MIRROR (heap-type mirror of any other runtime type). Forward bridges
(runtime → C slot) dispatch to the nearest C-defined type in the MRO. Per-type record
`QPCapiTypeInfo` lives in the unused `tp_subclasses`; `tp_cache` = runtime type
(`capi_type.c:47-69`). `tp_flags` ↔ runtime flags (`capi_type.c:2961-2995`: static builtins keep
`tp_dictoffset`, `HAS_DEL` from `tp_finalize/tp_del`, `WEAKREF` from `tp_weaklistoffset` or
`MANAGED_WEAKREF`, `PRIV_VARSIZE` from `tp_itemsize`). Slot ids generated from CPython 3.15.2
`Python/slots_generated.c` (`capi_type_slots.h:1-10`). ~80 static builtin type symbols bound at
init (`capi.h:463-525`), C-API-only types (capsule, instancemethod, PyModuleDef_Type, pickle
buffer, std printer) are static extension types; contextvars/weakref types bound when their
module loads.

### 1.5 Modules, loading, ABI policy [F]

`capi_dynload.c:1-60`: hooks looked up in order PEP 793 `PyModExport_<name>` (slots →
`PyModule_FromSlotsAndSpec`), then `PyInit_<name>` (a `PyModuleDef` → multi-phase, a module →
single-phase; single-phase cache as CPython), punycode `PyModExportU_/PyInitU_`.
`dlopen(path, sys.getdlopenflags())` (RTLD_NOW default), handles never closed. Suffixes
(`:42-56`): `.quickpy-315-<multiarch>.so` (Tier S, Py_mod_abi not checked), `.abi3-<ma>.so`,
`.abi3.so`, `.abi3t-<ma>.so`, `.abi3t.so`; never the untagged `.so`. `.cpython-315-*.so` files
are found by a rejecting `ExtensionFileLoader` appended *after* source/bytecode loaders (so a
pure-Python module of the same name wins) and raise `ImportError` naming the tag
(`:82-93`, `:230-254`); stable-ABI files without `PyABIInfo_STABLE` in `Py_mod_abi` are refused
(`:300-330`). Built-in CPython modules come through `PyImport_ExtendInittab` → inittab bridge
(`qpcapi.h`, `capi.h:555-570`).

### 1.6 Errors, arguments, buffers, capsules, threads, memory, datetime [F]

- Error indicator = the pending JS exception; `PyErr_Occurred()` ⇔ pending (`capi.h:36-39`,
  `capi_errors.c:345-380`), its borrowed type pinned on a holder (`capi.h:287`);
  `_Py_CheckFunctionResult` messages (`capi.h:448-451`). `capi_getargs.c`: C ports of getargs.c/
  modsupport.c. Buffers: forward (`Py_buffer` block found again through `view->format`) and
  reverse bridges (`capi.h:585-603`). Capsules: static extension type. Threads: real GIL from M5,
  `PyGILState_Ensure` from foreign threads (`capi_runtime.c:146-170`, `620-745`). Memory: object
  blocks from the runtime allocator with the head prefix, `PyMem_*` system allocator,
  tracemalloc for both and `PyTraceMalloc_Track` domains (`capi_tracemalloc.c:15`). datetime:
  CPython's `_datetimemodule.c` is vendored (`Setup.qp`), so `PyDateTime_*` macros read real
  structs.

### 1.7 What was hard: PATCHES categories and numpy accommodations [F]

`capi/include/PATCHES` changes 16 headers (hunks): `Python.h`(1) banner; `cpython/abstract.h`(1)
`PySequence_Fast_ITEMS` of a list → `_PyQp_ListItems()`; `cpython/bytearrayobject.h`(2) fields
→ `_qp_private[5]`, `PyByteArray_AS_STRING` → call; `cpython/bytesobject.h`(2) `ob_sval[1]` →
`char *_qp_sval` (same sizeof, data in the JS buffer, NUL-terminated, writable until shared);
`cpython/cellobject.h`(2) `PyCell_GET/SET` → calls; `cpython/dictobject.h`(2) `ma_used` unused,
`PyDict_GET_SIZE` → `PyDict_Size`; `cpython/funcobject.h`(2) fields renamed `_qp_*`,
`PyFunction_GET_*` → `PyFunction_Get*`; `cpython/listobject.h`(1) `ob_item/allocated` →
private cache, `PyList_GET_ITEM/SET_ITEM` → calls, live size; `cpython/pyerrors.h`(2) every
exception struct field renamed (`_qp_*`, compile error on direct access); `cpython/setobject.h`(1)
table hidden, `PySet_GET_SIZE` → `PySet_Size`; `cpython/tupleobject.h`(2) layout kept,
`PyTuple_SET_ITEM` → call when the tuple is bound; `cpython/weakrefobject.h`(1) fields renamed;
`object.h`(3) `#error` for `Py_GIL_DISABLED` and 32-bit, `_Py_QP_BOUND_FLAG`/`_LIVE_SIZE_FLAG`
in the head (not `ob_flags`, because pre-3.12 abi3 code increments the whole 64-bit word),
`Py_SIZE/Py_SET_SIZE` live-size calls; `pyport.h`(3) typedef guards; `refcount.h`(1)
`_Py_REFCNT` → `_PyQp_RefcntBound` when bound; `unicodeobject.h`(1) typedef guard. Kept
unchanged: `PyObject`, `PyTypeObject`, `PyUnicodeObject`, `PyLongObject`, `PyFloatObject`,
`PyComplexObject`, `PyTupleObject`, `PyMethodDef`, `PyModuleDef`, `Py_buffer`,
`PyGetSetDef`, `PyMemberDef`, datetime structs.

numpy-specific code in dq (grep `numpy` in `capi_*.c`, 13 hits): float/complex subtype
C-primary allocation (`capi_mirror.c:3105`, `capi_number.c:475,504`, `capi_type.c:4836-4910`),
bytes subtype filled in place (`capi_type.c:4910`), weak-mirror revival for
`PyArray_FromInterface` (`capi_mirror.c:1771`), ufunc `tp_dict` set before `PyType_Ready`
(`capi_type.c:4195`) and `ufunc->dict` adoption (`:3670`), `frombuffer` release semantics
(`:3179`), `PyTraceMalloc_Track` domains. numpy itself is unpatched (`tools/build_numpy.sh:21`).

### 1.8 Build/packaging arrangement [F]

- `sysconfig` (`python/mod_types.c:69-240`): `_sysconfigdata__<plat>_<multiarch>` with
  `EXT_SUFFIX=.quickpy-315-<ma>.so`, `SOABI=quickpy-315-<ma>`, `SOABI_PLATFORM`, `MULTIARCH`
  (`darwin`, `x86_64-linux-gnu`, … `python/sysmodule.c:94-118`), `LIBPYTHON=''`,
  `LDSHARED/BLDSHARED = cc -bundle -undefined dynamic_lookup` (macOS) / `cc -shared`,
  `LDCXXSHARED`, `CC/CXX`, `CCSHARED=-fPIC`, `AR/ARFLAGS`, `SHLIB_SUFFIX=.so`, `VERSION=3.15`,
  `ABIFLAGS=''`, `Py_ENABLE_SHARED=0`, `Py_GIL_DISABLED=0`, `WITH_PYMALLOC=0`, `INCLUDEPY =
  sys.base_prefix + /capi/include` at exec time. `qpy` links with `-Wl,-export_dynamic` /
  `-rdynamic` (`Makefile:494-496`).
- `pyconfig.h` (344 lines): hand-written from compiler predefines, `#error` unless LP64,
  `HAVE_*` base set + `__APPLE__`/`__linux__` blocks; **`#define CYTHON_LIMITED_API 1`** because
  Cython's CPython mode writes `PyListObject.ob_item`, `tstate->current_exception`, exception and
  frame internals (`pyconfig.h:97-104`). Wheel tags: pip's vendored `packaging.tags` patched
  (`tools/pylib_sync.py:86-125`).
- `tools/build_numpy.sh` (87 lines): pip + meson-python under qpy, meson/Cython 3.3.1/ninja on
  host python3.15, numpy 2.5.4 sdist, `pip install --no-build-isolation` with a `MESON=`
  wrapper; test subset results in `doc/python-plan.md:395-415` (test_multiarray 14273 pass,
  1 fail = tracemalloc; umath/numeric/linalg/random 100%). `build_pillow.sh` (117): setuptools
  patched for `cache_tag is None`, `--plat-name` because wheel's Mach-O probe needs ctypes.
  `tests/py/abi3/run.sh` (35): 13 abi3 wheels in a qpy and a CPython venv, outputs compared.
  C test modules: CPython's `_testlimitedcapi`, `_testcapi`, `_testmultiphase`,
  `_testsinglephase` built against `capi/include` (`Makefile:1029-1075`).

---

## 2. Header strategy for x2

PLAN-2 E3 fixes: CPython 3.15.2 `Include/` + recorded patch set; `PyObject` two-word head and
`PyTypeObject` field order kept; builtin concrete layouts opaque; `SOABI=x2-315-<multiarch>`.

### 2.1 Keep (public, ABI-identical to CPython 3.15 GIL build, 64-bit) [I]

| Struct | Why |
|---|---|
| `PyObject` {`ob_refcnt` union with `ob_flags`, `ob_type`}, `PyVarObject` (+`ob_size`) | `PyObject_HEAD` in every extension struct; inline `Py_INCREF/DECREF/TYPE/SIZE` |
| `PyTypeObject`, `PyHeapTypeObject`, `PyNumberMethods`, `PySequenceMethods`, `PyMappingMethods`, `PyAsyncMethods`, `PyBufferProcs` | static types in C; numpy reads `tp_name`, `tp_basicsize`, `tp_flags`, `tp_as_number->nb_*` (binop deferral compares slot pointers), `tp_alloc/tp_free/tp_dealloc` |
| `PyFloatObject` {head, `double ob_fval`}, `PyComplexObject` {head, `Py_complex cval`} | numpy's `PyDoubleScalarObject`/`PyCDoubleScalarObject` extend them (np.float64(float), np.complex128(complex)); `PyFloat_AS_DOUBLE` stays a field read if every float mirror carries `ob_fval` |
| `PyMethodDef`, `PyGetSetDef`, `PyMemberDef`, `PyModuleDef`(+`_Base`, slots), `PyModuleDef_Slot`, `PyType_Spec`, `PyType_Slot`, `PyStructSequence_*` | static tables in C |
| `Py_buffer` | filled/read by both sides |
| `PyCFunctionObject`/`PyCMethodObject`, `PyDescrObject` family (`d_type`, `d_name`, `d_qualname`), `PyModuleObject` subset | materialized in mirrors as dq does; `PyCFunction_GET_*`, `PyDescr_NAME/TYPE` stay field reads |
| datetime structs (`PyDateTime_Date/DateTime/Time/Delta`, `PyDateTime_CAPI`) | only if `_datetime` is built from CPython's C source (§4.3) |

### 2.2 Make opaque (renamed private fields, same `sizeof`) and turn readers into calls [I]

Exact list of inline functions/macros that read builtin internals in 3.15.2 headers and must
become calls (names `_PyX2_*`):

- `cpython/tupleobject.h`: `PyTuple_GET_ITEM`, `PyTuple_SET_ITEM` (steals; writes the Value
  into the x2 tuple behind the barrier and keeps the stolen ref as a pin), `PyTuple_GET_SIZE`
  (or keep via maintained `ob_size`), `_PyTuple_ITEMS`.
- `cpython/listobject.h`: `PyList_GET_ITEM`, `PyList_SET_ITEM`, `PyList_GET_SIZE` (live size);
  `cpython/abstract.h`: `PySequence_Fast_ITEMS` (array of borrowed pinned mirrors, valid until
  mutation), `PySequence_Fast_GET_ITEM/GET_SIZE` follow.
- `cpython/dictobject.h`: `PyDict_GET_SIZE`; `cpython/setobject.h`: `PySet_GET_SIZE`.
- `cpython/bytesobject.h`: `PyBytes_AS_STRING` (pointer into the x2 `Bytes` payload: inline,
  non-moving; needs a guaranteed trailing NUL, §3.10), `PyBytes_GET_SIZE`;
  `cpython/bytearrayobject.h`: `PyByteArray_AS_STRING`, `PyByteArray_GET_SIZE`.
- `cpython/unicodeobject.h`: `PyUnicode_GET_LENGTH`, `PyUnicode_KIND`, `PyUnicode_DATA`,
  `PyUnicode_1BYTE_DATA/2BYTE/4BYTE`, `PyUnicode_IS_ASCII`, `PyUnicode_IS_COMPACT(_ASCII)`,
  `PyUnicode_READ`, `PyUnicode_READ_CHAR`, `PyUnicode_WRITE` (only legal on fresh
  `PyUnicode_New` results), `PyUnicode_MAX_CHAR_VALUE`, `PyUnicode_CHECK_INTERNED`,
  `_PyUnicode_COMPACT_DATA`, `_PyUnicode_NONCOMPACT_DATA`. x2 `Str` stores canonical
  1/2/4-byte code units inline with a zero terminator and never moves
  (`crates/objects/src/string.rs:1-45`), so `PyUnicode_DATA` can return a pointer **into the x2
  object** (zero copy); `PyUnicode_AsUTF8` is zero-copy for ASCII strings and cached in the
  mirror otherwise. Keep `_PyUnicode_Is*`/`_PyUnicode_To*` functions and `_Py_ascii_whitespace`
  data (numpy imports 9 of them through `Py_UNICODE_IS*` macros).
- `cpython/longintrepr.h`: `_PyLong_IsCompact`, `_PyLong_CompactValue`,
  `PyUnstable_Long_IsCompact`, `PyUnstable_Long_CompactValue`; `PyLongObject` opaque.
- `cpython/classobject.h`: `PyMethod_GET_FUNCTION/SELF`, `PyInstanceMethod_GET_FUNCTION`;
  `cpython/funcobject.h`: `PyFunction_GET_*` (dq patch); `cpython/cellobject.h`:
  `PyCell_GET/SET` (dq patch); `cpython/weakrefobject.h`: fields renamed; `cpython/pyerrors.h`:
  exception struct fields renamed (dq patch, sizes kept for `tp_basicsize`).
- `object.h`: `Py_SIZE`/`Py_SET_SIZE` keep the inline `ob_size` read and divert to a call for
  list/bytearray mirrors through a flag in the mirror head (dq's `_Py_QP_LIVE_SIZE_FLAG`
  approach, head flags at a fixed negative offset, not `ob_flags`); `#error` for
  `Py_GIL_DISABLED` and non-LP64.
- `refcount.h`: `Py_INCREF/DECREF/XINCREF/XDECREF/CLEAR/SETREF/NewRef/REFCNT` stay inline on
  `ob_refcnt` (x2 cannot add heap references, §3.7). `_Py_IsImmortal` unchanged (static
  objects get the immortal initial refcount).
- `cpython/pystate.h`, `cpython/code.h`, `cpython/frameobject.h`, `cpython/genobject.h`,
  `cpython/odictobject.h`, `cpython/picklebufobject.h`: structs opaque; only functions.
- `pyport.h`/`pymacconfig.h`: unchanged except where `pyconfig.h` defines differ.
- `datetime.h`: unchanged with option (a) of §4.3; with option (b) every `PyDateTime_GET_*`,
  `PyDateTime_DATE_GET_*`, `PyDateTime_TIME_GET_*`, `PyDateTime_DELTA_GET_*` → calls.

Patch record: `capi/include/PATCHES` in the same `--- a/ +++ b/` format as dq, generated and
checked by an `xtask capi-sync [--check|--record]` over a pristine 3.15.2 checkout (dq:
`tools/capi_sync.py`). Expected size [I]: dq's 16 headers + `unicodeobject.h`/`longintrepr.h`/
`classobject.h`/`descrobject.h`/`tupleobject.h` rewrites ≈ 22 headers, ~1,100 patch lines.

### 2.3 `pyconfig.h` [I]

One hand-written header for both hosts, dq-style (`capi/include/pyconfig.h:1-112`):

- `#error` unless `__LP64__`/`_LP64`; `SIZEOF_*` from `__SIZEOF_*__`; `SIZEOF_TIME_T 8`,
  `SIZEOF_PID_T 4`, `SIZEOF_PTHREAD_T 8`, `ALIGNOF_MAX_ALIGN_T 16`, `SIZEOF_WCHAR_T 4`;
  `DOUBLE_IS_LITTLE_ENDIAN_IEEE754 1`; `HAVE___UINT128_T` when `__SIZEOF_INT128__`.
- `WITH_DOC_STRINGS 1`, `HAVE_SSIZE_T`, `HAVE_LONG_LONG`, `HAVE_STD_ATOMIC`,
  `HAVE_BUILTIN_ATOMIC`, `HAVE_DYNAMIC_LOADING`, `_Py_STACK_GROWS_DOWN`, no `HAVE_THREAD_LOCAL`
  (gh-142163: numpy tests it itself), no `WITH_PYMALLOC`/`WITH_MIMALLOC`/`Py_DEBUG`/
  `Py_REF_DEBUG`/`Py_TRACE_REFS`/`Py_STATS`/`Py_GIL_DISABLED`.
- Feature-test macros for extension TUs: `_GNU_SOURCE`, `_DARWIN_C_SOURCE` (macOS),
  `_FILE_OFFSET_BITS 64`, `_LARGEFILE_SOURCE`, `_REENTRANT`.
- `HAVE_*` header/function set common to macOS arm64 and Linux x86-64 glibc (dirent, dlfcn,
  pthread, poll, sys/mman, sys/resource, …, clock_gettime, fork, …); `#ifdef __APPLE__`:
  `HAVE_BROKEN_SEM_GETVALUE`, `HAVE_DYLD_SHARED_CACHE_CONTAINS_PATH`; `#elif __linux__`:
  epoll, getrandom, accept4, `HAVE_STAT_TV_NSEC`, `HAVE_SYS_SYSCALL_H`,
  `HAVE_GETHOSTBYNAME_R_6_ARG`, `HAVE_DL_ITERATE_PHDR` (dq `pyconfig.h:300-344`).
- `#define X2_CAPI 1` (lets future vendored code detect the runtime) and the Cython knob below.

### 2.4 Cython knobs [I, based on dq F]

Predefine in `pyconfig.h`: `#ifndef CYTHON_LIMITED_API / #define CYTHON_LIMITED_API 1`.
This selects `CYTHON_COMPILING_IN_LIMITED_API`, which turns off every internals-reading switch
(`CYTHON_USE_TYPE_SLOTS`, `CYTHON_USE_PYLIST_INTERNALS`, `CYTHON_USE_UNICODE_INTERNALS`,
`CYTHON_USE_PYLONG_INTERNALS`, `CYTHON_ASSUME_SAFE_MACROS`, `CYTHON_FAST_THREAD_STATE`,
`CYTHON_USE_EXC_INFO_STACK`, `CYTHON_FAST_PYCALL`, `CYTHON_UNPACK_METHODS`,
`CYTHON_USE_DICT_VERSIONS`, `CYTHON_USE_FREELISTS`, `CYTHON_PROFILE/TRACE` frames), makes
`cdef class`es heap types from specs and uses module state — proven by dq with Cython 3.3.1 on
numpy.random (`doc/python-plan.md:385-387`, `tools/build_numpy.sh:18-20`). A later speed
experiment (CPython mode with the switches above forced to 0) still meets frame internals in
traceback creation (`PyCode_NewEmpty`/`PyFrame_New`/`PyTraceBack_Here` in the wheel's imports).

---

## 3. Object model for x2

### 3.1 x2 facts that constrain the design [F]

- `GcHeader` = `{ ty: *mut OpaqueType (0), gc: u8 (8), kind: u8 (9), layout: u16 (10),
  aux: u32 (12) }`, 16 bytes, `aux` "free for the object's own use (never a hidden pointer)"
  (`crates/abi/src/header.rs:236-266`, `docs/contracts/gc.md` "Header usage"). CPython reads
  `ob_refcnt` at 0 and `ob_type` at 8.
- `Value`: NaN-boxed; floats are raw doubles, ints 47-bit immediates, None/True/False/Ellipsis/
  NotImplemented immediates (`crates/abi/src/value.rs:1-131`). Exact floats and small ints have
  **no heap object**.
- Heap: non-moving, generational mark-sweep, write barrier on every heap store (G3), interior
  pointers keep objects alive **only from the native stack/registers**; precise references must
  be object starts (`gc.md` "Rules callers must obey"). Rust-heap memory is not scanned (G1):
  tables of values must be reported by `Rt::report_roots` or swept by `Rt::sweep_weak`.
  `sweep_weak` runs once per collection after marking, before freeing; no allocation or Python
  there; finalizer queue resurrects dead registered objects and serves them at polls in
  referrer-before-referent order (`gc.md` (d)).
- `RootSource::{report, sweep_weak, collection_finished}` exist (`gc.md` "Roots"); vm's
  `report` calls `Rt::report_roots` (`objects-api.md` §2.2).
- Types: `Type { version, flags, layout: InstanceLayout{kind, fields, dict_field, basic_size},
  builtin, base, name, qualname, bases, mro, dict, subclasses, native_data: ValueCell,
  buffer: Option<&'static BufferOps>, slots: [ValueCell; Slot::COUNT] }`; slots hold *the MRO
  lookup result of the dunder* (a value), not function pointers (`objects-api.md` §5.1-5.2).
  Static native types: `typeops::new_static_type(rt, &StaticTypeSpec{name, module, doc,
  layout, flags, methods: &'static [MethodDef]}, bases)` (`typeops.rs:104-178`).
  `NativeFunction { def: &'static MethodDef, owner, bound }` — no per-object data word
  (`descr.rs:48-56`); `MethodDef { name, kind, doc, sequence_slot, method_descriptor, member,
  intrinsic }` (`typeobj.rs:472-491`).
- Builtin subclasses: float subclass = `Instance` family + one field (`float.rs:19-39`);
  str/bytes/tuple subclasses = their family with `ty` = subclass + trailing fields (§4.4);
  int subclass = `BigInt` family [I]. Native payloads: `ObjKind::Native` with an inline Rust `T`
  (`objects-api.md` §14.5).
- Errors: `PyResult<T> = Result<T, Raised>`; pending exception in `rt.th.exc` (a class for a
  lazy exception + `pending_arg`, an instance otherwise); `exception_class`, `take_exception`,
  `raise_value`, `catch`, `clear_exception` (`objects-api.md` §3).
- Native modules: `vm::import::register_native(vm, name, NativeInit)` (multi-phase) /
  `register_native_single_phase` (`crates/vm/src/import.rs:31-50`); `_imp.extension_suffixes`
  returns `[]` and there is no `create_dynamic` (`crates/builtins/src/stdlib/imp.rs:343-358`).
  `sys.implementation.name = "x2"`, `cache_tag = None`, `_multiarch = "darwin"`,
  `hexversion 0x030e06f0` (3.14.6, to become 3.15.2 by E1) (`crates/builtins/src/sys.rs:1580-1615`).
  No `sys.getrefcount` (grep): numpy's `HAS_REFCOUNT` is then false and its refcount tests skip.
- `_thread.start_new_thread` raises `RuntimeError("can't start new thread")`
  (`stdlib/thread.rs:534-545`). No `_ctypes`, `_ssl`, `_bz2`, `_lzma`, `_sqlite3`, `_datetime`
  in `stdlib.rs` registrations.

### 3.2 (A) Mirror model vs (B) direct model

| | (A) mirrors (dq, PyPy cpyext, PLAN-2 E4) | (B) `PyObject*` = x2 object address |
|---|---|---|
| inline `Py_INCREF/DECREF/TYPE/REFCNT` | yes (`ob_refcnt`, `ob_type` real words) | impossible: offset 0 is `ty`, 8 is gc/kind/layout/aux; all become calls |
| where refcounts live | in the mirror | side table (hash lookup per INCREF) or a header word x2 does not have |
| immediates (float, int, bool, None) | fresh/static mirrors | boxed handles anyway → two pointer kinds |
| types | real `PyTypeObject` mirrors / statics | same: C reads `tp_*` inline, so `Py_TYPE(o)` ≠ the x2 `Type` address; identity of type objects breaks the "own address" rule |
| static C instances (numpy builtin `PyArray_Descr`s, `_PyArrayScalar_BoolValues`, static types) | supported (static block + companion) | still need a foreign representation |
| extension instances | C block + companion | could be x2 heap objects with the C payload at +16 (header sizes match) |
| borrowed refs, data pointers | pins needed for immediates; heap-object mirrors live with the object | trivial for heap objects |
| GC of C payloads | refcount roots; no barrier needed | C stores into payloads skip the write barrier → must be refcount-rooted too |
| abi3 (cp3x-abi3, inline refcounting before 3.12/3.14) | loads | cannot load |
| abi3t (opaque `PyObject`) / own-header source builds | yes | yes, only with all macros as calls |
| Cython CPython mode | no (internals) | no |
| per-call cost | Value→`PyObject*` = 1 hash probe per heap argument (O(1) for CObject companions) | one range test |

**Recommendation: (A).** (B)'s single advantage — identity without a table — does not survive
types, immediates and static C instances, its refcount storage has no home in x2's header,
and it shuts out Tier B. (A) is proven on numpy, Pillow, matplotlib/pybind11 and 13 abi3 wheels
in dq. x2's non-moving heap and canonical inline `str`/`bytes` payloads make (A) cheaper than
in dq: string/bytes data pointers are zero-copy, and a mirror needs no copy of the characters.
Keep (B)'s good part as a later optimization: extension instances of C types over `object`
*may* be allocated inside the x2 heap (one allocation, `PyObject*` = header + 16 is an interior
pointer the conservative scan honours) once v1 works (§3.6 option ii).

### 3.3 Mirror layout and table (recommended) [I]

```
          ┌──────── MirrorHead (32 B, 16-aligned block start) ────────┐
op-32     value: Value        x2 value; UNBOUND = C-primary (not crossed yet)
op-24     pins: *mut Pins     borrowed references handed out (index / role / hash keys)
op-16     next: u32 young-list link / table index   gen: u32 (collection epoch at creation)
op-8      kind: u8 (MirrorKind)  flags: u16 (LIVE_SIZE, BOUND, NATIVE, TRACKED, FINALIZED,
          ORPHAN, PERSIST, DEALLOC, IMMEDIATE)   pad: u8   tag: u32  (OBJECT/RAW/FREED, at op-4)
op        PyObject { ob_refcnt (union ob_flags), ob_type }  ← the pointer C sees
op+16     kind fields: ob_size | ob_fval | cval | PyHeapTypeObject tail | PyModuleObject |
          PyCFunctionObject | PyDescrObject | extra C payload up to tp_basicsize (NATIVE)
```

- Flags live in the head (fixed negative offset), not in `ob_flags`, for the reason dq gives
  (pre-3.12 abi3 increments the 64-bit word) [F `PATCHES` object.h].
- **Static mirrors** (no head; `ob_refcnt = _Py_IMMORTAL_INITIAL_REFCNT`, static flag):
  `_Py_NoneStruct`, `_Py_TrueStruct`, `_Py_FalseStruct`, `_Py_EllipsisObject`,
  `_Py_NotImplementedStruct`, small ints −5…256 (`PyLong_FromLong` returns them), every
  `Py*_Type` for `BuiltinType`s (~75), one static `PyTypeObject` per `Exc` (69) behind the
  `PyExc_*` pointer data symbols, empty tuple/bytes/str singletons. All exported as
  `#[unsafe(no_mangle)] pub static mut`.
- **Table**: `FxHashMap<usize /*object address*/, NonNull<MirrorHead>>` owned by the capi state
  (Rust heap, *weak*: never reported). Immediates are not registered (fresh per crossing:
  `x is y` on ints/floats that crossed separately may differ, legal CPython behaviour, dq
  deviation). Strings/bytes/tuples/everything heap: one mirror per object, created on first
  crossing, alive while `ob_refcnt > 0` **or** the x2 object is alive (keeps borrowed refs and
  stored-then-released pointers valid, dq rule). Mirrors of x2 *types* are kind TYPE with a full
  `PyHeapTypeObject`; `tp_cache` = x2 `Type` pointer for every `PyTypeObject` (static, C, mirror);
  a second map x2 `Type` → `PyTypeObject*` covers static/C types.
- **Value → `PyObject*`** (`capi::to_c`): immediate → static/fresh; `CObject` companion →
  stored block pointer (no hash); exact builtin type → static symbol; else table probe, create
  on miss. **`PyObject*` → Value** (`capi::to_value`): static → table of statics; head `value`
  (binding a C-primary object first, may allocate).
- **Pins**: per-owner side vector, as dq. Needed for borrowed results whose referent has no x2
  heap identity (immediates in tuples/lists/dicts, `PyErr_Occurred` types are static so need
  none). Heap referents need no pin while the owner holds them (their mirror lives with the
  object), but list/dict slots can be overwritten by Python code, so pin anyway for parity
  with CPython's "valid while the container holds it" rule.
- **Immediate mirrors at 0**: not freed immediately but appended to a *drain list* emptied when
  the outermost C call returns to x2 and at each collection's post-phase [I]: protects the
  `PyList_Append(l, v); Py_DECREF(v); use(v)` pattern for floats, costs one push.

### 3.4 Roots, sweep and release: hooks [I]

`crates/objects` gains one hook record (capi sits above objects, so function pointers):

```rust
pub struct CapiHooks {                         // rt.set_capi_hooks(&'static CapiHooks, state: *mut ())
    pub report_roots: unsafe fn(*mut (), &mut gc::Roots<'_>),      // from Rt::report_roots
    pub sweep_weak:  unsafe fn(*mut (), &gc::Liveness<'_>),        // from Rt::sweep_weak
    pub type_modified: fn(&mut Rt, Gc<Type>),                      // slots/flags/bases/name changed
    pub class_assigned: fn(&mut Rt, Value, Gc<Type>),              // __class__ / set_ty
    pub service: fn(&mut Rt),                                      // at POLL_WEAKREF service and gc.collect()
}
```

- `report_roots`: every mirror/native block with `ob_refcnt > 0` reports its `value` (bound
  ones) — C-held references are roots. Weak mirrors revived by a bare inline `Py_INCREF`
  (refcount 0→1 without a runtime call) are found because the scan reads `ob_refcnt` of every
  registered mirror, not a "live list" [I; dq does the same in `qp_capi_gc_sync`]. Cost
  O(mirrors) per collection; optimization later: in a minor only mirrors created since the last
  collection can point at young objects (every older target is old, hence live), so a young
  list suffices; majors scan all.
- `sweep_weak`: for each table entry whose x2 object is dead: unregister; if `ob_refcnt == 0`
  push the head onto a **release queue**; if `> 0` (impossible unless revived after `report`)
  mark ORPHAN. Natives (§3.6) whose companion died with `ob_refcnt == 0` go to the same queue.
  Nothing is freed or decref'd here (no Python, no allocation in the hook).
- `service` (safe point: the vm's `POLL_WEAKREF` handler, `gc.collect()` after `rt.collect()`,
  and the bridge's return from the outermost C call): drain the release queue — drop pins
  (`Py_DECREF` children: may cascade into C `tp_dealloc`), kind clear, free the block; run
  deferred `tp_finalize`/`tp_dealloc` of natives; drain the immediate drain list.
- **`gc` crate: no change for v1.** `RootSource` already has `report`, `sweep_weak` and
  `collection_finished` [F]. The objects crate forwards them; vm requests `POLL_WEAKREF` from
  `collection_finished` when capi queues are non-empty. v2 (cycles) needs one gc addition:
  a fixpoint marking callback (`RootSource::trace_extra(&mut Marker) -> bool`, called after the
  mark stack drains until it reports nothing new) so C reachability via `tp_traverse` can be
  folded into marking, plus "subtract internal references" before `report` (§3.8).
- External memory: `PyObject_Malloc` blocks, mirrors and numpy's data buffers (numpy calls
  `PyTraceMalloc_Track(domain, ptr, size)` / `Untrack` on every `PyDataMem` allocation — it is
  in the import list) feed `Heap::note_external_alloc/free`, so big arrays in loops trigger
  collections [I].

### 3.5 `Py_DECREF` to zero, finalisation [I]

| Object | At `ob_refcnt == 0` |
|---|---|
| static/immortal | nothing |
| bound mirror (x2 object exists) | stays in the table (weak); freed by `service` after the object dies |
| C-primary mirror (C-made tuple/float never crossed) | freed at once (`kind clear`) |
| immediate mirror | drain list |
| native, unbound (never crossed) | `tp_finalize` (if any, PEP 442 once) then `tp_dealloc` synchronously, CPython order |
| native, bound to a companion | nothing; the companion owns the block; when the GC finds the companion dead, the companion's finalizer entry runs `tp_finalize`, then `tp_dealloc` if `ob_refcnt` is still 0 (resurrection otherwise; companion stays, `FINALIZED`) |

Bound natives use the gc finalizer queue: `register_finalizer(companion)` at binding time,
so deallocation order is referrers-before-referents (gc.md (d)) and runs at polls, never in
sweep. `tp_free`/`PyObject_GC_Del` on a block frees the block (malloc) and clears the
companion's block pointer (later attribute access on a dead shell raises `SystemError`).
Deviation (documented): a Python-visible extension object is deallocated at a collection
after it became unreachable, not at the last reference; `__del__`/`tp_finalize` of objects in
garbage cycles through C never run (cycle leaks, §3.8).

### 3.6 Extension instances in x2's object model [I]

**Option i (v1): malloc'd block + `ObjKind::CObject` companion.** New family in
`crates/abi` (`CObject = 31`): `#[repr(C)] struct CObject { header, block: Cell<*mut PyObject> }`
+ trailing fields (`__dict__`, `__weakref__`, `__slots__` members of Python subclasses) via
the standard `InstanceLayout { kind: Some(CObject), fields, dict_field, basic_size }`. Trace
reports nothing in the block (C edges are refcounted). Release: none (block freed by
`tp_dealloc` → `tp_free`).

- **Type**: `PyType_Ready`/`PyType_FromSpec*`/`FromMetaclass` build an x2 `Type` through a
  new `typeops::new_foreign_type(rt, &ForeignTypeSpec{ name, module, doc, flags, layout,
  bases: &[Gc<Type>], metatype, namespace: Gc<Dict> })` (dynamic namespace, heap or immutable),
  with `native_data` holding a capi record and `tp_cache` ↔ `Type`. Layout identity (contract
  §14.5's payload rule) = the C layout base: two C types are layout-compatible iff the nearest
  types defining `tp_basicsize` agree, as CPython's `solid_base`.
- **Attribute lookup**: standard x2 generic getattr over the type dict (descriptors made from
  `PyMethodDef`/`PyGetSetDef`/`PyMemberDef`) + the companion's dict field. Types with
  `tp_dictoffset > 0` (numpy ufunc): the C slot is authoritative; `__dict__` get/set and the
  generic attribute path go through a capi-provided dict accessor installed in `native_data`
  (dq `qp_capi_native_dict_sync`). `tp_getattro` ≠ `PyObject_GenericGetAttr` → a
  `__getattribute__` wrapper; `tp_getattr`-only legacy types the same.
- **`__class__`**: companion `ty`; `Py_TYPE(block)` kept equal through `class_assigned`.
- **Hash/identity**: `tp_hash` wrapper; default `object.__hash__` uses the companion address
  (stable); `id()` = companion address. `PyObject_Hash` on the block returns the same.
- **Weakrefs**: `SUPPORTS_WEAKREF` when `tp_weaklistoffset != 0` or `MANAGED_WEAKREF`; x2's
  weak table keys the companion; `PyObject_ClearWeakRefs(block)` in `tp_dealloc` is a no-op
  (the weak sweep already cleared them).
- **Statically allocated instances** (C globals with `PyObject_HEAD_INIT`): companion created
  on first crossing, kept in a strong capi table (immortal), dq's `static_map`.
- **Python subclasses of C types**: class creation with a `CObject` base gives the subclass
  layout `CObject` + fields; its `PyTypeObject` is a heap-type mirror (`tp_base` = C type,
  `tp_basicsize` from the C base, slots inherited as C pointers except dunders overridden in
  Python → reverse trampolines). `Sub(...)` → inherited `__new__` wrapper → C `tp_new(subtype
  mirror)` → `subtype->tp_alloc` → block; first crossing creates the companion with `ty = Sub`.

**Option ii (later)**: allocate the block inside the x2 heap as a `CObject` whose payload
*is* `{ob_refcnt, ob_type, C fields}` at header+16: one allocation, no companion pointer,
lifetime unified; static instances still use option i. Requires `PyObject_Free`/`tp_free` to
recognize heap blocks (address range or a head tag) and the conservative scan's interior-pointer
rule (already true) [F gc.md].

**Builtin-layout bases for C subclasses** (all are "a mirror with extra C payload", kind
`X|NATIVE`, never freed while the x2 object lives):

| C type | Solid base | Allocation | x2 side |
|---|---|---|---|
| `np.float64` (`PyDoubleScalarObject`, `obval` at `ob_fval`'s offset), `np.complex128` | float / complex | numpy `gentype_alloc` = `PyObject_Malloc` + `PyObject_Init` → RAW block becomes kind FLOAT/COMPLEX(+NATIVE if larger) at `PyObject_Init` by the *best base* (dq rule); C fills `obval` | at first crossing, an x2 float-subclass `Instance` (one storage field) of type `np.float64` with the value copied (immutable afterwards) |
| `np.str_` (`PyUnicodeScalarObject { PyUnicodeObject base; Py_UCS4 *obval; char *buffer_fmt; }`) | str | numpy calls `PyUnicode_Type.tp_new`-path with the subtype → x2 creates a `Str` of type `np.str_`; mirror sized `tp_basicsize` (extra fields zeroed, C writes them) | `Str` family object, trailing fields as any str subclass |
| `np.bytes_` | bytes | `type->tp_alloc(type, n)` then `memcpy(PyBytes_AS_STRING(obj), …)` → x2 `Bytes` of the subtype with n zero bytes; `PyBytes_AS_STRING` points into its payload, writable until shared (hash cached lazily) | `Bytes` family |
| C tuple subclasses (structseq-like, `datetime.IsoCalendarDate`) | tuple | C-primary tuple: x2 tuple of the subtype allocated with UNBOUND items, `PyTuple_SET_ITEM` fills | `Tuple` family |
| C int subclasses (rare; `bool` is static) | int | via `PyLong_Type` new with subtype | `BigInt` family [I] |
| dict/list/BaseException bases | — | builtin's `__new__` with the subtype; extra C payload in the mirror | their family |

### 3.7 Reference counts C sees [I]

`ob_refcnt` counts C references only (plus pins). x2 cannot count heap/stack references
(tracing GC). Consequences and choices:

- `Py_REFCNT` stays the inline field read. Code testing `Py_REFCNT(o) == 1` to mutate in place
  (`_PyTuple_Resize`, `_PyBytes_Resize`, `PyUnicode_Append`) must only see objects that are
  C-primary (never crossed) — exactly when those functions are legal in CPython too; for bound
  objects `_PyBytes_Resize`/`_PyTuple_Resize` allocate a new object.
- `PyUnstable_Object_IsUniquelyReferenced(o)` (imported by numpy: `ndarray.resize`,
  `_generator`, `mtrand`): v1 = `ob_refcnt == 1 && !bound` → `a.resize(n)` with
  `refcheck=True` on a Python-visible array raises numpy's "cannot resize an array that
  references or is referenced by another array" (same class of deviation as PyPy, where numpy
  refuses `refcheck=True`). Later option: a precise answer for bound objects through a
  referrer scan (`visit_objects` + roots), acceptable because resize is rare.
- `PyUnstable_Object_IsUniqueReferencedTemporary` → 0 (numpy temporary elision off: correct,
  slower). `PyUnstable_Object_EnableDeferredRefcount` → 0.
- No `sys.getrefcount` (x2 today): numpy's refcount-dependent tests skip.

### 3.8 Cycles through C objects [I]

v1 (E5): mirrors/blocks with `ob_refcnt > 0` are roots, so a cycle x2 object → C field →
mirror of the same x2 object leaks (numpy: an object array containing itself; a Python
subclass instance stored in a C attribute of itself). v2 (Phase 15 "cycle collection through
C objects"): during a major collection, for every tracked (`Py_TPFLAGS_HAVE_GC` +
`PyObject_GC_Track`) native and every bound mirror: `gc_refs = ob_refcnt − (references from
other tracked natives found by tp_traverse) − (references from x2 objects' mirrors' pins)`;
blocks with `gc_refs > 0` are roots; marking then follows x2 edges and `tp_traverse` edges
(via the fixpoint hook of §3.4) — CPython's `subtract_refs`/`move_unreachable` merged with
x2's mark phase; unreachable natives get `tp_clear` at the safe point, their companions die
in the next collection. Untracked C types keep leaking cycles (as in CPython, which cannot
collect them either).

### 3.9 Slot bridges both ways [I]

**Forward (x2 calls C slots).** `PyType_Ready` installs, for each non-NULL C slot, a wrapper
descriptor in the x2 type dict following CPython's `slotdefs` (≈90 entries:
`__repr__ __str__ __hash__ __call__ __getattribute__ __setattr__ __delattr__ __lt__…__ge__
__iter__ __next__ __get__ __set__ __delete__ __init__ __new__ __del__(tp_finalize)
__await__ __aiter__ __anext__ __len__ __getitem__ __setitem__ __delitem__ __contains__
__add__/__radd__ … __ipow__ __neg__ __pos__ __abs__ __bool__ __invert__ __int__ __float__
__index__ __matmul__ __buffer__ __release_buffer__`), so x2's slot table (dunder lookup
results) picks them up without x2 knowing C. `sq_*` wrappers get `MethodDef::sequence_slot`
(contract §14.6). `tp_new` → `__new__` with CPython's `tp_new_wrapper` safety check.
`tp_call` with `Py_TPFLAGS_HAVE_VECTORCALL` → the bridge calls the vectorcall function at
`tp_vectorcall_offset` directly (ufunc calls). Buffer: `Type::buffer = Some(&CAPI_BUFFER_PROCS)`
dispatching to `bf_getbuffer/bf_releasebuffer`.

Needed objects hook: a data-carrying native function. Proposal: `MethodDef` gains
`data: usize` (0 for Rust defs) and `NativeFn::Foreign(fn(&mut Rt, &'static MethodDef,
Value /*self*/, &[Value], Value /*kwnames*/) -> PyResult<Value>)`; capi leaks one
`MethodDef` per C `PyMethodDef`/slot wrapper/getset/member (C tables are static anyway,
heap-type specs are copied). The single Rust trampoline per kind (`METH_NOARGS/O/VARARGS/
VARARGS|KEYWORDS/FASTCALL/FASTCALL|KEYWORDS/METHOD`, getter/setter with `closure`,
member `Py_T_*` types, ≈ 20 wrappers) reads `def.data`.

**Reverse (C calls `Py_TYPE(o)->tp_*` of x2 objects).** Every `PyTypeObject` mirror of an x2
class has `tp_as_number`/`tp_as_sequence`/`tp_as_mapping`/`tp_as_async`/`tp_as_buffer` pointing
into its `PyHeapTypeObject`, and each slot is non-NULL iff the dunder exists (numpy's binop
deferral compares `tp_as_number->nb_add` pointers and tests for NULL). Slot functions are Rust
ports of CPython's `slot_*` (`SLOT1BINFULL` reflected-operand logic, `slot_tp_richcompare`,
`slot_sq_item`, …) calling `call::call_slot` on `type(o)`. For **static builtin types** a C call
on an explicit base (`PyFloat_Type.tp_richcompare(a, b)` with `a` a subclass) must run the
builtin's dunder, not the subclass's: generate per-(type, slot) trampolines with const
generics (`extern "C" fn rev_nb_add<const T: u16>(a, b)`), dq's "dedicated bridges"
(192 there). Refresh: `type_modified` hook rewrites the mirror's slot pointers and `tp_flags`
when x2 re-assigns `Type.version` for a slot/flags/bases change.

**`tp_flags`**: `Py_TPFLAGS_{LONG,LIST,TUPLE,BYTES,UNICODE,DICT,BASE_EXC,TYPE}_SUBCLASS` ←
x2 `{INT,LIST,TUPLE,BYTES,STR,DICT,BASE_EXC,TYPE}_SUBCLASS`; `HEAPTYPE`, `BASETYPE`,
`IMMUTABLETYPE`, `READY`, `SEQUENCE`/`MAPPING`, `METHOD_DESCRIPTOR`, `HAVE_GC` (C types as
declared; x2 heap classes always), `MANAGED_DICT`/`MANAGED_WEAKREF` (x2 classes with dict /
weakref), `HAVE_VECTORCALL` (functions, types), `ITEMS_AT_END` never,
`VALID_VERSION_TAG` never (dq `capi_type.c:2961-2970`). These are what the inline
`PyLong_Check`/`PyTuple_Check`/`PyUnicode_Check`/`PyType_Check`/`PyExceptionInstance_Check`
macros read.

### 3.10 Exceptions across the boundary [I]

- C error indicator ≡ x2 pending exception. `PyErr_Occurred()` = static/borrowed type mirror of
  `rt.exception_class()`; `PyErr_SetString/SetObject/Format/SetNone` → `rt.raise_class(...)`
  with lazy args; `PyErr_GetRaisedException/SetRaisedException`, `Fetch/Restore/
  NormalizeException` → `take_exception`/`raise_value` (traceback via the vm traceback type);
  `PyErr_Clear` → `clear_exception`; `ExceptionMatches` → `pending_matches`.
- C → x2: a C function returning NULL/-1 with an exception → `Err(rt.raised())`; NULL without
  exception → `SystemError("<f> returned NULL without setting an exception")`; a result with an
  exception set → `SystemError("<f> returned a result with an exception set")`
  (`_Py_CheckFunctionResult`, dq `capi.h:448-451`).
- x2 → C: an `Err` from any protocol leaves the exception pending and returns NULL/-1.
- `PyErr_NewException(Ex)` → `type(name, bases, dict)`; `PyErr_WarnEx/WarnFormat` →
  `vm.warn`; `PyErr_WriteUnraisable` → `rt.report_unraisable`; `PyErr_CheckSignals` → vm poll
  of pending signals.
- Bytes NUL: x2 `Bytes::size = header + len` (`bytes.rs:25-36`), no terminator guaranteed:
  allocate `len + 1` with a zero byte (objects hook) so `PyBytes_AS_STRING` meets CPython's
  `ob_sval[len] == 0`.

### 3.11 Re-entrancy and `Rt` borrows [I]

- One C API interpreter per process (as dq: the first `VmThread` that loads an extension;
  T1 single thread). capi state hangs off `Rt` via the hook record; exported functions reach
  the runtime through a process-global `*mut Rt` set at capi init (Rt never moves,
  `objects-api.md` §2).
- Rule for every bridge that calls into C (native method/slot trampolines, module init):
  convert its `&mut Rt` to a raw pointer (`let p: *mut Rt = rt;`), call C, and let nested
  exported functions derive `&mut *p`; the outer `&mut Rt` is not used until C returns. That is
  the raw-reborrow pattern (sound under stacked/tree borrows as long as uses do not interleave,
  which a single thread guarantees). Exported functions that need `VmThread` use
  `VmThread::from_rt` (contract vm.md §2).
- objects-api §7 applies unchanged: any C call may run Python and mutate containers;
  bridges re-derive storage after each call; G2: never hold pointers into list/dict buffers
  across C calls. Pointers into an object's own inline storage (str/bytes payloads, tuple
  items) stay valid while the object is held, which the mirror guarantees.
- GC during C code: C locals holding `PyObject*` point at malloc'd mirrors (not scanned, but
  refcounted); interior pointers into x2 payloads (`PyBytes_AS_STRING`) on the native stack
  keep the object alive by themselves (gc.md "Native locals are roots").
- `Py_EnterRecursiveCall` → `rt.check_native_stack`; deep C→Python→C recursion hits x2's
  native-stack budget (6 MiB default) with `RecursionError`.

### 3.12 Variadic C functions from Rust [F]/[I]

[F] `core/src/ffi/va_list.rs` of `nightly-2026-11-08`: `VaList<'a>` is
`#[stable(feature = "c_variadic", since = "1.99.0")]` (lines 221-227); the doc example defines
`unsafe extern "C" fn my_func(count: u32, ap: ...) -> i32` with no feature gate (line 192);
inner layout is `char *` on aarch64 Apple (excluded from the AAPCS struct case, line 42), the
SysV `{gp_offset, fp_offset, overflow_arg_area, reg_save_area}` struct on x86-64 non-Windows
(lines 102-120); `VaArgSafe` covers `i32 u32 i64 u64 isize usize f64 *mut T *const T`
(lines 348-485; `i16/u16/f32` only on targets that do not promote); `VaList` is ABI-compatible
with C `va_list`, `Clone` = `va_copy`. [I] So define `PyArg_ParseTuple(args, fmt, ...)`,
`PyArg_ParseTupleAndKeywords`, `PyArg_UnpackTuple`, `Py_BuildValue`, `PyErr_Format`,
`PyErr_WarnFormat`, `PyUnicode_FromFormat`, `PyObject_CallFunction(ObjArgs)`,
`PyObject_CallMethod(ObjArgs)`, `PyTuple_Pack`, `PyOS_snprintf` directly in Rust, and the
`va_list` forms (`PyArg_VaParseTupleAndKeywords`, `PyUnicode_FromFormatV`, `Py_VaBuildValue`,
`PyOS_vsnprintf` → libc `vsnprintf` with the same `VaList`) taking `VaList<'_>`. C promotions
(char/short → int, float → double) are the caller's; read `i32`/`f64`. The getargs/buildvalue
format engines are Rust ports of CPython's `Python/getargs.c`/`modsupport.c` (dq's C port is
3,697 lines). Fallback if a target lacks support: a C shim via `cc` in `crates/capi/build.rs`.

### 3.13 Exporting ~1,500 symbols from `x2` [I]

- Count: numpy needs 405; dq's headers declare 1,399 `PyAPI_FUNC/DATA` names [M] and `qpy`
  exports 1,666 [M]. Target for Phase 11–12: the numpy + Cython + test-suite set (~700);
  Phase 15: everything in 3.15's `Misc/stable_abi.toml` plus what dq exports.
- Problem: `[profile.release] lto = "fat", codegen-units = 1, panic = "abort"` [F
  `Cargo.toml`]. For a `bin`, rustc's exported-symbol set is just `main`; fat LTO internalizes
  and dead-strips everything else, `#[no_mangle]` included, before the linker's
  `-export_dynamic` can see it.
- Proposal: (1) one source of truth `capi/exports.txt` (sorted, checked against the header
  declarations by `xtask capi-sync --check`); (2) build the `x2` bin with
  `-Zexport-executable-symbols` (nightly flag; makes rustc pass an export list containing
  reachable `#[no_mangle]` items for executables) via `crates/cli/build.rs`
  `cargo:rustc-link-arg-bins` + target rustflags in `.cargo/config.toml`; (3) a generated
  `#[used] static CAPI_KEEP: [*const (); N]` in `crates/capi` referencing every export, so no
  CGU drops one; (4) platform flags: macOS `-Wl,-exported_symbols_list,capi/exports.darwin`
  (leading `_`), Linux `-Wl,--dynamic-list=capi/exports.dynlist`; (5) a gate check
  `nm -gU target/release/x2` ⊇ `exports.txt`. Extensions link with
  `-bundle -undefined dynamic_lookup` (macOS) / `-shared` without `-lpython` (Linux).
- Fallback (if the flag misbehaves under fat LTO): move `vm`+`builtins`+`capi` into a
  `cdylib` `libx2` (cdylibs export `#[no_mangle] pub extern "C"` items by design, LTO stays
  inside the dylib) and make `x2` a 30-line launcher calling `x2_main(argc, argv)`; costs one
  dylib load at startup and gives an embedding library for free. Both paths keep
  `-undefined dynamic_lookup` resolution working (macOS flat lookup at bind time finds symbols
  in the main executable or a loaded dylib).

---

## 4. Build and packaging

### 4.1 What x2 must report [I]

| Item | Value (macOS arm64 / Linux x86-64) |
|---|---|
| `sys.implementation.name` | `x2` (already) |
| `sys.implementation.cache_tag` | `x2-315` since ADR 0079 (`marshal` writes x2 code objects, so importlib's `.pyc` path works); setuptools' `install_lib` needs no patch |
| `sys.implementation._multiarch` | `darwin` / `x86_64-linux-gnu` (today Linux reports `linux`, `sys.rs:1597-1605`: fix) |
| `sys.version_info`, `hexversion` | 3.15.2 (E1) |
| `sys.abi_info` (3.15) | `pointer_bits=64, free_threaded=False, debug=False, byteorder='little'` |
| `_imp.extension_suffixes()` / `importlib.machinery.EXTENSION_SUFFIXES` | `['.x2-315-darwin.so']` / `['.x2-315-x86_64-linux-gnu.so']`; later + `.abi3.so`, `.abi3t.so` (+ `-<multiarch>` forms) |
| `_sysconfigdata__darwin_darwin` / `__linux_x86_64-linux-gnu` (`sys._multiarch`-named, native module) | `EXT_SUFFIX=.x2-315-<ma>.so`, `SOABI=x2-315-<ma>`, `SOABI_PLATFORM=<ma>`, `MULTIARCH=<ma>`, `SHLIB_SUFFIX=.so`, `INCLUDEPY=<prefix>/capi/include`, `LIBPYTHON=''`, `LDLIBRARY=''`, `LIBDIR=<prefix>/lib`, `LDSHARED=BLDSHARED=cc -bundle -undefined dynamic_lookup` / `cc -shared`, `LDCXXSHARED`, `CC`, `CXX`, `CCSHARED=-fPIC`, `CFLAGS=''`, `AR=ar`, `ARFLAGS=rcs`, `VERSION=3.15`, `ABIFLAGS=''`, `MACHDEP`, `Py_ENABLE_SHARED=0`, `Py_GIL_DISABLED=0`, `Py_DEBUG=0`, `WITH_PYMALLOC=0`, `HAVE_FORK=1` (dq list, `mod_types.c:124-175`) |
| `sysconfig.get_paths()['include'/'platinclude']` | `<prefix>/capi/include` (scheme `posix_prefix` → `{installed_base}/include/python3.15` must be overridden: install headers at `<prefix>/include/python3.15` instead, simplest) |
| `packaging.tags` (meson-python wheel tag) | interpreter `x2315`, abi `x2_315_<ma>` from SOABI → `numpy-…-x2315-x2_315_darwin-macosx_14_0_arm64.whl` [I, by analogy with dq's `quickpy315-quickpy_315_*`] |
| `ExtensionFileLoader` for `.cpython-315-*.so` | rejecting loader after source/bytecode loaders, `ImportError` naming the tag (E6, dq `capi_dynload.c:82-93`) |

### 4.2 `tools/build_numpy.sh` for x2 [I]

```
HOST=python3.15 (host CPython)          X2=target/release/x2
1. host:  download numpy-2.5.x sdist (urllib); venv hvenv: cython==3.3.x, ninja, meson-python,
          pyproject-metadata, packaging, installer (pure Python; copied onto x2's path)
2. host:  meson wrapper   bin/meson → exec $HOST $SRC/vendored-meson/meson/meson.py "$@"
3. x2:   build the wheel without pip:
          $X2 -c 'import mesonpy; mesonpy.build_wheel("dist", {"build-dir": "build",
                   "setup-args": ["-Dblas=accelerate","-Dlapack=accelerate"]})'
          with PYTHONPATH=<hvenv site-packages for mesonpy/pyproject_metadata/packaging>,
          PATH=bin:$PATH, MESON=bin/meson
          → meson (host) configures with native file python=$X2: meson's python module runs
            $X2 on mesonbuild/scripts/python_info.py (sysconfig, paths, EXT_SUFFIX, LIMITED_API
            suffix); numpy's custom targets run under $X2 (`py.full_path()`):
            generate_umath.py, generate_numpy_api.py/genapi.py (hashlib md5), process_src_template
            (tempita), _build_utils; Cython (host, via PATH) generates C; ninja (host) compiles
            with cc against capi/include, links -bundle -undefined dynamic_lookup.
4. x2:   python -m installer dist/numpy-*.whl --destdir/prefix=<x2 site-packages>
          (installer does not check tags; no pip, venv, ssl or threads needed)
5. x2:   smoke: tests/numpy/smoke.py vs host CPython + PyPI wheel; NUMPY_TESTS=1 → pytest
          (pure wheels pytest, hypothesis installed the same way) on the subsets of §5.4
```

Linux x86-64: `-Dallow-noblas=true` (numpy's bundled lapack_lite) or OpenBLAS via pkg-config.
Who runs what (dq precedent, `build_numpy.sh:10-21`): everything that only generates or
compiles may use the host; everything that asks "what is the target interpreter" must be x2
(meson-python's tag computation, meson's python introspection, numpy's generators that import
numpy build helpers).

### 4.3 What x2 lacks and what numpy needs [I]

| Missing | Needed for numpy path? |
|---|---|
| OS threads (`start_new_thread` raises) | No for build (meson on host; mesonpy/installer don't start threads) and import. numpy tests using `threading.Thread` (`run_threaded`, thread-safety tests) fail → list in `docs/numpy-status.md`. pytest/hypothesis only use `threading.local`/locks [I]. |
| `_ctypes` | No: numpy imports it inside `try` (`_core/_internal.py`, `ctypeslib`); ctypes tests skip. Pillow's macOS wheel tagging needed `--plat-name` because of it (dq). |
| `_ssl` | No: downloads by host python. |
| `_bz2`, `_lzma`, `_sqlite3` | No (`lib/_datasource` imports bz2/lzma lazily; hypothesis uses a directory database). |
| `_datetime` / datetime C API | **Yes**: numpy's datetime64 conversions use `PyDateTime_IMPORT` (capsule `datetime.datetime_CAPI`) and `PyDateTime_GET_*` macros (struct reads). Option (a), recommended: build CPython 3.15.2 `Modules/_datetimemodule.c` (+`clinic/`) against `capi/include` as `lib-dynload/_datetime.x2-315-<ma>.so` (xtask, system cc), so `datetime.py`'s `from _datetime import *` picks it up — exact CPython semantics and layout, and a strong C API test. Option (b): call-only `datetime.h` + Rust capsule over `_pydatetime` (no C toolchain at x2 build, slower, breaks third-party struct access). |
| `venv`/`ensurepip`/`pip` | Not needed with §4.2 (installer). Phase 15 for abi3 wheels; pip's vendored `packaging.tags` will need dq's patch for `x2` (`pylib_sync.py:86-125`). |
| `cache_tag` None | Resolved by ADR 0079 (`x2-315`); it affected setuptools only (Pillow/Cython-setuptools builds), not meson-python. |
| `subprocess` | meson-python spawns meson/ninja: needs `_posixsubprocess` (present). |

---

## 5. Slicing proposal

### 5.1 numpy symbol inventory by area [M] (`scratch/numpy-imports.txt`)

| Area | Count (priv.) | Notable symbols |
|---|---|---|
| errors/warnings | 59 (1) | 32 `PyExc_*`, `PyErr_Format/SetString/Occurred/Fetch/Restore/Get|SetRaisedException/WarnEx/WarnFormat/WriteUnraisable/NewException/CheckSignals`, `PyException_Set{Cause,Context,Traceback}`, `PyTraceBack_Here`, `_PyErr_BadInternalCall` |
| object/abstract/call | 49 (4) | `PyObject_{Call,CallFunction,CallMethod,CallObject,CallOneArg,Vectorcall,VectorcallDict,VectorcallMethod,GetAttr(String),GetOptionalAttr,SetAttr,GenericGetAttr,RichCompare(Bool),Hash,IsInstance,IsSubclass,IsTrue,Repr,Str,Format,GetIter,SelfIter,LengthHint,Print,AsFileDescriptor,ClearManagedDict,VisitManagedDict}`, `PyCallable_Check`, `_Py_Dealloc`, `_Py_HashDouble`, `_Py_NoneStruct`, `_Py_NotImplementedStruct` |
| unicode/codecs | 44 (9) | `PyUnicode_{AsUTF8(AndSize),AsUCS4(Copy),FromString(AndSize),FromKindAndData,FromFormat,FromOrdinal,New,Concat,Join,Compare,Equal,InternFromString,AsASCIIString,AsLatin1String,AsEncodedString,DecodeUTF8,FindChar,CopyCharacters,Resize}`, `_PyUnicode_Is*` ×8, `_Py_ascii_whitespace` |
| number | 30 (0) | `PyNumber_*` incl. in-place, `PyIndex_Check`, `PyNumber_AsSsize_t` |
| long/bool | 28 (3) | `PyLong_{As*,From*,AsLongAndOverflow,IsZero}`, `PyBool_FromLong`, `_PyLong_Copy`, `_Py_True/FalseStruct` |
| dict/set/frozendict | 28 (2) | `PyDict_{GetItemRef,GetItemWithError,Next,Pop,SetDefault,Merge,Update,Copy,…}`, `PyFrozenDict_New/Type` (3.15), `_PyDict_GetItem_KnownHash`, `_PyDict_NewPresized` |
| sequence/mapping/iter/slice | 22 (1) | `PySequence_{Fast,Tuple,List,GetItem,Contains,…}`, `PyIter_Next`, `PySlice_{New,Unpack,AdjustIndices}`, `PyMapping_GetItemString`, `_Py_EllipsisObject` |
| type/descr/method | 18 (1) | `PyType_{Ready,FromMetaclass,IsSubtype,GetFlags,Modified}`, `_PyType_Lookup`, `PyCMethod_New`, `PyMethod_New`, `PyDictProxy_New`, `PyVectorcall_Call`, descriptor types |
| GIL/thread state/mutex/context | 16 (0) | `PyEval_Save/RestoreThread`, `PyGILState_Ensure/Release`, `PyMutex_Lock/Unlock`, `PyThreadState_Get(Unchecked)/GetFrame`, `PyThread_allocate/free_lock`, `PyContextVar_New/Get/Set`, `PyInterpreterState_Main/GetID` |
| GC/object allocation | 16 (4) | `PyObject_GC_{Track,UnTrack,Del,IsFinalized}`, `_PyObject_{New,NewVar,GC_New}`, `PyObject_Init(Var)`, `PyType_GenericNew`, `PyObject_ClearWeakRefs`, `PyObject_GenericGet/SetDict`, `_PyObject_GetDictPtr`, `PyGC_Enable/Disable` |
| tuple/list | 15 (0) | `PyTuple_{New,Pack,FromArray(3.15),GetItem,SetItem,GetSlice,Size}`, `PyList_{New,Append,GetItem,SetSlice,AsTuple,Size}` |
| memory/tracemalloc | 12 (0) | `PyMem_(Raw)Malloc/Calloc/Realloc/Free`, `PyObject_Malloc/Free`, `PyTraceMalloc_Track/Untrack` |
| module/import/sys | 12 (0) | `PyModuleDef_Init`, `PyModule_Create2`, `PyModule_GetDict/GetName/NewObject`, `PyImport_{Import,ImportModule,ImportModuleLevelObject,AddModuleRef,GetModule,GetModuleDict}`, `PySys_GetObject` |
| float/complex | 11 (0) | `PyFloat_{AsDouble,FromDouble,FromString}`, `PyComplex_*`, `PyOS_string_to_double` |
| arg parsing/modsupport | 9 (0) | `PyArg_{ParseTuple,ParseTupleAndKeywords,VaParseTupleAndKeywords,UnpackTuple,ValidateKeywordArguments}`, `Py_BuildValue`, `PyModule_Add{Object,IntConstant,StringConstant}` |
| capsule | 9 (0) | `PyCapsule_*` incl. `Import`, `PyCapsule_Type` |
| misc | 9 (1) | `PyOS_snprintf/strtol/strtoul`, `PyUnstable_Object_{EnableDeferredRefcount,IsUniquelyReferenced,IsUniqueReferencedTemporary}`, `Py_GenericAlias`, `Py_Version`, `_Py_FatalErrorFunc` |
| bytes/bytearray | 7 (0) | `PyBytes_{AsString(AndSize),FromString(AndSize),Size}`, types |
| eval/frame/code | 6 (0) | `PyCode_NewEmpty`, `PyFrame_New`, `PyUnstable_Code_NewWithPosOnlyArgs` (Cython tracebacks), `PyEval_GetBuiltins`, `Py_Enter/LeaveRecursiveCall` |
| buffer/memoryview | 5 (0) | `PyObject_GetBuffer/CheckBuffer`, `PyBuffer_Release`, `PyMemoryView_FromObject/Type` |
| **total** | **405 (26)** | 329 from hand-written C modules; 76 only from Cython `random/*` (CPython mode: `PyCode_NewEmpty`, `PyFrame_New`, `PyTraceBack_Here`, `PyThreadState_GetFrame`, `_PyDict_GetItem_KnownHash`, `_PyObject_GetDictPtr`, `_PyType_Lookup`, `PyUnicode_New/Resize/CopyCharacters`, …) |

Private `_Py*` (26): `_PyDict_GetItem_KnownHash _PyDict_NewPresized _PyErr_BadInternalCall
_PyLong_Copy _PyObject_GC_New _PyObject_GetDictPtr _PyObject_New _PyObject_NewVar _PyType_Lookup
_PyUnicode_Is{Alpha,DecimalDigit,Digit,Lowercase,Numeric,Titlecase,Uppercase,Whitespace}
_Py_Dealloc _Py_EllipsisObject _Py_FalseStruct _Py_FatalErrorFunc _Py_HashDouble _Py_NoneStruct
_Py_NotImplementedStruct _Py_TrueStruct _Py_ascii_whitespace`.

**Header-only surface numpy's sources use that never appears in `nm`** [I, from the
non-limited API]: refcount `Py_INCREF/DECREF/XINCREF/XDECREF/CLEAR/SETREF/XSETREF/NewRef/
XNewRef/REFCNT`, `Py_RETURN_NONE/TRUE/FALSE/NOTIMPLEMENTED`, `Py_None/True/False/Ellipsis/
NotImplemented` (address of data symbols); `Py_TYPE`, `Py_IS_TYPE`, `Py_SET_TYPE` (numpy sets the
metaclass of the static `PyArrayDescr_Type` before readying), `Py_SIZE`, `Py_SET_SIZE`;
type checks through `tp_flags`: `PyLong_Check(Exact)`, `PyFloat_Check(Exact)`,
`PyComplex_Check(Exact)`, `PyBool_Check`, `PyTuple_Check(Exact)`, `PyList_Check(Exact)`,
`PyDict_Check(Exact)`, `PyUnicode_Check(Exact)`, `PyBytes_Check(Exact)`, `PyType_Check`,
`PySlice_Check`, `PyMemoryView_Check`, `PyCapsule_CheckExact`, `PyExceptionInstance_Check`,
`PyObject_TypeCheck` (→ `PyType_IsSubtype`), `PyType_HasFeature`; concrete readers
`PyTuple_GET_ITEM/SET_ITEM/GET_SIZE`, `PyList_GET_ITEM/SET_ITEM/GET_SIZE`,
`PySequence_Fast_ITEMS/GET_ITEM/GET_SIZE`, `PyFloat_AS_DOUBLE`, `PyBytes_AS_STRING/GET_SIZE`,
`PyByteArray_AS_STRING`, `PyUnicode_GET_LENGTH/KIND/DATA/READ/READ_CHAR/IS_ASCII`,
`PyDict_GET_SIZE`, `Py_UNICODE_ISSPACE/ISDIGIT/…` (→ `_PyUnicode_Is*`, `_Py_ascii_whitespace`);
struct reads `PyTypeObject.tp_name/tp_basicsize/tp_itemsize/tp_flags/tp_base/tp_dict/
tp_as_number->nb_*/tp_as_mapping/tp_as_buffer/tp_richcompare/tp_alloc/tp_free/tp_dealloc/
tp_hash/tp_str/tp_repr` and *writes* to static types before `PyType_Ready` (`tp_base`,
`tp_bases` for dual inheritance `float64(floating, float)`, `tp_alloc = gentype_alloc`,
`tp_hash`, `tp_new`, `tp_dict`), `_PyObject_VAR_SIZE`/`_PyObject_SIZE`,
`PyObject_HEAD_INIT`/`PyVarObject_HEAD_INIT` (static types, static `PyArray_Descr`s,
`_PyArrayScalar_BoolValues`), `PyModuleDef_HEAD_INIT`, `METH_*`, `Py_T_*`/`T_*` member types,
`PyBUF_*` and `Py_buffer` fields, `Py_VISIT` in `tp_traverse`, `Py_BEGIN/END_ALLOW_THREADS`;
datetime: `PyDateTime_IMPORT`, `PyDateTime_Check(Exact)`, `PyDate_Check`, `PyDelta_Check`,
`PyDateTime_GET_YEAR/MONTH/DAY`, `PyDateTime_DATE_GET_HOUR/MINUTE/SECOND/MICROSECOND/FOLD/
TZINFO`, `PyDateTime_DELTA_GET_DAYS/SECONDS/MICROSECONDS`, `PyDateTimeAPI->…` constructors;
descriptors `PyDescr_NAME/TYPE` and `PyCFunction_GET_*` mostly from Cython CPython mode.
numpy's C++ translation units (npysort, stringdtype, highway SIMD) include `Python.h` too:
headers must stay valid C++17.

### 5.2 `crates/capi` layout and owners (≈12 engineers, disjoint files) [I]

Wave 0 (2 engineers, blocking, ~1 week): `docs/contracts/capi.md` (mirror API, crossing
functions, pin keys, error rules, naming), `crates/capi/src/ffi/` (`#[repr(C)]` mirrors of every
kept struct, with layout tests against a C probe compiled from `capi/include`), `capi/include`
import + `pyconfig.h` + PATCHES skeleton, objects/vm hooks (§5.3), an empty `create_dynamic`
that loads a `PyInit_` returning a module. Then Wave 1 in parallel:

| Owner | Files | numpy symbols | Scope |
|---|---|---|---|
| W1 mirror core | `mirror.rs`, `pins.rs`, `refcnt.rs`, `gc_hooks.rs`, `statics.rs` (singletons, small ints) | ~10 + every crossing | heads, table, `to_c`/`to_value`, `_Py_Dealloc`, report/sweep/service, drain list |
| W2 memory/alloc/GC API | `alloc.rs`, `mem.rs`, `tracemalloc.rs` | 28 (memory 12 + GC/alloc 16) | `PyObject_Malloc` RAW blocks, `PyObject_Init(Var)` kind by best base, `_PyObject_New*`, `PyObject_GC_*`, `PyType_GenericAlloc/New`, external-bytes accounting |
| W3 type objects | `types/ready.rs`, `types/spec.rs`, `types/flags.rs`, `types/builtin_statics.rs` | 18 | `PyType_Ready/FromSpec*/FromMetaclass`, static builtin and exception `PyTypeObject`s, `tp_flags`, type mirrors, `PyType_Modified` |
| W4 slot bridges | `types/slots_fwd.rs`, `types/slots_rev.rs`, `types/slotdefs.rs` (generated) | (dispatch for all) | wrappers C slot→dunder, CPython `slot_*` ports, dedicated const-generic bridges |
| W5 descriptors & callables | `descr.rs`, `cfunction.rs`, `call.rs` | ~12 | `PyMethodDef/GetSetDef/MemberDef` → x2 descriptors, `PyCFunction_New*`, `PyCMethod_New`, `PyMethod_New`, vectorcall both ways, `_Py_CheckFunctionResult` |
| W6 modules/import/dynload | `module.rs`, `dynload.rs`, `import.rs`, `sys.rs`; `builtins/stdlib/imp.rs` additions | 12 + `PyCapsule_Import` path | `create_dynamic/exec_dynamic`, single/multi-phase, PEP 793, module state, suffixes, rejecting loader |
| W7 errors | `errors.rs`, `exceptions.rs`, `warnings.rs` | 59 | indicator mapping, `PyExc_*` data, `PyErr_NewException`, traceback API |
| W8 args & formatting | `getargs.rs`, `buildvalue.rs`, `format.rs` (`FromFormat`, `PyOS_snprintf`) | 9 + variadic `Call*` | Rust ports with `VaList` |
| W9 object/abstract | `object.rs`, `abstract_.rs` (sequence, mapping, iter) | 49 + 22 | attribute, compare, hash, repr, `PyObject_Call*` (non-variadic), `PySequence_*`, `PyMapping_*`, `PyIter_*`, `PySlice_*` |
| W10 numbers | `number.rs`, `long.rs`, `float.rs`, `complex.rs`, `bool.rs` | 30 + 28 + 11 = 69 | `PyNumber_*`, `PyLong_*` (int ↔ immediate/BigInt), float/complex mirrors with `ob_fval`/`cval`, C-primary float/complex subtypes |
| W11 containers | `tuple.rs`, `list.rs`, `dict.rs` (`dict::next_item`, `lookup_known_hash` exist), `set.rs`, `frozendict.rs` | 15 + 28 = 43 | concrete APIs, `GET_ITEM`/`SET_ITEM` calls, pins, live size, C-primary tuples |
| W12 text & buffers | `unicode.rs`, `codecs.rs`, `bytes.rs`, `bytearray.rs`, `buffer.rs`, `memoryview.rs`, `capsule.rs` | 44 + 7 + 5 + 9 = 65 | zero-copy `PyUnicode_DATA`, UTF-8 cache, bytes in place, `Py_buffer` export/import leases, capsules |
| W13 runtime services | `runtime.rs` (tstate/GIL stubs, `PyMutex`, `PyThread_*` locks, contextvars, `PyEval_*`, code/frame stubs, recursion, `Py_Version`, `PyOS_*`, `PyUnstable_Object_*`) | 16 + 6 + 9 = 31 | T1 single-thread implementations |
| W14 headers/build/tests | `capi/include` + PATCHES + xtask `capi-sync`, `_sysconfigdata`, `sys.abi_info`, exports list + link flags, `capi/tests/*.c` harness, `tools/build_numpy.sh`, `_datetime` build | — | §2, §4, §5.4 |

(W1–W2 and W3–W5 may merge if only 12 people: W1+W2, W4+W5.) Every file is owned by one
engineer; the shared contract is `docs/contracts/capi.md` (Wave 0). Phase 12 additions after
M2: Cython-driven private APIs (Cython limited mode list), numpy-specific behaviours (§1.7 list),
datetime.

### 5.3 Hooks outside `crates/capi` (orchestrator-owned edits) [I]

- `crates/abi`: `ObjKind::CObject = 31` (+ `ALL`); nothing else.
- `crates/gc`: none for v1; v2 fixpoint marking callback (§3.4/§3.8).
- `crates/objects`: `CapiHooks` record + calls in `report_roots`/`sweep_weak`/type-modified/
  `set_ty`; `MethodDef.data` + `NativeFn::Foreign`; `typeops::new_foreign_type`;
  `CObject` family registration + layout rules (§14.5 payload identity: C layout base);
  `buffer` raw export lease (`acquire_raw/release_raw`, the `BufferView` guard borrows `Rt` and
  cannot live across C calls); bytes allocation with a trailing NUL; `bytes::new_uninit_type`
  and `string` accessors for zero-copy `PyUnicode_DATA`/kind/ascii; float subclass storage
  getter/setter; dict-pointer accessor hook for CObject types with `tp_dictoffset`.
- `crates/vm`: native-call bridge marks C depth (drain list at outermost return); poll service
  calls `CapiHooks::service`; `collection_finished` requests `POLL_WEAKREF` when capi queues are
  non-empty; frame/traceback accessors for `PyTraceBack_Here`, `PyEval_GetGlobals/Builtins/
  Locals`, `PyThreadState_GetFrame` (Cython CPython-mode only: low priority).
- `crates/builtins`: `_imp.create_dynamic/exec_dynamic/extension_suffixes`, `sys.abi_info`,
  `_sysconfigdata__*` native module, `_multiarch` for Linux, `gc.collect()` → service.
- `crates/cli`/`.cargo/config.toml`: export flags (§3.13).

### 5.4 Test strategy [I]

- **Oracle C extensions** `capi/tests/*.c` (W14 harness, each owner adds cases): compiled twice
  by xtask with the system `cc` — against `capi/include` with `-bundle -undefined
  dynamic_lookup` → `.x2-315-<ma>.so`, and against host CPython 3.15
  (`python3.15-config --includes`) → `.cpython-315-darwin.so` — then
  `capi/tests/run_*.py` runs under x2 and under CPython and the outputs must be byte-identical.
  Cases: every `METH_*` kind, getset/member types, static and heap types with
  number/sequence/mapping/buffer/iter/call/richcompare/getattro slots, C subclass of
  `float/complex/str/bytes/tuple/dict`, Python subclass of a C type overriding dunders (both
  directions), exceptions crossing (NULL without error, result with error), capsules, module
  state (multi-phase, single-phase, PEP 793), borrowed-reference survival (store-then-DECREF
  pattern), weakrefs to C objects, `tp_finalize` ordering, every variadic function with every
  format unit. All suites also under `--gc-stress` and `--gc-verify`.
- **CPython's own test modules** later (dq precedent, `Makefile:1029-1075`): `_testlimitedcapi`
  (as abi3), `_testcapi` with a compile-out patch, `_testmultiphase`, `_testsinglephase`; run
  the corresponding `Lib/test` files (test_capi subsets).
- **Layout tests**: a C probe printing `offsetof/sizeof` of every kept struct vs the Rust
  `ffi` structs.
- **Cython**: hello world (`cdef` function, `cdef class` with `__dealloc__`, exceptions,
  generators, typed memoryviews over `array.array`/bytes) built by host Cython, compared to
  CPython.
- **numpy**: `tests/numpy/smoke.py` (creation, arithmetic, ufuncs, broadcasting, indexing,
  dtype conversion incl. float64/complex128/str_/bytes_ scalars, datetime64 ↔ datetime, linalg,
  random, printing) vs CPython 3.15 + the PyPI wheel; `numpy.test()` subsets `_core`, `lib`,
  `linalg`, `random`, `fft` (dq: test_multiarray, test_umath, test_numeric, test_linalg,
  test_random), failures listed in `docs/numpy-status.md`. Expected classes: resize refcheck,
  threads, ctypes, tracemalloc domain tests, `__del__` timing, identity of crossed floats.

### 5.5 Milestones and gates [I]

| M | Content | Gate (measurable) |
|---|---|---|
| M1 | mirror core, alloc, types (static + spec), forward/reverse slots for number/sequence/mapping/repr/hash/iter, descriptors, errors, getargs/buildvalue, module init (single, multi, PEP 793), dynload, `_sysconfigdata`, exports | `capi/tests` suite (≥ 40 cases: function of each `METH_*`, a static and a heap type with slots, subclasses both ways, exceptions, capsule, module state) identical to CPython; green under `--gc-stress`/`--gc-verify`; `nm` export check; gates 0–10 unaffected (= Gate 11) |
| M2 | Cython limited-mode needs (heap types from metaclass, module state, `PyCode`/traceback via Python API, vectorcall, `PyUnicode_*`), `PyCMethod`, `PyFrozenDict` | Cython hello-world + 10 Cython test modules match CPython; `numpy.random`'s `.pyx` files compile and import standalone |
| M3 | numpy build (`tools/build_numpy.sh`), C float/complex/str/bytes subclasses, dual inheritance best-base rule, buffers, `PyTraceMalloc_Track` accounting, `_datetime` from CPython C, numpy accommodations of §1.7 | `import numpy` works; `tests/numpy/smoke.py` output identical to CPython 3.15 + PyPI wheel; no crash under `--gc-verify` on the smoke test |
| M4 | numpy test subsets | `_core`, `lib`, `linalg`, `random`, `fft` run to completion; pass rate ≥ 99% on test_multiarray/test_umath/test_numeric/test_linalg/test_random (dq reached 99.99–100%); every failure explained in `docs/numpy-status.md` (= Gate 12) |
| M5 | Tier B: stable-ABI completeness (`Misc/stable_abi.toml`), `abi3`/`abi3t` suffixes and `Py_mod_abi` check, opaque `PyObject` (`_Py_OPAQUE_PYOBJECT`) path, pip/venv with the `packaging.tags` patch | 13-wheel smoke suite (dq `tests/py/abi3/run.sh` list) identical to CPython; `_testlimitedcapi` subset |

---

## 6. Open risks [I]

- `-Zexport-executable-symbols` under fat LTO is unverified (no builds allowed): W14's first
  task is a 10-symbol `nm` spike; cdylib fallback (§3.13).
- O(mirrors) root scan per collection; per-argument hash probe Value→`PyObject*` (cache via a
  header `aux` index only after an objects decision: `Instance` uses `aux`).
- Slotdefs + reverse bridges are the largest piece (dq: 7,234 lines); share `slotdefs.rs`.
- E1 dependency: everything assumes `sys.version_info == 3.15.2`; numpy's meson checks the
  interpreter version against its `requires-python`.
