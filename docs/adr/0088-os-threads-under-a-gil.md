# 0088 — OS threads under a GIL: per-thread state swapped into the interpreter's active slot

## Context

x2 runs one mutator per interpreter (PLAN.md §1 "Threads"; PLAN-2 T1 schedules threads for
Phase 15): every `threading.Thread` start raises `RuntimeError: can't start new thread`. That blocks
`test_ssl` (105 failures), `test_hashlib`, `concurrent.futures`, `asyncio.to_thread`, `pip`, numpy's
thread tests, PyO3 extensions that call Python from their own threads (ADR 0078), and x2 running
its own tools (`corpus/tools/micro.py`).

The code assumes one thread in three structural ways (inventory: `docs/design/threads.md` §2):

- `abi::Thread` is the first field of `Rt`, which is the first field of `VmThread`, so a `*mut Thread`
  is the runtime and the interpreter (590+ cast sites; machine code reads
  `offset_of!(VmThread, baseline_allowed)` from its thread register). One struct holds the heap, the
  modules, the JIT engine and the one thread's registers, stack bounds and exception state.
- The collector scans one value stack precisely and the collecting thread's native stack
  conservatively (ADR 0001).
- The JIT engine is owned by the thread, but the anchors, entry slots and validity cells it writes
  live in shared code objects: a second engine would run the first one's traces and restore the wrong
  snapshots.

TODO §1 asked for the choice between a GIL and free-threading. x2 has no reference counts, which
removes CPython's largest free-threading cost, but free-threading would also need per-thread
allocation buffers, atomic code mutation, concurrent-safe trace patching and flushing, per-object
container locks and a free-threaded C API ABI.

## Decision

1. **A GIL**, implemented with CPython's algorithm (`ceval_gil.c`: mutex + condition variable, a drop
   request after `sys.getswitchinterval()` without a switch, forced switching). Free-threading is out
   of scope; the design keeps its per-thread inventory explicit (design §15).
2. **One interpreter struct, per-thread state swapped.** `VmThread` stays the interpreter, keeping the
   one-pointer layout. Each OS thread that runs Python owns a boxed `ThreadState` (value stack, bottom
   exception entry, identity, saved per-thread fields, parked stack range, JIT and C API records).
   The per-thread fields read at fixed offsets (`abi::Thread` minus `poll` and `recursion_limit`, a
   new `Rt.local: RtLocal`, the VM's exception top, async exception, trace state and JIT flags) form
   the active slot; taking the GIL swaps the previous holder's slot contents out and the new holder's
   in, lazily (nothing moves when the same thread re-takes it); the dispatch table is recomputed.
   The active slot's `poll` word is the interpreter's eval breaker, with a new `POLL_GIL` bit.
3. **Release points** (`VmThread::allow_threads`, `PyEval_SaveThread`, x2's own lock, join, queue and
   import-lock waits) are calls that may run arbitrary Python (rule R0): every existing rule for such
   calls applies, so allocation, the write barrier, quickening, inline caches, versions and the method
   cache are unchanged. Code between release and re-take touches no heap object; buffers of resizable
   objects are pinned through their export count. Every blocking call releases (design §5.5).
4. **Collector:** only the GIL holder collects. A parked thread has published the address of a
   `NativeFloor` captured by a frame that stays suspended, and its saved `Thread`; the root source
   reports every thread's value stack precisely and `[floor, stack base)` conservatively (a new
   `gc::Roots::conservative`). C code running without the GIL is never scanned: the floor is the
   innermost `CallScope`'s, and C keeps what it uses alive through owned references (reference counts
   are roots, PLAN-2 E5), as CPython requires.
5. **JIT:** one engine and one code area per tier per interpreter; the per-thread engine cells
   (decline, redirect, tracing inhibition, own-activation count, baseline exit word) are swapped at a
   switch. No recording spans a hand-off: a forced switch waits for the recording to end, and a release
   point aborts it when another thread exists. Patching is unchanged (as a re-entrant Python call
   would patch). Code is freed only when no thread, parked ones included, has an activation in it;
   generations bound the memory a long-parked thread pins. The GIL take runs `isb` (aarch64) or, after
   a code write, `cpuid` (x86-64).
6. **Signals** run their Python handlers on the main thread only; the C handler also wakes the main
   thread's wait (`futex`/`__ulock_wake`), matching CPython's prompt interruption of main-thread lock,
   join, event and sleep waits on macOS (oracle probe in the design's scratch notes).
7. **Shutdown and daemon threads** follow CPython 3.15: `threading._shutdown` and `atexit` until
   neither runs anything, then non-main threads that try to take the GIL hang forever (gh-87135).
8. **C API:** a `PyThreadState` per thread state, real `PyEval_SaveThread`/`RestoreThread`,
   `PyGILState_Ensure` creating thread states for foreign threads, `PyThread_start_new_thread`; this
   supersedes ADR 0071 §3 when it lands.

Deviations from CPython: a recording JIT trace is abandoned at a GIL release when other threads exist;
non-main threads get a 16 MiB value stack (the main thread keeps 64 MiB; `RecursionError` comes from
the recursion limit long before either fills); x2's waits use the private macOS `__ulock_wait`/
`__ulock_wake` (as libc++ and Rust's standard library do).

## Evidence

- Inventory of all single-mutator assumptions with citations: `docs/design/threads.md` §2.
- The JIT side's recommendation (TODO §1) and its inventory: one engine per interpreter is forced by
  shared anchors (`jit_api.rs:166,248,292,354`, `exit.rs:463-482`).
- The swap keeps every cast site, `capi`'s single `RT` (`lib.rs:81`), the signal bridge's `POLL`
  (`bridge.rs:14-15`) and machine-code offsets valid; a pointer-per-thread layout would rewrite them.
- CPython 3.15.2 sources at `/work/dquickts/cpython` for the GIL, thread bootstrap, shutdown order and
  messages; oracle probes for messages and signal interruption.

## Consequences

- Single-threaded programs pay two uncontended mutex operations per blocking call, a register spill
  per release and per C crossing, and one `or` in `ENTER`'s counter test.
- Every new field of `abi::Thread`, `Rt` or `VmThread` must be classified per design §3.2.
- Contracts change: `gc.md` (one mutator at a time, parked ranges), `vm.md` (thread states, release
  points), `capi.md` §14, `builtins.md` "Fork", `jit.md` §10 (code lifetime across threads); ADRs 0024,
  0027, 0035 §3, 0047, 0060, 0071 §3 and 0083 get addenda as the batches land (design §17).
