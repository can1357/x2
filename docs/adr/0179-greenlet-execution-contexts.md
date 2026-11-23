# 0179 — greenlet runs on suspendable execution contexts

## Context

greenlet 3.5.6 (needed by gevent, SQLAlchemy's asyncio layer and playwright) cannot run on x2.
On each switch it saves CPython's private thread-state fields (`cframe`, `current_frame`,
`datastack_chunk/top/limit`, `py_recursion_remaining`, `context`, `exc_info`, `delete_later`)
and walks `_PyInterpreterFrame` chains. It also copies slices of the C stack to the heap and
back (`StackState`, `slp_switch`). x2's `PyThreadState` keeps CPython's layout but leaves the
evaluation-loop fields empty. x2's Python frames live on a per-thread value stack, and
Python→Python calls do not recurse on the native stack (`docs/contracts/vm.md` §3, §7).

Three properties of x2 make a native backend feasible:
- Generators already suspend by keeping heap frame images.
- A parked thread already publishes its state and a native-stack range that the collector
  scans conservatively (`docs/design/threads.md` §3.4, §6).
- Handled-exception entries live in the thread block or in heap objects, never on the native
  stack.

## Decision

1. **Execution contexts** (`vm::exec`). An `ExecContext` holds one suspendable Python execution
   of a thread block. It is idle (no execution), suspended or running. It owns:
   - its own value stack (`StackRegion`, 8 MiB of address space, reserved when it first starts
     an execution);
   - a bottom `ExcEntry`;
   - while suspended, the swap set.

   The swap set is:
   - `Thread.{pc, base, depth, stack_start, stack_end, high_water, extra_roots,
     scratch_roots}` (`Thread::exchange_execution`);
   - `VmLocal.{exc_top, driver_native_sp, recording_suspended, jit_stepping}`;
   - the per-thread `contextvars.context` key (now declared as `vm::exec::CURRENT_CONTEXT`);
   - the trace layer's shadow stack: `TraceState.frames` and their frame-object and
     pending-call slots in the thread's `trace.roots` list (`trace::ExecTrace`, kept in the
     context and reported by it while suspended). Each execution has its own frames, so it
     has its own shadow stack: switching back into a greenlet delivers the `c_return` of the
     switch call it suspended in, and a new greenlet's first frame delivers its `call`. A
     shadow stack saved while stepping was off is rebuilt before the next event.

   Everything else stays per thread, as in CPython, where all greenlets of a thread share one
   `PyThreadState`: the pending exception `Thread.exc` and the unwinder's `last_annotated` mark
   for it (an exception pending at a switch is raised in the execution resumed: greenlet's
   `throw()` and a greenlet dying with an exception rely on it), the thread dict, the other
   per-thread keys, the trace and profile functions and stepping state, the async exception, the repr guard and the C API
   record. The frame-object registry (`traceback.live_frames`) stays per thread too: it is
   ordered by frame address, so it serves every value stack of the block, and popping a frame
   only retires entries below the running value stack's end.

   The thread's own execution is no context. It runs on the block's value stack until an idle
   context takes it over as the save side of a switch; restoring that context resumes it and
   leaves the context idle. Restoring any other idle context starts a new execution on the
   context's own value stack, at its creator's recursion depth (as greenlet does).
2. **Switch.** `exec::switch(vm, save_into, restore_from)` checks its arguments first (it
   changes nothing on an error), aborts an active JIT or `--record` recording, as a GIL release
   does (threads.md §7.3), and exchanges the swap set. `save_into` is the running context, an
   idle context while the thread's own execution runs, or `None`: the running context's
   execution ended (no Python frame left) and the switch frees that context. A switch starts a
   new thread-switch epoch (C API call marks, capi.md §5.3). It does not touch the native stack: greenlet's `slp_switch` moves the C
   stack itself. Machine-code activations on a suspended slice stay counted in their
   generation, so their code outlives them (threads.md §7.5).
