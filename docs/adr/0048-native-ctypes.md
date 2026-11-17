# 0048 — A native `_ctypes` over the system libffi

## Context

CPython 3.15's `ctypes` package is pure Python over the C extension `_ctypes`
(`Modules/_ctypes`): metaclasses that keep per-class storage information, instances that
own or view C memory, a field descriptor (`CField`, laid out by `ctypes/_layout.py`), the
argument wrapper returned by `byref()`, foreign calls and callbacks through libffi, and a
few C functions whose addresses `ctypes` wraps with `PYFUNCTYPE` (`cast`, `string_at`,
`wstring_at`, `memoryview_at`). numpy's test suite and `numpy.ctypeslib` import it.

x2 objects live on a tracing, non-moving heap; C extensions see them through the C API
mirrors (`capi`), and C references are counted only on those mirrors (ADR 0050).

## Decision

- `_ctypes` is a native module in `crates/builtins/src/stdlib/ctypes/`, ported file by file
  from CPython 3.15.2 (`_ctypes.c`, `callproc.c`, `cfield.c`, `stgdict.c`, `callbacks.c`),
  with CPython's messages. It calls the system libffi through its own declarations
  (`ffi.rs`, layouts from the macOS SDK headers for arm64 and x86-64), using
  `ffi_prep_cif_var` for calls with more arguments than `argtypes` (required on Apple arm64).
- A class's `StgInfo` lives in a hidden native object in `Type::native_data`; its libffi
  type description is inline there and never moves, so structure types point at their
  fields' descriptions and keep the field types alive.
- Instances own a zeroed `calloc` block (at least 16 bytes, CPython's inline buffer size)
  freed by the destructor, or view memory owned by their base object or by foreign code.
  Keep-alive objects go into `_objects` exactly as in CPython (`KeepRef`). `resize()` of an
  object with live buffer exports raises `BufferError` rather than moving exported memory.
- Every instance exports its memory through the buffer protocol with CPython's PEP 3118
  format and shape.
- `py_object` memory holds real `PyObject *` pointers from the C API mirrors (initialising
  the C API on first use), so `pythonapi` and C extensions interoperate. A stored immediate
  (a float or big int) has no x2 object to keep its mirror attached to, so its reference is
  kept for the life of the process.
- A foreign call runs inside a `capi::CallScope` when the C API is initialised. Callbacks
  find the runtime through a thread-local published for the duration of `ffi_call`
  (falling back to the C API's runtime); exceptions in callbacks are reported as
  unraisable, as in CPython. x2 has no GIL to release around calls.
- The array-type cache (`c_int * 5`) holds its types strongly (CPython uses weak proxies),
  and the ctypes private `errno` copy is a thread-local integer instead of a capsule in the
  thread-state dict.

## Consequences

`import ctypes`, structures, unions, bit fields, arrays, pointers, `cast`, foreign calls,
variadic calls, structure results, callbacks (`qsort`), `errno` handling, parameter flags
and `errcheck` behave as on CPython 3.15.2 (`corpus/t6/py315_ctypes`). Array types made by
`*` stay alive for the life of the process; a `py_object` holding a float leaks one C
mirror. Windows-only parts (`WinDLL`, COM, `FormatError`) are not provided.
