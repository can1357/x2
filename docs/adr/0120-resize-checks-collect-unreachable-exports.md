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
- The collections are ordinary ones (`Heap::collect_young`, then `Rt::collect`): every
  frame, the native stack and the registers are scanned as by an allocation-triggered
  collection, so they are sound wherever the check runs. A variant that scanned only above
  a floor captured just before collecting (skipping the collector's own frames) released
  fewer views on w36-linux (test_io/test_file_eintr: 30 `BufferError`s against 2 for the
  plain scan on w34-linux) and was dropped.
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

- Programs see CPython's answer whenever the blocking views are unreachable and acyclic
  (temporaries, locals of returned frames, `del`eted names).
- Deviation: a view kept only by cyclic garbage no longer blocks the resize (CPython raises
  until its cycle collector runs).
- Residual difference (not fixed): the native-stack scan is conservative, and the frames
  between the interpreter and the check (handlers, call dispatch, the resizing method) or
  a callee-saved register can still hold a stale word naming a dead view, so x2 may still
  raise where CPython does not. Measured on w34-linux: `_pyio.FileIO.readall` and
  `BufferedReader._readinto` in test_io/test_file_eintr pass (28 → 2 `BufferError`s), but a
  module-level loop `while n := f(fd, memoryview(b)[i:]): …` followed by `b.resize(i)` still
  raises in a fresh process (w36-linux), and `gc.collect()` before the resize (driver
  floor) fixes it.
  Using the driver floor here is not sound in general: JIT traces and natives that resize a
  bytearray directly (`+=` fast path, `inplace_concat_exact`) may hold values only in frames
  below the driver. Because the outcome depends on stack contents, no corpus test asserts
  the success case of a GC-released view; `rawiobase_read_keeps_export.py` covers the
  refusal (gh-60107) and a release through a returned Python frame.
- Cost: nothing while no export is active (one load and compare, inlined). An operation
  refused because a live view exists pays a minor and a full collection each time it is
  tried: bounded by the live heap per refused call, not by how often the program retried;
  a loop that keeps retrying a refused resize pays it per iteration. Successful operations
  after dead views pay one minor collection (and a full one only when a promoted view
  died).
