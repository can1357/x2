# The `capi` crate: the CPython 3.15 C API contract

Frozen interface of `crates/capi` (PLAN-2.md Phases 11–12, decisions E2–E6, T1). Design and
rationale: `docs/design/capi-study.md`. Authority: CPython 3.15.2 > PLAN-2.md > this file.
Every owner of a `crates/capi` file reads §1–§8 before writing code; the per-area reading list
is §16. Changes to this file go through the core owner (CapiStudy) and, when they change a
frozen item, an ADR. Numbers: 0050–0053 core, 0054 memory/alloc (W2), 0055–0057
headers/build (Tools), 0058 containers (W11), 0059 callables (W5), 0070 text/buffers (W12), 0071 runtime (W13), 0072 type bridge (W3);
further C API ADRs take the next free number after 0072 and tell Main.

Contents

1. Crate layout and ownership
2. Conventions for every file
3. The C API interpreter, runtime access and call scopes
4. Object representation: heads, flags, kinds, statics, bindings
5. Crossings: Value ↔ `PyObject*`
6. Reference-count rules
7. The error bridge
8. The type bridge
9. Extension instances (`CObject`)
10. Collector hooks
11. Memory
12. Symbol export
13. Variadic functions
14. Threads (T1)
15. Deviations from CPython
16. Wave-1 areas: files, symbols, required reading
17. Follow-up hooks outside the crate
18. Tests

---

## 1. Crate layout and ownership

One owner per file. Nobody edits another owner's file; ask its owner (`write agent://<Name>`).
Owner tags: **Core** = CapiStudy, **Tools** = headers/build owner, **W2…W13** = Wave-1
engineers (§16).

```
crates/capi/src/
  lib.rs              Core   module tree, CapiState, init, rt()/vm(), CallScope, fatal()
  ffi/                Core   #[repr(C)] CPython structs and constants (ffi::PyObject, …)
  mirror.rs           Core   heads, kinds, bindings, crossings, KindOps registry, drain list
  pins.rs             Core   borrowed-reference pins
  refcnt.rs           Core   Py_IncRef/Py_DecRef/_Py_Dealloc/Py_REFCNT/Py_SIZE/…, immortality
  statics.rs          Core   None/True/False/Ellipsis/NotImplemented, small ints, Py_GetConstant
  gc_hooks.rs         Core   report/sweep/service/finalize (the CapiHooks implementation)
  dynload.rs          Tools  _imp.create_dynamic/exec_dynamic, suffix policy, PyInit/PyModExport
  sysconfig.rs        Tools  _sysconfigdata data
  exports.rs          Tools  generated keep-table of every exported symbol
  alloc.rs mem.rs tracemalloc.rs                         W2
  types/{mod,ready,spec,flags,builtin,mirror}.rs         W3
  types/{slotdefs,slots_fwd,slots_rev}.rs                W4
  descr.rs cfunction.rs call.rs                          W5
  module.rs import.rs sys.rs                             W6
  errors.rs exceptions.rs warnings.rs traceback.rs       W7
  getargs.rs buildvalue.rs format.rs                     W8
  object.rs abstract_.rs slice.rs                        W9
  number.rs long.rs float.rs complex.rs boolobject.rs    W10
  tuple.rs list.rs dict.rs set.rs cell.rs                W11
  unicode.rs codecs.rs bytes.rs bytearray.rs buffer.rs memoryview.rs capsule.rs   W12
  runtime.rs context.rs eval.rs pyos.rs monitoring.rs    W13
capi/include/**, capi/PATCHES, capi/README.md, capi/tests/**   Tools (capi/tests/layout_probe.* : Core)
crates/capi/tests/*.rs   each owner adds `<area>.rs`; layout.rs is Core
```

`lib.rs` declares every module; a Wave-1 owner whose file lands sends Core the `mod` line and
its `init` call (§3.2). Each module is `pub(crate)` unless another crate needs it (only
`capi::init`, `capi::ffi` and `capi::CapiState` are public outside the crate).

## 2. Conventions for every file

- **Exported functions** are written
  `#[unsafe(no_mangle)] pub unsafe extern "C" fn PyList_Append(list: *mut PyObject, item: *mut PyObject) -> c_int`
  with the exact C name and the exact C signature of the 3.15.2 header (Tools' patched header
  where it differs; the `_PyX2_*` functions of §16). Each starts with
  `// SAFETY:`-justified `let rt = unsafe { crate::rt() };` (§3.3). Docs: one sentence naming the
  CPython function and the x2 behaviour (`/// PyList_Append: appends item (borrowed); 0 or -1.`).
- **Exported data** is `#[unsafe(no_mangle)] pub static mut PyFloat_Type: PyTypeObject = …;`
  (statics) or `pub static mut PyExc_TypeError: *mut PyObject = null_mut();` (pointers filled by
  the owner's `init`). Never `pub static` with interior mutability wrappers: C writes them.
- **Lints in this crate**: C names need `#![expect(non_snake_case, non_upper_case_globals,
  reason = "CPython C API names")]` at the top of each file that defines such names (only the
  lints that fire in that file). Every `unsafe` block has `// SAFETY:`. No `#[allow]`.
- **Never panic across `extern "C"`.** A panic inside an `extern "C"` function aborts the
  process (Rust's `"C"` ABI is non-unwinding); there is no `catch_unwind`. Therefore: user input
  and bad arguments raise Python exceptions (`SystemError` "bad argument to internal function"
  for NULL where CPython raises it, `TypeError` where CPython does); internal invariant
  violations call `crate::fatal("…")`, which prints `Fatal Python error: <msg>` and aborts like
  `Py_FatalError`. No `unwrap`/`expect`/indexing that can panic on C-supplied data.
- **Re-entrancy (objects-api §7)**: every call into x2 (`attribute::getattr`, `call::call`,
  any protocol) may run Python, which may call back into C. After such a call, re-derive every
  pointer into a resizable buffer; never hold a `&`/`&mut` into x2 storage across it. Pointers
  into an object's own inline storage (str/bytes payload, tuple items, `PyTupleObject.ob_item`
  of a mirror) stay valid while the object is held.
- **GC rules G1–G4**: a `Value` in Rust heap memory across an allocation must be rooted
  (`abi::RootRange`, `abi::rooted`) or live in `CapiState::roots` (§3.1). `PyObject*`
  held by C are not roots by themselves: the referenced mirror's `ob_refcnt > 0` is (§10).
- **No allocation of C objects outside `mirror`/`alloc`**: every runtime-allocated `PyObject`
  comes from `mirror::alloc_object` (§4.6) so it has a head.
- **Names of internal helpers**: snake_case in the owning module (`tuple::item_mirror`); public
  within the crate as `pub(crate)`. Helpers exported to C but private to x2 are `_PyX2_*`.

## 3. The C API interpreter, runtime access and call scopes

### 3.1 State

Every interpreter that calls `capi::init` gets a binding (`binding.rs`, ADR 0113) holding its
own `CapiState`, runtime-area state and per-interpreter copies of the static C memory that
holds interpreter-specific contents (*regions*: the static type objects, the `PyExc_*`
pointers, the `datetime` C API table, the extensions' `_PyArg_Parser`s, and — per ADR 0205 —
the writable static data sections of multi-phase extension images promoted in non-checking
subinterpreters; registered with `binding::region`/`static_type` before the first write or
promoted from `image.rs`'s `dlopen`-time snapshot). From the second binding of the process on
(or on the first promoted image), binding joins the interpreter's GIL (and the second binding
the first one's) to the process's C API lock, so only one bound interpreter runs at a time;
when the lock passes to another binding, the regions are swapped and the globals below are
republished. When C code inside a promoted per-binding image releases the GIL
(`PyEval_SaveThread` / `PyEval_ReleaseThread` / `PyEval_ReleaseLock` / `PyThreadState_Swap`),
the C API lock is pinned to that binding until restore (`Gil::pin_joined`/`unpin_joined`),
blocking other bindings from swapping regions while allowing sibling threads of the same
binding (including `PyGILState_Ensure`). `crate::state()` returns the active binding's
`CapiState` (Core-owned struct, fields documented in `lib.rs`); `GilShared` values are per
binding:

| Field | Owner | Meaning |
|---|---|---|
| `bindings` | Core | x2 object address → its C object (§4.5) |
| `release` | Core | mirrors/blocks whose x2 object died, released at the next service (§10) |
| `roots: Vec<Value>` | Core (API for all) | strong roots reported to the collector: static C types' x2 types, companions of statically allocated C instances, module-state objects. `crate::add_root(v)` appends (never removed in v1). |
| `kind_ops` | Core | `[Option<&'static KindOps>; MirrorKind::COUNT]` (§4.4) |
| `type_to_c` | W3 registers | `Option<TypeToC>` used by `mirror` for every `ob_type` (§8) |

### 3.2 Initialisation

`pub fn capi::init(vm: &mut VmThread) -> PyResult<()>` — idempotent for a bound `VmThread`,
binds any interpreter (main or sub). Called by
`dynload` before the first `PyInit_*`, and by tests. Steps: registers the `CObject` family
(`objects::cobject::register`), creates the binding (`binding::create`: takes the C API lock,
switches to the new binding, joins the GIL), installs `CapiHooks` into the `Rt` (§10),
registers a teardown hook (`vm.at_teardown`) that ends the binding, then calls
each area's `pub(crate) fn init(rt: &mut Rt) -> PyResult<()>` in this order: `alloc` (first
binding of the process only),
`types` (W3: binds the static builtin `Py*_Type` objects and registers `type_to_c`), `statics`
(Core: sets the singletons' `ob_type` from the bridge), `exceptions` (W7: fills `PyExc_*`),
`float`, `long`, `complex`, `boolobject`, `tuple`, `list`, `dict`, `set`, `cell`, `unicode`,
`bytes`, `bytearray`, `memoryview`, `capsule`, `slice`, `descr`, `cfunction`, `module`,
`runtime`, `context`. An area without per-runtime setup has no `init`. A subinterpreter's
binding also registers, last, the teardown hook that runs `m_clear` and `m_free` of its live C
modules (`module::finalize_all`) before the other teardowns. In a subinterpreter, `dynload`
runs a `PyInit_*` hook in the main interpreter (`vm::interpreters::enter_main`), refuses
single-phase modules and creates multi-phase ones after the `Py_mod_multiple_interpreters`
check (ADR 0113 §5). Right after each extension's `dlopen`, before its hook runs, `dynload` points the
image's import slots for `getenv`, `setenv`, `unsetenv`, `putenv` (Linux also `secure_getenv`,
`clearenv`) to x2's wrappers (`image::rebind_environment`, ADR 0208): in a thread running a
subinterpreter with a private environment they use that environment, otherwise the C
library.

### 3.3 Runtime access inside exported functions

```rust
pub unsafe fn crate::rt<'a>() -> &'a mut Rt          // the C API interpreter's runtime
pub unsafe fn crate::vm<'a>() -> &'a mut VmThread    // same object, as VmThread
pub fn crate::is_initialized() -> bool
pub fn crate::fatal(message: &str) -> !              // Py_FatalError behaviour
```

An active binding publishes interpreter identity and shared C state. `rt()` selects the
calling OS thread's block for that interpreter or the current binding-matched `CallScope`
reborrow. `vm()` follows its VM link. These accessors require initialization, and their
result cannot be retained beyond a return to C. Using runtime state requires the binding's
GIL. Release builds keep the legacy lookup available to detached native callers that only
read an already-live object's storage; the diagnostic GIL check remains debug-only.

A Rust caller enters a `CallScope` before invoking a C function pointer. Its reborrow is
thread-local and binding-specific. The caller must not use its original `&mut Rt` while the
scope runs; nested C→x2→C transitions reborrow the same block. The reborrow also records the
attachment's C companion (depth, drain and trash lists): while the attachment that entered
the scope is still the one its OS thread runs, the C API functions the call makes reach the
companion through it, without repeating `enter`'s GIL and binding checks.

`PyContextVar_Get` reads the variable straight from the current context through the
`ContextHooks::get` service the builtins crate registers (no `ContextVar.get` call, no
`LookupError` raised and caught).
### 3.4 Call scopes

```rust
pub struct CallScope { /* private */ }
impl CallScope {
    pub fn enter(rt: &mut Rt) -> Self;   // depth += 1 and publishes this thread’s scoped rt
}
impl Drop for CallScope { /* restores the pointer; depth -= 1; at depth 0: drain, then service */ }
```

Every x2 → C transition holds a `CallScope` for the duration of the C call: method and slot
trampolines (W4/W5), `PyInit_*`/`Py_mod_exec` (Tools/W6), capsule destructors, `tp_dealloc`
run by the service (W2/Core). Rules:

- Convert the C result (`mirror::steal`/`mirror::from_result`) **before** the scope ends.
- At depth 0 the drop first empties the drain list (no C code runs), then, only when no
  exception is pending, runs the service (§10.3), which may run C deallocators and Python code;
  an exception raised there is reported as unraisable and cleared.
- C code calling back into x2 which calls C again nests scopes; only the outermost exit
  drains.

## 4. Object representation

### 4.1 The head (ABI frozen with Tools' headers)

Every runtime-allocated C object — mirror of an x2 value, extension-instance block,
`PyObject_Malloc` block — is preceded in the same allocation by a 32-byte head:

```rust
#[repr(C)]
pub struct MirrorHead {          // at op - 32; 16-byte aligned allocation start
    pub value: Value,            // op-32: x2 value when bound or immediate; else UNBOUND or requested extent
    pub pins: *mut pins::Pins,   // op-24: borrowed references this object handed out, or null
    pub link: u32,               // op-16: index in CapiState::young (u32::MAX = not listed); Core only
    pub track: u32,              // op-12: index in the tracked-object list (u32::MAX = untracked); Core only
    pub kind: MirrorKind,        // op-8:  u8
    pub reserved: u8,            // op-7:  zero
    pub flags: u16,              // op-6:  MirrorFlags (bit 0 is read by the headers)
    pub tag: u32,                // op-4:  HEAD_TAG_OBJECT | HEAD_TAG_RAW | HEAD_TAG_FREED
}
pub const HEAD_TAG_OBJECT: u32 = 0x424F_3258; // "X2OB"
pub const HEAD_TAG_RAW: u32    = 0x5752_3258; // "X2RW": PyObject_Malloc block, not an object (yet)
pub const HEAD_TAG_FREED: u32  = 0x5246_3258; // poisoned after release (debug aid)
```

`mirror::head(op) -> *mut MirrorHead` (`op - 32`), `mirror::object(head) -> *mut PyObject`,
`mirror::has_head(op) -> bool` (`ob_flags & _Py_STATICALLY_ALLOCATED_FLAG == 0`).
**Statically allocated objects** (Rust `static mut` C objects, extension statics with
`PyObject_HEAD_INIT`) have no head, carry `_Py_STATICALLY_ALLOCATED_FLAG | _Py_IMMORTAL_FLAGS`
in `ob_flags` and the refcount word `_Py_STATIC_IMMORTAL_INITIAL_REFCNT`; every helper tests
`has_head` before touching the head. A module definition compiled with CPython headers older
than 3.14 (stable-ABI binaries) lacks the flag until `PyModuleDef_Init` writes that word
(ADR 0078); the limited API lets extensions define no other static objects.

### 4.2 Flags (`MirrorFlags`, u16)

| Bit | Name | Meaning |
|---|---|---|
| 0x0001 | `LIVE_SIZE` | **ABI** (`_Py_X2_LIVE_SIZE_FLAG`): inline `Py_SIZE`/`Py_SET_SIZE` call the exported functions; set on List and ByteArray mirrors |
| 0x0002 | `BOUND` | `value` is an x2 heap object registered in `bindings` |
| 0x0004 | `IMMEDIATE` | `value` is an immediate (int, float, bool, None, special); never in `bindings` |
| 0x0008 | `NATIVE` | extension instance: the C payload is authoritative, `tp_dealloc` frees it |
| 0x0010 | `TRACKED` | `PyObject_GC_Track`ed (v1 bookkeeping; v2 cycle collection) |
| 0x0020 | `FINALIZED` | `tp_finalize` ran (PEP 442) |
| 0x0040 | `ORPHAN` | the x2 object died while C still holds references; `value` is `UNBOUND` |
| 0x0080 | `QUEUED` | on the release or drain list |
| 0x0100 | `DEALLOC` | `tp_dealloc`/kind clear in progress (re-entrancy guard) |
| 0x0200 | `PERSIST` | keep after `ob_refcnt` reaches 0 while bound (all bound heads; documents intent) |
| 0x0400 | `IMMORTAL` | runtime-made immortal object (interned identifiers, empty singletons) |
| 0x0800 | `REACHED` | tracked C-only block the running major collection reached (§10.4) |
| 0x1000 | `FRESH` | immediate mirror a C API number constructor (`PyLong_From*`, `PyFloat_FromDouble`; `mirror::ret_fresh`) returned to its C caller, whose value x2 has not read since (`mirror::value` clears it): `_Py_Dealloc` frees it at count 0 instead of draining it (§5.2, ADR 0125) |
| 0x2000 | `X2_REF` | the binding holds one counted reference for x2 (a tuple, str or bytes C still references was handed to x2); released when the x2 object dies, never a root (§5.3) |
| others | reserved | Core assigns |

### 4.3 Kinds (`MirrorKind`, u8)

The kind says which C struct follows the `PyObject` header and who fills it. Size = the
patched header's `sizeof` (Tools keeps CPython's sizes). When the value is a heap object and
`CapiState::native_size(ob_type)` (registered by W3: `tp_basicsize` of the nearest C-defined
type on the base chain, 0 when none) exceeds the kind's size (a C subtype of a builtin such as
numpy's `float64` or `str_`, or of a type whose kind registers no operations, such as gevent's
`ValuedWeakRef` over `weakref.ref`), `mirror::create` allocates that many bytes and sets
`NATIVE`; such a mirror is released through its type's `tp_dealloc` once its x2 object dies
(weak sweep → release queue → `dealloc_native`). Only kind `Native` (extension instances over
`object`) waits for its `CObject` companion's finalizer instead.