3. **Collection.** Each thread block lists its suspended contexts, and `report_threads` reports
   every one of them:
   - its value stack, precisely, through `frame::report_stack` on its saved `Thread`;
   - its bottom entry and context variable;
   - the heap copy of its spilled C-stack slice, conservatively, from the driver floor the
     execution had when it was suspended upward (`VmThread::untraced_driver_native_sp`, null
     while a trace runs: then the whole copy). Below the floor lie only the call into the
     switching C code and that code, which by vm.md §13 hold no `Value` that is not also on
     the value stack, a constant, a registered root or a counted C reference. Scanning them
     would keep every suspended greenlet alive through its own stale `self` words.

   The block also reports its running context's bottom entry. The saved
   `scratch_roots`/`extra_roots` chains are not walked while suspended, because they point
   into native frames that may have moved to a heap copy. Their words are covered by the
   running thread's conservative scan (slices still in place lie above its stack pointer) or by
   the registered copies.

   A block leaving the registry (its thread ended) orphans its contexts: they cannot be
   resumed, and the frame objects its own registry made for their frames stop reading their
   value stacks (`traceback::detach_frame_objects`). A context that held a suspended execution
   on its own value stack moves to the interpreter's orphan list (`Threads::orphans`), which
   every collection still reports, so `gr_frame` of a greenlet whose thread ended is a live
   frame object (made in the calling thread's registry), as on CPython. Freeing an orphan
   detaches its frame objects from every block's registry first. Other contexts drop their
   saved values.
4. **C API.** x2-specific functions, declared in `capi/include/cpython/x2exec.h` (included by
   `Python.h`; a local header for `capi/tools/sync.py`) and exported (ADR 0057):
   - `PyX2Exec_New` (never NULL), `PyX2Exec_Free` (fatal on the running context, a no-op
     after the C API ended);
   - `PyX2Exec_Switch(save_into, restore_from)`;
   - `PyX2Exec_SetStackCopy(ctx, origin, copy, len)`: register, move or drop the copy of a
     context's spilled slice (`origin` locates the driver floor in it);
   - `PyX2Exec_GetFrame(ctx)`: a suspended context's innermost frame, for `gr_frame` (a
     detached copy for another thread's context);
   - `PyX2Exec_GetContext(ctx, &out)` / `PyX2Exec_SetContext(ctx, context)`: a suspended
     execution's `contextvars` context, or the running one's for `ctx` NULL (`gr_context`).
   A context also keeps the references the C calls in progress in its execution own until
   they return (`VmThread::hold_while_running`/`unhold`: `self` of a C method call, the
   argument tuple of a `METH_VARARGS` call; one load and nothing recorded while the thread's
   own execution runs). Freeing a context whose execution is suspended releases them: a
   greenlet dropped while suspended in `parent.switch()` never returns from that call, and
   the reference to its parent (a dead thread's main greenlet, typically) would otherwise stay
   counted forever. CPython has the same dangling reference and greenlet works around it in
   `~ThreadState` with a refcount heuristic x2's counts do not match.
5. **greenlet backend.** `tools/wheels/patches/greenlet-3.5.6.patch`, under `GREENLET_X2`
   (`X2_CAPI`):
   - `StackState` owns the greenlet's `PyX2Exec`: the main greenlet's is made with it and
     takes over the thread's own execution; a user greenlet's is made by `g_initialstub`.
     Assignment leaves it in place; `deactivate_and_free` and the dead-thread `tp_clear` free
     it; the destructor frees it.
   - `g_switchstack` calls `PyX2Exec_Switch(current, target)` before `slp_switch`, rather
     than splitting it over `operator<<`/`operator>>`, which happen on either side of
     `slp_switch` and know only one greenlet each. `PythonState`'s operators only record
     whether the greenlet is suspended (what a saved top frame means on CPython).
   - A greenlet without an execution (not started, or dead) keeps its context in
     `PythonState::_context` as on CPython. `inner_bootstrap` hands it to the new execution;
     at the end it takes the execution's context back and releases the `PyX2Exec`, which the
     switch to the parent frees.
   - `gr_frame` is `PyX2Exec_GetFrame`; `gr_context` uses `PyX2Exec_GetContext/SetContext`
     for running and suspended greenlets.
   - `ExceptionState`, `expose_frames` and the rest of `PythonState` become no-ops: the context
     carries the frames and handled exceptions, and frames never chain across contexts.
   - `StackState` registers its heap copy whenever `copy_stack_to_heap` grows it and drops it
     when the copy is freed.

   `slp_switch` and the rest of greenlet are unchanged.
6. **Stack regions.** gevent servers start and end greenlets constantly, and each started
   greenlet used to map its 8 MiB value stack (`mmap` plus the guard page's `mprotect`), fault
   its first pages in and `munmap` it at the end. Execution contexts now take their stack from
   a process-wide pool (`stack::StackPool`, `exec::EXEC_STACKS`) and give it back when freed:
   - **Shared by the process**, behind a mutex: contexts are freed on the thread whose GIL is
     held, which for an orphaned context need not be the one that started it, and
     subinterpreters have their own GILs. The lock is taken once per start and once per free.
   - **Bounded by count:** at most `EXEC_STACK_POOL_REGIONS` (1024) free stacks, 8 GiB of
     address space (and two map entries each where guard markers are missing, below); a stack
     freed while the pool is full is unmapped
     without being cleaned. Free stacks stay pooled until reused (no timed trimming).
   - **Cleaned when given back**, last in, first out. A reused stack must hold what a fresh one
     may: the four zero words of the bottom sentinel frame, and in every other slot a valid
     `Value` (vm.md F1: a register can become live unwritten, and the collector scans it). The
     slots an execution may have written lie below its high-water mark plus the JIT's stack
     margin (`frame::report_stack` relies on the same bound), and each collection that lowers
     the mark sets what lies above it to `None`; so zeroing `[start, high_water + margin)`
     leaves only zero bits and `None`. The context's saved `Thread` holds that mark when it is
     freed suspended or when its execution ended (`switch(None, …)` saves it first); a context
     freed while running (its block's thread ended) has another execution's fields there, and
     its whole stack counts as written.
   - **Pages:** a written prefix of at most `POOL_RESIDENT_BYTES` (64 KiB, 8192 slots: a
     greenlet's frames rarely need more) is zeroed with `memset`, its pages staying resident,
     so the next greenlet neither faults nor makes a system call. A stack written further has
     all its usable pages released: Linux `madvise(MADV_DONTNEED)` (zero-fill on the next
     touch, map entries unchanged); macOS a `MAP_FIXED` anonymous remap of the usable part,
     because its `MADV_DONTNEED`/`MADV_FREE` keep the old contents readable (`MADV_ZERO` zeroes
     resident pages but keeps them). The remap replaces exactly one map entry, so the count
     stays two. A pooled stack thus keeps at most 64 KiB resident (64 MiB for a full pool;
     one that a greenlet touched one page of keeps one page).
   - **The guard page stays**, set once at reservation and kept through cleaning and reuse.
     On Linux 6.13+ it is a guard marker (`madvise(MADV_GUARD_INSTALL)`): the page faults on
     any access, also in a forked child and after `MADV_DONTNEED`, yet the stack stays one map
     entry and merges with neighbouring anonymous mappings, so live and pooled stacks no
     longer use up `vm.max_map_count` (65 530 by default: with two entries per stack, about
     32 000 live greenlets). The first reservation probes for it and the result is cached
     (`stack::GUARD_MARKERS`): if that `madvise` fails (`EINVAL` before 6.13, or a seccomp
     filter's error), every guard page of the process is a `PROT_NONE` page (`mprotect`),
     as it always is on macOS. A slab of many stacks per mapping would not help instead:
     alternating protections split the entries again (Evidence).

   The thread value stacks (`ThreadState`, `VmConfig.thread_stack_bytes`) are not pooled:
   threads are few and long-lived.

   A frame object or native pointer that outlived its context and read its stack would now
   read zeroed or another greenlet's slots instead of faulting on unmapped memory; nothing
   does (`traceback::detach_frame_objects` runs first, and an ended execution has no frames).
7. **Thread end.** A thread whose block still has suspended contexts when its code returns
   (one pointer test in `threads::finish`, before the exit hooks and the retirement) runs a
   full collection and services the collector queues, at most twice (a finalizer may suspend
   new executions). The owners of contexts nothing references any more — greenlets the
   thread's code dropped — are finalized while their thread can still resume them: greenlet
   kills them with `GreenletExit` and their `finally` blocks run in that thread before
   `join()` returns, as CPython's reference counting does when the thread function returns.
   Finalizer errors go to the unraisable hook. What survives is orphaned as above. Cost:
   nothing for threads without suspended contexts; one or two full collections for a thread
   that ends with some (0.5–5 ms by heap size). `threading.current_thread()` in such a
   `finally` is a dummy thread: `threading` has already forgotten the thread object when the
   VM finishes the thread.
8. **Out of scope:** switching across threads (greenlet forbids it) and free-threaded builds
   (ADR 0123).

## Consequences

greenlet, and the packages built on it, can run on x2 with greenlet's own switching code.
A switch costs a JIT recording if one is active. Each live started greenlet holds an 8 MiB
value stack mapping and touches only the pages its frames reach; a finished one's stack waits
in the pool (up to 1024: 8 GiB of address space, at most 64 MiB resident). With Linux guard
markers the stacks add no map entries; without them (older Linux, macOS) each takes two, and
under Linux's default `vm.max_map_count` a process then holds at most about 32 000 live
greenlets.

Suspended contexts are roots until their greenlet is freed. greenlet's own `tp_traverse` and
`tp_clear` are not needed for those roots, because x2's collector traces contexts directly.
A suspended greenlet that nothing references any more is collected (and killed with
`GreenletExit`) only when no in-place or above-floor native word of a suspended slice still
points to it; like every x2 object it dies at a collection, not when its last reference goes.
A greenlet that no other thread's or greenlet's code references is killed at the end of its
thread; one dropped while its thread goes on is killed at the collection that finds it
unreachable. `del g` alone kills nothing (no reference counts): the divergence list below.

## Evidence

Nov 23, macOS arm64, release build:

- `cargo test --release -p vm --test exec`: an execution started on its own context builds
  values only its frames hold, calls a native probe that suspends it into the thread's own
  execution, collects (full and young, with 80 000 garbage tuples in between) and resumes it;
  the values, its `contextvars` context and `gr_frame`-style frame survive (match and threaded
  drivers, with and without `--gc-stress`); argument-rule violations change nothing.
- `tools/wheels/build.py --only greenlet gevent`: both published, smoke output equal to
  CPython 3.15.2's (greenlet: switch, throw, death, `gr_frame` with `f_locals`/`f_back`,
  greenlets created and switched out of inside a `sorted(key=...)` callback with collections
  while suspended, `contextvars`; gevent: spawn/joinall with sleeps, a `Queue`
  producer/consumer, a monkey-patched socket echo). The greenlet smoke also matches under
  `--gc-stress`, `--gc-stress --gc-verify`, `--driver=threaded/match --gc-stress
  --step-reenter` and `--jit=on`; the gevent smoke under `--gc-stress`.
- SQLAlchemy 2.1.9 asyncio (aiosqlite, ORM inserts and queries, `asyncio.gather` of sessions):
  same output as CPython, also under `--gc-stress`.
- greenlet's own suite, module by module (`python -m unittest greenlet.tests.<module>`, 172
  tests; failures count the 30 subtests of `test_greenlet_trash`):

  | Run | failures | errors | failing tests |
  |---|---|---|---|
  | CPython 3.15.2 (with and without leak checks) | 0 | 0 | 0 |
  | x2, first round | 58 | 1 | 30 |
  | x2, first round, `GREENLET_SKIP_LEAKCHECKS=1` | 46 | 1 | 18 |
  | x2, per-execution trace stacks, orphan list, thread-end collection | 54 | 0 | 25 |
  | the same, `GREENLET_SKIP_LEAKCHECKS=1` | 38 | 0 | 9 |
  | plus the C API fix for classes reaching C (heap subtypes of extension types now die) | 43 | 0 | 14 |
  | the same, `GREENLET_SKIP_LEAKCHECKS=1` | 38 | 0 | 9 |
  | plus held references and heap types outliving their C instances (final) | 42 | 0 | 13 |
  | the same, `GREENLET_SKIP_LEAKCHECKS=1` | 38 | 0 | 9 |

  The whole suite in one process ended only after these changes (before, `test_threaded_updatecurrent`'s
  thread waited forever for a suspended greenlet's finalizer). The 9 left without leak checks assert
  reference-count-immediate freeing (`sys.getrefcount` values, `del g` killing at once, the
  trash-can tests): divergences by design. Of the 5 more with leak checks once classes reaching
  C are collected, 3 are marked to leak on CPython and do not on x2, 1
  (`test_issue_245_reference_counting_subclass_no_threads`) is the same refcount divergence (the
  dropped greenlets are killed at a later collection, after the test deleted the list their
  `GreenletExit` handler appends to), and 1 (`test_throw_to_dead_thread_doesnt_crash`) was a dead
  thread's main greenlet kept by the C reference of a `parent.switch()` call never resumed,
  fixed by releasing held references when a context is freed: `/tmp/gl/t254.py` (4 threads
  leave greenlets suspended in `parent.switch()`, die, and the greenlets are freed) kept 5
  main greenlets alive before, 1 after (CPython 1); `test_switching_many_threads` no longer
  waits out `wait_for_pending_cleanups` ("MGlets 1 --> 321" before) and passes in 13 s
  (CPython 23 s). C call overhead (capibench, ns/op, before → after): noargs 27.9 → 28.1,
  `METH_O` 29.9 → 29.8, `METH_VARARGS` 79.4 → 80.1, fastcall 36.5 → 36.3 (noise).
- `cargo test --release -p vm --test exec`
  `a_thread_ending_with_suspended_executions_finalizes_what_it_dropped`: a thread with a
  suspended execution drops an object with `__del__` and ends; the finalizer has run when the
  test sees the thread gone, with no collection on the test's thread. The greenlet smoke checks
  the same with a greenlet's `finally` (it runs in its thread before `join()` returns).
- gevent 26.9.0's `test__queue`, `test__event`, `test__pool`, `test__socket`, `test__timeout`,
  `test__lock`, `test__subprocess`, `test__monkey`: as on CPython; `test__local` 2 failures
  (collection timing). `test__greenlet` overflows the native stack in
  `ValuedWeakRef.__new__` (a Cython subclass of `weakref.ref`): the C API's reverse `tp_new`
  slot dispatches back into the subtype's `tp_new` (a C API slot bug, not a switch).

Stack regions (6), Nov 23, macOS arm64 (16 KiB pages), release builds: before = HEAD 464e495
(binary of 14:47), after = the pool with 1024 free stacks (binary of 15:10:10); greenlet 3.5.6
and gevent 26.9.0 wheels from the wheelhouse in both. The machine was shared (load 16–49), so
each figure is the median of 5 interleaved runs, in µs per greenlet, wall (CPU, of which
system):

| benchmark | before | after |
|---|---|---|
| `greenlet(f).switch(i)` × 200 000, `f` two calls deep, dies at once | 11.15 (10.60, 8.72) | 1.16 (1.16, 0.01) |
| 500 live: start each, suspend each, finish each; × 400 | 11.62 (10.99, 7.77) | 2.05 (2.02, 0.02) |
| the same with 1000 live; × 200 | 12.46 (11.43, 8.17) | 2.04 (2.01, 0.02) |
| each greenlet recurses 1500 frames deep (past 64 KiB), × 20 000 | 21.01 (19.20, 12.20) | 19.45 (19.40, 12.05) |
| gevent: `joinall` of 500 `spawn`ed tasks (`sleep(0)`, two calls); × 400 | 26.81 (26.12, 8.40) | 17.21 (16.43, 0.14) |
| the same with 1000 tasks; × 200 | 27.21 (27.04, 8.67) | 17.05 (16.94, 0.17) |

Peak RSS is unchanged in every row (19, 40, 50, 19, 101–102 and 120–121 MiB). The system time
per greenlet (`mmap`, `mprotect`, first-touch faults, `munmap`) drops to almost nothing; deep
greenlets keep paying it, as their stacks are released whole and fault in again. With the
first build's 512-stack bound, a burst of 1000 kept half its cost (batch of 1000: 7.34;
gevent 1000: 22.34), hence 1024. CPython 3.15.2 for reference (one run): 4.04, 8.34 (1000
live), 108.57 (deep: it copies C stacks), 12.23 (gevent 1000).

- `cargo test --release -p vm --lib stack::`: a pool of two hands back the last returned stack
  first, at the same address; a stack written up to 64 KiB comes back zeroed with its page
  still resident (`mincore`), one written further zeroed with its pages released; a third
  stack given back to the full pool is unmapped; an empty pool reserves a new stack. The guard
  page still faults.
- A greenlet script reusing stacks (60 rounds of 1–6 greenlets 1 to 3000 frames deep, each
  suspended, collected while suspended, resumed and finished, LIFO so deep and shallow stacks
  trade places): same output as CPython, also under `--gc-stress`, `--gc-stress --gc-verify`
  and `--jit=on`. `tools/wheels/build.py --only greenlet gevent --force`: both smoke tests
  match the oracle.
- Map entries (`mach_vm_region` walk) per live suspended greenlet, 2000 live: 2.01 before and
  after. After they end, the pool keeps 1024 stacks mapped: +2062 entries (before: +13).
- Slab layouts do not save entries while each stack keeps a `PROT_NONE` guard page: alternating
  protections split the entries. 1000 stacks of 8 MiB + one guard page, each touched, measured
  with a Python `ctypes` probe: macOS (`mach_vm_region`) 2.00 entries per stack as separate
  mappings, 2.06 as one slab; Linux 7.2 in a container (`/proc/self/maps`) 2.00 both ways. A
  `MAP_FIXED` remap of every usable part (macOS release of a deep stack) leaves the count
  unchanged and reads zero. macOS `MADV_DONTNEED`, `MADV_FREE` and `MADV_FREE_REUSABLE` keep
  the old bytes readable and the pages resident; `MADV_ZERO` zeroes them but keeps them
  resident. Linux `MADV_DONTNEED` reads zero afterwards.
- Linux 6.13+ guard markers (`madvise(MADV_GUARD_INSTALL)`, 102) instead of `mprotect`, same
  `ctypes` probe on Linux 7.2: no entry at all, the stacks merging with neighbouring anonymous
  mappings (0.000 entries per stack, separate or slab); the guard still faults (also in a
  forked child) and survives `MADV_DONTNEED`; unmapping one stack from the middle of a merged
  entry adds one.
- Guard markers in `stack.rs` itself, on Linux 7.2.12 (OrbStack container, aarch64, 4 KiB
  pages, rustc nightly 2026-11-22): `stack.rs` compiled verbatim into a scratch crate (with a
  stub `abi::Value`) under the workspace's lint table. `cargo test`: the 4 `stack::` tests pass
  (`guard_page_faults` with markers allowed, with the forced `mprotect` fallback, and on a
  pooled stack released whole and taken again; `guard_markers_add_no_map_entry`, Linux only:
  the marked guard lies inside a read-write entry, the fallback's is its own `---p` entry);
  `cargo clippy --lib --tests` reports nothing for `stack.rs`. A probe through the public API:
  1000 `StackRegion::reserve(8 MiB)` stacks, touched, add 1 map entry in all (0.001 per
  stack); given back to a `StackPool` (pages released) and taken again: still 1 entry, and
  the guard faults in a forked child for 10 of 10 sampled stacks, whose first slot reads 0.
  The same run under a seccomp profile making `madvise(…, 102)` fail with `EINVAL`: the
  probe falls back, 2000 entries (2.000 per stack) throughout, guards fault 10 of 10, and
  the 4 tests pass.
