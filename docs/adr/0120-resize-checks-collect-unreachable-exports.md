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
  then `Rt::collect`). `BytesIO.write` uses the innermost driver floor for its full collection
  only when its immediate native invocation has a published call window and no JIT trace is
  running on the mutator. Before checking the export count again it still acquires the source
  normally. The limited scan runs before that acquisition: the excluded frames need only the
  rooted callee, receiver, source and arguments. Suspended native callers above a nested
  driver and independent native buffer leases remain live. The collection otherwise behaves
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
  allows. The direct `BytesIO.write` path excludes the eleven obsolete stack words seen
  on dbg-1110 in `bytes_write`, `descr::call_native` and `CALL_METHOD`; it does not exclude
  callee-saved registers or native frames above the driver. A write executed from a live
  JIT trace or called by another native function still scans the whole stack and may see a
  stale view. Neither path is generally safe to restrict: a trace may have spill-only
  roots, and the native caller may use or publish a view held only in its locals. Other
  resize checks keep the whole-stack scan, including `bytearray`'s `+=` fast path
  (`inplace_concat_exact`). For example, a module-level loop
  `while n := f(fd, memoryview(b)[i:]): …` followed by `b.resize(i)` could still raise on
  w36-linux unless preceded by `gc.collect()`. `bytesio_views_closed.py` covers the direct
  discarded view, and `bytesio_native_owners.py` covers the suspended dictionary update
  and the slice's independent native lease.
- Cost: nothing while no export is active (one load and compare, inlined). An operation
  refused because a live view exists pays a minor and a full collection each time it is
  tried: bounded by the live heap per refused call, not by how often the program retried;
  a loop that keeps retrying a refused resize pays it per iteration. Successful operations
  after dead views pay one minor collection (and a full one only when a promoted view
  died).
