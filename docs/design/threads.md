# OS threads under a GIL

Status: design (stage 1). Record: [ADR 0088](../adr/0088-os-threads-under-a-gil.md). This document
replaces x2's "one mutator per interpreter" with "several OS threads, one of which runs Python at a
time". It lists every place that assumes a single mutator, fixes the per-thread/shared split, the
GIL protocol, the release points, the collector, JIT and C API rules, signals, the `threading`
internals, shutdown and fork, and splits the work into bisectable batches with owners. Free-threading
stays out of scope; §15 says what this design keeps open for it.

Citations are `path:line` as of Nov 17 20:20 (inventory runs `Threads.Scout{Gc,Vm,Jit,Capi,Stdlib}2`).

## 1. Decision in one paragraph

A **GIL** (PLAN-2 T1, TODO §1, and the JIT side's recommendation). The interpreter stays one
`VmThread` value: `Thread` at offset 0, then `Rt`, then the rest, so the one-pointer cast
`*mut Thread == *mut Rt == *mut VmThread` (590+ call sites, machine-code offsets such as
`offset_of!(VmThread, baseline_allowed)`) keeps working. Every OS thread that runs Python owns a
boxed `ThreadState`. The interpreter's per-thread fields form an **active slot** holding the state of
the thread that holds the GIL; taking the GIL swaps the previous holder's slot contents into its
`ThreadState` and the new holder's in (lazily: nothing moves when the same thread re-takes it).
The GIL is released at every blocking call and handed over at the existing safepoint poll on
`sys.getswitchinterval()` (a new poll bit, CPython's forced-switching algorithm). A thread that
releases the GIL first publishes a native-stack range whose registers it has spilled; the collector,
which only ever runs on the GIL holder, scans every parked thread's value stack precisely and that
range conservatively. Allocation, the write barrier, inline caches, quickening, type/dict/function
versions and the method cache need no change because a GIL release point is, from the interpreter's
point of view, exactly a call that may run arbitrary Python (rule R0 below), which the single-thread
code already tolerates. The JIT keeps one engine and one machine-code area per interpreter;
recordings never span a GIL hand-off; patching is unchanged; code is freed only when no thread, parked
ones included, has an activation in it.

## 2. Inventory: what assumes one mutator

Legend for "fix": **S** shared under the GIL, no change; **T** becomes per-thread (§3); **G** needs GIL
code; **R** becomes a release point (§5); **W** per-thread wake-up / wait primitive.

### 2.1 Thread, runtime and interpreter state

| Where | Assumption | Fix |
|---|---|---|
| `abi/src/thread.rs:79-105` `Thread` | the whole struct is "the" thread: pc, base, depth, exc, stack bounds, high water, extra roots | T (swapped), except `recursion_limit` (S: interpreter-wide in CPython) and `poll` (§4.3) |
| `abi/src/thread.rs:109-118` poll bits | every bit addressed to the one thread | GC/WEAKREF/COLLECTED interpreter-wide; SIGNAL main-only; ASYNC_EXC per thread; new `POLL_GIL` (§4.3) |
| `objects/src/runtime.rs:195-272` `Rt` | heap and thread in one struct; `Heap` doc "one per interpreter thread state" (`gc.md:167`) | S, except `pending_arg:249`, `native_stack_anchor/limit:257-259`, `repr_active:261`, `finalizer_base:271` → T (`RtLocal`, §3) |
| `runtime.rs:286-323` `Rt::new` | native stack limit anchored on the creating OS thread | T: anchored per thread at thread start |
| `vm/src/state.rs:329-433` `VmThread` | one per OS thread, owns heap and stack | split per §3 table |
| `state.rs:1466-1532` `VmRoots` | one `*mut VmThread`, reports one value stack and one `rt.th` | enumerate every `ThreadState` (§6.2) |
| `vm/src/frame.rs:131-226` `report_stack` | "`th` is the collecting thread"; writes `high_water` and dead slots | also accepts a parked thread's saved `Thread` (§6.2) |
| `vm/src/stack.rs:15,30-63` value stack | one 64 MiB region per `VmThread` | one region per `ThreadState` (16 MiB default for non-main threads, §11.1) |
| `state.rs:400-402,1312` `driver_native_sp` | the innermost driver floor of the one native stack | T |
| `state.rs:363-365` `exc_top`/`exc_bottom` | one handled-exception chain | T; `exc_bottom` lives in the `ThreadState` (stable address), `exc_top` swapped |
| `state.rs:377,915-918` `async_exc` | delivered to the caller's own state | T; `PyThreadState_SetAsyncExc` targets a parked state |
| `state.rs:395,1146` `collections_suppressed`, collection hook fields `:391-397` | per `VmThread` | S (gc-module state) |
| `state.rs:397,1268-1302` `servicing_queues` | re-entry guard of one thread | S, plus: another thread seeing it set clears `POLL_WEAKREF` instead of re-polling (§6.5) |
| `state.rs:334-338` dispatch table copy, `match_key` | one thread's modes | T, recomputed by `refresh_dispatch` at every real switch |
| `state.rs:342` `trace: TraceState` (`trace.rs:156-180`) | registrations "per thread (one mutator)" (ADR 0027) | swapped whole (T); `sys.monitoring` registrations follow the active slot through an additive `TraceState` helper (§14) |
| `state.rs:350` `jit` engine | one engine per thread | S: one per interpreter; its per-thread cells swapped (§7.2) |
| `state.rs:353,357,361` `recording_suspended`, `jit_stepping`, `baseline_allowed` | per thread | T (`baseline_allowed` recomputed by `refresh_dispatch`) |
| `state.rs:408-412` `last_annotated`, asyncgen hooks | per thread | T |
| `state.rs:426` `deopt_rng` | one stream | T (reproducibility per thread) |
| `state.rs:416` `states: Vec<Value>` | one table | S except the per-thread keys below |
| `vm/src/registry.rs` StateKeys: `contextvars.context`, `contextvars.capi_previous`, `traceback.live_frames`, `traceback.cont_frame_objects`, `import.lazy_resolving` (re-entry on the same thread is a cycle), `trace.roots` (split) | one thread | T: per-thread slots (§3.3); `import.time_depth`, `callables.rs` `HANDED_OUT` and the other keys stay per interpreter (P15Vm) |
| `vm/src/tracemalloc.rs:80` `thread_local! STATE` | allocations happen on the thread that enabled tracing | S: move into the interpreter, tracebacks from the GIL holder |
| `vm/src/hot.rs` trip counts, `--record` recorder | one recorder | trip counts S; a `--record` recording is aborted at a hand-off like a JIT recording (§7.3) |

### 2.2 Collector (`crates/gc`, `crates/objects`)

| Where | Assumption | Fix |
|---|---|---|
| `gc/src/heap.rs:4-6`, `gc.md:7` | "one mutator per heap", `!Send` | "one mutator at a time"; the interpreter is shared by raw pointer under the GIL, `Heap` itself unchanged |
| `gc/src/native_stack.rs:31-50`, `heap.rs:205` `StackBase` | cached per `pthread_self`; scans only the collecting thread | `Heap::set_stack_base` at each switch (cheap; Linux main-thread query reads `/proc/self/maps`), and parked ranges reported as roots (§6.2) |
| `gc/src/heap/collect.rs:352-353,392,416,517-530` | native scan of one stack at minor start, major start and final remark | the same points also scan every parked range (through `RootSource::report`) |
| `heap.rs:181,548-569,846-865` cursors, `heap.rs:873-917` barrier | — | S, no change (§6.4) |
| `gc/src/heap/finalize.rs`, `objects/src/weakref.rs:446-480` | queues raise `POLL_WEAKREF` on the collecting thread | S: that word is the interpreter's poll word (§4.3) |
| `runtime.rs:707-730` `enter_finalizer`/`finalizer_base` | a base pointer into the one value stack | T (`RtLocal`) |
| `objects/src/mro.rs:114-185` method cache, `subclasses.rs:25-111` | — | S, no change (§8) |
| `vm/src/code.rs:523-525,1076-1085` collector sets | computed lazily during a collection | S: only the GIL holder collects |
| `objects/src/buffer.rs:554,643` `BufferView<'_>` borrows `&mut Rt`; `Rc<ExportCounter>` | views never outlive a call | detached pinned export for release points (§5.3) |
| `objects/src/format/compact.rs:81` `thread_local! FLOAT_TEXT` | — | harmless scratch |

### 2.3 JIT (`crates/jit`, `vm/src/jit_api.rs`)

| Where | Assumption | Fix |
|---|---|---|
| `jit_api.rs:166,248,292,354`; `dispatch.rs:267-280`; `quicken.rs:205-243` | the running thread's engine owns every anchor | S: one engine (already true once `VmThread` is the interpreter) |
| `engine.rs:552` `inhibited`, `:560` `decline_once`, `:564` `redirect`; baseline `Shared.word`/`decline` (`baseline/mod.rs:67-80`) | set by this thread's exit, consumed by its next entry | T: engine-owned cells swapped at a switch (§7.2) |
| `engine.rs:554-556` `running`, `flush_pending` | outermost native entry of one stack frees code; also the "no trips while a trace is on my stack" rule (`engine.rs:1536,1587,3098`) | code lifetime counts every thread's activations, parked ones included (§7.5); the trip rule becomes per thread (§7.2) |
| `record/mod.rs:3800` `TraceRecorder.active`; `state.rs:685-691` `refresh_dispatch` derives RECORDING from the engine | one recording, one thread | recordings never span a hand-off (§7.3) |
| `mcode.rs:85,160,346,409` write windows | per-thread `MAP_JIT` toggle / process-wide `mprotect` | S: windows never contain a release point (R5); acquire-side `isb`/serialisation (§7.6) |
| `engine.rs:596,2637,3027` wall-clock policies | time spent running is time spent in the trace | GIL waits excluded (§7.7) |
| `asm/*: POLL` guard at loop close; baseline back-edge `TH_POLL` | polls only at back edges | entry traces and baseline function entry poll too (§4.4) |
| `deps.rs:331-335` dep hook casts `&Rt` → `&VmThread` | — | S: still the interpreter |
| `record/mod.rs:3716` `thread_local! REASONS` | — | harmless |

### 2.4 C API (`crates/capi`)

| Where | Assumption | Fix |
|---|---|---|
| `lib.rs:81` `RT`, `CallScope` swap (`lib.rs:334-370`) | one runtime pointer, LIFO scopes on one thread | `RT` is the interpreter (constant); scope depth and drain list per thread (§12) |
| `lib.rs:87,168-183` `BOUND_VM`, teardown on that `VmThread` | bound to one thread | bound to the interpreter; teardown at interpreter drop only |
| `lib.rs:103` `CapiState.depth`, `drain` | outermost exit on one thread drains immediate mirrors | T: per-thread depth and drain list (§12.3) |
| `lib.rs:132,309-319` `owner_thread`, `mem.rs:666-675` `check_gil` | "holds the GIL" = owner thread | "holds the GIL" = this OS thread's TLS flag |
| `runtime.rs:241-260` `RUNTIME.current/main/owner/holder/next_id`, `POLL` | one thread state, one current | per-thread `PyThreadState`; TLS current; `POLL` = interpreter poll word with main-thread rules |
| `runtime.rs:886-1051` `PyEval_*Thread`, `PyGILState_*` | flip a flag; fatal off the owner | real GIL (§12.2) |
| `runtime.rs:1550` `PyThread_start_new_thread` | returns invalid | spawns |
| `runtime.rs:703` `PyThreadState_SetAsyncExc` | main only | any registered thread |
| `runtime.rs:1238-1315` `PyMutex_*`, lock_timed | spin-sleep holding the GIL | park with the GIL released when contended (CPython detaches) |
| `eval.rs:121-131` borrowed-result `holder` pins | one holder | per thread state |
| `cfunction.rs:97-99`, `descr.rs:117-122`, `dynload.rs:161-166` `thread_local!` registries | per OS thread by accident | S: moved into `CapiState` |
| `runtime.rs:1737,1782-1790` recursion | per `Rt` native stack anchor, per-`Thread` limit | per-thread anchor (`RtLocal`), shared limit |
| `pyos.rs:145,293,371-420` | owner thread | main-thread rules; `PyOS_Readline` Save/Restore becomes real |
| `errors.rs:1688,1712`, `traceback.rs:194-215` | owner thread | main thread / all threads |
| `capi/include/ceval.h:111-125` | stock `Py_BEGIN_ALLOW_THREADS` | unchanged; lands in real `PyEval_SaveThread` |
| numpy `NPY_BEGIN_THREADS` (`ndarraytypes.h:1090-1103`) | — | unchanged; loops now run without the GIL |

### 2.5 Native modules (`crates/builtins/src/stdlib`)

| Where | Assumption | Fix |
|---|---|---|
| `thread.rs:1-4,522-560` start | "can't start new thread" | spawn (§11) |
| `thread.rs:243,350,625-638` lock acquire, `_acquire_restore`, handle join | "would deadlock"; 10 ms polling | W + R |
| `thread.rs:34-35,870` lock state in two `Value` fields | — | native payload with a wait word |
| `thread.rs:362,886-889` `_local` | one dict | per-thread dicts (§10.3) |
| `thread.rs:398,406-409,418-449,779` `_count`, `_shutdown`, `stack_size`, `_get_main_thread_ident` | stubs | real |
| `thread.rs:502-517` `interrupt_main` | trips only when the caller owns the bridge | trips the main thread from any thread |
| `queue.rs:213-243` `SimpleQueue.get` (ADR 0035 §3) | "would deadlock"; polling | W + R |
| `imp.rs:16,56-95` `_imp` lock | depth counter, "one exclusive native owner" | real recursive lock with owner (§10.4) |
| `vm/src/import.rs` | no per-module locks | CPython's module locks (§10.4) |
| `time.rs:309-338` `sleep` | 10 ms slices holding the GIL | R |
| `signal.rs:150-162,219-249,328-336,615-644,791-823`; `signal/bridge.rs:14-35,120-170` | the bridge owner's poll word is "the" thread; `pthread_kill` refuses other ids | main-thread rules, wake main (§9) |
| `faulthandler.rs:80-122,254-334,403-490,570-655,884` | one `OWNER` thread | thread registry (§14) |
| `io/buffered.rs:190-213` `busy` | any second entry is re-entrant | owner-aware lock: same thread raises, other thread waits (§5.4) |
| socket, select, posix I/O, waitpid, spawn, fcntl, SemLock, termios, mmap, sqlite3, zlib/bz2/lzma, hash, ctypes | run holding the only thread | R (catalogue §5.5) |
| `posix/descriptors.rs:596-661`, `posixsubprocess.rs:409-438`; `builtins.md:84-92,185-192` | "child is an exact copy of the running thread" | fork rules (§13) |
| `ctypes/mod.rs:247,274-303` `CURRENT`, callbacks fall back to `capi::rt()` | — | callbacks on foreign threads take the GIL (§12.4) |
| `posix/spawn.rs:447` `environ` | — | read under the GIL only |
| `socket/resolver.rs:366-407`, `pwd.rs:236`, `grp.rs:189`, `posix/directories.rs:165`, `process.rs:559` | non-reentrant libc results | stay under the GIL |

### 2.6 Process-level

| Where | Fix |
|---|---|
| `vm/src/program.rs:1118-1129` exit sequence | `threading._shutdown` and atexit loop before finalizing; daemon threads hang (§11.4) |
| `sys.rs:73-74,378-397` `setswitchinterval` | read by the GIL (§4.2) |
| `sys.rs:140-141,688-725` `_current_frames`/`_current_exceptions` | all threads (§14) |
| `trace.rs:1631-1632,1650-1686` `_settraceallthreads` aliases | every thread (§14) |

## 3. Thread model

### 3.1 Interpreter and thread states

- **Interpreter.** The existing `VmThread` (name kept). It owns the heap, types, modules, the JIT
  engine, the C API binding, the GIL and the registry of thread states, and it contains the
  **active slot**: the per-thread fields of the thread that holds the GIL. Handlers, slow paths,
  natives and machine code keep reaching everything through the one pointer they already get.
- **`ThreadState`** (`crates/vm/src/threads.rs`, boxed, never moves). One per OS thread that ran or
  runs Python: the main thread, threads started by `_thread`, foreign threads attached by
  `PyGILState_Ensure`. It owns the thread's value stack, its bottom `ExcEntry`, its identity,
  saved copies of the active-slot fields while it is not the holder, its parked native-stack range,
  its JIT and C API per-thread records, and its boot roots.
- **Registry.** An intrusive doubly linked list of `ThreadState`s headed in the interpreter, changed
  only under the GIL, read lock-free by the faulthandler's signal handlers (entries are unlinked under
  the GIL and freed after an epoch counter shows no handler reads them, the bridge's `READERS`
  pattern, `signal/bridge.rs:14-20`).

### 3.2 Field classes

- **Hot per-thread (H): swapped.** Read by handlers or machine code at fixed offsets from `th`, so
  they stay where they are and their contents move.
- **Cold per-thread (C): in the `ThreadState`.** Reached through `vm.current()` (the active
  `ThreadState`). Fields that need a stable address per thread live here.
- **Shared (S).** Unchanged.
- **Recomputed (R).** Derived from H fields and shared configuration by `refresh_dispatch` after a
  switch.

| Field | Class | Notes |
|---|---|---|
| `Thread.pc`, `base`, `depth`, `exc`, `stack_start`, `stack_end`, `high_water`, `extra_roots` | H | `extra_roots` nodes live on the owning thread's native stack; only the head moves |
| `Thread.poll` | S word | the interpreter's eval breaker; per-thread bits moved (§4.3) |
| `Thread.recursion_limit` | S | `sys.setrecursionlimit` is interpreter-wide |
| `Rt.local: RtLocal { pending_arg, native_stack_anchor, native_stack_limit, repr_active, finalizer_base }` | H | new grouping in `objects` (ObjCore) |
| `Rt.text_scratch` | S | pop/push pool, owned while popped |
| every other `Rt` field | S | |
| `VmThread.exc_top`, `async_exc`, `last_annotated`, `asyncgen_firstiter`, `asyncgen_finalizer`, `driver_native_sp`, `recording_suspended`, `jit_stepping`, `deopt_rng`, `trace` | H | swapped field by field in `threads::switch` |
| `VmThread.table`, `match_key`, `baseline_allowed` | R | `refresh_dispatch` after every real switch |
| `exc_bottom`, value stack region (`StackRegion`), ident (`pthread_t`), native id, serial, flags (main, daemon, foreign, exiting), `_ThreadHandle` state, parked range, saved H copies, per-thread poll bits, per-thread StateKey slots, JIT words, C API record, boot roots (function, args, kwargs), `_local` membership list | C | |
| `VmThread.config`, builtins/modules/sys, intrinsics, common, hooks, collection fields, `servicing_queues`, `flush_hook`, `next_function_version`, `types`, `states` (shared keys), exit/teardown hooks, `finalizing`, `native_modules`, `cache_stats`, `jit`, `hot` trip counts | S | |

Every new field added to `abi::Thread`, `Rt` or `VmThread` must be classified in this table. A unit
test (`crates/vm/tests/threads.rs`) gives two thread states distinct values for every H field and
checks they survive alternating switches; it lists the fields, so adding one means adding it there.

### 3.3 Per-thread StateKeys

`registry.rs` gains per-thread keys: a key whose name is in `registry::PER_THREAD` (the list in §2.1)
gets its slot in the active `ThreadState`'s table instead of `VmThread.states`. The list form keeps the
declaring files (`traceback.rs`, owned by another session) unchanged. `import.time_depth` and
`HANDED_OUT` (the `co_code` registry, `callables.rs`) stay per interpreter.

### 3.4 The switch

`threads::switch(vm, incoming)` runs with the GIL held, inside `gil::take` (§4.1):

1. If `vm.active == incoming`: nothing (the same thread re-took the GIL).
2. If `vm.active` is a thread state (not null after a final release): copy its H fields out of the
   slot into its saved copies, and move its per-thread poll bits (`POLL_ASYNC_EXC`) into its record
   with `fetch_and`.
3. Copy `incoming`'s saved H fields into the slot; OR its per-thread bits into the poll word; if
   `incoming` is the main thread and the signal bridge has pending signals, set `POLL_SIGNAL`.
4. `vm.active = incoming`; `heap.set_stack_base(incoming.stack_base)`; the JIT engine swaps its
   per-thread cells (§7.2); `TraceState` shared registrations follow (§14); `refresh_dispatch()`;
   when the incoming thread's `trace.active()` disagrees with the engine's restored `inhibited`
   word (monitoring switched on or off while it was parked), the engine is told as `set_tracing`
   tells it (`state.rs:715-731`).

The saved H copy of the `Thread` part is a full `abi::Thread` value, so `frame::report_stack` and
the root enumeration read a parked thread exactly as they read the active one.

## 4. The GIL

### 4.1 Data and protocol

`crates/vm/src/gil.rs`. One `Gil` per interpreter, leaked (`&'static`) when the interpreter is
created, so a daemon thread that hangs in it after teardown never touches freed memory.

```text
Gil { state: Mutex<GilState>, cond: Condvar, switched: Condvar,
      interval_us: AtomicU64, eval_breaker: *const AtomicU32, code_epoch: AtomicU64 }
GilState { locked: bool, holder: *const ThreadState, switches: u64, waiting: u32,
           finalizing: bool, main: *const ThreadState }
```

The algorithm is CPython's (`Python/ceval_gil.c` `take_gil`/`drop_gil`, `FORCE_SWITCHING` on):

- **take(ts):** lock `state`. If `finalizing` and `ts` is not the main thread: unlock and hang
  (`loop { thread::park() }`, §11.4). While `locked`: `waiting += 1`, remember `switches`,
  `cond.wait_timeout(interval)`; on a timeout with `locked` still set and `switches` unchanged, set
  `POLL_GIL` on the eval breaker (the holder's next poll drops the GIL). Then `locked = true`; if
  `holder != ts`: `holder = ts`, `switches += 1`; `switched.notify_all()`; unlock. Then the
  acquire-side code synchronisation (§7.6), `threads::switch(vm, ts)` (§3.4), and the TLS flag
  `HOLDS_GIL = true`.
- **drop(ts, forced):** TLS `HOLDS_GIL = false`; lock; `locked = false`; `cond.notify_one()`; if
  `forced` and `waiting > 0`: wait on `switched` until `holder != ts` (the dropper does not take the
  GIL straight back); unlock. No state moves at a drop (the switch is lazy, §3.4); a thread's final
  drop sets `vm.active = null` first so nobody saves into a freed record.
- **Lock order:** `Gil.state` is innermost; nothing allocates, runs Python or takes another lock while
  holding it.
- **Memory ordering:** `Gil.state` is a mutex; its release/acquire pair orders every heap, stack and
  code write of the previous holder before the next holder's reads.
- **TLS:** `CURRENT: Cell<*mut ThreadState>` (the OS thread's own state, set when it is bound) and
  `HOLDS_GIL: Cell<bool>` in `vm::gil`. The C API's "current thread state" and `PyGILState_Check`
  read them.

The GIL is always a real mutex, also with one thread: an uncontended release/re-take is two
mutex operations around a blocking system call (tens of nanoseconds against microseconds), and the
lazy switch makes it move nothing. With no waiter nobody sets `POLL_GIL`, so the interpreter's hot
paths are unchanged until a second thread exists.

### 4.2 Switch interval and fairness

- `sys.setswitchinterval(s)` stores microseconds (as now, `sys.rs:378-397`; `ValueError("switch
  interval must be strictly positive")`) and writes `Gil.interval_us`; `getswitchinterval` reads it.
- A waiting thread asks for the GIL after one interval without a switch; the holder drops it at its
  next safepoint; forced switching hands it to a waiter. That gives CPython's ~5 ms latency and its
  convoy behaviour (CPU-bound threads alternate per interval; an I/O-bound thread waits at most one
  interval plus one poll).
- **Deferred drop:** the holder does not drop for `POLL_GIL` while it records a JIT or `--record`
  trace (bounded by the recorder's length limits); it drops at the first poll after the recording
  ends.

### 4.3 The poll word

`Thread.poll` of the active slot is the interpreter's eval breaker: one fixed address
(`Gil.eval_breaker`, the signal bridge's `POLL`, the C API's `POLL`).

| Bit | Scope | Set by | Serviced by |
|---|---|---|---|
| `POLL_GC`, `POLL_WEAKREF`, `POLL_COLLECTED` | interpreter | the collector (GIL holder) | whichever thread holds the GIL |
| `POLL_SIGNAL` | main thread | C signal handler (any thread), `interrupt_main`, switch-in of main | main only; another holder clears it and hands over (§9) |
| `POLL_ASYNC_EXC` | one thread | `request_async_exception`, `PyThreadState_SetAsyncExc` | that thread; saved/restored at a switch (§3.4) |
| `POLL_GIL` (new, `1 << 5`) | holder | a GIL waiter after one interval; thread stress | the holder: `drop(forced)` then `take` |
| `POLL_REMOTE` (`1 << 6`, ADR 0122) | main thread | `sys.remote_exec` (`remote::post_script`, any thread) | main only, at an eval-breaker check (`service_eval_breaker`), never in `service_poll`; another holder clears it and the main thread's switch-in raises it again; no wait is interrupted |

`service_poll` (`state.rs:1373-1411`) gains, after the existing services: if `POLL_GIL` is set (and no
recording runs): clear it, `drop(forced = true)`, `take`. This runs inside `slow!` with `pc`/`base`
published and no exception pending (`vm.md:545-553`), so it is a GC point with a consistent stack.

### 4.4 Where polls happen

Today: taken backward branches (`slow.rs:128-166`), backward `JMP`, `SEND`, dunder continuations,
the generator consumer loop, trace loop close (`POLL` guard), trace exits (`Engine::exit`,
`engine.rs:2534`), baseline back edges. **Function entry adds no
instruction** (measured: an `ENTER` poll test cost fib +1%, so it was dropped at the end of
batch B): `hot::service`, reached at every entry-counter trip, services the poll bits, and
counters re-arm after each trip, so recursion-only interpreted or baseline code hands the GIL
over at its next trip (every `hot_func` entries of a code object; `u16::MAX` with `--no-hot`).
Builds with `x2_no_hot` and machine-code recursion inside one entry trace hand over only at
loops, `SEND` and trace exits: a longer hand-off latency, never a correctness problem.

## 5. Release points

### 5.1 The rules

- **R0 (equivalence).** A GIL release point is, for the releasing thread, a call that may run
  arbitrary Python: other threads may allocate, collect, mutate any object, re-quicken or anchor any
  instruction, flush the JIT, change tracing. Every rule that holds around a Python-running call
  holds around it: G1–G4 (`gc.md` "Rules"), re-reading operands after `slow!` (`slow.rs:43-47`),
  nothing across instructions in locals (D7), drivers re-checking their mode after an out-of-line
  step (`dispatch.rs:30-35`), anchors resuming through the driver (ADR 0060).
- **R1 (no heap without the GIL).** Code between release and re-take touches no `Value`, `Gc`
  pointer, heap object, `Rt`/`VmThread` field, C reference count, heap allocation or Python
  exception. It returns a Rust result; the caller raises after re-taking.
- **R2 (memory).** That code reads and writes only Rust- or C-owned memory, immutable payloads
  (`bytes`, `str`) of objects a suspended frame references (objects never move), or a pinned buffer
  (§5.3). Never the storage of a resizable object without a pin.
- **R3 (native object state).** A native payload's interior state (`RefCell` streams in zlib, bz2,
  lzma, hashes; buffered I/O buffers; socket cells) used without the GIL is guarded by the object's
  own `NativeMutex` taken before the release (CPython's per-object locks).
- **R4 (signals, PEP 475).** An `EINTR` or an interrupted wait returns to the caller, which re-takes
  the GIL, runs `check_signals` (Python handlers on the main thread), and retries with the remaining
  timeout unless a handler raised.
- **R5 (never here).** No release point inside: allocation or collection, collector hooks, trace and
  release functions, `quicken::*`, `specialise_*`, `materialise`, the recorder's `before`/`after`, a
  machine-code write window, the C API's drain or service, `threads::switch`.
- **R6 (aliasing).** Release points take `&mut VmThread` (or `&mut Rt`) and pass it to the
  non-inlined `gil::release`, which stores the pointer; the compiler must therefore assume every
  interpreter field changed. Callers hold no reference derived from the interpreter (`&Dict`,
  `&mut [Value]`, `&Thread`) across the call: only owned data, `Value`s and `Gc` handles, re-read
  after. This is `CallScope`'s aliasing rule (`capi.md` §3.3) applied to threads.
- **R7 (published state).** Before releasing, the thread has published `th.pc`/`th.base` (D2: true
  for any native under `slow!`) and its parked native-stack range (§6.1).

### 5.2 API

```rust
impl VmThread {
    /// Runs `blocking` with the GIL released (CPython's Py_BEGIN/END_ALLOW_THREADS).
    #[inline(never)]
    pub fn allow_threads<R: Send>(&mut self, blocking: impl FnOnce() -> R + Send) -> R;
}
```

`allow_threads` captures a `gc::NativeFloor` in its own frame (which stays suspended until `blocking`
returns), publishes its address as the parked range's low end, aborts an active recording when other
thread states exist (§7.3), drops the GIL (not forced), runs `blocking`, re-takes the GIL and restores
the previous parked range (release points nest: a ctypes callback inside a released foreign call
re-takes and releases again, §12.4). The `Send` bounds reject raw pointers and `Rc`s in the closure
(R1 by construction for the common mistakes; `Value` must not be captured either: it is a plain word,
so the rule is enforced by review).

Waiting primitive, also in `gil.rs`:

```rust
pub struct WaitWord(AtomicU32);
impl WaitWord {
    pub fn wait(&self, expected: u32, deadline: Option<Instant>) -> Wait; // Woken | TimedOut | Interrupted
    pub fn wake_one(&self);   // async-signal-safe
    pub fn wake_all(&self);   // async-signal-safe
}
```

Linux: `futex(FUTEX_WAIT_PRIVATE / FUTEX_WAKE_PRIVATE)`; macOS: `__ulock_wait`/`__ulock_wake`
(`UL_COMPARE_AND_WAIT | ULF_NO_ERRNO`, the primitive behind libc++'s `atomic::wait` and Rust's own
fallback). Both return `EINTR` when a signal handler ran on the waiting thread, and the wake is a
single system call, so the C signal handler may call it. Measured on this machine
(`target/scratch/Threads/ulock.c`): `-EINTR` 0.20 s into a wait when `SIGALRM` fires on the waiter,
`-ETIMEDOUT` at the deadline, `0` when another thread wakes it, `0` when a signal handler running on a
different thread wakes it; a word on a never-touched zero page gives `-EFAULT` at once, so `wait`
treats `EFAULT` (and any other error) as a spurious wake-up and the caller's loop re-checks the word. Every blocking wait of x2's own primitives (locks, joins,
queues, the import lock) is a `WaitWord` wait inside `allow_threads`. The main thread publishes the
word it waits on in `gil::MAIN_WAIT` so a signal delivered to another thread can wake it (§9).

Native modules go through `crates/builtins/src/stdlib/release.rs` rather than calling
`allow_threads` directly:

- `release::released(rt, f)`: one bracket (`Py_BEGIN_ALLOW_THREADS` ... `Py_END_ALLOW_THREADS`).
- `release::syscall(rt, f)`: PEP 475's loop; `f` returns `Result<T, errno>` (errno read inside
  the closure with `release::errno`/`check`/`check_size`, since re-taking the GIL may change it);
  on `EINTR` the GIL is re-taken, the poll bits are serviced (Python handlers on the main thread;
  their exception ends the call) and the call is retried. Calls that recompute a timeout
  (`poll`, `select`, `kqueue`, socket timeouts, `sem_timedwait`) loop over `released` themselves.
- `release::HeldBytes`: a `y*` argument for the closure (pinned contiguous export, else a copy);
  writable targets detach a `PinnedView` (§5.3). Both are released on every path, including a
  handler's exception.
- `release::NativeMutex`/`NativeGuard` (§5.4) and `release::Detached` (non-`Send` interior state
  handed to the closure while the object's `NativeMutex` is held).

### 5.3 Pinned buffers (ObjCore)

`objects::buffer` gains a detached view: `BufferView::detach(self) -> PinnedView` keeps the export
count raised (so `bytearray`, `array`, `memoryview` cannot resize), holds the exporter as a `Value`
(rooted by the native frame), and exposes `as_raw() -> RawSlice` (`Send`, pointer and length) for the
closure; `PinnedView::release(self, rt)` lowers the count after the re-take. Export counters stay
`Rc` (touched only under the GIL).

### 5.4 Native objects shared between threads

- `release::NativeMutex` (holder's `thread_serial` + a three-state `WaitWord`: free, held,
  contended), taken and dropped under the GIL, so the word's transitions never race; a thread
  finding it held marks it contended and waits on the word inside `allow_threads` (a release
  between dropping the GIL and sleeping changes the word, so the futex compare catches it);
  dropping the guard wakes every waiter, which re-check under the GIL. The wait is not
  interrupted by signals (CPython's `PyMutex_Lock`). CPython's `ENTER_ZLIB`/`ENTER_HASHLIB`/
  `ENTER_BUFFERED`.
- Buffered I/O (`io/buffered.rs`): the stream lock is a `NativeMutex` held across raw calls
  (which release the GIL in `FileIO`): `try_lock` first (CPython's `ENTER_BUFFERED` fast path),
  then the same thread re-entering raises `RuntimeError("reentrant call inside <...>")`,
  another thread waits; while the interpreter finalizes the wait lasts one second and then the
  process aborts with CPython's `_enter_buffered_busy` fatal error (a daemon thread parked for
  good may hold the lock).
- `TextIOWrapper` (`io/text/wrapper.rs`): x2's own re-entrancy guard (CPython has none and
  relies on the GIL) is a `NativeMutex` too, so a thread writing while another one sits in the
  buffer's raw write waits instead of raising; `flush`/`tell` dispatched to a subclass run
  with it dropped (`NativeMutex::unlocked`).
- `select.poll`'s `running` flag stays (CPython raises on concurrent `poll()` too).

### 5.5 Catalogue

Status (Nov 17, slice S5): every row marked *done* releases through `stdlib/release.rs` with
CPython's EINTR rule for that call; file names are under `crates/builtins/src/stdlib/`.

Mandatory (another thread may be what the call waits for; without a release the program deadlocks):

| Module | Calls | Heap during the call | Status |
|---|---|---|---|
| `_thread` | lock/RLock acquire, `_acquire_restore`, handle join, `_shutdown` (`thread.rs`) | no (wait word) | done (batch B) |
| `_queue` | `SimpleQueue.get` (`queue.rs`) | no | done (batch B) |
| `time` | `sleep` (`time.rs`) | no | done (batch B) |
| `_socket` | readiness `poll` and every attempt of `call_ex` (`socket/object.rs`: `accept4`/`accept`, `connect`, `recv`, `recvfrom`, `recv_into`/`recvfrom_into`, `send`/`sendall`/`sendto`), `sendmsg`/`recvmsg(_into)` (`socket/message.rs`), `getaddrinfo` (`socket/address.rs`), `getnameinfo`, `gethostbyname(_ex)`/`gethostbyaddr` (`socket/resolver.rs`, serialized by a process-wide netdb lock inside the release, CPython's `USE_GETHOSTBYNAME_LOCK`), `close`, `shutdown`, `_socket.close` | `*_into`: pinned writable view; sends: pinned view | done |
| `select` | `select` (`select.rs`), `poll` (`select/poll.rs`; `running` flag kept), `kqueue.control` (`select/kqueue.rs`), `epoll.poll` (`select/epoll.rs`) | no (Rust-owned arrays) | done |
| `posix`/`_io` | `open`, `read`, `write`, `close`, `fstat`, `fsync`, `ftruncate` (`posix/fd.rs`), `FileIO.read`/`readall`/`readinto`/`write`/`truncate` (`io/file.rs`), `pread`/`pwrite`/`readv`/`writev`/`preadv(2)`/`pwritev(2)`/`readinto`/`sendfile`/`lockf`/`closerange` (`posix/vectored.rs`), `dup2`, `truncate`, `stat`/`lstat`, `statvfs`, `mkfifo`/`mknod`, `listdir`/`opendir`, `mkdir`/`unlink`/`rmdir`/`rename`/`replace`/`link`/`symlink`, `sync`, Linux `splice`/`copy_file_range`/`fdatasync`/`posix_fallocate`/`posix_fadvise`/`eventfd_*` | reads into Rust buffers or pinned views; writes: pinned views | done; `scandir` iteration stays under the GIL (its directory handle has no lock) |
| buffered/text I/O | lock waits (§5.4) | no | done |
| processes | `waitpid`, `wait`/`wait3`/`wait4`/`waitid` (`posix/process.rs`), `system`, `posix_spawn(p)` (`posix/spawn.rs`; `environ` copied under the GIL first; CPython keeps the GIL here, releasing is harmless) | no | done; `_posixsubprocess.fork_exec` keeps the GIL around `fork`, as CPython |
| `signal` | `pause`, `sigwait` (`signal.rs`), `sigwaitinfo`/`sigtimedwait` (`signal/linux.rs`) | no | done |
| `_multiprocessing` | `SemLock.acquire` (`multiprocessing.rs`; macOS polls `sem_trywait` in released steps, re-taking the GIL for signal checks) | no | done |
| `fcntl` | `fcntl` (incl. `F_SETLKW`), `ioctl`, `flock`, `lockf` (`fcntl.rs`) | mutable `ioctl` buffer: pinned | done |
| `termios` | `tcgetattr`, `tcsetattr`, `tcsendbreak`, `tcdrain`, `tcflush`, `tcflow` (`termios.rs`) | no | done |
| `sqlite3` | `step`, `exec`, `open_v2`, `backup_step`, blob read/write (`cursor.rs`, `connection.rs`, `blob.rs`); callbacks re-take the GIL (§12.4 path) | blob write: pinned view | open (other session's module) |
| `ctypes` | `ffi_call` (`ctypes/call.rs`) unless `FUNCFLAG_PYTHONAPI` | arguments: pinned/owned | open (P15StdlibB's module) |
| C extensions | `Py_BEGIN_ALLOW_THREADS` → `PyEval_SaveThread` (`_ssl`, `readline`, `_curses`, numpy) | C rules | done by S3 (`crates/capi`; `test_ssl` matches CPython on x2-w17) |
| `PyOS_Readline` | already brackets the read (`pyos.rs`) | no | done |

Throughput (correct without, done in S5 as CPython does): `zlib` one-shot and streaming
`compress`/`decompress`/`flush` and `_ZlibDecompressor` always (CPython releases unconditionally),
`crc32`/`adler32` above 5 KiB; `_bz2`, `_lzma`, `_zstd` (compressors, decompressors, `train_dict`,
`finalize_dict`, digested dictionaries) around the whole codec loop; hashes (`_md5`, `_sha1`,
`_sha2`, `_sha3`, `_blake2`, `_hashlib`, HMAC) for inputs longer than 2048 bytes (CPython's
`HASHLIB_GIL_MINSIZE`, exposed as `_GIL_MINSIZE`); `_hashlib` `hmac_digest`/`pbkdf2_hmac`/`scrypt`
always. Each of these objects holds a `NativeMutex` taken by every method touching its state
(also `copy()` and the getters), so threads sharing one object wait instead of failing a `RefCell`
borrow. `mmap.flush` keeps the GIL (CPython 3.15 calls `msync` holding it; another thread could
unmap the region). Cheap calls CPython brackets but that never block (`bind`, `listen`,
`socketpair`, `lseek`, `chmod`, `access`, `getcwd`, …) stay under the GIL.

Never released: non-reentrant libc lookups (`getservby*`, `getprotobyname`, `getpwent`, `getgrent`,
`readdir` of `scandir`, `getlogin`), calls that run Python, socket closes from finalizers (R5).

## 6. The collector with several stacks

### 6.1 What a parked thread publishes

Before a release (R7), in its `ThreadState`, with release ordering through the GIL mutex:

- `park_low`: the address of a `gc::NativeFloor` captured by a frame that stays suspended for the
  whole park (`allow_threads`'s frame; `service_poll`'s forced switch; the innermost `CallScope`
  floor for C code, §12.3). The floor's spilled callee-saved registers sit at that address, so the
  range below covers what the thread kept in registers.
- `stack_base`: the high end of its native stack, queried once when the thread is bound.
- its value-stack state in the saved `Thread` copy (`pc`, `base`, `high_water`) and the rest of the
  saved H fields (written at the lazy switch, §3.4, before any collection can run).

Frames below `park_low` (the blocking call, C code running without the GIL, the GIL wait itself) are
not scanned: by R1 they hold no reference that is not also held above.

### 6.2 Root enumeration

`VmRoots::report` (`state.rs:1466-1532`) reports the shared roots once (builtins, modules, types,
intrinsics, the JIT engine's roots, `Rt`'s shared roots through `Rt::report_shared_roots`) and then, for
every registered `ThreadState`:

- the active one: `report_stack(&vm.rt.th)` and `Rt::report_thread_roots(&vm.rt.local, &vm.rt.th)`
  (`th.exc`, the extra-roots list, `pending_arg`, `repr_active`), the VM H fields (`async_exc`,
  `last_annotated`, asyncgen hooks, trace callables), `exc_bottom`, per-thread StateKeys, boot roots;
  its native stack is scanned by the heap as today (`spill_and_scan` from the collecting frame to
  `set_stack_base`'s value);
- a parked one: the same from its saved copies (`report_stack(&ts.saved_thread)`, which also clears
  its dead slots and lowers its `high_water`: safe, the owner re-takes the GIL before touching its
  stack), plus `roots.conservative(ts.park_low .. ts.stack_base)`.

**gc hook (agreed with ObjCore, written by Threads):** `unsafe fn Roots::conservative(&mut self, range:
Range<usize>)` visits every aligned word in the range through `Heap::candidates(word)` (raw address
and NaN-boxed value, interior pointers included, exactly the native scan's test; a minor marks only
young objects, as for the collecting thread's stack), and `fn Heap::set_stack_base(&mut self, base:
usize)` replaces the `pthread_self` cache for the collecting thread; `native_floor` keeps applying to
the collecting thread only, and `spill_and_scan`'s `skip` range for the `Heap` itself stays.
**objects hook (agreed with ObjCore, written by Threads):** `RtLocal` (§3.2) with
`RtLocal::new_for_current_thread(budget)` anchoring
the native-stack limit on the calling OS thread, and `report_roots` split into
`report_shared_roots(&self, roots)` and `report_thread_roots(local: &RtLocal, th: &Thread, roots)`.

Minor collections, a major's start and its final remark all call `report`, so every parked thread is
rescanned at the remark: stack-slot writes have no barrier (G3) and the remark must see every stack.
The verifier calls `report` too and does no native scan, as now.

### 6.3 Thread start and exit versus the registry

A thread is registered under the GIL before it first runs Python and unregistered under the GIL after
its last frame popped and its thread-local data was cleared, as the last thing before its final drop.
Its value stack is unmapped after the drop (nobody can reach it any more).

### 6.4 Allocation and the write barrier: unchanged (confirmed)

The fast path pops a bit from the size-class cursor inside the heap, sets bitmap bits, bumps two
counters and writes the header (`heap.rs:548-569`); compiled code inlines it with absolute cursor
addresses (`gc.md` "Inline allocation"); the barrier tests `WATCH` and pushes onto the remembered set
(`heap.rs:873-917`). Only the GIL holder executes any of it, the GIL mutex orders it across holders,
and no release point lies between an inline allocation and its last payload store (no GC point, R5),
so neither needs a change. Per-thread allocation buffers would add a second allocator to the bitmaps
for no gain under a GIL (free-threading would need them, §15).

### 6.5 Finalizers, weak-reference callbacks, `gc.collect()`

- Queues stay in the heap and `Rt.weak`; they are serviced by whichever thread holds the GIL at its
  next poll (CPython runs them on the thread whose allocation triggered the collection; x2 already
  defers them to a poll, ADR 0009/0051). `tp_dealloc` of C objects may therefore run on another OS
  thread than the one that created the object, as with CPython's cyclic GC.
- `servicing_queues` stays interpreter-wide: when the servicing thread is parked inside a finalizer,
  another holder seeing the guard clears `POLL_WEAKREF` and continues; the servicing thread's loop
  drains everything left when it resumes.
- `gc.collect()`: `collect_with_native_floor` floors only the collecting thread's own scan; parked
  ranges are reported whole.
- `collections_suppressed` is per thread (swapped with the other `VmLocal` fields): set while
  that thread's `gc.collect()` runs, so another thread's automatic collections stay reported to
  `gc.callbacks` when the collecting thread releases the GIL in a callback or finalizer. Readers
  see the active (collecting) thread's flag. The JIT's weak-constant mode also requires no
  activation on any thread (§7.5).

## 7. The JIT

### 7.1 One engine, one code area per tier

The engine stays a field of the interpreter; every thread uses it under the GIL. Anchors in shared
`Code` words, `EntrySlot`s, `kbase[-9]`, exit counters and validity cells keep their single owner.
`Engine::of(vm)` and the casts of `jit_api.rs`, `exit.rs:335`, `helpers.rs:924`,
`record/access.rs:50,674`, `deps.rs:335` stay valid because `VmThread` remains the interpreter. The
engine's `Cell`/`RefCell`/`Rc` state needs no atomics: it is only touched under the GIL.

### 7.2 Per-thread engine state (VmJit)

`decline_once`, `redirect`, `inhibited` (tracing is per thread; `sys.monitoring` is interpreter-wide
and keeps inhibiting everyone), the baseline tier's `Shared.word` and `Shared.rng` (its
`--baseline-stress` generator; `decline` is never written), and a per-thread
activation count `mine` (the "a trace of mine is on my native stack" rule of `trip` and of the nested
recording check, `engine.rs:1536,1587`) are per thread. They stay engine-owned cells at their current
addresses (mcode and `EntrySlot.decline` point at them) and are swapped by
`JitEngine::swap_thread_words(&self, words: &mut JitThreadWords)`, called by `threads::switch`
(`JitThreadWords = [u64; 8]` in the `ThreadState`, opaque to the VM; `redirect: Option<(usize, u32)>`
encoded as two words and a flag). The trip rule (`self.running.get() > 0`, "no trips while a trace is
on this thread's native stack") and the nested-recording check use `mine`; the flush deferral keeps
using `running`. `recording` is not swapped (it never spans a hand-off, §7.3; asserted in debug
builds). Agreed with VmJit: Threads writes the trait method (`vm/src/jit_api.rs`, with a default body
so other `JitEngine` implementations compile) and the engine implementation (`jit/src/engine.rs`) as
additive edits. Word layout: `decline_once` (1), `redirect` (3), `inhibited` (1), `mine` (1), then
the tier's two words, which the engine's implementation passes to `Tier::swap_thread_words(&self,
words: &mut [u64; 2])` (written by Baseline once the batch-B signature is fixed).

### 7.3 Recording never spans a hand-off

- A forced switch is deferred while a recording runs (§4.2), for at most `MAX_DEFERRED_SWITCHES`
  (1024) polls in a row: a recording suspended in an outer activation around a callee that never
  returns (a thread spinning until another thread acts) would otherwise starve every other
  thread; the forced release then aborts it like a voluntary one.
- A release point (`allow_threads`, `PyEval_SaveThread`) aborts an active recording when another
  thread state is registered (`JitEngine::abort_recording(&self, vm, "GIL released")`; the same for a
  `--record` recording). `JitEngine::is_recording(&self)` is `self.recording.get().is_some()`.
  `abort_recording` ends the recording exactly like an abort from inside the recorder
  (`Step::Stop(End::Abort)`): the compiler's abort hook (`TraceRecorder`, VmRec's), then
  `self.abort(&start, Abort(reason))`, so the recorder state, the dispatch table and the penalty
  stay consistent.
- Hence no recording is active at any switch: `refresh_dispatch` on another thread never sees one,
  the recorder's raw pointers into its thread's value and native stacks (`frame_base`, `cur_base`,
  `st`, `native_sp`, `InlineFrame.caller_base`, `record/mod.rs:477,483`) never outlive it, and the
  engine keeps one recorder.
- The abort runs on the recording thread (the releasing thread is the running one) from inside an
  instruction's execution (a native or helper), never from inside the recorder's own `before`/`after`
  where `TraceRecorder.active` is borrowed; `TraceRecorder::stop` drops the boxed `Recorder` and its
  live roots, and the instruction's `after` then finds no recording (VmRec).

Loops that block on I/O are not traced while other threads exist; that is the price of the rule.

### 7.4 A parked frame in machine code

A thread parked with machine code on its native stack is always inside a helper call: every release
point and every poll service is reached through a helper (`step`/`CALLG`, `getattr`, `setattr`,
`getitem`, `setitem`, `iter_next`, `call`, `call_python*`, `gen_next`, `x2_jit_step` in baseline
code) or through `x2_jit_exit` → `Engine::exit` (whose own trace is already off the stack, but outer
nested activations remain). Such a frame consists of: the `x2_jit_enter` (or direct-entry stub)
frame with saved callee-saved registers and the 2048-byte spill area, a return address into the trace
or baseline code just after the helper call, the helper's Rust frames, and the release point's floor.
Before a helper that may collect, call-clobbered registers are already evicted to the spill area
(`jit-ir.md` §6.2, `clear_dead_roots`), so the conservative scan of `[park_low, stack_base)` sees
every live trace value (the floor holds the callee-saved ones). VmCore confirmed it for arm64: every
helper with ALLOC or PYTHON effects, `CALLG`, allocations and the slow path of the object barrier are
preceded by `evict_set(SCRATCH)`; the barrier's armed path saves live call-clobbered registers below
`sp` around its call, also inside the scanned range. VmJit confirmed it for x64 (`evict_set
(X64::SCRATCH)` before `asm_call`, `allocate`, `barrier`, `step`; live values in rbx, r12–r15 or the
`x2_jit_enter` spill slots; the seeded generator head's barrier call runs with nothing live but
memory). Interpreter frames of such a thread
are walkable but their slot values may be stale until the trace exits (introspection reads stale
locals; the collector does not care).

What other threads may do while it is parked:

- **Patch:** allowed, exactly as a Python call made from that helper on the same thread could:
  link exits to side traces, unpatch anchors, turn an entry into a jump to exit 0, unlink, retire.
  The parked thread sees the result after re-taking the GIL (§7.6). If its trace was invalidated it
  leaves at its next validity-cell check (ADR 0085 §5).
- **Flush:** must not unmap, reset or reuse the bytes it will return into, nor free what its exit will
  look up (trace by id, exit counters, `exit_links`, dependency cells). §7.5.
- **Write windows:** never span a release point (R5), so a process-wide `mprotect` window
  (Linux, x86-64) is never open while any thread could return into machine code.

### 7.5 Code lifetime

- **Batch B (correct, simple):** `running` keeps its meaning but counts every thread's activations,
  parked ones included (it already lives in the shared engine and slots point at it). A flush with
  `running > 0` defers the free as today. Correct, but a thread parked for a long time inside a trace
  (a daemon blocked in `queue.get()` called from a traced loop) keeps `flush_pending` set and blocks
  entering and installing traces for everybody.
- **Batch E (bounded):** generations. Each flush starts a new generation with a fresh `McodeArea`
  mapping (traces and baseline separately) and fresh dependency cells; an activation counts in the
  generation it entered (the slot holds that generation's counter, as it holds the engine's today);
  `free_code` retires the area and its traces, cells, exit counters and links to a parked list, freed
  when that generation's count reaches 0 (VmJit's shape). A parked thread then pins only its own old
  generation; new traces install at once.
  After `fork`, the child resets every generation count to the forking thread's own activations
  (`mine`).
- The weak trace-constant mode (`engine.rs:3098`) keeps requiring `running == 0` across all
  threads and no recording.

### 7.6 Code synchronisation at a hand-off

Every machine-code write window bumps `Gil.code_epoch` when it closes (`mcode.rs` `finish_writing`,
VmJit's file, calls `vm::gil::note_code_write()`). `gil::take` then executes, after acquiring and
before running, `isb` on aarch64 (always: one instruction per take) and, on x86-64, `cpuid` when
`code_epoch`
differs from the value this thread last saw (Intel's cross-modifying-code rule; AMD and Rosetta do not
need it but it costs nothing at that rate). `sys_icache_invalidate` / `dc cvau; ic ivau` already
broadcast the invalidation to every core.

### 7.7 Policy clocks

None: the engine's decisions read no clock (jit.md §10.5 "Determinism": runs are modelled from
counted exits, iterations and recorded work; recordings are bounded by count budgets), so GIL
waits cannot count as trace time. (Batch E had moved the clocks to the thread CPU clock; the
clocks are gone since Nov 17.)

## 8. Inline caches, quickening, versions: unchanged

Quickening, site records, guard data in cache arrays, hot counters, `LAZY_ENTRY` materialisation and
anchor bytes are written in place in shared `Code` objects (`quicken.rs:170-353`, `code.rs:1731-1814`,
`hot.rs:108-224`, `jit_api.rs:354-412`). Each writer runs under the GIL and contains no release point
(R5), so each write is atomic with respect to every other thread. A thread parked in the middle of an
instruction (inside its slow path) may find the instruction re-quickened, despecialised or anchored
when it resumes; that is already the case when the slow path ran Python that re-entered the same code,
and handlers re-read operands after `slow!` and decode the parked `pc` canonically
(`frame.rs:954-971`). Type versions, `Function.version`, dict `keys_version` and the global method
cache (`mro.rs:114-185`, three `Cell` writes with no allocation in between) are interpreter-wide and
never reused. Collector sets are computed by the collector only. Free-threading would need atomic
updates or per-thread execution copies (TODO §1 "Code mutation", FT).

## 9. Signals

- Python handlers run on the main thread only (CPython). `signal.signal`, `set_wakeup_fd`,
  `siginterrupt` from another thread raise `ValueError("signal only works in main thread of the main
  interpreter")` / `ValueError("set_wakeup_fd only works in main thread of the main interpreter")`
  (oracle). The bridge's owner test (`signal.rs:150-162`, poll-word identity) becomes "the current
  thread state is the main one", since every thread now sees the same poll word.
- The C handler (`bridge.rs:120-170`, any thread, async-signal-safe) keeps setting the pending bitset,
  `POLL_SIGNAL` on the eval breaker and the wakeup fd, and adds `WaitWord::wake_all(MAIN_WAIT)`, so a
  main thread blocked in a lock, join, queue or import-lock wait returns `Interrupted`; a signal
  delivered to the main thread itself interrupts the wait with `EINTR`. The main thread then re-takes
  the GIL (asking for it after one interval), runs the handlers, and raises or retries (R4). Oracle:
  `lock.acquire()`, `join()`, `Event.wait()`, `time.sleep()` are interrupted within the signal latency,
  also while another thread spins (`target/scratch/Threads/handover.md`).
- A non-main holder whose poll sees `POLL_SIGNAL` clears it and, when the main thread waits for the
  GIL, drops it forced; the main thread's switch-in sets `POLL_SIGNAL` again while signals are pending.
- No lost wake (SmallFix2, Nov 18): `VmThread::park` reads its wait word before the signal checks and
  waits on the value it read; `gil::wake_main` adds 2 to the main thread's word before waking it (an
  unpark sets bit 0, `gil::UNPARKED`), and deferring a signal (`gil::defer_signal`) wakes the main
  thread too. A signal that arrives between the main thread's last check and its sleep therefore
  changes the word and the sleep returns at once.
- `signal.pthread_kill(ident, sig)` kills any thread (`get_ident()` is the `pthread_t`; CPython passes
  it through unchecked); the "only this one Python thread" refusal (`signal.rs:807-810`) goes.
- `_thread.interrupt_main(signum)` from any thread trips `signum` through the bridge as if received
  (no effect when the signal is `SIG_IGN`/`SIG_DFL`, CPython) and wakes the main thread.
- New threads inherit the creator's signal mask (pthread default, as CPython); x2 does not block
  signals in its threads.
- `Py_AddPendingCall` keeps targeting the main thread.

## 10. `threading` internals

### 10.1 `_thread` locks

- `lock`: native payload `RawLock { state: WaitWord }` (0 free, 1 held, 2 held with waiters), freed by
  the kind's release function. `acquire(blocking=True, timeout=-1)`: compare-and-swap fast path with
  the GIL held; otherwise wait inside `allow_threads` with the deadline, interruptible on the main
  thread (R4); messages and argument checks as now. `release` from any thread (no owner for plain
  locks), waking one waiter when the state was 2. `locked`, `_at_fork_reinit` (fresh word).
- `RLock`: owner ident and count beside a `RawLock`; `_is_owned`, `_recursion_count`,
  `_release_save`, `_acquire_restore` (blocks instead of raising).
- `allocate_lock`, `LockType`, `TIMEOUT_MAX` unchanged.

### 10.2 Threads and handles

- `start_joinable_thread(function, handle=None, daemon=True)` and `start_new_thread(function, args,
  kwargs)` per §11.1; `RuntimeError("can't start new thread")` when the OS refuses;
  `PythonFinalizationError("can't create new thread at interpreter shutdown")` once finalizing;
  `RuntimeError("thread already started")` (`ThreadError`) for a started handle.
- `_ThreadHandle`: native `Arc<HandleState>` (state not-started/starting/running/done, ident, exit
  `WaitWord`, the OS join handle). `join(timeout=None)`: `ThreadError("Cannot join current thread")`
  for a self-join of a running thread, `PythonFinalizationError("cannot join thread at interpreter
  shutdown")` once finalizing; waits for the exit word inside `allow_threads`, then joins the OS
  thread once. `is_done`, `_set_done` (main and dummy threads), `ident`, `__repr__`.
- `_make_thread_handle(ident)`, `_get_main_thread_ident()` (the main thread's ident recorded at
  start, updated in a fork child), `_is_main_interpreter()` (True), `daemon_threads_allowed()` (True),
  `_count()` (threads started by `_thread` still running), `get_ident`, `get_native_id`, `set_name`,
  `_get_name`, `stack_size([size])` (0 = default; `ValueError("size must be at least 53248 bytes")`
  as the oracle; feeds `std::thread::Builder::stack_size`).
- `_shutdown()`: joins every non-daemon handle except the caller's, in creation order, each join
  interruptible.
- `exit()`/`exit_thread()`: raise `SystemExit` (the bootstrap swallows it).
- `_excepthook`, `_ExceptHookArgs`: unchanged (they use the current thread's ident).

### 10.3 `_thread._local`

A `_local` keeps a dict per thread: a native table from the thread state's serial (never reused) to
that thread's dict, traced by the object. The first access from a thread creates its dict and, when
the type overrides `__init__`, calls it with the arguments saved at construction (CPython; today the
arguments are rejected or dropped, `thread.rs:362`). Each `ThreadState` keeps a weak list of the
`_local`s it has a dict in; at thread exit, still holding the GIL, it removes its entries (dropping
the dicts, so `__del__` and weakref callbacks of thread-local values run before the thread is gone, as
`test_threading_local` checks). `threading._DeleteDummyThreadOnDel` relies on the same cleanup for
foreign threads (§12.2).

### 10.4 Import locks

- `_imp.acquire_lock`/`release_lock`/`lock_held`: a real recursive lock in the interpreter (owner
  thread serial, count, `WaitWord`), waited for with the GIL released; reinitialised in a fork child.
- Per-module locks in `vm/src/import.rs` (none today): CPython's `_ModuleLock` algorithm natively:
  a lock per module name held while the module body runs; a thread importing a module another thread
  is initialising waits; a wait that would close a cycle in the waits-for graph (`_blocking_on`) does
  not wait and gets the partially initialised module, as `_bootstrap._lock_unlock_module` accepts
  (`_DeadlockError`). The `importlib._bootstrap` Python path keeps using `_thread.RLock`/
  `allocate_lock`, now real.
- Lazy imports (`import/lazy.rs`, P15Import's file, parked: Threads edits): `import.lazy_resolving`
  is per thread (re-entry on the same thread is a cycle, as CPython tracks it). A thread that waited
  on another thread's module lock re-checks whether the placeholder was resolved meanwhile (the
  binding replaced) instead of resolving it again (P15Vm).

### 10.5 `_queue.SimpleQueue`

`get(block=True, timeout=None)` waits on a `WaitWord` in the native payload inside `allow_threads`;
`put` appends and wakes one waiter; ADR 0035 §3's "would deadlock" text goes.

## 11. Thread lifecycle

### 11.1 Start

On the starting thread, holding the GIL:

1. Validate as now; check `finalizing`.
2. Create the `ThreadState`: reserve its value stack (`VmConfig.thread_stack_bytes`, default
   16 MiB; the main thread keeps `stack_bytes`, 64 MiB), sentinel frame, `Thread::new`, fresh H copies
   (no handled exception, no trace function: `threading.settrace` is applied by `threading.py` inside
   the new thread; `settrace_all_threads` sets the new state's copy, §14), the boot roots (function,
   args, kwargs) reported by the root source until the thread starts, the handle.
3. Register it (it is now scanned; its stack is empty), then spawn the OS thread with
   `std::thread::Builder` (stack size from `stack_size()`, else 16 MiB as CPython on macOS). On failure:
   unregister, `RuntimeError("can't start new thread")`.

On the new thread:

4. Query its stack base, set TLS `CURRENT`, anchor its `RtLocal` native-stack limit
   (`min(native_stack_bytes, stack size − 256 KiB)`), `gil::take`.
5. Call the function through `Hooks.call` on its own value stack. `SystemExit` is swallowed; any other
   exception goes to `sys.unraisablehook` with "Exception ignored in thread started by %R"
   (`_threadmodule.c:394`). For `threading.Thread`, the function is `Thread._bootstrap`, which runs
   `threading.excepthook` itself.

### 11.2 Exit

Still holding the GIL: clear its `_local` entries, abort a recording it owns (none can exist, §7.3,
but the check is cheap), drop its boot roots, mark itself exiting, unregister, set `vm.active = null`,
final `drop`; then unmap its value stack, set the handle done and wake joiners
(CPython's order: `thread_is_exiting` notified after the thread state is deleted), and return from
the OS thread. Daemon threads are detached; non-daemon handles are joined by `_shutdown`.

### 11.3 Unhandled exceptions

`threading.excepthook` (default `_thread._excepthook`: "Exception in thread NAME:" and the traceback
on `sys.stderr`) for `threading.Thread`; unraisable hook for raw `_thread` threads; `sys.excepthook`
stays the main thread's.

### 11.4 Interpreter shutdown (`program.rs:1118-1129`)

CPython 3.15's `make_pre_finalization_calls` order, repeated until a round runs nothing:

1. `threading._shutdown()` when `threading` is in `sys.modules` (errors: "Exception ignored on
   threading shutdown" to the unraisable hook); it calls `_thread._shutdown`, which joins the
   non-daemon threads.
2. The exit hooks (`atexit`).
3. Then `Gil.finalizing = true`: from now on a non-main thread that tries to take the GIL hangs in
   `thread::park()` forever (CPython 3.14+ hangs instead of `pthread_exit`, gh-87135), so daemon
   threads stop at their next re-take while blocked ones stay blocked; new threads cannot start.
4. `sys.is_finalizing()`, `finalize_at_exit` (the final collection still scans parked daemon threads,
   which stay registered), stream flush, statistics, process exit. Daemon `ThreadState`s are not
   freed (their threads may still be inside a blocking call that returns into them).

## 12. C API threads (supersedes ADR 0071 §3 when batch D lands)

### 12.1 Thread states

Each `ThreadState` owns a C API record created on first use: the `PyThreadState` C struct (CPython's
888-byte layout, `runtime.rs:51-154`, `thread_id`, `interp`, list links), the call-scope depth, the
drain list of immediate mirrors, the borrowed-result `holder` pins (`eval.rs:121-131`), the
`PyGILState` counter and whether `PyGILState_Ensure` created the state. `PyThreadState_Get` /
`GetUnchecked` / `_PyThreadState_UncheckedGet` return the calling OS thread's state when it holds the
GIL (TLS, §4.1); `PyThreadState_Get` is fatal otherwise (CPython's message). `PyInterpreterState_
ThreadHead`/`PyThreadState_Next` walk the registry.

### 12.2 GIL functions

- `PyEval_SaveThread()`: publish the parked range (§12.3), abort a recording when other threads
  exist, `gil::drop`, return the state. `PyEval_RestoreThread(ts)`: bind if new, `gil::take(ts)`.
  `PyEval_AcquireThread`/`ReleaseThread`, `PyEval_AcquireLock`/`ReleaseLock`, `PyThreadState_Swap`
  follow CPython on top of these.
- `PyGILState_Ensure()`: no state on this OS thread → create a foreign `ThreadState` (value stack,
  stack base, `RtLocal` anchor), take the GIL, register it, counter 1, `PyGILState_UNLOCKED`
  (`threading.current_thread()` then reports a `_DummyThread`). State present and holding →
  counter + 1, `LOCKED`. Present, not holding → take, counter + 1, `UNLOCKED`.
  `PyGILState_Release`: counter − 1; drop when the matching `Ensure` took it; at 0 for a state `Ensure`
  created, run the thread-exit sequence (§11.2). `PyGILState_GetThisThreadState`, `PyGILState_Check`
  read TLS. PEP 788 `PyThreadState_Ensure*`/`Release` ride on these.
- `PyThreadState_New(interp)` creates an unbound state bound by the first `RestoreThread` on some OS
  thread; `PyThreadState_Clear`/`Delete`/`DeleteCurrent` unregister under the GIL.
- `PyThread_start_new_thread(func, arg)` spawns an OS thread running the C function with no Python
  state (it calls `PyGILState_Ensure` itself), returning its ident; `PyThread_exit_thread`,
  stack-size functions as CPython.
- `PyThreadState_SetAsyncExc(id, exc)`: find the state by ident, set its (saved or active)
  `async_exc` and `POLL_ASYNC_EXC`, return the count.
- `PyMutex_Lock` parks with the GIL released when contended (CPython detaches); `PyThread_acquire_
  lock_timed` waits on a `WaitWord` (no detach, as CPython); `intr_flag` returns `PY_LOCK_INTR` on the
  main thread when interrupted.
- The debug thread check in `crate::rt()` and `mem::check_gil` become "this OS thread holds the GIL".

### 12.3 Call scopes and the parked range of C code

- `RT` stays the interpreter's `Rt` (one address); `CallScope` keeps re-publishing it for the aliasing
  rule. `BOUND_VM` is the interpreter; teardown runs at interpreter drop, never at a thread's exit.
- Scope depth and the drain list are per thread (C record): a thread's outermost scope exit drains
  only its own immediate mirrors, which only C code on that thread can borrow. Today's shared depth
  would starve the drain while any thread blocks in C.
- `CallScope::enter` captures a `gc::NativeFloor` in its caller's frame (the x2 frame that calls C,
  suspended until C returns) and keeps the innermost floor in the C record. `PyEval_SaveThread`
  publishes that floor as `park_low`: the scan covers only suspended x2 frames, never the C frames
  that keep running without the GIL (no racy reads), while the floor's registers hold what the x2
  caller kept in callee-saved registers. A state with no scope (a foreign thread) publishes an empty
  range. C code keeps objects it uses after `Py_END_ALLOW_THREADS` alive through references it owns
  (reference counts are roots, E5), which CPython requires anyway because another thread may release
  the last reference meanwhile.

### 12.4 Shared registries and callbacks

- The `thread_local!` registries of `cfunction.rs:97-99`, `descr.rs:117-122` and `dynload.rs:161-166`
  move into `CapiState` (shared under the GIL); on a second thread they would start empty today.
- ctypes callbacks and sqlite3 callbacks invoked on a thread without the GIL take it through the
  `PyGILState_Ensure` path (the OS thread's own state when it has one, a foreign state otherwise),
  replacing the `capi::rt()` fallback of `ctypes/mod.rs:292-303`.
- `Py_GIL_DISABLED` headers stay refused (free-threading out of scope).

## 13. Fork

- `os.fork`, `forkpty`, `_posixsubprocess.fork_exec` with `preexec_fn`, `PyOS_BeforeFork`: run the
  before-fork callbacks, take the import lock, fork while holding the GIL.
- Parent: release the import lock, after-fork callbacks; when other thread states exist, the 3.12+
  `DeprecationWarning` "This process (pid=N) is multi-threaded, use of fork() may lead to deadlocks in
  the child." (CPython's `warn_about_fork_with_threads`: OS thread count, else `threading._active` +
  `_limbo`).
- Child (`gil::after_fork_child`, called from `posix::after_fork_child`, `descriptors.rs:603-608`):
  a fresh `Gil` held by the forking thread (the old one is leaked: another thread may have held its
  mutex); every other `ThreadState` unregistered and freed without running anything (their OS threads
  do not exist) and removed from `_local`s; their handles marked done; the forking thread becomes the
  main thread (`_get_main_thread_ident`, signal bridge, `MAIN_WAIT`, faulthandler); the import lock
  reinitialised (owned by the forking thread if it held it); the faulthandler watchdog forgotten; the
  JIT generation counts reset (§7.5); then the existing signal and kqueue resets and the after-fork
  callbacks. `builtins.md` "Fork" is rewritten accordingly.
- Status (Nov 17): implemented as above (`VmThread::after_fork_child` + `thread::after_fork_child`,
  first step of `posix::after_fork_child`; the warning comes after the `after_in_parent` hooks and
  counts registered thread states, not OS threads). Corpus `t4/threading/threading_fork.py` (fork from
  main and from a non-main thread, joins in the child, `register_at_fork` order, warning as error,
  `multiprocessing` fork context).

## 14. All-threads introspection

- `sys._current_frames()` / `sys._current_exceptions()`: one entry per registered thread, from the
  saved `pc`/`base` and `exc_top` chain of parked threads (ADR 0047 updated). Frame objects for a
  parked thread's frames need an additive helper in `traceback.rs` that takes the thread state.
- `faulthandler`: dump every registered thread ("Thread 0x... (most recent call first):", "Current
  thread 0x..." for the caller), the fatal and user handlers finding the current thread by
  `pthread_self`; the watchdog walks the registry (ADR 0024 updated).
- `threading.settrace_all_threads`/`setprofile_all_threads` (`sys._settraceallthreads`,
  `_setprofileallthreads`): set the adapter on the calling thread and, for every parked state,
  its function in that state's per-thread `trace.roots` list and its adapter events in
  `saved_vm.trace`. `sys.monitoring` tool names, callbacks and event sets are per interpreter
  (`trace.tools`, `VmThread::monitoring`); `switch_thread` ends with `trace::after_switch_in`,
  which recomputes stepping when the sets' generation moved (ADR 0027). Done Nov 18.
- `tracemalloc`: state moves from the thread-local into the interpreter (GIL holder's tracebacks).
- Status (Nov 17): `_current_frames`/`_current_exceptions` walk the registry
  (`traceback::{current_frames, current_exceptions}`); a parked thread's frames are detached frame
  objects linked through `f_back` (live frame objects belong to the per-thread frame registry of
  the thread running them), so their `f_locals` shows only a module/class namespace. faulthandler
  dumps every registered thread (`OWNER_THREADS`, newest first as CPython; "Current thread" by
  `pthread_self`, none for the watchdog; `all_threads=False` dumps the calling thread's stack).
  Corpus `t4/threading/threading_current_frames.py`. The settrace/monitoring split is not done:
  `trace.rs`/`monitoring.rs` belong to another session; the design and the minimal diff are in
  `target/scratch/ThreadsSig/trace-split.md`, the oracle test parked as
  `corpus/pending/threads/threading_trace_all.py`.

## 15. Free-threading: what stays open
The staged plan (a build variant, stages 1–8, and stage 0 in the default build) is
[free-threading.md](free-threading.md), ADR 0123.


- The per-thread/shared classification (§3.2) is the free-threaded thread struct: `abi::Thread` plus
  `RtLocal` plus the VM H fields plus the cold `ThreadState`. Free-threading would give each thread
  its own copy of those at its own address (`th` pointing at it) and replace the one-pointer casts
  (`Rt::from_thread`, `VmThread::from_thread`, `from_rt`, mcode `offset_of!(VmThread, …)` loads) by a
  load of the interpreter pointer; the swap (§3.4) is the only GIL-specific mechanism and lives in
  one function.
- `allow_threads` closures are already free-threading-safe regions (R1–R3).
- Not done here, and not made harder: per-thread allocation buffers and atomic heap metadata
  (§6.4), barrier ordering and concurrent marking, atomic or copied code mutation (§8), per-object
  locks for containers, stop-the-world for patching and flush (today the GIL), `PyCriticalSection*`
  and `Py_GIL_DISABLED` headers (ADR 0055).

## 16. Testing

### 16.1 Done when

- `corpus/pending/threads/` moves back into tier 4 and passes in every corpus mode on both drivers,
  with `--jit=on`, `--jit-stress`, `--gc-stress`, `--baseline=always` and `--thread-stress`; new
  corpus programs (tier 4 `threading`, tier 7 programs) cover locks, RLock/Condition/Event/Semaphore/
  Barrier, queues, thread-locals, excepthook, daemon threads at exit, `interrupt_main`, signals during
  waits, `ThreadPoolExecutor`, generators and exceptions crossing threads, JIT-hot loops in several
  threads. Outputs must be deterministic (joins, sorted results).
- CPython 3.15.2 `Lib/test` (copy from `/work/dquickts/cpython/Lib/test`, run as the ssl and sqlite3
  status docs do): `test_thread`, `test_threading`, `test_threading_local`, `test_threadsignals`,
  `test_queue`, `test_concurrent_futures` (`test_thread_pool`, `test_wait`, `test_as_completed`,
  `test_future`, `test_shutdown`, `test_deadlock` thread parts), `test_ssl` (the 105 thread failures of
  `docs/ssl-status.md`), `test_hashlib` (46 subtest errors + `TestTSAN`), `test_signal` and
  `test_sched` thread parts, `test_socketserver`, `test_logging` thread parts, `test_fork1`,
  `test_threadedtempfile`, `test_asyncio` `to_thread` and default-executor tests, `test_sqlite3`
  thread tests: same results as the oracle, failures listed and explained in a status document.
- numpy's thread tests deselected in `capi/tests/numpy/deselect.txt` (`test_argparse::
  test_thread_safe_argparse_cache`, `test_arrayprint::test_multithreaded_array_printing`,
  `test_dtype::TestMonsterType::test_deep_subarray_dtype_dealloc`, `test_hashtable` thread tests,
  `test_multithreading.py`, `test_pocketfft::TestFFTThreadSafe`, `test_io::TestSavezLoad::
  test_savez_filename_clashes`, `TestThread` of the three random test modules) pass; tokenizers'
  `train_from_iterator` (ADR 0078) runs.
- `x2 corpus/tools/micro.py` runs unmodified (`threading.Timer`, redraw thread).
- Rust tests: `crates/vm/tests/threads.rs` (switch isolation per §3.2, green-thread interleaving of
  two thread states on one OS thread, GIL hand-off and forced switching, `WaitWord` timeouts and
  interruption, collection with N parked threads under `--gc-stress` and `--gc-verify`); gc unit test
  for `Roots::conservative`; a C-suite program `capi/tests/threads.c` (foreign pthread with
  `PyGILState_Ensure`, `Py_BEGIN_ALLOW_THREADS` around a blocking call, `PyThread_start_new_thread`,
  `PyThreadState_SetAsyncExc`) matching CPython.

### 16.2 `--thread-stress[=SEED]`

`VmConfig.thread_stress` (parsed in `program.rs` next to `--gc-stress`, `program.rs:646-713`):

- every poll is taken (`POLL_GIL` re-set after each service), and at each one, when another thread
  state is runnable, the holder hands the GIL over by a seeded coin (seed per thread state, replay line
  printed like `--deopt-seed`);
- every release point hands over even when uncontended (`sched_yield` while no waiter has taken it);
- combined runs: `--thread-stress --gc-stress` (every collection with parked threads),
  `--thread-stress --jit-stress` (patching and flushes with parked activations).

`corpus/tools/run.py` adds it to `X2_FLAGS` and `SLOW_FLAGS`.

## 17. Batches and owners

Each batch compiles and passes the corpus on its own; later ones depend on earlier ones only.

| Batch | Content | Owner | Hooks from others |
|---|---|---|---|
| **A** thread-state split (one OS thread, no behaviour change) | `vm/src/threads.rs` (`ThreadState`, registry, `switch`), field moves in `state.rs` (`exc_bottom` and stack into the main `ThreadState`, `VmRoots` enumerating states), per-thread StateKeys, green-thread test; `RtLocal` + split `report_roots` (objects), `Roots::conservative` + `Heap::set_stack_base` (gc); `JitEngine::swap_thread_words` (trait default + engine impl) | Threads | ObjCore (handing objects/gc to a successor): agreed shape, Threads edits. P15Vm: agreed, Threads edits `state.rs`, `frame.rs`, `registry.rs`. VmJit: agreed, Threads edits `jit_api.rs`/`engine.rs` additively. Baseline: agreed, writes `Tier::swap_thread_words` (2 words) once Threads fixes the signature |
| **B** GIL, `_thread`, signals, shutdown | `vm/src/gil.rs` (`Gil`, `WaitWord`, `allow_threads`, TLS, isb/cpuid), `POLL_GIL` (`abi/src/thread.rs`), `service_poll`, `ENTER` poll (`hot.rs` `count_entry!`), exit sequence, `--thread-stress`; `JitEngine::is_recording`/`abort_recording`; `_thread`, `_queue`, `time.sleep`, `_imp` lock, module and lazy import locks, signal rules | Threads | P15Vm: agreed (`hot.rs`, `import.rs`, `program.rs` by Threads; `lazy.rs` is P15Import's, parked). VmJit: agreed (additive by Threads). VmRec: abort path confirmed (`TraceRecorder::stop`), entry-trace `POLL` added by Threads in `record/mod.rs` (agreed, measured); recorder abort hook agreed with VmRec when written. VmCore: agreed (entry `POLL` lowers already; eviction confirmed). VmJit: `note_code_write` call in `mcode.rs` by Threads (agreed). Baseline: agreed (`ENTER` template poll, `Tier::swap_thread_words`). P15StdlibB: agreed (`thread.rs`, ctypes by Threads). Main: `mod gil; mod threads;` in `vm/src/lib.rs`; `queue.rs`, `time.rs`, `imp.rs`, `signal*`, `faulthandler.rs` ownership |
| **C** blocking I/O releases the GIL | catalogue §5.5 (mandatory part), `NativeMutex`, buffered-I/O owner lock, ctypes release and callbacks; `PinnedView` (objects) | Threads | ObjCore: agreed shape (`PinnedView` released under the GIL). ModTerm: `termios`. ModSsl: nothing (C extension path) |
| **D** C API threads | `capi` runtime, lib, cfunction/descr/dynload registries, eval pins, pyos, errors, mem; `capi/tests/threads.c`; ADR 0071 §3 superseded | Threads | none outside `capi` |
| **E** JIT code lifetime | generations for trace and baseline areas (per-generation counts, retired areas parked until 0); no policy clock (jit.md §10.5) | VmJit (engine), VmCore (mcode, asm), Baseline (tier area) | Threads: `gil::note_code_write` (batch B) |
| **F** introspection, fork, throughput | §13, §14, throughput releases of §5.5, `stack_size` docs, contracts (`gc.md`, `vm.md`, `capi.md` §14, `builtins.md` Fork, `jit.md` §10), ADRs 0024/0027/0035/0047/0060/0083 addenda | Threads | additive `traceback.rs`/`trace.rs` helpers (other session's files: additive only) |

## 18. Risks

- **A missed per-thread field** leaks state between threads (wrong exception context, wrong recursion
  depth, wrong trace function). Mitigation: §3.2 table as the checklist, the isolation test, and
  `--thread-stress` in every corpus mode.
- **Rust aliasing across a release point** (R6): a `&mut` held by a parked thread while another
  thread writes the same struct. Sound at the LLVM level only because the borrow escapes into the
  non-inlined release; a helper inlined around a release would break it. Mitigation: one
  `#[inline(never)]` entry (`gil::release`), review rule, no Miri claim (the existing casts make none).
- **A release point that touches the heap** (R1), e.g. a closure capturing a `Value` or a slice of a
  `bytearray`: use-after-free under concurrent resize or collection. Mitigation: `Send` bounds,
  `PinnedView`, `--thread-stress --gc-stress`.
- **C extensions that keep borrowed references across `Py_BEGIN_ALLOW_THREADS`** (wrong in CPython
  too) and frames below the published floor: x2 scans only suspended x2 frames there.
- **JIT memory pinned by a parked thread** until batch E; flush starvation stops tracing for everyone
  in programs with a daemon blocked inside a traced loop.
- **macOS `__ulock_*` is private API.** Fallback if it ever breaks: `os_sync_wait_on_address`
  (macOS 14.4+) or a per-thread `pthread_cond` with the signal handler forwarding by `pthread_kill`.
- **Fork in a multi-threaded process** inherits locks held by threads that no longer exist (Rust std's
  environment lock, stdio locks, C library locks); CPython has the same hazard and warns.
- **Performance:** uncontended release/re-take at every blocking call (two mutex operations and a
  register spill); `CallScope` gains a 20-word spill per C crossing; `ENTER` gains one `or` in its
  counter test. Measured at the end of batch B and D on the kernels and the C suite.
- **Signal latency** for a main thread waiting for the GIL behind a CPU-bound thread is one interval
  (5 ms), as CPython.
- **Value-stack reservations:** 16 MiB per non-main thread (address space only); thousands of threads
  reserve tens of GiB, which Linux's overcommit heuristic may refuse, so thread value stacks are
  mapped with `MAP_NORESERVE` there (`stack.rs:30-63` maps without it today).
