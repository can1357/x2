# 0120 — A resize that finds buffer exports first collects unreachable ones

## Context

A resizable exporter (`bytearray`, `array.array`, `io.BytesIO`, `mmap.mmap`, an owned
`ctypes` buffer) refuses to change size while a buffer export is outstanding
(`BufferError: Existing exports of data: object cannot be re-sized`). In CPython a
`memoryview` holds its export from creation until `release()` or deallocation, and reference
counting deallocates it the moment the last reference goes: a temporary at the end of the
expression that used it, a local when its frame returns. Only a view that sits on cyclic
garbage keeps its export until the cyclic collector runs.

What a CPython program can observe is therefore: a resize succeeds exactly when no
*reachable* view (or C consumer holding a `Py_buffer`) remains, except for views kept by
cyclic garbage, which still block it.

x2 frees objects only when a collection finds them unreachable, so the export count of a
view nobody can reach stays up until the next collection. `_pyio.FileIO.readall` grows its
result with `os.readinto(self._fd, memoryview(result)[bytes_read:])` followed by
`result.resize(...)`; `_pyio.BufferedReader._readinto` keeps `memoryview(buf).cast('B')` in
locals of a frame that has returned before its caller resizes. On x2-w29 these raised
`BufferError` in 28 tests (test_io, test_file_eintr).

A compile-time rule (release a view when the register of an unescaped temporary dies) cannot
prove either case: the temporary is passed to an arbitrary callable, and the second view is a
local of another frame. A collection, however, decides exactly the question CPython's
reference counts answer for acyclic garbage: frames' registers are reported by the
per-instruction liveness tables (dead temporaries and returned frames' slots are cleared,
`vm.md` §13), so an unreachable view is swept and its sweep-safe lease
(`buffer::BufferLease`) gives the export back.

## Decision

- `ExportCounter::held(rt)` returns the outstanding acquisitions after releasing those only
  unreachable objects hold: when any are active it collects the young generation, and the
  whole heap if some remain, then reads the count again. Without active exports it is one
  load and a compare.
- Every resize check uses it before raising: `bytearray` (`objects/bytes.rs`
  `check_exports`), `array.array`, `io.BytesIO` (resizing methods and `write`), `mmap.mmap`
  (`resize`, `close`) and `ctypes.resize`. `memoryview.release()` already collected before
  refusing (gh-142664 follow-up).
- The collections ordinarily scan the whole native stack and registers (`Heap::collect_young`,
  then `Rt::collect`). A resizing method its dispatch certifies as called directly from a
  bytecode call window (`NativeFn::{NoArgs,OneArg,Positional}WithFrameOrigin`, `from_frame`)
  checks through `ExportCounter::held_from_frame`: when no JIT trace is running, both
  collections scan the native stack only from the innermost driver floor up
  (`Rt::call_window_floor`), as `gc.collect()` does, so the obsolete words the dispatch and
  the method's own frames left below it (the temporaries of
  `os.readinto(fd, memoryview(b)[n:])`) keep no view alive. Each such check sits where the
  body holds nothing but its rooted receiver and arguments, registered roots and Rust data
  (after its argument conversions, before it acquires any other buffer). The certified
  methods: `bytearray.resize/append/extend/insert/pop/remove/clear`,
  `array.array.append/extend/frombytes/fromlist/fromunicode/insert/pop/remove/clear`,
  `BytesIO.write/truncate/close`, `mmap.close/resize/__exit__`, `ctypes.resize` and
  `RawIOBase.read` (its buffer a registered root around `readinto`). The operator forms get
  the same certificate from their bytecode slow paths, which root their operands:
  `SET_ITEM`/`DEL_ITEM` through `container::{setitem,delitem}_from_frame` and the in-place
  operators through `number::inplace_op_from_frame` call a native slot with
  `descr::call_slot_from_frame`, so `del b[i:j]`, slice assignment, `+=` and `*=` of
  `bytearray` and `array.array` are certified too. A JIT trace cannot give the certificate
  (its spills lie below the driver floor): its leaves for a resize (`bytearray.append`'s
  trace body, the `+=` helper) decline when the exporter has exports, so the trace leaves
  and the interpreter's certified path runs the operation. The collection otherwise behaves
  like `Rt::collect`, not Python's explicit `gc.collect()`.
- Safety at the call sites. A collection frees only unreachable objects and moves nothing.
  What the frames above the check hold when it runs: the exporter and the arguments (rooted
  by the caller's frame or conservatively), Rust-owned byte vectors, and slices into the
  storage of other exporters that the caller roots and pins with an export of its own
  (`extend_buffer`, `with_contiguous_export` in `BytesIO.write`); none holds a pointer into
  the storage of the object being resized across the check (`reserve`/`splice` read
  `data` again after it). Every check already sits where it may raise `BufferError`, which
  allocates, so a collection was possible there before. Finalizers and weak-reference
  callbacks the collections discover are queued and run at the next service point.

## Consequences

- Reclaiming unreachable acyclic views lets resizes agree with CPython for discarded
  temporaries, locals of returned frames and `del`eted names, subject to the conservative
  roots below.
- Deviation: a view kept only by cyclic garbage no longer blocks the resize (CPython raises
  until its cycle collector runs).
- Residual difference: a stale conservative root can still block a resize that CPython
  allows where no certificate applies: a resize called by another native function (which
  may use or publish a view held only in its locals; `operator.iadd`, a C extension's
  `PyByteArray_Resize`), and a `+=` whose right operand is a buffer other than an exact
  `bytes`/`bytearray` (its export is pinned while the resize runs). Callee-saved registers
  are still scanned. `temporary_view_resizes.py` covers the certified methods,
  `temporary_view_slot_resizes.py` the operator forms and `RawIOBase.read`,
  `bytesio_views_closed.py` the direct discarded view, and `bytesio_native_owners.py` the
  suspended dictionary update and the slice's independent native lease.
- Cost: nothing while no export is active (one load and compare, inlined). An operation
  refused because a live view exists pays a minor and a full collection each time it is
  tried: bounded by the live heap per refused call, not by how often the program retried;
  a loop that keeps retrying a refused resize pays it per iteration. Successful operations
  after dead views pay one minor collection (and a full one only when a promoted view
  died).
