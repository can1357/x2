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
   - the per-thread `contextvars.context` key (now declared as `vm::exec::CURRENT_CONTEXT`).

   Everything else stays per thread, as in CPython, where all greenlets of a thread share one
   `PyThreadState`: the pending exception `Thread.exc` and the unwinder's `last_annotated` mark
   for it (an exception pending at a switch is raised in the execution resumed: greenlet's
   `throw()` and a greenlet dying with an exception rely on it), the thread dict, the other
   per-thread keys, tracing and profiling, the async exception, the repr guard and the C API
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
   new thread-switch epoch (C API call marks, capi.md §5.3) and makes a stepping tracer rebuild
   its shadow stack. It does not touch the native stack: greenlet's `slp_switch` moves the C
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

   A block leaving the registry (its thread ended) orphans its contexts: they are no longer
   reported, cannot be resumed, and the frame objects of their frames stop reading their value
   stacks (`traceback::detach_frame_objects`), which are unmapped when the owner frees them.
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
6. **Out of scope:** switching across threads (greenlet forbids it) and free-threaded builds
   (ADR 0123).

## Consequences

greenlet, and the packages built on it, can run on x2 with greenlet's own switching code.
A switch costs a JIT recording if one is active. Each started greenlet reserves an 8 MiB value
stack mapping (two VM map entries with its guard page) and touches only the pages its frames
reach.

Suspended contexts are roots until their greenlet is freed. greenlet's own `tp_traverse` and
`tp_clear` are not needed for those roots, because x2's collector traces contexts directly.
A suspended greenlet that nothing references any more is collected (and killed with
`GreenletExit`) only when no in-place or above-floor native word of a suspended slice still
points to it; like every x2 object it dies at a collection, not when its last reference goes.
`gr_frame` of a greenlet whose thread ended is `None` (CPython keeps the frame).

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
- greenlet's own suite (`python -m unittest greenlet.tests.<module>`, 172 tests): CPython 0
  failures, 4 skips (free-threading only). x2: 30 tests fail (58 failures counting
  subtests); with `GREENLET_SKIP_LEAKCHECKS=1`, 18. None is a crash. They all depend on
  something x2 does differently from CPython outside this ADR: an object dies at a collection
  rather than when its last reference goes (`del g` killing a greenlet at once, the trash-can
  tests, a thread's greenlets killed as the thread function returns, `__del__` timing,
  `sys.getrefcount` values, object-count leak checks), stepping tracers resync their shadow
  stack at a switch (the `call`/`c_return` events at a switch boundary are lost), and
  `gr_frame` of a greenlet whose thread ended is `None`. One test,
  `test_threaded_updatecurrent`, never ends when the whole suite runs in one process (its
  thread waits for a finalizer CPython runs at `del`).
- gevent 26.9.0's `test__queue`, `test__event`, `test__pool`, `test__socket`, `test__timeout`,
  `test__lock`, `test__subprocess`, `test__monkey`: as on CPython; `test__local` 2 failures
  (collection timing). `test__greenlet` overflows the native stack in
  `ValuedWeakRef.__new__` (a Cython subclass of `weakref.ref`): the C API's reverse `tp_new`
  slot dispatches back into the subtype's `tp_new` (a C API slot bug, not a switch).