| Kind | C struct | Owner | Filled fields |
|---|---|---|---|
| `Raw = 0` | none (tag RAW) | W2 | `PyObject_Malloc` block before `PyObject_Init` |
| `Object = 1` | `PyObject` | Core | header only; every x2 value without a richer kind |
| `Native = 2` | `PyObject` + `tp_basicsize` | W2 | extension instance over `object` (§9) |
| `Type = 3` | `PyHeapTypeObject` | W3 | every field (§8) |
| `Module = 4` | `PyModuleObject` (Tools' header) | W6 | `md_def`, `md_state`, `md_dict` (borrowed pin), name |
| `CFunction = 5` | `PyCMethodObject` + x2's `descriptor` word (§4.9) | W5 | `m_ml`, `m_self`, `m_module`, `vectorcall`, `mm_class`; C-primary when `PyObject_GenericGetAttr` made it |
| `Descr = 6` | largest `PyDescrObject` variant | W5 | `d_type`, `d_name`, `d_qualname`, `d_method`/`d_getset`/`d_member` |
| `Long = 7` | `PyLongObject` | W10 | `lv_tag`, normalized inline 30-bit digits (at least one slot, including zero); patched header retains private field spelling |
| `Float = 8` | `PyFloatObject` | W10 | `ob_fval` |
| `Complex = 9` | `PyComplexObject` | W10 | `cval` |
| `Str = 10` | `PyUnicodeObject` (opaque) | W12 | private (UTF-8 cache pointer); data from the x2 `Str` |
| `Bytes = 11` | `PyBytesObject` (opaque) | W12 | `ob_size` |
| `ByteArray = 12` | `PyByteArrayObject` (opaque) | W12 | `LIVE_SIZE` |
| `MemoryView = 13` | `PyMemoryViewObject` (opaque) | W12 | the `Py_buffer` behind `_PyX2_MemoryViewBuffer` |
| `Tuple = 14` | `PyTupleObject` | W11 | `ob_size`, `ob_item[]` (owned item references = the tuple's pins) |
| `List = 15` | `PyListObject` (opaque) | W11 | `LIVE_SIZE`; borrowed items via pins |
| `Dict = 16` | `PyDictObject` (opaque) | W11 | none (calls) |
| `Set = 17` | `PySetObject` (opaque) | W11 | none |
| `Slice = 18` | `PySliceObject` | W9 | `start`, `stop`, `step` (owned) |
| `Cell = 19` | `PyCellObject` (opaque) | W11 | none |
| `Exception = 20` | `PyBaseExceptionObject`-family size | W7 | none (calls) |
| `Capsule = 21` | reserved (capsules are x2 objects crossing as `Object`) | — | — |
| `Code = 22` | `PyCodeObject` (public in 3.15.2) | W13 | `co_flags`, arg counts, `co_firstlineno`, `co_nlocals`, cell/free counts; owned `co_consts`, `co_names`, `co_localsplusnames`, `co_filename`, `co_name`, `co_qualname` |

| `DateTime = 23` | `PyDateTime_Date`/`DateTime`/`Time`/`Delta` | W9 (`datetime.rs`) | the `datetime.h` struct fields (macros read them inline); a C write to `fold` is copied to `_fold` when the object next crosses into Python (`mirror::value` → `datetime::sync`, ADR 0110) |

`MirrorKind::COUNT = 24`. Classification of an x2 value (`mirror::kind_of(rt, value)`, Core):
immediate int → Long, float → Float, bool → Long (static), None/specials → static; heap by
family and type flags: `CObject` → its block (never a mirror), `Type` → Type, `Module` →
Module, `Str` → Str, `Bytes` → Bytes, `ByteArray` → ByteArray, `Tuple` → Tuple, `List` → List,
`Dict`/`FrozenDict` → Dict, `Set`/`FrozenSet` → Set, `BigInt` → Long, `Slice` → Slice, `Cell` →
Cell, `Exception` → Exception, `Code` → Code, `NativeFunction` → CFunction (builtin functions) or
Descr (method/class-method/wrapper/getset descriptors), an exact `member_descriptor` → Descr, `Native` holding a memoryview → MemoryView, an `Instance` whose
type has `FLOAT_SUBCLASS` → Float (value = its storage), `complex` instances → Complex,
everything else → Object.

**Long payloads.** A Python int's mirror fills all digits without a temporary digit
allocation; cached immediate blocks have room for two digits. Cached small ints carry the
stock tag bit, but bool does not. `_PyLong_New` and `tp_alloc` can return C-primary builders;
initialize the declared digits and tag before publishing. A raw OBJ allocation keeps its
exact requested extent in the head's `value` word until binding. First conversion checks
the extent and the normalized digits, then binds heap ints and subtypes to the original
C address. The binding takes one counted reference (`X2_REF`, excluded from C roots).
A C-primary int represented by an immediate has no binding and does not enter the
immediate mirror cache or spare list. C-defined int subclasses use their `tp_alloc` through
the `new_c_long` hook for Python construction or through `int`'s C new slot. For a value not representable as an
`int64_t`, `PyLong_Export` points into the actual payload and holds a ref until
`PyLong_FreeExport`. These rules rely on x2's OBJ allocation/prefix, not arbitrary foreign
allocator memory; exact C-created ints demoted into the immediate range still cannot
preserve a distinct C identity through Python (the Value V3 rule).

### 4.4 Kind operations

```rust
pub struct KindOps {
    /// Total object size in bytes (PyObject header included) of a mirror of `value`.
    pub size: fn(&Rt, Value) -> usize,
    /// Fills the kind fields of a fresh mirror (head bound, ob_refcnt 1, ob_type set).
    /// May allocate and create child mirrors (owned or pinned); must not run Python.
    pub init: unsafe fn(&mut Rt, *mut PyObject, Value) -> PyResult<()>,
    /// Builds the x2 value of a C-primary object of this kind at its first crossing.
    pub bind: Option<unsafe fn(&mut Rt, *mut PyObject) -> PyResult<Value>>,
    /// Re-reads mutable facts before a hand-out of a cached mirror (may allocate; no Python).
    pub refresh: Option<unsafe fn(&mut Rt, *mut PyObject)>,
    /// Releases the C references and buffers the kind fields own (pins are Core's).
    pub clear: Option<unsafe fn(&mut Rt, *mut PyObject)>,
    /// Current length of a LIVE_SIZE mirror.
    pub live_size: Option<unsafe fn(&mut Rt, *mut PyObject) -> isize>,
    /// Py_SET_SIZE on a LIVE_SIZE mirror (truncate or pad as the kind defines; errors pending).
    pub set_live_size: Option<unsafe fn(&mut Rt, *mut PyObject, isize)>,
}
pub fn mirror::register_kind(kind: MirrorKind, ops: &'static KindOps);
```

An unregistered kind falls back to `Object` (header only), so areas can land in any order.

### 4.5 Bindings

`bindings` maps the address of an x2 heap object to its C object: a mirror, a statically
allocated C type (key = its x2 `Type`), or a statically allocated extension instance (key =
its companion). One entry per object; the C object's address is stable for the object's
lifetime **and** while C holds references. Immediates are never bound: each crossing of an int
or float makes a fresh mirror (§15), or reuses an unreferenced one of the same value that a
64-entry cache kept when its count reached 0 (`CapiState::immediates`, `mirror::retire_immediate`),
or else one of up to 32 unreferenced mirrors per kind (int, float) kept for any value
(`CapiState::spare_immediates`: value and kind fields rewritten, count 1); neither while
poisoning is on. An extension block bound to its `CObject` companion is
not in `bindings` (ADR 0125): the companion holds its block, so `lookup` of a companion is a
load; the block is listed on `CapiState::young` until its first weak sweep, then on
`CapiState::natives` (the head's `link` is its index in the list it is on), and every walk
over all bound objects (verifier roots, trial deletion, the major sweep, `binding_count`)
covers both lists. `mirror::lookup` goes through a 256-entry direct-mapped cache of
`bindings` (`lookup_cache`), kept exact by `mirror::bindings_insert`/`bindings_remove`, the
only writers of the map; the builtin types map to their statics without a lookup
(`types::type_to_c`).

### 4.6 Allocation

```rust
pub unsafe fn mirror::alloc_object(rt: &mut Rt, size: usize, kind: MirrorKind, ob_type: *mut PyTypeObject)
    -> PyResult<*mut PyObject>
```

Zeroed block of `32 + max(size, 16)` bytes rounded to 16, from the system allocator (counted
as external heap bytes, §11); head tag OBJECT, `link = u32::MAX`, `value = UNBOUND`; `ob_refcnt
= 1`; `ob_type` set and, when the type has a head, one reference to it is taken. `pub unsafe fn
mirror::free_object(op)` frees a block whose last reference is gone (Core and W2 only).

### 4.7 Containers (W11)

- **Tuples** keep CPython's layout (ADR 0053). A C-primary tuple (`PyTuple_New`) is bound on
  its first crossing; `_PyTuple_Resize` needs a unique, still unbound tuple. Struct-sequence
  types (`PyStructSequence_NewType`/`InitType2`) are `objects::structseq::new_type` types;
  `InitType2` adopts the x2 type into the caller's static `PyTypeObject`
  (`types::adopt_static`).
  `_PyStructSequence_NewType(desc, flags)` (exported for `_curses`) makes the type
  non-constructible when `flags` has `Py_TPFLAGS_DISALLOW_INSTANTIATION`.
- **Lists** are `LIVE_SIZE` mirrors: `Py_SIZE` asks the x2 list. Borrowed items pin under
  `PinKey::Index(i)`; `_PyX2_ListItems` (`PySequence_Fast_ITEMS`) fills a `realloc`ed array
  in the mirror's private words, valid until the list changes. Unfilled slots hold `None`
  (ADR 0058).
- **Dicts** have no live fields. Borrowed values pin under `PinKey::Hash(value bits)`;
  `PyDict_Next` pins the key and value of entry `i` under `Index(2i)`/`Index(2i + 1)`, and its
  positions are entry indices + 1 (holes kept). frozendict is accepted wherever CPython uses
  `PyAnyDict_Check`; mutations raise CPython's frozendict `TypeError`. `PyDict_GetItem` and
  `PyDict_GetItemString` keep a pending exception and report lookup errors as unraisable.
- **Dict watchers**: `CapiState::dict_watchers[8]` holds callback addresses (0 = free; ids 0
  and 2 carry an internal no-op, as CPython reserves them; `PyDict_AddWatcher` hands out 3–7).
  `PyDict_Watch` sets the x2 dict's watcher bits (`objects::dict::set_watchers`); the
  runtime calls `dict::watch_hook` (installed with `Rt::set_dict_watch_hook`) before each
  change, which calls the callbacks inside a `CallScope` and reports a failing one as
  `Exception ignored in PyDict_EVENT_<NAME> watcher callback for <dict at 0x…>`.
- **Sets** have no live fields; `_PySet_NextEntry` pins the element under `Index(slot)`.
  `PySet_Add` fills a frozenset C holds alone (ADR 0058).
- **Cells**: the content pins under `Role::CellContent`; `PyCell_SET` (`_PyX2_CellSet`) and
  `PyList_SET_ITEM` (`_PyX2_ListSetItem`) hand the replaced pin's reference to the caller.
- `bad argument to internal function` errors name CPython's file and line
  (`Objects/listobject.c:333: …`), as CPython 3.15's `PyErr_BadInternalCall` does.

### 4.8 Text and buffers (W12)

- **str** mirrors keep CPython's `PyASCIIObject`/`PyCompactUnicodeObject` heads; `PyUnicode_DATA`
  is the x2 payload (`objects::string::data_ptr`, width `unit_width`), `PyUnicode_AsUTF8` a
  UTF-8 copy cached in the mirror and freed by `clear`. `PyUnicode_New` allocates the x2 str
  at once (`string::new_zeroed`); `WriteChar`/`Fill`/`CopyCharacters`/`Resize` mutate only a
  modifiable string (C count 1, no cached hash, not interned, exact str; ADR 0070).
- **bytes** are likewise allocated at once (`bytes::new_zeroed`; payloads are NUL-terminated);
  `_PyBytes_Resize` needs a modifiable bytes object and replaces it. **bytearray** mirrors are
  `LIVE_SIZE`; `_PyX2_ByteArrayData` returns the NUL-terminated logical window. Prefix
  deletion and `bytearray.take_bytes` can advance its start without moving the unread bytes.
  `__alloc__` and GC external-byte accounting use the backing allocation's capacity, not the
  remaining suffix. As before, reacquire the pointer after a resize; an export prevents resizing.
- String operations call the builtin `str`/`bytes` methods (`unicode::builtin_method`), not
  subclass overrides, after CPython's own argument checks; codecs go through `_codecs`;
  locale and file-system functions use UTF-8 (`strict`/`surrogateescape` only for locale).
- **Writers**: `PyUnicodeWriter` and `_PyUnicodeWriter` build a code-point buffer; `Finish`
  creates the x2 str. `PyBytesWriter` is a boxed `Vec<u8>`. The `Format` calls use W8's
  `PyUnicode_FromFormatV`/`PyBytes_FromFormatV`.
- **Buffer protocol** (`buffer.rs`): `PyObject_GetBuffer` of an x2 exporter acquires an
  export with the consumer's flags (`objects::buffer::HeldExport`, no memoryview) and fills
  the `Py_buffer` from it; `view->internal` is a `buffer::Hold` owning the export and the C
  copies of format/shape/strides until `PyBuffer_Release`. Invariants of a held export:
  (1) *rooted*: from before anything can allocate until its release, the hold is listed in
  `CapiState::held_views` and `gc_hooks::report_roots` reports its roots (the exporter, a
  Python exporter's objects) to every collection, minor and major, independently of threads;
  `view->obj` is a counted reference to the exporter's mirror as in CPython; (2) *pinned*: the
  export count stays raised while held, so a `bytearray` refuses to resize and a `memoryview`
  refuses `release()` with CPython's `BufferError`s; the collector is non-moving, so `buf`
  stays valid; (3) *released once, in any order, by any thread holding the interpreter's
  GIL*: `PyBuffer_Release` unlists the hold (swap removal), drops the export count and runs a
  Python exporter's `__release_buffer__` (an exception it raises is cleared); (4) *accounted*:
  the hold's own bytes count as external heap memory from fill to release. Exact `bytes` and
  `bytearray` skip the hold (ADR 0125), as CPython's `bytes_getbuffer`/`bytearray_getbuffer`:
  the view is `PyBuffer_FillInfo` over the object's data (`internal` null for `bytes`, which
  counts nothing; for a `bytearray` the array's own `ExportCounter` raised by `enter()`, its
  address tagged with bit 0 in `internal` and lowered by `PyBuffer_Release`); `view->obj`'s
  counted reference keeps the object rooted (§10.3). An exact `memoryview` asked for
  `PyBUF_SIMPLE`/`PyBUF_WRITABLE` whose layout is at most one-dimensional and C-contiguous is
  filled the same way from its own export (`buffer::raw_parts`; CPython's `memory_getbuf`:
  `ndim` 1, no format, shape or strides, the base `itemsize`), its acquisition counted in the
  view's `ExportCounter` (`buffer::memoryview_exports`, tagged in `internal`), so `release()`
  refuses while C holds it; other requests and layouts take the hold. Exact `array.array`
  uses the native `BufferProcs` counted-contiguous hook: the array owns the counter and shape,
  a static string supplies any requested format, and a requested stride points at the view's
  `itemsize` (as in CPython's `array_buffer_getbuf`). Its counted mirror reference roots the
  array, and the tagged counter in `internal` prevents resize until release; no hold or
  per-acquisition allocation is needed. Array subclasses use the generic path, including any
  Python buffer overrides. An extension instance (`CObject`) whose type
  chain has a C `bf_getbuffer` (reverse trampolines skipped,
  `types::slots_rev::is_reverse_getbuffer`) is called directly. x2 consumers of C exporters
  use `C_BUFFER_PROCS`; the export lease queues the C view on `CapiState::buffer_releases`,
  drained by `buffer::drain_releases` at the next safe point (ADR 0070). `fill_from_value`/
  `release_view` serve W4's reverse buffer slots.
- **memoryview** mirrors fill `Py_buffer` (`_PyX2_MemoryViewBuffer`) from the export once,
  with C copies owned by the mirror; `view.obj` pins the view's `obj` (NULL when `None`).
  `PyMemoryView_FromMemory`/`FromBuffer` export raw C memory through a private native type
  (`_x2_raw_memory`) wrapped by `buffer::anonymous_memoryview`.
- **Capsules** are x2 objects of the native type `PyCapsule` (module `builtins`) bound to the
  exported static `PyCapsule_Type` (`types::adopt_static`); the destructor runs from the
  type's `__del__` finalizer inside a `CallScope` (ADR 0070). `PyCapsule_Import` imports the
  first dotted component and walks attributes.

### 4.9 Callables (W5)

- **Method definitions** (`cfunction::method_def(rt, ml, class, owner, kind)`): one leaked
  `MethodDef` per distinct C `PyMethodDef` (deduplicated by address, `ml_meth`, flags,
  name/doc pointers, defining class, owner and kind), always `as_method_descriptor()`, body
  `NativeFn::Foreign(call_c_method)`, `data` = a leaked `CMethod { ml, class, owner names }`.
  The body reads `ml_flags`/`ml_meth` at every call, makes CPython's `METH_NOARGS`/`METH_O`/
  no-keyword checks with `_PyObject_FunctionStr` wording, converts the arguments to new
  references (released after the call), enters a `CallScope`, and converts the result with
  `call::check_result` (`_Py_CheckFunctionResult` texts). `PyCMethod_New` makes a
  `builtin_function_or_method` (`descr::new_native_function`, `self` NULL → `UNBOUND`).
- **Type namespaces** (called by W3's `PyType_Ready`/`FromSpec`, which applies
  `METH_COEXIST`/SetDefault): `descr::method_value(rt, owner, ml)` (method descriptor,
  `METH_CLASS` → classmethod descriptor, `METH_STATIC` → `staticmethod(builtin)`, both →
  `ValueError`), `descr::getset_value(rt, owner, gs)`, `descr::member_value(rt, owner, m)`
  (`Py_RELATIVE_OFFSET` must be resolved first). Getsets/members are
  `MethodKind::ForeignGetSet` with `data` = `ForeignAccessor { def, kind, owner name }`;
  members are `as_member()` and run `PyMember_GetOne/SetOne` (every `Py_T_*`, truncation
  `RuntimeWarning`s, CPython's messages).
- **Mirror kinds**: `CFunction` mirrors (`PyCMethodObject`) hold `m_ml` (the C definition, or
  a synthesized `METH_VARARGS|METH_KEYWORDS` one for x2 builtins, ADR 0059), an owned
  `m_self`, `m_module` (set by `PyCMethod_New`), `vectorcall` = `call::x2_vectorcall` and
  `mm_class`, followed by x2's private `descriptor` word (`cfunction::CFunctionBlock`).
  `PyObject_GenericGetAttr` (no explicit dict) that finds the `method_descriptor` of a C
  definition on the type of an extension instance without an instance dict makes CPython's
  `method_get` result in C (`cfunction::bound_method`, ADR 0125 §13): a C-primary
  `CFunction` object with `m_self` = the instance (counted) and `descriptor` = a counted
  reference to the descriptor's mirror, no x2 object; its kind `bind` makes the x2 bound
  method (`descr::native_get` of the descriptor on `m_self`) when it crosses into Python, and a
  result handed straight back to x2 is copied and freed (§5.3). C may keep it, call it,
  read its fields and pass it back like any bound method; the descriptor reference keeps the
  definition's owner alive while it lives. `Descr` mirrors hold owned `d_type`/`d_name` and the definition pointer of
  their variant (`d_method`, `d_getset`, `d_member`, `d_base`/`d_wrapped`).
- **Calls from C** (`call.rs`): arguments are converted with `mirror::value` (the C caller
  keeps them alive) and run through `objects::call::call`; an extension object whose type has
  `Py_TPFLAGS_HAVE_VECTORCALL` and a non-NULL vectorcall slot is called C to C, result
  checked as CPython does. `call::call_ops(rt, callable, args, kwnames)` and
  `call::call_method_ops(rt, obj, name, args)` are the non-variadic cores W8 uses.
  `PyVectorcall_Function` returns `x2_vectorcall` for x2 callables whose CPython
  counterpart has vectorcall (functions, methods, builtins other than C `METH_VARARGS`,
  method descriptors, types).
- **Borrowed results** pin on their owner: `PyMethod_Function/Self` and
  `PyInstanceMethod_Function` under `Role::MethodFunction`/`MethodSelf`, `PyFunction_Get*`
  under the `Func*` roles. `instancemethod` is a static type made on first use and rooted.
- **Docstrings** of C-made definitions are read from the C definition at every `__doc__`
  access (`descr::record_doc_source` + the objects runtime's `ForeignDocFn` hook installed by
  `descr::init`), so later C writes (numpy's `add_docstring`) show.
- Registries (definitions, accessors, member descriptors, synthesized definitions, the
  `instancemethod` type, function watchers) are thread-local tables keyed to the current
  `CapiState` and emptied when it changes.

### 4.10 Runtime, evaluation and context (W13)

- **State** (`runtime.rs`): one `PyInterpreterState` (opaque; owns `PyInterpreterState_GetDict`)
  and one main `PyThreadState` with CPython 3.15.2's public layout (888 bytes; `id` 1,
  `thread_id`, `native_thread_id`, `dict`, `gilstate_counter`, `exc_info`, the recursion
  limit filled, the evaluation-loop fields zero). `runtime::init` creates them (and registers
  the `Code` kind); a `vm.at_teardown` hook runs the `PyUnstable_AtExit` callbacks LIFO in a
  `CallScope` and frees them. "Holding the GIL" is the main state being current (§14).
- **Locks**: `PyMutex` and `PyThread_type_lock` (a heap `AtomicU8`) share one byte lock
  (`_Py_LOCKED`, `_Py_HAS_PARKED`): spin, then sleep with back-off; usable from any thread.
  `PyThread_acquire_lock_timed(.., intr_flag)` returns `PY_LOCK_INTR` when a signal is pending
  for the interpreter thread. TSS keys are `pthread_key_t`.
- **Pending calls**: `Py_AddPendingCall` (any thread, 32 slots) queues and requests the
  `POLL_WEAKREF` service; `gc_hooks::service` calls `runtime::run_pending_calls`, which
  reports a failing call as unraisable. `Py_MakePendingCalls` runs the queue and returns -1
  with the first failure's exception.
- **Frames and eval** (`eval.rs`): the current frame is `vm.python_frames().next()`;
  borrowed results (`PyEval_GetBuiltins/Globals/Locals/GetFrame`) pin on the area's private
  holder object (`Role::Builtins/Globals/Locals`, `PinKey::Index(0)`). `PyEval_EvalCode*` build
  a function (`vm::function::new` with `_PyDict_LoadBuiltinsFromGlobals`'s builtins) and run
  it with `vm::call::run_with_locals`; `Py_CompileString*`/`PyRun_*` call `builtins.compile`
  with `dont_inherit=True` on the source as `bytes`. `PyFrame_New` makes a detached frame
  (`vm::traceback::detached_frame`); the other `PyFrame_*` read the frame's attributes.
- **Code objects**: a `Code` mirror is a CPython-layout `PyCodeObject` (216 bytes) with the
  counts, `co_firstlineno`, `co_flags`, and owned `co_consts`, `co_names`,
  `co_localsplusnames`/`kinds`, `co_filename`, `co_name`, `co_qualname`, `co_linetable`,
  `co_exceptiontable`, read from the attributes the code reports. `PyCode_NewEmpty` and
  `PyUnstable_Code_New*` validate as CPython, then build a stand-in
  (`vm::code::new_stand_in`, shared with `types.CodeType`; ADR 0071).
- **Context variables** (`context.rs`): `PyContext_Type`, `PyContextVar_Type` and
  `PyContextToken_Type` are adopted statics bound to `_contextvars` in `context::init` (skipped
  on interpreters without an import system); the functions call the Python-level methods
  after CPython's exact type checks. `PyContext_Enter/Exit` forward to the hooks the builtins
  `_contextvars` module provides (`context::set_context_hooks`).
- **Execution contexts** (`x2exec.rs`, `cpython/x2exec.h`, ADR 0179): x2-specific functions
  for greenlet-style C code, over `vm::exec`. `PyX2Exec_New` (an idle context, never NULL),
  `PyX2Exec_Free` (NULL ignored; the running context is fatal; a no-op after teardown),
  `PyX2Exec_Switch(save_into, restore_from)` (0/-1; `save_into` NULL ends and frees the
  running context; the caller moves the C stack next), `PyX2Exec_SetStackCopy(ctx, origin,
  copy, len)` (the heap copy of a C-stack slice spilled from `origin`; while `ctx` is suspended
  the part from its saved driver floor up is scanned conservatively; needs no GIL), `PyX2Exec_GetFrame` (`gr_frame`: new reference, `None` when no
  suspended frame), `PyX2Exec_GetContext(ctx, &out)` / `PyX2Exec_SetContext(ctx, context)`
  (`ctx` NULL: the running execution; 1/0/-1 and 0/-1). The header is local to x2
  (`capi/tools/sync.py` `LOCAL_FILES`) and included by `Python.h`. C method calls (`cfunction.rs`
  `call_c_method`, the `METH_VARARGS` paths) record their `self` and argument-tuple references
  with the running context (`VmThread::hold_while_running`), so freeing a greenlet suspended in
  such a call releases them.
- **Monitoring** (`monitoring.rs`, `cpython/monitoring.h`, ADR 0180): the C side of
  `sys.monitoring` over `vm::monitoring`. `PyMonitoring_EnterScope(states, &version, events,
  n)` returns at once when `version` equals the interpreter's monitoring version
  (`vm::monitoring::scope_version`: moves when a tool's global event set changes, when a tool
  is cleared or freed, and at `restart_events()`); otherwise it sets each `states[i].active` to
  the tools whose global event set has `events[i]` (`C_RETURN`/`C_RAISE` follow `CALL`,
  `BRANCH` either direction; past `BRANCH`: `ValueError`, -1) and stores the version.
  `PyMonitoring_ExitScope` is 0. `_PyMonitoring_Fire*Event` follow CPython's
  `capi_call_instrumentation` (`vm::monitoring::fire_from_c`): `ValueError` for a negative
  offset; the callbacks of the tools in `active`, highest first, run with events off and get
  `(codelike, offset[, arg…])` (`LINE`: `(codelike, lineno)`; `codelike` may be any object;
  `BRANCH_LEFT`/`RIGHT` fall back to a `BRANCH` callback); the first error stops delivery;
  `DISABLE` clears the tool's bit in that state for events up to `STOP_ITERATION`, and for the
  others unregisters the callback with `ValueError: Cannot disable … events. Callback
  removed.`. The exception events take the pending exception (`ValueError: Firing event N with
  no exception set`) and leave it pending again on success; `STOP_ITERATION` builds
  `StopIteration(value)` as `PyErr_SetObject` and leaves nothing pending on success.
  `_PyMonitoring_FireBranchEvent` fires `BRANCH_RIGHT`. Tools 6 and 7 (the
  `sys.setprofile`/`sys.settrace` adapters) never appear in `active` and take no events
  from C.
- **OS helpers** (`pyos.rs`): `PyOS_InterruptOccurred`, `PySignal_SetWakeupFd` and
  `PyOS_BeforeFork`/`AfterFork_*` forward to the `_signal`/`posix` hooks
  (`pyos::set_os_hooks`); without hooks they return 0/-1 or do nothing.
  `PyOS_InterruptOccurred` first consumes a pending `_x2.interrupt` of the calling thread
  (returning 1); `PyErr_CheckSignals` raises it as `KeyboardInterrupt` (ADR 0209).
  `PyOS_getsig`/`PyOS_setsig` read and set `SIGURG` through `pal::signal::kick::sigaction`, the
  disposition x2's kick handler forwards to once installed.
  `PyOS_Readline` follows `Parser/myreadline.c` (re-entry error, thread state released and
  published in `_PyOS_ReadlineTState`, the function pointer only on terminals, a
  `PyMem_Malloc` copy). `pyos::line_editor_installed`/`pyos::read_terminal_line` let
  `input()` and the basic REPL read terminals through it once `readline` installed its
  reader (ADR 0084). `_Py_HashSecret` (CPython's internal `_Py_HashSecret_t`, exported data that
  numba reads through ctypes) holds the main runtime's 24 secret bytes as CPython derives them
  from `PYTHONHASHSEED` (`RtShared::hash_key` = `siphash.k0`/`k1`, `RtShared::hash_salt` = the
  `djbx33a` suffix / expat `hashsalt`); the executable fills it at start-up, before any Python
  code (`pyos::publish_hash_secret`). Checked by `corpus/t6/py315_ctypes/hash_secret.py`.
- **Files** (`fileobject.rs`): `Py_fopen` follows `Python/fileutils.c` (audit event `open`,
  `PyUnicode_FSConverter`, `fopen` retried on `EINTR` with `PyErr_CheckSignals`,
  `OSError` naming the path, the descriptor made non-inheritable); `Py_fclose` is `fclose`.
- **Vendored CPython modules** (ADR 0082): `capi/modules/` holds CPython's own C sources for
  `_ssl` and other C-only stdlib modules, built by `crates/vm/build_cext.rs` into x2's
  extension directory; `capi/modules/shim/` replaces the `pycore_*.h` headers they include and
  is not part of the C API. `_socket` exports no `CAPI` capsule.

## 5. Crossings

All functions are `pub unsafe fn` in `mirror` (Core). `op` arguments are valid C objects.

| Function | Meaning |
|---|---|
| `new_ref(rt, value: Value) -> *mut PyObject` | New reference to the C object of `value`; null + pending `MemoryError` on failure. Statics for None/True/False/Ellipsis/NotImplemented and ints in −5…1024; the static `Py*_Type` for builtin types; the block for a `CObject`; the cached mirror (refreshed, `ob_refcnt += 1`) for a bound object; else a new mirror (bound, or IMMEDIATE for floats and big-range ints). |
| `borrow_in(rt, owner: *mut PyObject, key: PinKey, value: Value) -> *mut PyObject` | Borrowed reference valid while `owner` lives and its slot `key` holds the same value (§5.1). Returns the existing pin when it holds a C object of an identical value; static/immortal results need no pin. |
| `value(rt, op) -> PyResult<Value>` | The x2 value of `op` (borrowed; `op`'s count unchanged). Binds a C-primary object first (kind `bind`, or `CObject` companion creation for natives), which may allocate. Statics map back through the static table; a headless C type through `tp_cache`; a statically allocated extension instance through its companion (created and rooted on first use). |
| `steal(rt, op) -> PyResult<Value>` | `value` then `Py_DECREF(op)` (the value stays alive: it is in the caller's local). |
| `from_result(rt, op) -> PyResult<Value>` | For results of C calls: null → `Err` (if no exception is pending: `SystemError("NULL result without error set")`); else `steal`. W5 adds the callable's name (§7). |
| `steal_result(rt, op) -> PyResult<Value>` | `steal` for the result a C function returns to x2, called by the trampolines (`call::check_result`, `slots_fwd::raw_object`, `descr::attribute_result`) inside the call's `CallScope`; frees the result's mirror at once when it was bound during this call and C no longer counts it (§5.3). |
| `lookup(value) -> Option<*mut PyObject>` | The existing C object of a bound value, without creating one (no count change). |
| `ret(rt, r: PyResult<Value>) -> *mut PyObject` | `Ok(v)` → `new_ref(rt, v)`; `Err` → null. |
| `ret_int(r: PyResult<()>) -> c_int`, `ret_bool(r: PyResult<bool>) -> c_int`, `ret_ssize(r: PyResult<isize>) -> isize` | `0`/`1`/value, `-1` on `Err`. |
| `try_new_ref(rt, value) -> PyResult<*mut PyObject>` | `new_ref` as a `PyResult`. |
| `ob_type_of(rt, value) -> PyResult<*mut PyTypeObject>` | The `PyTypeObject*` of `type(value)` (through `CapiState::type_to_c`; before W3 registers, a Core placeholder type named `object`, `mirror::placeholder_type()`). |
| `type_of_c(tp) -> Option<Gc<Type>>` | The x2 type in `tp_cache`, `None` before `PyType_Ready` (Core; W3 relies on it). |
| `bind(rt, op, value)` / `unbind(op)` | Give a headed object its x2 value (heap values enter `bindings`, immediates get `IMMEDIATE`) / remove it. Used by kind `bind` callers, W2 (companions), W3 (type mirrors). |
| `kind_of(rt, value) -> MirrorKind` | §4.3 classification. |
| `has_head(op)`, `head(op)`, `object(head)`, `flags_of(op)`, `is_type_object(op)` | Head access (statics have none; `flags_of` is 0 for them). |
| `kind_ops(kind)`, `register_kind(kind, &'static KindOps)` | §4.4. |
| `free_mirror(rt, op)` | Kind `clear`, pins, `ob_type` reference, block: the end of a non-native mirror. |
| `dealloc_native(rt, op)` | Scope-entered `tp_dealloc` (or block free when null) of a NATIVE object at count 0. |
| `builtin_dealloc` (`unsafe extern "C" fn(*mut PyObject)`) | The `tp_dealloc` W3 puts in every static builtin type: unbinds and frees a mirror (what a C subtype's deallocator chains to). |
| `crate::binding_count() -> usize`, `crate::add_root(value) -> usize` | Diagnostics; strong roots (§3.1). |

Values passed to `new_ref` and returned by `value` are held in Rust locals (conservative
roots) by the caller; nothing else is needed for G1.

### 5.1 Pins

```rust
pub enum PinKey { Index(usize), Role(Role), Hash(i64) }
pub enum Role { TypeDict, TypeBases, TypeMro, TypeBase, ModuleDict, ModuleName, FuncCode,
    FuncGlobals, FuncModule, FuncDefaults, FuncKwDefaults, FuncClosure, FuncAnnotations,
    CellContent, WeakrefTarget, ExcType, ExcValue, ExcTraceback, ThreadStateDict, Builtins,
    Globals, Locals, SysAttr(u8), ErrOccurred, MethodFunction, MethodSelf, InstanceDict }
pub unsafe fn pins::get(owner: *mut PyObject, key: PinKey) -> *mut PyObject   // null when none
pub unsafe fn pins::set(owner: *mut PyObject, key: PinKey, obj: *mut PyObject) // steals obj; DECREFs a replaced pin
pub unsafe fn pins::remove(owner: *mut PyObject, key: PinKey)
pub unsafe fn pins::clear(owner: *mut PyObject)                               // DECREF all (Core: release)
pub unsafe fn pins::visit(owner: *mut PyObject, f: &mut dyn FnMut(*mut PyObject))
pub unsafe fn pins::slot(owner: *mut PyObject, key: PinKey) -> *mut *mut PyObject   // newest pin's address (null when none); stable until that key's pin is replaced/removed
pub unsafe fn pins::find_same(owner: *mut PyObject, key: PinKey, value: Value) -> Option<*mut PyObject>
```

A pin is a counted reference owned by the owner object, so the pinned object (and its x2
value) stays alive while the owner lives; `Hash` keys may repeat (dict entries with equal key
hashes): `get` returns the newest, `borrow_in` checks the value of every entry with that hash.
`owner` must have a head (static owners need no pins: their results are static or rooted).
Use pins for every borrowed result whose referent the owner does not keep alive by itself in
C memory: `PyList_GetItem`, `PyDict_GetItem*` (key hash), `PyDict_Next` (index), attribute-like
borrowed getters (roles), `PyErr_Occurred` (role on a holder object), `PySequence_Fast_ITEMS`.
Tuple items are not pins but the tuple mirror's `ob_item` (W11 clears them in `clear`).

`sys.getrefcount` subtracts pins from its C contribution: a borrowed result does not
give the C caller a reference. The diagnostic scans the interpreter's live pin tables,
registered only at creation and cleared with their owner, including owners without a binding.

### 5.2 The drain list

When `_Py_Dealloc` sees an IMMEDIATE mirror it does not free it: the head goes onto `drain`
(flag QUEUED) and is freed when the outermost `CallScope` exits or at the next service. A
drained mirror revived by an inline `Py_INCREF` before that (its count is > 0 again) is kept
and dequeued. This keeps the pattern `v = PyFloat_FromDouble(x); PyList_Append(l, v);
Py_DECREF(v); use(v)` valid within one C call. A `FRESH` immediate (made by a number
constructor for its C caller, never read by x2 since) is freed at once instead: nothing but
that caller ever held it, as in CPython (`PyList_Append` reads its value and clears the flag).

### 5.3 Temporaries and shared hand-overs

A bound mirror normally lives until its x2 object dies (the weak sweep orphans it). The
argument tuple and keyword dict a trampoline makes for one C call (`tp_new`, the
`tp_call`/`tp_init` wrappers; never the shared empty tuple) are *temporaries*: when the
call returns and C holds no reference, their mirrors are unbound and freed at once
(`mirror::release_temporary`), CPython's timing for a call's argument tuple. A
`METH_VARARGS` call's argument tuple is made in C from the arguments' C objects
(`tuple::from_values`, CPython's `_PyTuple_FromArray`): count 1 and no x2 tuple during the
call (`_PyObject_IsUniquelyReferenced` holds), bound only if C lets it cross into Python, freed
by the call's release when C kept no reference, otherwise C's like any C-primary tuple (ADR
0125 §12).

A tuple, str or bytes C hands to x2 as a new reference while C keeps another
reference (an iterator's reused result tuple, a cached object) keeps the handed-over
reference as the binding's own (`X2_REF`): while the x2 object lives, C sees the count of a
shared object, so `Py_REFCNT(result) == 1` reuse checks and in-place resizes do not modify an
object Python still holds. The weak sweep releases that reference when the x2 object dies;
the collector never counts it as a C reference (`mirror::c_count`).

`sys.getrefcount` adds the C count for an existing mortal heap mirror, less its borrow pins
(§5.1), to its estimate of the Python-side count (ADR 0047). The query neither creates a mirror
nor counts `X2_REF`.

The result a C function returns to x2 is converted inside the call's scope by
`mirror::steal_result`. When its mirror was bound during this call (it is on `young` at or past
the index `young` had when the innermost `CallScope` was entered — `CapiState::call_mark`, valid
only for the same `epoch`, which every weak sweep and every switch of the scope-owning thread
advances), C holds no counted reference after the hand-over, and its kind only reflects the x2
value (not `Native`, `NATIVE`, an instance of a C subtype that adds fields (its nearest
extension type's `tp_basicsize` exceeds the kind's builtin struct), a tuple subtype (struct
sequences keep hidden fields in C), `Type`, `Module`, `MemoryView`, `ByteArray`, `X2_REF` or
immortal), the mirror is unbound and freed now (ADR 0125): a scalar or tuple C built. A C-primary
float, complex, exact tuple or bound C method (§4.9) result that was never bound and whose only
reference is the one handed over (numpy's scalars, `PyObject_GenericGetAttr`'s methods) is not
bound at all: x2 takes the value (copies it; makes the bound method) and `_Py_Dealloc` frees
the block. C code that
kept an uncounted pointer to an object it returned (valid in CPython while Python holds the
object) sees a freed block; `--gc-verify` poisons it.

### 5.4 Poisoned frees (`--gc-verify`, debug builds)

With `--gc-verify` (and in every debug build) a freed C block is not reused at once: its object
part is filled with `0xDB` (`ob_refcnt` `0xDBDBDBDB`, which the inline `Py_INCREF`/`Py_DECREF`
treat as immortal; `ob_type` a non-canonical address), its head is tagged freed, and it waits
in a quarantine of the last 8192 freed blocks (`mirror::enable_poison`). A dangling
`PyObject*` passed to any C API function that reads its x2 value aborts with
`Fatal Python error: a freed (poisoned) C object … passed to the C API at <file:line>`
(`mirror::value` is `#[track_caller]`), and C code that reads one finds the poisoned type
pointer instead of a reused block. The C suite, Cython and abi3 tests, and the numpy gate under
`--gc-verify` exercise every early free with it.

## 6. Reference-count rules

`ob_refcnt` of a C object counts references held by C code and by other C objects (pins,
`ob_item`, kind fields, `ob_type` of instances). It does **not** count x2 heap references
(§15). On the 64-bit GIL layout the count is the low 32 bits of the word; the inline
`Py_INCREF` skips objects with `(int32)low >= 0x8000_0000`-style immortality and `Py_DECREF`
calls `_Py_Dealloc` at 0. Rust code uses `refcnt::incref(op)` / `refcnt::decref(op)` /
`refcnt::xdecref(op)` / `refcnt::is_immortal(op)` (the same semantics) — never raw arithmetic.

| Boundary | Rule |
|---|---|
| x2 calls a C function (method, slot, `tp_new`, getter) | Arguments are **borrowed**: the trampoline creates them with `new_ref`, passes them, and `decref`s them after the call (inside the scope). `self` likewise. |
| C function returns to x2 | Result is a **new** reference: the trampoline `from_result`s it (consumes it). |
| C calls an exported function | Arguments are borrowed unless the CPython docs say "steals" (`PyList_SetItem`, `PyTuple_SetItem`, `PyModule_AddObject` on success, `PyList_SET_ITEM`, `_PyX2_TupleSetItem`, `_PyX2_ListSetItem`, `PyErr_Restore`, `PyErr_SetRaisedException`, `PyException_SetCause/SetContext`, `Py_XSETREF`-style APIs, `PyCell_SET`). Results follow the CPython docs exactly: new references (`ret`) unless documented borrowed (`borrow_in`). |
| A function fails | Steal-documented arguments are still consumed (CPython: `PyList_SetItem` decrefs the item on error; `PyModule_AddObject` does **not** on error — follow each function's 3.15 doc). |
| C object stores another | Ownership as in CPython (the C code increfs). |
| 0 → 1 transitions | Happen in `new_ref` (count was 0 on a cached bound mirror) or by an inline `Py_INCREF` of a pointer C kept after releasing it; both are legal and need no hook (the collector reads the count, §10). |
| 1 → 0 | `_Py_Dealloc(op)` (§10.2). |

`Py_REFCNT(op)` is the plain count. `PyUnstable_Object_IsUniquelyReferenced(op)` is
`ob_refcnt == 1 && !BOUND`; `PyUnstable_Object_IsUniqueReferencedTemporary` is always 0;
`PyUnstable_Object_EnableDeferredRefcount` returns 0. The three are mutually consistent:
`IsUniquelyReferenced(op)` ⇔ `Py_REFCNT(op) == 1` and never bound; `IsUniqueReferencedTemporary`
implies it (and is never true); every "unique" answer is true, objects visible to Python are
never "unique" (ADR 0073: numpy's `ndarray.resize(refcheck=True)` then raises).
`_Py_SetRefcnt` sets the low word like
`Py_SET_REFCNT` (immortal objects unchanged, values ≥ `_Py_IMMORTAL_INITIAL_REFCNT` make the
object immortal, no deallocation). Rust helpers in `refcnt.rs`: `count(op) -> u32`,
`set_count`, `incref`, `decref`, `xdecref`, `is_immortal`, `make_immortal`.

## 7. The error bridge

**One representation.** The C error indicator *is* the `Rt` pending exception (objects-api §3:
`rt.th.exc` holds a class for a lazy exception, an instance otherwise). There is no separate
C-side state.

- Raising from Rust inside an exported function: `return { rt.raise(Exc::TypeError, "…"); null_mut() }`
  (or `-1`). Use CPython's exact messages (probe the oracle).
- `PyErr_Occurred()` → borrowed `PyTypeObject*` of `rt.exception_class()` (W7; static types for
  builtin exceptions).
- **W7 implementation notes.** `PyErr_Occurred` returns the class's existing C object
  (`mirror::lookup`) or a fresh bound one whose count drops back to 0: bound type mirrors persist
  while the class lives, and the class lives while its exception is pending, so no
  `Role::ErrOccurred` pin is used. `PyErr_SetObject`/`SetString`/`Format` build the instance
  eagerly (with CPython's implicit `__context__` chaining and the "Normalization failed" note),
  except for builtin non-`OSError` classes while no exception is being handled, which are raised
  lazily (`rt.raise_class`). `PyErr_Restore`/`SetRaisedException`/`_PyErr_ChainExceptions1` put
  instances back with `VmThread::raise_propagating` (no re-chaining). `PyErr_Display`/`Print`
  write `vm::traceback::format_exception`'s text to `sys.stderr`;
  `PyErr_WriteUnraisable`/`FormatUnraisable` add a traceback entry for the current frame
  (`vm::traceback::new_entry_for_frame`) and report through
  `vm::traceback::report_unraisable_exception`.
- `PyErr_Fetch/Restore/GetRaisedException/SetRaisedException/Clear/ExceptionMatches` map to
  `take_exception` / `raise_value` / `clear_exception` / `pending_matches` (W7).
- **Results of C functions** (W5, W4, Tools/W6 for init functions): null with an exception →
  `Err(rt.raised())`; null without → `SystemError("<name> returned NULL without setting an
  exception")`; non-null with an exception pending → `SystemError("<name> returned a result
  with an exception set")` with the pending one as `__cause__` (CPython
  `_Py_CheckFunctionResult`, exact 3.15 text). `-1`-returning slots: `-1` with exception → `Err`;
  `-1` without → `SystemError("error return without exception set")`.
- **C callbacks run from the service** (deallocators, capsule destructors): exceptions they
  leave are reported with `rt.report_unraisable` and cleared.
- Exported functions never leave an exception pending on success, and never clear one they did
  not cause (except the `PyErr_*` APIs whose job it is).

## 8. The type bridge

Every type C sees is a real `PyTypeObject` whose `tp_cache` holds the address of its x2 `Type`
(`type_of_c(tp) -> Option<Gc<Type>>` reads it; null `tp_cache` = not readied). Four origins:

| Origin | Object | Binding |
|---|---|---|
| builtin | the exported static `Py*_Type` (W3) and one static per `Exc` behind `PyExc_*` (W7) | bound at `init`: `tp_cache` = `rt.ty(…)`; `bindings[type] = &static` |
| C static | an extension's `static PyTypeObject` readied by `PyType_Ready` (W3) | x2 type created by `typeops::new_foreign_type` (immutable), rooted in `CapiState::roots`, `bindings[type]` |
| C heap | `PyType_FromSpec*`/`FromMetaclass`, or `tp_alloc` of a metatype (W3) | head kind Type (not NATIVE: a bound type object stays while its x2 type lives, and is released after it dies); x2 type from `new_foreign_type` (a non-heap x2 type named by `tp_name`, ADR 0072); refcounted like any C object |
| mirror | an x2 class or runtime type without a static | head kind Type bound to the x2 type, created on demand by `type_to_c` |

Types made by the C API come from `objects::typeops::new_foreign_type` (bases and namespace
rooted by the caller):

```rust
pub struct ForeignTypeSpec<'a> {
    pub name: Value,          // tp_name (str, module-qualified for extension types)
    pub qualname: Value,      // __qualname__ (str)
    pub module: Value,        // __module__ added when the namespace has none; UNBOUND = none
    pub doc: Value,           // __doc__ added when the namespace has none (None = no docstring)
    pub metatype: Gc<Type>,
    pub bases: &'a [Gc<Type>],// empty = (object,)
    pub layout: InstanceLayout,  // cobject::layout(fields, dict_field, tp_basicsize) over object
    pub flags: TypeFlags,     // own flags (HEAP_TYPE, BASE_TYPE, IMMUTABLE, …); inherited ones added
    pub namespace: Gc<Dict>,  // descriptors already installed
    pub native_data: Value,   // Type::native_data (UNBOUND = none)
    pub c_sizes: Option<[i64; 4]>, // Type::c_sizes (ObjCore; None for non-C types)
}
pub fn new_foreign_type(rt: &mut Rt, spec: &ForeignTypeSpec<'_>) -> PyResult<Gc<Type>>;
// objects::typeobj (shared bodies for C definitions):
pub type ForeignFn = fn(&mut Rt, &'static MethodDef, Value /*self*/, &[Value], Value /*kwnames*/) -> PyResult<Value>;
pub type ForeignGetterFn = fn(&mut Rt, &'static MethodDef, Value) -> PyResult<Value>;
pub type ForeignSetterFn = fn(&mut Rt, &'static MethodDef, Value, Option<Value>) -> PyResult<()>;
```

```rust
pub type TypeToC = unsafe fn(&mut Rt, Gc<Type>) -> PyResult<*mut PyTypeObject>; // borrowed
// W3 implements types::type_to_c and registers it in its init: crate::state().type_to_c = Some(…)
pub unsafe fn types::type_of_c(tp: *mut PyTypeObject) -> Option<Gc<Type>>;
```

- **Flags** (`types/flags.rs`): `tp_flags` from x2 `TypeFlags`: `INT_SUBCLASS→Py_TPFLAGS_LONG_SUBCLASS`,
  `LIST_→LIST_`, `TUPLE_→TUPLE_`, `BYTES_→BYTES_`, `STR_→UNICODE_`, `DICT_→DICT_`,
  `BASE_EXC_→BASE_EXC_`, `TYPE_→TYPE_SUBCLASS`, `HEAP_TYPE→HEAPTYPE`, `BASE_TYPE→BASETYPE`,
  `IMMUTABLE→IMMUTABLETYPE`, `READY→READY`, `SEQUENCE`, `MAPPING`, `METHOD_DESCRIPTOR`,
  `DISALLOW_INSTANTIATION`; plus `HAVE_GC` (C types as declared, x2 classes always),
  `MANAGED_DICT`/`MANAGED_WEAKREF` for x2 classes with a dict/weakref, `HAVE_VECTORCALL` for
  functions and types; never `VALID_VERSION_TAG`, `ITEMS_AT_END`, `INLINE_VALUES`.
- `type_of_c` is Core's (`mirror::type_of_c`); W3 may re-export it as `types::type_of_c`.
- **W3's functions for other areas** (`types/mod.rs`, `types/builtin.rs`, `types/spec.rs`):

```rust
pub(crate) unsafe fn types::type_to_c(rt: &mut Rt, ty: Gc<Type>) -> PyResult<*mut PyTypeObject>; // borrowed
pub(crate) unsafe fn types::is_c_defined(tp: *mut PyTypeObject) -> bool; // C static readied / spec-made
pub(crate) unsafe fn types::native_size(tp: *mut PyTypeObject) -> usize; // CapiState::native_size
pub(crate) unsafe fn types::ensure_ready(rt: &mut Rt, tp: *mut PyTypeObject) -> PyResult<Gc<Type>>;
pub(crate) unsafe fn types::adopt_static(rt: &mut Rt, tp: *mut PyTypeObject, ty: Gc<Type>) -> PyResult<()>;
pub(crate) const types::STATIC_TYPE_INIT: PyTypeObject;      // immortal static header, rest zero
pub(crate) fn types::builtin::static_type(id: BuiltinType) -> *mut PyTypeObject;
pub(crate) const types::spec::MAX_ALIGN: isize;              // _Alignof(max_align_t): 8 arm64-apple, else 16
```

  `types::mirror::present_as_static(rt, ty, "module.Name")` gives the mirror of a Python class
  that stands in for a CPython static type (the datetime capsule's types) the static face:
  no `Py_TPFLAGS_HEAPTYPE` (kept across refills, `TypeRecord::static_face`), the
  module-qualified `tp_name` (ADR 0110), CPython's struct size as `tp_basicsize` and
  `__basicsize__` (`Type::c_sizes`; C subtypes such as pandas' `_Timestamp` put their fields
  right after it, and datetime mirrors keep nothing there: their struct follows from their
  type, and `MirrorFlags::KIND_BIT` holds the synced `fold`), and `tp_dealloc`/`tp_traverse`/
  `tp_clear` that end a C subtype's chain (a Cython deallocator calls its base's, the face's;
  `subtype_dealloc` would restart at `type(op)` and loop).
  `adopt_static` makes a static another area defines (`PyCapsule_Type`, the context types,
  struct-sequence statics) the C face of an existing x2 type; fields already set are kept.
- **Per-type record.** Every bound type object carries a W3 `TypeRecord` behind its
  `tp_subclasses` (origin, filled-from version, owned `tp_name`/`tp_doc`/suites). Nothing else
  may write `tp_subclasses`.
- **Builtin statics** carry CPython 3.15.2's `tp_basicsize`, `tp_itemsize`, offsets and
  `tp_flags` (probed on the oracle), minus `VALID_VERSION_TAG`, `ITEMS_AT_END`,
  `INLINE_VALUES`, heap and managed bits; `HAVE_VECTORCALL` only on `type`,
  `builtin_function_or_method` and `method_descriptor`, whose mirrors hold a vectorcall field.
  `PyBaseObject_Type.tp_new` allocates through `tp_alloc` for types whose instances are C
  blocks (`PyBaseObject_Type.tp_new(t, args, kw)` in an extension's own `tp_new`).
  `tp_bases`/`tp_mro`/`tp_dict` of the statics are filled by `types::init_late`. Exported
  statics of runtime types that are not builtins (`PyEnum_Type`, `Py_GenericAliasType`,
  `PyFrame_Type`, …) are bound there by importing their Python name; those without an x2
  counterpart (`PyCMethod_Type`, `PyInstanceMethod_Type`, `PyModuleDef_Type`, …) are readied
  as C types of their own.
- **Mirrors** take `tp_basicsize`, `tp_itemsize`, `tp_dictoffset`, `tp_weaklistoffset`,
  `tp_alloc` and `tp_is_gc` from their *layout base* (the nearest static or C-defined type on
  the `__base__` chain), `tp_dealloc`/`tp_traverse`/`tp_clear` are `subtype_*` functions
  chaining to it, `tp_free` is `PyObject_GC_Del`; `tp_bases`, `tp_dict` and `tp_mro` are
  references to the C objects of the x2 type's own tuples and namespace (the `tp_mro`
  cycle keeps a class whose type object reached C alive, ADR 0072).
- **Staleness.** A type mirror records the x2 `Type.version` it was filled from; `new_ref` of
  any object whose type mirror is stale refreshes it (KindOps `refresh` of kind Type), and so
  does `type_to_c`. A `__class__` assignment is seen at the next crossing (`ob_type` refresh in
  `new_ref`). A C write to `ob_type` of a type object before `PyType_Ready` (numpy's
  `Py_SET_TYPE(&PyArrayDescr_Type, &PyArrayDTypeMeta_Type)`) selects the metatype.
- **`PyType_Ready`** follows CPython's `type_ready` on the C side; the x2 type comes from one
  `new_foreign_type` (whose `best_base` is x2's `__base__`: for numpy's `float64(floating,
  float)` that is `float`, while `tp_base` stays `floating`), after which the namespace is
  filled (`__new__` wrapper, slot wrappers, methods, members, getsets) and the slot table
  refreshed once. A C type left with `tp_new == NULL` gets x2's `DISALLOW_INSTANTIATION`
  (not inherited, as CPython's heap subclasses find a `__new__`).
  An instance of a static type C has not readied (`PyObject_New` before `PyType_Ready`, f2py's
  `PyFortran_Type`) readies its type when it first crosses into x2 (`mirror::bind_native`,
  statically allocated instances too), as CPython readies it on first attribute access. Test:
  `capi/tests/t_lateready.c`.
- **`PyType_FromSpec*`/`FromMetaclass`/`FromSlots`** derive the metaclass from the bases and
  refuse a requested one whose `tp_new` is not `type`'s, as CPython 3.15. Without a requested
  metaclass, a derived one with its own `tp_new` (an `abc.ABCMeta` base, Cython's
  `cdef class KeyValueMetadata(_Metadata, Mapping)` in pyarrow) gives a type whose metaclass is
  `type`, where CPython raises `TypeError` (ADR 0178). Tests: `capi/tests/t_specmeta.c`
  (`run_t_specmeta.py`, shared; `run_t_specmeta_x2.py`, x2 only).
- **Forward slots** (x2 → C, W4): `PyType_Ready` puts one wrapper per non-null C slot into the
  type dict, as CPython's `add_operators` over `slotdefs`. A wrapper is a native function of
  type `wrapper_descriptor` whose `MethodDef` (leaked, deduplicated by `(slotdef, C function)`
  so identical functions share one definition) is
  `MethodDef::method(name, NativeFn::Foreign(wrapper)).with_data(addr_of ForeignSlot { slotdef, func })`.
  `tp_new` → `MethodKind::New(NativeFn::Foreign(tp_new_wrapper))`, deduplicated by function so
  objects' `__new__` safety check compares C function identity.
  The legacy `tp_getattr`/`tp_setattr` (char* names; numpy f2py's `PyFortran_Type`) have no
  CPython wrapper: `PyObject_GetAttr`/`SetAttr` call them when `tp_getattro`/`tp_setattro` is
  NULL. x2's attribute access goes through the type's `__getattribute__`/`__setattr__`/
  `__delattr__`, so a type with a legacy slot and no own `*o` slot gets x2 wrappers under
  those names (`WrapperKind::Legacy*`: `str` check, `PyUnicode_AsUTF8`, `tp_setattr(obj, name,
  NULL)` for deletion); unlike CPython they appear in the type's `__dict__`. Test:
  `capi/tests/t_legacyattr.c`.
- **`object.__new__` on C types** (`objects::descr::call_new`, CPython's `tp_new_wrapper`
  check): a C type whose instances are C blocks and that inherits `object`'s `tp_new` holds
  the wrapper of that C function bound to `object` (x2's own `object.__new__` cannot build C
  blocks). When `object.__new__(Sub)` finds that wrapper as the static base's `__new__`, it
  runs it with `Sub`, as CPython's `object_new` would (zope.interface's
  `object.__new__(_ImmutableDeclaration)`); any other static base whose `__new__` differs is
  still "not safe". The other exception: while a static type's C `tp_new` runs a static-face
  class's Python `__new__` for `Sub` (`Rt::with_static_construction`, set and restored by the
  `NEAREST` `tp_new` bridge, below), `object.__new__(Sub)` skips that check for exactly
  `Sub`: it plays CPython's `type->tp_alloc` in `datetime_new` (pandas' `_NaT` has its own
  `tp_new` between `NaTType` and `datetime`). Subtypes whose instances are C blocks get no
  mark. Tests: `capi/tests/t_builtinsub.c` (`Plain`, `Owned`, `Stamp`).
- **Reverse slots** (C → x2, W4): a type mirror's `tp_*`/`nb_*`/`sq_*`/`mp_*`/`am_*`/`bf_*` are
  non-null exactly when the dunder exists on the x2 type, pointing at Rust ports of CPython's
  `slot_*` functions (lookup on `Py_TYPE(self)`, `GENERIC`) where it comes from Python code.
  Where it comes from a builtin, the slot runs that builtin's own dunder, as the builtin's C
  slot does, even on a subtype that overrides it (C code calls `Base->tp_X(subtype_obj, ...)`
  from the subtype's own slot): the builtins of `slots_rev::DEDICATED` (`object`, `int`,
  `float`, `str`, `dict`, ...) have per-(type, slot) functions (const generics); every other
  builtin, every static type a native module defines (`weakref.ref`, `collections.deque`:
  no `HEAP_TYPE`, not made by the C API), and every static-face class (`present_as_static`,
  whose Python dunders stand for C slots), has the `NEAREST` family, which resolves its owner
  at call time as the first such class on the MRO of the receiver's type (of the `subtype` argument
  for `tp_new`; binary operators take the operand whose owner's slot is the called bridge),
  skipping extension types. Python subclasses that do not override the dunder share the
  bridge. `tp_new` runs a native static type's `__new__` body with `cls = subtype` and a
  static face's Python `__new__` under `Rt::with_static_construction`. Test cases:
  `t_builtinsub` (`Error`, `static_property`, `Stamp`, `Tick`, `TaggedRef`).
- **The slotdefs table** (`types/slotdefs.rs`, W4, CPython 3.15.2 `typeobject.c` order):

```rust
pub enum SlotSuite { Type, Async, Number, Sequence, Mapping, Buffer }
pub struct SlotDef {
    pub name: &'static str,          // dunder
    pub suite: SlotSuite,            // which struct holds the pointer
    pub offset: usize,               // byte offset inside that struct
    pub id: c_int,                   // Py_tp_*/Py_nb_*/… id of typeslots.h (0 if none)
    pub wrapper: WrapperKind,        // CPython wrap_* function the forward wrapper implements
    pub doc: &'static str,           // CPython's slot doc ("Return self+value.")
    pub keywords: bool,              // PyWrapperFlag_KEYWORDS (tp_init, tp_call, tp_new)
    pub sequence_slot: bool,         // MethodDef::as_sequence_slot
}
pub static SLOTDEFS: &[SlotDef];
pub struct ForeignSlot { pub slotdef: &'static SlotDef, pub func: *const c_void }
```

- `tp_finalize` gets a `__del__` wrapper (as CPython's slotdefs); the wrapper sets the head's
  `FINALIZED` flag, and `PyObject_CallFinalizerFromDealloc` (W2) skips finalized objects, so a
  finalizer run from the companion's `__del__` is not repeated by the C deallocator.
- **Method/getset/member definitions** (W5): each C `PyMethodDef` becomes a leaked
  `MethodDef` with `NativeFn::Foreign(trampoline_for_flags)` and `data` = the `PyMethodDef`
  address; `PyGetSetDef`/`PyMemberDef` become `MethodKind::ForeignGetSet(get, set)` with `data`
  = a leaked `ForeignAccessor { def: *const c_void, kind }`; members additionally `.as_member()`.
  The setter of a read-only accessor raises CPython's exact message itself.

## 9. Extension instances (`CObject`)

`objects::cobject` (Core, in `crates/objects`):

```rust
#[repr(C)] pub struct CObject { header: GcHeader, block: Cell<usize> }   // ObjKind::CObject
pub fn cobject::register(rt: &mut Rt);                         // idempotent kind registration
pub const fn cobject::layout(fields: u16, dict_field: u16, basic_size: u32) -> InstanceLayout;
pub fn cobject::alloc(rt: &mut Rt, ty: Gc<Type>, block: usize) -> PyResult<Gc<CObject>>;
impl CObject { pub fn block(&self) -> usize; pub fn set_block(&self, block: usize); }
```

- **Type layout**: a C type over `object` has `InstanceLayout { kind: CObject, basic_size:
  tp_basicsize, fields/dict_field }` — `basic_size` is the C size, so objects' solid-base and
  layout-conflict rules match CPython's `tp_basicsize` comparison. Python subclasses append
  fields as for any family. A C type adding C fields to a Python class whose solid base is
  `object` (`_pydatetime.tzinfo`, `__slots__ = ()`) is laid out the same way (ADR 0110);
  `PyType_GenericAlloc` of an `Instance`-family type over `object` calls `instance::new`
  directly (no `object.__new__`).
- **Lifecycle** (W2 owns allocation, Core owns release):

| State | Meaning | At `ob_refcnt == 0` |
|---|---|---|
| C-primary | block allocated by `tp_alloc`, `value = UNBOUND` | `tp_finalize` (once) then `tp_dealloc`, synchronously in `_Py_Dealloc` |
| bound | first crossing created the companion (`cobject::alloc`; registered for finalization when its type has a finalizer, `__del__` or a C `tp_finalize`, or is a Python class: §10.5), `bindings[companion] = block`, `value` = companion | nothing; the companion owns the block |
| companion dead, type without finalizer | the binding sweep finds the companion unreachable | Core unbinds the block (`companion.set_block(0)`) and queues it; the service runs `tp_dealloc` (the common case: no finalizer queue, no per-object registration) |
| companion dead, type with finalizer | the collector found the companion unreachable; the finalizer queue calls `CapiHooks::finalize` | Core runs `tp_finalize` (if set, once), then `tp_dealloc` if the count is still 0; otherwise the block stays (resurrected) and is re-bound to the same companion |
| static | `PyObject_HEAD_INIT` instance | companion created on first crossing and rooted forever |

- `tp_free` of a bound or once-bound block clears the companion's `block` (later use of the
  dead shell raises `SystemError("…: C object was deallocated")`).
- **Attributes**: generic x2 lookup over the type dict and the companion's dict field; types
  with `tp_dictoffset > 0` keep the dict in the C slot (W3 installs the accessor; follow-up
  hook §17). `__class__` assignment updates `ob_type` at the next crossing.
- **Weakrefs**: `SUPPORTS_WEAKREF` when `tp_weaklistoffset != 0` or `Py_TPFLAGS_MANAGED_WEAKREF`;
  `PyObject_ClearWeakRefs(block)` is a no-op.
- **Builtin-layout bases** (np.float64, np.str_, np.bytes_, C tuple subclasses): not CObject;
  the instance is an x2 object of the builtin family whose mirror has the larger size and the
  NATIVE flag (W2 decides by the *best base*, W10/W11/W12 fill the kind fields).

## 10. Collector hooks

### 10.1 The record (in `crates/objects`, `runtime.rs`)

```rust
pub struct CapiHooks {
    /// C references to an existing mortal heap mirror, excluding X2_REF and borrow pins.
    pub c_refcount: fn(Value) -> u32,
    /// Reports C-held x2 values (Rt::report_roots, after the runtime's own roots).
    pub report_roots: unsafe fn(state: *mut (), roots: &mut gc::Roots<'_>),
    /// Weak sweep of the bindings (Rt::sweep_weak, after the runtime's tables).
    pub sweep_weak: unsafe fn(state: *mut (), liveness: &gc::Liveness<'_>, th: &abi::Thread),
    /// Safe-point work: releases, deferred deallocations (Rt::service_capi); true when it
    /// released or freed any C object (explicit gc.collect() runs another pass then).
    pub service: fn(&mut Rt) -> bool,
    /// A dead CObject companion popped from the finalizer queue (objects::finalize).
    pub finalize: fn(&mut Rt, Gc<CObject>),
    /// The C dict slot (`tp_dictoffset`) of an extension instance: `None` = the type has no
    /// slot, `Some(None)` = empty slot (W3: `types::c_dict_get`).
    pub c_dict_get: fn(&Rt, Gc<CObject>) -> Option<Option<Gc<Dict>>>,
    /// Creates the dict in an empty C dict slot (W3: `types::c_dict_make`).
    pub c_dict_make: fn(&mut Rt, Gc<CObject>) -> PyResult<Option<Gc<Dict>>>,
    /// Replaces (or clears, `None`) the C dict slot; `false` when the type has none (W3:
    /// `types::set_c_dict`).
    pub set_c_dict: fn(&mut Rt, Gc<CObject>, Option<Value>) -> PyResult<bool>,
}
impl Rt {
    pub const fn set_capi_hooks(&mut self, hooks: &'static CapiHooks, state: *mut ());
    pub const fn clear_capi_hooks(&mut self);
    pub const fn capi_state(&self) -> *mut ();               // null before set_capi_hooks
    pub const fn capi_hooks(&self) -> Option<&'static CapiHooks>;
    pub fn service_capi(&mut self);               // runs hooks.service when set and nothing is pending
}
```

`vm::VmThread::service_collector_queues` calls `rt.service_capi()` after the finalizer loop
(poll service, `gc.collect()`, exit). `objects::finalize::finalize` hands a dead `CObject`
companion to `CapiHooks::finalize` after running a Python `__del__` of its class, if any.

### 10.2 `_Py_Dealloc(op)` (refcnt.rs)

| Object | Action |
|---|---|
| no head (static) | nothing |
| tag RAW | `fatal` (a RAW block is not an object) |
| DEALLOC, BOUND or QUEUED set | nothing (in progress / owned by its x2 object / on a Core list) |
| NATIVE, not bound (or ORPHAN) | scope-entered `tp_finalize` (once) then `tp_dealloc`; `tp_dealloc == NULL` frees the block |
| IMMEDIATE | drain list (§5.2) |
| ORPHAN or C-primary non-native | kind `clear`, pins `clear`, decref `ob_type`, free |

### 10.3 What the hooks do (gc_hooks.rs)

- **Root invariant.** At every collection, every bound C object (`BOUND`, x2 value `v`) with
  `ob_refcnt > 0` whose `v` that collection could free is reported as a root. `Py_INCREF` is an
  inline macro in the headers (`refcount.h` kept as CPython's), so a pointer whose count was 0
  (stored-then-released, or a stale borrowed pointer) can become C-held without x2 seeing it:
  completeness comes from scanning counts at collection time, never from a list maintained on
  increments. `gc::Roots::kind()` says which collection asks:
  - **Minor**: only young x2 objects can be freed. `report_roots` scans the counts of
    `CapiState::young`: new bindings and any whose x2 objects survived the preceding minor
    only for finalization. The post-finalizer sweep keeps those bindings listed until the
    object dies or promotes.
  - **Major**: trial deletion (§10.4) roots only the counted objects referenced from outside
    the traversable C objects; the others are kept by the edges the collector follows.
  - **Verifier** (`Roots::is_verify()`): `report_roots` scans the counts of every binding.
  Tests: `capi/tests/t_roots.c` (young and old objects taken with an inline `Py_INCREF` from a
  container or after release, container dropped, `gc.collect(0)`/`gc.collect()`), plain and under
  `--gc-stress`/`--gc-verify`; `crates/capi/tests/core.rs` (`c_references_keep_objects_alive*`).
- **report_roots**: as the invariant says, then `CapiState::roots`.
- **sweep_weak** (called with liveness after finalizer resurrection, so an object a dead `__del__`
  object still reaches is not swept): a minor collection visits only `CapiState::young` (bound
  heads listed with their `link` index; `mirror::unbind` unlists, so minors need no hash
  lookups; older objects are live in a minor; a surviving extension block moves to
  `CapiState::natives`); a major one visits every binding and every listed extension block
  (`young` is emptied into `natives` first). Every sweep advances `CapiState::epoch` (§5.3). An
  extension block whose companion died is unbound and queued for `tp_dealloc` unless the
  companion's type has a finalizer. For every visited binding whose x2 object is not
  live: remove the entry; clear BOUND; if the C object's count is 0 queue it on `release`
  (QUEUED), else mark ORPHAN (`value = UNBOUND`). Request `POLL_WEAKREF` on `th` when anything was queued. No
  allocation, no C code, no Python.
- **Explicit `gc.collect()`** (ObjCore, builtins `gc/runtime.rs`) loops collect +
  `service_collector_queues` up to 16 passes while a pass queued finalizers or the C API service
  released something (`Rt::capi_releases()`), so a chain of C references held by dying blocks
  (view → base → element) is freed within one `gc.collect()` (one level per pass).
- **service** (nothing pending; also reached from `gc.collect()`/polls while a C call is in
  progress): release every queued head — kind `clear`, pins `clear` (may cascade into C
  deallocators), decref `ob_type`, free; then empty `drain`, but only at `CallScope` depth 0
  (drained immediates may still be used by the C code below a nested call).
  Runs repeatedly until both lists are empty; re-entrant calls return at once.
- **finalize(companion)**: `block = companion.block()`; if 0 or headless (static) return;
  `companion.set_block(0)`, unbind the block; if C holds it (`ob_refcnt > 0`) it stays as a
  C-primary object (a later crossing creates a new companion); else `dealloc_native` (the C
  deallocator calls `PyObject_CallFinalizerFromDealloc` itself, as CPython requires of types
  with `tp_finalize`). Exceptions left behind are reported as unraisable.

### 10.4 Cycles (cycles.rs, ADR 0051)

Reference cycles through C objects are collected at major collections, CPython's way:

- **Tracking.** `PyObject_GC_Track`/`UnTrack`, `PyType_GenericAlloc` of GC types and freeing a
  block keep `CycleState::tracked` (index in the head's `track`; `TRACKED` flag). Only tracked
  blocks are traversed (untracked ones may be half-built).
- **Owners.** The C references trial deletion explains: a tracked GC block's `tp_traverse`
  referents, any headed object's pins, a bound tuple mirror's items. References from anything
  else (untracked or non-GC blocks, statics, C globals and locals) are external.
- **Trial deletion** (`report_major`, every root report of a major except the verifier's): every
  counted bound object and tracked C-only block starts at its count, each owned reference of a
  bound object or tracked C-only block is subtracted, and only those left above zero are roots
  (a bound one's value; a C-only one is marked `REACHED` and traversed).
- **Edges.** A companion's trace (`cobject::set_trace_hook`, `cycles::trace_block`) runs its
  block's `tp_traverse` and reports bound referents' values; during a major's marking C-only
  tracked referents are marked `REACHED` and traversed in turn. The census follows the same
  edges without marking (so `gc.collect()` counts a C-object/list cycle as CPython does); the
  verifier's walk sees none. Pins and tuple items are not followed: they mirror x2 references
  of their owner's value (a stale pin's referent may die, as CPython's dangling borrowed
  reference would).
- **Final phase.** Blocks have no write barrier, so the final root report re-traverses every
  tracked block that is live: `REACHED` C-only blocks and bound blocks whose companion is
  marked (`Roots::is_live`).
- **Garbage** (major `sweep_weak`, after finalizer resurrection): a counted object whose value
  died, and a tracked C-only block never reached, is held (one reference) on
  `CycleState::garbage`; C-only ones are counted for `gc.collect()` (`Rt::note_capi_cyclic`).
- **Breaking** (`clear_garbage`, first step of the service): runs each tracked GC object's
  `tp_finalize` not run yet (`FINALIZED`); if one ran, only releases the holds (the next
  collection retries, as resurrection is possible); else calls each tracked object's `tp_clear`,
  releases a type mirror's `tp_mro` (`types::mirror::clear_owned`, CPython's `type_clear`;
  `tp_base` stays for the `subtype_dealloc` of its instances in the same garbage) and drops
  every pin, then releases the holds, so counts reach
  zero and `tp_dealloc` runs.
- **Owned mirror storage.** Trial deletion (`cycles::owned`) subtracts every reference a
  bound mirror's own C storage holds: `tp_traverse`, pins, tuple items, slice
  `start`/`stop`/`step`, builtin-function `m_self`/`m_module`, descriptor `d_type`/`d_name`,
  datetime `tzinfo`, code fields, module `md_name`, and a class mirror's `tp_base`/`tp_bases`/
  `tp_mro`/`tp_dict` while they are its x2 type's (`types::mirror::visit_owned`; without them
  every class whose type object reached C stayed alive through its own `tp_mro`), so cycles
  through any of them are collected (cells hold their value through pins). Test:
  `capi/tests/t_builtinsub.c` ("classes die").
- **Heap types outlive their C instances** (CPython: each instance holds a reference to its
  type, released by `subtype_dealloc` after the base deallocator). A companion or NATIVE
  mirror whose class is a Python class is registered for finalization when bound
  (`mirror::bind`): a collection that finds it dead keeps it and its class alive one more
  cycle, and `gc_hooks::finalize` runs its C deallocator then (Python code that deallocator
  runs sees the class, its attributes and methods; greenlet's `green_dealloc` kills the
  greenlet). A C-only tracked block's reference to its class (`subtype_traverse`) stays
  unexplained in trial deletion, so the class lives until the block is deallocated. A class in
  the same cycle as its instances dies in the collection after their deallocation, with full
  access in between (CPython clears the class's dict first). Defensive: orphaning a type
  mirror clears its `tp_cache` (`type_of_c` answers `None`, `PyType_IsSubtype` walks
  `tp_base`), and `PyType_Ready` of an orphaned type mirror raises `SystemError`. Test:
  `t_builtinsub` ("garbage with class", "instances before class").
- **`DEBUG_SAVEALL`.** An explicit collection that keeps its garbage gives each C-only member
  its x2 value (a companion) instead of clearing it; `gc.garbage` lists it after the
  Python-visible members (`capi::take_saved_garbage`). Test: `capi/tests/t_cycles.c`.

## 11. Memory

- `PyObject_Malloc/Calloc/Realloc/Free` (W2) allocate RAW-tagged blocks with a head; `PyObject_Init`
  turns a RAW block into an object (tag OBJECT, kind by best base). `PyObject_Free` of a headless
  pointer is a `fatal` error; of a head with live binding: frees after unbinding.
- `PyMem_*` and `PyMem_Raw*` (W2) are the system allocator (`libc::malloc` family), 16-byte
  aligned, `PyMem_Malloc(0)` returns a unique non-null pointer as CPython.
  The `PyMem_Raw*` front ends record successful allocations and resizes on the tracing
  thread in tracemalloc domain 0 and remove them on free (ADR 0024).
- Every head allocation and `PyTraceMalloc_Track(domain, ptr, size)` call adds to the heap's
  external bytes (`Heap::note_external_alloc`), and the matching free/`Untrack` subtracts
  (`note_external_free`), so C memory paces collections.
- **Implementation (W2, ADR 0054).** `mem.rs`: the three `PyMemAllocatorEx` domain tables and
  the arena allocator are process statics (usable before `init` and, for RAW, from any thread);
  `PyMem_GetAllocator/SetAllocator` copy them; `PyMem_SetupDebugHooks` (also run by `alloc::init`
  when `PYTHONMALLOC` is `debug`/`*_debug`) installs CPython's RAW/MEM debug hooks unchanged and
  an OBJ hook without prefix (thread check, `0xCD` fill). `alloc.rs`: `obj_malloc/obj_calloc/
  obj_realloc/obj_free` (`pub(crate)`) are the OBJ defaults; `PyObject_Free` of an OBJECT-tagged
  block unbinds it (a companion's `block` becomes 0), clears its pins and frees it without
  touching `ob_type` (as `tp_free`); a QUEUED, FREED or foreign pointer is `fatal`.
  `PyObject_Realloc` (`_PyObject_GC_Resize`) of a bound object rebinds it and its companion.
  `PyObject_Init` on a RAW block: kind from the type's best builtin base (`Native`, `Type`,
  `Float`, `Complex`, `Tuple`, …), `NATIVE` when `tp_basicsize` exceeds the base's; on memory
  without a head: static immortal object. `_Py_NewReference`/`_Py_NewReferenceNoTotal` set the
  count to 1 without touching `ob_type` or its reference, as CPython: a RAW block (whose
  `ob_type` the caller set) becomes an object as under `PyObject_Init`; an OBJECT block whose
  `tp_dealloc` kept the memory (a C free list, asyncpg's `Record`) is revived, its `DEALLOC` and
  `ORPHAN` flags cleared so that its next death deallocates it again (`NATIVE`, `TRACKED`,
  `FINALIZED`, the kind and the pins stay); memory without a head stays static immortal; a
  FREED block is `fatal`. Test: `capi/tests/t_newref.c`. `PyType_GenericAlloc` makes C-primary blocks for
  `Native`/`Type`/`Float`/`Complex`/`Tuple` kinds (zeroed, `ob_size = nitems`, TRACKED for GC
  types) and otherwise the x2 object through the builtin base's `__new__` (bytes: `nitems`
  zero bytes), returning its mirror. `PyObject_CallFinalizer` runs `tp_finalize` once per object
  for GC types (`FINALIZED`, set before the call) and at every call otherwise, as CPython;
  `alloc::finalize_once` (the `__del__` wrapper) sets `FINALIZED` for any type. For a non-GC type
  the flag means "already finalized for this death": `PyObject_CallFinalizerFromDealloc`
  consumes it (clears it, skips the finalizer) and Core's companion hook clears it when the
  object resurrected. `PyObject_CallFinalizerFromDealloc` resurrects to count 1 around the
  finalizer and clears `DEALLOC` when it resurrected the object (-1).
  `PyObject_GC_IsTracked` is TRACKED, or BOUND and not NATIVE, for GC types. `PyGC_*` drive
  `Heap::automatic_collection`; `PyGC_Collect` collects fully and serves the collector queues
  with the pending exception saved. `tracemalloc.rs`: a process-wide `(domain, ptr) → size`
  table for external byte accounting; `Track` and `Untrack` also report per-block traces
  and return 0 while tracemalloc is active, or `-2` otherwise (ADR 0024).

## 12. Symbol export

- Every exported function/datum is listed in `capi/exports.txt` (Tools generates it from the
  header declarations and the crate). `crates/capi/src/exports.rs` (Tools) holds a generated
  `#[used] static KEEP: [*const (); N]` referencing every symbol, so codegen and fat LTO keep
  them; the link flags (Tools, via Main) export them from the `x2` executable
  (`-Zexport-executable-symbols`, `-Wl,-exported_symbols_list` on macOS, `--dynamic-list` on
  Linux). A function missing from the list is a gate failure, not a link error at load time.
- Adding an exported symbol = defining it in your file; Tools regenerates `exports.txt`/`exports.rs`.

## 13. Variadic functions

`c_variadic` is stable in the pinned toolchain (`core::ffi::VaList`, stable since 1.99; the
standard doc example defines `unsafe extern "C" fn my_func(count: u32, ap: ...)` without a
feature gate). Syntax every owner uses:

```rust
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_Format(exception: *mut PyObject, format: *const c_char, mut args: ...) -> *mut PyObject {
    // SAFETY: …
    unsafe { PyErr_FormatV(exception, format, args) }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_FormatV(exception: *mut PyObject, format: *const c_char, mut args: VaList<'_>) -> *mut PyObject { … }
```

Read arguments with `unsafe { args.next_arg::<T>() }` where `T` is one of `c_int`, `c_uint`,
`c_long`, `c_ulong`, `c_longlong`, `c_ulonglong`, `isize`, `usize`, `f64`, `*const T`, `*mut T`
(C promotions: `char`/`short` arrive as `c_int`, `float` as `f64`). `VaList` is ABI-compatible
with `va_list` (pass it to `libc::vsnprintf`), `Clone` is `va_copy`. Variadic functions in
3.15 headers: `PyArg_Parse`, `PyArg_ParseTuple`, `PyArg_ParseTupleAndKeywords`,
`PyArg_UnpackTuple`, `Py_BuildValue`, `_Py_BuildValue_SizeT`, `PyObject_CallFunction`,
`PyObject_CallMethod`, `PyObject_CallFunctionObjArgs`, `PyObject_CallMethodObjArgs`,
`PyTuple_Pack`, `PyErr_Format`, `PyErr_WarnFormat`, `PyErr_ResourceWarning`,
`PyUnicode_FromFormat`, `PyBytes_FromFormat`, `PyOS_snprintf`, `PySys_WriteStdout/Stderr`,
`PySys_FormatStdout/Stderr`; each has a `V` form taking `VaList` where 3.15 declares one
(`PyErr_FormatV`, `PyUnicode_FromFormatV`, `PyBytes_FromFormatV`, `Py_VaBuildValue`,
`PyArg_VaParse`, `PyArg_VaParseTupleAndKeywords`, `PyOS_vsnprintf`). Check the header of each
function you own.

## 14. Threads (ADR 0088, design `docs/design/threads.md` §12; supersedes ADR 0071 §3)

OS threads run Python under a GIL. Every OS thread that uses the C API has a thread state
**record** (`runtime.rs`): CPython's 888-byte `PyThreadState` first (a record pointer is a
`PyThreadState*`), then its binding to a vm `ThreadState`, the `Detached` token of a
`PyEval_SaveThread`, and the `adopted`/`borrowed` marks. Two thread-locals per OS thread:
`THIS` (the thread's own record, CPython's gilstate TSS) and `ATTACHED` (the record it holds the
GIL with; "the current thread state").

- **Records.** The main record is made at init for the vm main state. A thread x2 started gets
  one on its first C API use while it holds the GIL (`adopt_running`); a thread exit hook frees it.
  `PyThreadState_New` makes an unbound record; its first `PyEval_RestoreThread` adopts the OS
  thread (`vm::threads::adopt_foreign`: a `ThreadKind::Foreign` vm state, registered, GIL taken).
- **`PyEval_SaveThread`** detaches the record and releases the GIL for real
  (`VmThread::detach(vm, floor)`), with the innermost driver's native floor as the parked range:
  the frames below it, C code included, hold no heap value the collector needs (vm.md §13), so no
  running C frame is scanned. C code keeps what it uses meanwhile alive through references it
  owns (counts are roots). **`PyEval_RestoreThread`** takes it back (`VmThread::attach`).
  On a thread `_x2.interrupt` can target, the release arms the interrupt kick and the
  restore disarms it: an interrupt meanwhile sends the thread `SIGURG`, so the system call it
  blocks in fails with `EINTR` (ADR 0209).
  `PyThreadState_Swap` = Save of the old + Restore of the new; `PyEval_AcquireLock`/`ReleaseLock`
  act on the calling thread's own record.
- **`PyGILState_Ensure`**: attached already → counter + 1, `LOCKED`; the thread's record is
  detached → Restore; the thread runs an x2 state whose GIL x2 itself released (a callback
  from C code a native function runs without the GIL) → take the GIL over that state
  (`borrowed`); otherwise a foreign thread → adopt it with a new record. `UNLOCKED` paths open a
  thread scope (depth + 1, so mirrors the C code borrows are not drained). **`PyGILState_Release`**
  undoes it: counter − 1; an adopted record whose counter reaches 0 ends the thread's Python
  (`vm::threads::finish`: exit hooks, unregister, release for good); a borrowed one releases
  without a token (x2 re-takes the GIL itself); else `PyEval_SaveThread`.
  `PyThreadState_DeleteCurrent` ends an adopted thread the same way.
- **Per-thread scopes.** Scope depth, drain list and trashcan state live with the attached VM
  thread block; no scope is swapped into a shared binding field. A hand-off invalidates C call
  marks that refer to another holder's young-mirror epoch.
- **Fork-child reset.** `capi::before_fork_threads_reset` removes vanished C thread records
  before VM thread blocks are unlinked. The VM retains the survivor as main and replaces its
  GIL; `capi::after_fork_child` then updates the binding and joined lock to the new GIL.
- **Shared registries** (`cfunction`, `descr`, `dynload`) are process statics used under the GIL
  (`GilShared`), not thread-locals.
- **`PyThread_start_new_thread`** starts an OS thread running `func(arg)` without Python state
  (16 MiB stack, or `PyThread_set_stacksize`); returns its pthread ident. **`PyMutex_Lock`**
  contended while attached waits with the GIL released. `PyThread_*` locks and TSS keys work
  from any thread. **`Py_AddPendingCall`** works from any thread; the calls run on the main
  thread (the dedicated main-block poll bit is independent of collector work).
- **Checks.** `crate::rt()` (debug) and the memory debug hooks require `holds_gil_here()`
  (an attached record, or a thread x2 runs under the GIL). `PyThreadState_SetAsyncExc` reaches
  any registered thread, parked or running (`VmThread::post_async_exception`): a class is
  instantiated by the target at its next poll, anything else raises `SystemError` there.

## 15. Deviations from CPython (each with an ADR)

| Deviation | ADR |
|---|---|
| `ob_refcnt` counts C references only; `Py_REFCNT`/uniqueness tests cannot see x2 references | 0050 |
| `PyUnstable_Object_IsUniquelyReferenced` is 0 for objects visible to Python, so numpy's `ndarray.resize()` with the default `refcheck=True` raises for them (use `refcheck=False`, as on PyPy) | 0073 |
| `tp_dealloc`/`tp_finalize` of Python-visible extension objects run at a safe point after the companion becomes unreachable, not at the last reference | 0051 |
| Reference cycles through C objects are not collected (E5) | 0051 |
| `x is y` on ints/floats that crossed into C separately may be false; C object addresses are 16-byte aligned | 0052 |
| `PyTupleObject` keeps CPython's layout with materialized items (E3 listed it as opaque) | 0053 |
| Pins keep borrowed referents alive while their owner lives (later than CPython) | 0050 |
| Unfilled list slots (`PyList_New(n)`, `PyList_SetItem(l, i, NULL)`) hold `None` | 0058 |
| `PySet_Add` fills any frozenset whose C reference count is 1 | 0058 |
| `PyList_SET_ITEM`/`PyCell_SET` hand the replaced item's pin reference to the caller | 0058 |
| Fresh strings/bytes are modifiable while C holds the only C reference; capsule destructors and C `bf_releasebuffer` run at the next safe point (an unreleased temporary derived memoryview holds the C export until collected); every str is compact; `CHECK_INTERNED` is 2 only for immortal interned strings; no MBCS/code-page functions | 0070 |
| `PyTraceMalloc_Track/Untrack` return -2 (no traces) but count the bytes; OBJ debug hook adds no prefix; a second explicit `obj.__del__()` of a GC extension object is a no-op; `PyGC_Collect` notifies `gc.callbacks` asynchronously; `PyUnstable_GC_VisitObjects` skips C blocks that never crossed into Python | 0054 |
| Interpreters that load extensions share one C API lock (they do not run in parallel); single-phase modules are refused also in legacy subinterpreters; `Py_NewInterpreter*`/`Py_EndInterpreter` keep failing as in 0071 §1; C code without the GIL must not read the binding-filled fields of static types | 0113 |
| In non-checking subinterpreters (`check_multi_interp_extensions=False` or `_imp._override_multi_interp_extensions_check(-1)`), multi-phase extensions without `Py_MOD_PER_INTERPRETER_GIL_SUPPORTED` get per-binding copies of their writable static data sections (splitting process-global C state even for `Py_MOD_MULTIPLE_INTERPRETERS_SUPPORTED` modules), wait for other bindings' candidate detaches before promotion, and pin the C API lock during GIL-released calls from those images (waiting under pin on another C-API interpreter deadlocks; heap reachable only from a copy leaks without `m_free`, static-constructor heap is shared, TLS is not swapped) | 0205 |
| Extensions' import slots for `getenv`/`setenv`/`unsetenv`/`putenv` (Linux also `secure_getenv`/`clearenv`) point to x2's wrappers, which use the private environment of a subinterpreter with `_x2.private_os_state` and fall through to the C library otherwise: the function's address differs from `dlsym(RTLD_DEFAULT, …)`; `putenv` into a private environment copies its string | 0208 |
| `Py_FinalizeEx` does not finalize; `PyCode_NewEmpty`/`PyUnstable_Code_New*` make stand-ins that report the given fields and raise `SystemError` when run; `PyFrame_New` frames start at `f_lasti` 0; `PyRun_AnyFile*` never runs an interactive loop | 0071 |
| Stable-ABI binaries (`.abi3*.so` and, since ADR 0123, `.abi3t*.so`): modules whose `Py_mod_abi` lacks `PyABIInfo_STABLE` are refused, as are CPython's version-specific `.cpython-315{,t}-*.so`; inline `Py_SIZE` (limited API < 3.15) of a list/bytearray reads the length of its last hand-out or C API change; `PyModuleDef_Init` gives pre-3.14 definitions the static immortal header | 0078, 0123 |
| C method errors name the descriptor for bound calls; x2 builtins show a synthesized `PyMethodDef` (`METH_VARARGS\|METH_KEYWORDS`, raising entry); C writes to the synthesized definitions of x2 builtins are not reflected; `PyFunction_SetVectorcall` ignored, function watchers never fire; `PyWrapper_New` checks the receiver | 0059 |
| `PyMonitoring_EnterScope` never sets the bits of the `sys.setprofile`/`sys.settrace` adapters (tools 6, 7) and events fired from C do not reach them; `C_RETURN`/`C_RAISE` states follow `CALL` and `BRANCH` either branch direction (CPython reads past its table); event numbers past `BRANCH` raise `ValueError` | 0180 |
| A C function's result whose C object was made during the call, and a `PyLong_From*`/`PyFloat_FromDouble` number x2 never read, are freed when C no longer counts them, though Python may still hold the value: an uncounted C pointer kept to such an object dangles (§5.2, §5.3) | 0125 |

## 16. Wave-1 areas

Every area reads §1–§8 and §15. Extra sections and the `_PyX2_*` functions Tools' headers
call are listed per area. Symbol counts are from the numpy 2.5.5 inventory
(`docs/design/capi-study.md` §5.1); each area also owns the rest of its CPython header family.

| Area | Files | numpy symbols | Also read | Header helpers owned |
|---|---|---|---|---|
| W2 memory/alloc (**CapiW2**) | `alloc.rs`, `mem.rs`, `tracemalloc.rs` | 28 | §4, §9, §10, §11 | — |
| W3 types (**CapiW3**) | `types/{mod,ready,spec,flags,builtin,mirror}.rs` | 18 | §4, §8, §9 | — |
| W4 slots (**P15Vm**) | `types/{slotdefs,slots_fwd,slots_rev}.rs` | dispatch for all | §8, §3.4 | — |
| W5 callables (**CapiW5**) | `descr.rs`, `cfunction.rs`, `call.rs` | ~12 | §3.4, §7, §8 | `PyMethod_Function`, `PyMethod_Self`, `PyInstanceMethod_Function`, `PyFunction_Get*` |
| W6 modules/import (**P15Tools**) | `module.rs`, `import.rs`, `sys.rs` | 12 | §3.2, §4.3 (Module) | — |
| W7 errors (**P15Corpus**) | `errors.rs`, `exceptions.rs`, `warnings.rs`, `traceback.rs` | 59 | §7 | — |
| W8 args/format (**BuiltinsCore**) | `getargs.rs`, `buildvalue.rs`, `format.rs` | 9 + variadic calls | §5, §13 | — ; formatter interface: `pub(crate) unsafe fn format::format_v(rt, format: *const c_char, args: VaList<'_>) -> PyResult<Value>` (`PyUnicode_FromFormatV`'s engine, used by `PyErr_Format*`/`PyErr_WarnFormat` and `PySys_Format*`); `format::PyOS_vsnprintf` for `PySys_Write*` |
| W9 object/abstract (**CapiW9**) | `object.rs`, `abstract_.rs`, `slice.rs` | 71 | §5, §6, §7 | — ; rule: decisions read `Py_TYPE(o)`'s slot suites; actions call the C slot directly when `types::is_c_defined(Py_TYPE(o))`, else the objects protocols. Shared helpers: `object::null_error`, `object::bad_internal_call`, `object::type_name(op, limit)`, `object::str_from_c`, `slice::from_indices`; `PySliceObject` is defined in `slice.rs` |
| W10 numbers (**P15Unicode**) | `number.rs`, `long.rs`, `float.rs`, `complex.rs`, `boolobject.rs` | 69 | §4.3–4.4, §9 (float/complex subtypes) | `_PyX2_LongIsCompact`, `_PyX2_LongCompactValue` |
| W11 containers (**VmIter**) | `tuple.rs`, `list.rs`, `dict.rs`, `set.rs`, `cell.rs` | 43 | §4.4, §5.1 | `_PyX2_TupleSetItem`, `_PyX2_ListGetItem`, `_PyX2_ListSetItem`, `_PyX2_ListItems`, `_PyX2_CellGet`, `_PyX2_CellSet`, `PyDict_Size`, `PySet_Size` |
| W12 text/buffers (**LibNet**) | `unicode.rs`, `codecs.rs`, `bytes.rs`, `bytearray.rs`, `buffer.rs`, `memoryview.rs`, `capsule.rs` | 65 | §4.3, §11, §17 | `_PyX2_BytesData`, `_PyX2_ByteArrayData`, `_PyX2_UnicodeIsAscii`, `_PyX2_UnicodeIsCompact`, `_PyX2_UnicodeCheckInterned`, `_PyX2_UnicodeCachedHash`, `_PyX2_MemoryViewBuffer`, `PyUnicode_KIND`, `PyUnicode_DATA`, `PyUnicode_GetLength` |
| W13 runtime (**VmMisc**) | `runtime.rs`, `context.rs`, `eval.rs`, `pyos.rs` | 31 | §14 | `_PyX2_CodeGetNumFree`, `_PyX2_CodeGetFirstFree` |

Core (Wave 0) owns `Py_SIZE`, `Py_SET_SIZE`, `Py_TYPE`, `Py_IS_TYPE`, `Py_Is*`, `Py_IncRef`,
`Py_DecRef`, `_Py_IncRef`, `_Py_DecRef`, `Py_NewRef`, `Py_XNewRef`, `_Py_Dealloc`, `Py_REFCNT`,
`_Py_SetRefcnt`, `PyUnstable_Object_*` refcount queries, `Py_GetConstant`,
`Py_GetConstantBorrowed`, `_Py_NoneStruct`, `_Py_TrueStruct`, `_Py_FalseStruct`,
`_Py_EllipsisObject`, `_Py_NotImplementedStruct`.

## 17. Follow-up hooks outside the crate (assigned)

| Hook | Where | Needed by | Status |
|---|---|---|---|
| `CapiHooks`, `Rt::set_capi_hooks/capi_state/service_capi`, calls in `report_roots`/`sweep_weak` | objects `runtime.rs` | Core | Wave 0 (done) |
| `ObjKind::CObject = 32` | abi `header.rs` | all | Wave 0 (Main, done) |
| `objects::cobject` family + finalize dispatch | objects `cobject.rs`, `finalize.rs` | W2, Core | Wave 0 (done) |
| `MethodDef::data`, `with_data`, `foreign_getset`, `NativeFn::Foreign(ForeignFn)`, `MethodKind::ForeignGetSet(ForeignGetterFn, ForeignSetterFn)` | objects `typeobj.rs`, `descr.rs`, `descr/native.rs`, `descr/member.rs` | W4, W5 | Wave 0 (done) |
| `typeops::new_foreign_type(rt, &ForeignTypeSpec) -> PyResult<Gc<Type>>` | objects `typeops.rs` | W3 | Wave 0 (done) |
| `rt.service_capi()` in `service_collector_queues` | vm `state.rs` | Core | Wave 0 (VmJit, done) |
| raw buffer export lease (`buffer::acquire_raw/release_raw`) | objects `buffer` | W12 | follow-up, W12 asks ObjCore |
| bytes allocation with a trailing NUL; `bytes::new_uninit_type` | objects `bytes.rs` | W12 | follow-up, W12 asks ObjCore |
| zero-copy str accessors (payload pointer, width, ASCII flag, cached hash) | objects `string.rs` | W12 | follow-up, W12 asks ObjCore |
| float-subclass storage getter/setter | objects `float.rs` | W10 | follow-up, W10 asks ObjCore |
| dict-slot accessor for CObject types with `tp_dictoffset` | objects `attrs.rs` (`CapiHooks::c_dict_get/c_dict_make/set_c_dict`, implemented in `types/mod.rs`) | W3 | done |
| type-modified / `__class__` notifications (eager refresh) | objects `slots.rs`, `layout.rs` | W3 | later (v1 refreshes at crossing) |
| `_imp.create_dynamic/exec_dynamic/extension_suffixes`, `sys.abi_info`, `_sysconfigdata` | builtins (Main) | Tools | Tools sends lines |
| `capi_context_enter/exit` (contextvars), `capi_interrupt_occurred`, `capi_set_wakeup_fd` (signal), `capi_before_fork`, `capi_after_fork_parent/child` (posix); registration through `context::set_context_hooks`/`pyos::set_os_hooks` | builtins `stdlib`, cli `main.rs` | W13 | functions done (VmMisc); registration lines for Main |
| `vm::traceback::detached_frame` | vm `traceback.rs` | W13 | done (VmMisc) |
| `vm::monitoring::{scope_version, scope_tools, fire_from_c}` | vm `monitoring.rs`, `trace.rs` | W13 (`monitoring.rs`) | done (NumbaStage0) |

## 18. Tests

- Unit tests per file (`#[cfg(test)]` or `crates/capi/tests/<area>.rs`), each creating one
  `VmThread` and calling `capi::init`; GC-relevant ones also under `X2_GC_STRESS=1`-equivalent
  (`rt.heap_mut().set_stress(gc::Stress::On)`) on small programs.
- C test extensions (`capi/tests/*.c`, Tools' harness) compiled against `capi/include` and against
  the oracle's headers; outputs must match byte for byte (Gate 11).
  `t_handover.c` covers the early frees of ADR 0119/0125 (results, fresh numbers, bound
  methods made by a C `tp_getattro`); `t_trace_foreign.c` the C calls traces make directly
  (memory the call changes, raising calls, a callback turning `sys.setprofile` on), run under
  `--mode jit` and `--jit-stress` too. `t_percall.c` covers the objects of ADR 0125 §12–§17
  (C-made bound methods and argument tuples kept by C, borrowed list items across a mutation,
  an overridden `tp_alloc`, memoryview buffers held across `release()`).
  `t_monitoring.c` fires every `PyMonitoring_Fire*Event` at Python tools and checks
  `PyMonitoring_EnterScope`'s `active` masks, the version-gated refresh, `DISABLE`, failing
  callbacks and the pending exception of the exception events.
  `t_os_state.c` (x2-only) runs C code of two isolates with different `_x2.private_os_state`
  concurrently: relative `fopen`/`open` (also without the GIL), `getcwd` and the environment
  functions see each isolate's own state and main's stay the process's (ADR 0208).
- `crates/capi/tests/layout.rs` (Core) compares every `ffi` struct and constant with
  `capi/tests/layout_probe.expected`, generated by compiling `capi/tests/layout_probe.c` against
  the oracle's headers.
