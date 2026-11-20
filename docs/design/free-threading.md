# Free threading

Status: design + stage 0 landed (Nov 18). Record: [ADR 0123](../adr/0123-free-threading-staged-plan.md).
Builds on [threads.md](threads.md) (OS threads under a GIL, ADR 0088) and
[subinterpreters.md](subinterpreters.md) (one `VmThread` per interpreter, ADR 0089).

x2 runs OS threads under one GIL per interpreter. This document says what it would take for
threads of **one** interpreter to run Python in parallel, splits that into stages with a cost
estimate on the single-threaded benchmarks, records which stages are useful on their own, and
records what landed now: a truthful API surface, loading of free-threading-agnostic stable-ABI
binaries, and shorter GIL hold times for blocking natives.

## 1. What CPython 3.15 promises

**To Python code (free-threaded `t` build).** `sys._is_gil_enabled()` is `False` unless the
GIL was re-enabled; `PYTHON_GIL=0|1` / `-X gil=0|1` choose at start-up; importing a C
extension that does not declare `Py_mod_gil = Py_MOD_GIL_NOT_USED` re-enables the GIL with a
`RuntimeWarning` (`_PyImport_EnableGILAndWarn`). Built-in `dict`, `list`, `set` stay internally
consistent under concurrent use through per-object locks "that behave similarly to the GIL"
(`Doc/howto/free-threading-python.rst`); iterators shared between threads may skip or repeat
items; `frame.f_locals` of a frame running on another thread may crash; constants and interned
strings are immortal; threads inherit the caller's `contextvars` context
(`sys.flags.thread_inherit_context`). Single-threaded overhead: about 1% (macOS arm64) to 8%
(x86-64 Linux) on pyperformance.

**To Python code (default build, which x2 is).** `sys._is_gil_enabled()` → `True`;
`sys.flags.gil` → 1; `-X gil=1`/`PYTHON_GIL=1` accepted and ignored; `0` is
`Fatal Python error: config_read_gil: Disabling the GIL is not supported by this build`
and anything else `PYTHON_GIL / -X gil must be "0" or "1"` (both status 1, state
`preinitialized`; the variable is read after `PYTHONHASHSEED`, before `-X gil`, which is
checked before every other `-X` option except `utf8`; an empty variable and `-E`/`-I` ignore
it); `sysconfig.get_config_var('Py_GIL_DISABLED') == 0`, `ABI_THREAD == ''`; `--help-xoptions`
and `--help-env` omit `gil` (probed on 3.15.2).

**To extensions.** `Py_GIL_DISABLED` selects the free-threaded object layout (`ob_tid`,
`ob_ref_local`, `ob_ref_shared`, `ob_mutex`) and ABI tag `cpython-315t`. `PyMutex_*` and
`PyCriticalSection*_Begin/End` are exported by **both** builds; in the default build the
`Py_BEGIN_CRITICAL_SECTION*` macros expand to `{`/`}` and the functions are empty
(`Python/critical_section.c`), because the GIL already gives the guarantee a critical section
gives: exclusive access until the thread blocks (a critical section is suspended when its thread
detaches, exactly as the GIL is released). `Py_mod_gil` is accepted by both; only the `t` build
records it (`md_requires_gil`). The free-threading-agnostic stable ABI `abi3t` (PEP 803:
`Py_TARGET_ABI3T`, opaque `PyObject`, every reference-count, type and size access a call)
loads on both builds: the default build's `EXTENSION_SUFFIXES` end with `.abi3t-<platform>.so`,
`.abi3t.so`. `PyABIInfo_Check` refuses `PyABIInfo_FREETHREADED`-only modules in the default
build ("only compatible with free-threaded CPython").

## 2. Where x2 stands

- One GIL per interpreter (ADR 0088): CPython's hand-off algorithm, every blocking call a
  release point, the collector run by the GIL holder over every thread's value stack and parked
  native-stack range, one JIT engine per interpreter, quickening and inline caches written in
  place under the GIL (threads.md §8).
- One interpreter per `VmThread`, each with its own heap, types, JIT and GIL (ADR 0089): threads
  running **different** interpreters run in parallel today. `concurrent.interpreters` and
  `concurrent.futures.InterpreterPoolExecutor` are the parallel path for CPU-bound Python
  (measurements in §7).
- No reference counts: CPython's largest free-threading cost (biased reference counting,
  deferred and immortal objects) does not exist in x2. Storage of containers is reclaimed by a
  tracing collector, which gives lock-free readers their memory-safety for free once collections
  run only with every mutator stopped at a safepoint (§4.5).

## 3. Decision: a build variant, not a runtime mode

The single-threaded interpreter must not get slower by default. Most free-threading costs sit
in Rust code that is not dispatched through a table: container natives (`dict`, `list`, `set`
mutations take a per-object lock: two atomic read-modify-writes each), ordering on arm64
(`ldar`/`stlr` for published lengths and storage pointers), atomic method-cache reads, the
allocator's per-thread cursors. A runtime mode would need a branch on each of those paths or a
second monomorphised copy of the whole object layer. So, as CPython does:

- **Default build** (today's `x2`): GIL per interpreter, nothing below changes its hot paths.
- **Free-threaded variant** (`x2` built with the `free-threading` cargo feature, executable
  `x2t`-style name, `sys.abiflags` `t`, SOABI `x2-315t-<multiarch>`): stages 2–8 compile
  in under `cfg(feature = "free-threading")`. The variant may start with the GIL on and turn it
  off when the program starts a second thread, so its single-threaded overhead is only what the
  `cfg` paths cost when uncontended.

Stages that are useful in the default build (marked **D** below) land there unconditionally;
the rest exist only in the variant.

## 4. What each subsystem needs

### 4.1 Thread state (stage 1, D)

ADR 0173 splits the interpreter from its stable thread blocks in the default build.
Each OS-thread attachment owns its ABI `Thread`, `RtLocal` and VM locals. A GIL hand-off
selects a block without exchanging its fields. The `Thread` links reach the runtime and VM
context directly, and the shared interpreter by one load.

Handlers and both native tiers keep the thread register. The poll word and cached recursion
limit stay thread-relative; the interpreter routes each request to the right block(s) and
refreshes the cached limit on changes. Baseline code hoists the interpreter link for shared
fields. The collector reports the real per-thread roots and the C API selects its calling
thread's block and reborrow. No free-threading feature is involved in this stage.

### 4.2 Allocation (stage 2)

The fast path pops a bit from a size-class cursor inside the heap and compiled code inlines it
with absolute cursor addresses (gc.md "Inline allocation"). Parallel mutators need per-thread
cursors (each thread owns the arenas it carves, as mimalloc's per-thread heaps), cursor
addresses relative to the thread register, per-thread allocation counters summed at the trigger
check, and the slow path (`alloc_slow`, arena lists, large objects) under a heap lock. Cost:
one register-relative address per inline allocation instead of an absolute one; nothing on the
interpreter's Rust path, which already goes through `&mut Rt`.

### 4.3 Write barrier and remembered set (stage 2)

The inline barrier tests `WATCH` in the header's `gc` byte; the slow path sets `REMEMBERED`,
clears `WATCH` and appends to the remembered set, and indexed writes set card bits. Under
parallel mutators: the flag update becomes one atomic `fetch_and`/`fetch_or` on the `gc` byte
(slow path only; the inline test stays a plain byte load), the append goes to a per-thread
remembered-set buffer merged at the collection, cards are set with an atomic `or`. Two threads
racing to remember one owner both append it; the merge deduplicates. Fast-path cost: none.

### 4.4 Stop-the-world handshakes (stage 3)

Collections, JIT flushes and trace patching need every mutator at a safepoint. The eval breaker
already reaches every poll site (backward branches, `SEND`, trip counters, trace loop closes,
trace exits, baseline back edges; threads.md §4.4). A new `POLL_STOP` bit set on every thread's
poll word makes each thread publish its stack (the same publication a GIL release does, §6.1 of
threads.md) and park; threads parked in a release point (blocking call) count as stopped
already, as CPython's detached threads do. The requester runs when every registered thread is
parked, then releases them. Under the GIL the handshake is the GIL itself, so this exists only
in the variant. Latency bound: the longest stretch without a poll (a long native call holding no
release point).

### 4.5 Marking and sweeping (stage 3)

Minor collections and the final remark of a major already stop the mutator; they become
stop-the-world handshakes scanning every thread's value stack precisely and native stack
conservatively (parked ranges are already roots, ADR 0088 §4). Incremental marking slices run
at a handshake too (each is short: gc.md measures pauses of a few ms); concurrent marking is not
needed for a first variant. Because objects never move and storage buffers are heap objects
freed only by a sweep that runs with every mutator stopped at a safepoint, a reader that loaded
a storage pointer before a concurrent resize keeps reading valid (old) memory until its next
safepoint: this is the quiescent-state reclamation CPython implements separately (QSBR), here
implied by the collector.

### 4.6 Containers and objects (stage 4)

- **Values never tear:** a `Value` is one aligned 64-bit word; plain loads and stores of slots
  are single-copy atomic on arm64 and x86-64.
- **Writers lock, readers do not** (CPython's model): `dict`, `list`, `set`, `bytearray`,
  instance dicts and `__slots__` mutations take a per-object lock: a `LOCKED` bit in the free
  bits 5–7 of the header's `gc` byte with waiters in a global parking lot keyed by address
  (CPython's `PyMutex` + `_PyParkingLot`). Nested operations follow CPython's critical-section
  rule (suspend held locks when blocking) to keep the GIL's deadlock freedom.
- **Publication order:** writers store items before publishing a new length or storage pointer
  with release ordering; readers load length/storage with acquire ordering (free on x86-64,
  `ldar` on arm64) and re-check after reading an item (`PyList_GetItemRef` /
  `_Py_TryIncref`-style optimistic reads).
- **Iterators** keep CPython's free-threaded semantics (no atomicity across `next` calls).

### 4.7 Quickening and inline caches (stage 5)

The interpreter rewrites `Code::words` in place (`quicken.rs`), writes guard data into cache
arrays, counts in place and anchors JIT entries in code words. With parallel readers a thread
may see a specialised opcode with a half-written cache. Options: (a) atomic per-word updates
with acquire loads at every dispatch (an `ldar` per instruction on arm64: rejected); (b)
specialise only at a stop-the-world handshake (too expensive at warm-up); (c) **per-thread code
copies, CPython 3.14's thread-local bytecode**: the first thread to run a code object uses the
shared words; a second thread that enters it gets its own copy of the words and caches,
quickened privately; anchors stay in the shared words, written at a handshake. Chosen: (c). Cost
on single-threaded runs: none (no copy is ever made); memory: one copy per code object per
extra thread that runs it.

### 4.8 The JIT (stage 6)

- **Recording** is per thread (one recorder per thread state; the engine's `Cell`/`RefCell`
  state moves into a per-thread part and a shared part behind a mutex).
- **Installing and patching** (anchors, exit links, side traces, unlinking, validity cells) run
  at a stop-the-world handshake or as single aligned-word patches (an x86-64 8-byte-aligned
  `jmp rel32` slot, an arm64 `b` word) followed by `membarrier(MEMBARRIER_CMD_PRIVATE_EXPEDITED_SYNC_CORE)`
  on Linux and `sys_icache_invalidate` + a handshake on macOS.
- **Retirement** reuses the generations of threads.md §7.5: an area is freed when every thread
  has passed a safepoint since its retirement and no activation counts it.
- **Code-cache and policy state** (trip counters, penalties) tolerate lost updates; they become
  relaxed atomics.

### 4.9 The baseline tier (stage 6)

Baseline code is generated per code object and reads the shared words; with per-thread copies
(§4.7) it is generated for the shared copy only, other threads run their own words in the
interpreter until a handshake installs a copy for them. Its back-edge poll is the safepoint.

### 4.10 Types, method cache, interning, imports (stage 7)

- Type versions and `Function.version` come from atomic counters; type attribute writes take the
  type's lock and invalidate under it.
- The global method cache (`mro.rs`, three `Cell` writes per entry) becomes a sequence-locked
  entry (version word written last with release, readers compare before and after: two loads
  more per hit), as CPython's free-threaded type cache.
- The intern table takes a lock on insert; lookups read lock-free (entries are immutable once
  published, storage reclaimed by the collector, §4.5).
- Imports: per-module import locks already exist (threads.md §10.4); `sys.modules` is a dict
  (§4.6).

### 4.11 The C API (stage 8)

- A `cpython-315t`-compatible header variant (`Py_GIL_DISABLED` layout with `ob_tid`,
  `ob_ref_local`, `ob_ref_shared`, `ob_mutex` on mirrors; today an `#error`, ADR 0055) and ABI
  tag `x2-315t-<multiarch>`; `abi3t` binaries load in both builds (§6).
- Mirror reference counts become biased (owner thread non-atomic, others atomic), the mirrors
  table gets sharded locks.
- `PyCriticalSection*` become real: a lock per object (the mirror head's lock bit, §4.6) with
  CPython's suspend-on-detach rule; `PyMutex_*` keep their parking implementation.
- Borrowed-reference APIs (`PyList_GetItem`, `PyDict_GetItem`) stay as in CPython's `t` build
  (unsafe under concurrent mutation, `*Ref` variants recommended).
- `Py_mod_gil`: a module without `Py_MOD_GIL_NOT_USED` re-enables the GIL with CPython's
  warning, as `_PyImport_CheckGILForModule` does.

## 5. Stages

Cost = expected change of single-threaded time on the benchmark kernels, in the build that
contains the stage. Estimates are [INFERENCE] from CPython's measured free-threading overheads
and the instruction counts of the touched paths, except where §7 measures; sizes are estimates
for one owner working the stage end to end, tests included. Each stage is a `TODO.md` §1 item
(FT1–FT8).

| Stage | Content | Build | Size (agent-days) | Single-threaded cost | Useful on its own |
|---|---|---|---|---|---|
| 0 | API surface (§6.1), `abi3t` loading (§6.2), GIL hold time of blocking natives (§6.3), interpreter pools as the documented parallel path | default | done | 0 (no hot path touched, §7) | yes: landed |
| 1 | Stable per-thread blocks, targeted poll words, shared interpreter by one load (ADR 0173, §4.1) | default | implemented | ≤ 1% target for retired instructions | no slot swap at GIL hand-offs; measure against previous build |
| 2 | Variant build (feature, ABI tag); per-thread allocation cursors, atomic barrier slow path, per-thread remembered sets (§4.2, §4.3) | variant | 5–7 | ≈ 0–1% | no |
| 3 | Stop-the-world handshakes; collections at handshakes (§4.4, §4.5) | variant | 4–5 | ≈ 0% (polls exist) | no |
| 4 | Container locks and publication order (§4.6) | variant | 10–15 | 3–8% (dict/list-mutation-heavy kernels: deltablue, richards, json) | no |
| 5 | Thread-local code copies (§4.7) | variant | 5–8 | 0% | no |
| 6 | JIT and baseline under parallel threads (§4.8, §4.9) | variant | 15–20 | ≈ 0% steady state | no |
| 7 | Types, method cache, intern table (§4.10) | variant | 4–5 | 1–2% (attribute-heavy kernels) | no |
| 8 | Free-threaded C API and `x2-315t` headers (§4.11) | variant | 10–15 | C-crossing-heavy code only | no |

The variant's expected single-threaded total is 5–12%, comparable to CPython's 1–8%; stages 2–8
are a multi-week effort each and land behind the feature, never in the default build.

## 6. Stage 0 (landed)

### 6.1 API surface

- `sys._is_gil_enabled()` → `True`, `sys.flags.gil` → 1, `sysconfig` `Py_GIL_DISABLED` 0 and
  `ABI_THREAD` `''` (were already true).
- `-X gil` and `PYTHON_GIL` follow the default build exactly (§1; `vm::program::gil_option`,
  `crates/vm/tests/program.rs` `gil_options_follow_the_default_build`).
- `PyMutex_Lock/Unlock/IsLocked` are real locks (`crates/capi/src/runtime.rs`): spin, then wait
  with the GIL released when contended (the holder may need the GIL to reach its unlock).
  `PyCriticalSection*_Begin/End` are empty, as in CPython's default build: under a GIL they are
  correct as no-ops (§1), and locking for real would deadlock a section that is held across a
  GIL release while another thread enters it holding the GIL. The exported set equals the
  default build's public one (`nm` of `libpython3.15.dylib`: `PyMutex_*`,
  `PyCriticalSection{,2}_{Begin,BeginMutex,End}`); the private `_PyCriticalSection_*Slow`,
  `_PyMutex_LockTimed`, `_PyRWMutex_*`, `_PyEvent_*`, `_PyParkingLot_*` belong to
  `Include/internal`, which x2 does not ship.
- `Py_mod_gil` slots are accepted (multi-phase and PEP 793) and, as in the default build, not
  recorded: nothing reads them until stage 8.
- `PyABIInfo` declaring only `PyABIInfo_FREETHREADED` is refused with CPython's message.
- C test `capi/tests/t_ft_locks.c` (built against `capi/include` and against the oracle's
  headers, same output): a `PyMutex` held across `Py_BEGIN_ALLOW_THREADS` by four contending
  threads keeps an exact counter; `Py_BEGIN_CRITICAL_SECTION`/`2`/`_MUTEX` and the explicit
  `PyCriticalSection*` functions run with the mutexes untouched; a `Py_mod_gil` slot loads.
  `capi/tests/abi3/t_stable_abi3t.c` is the `abi3t` binary of §6.2.

### 6.2 Binaries: `abi3t` loads, `cpython-315t` is refused

`abi3t` binaries never touch an object layout (opaque `PyObject`; `Py_INCREF`, `Py_TYPE`,
`Py_SIZE` are calls) and must be PEP 793 modules with a `Py_mod_abi` slot, so ADR 0078's reason
for refusing them does not apply. `EXTENSION_SUFFIXES` is now CPython's default-build list
without its version-specific and untagged entries: `['.x2-315-<multiarch>.so',
'.abi3-<multiarch>.so', '.abi3.so', '.abi3t-<multiarch>.so', '.abi3t.so']`; an `abi3t` module
must declare `PyABIInfo_STABLE` like any stable-ABI file. CPython's version-specific binaries of
either build are refused before `dlopen`; for `cpython-315t` the message says why:
`<path>: cannot load extension module <name> built for the unsupported ABI
'cpython-315t-<multiarch>' (free-threaded CPython; x2 runs Python under a GIL): x2 loads only
extension modules built against its own headers (x2-315-<multiarch>) or for the stable ABI
(abi3, abi3t), see importlib.machinery.EXTENSION_SUFFIXES; build the package from source with
x2`. Evidence: an `abi3t` PEP 793 module built with the oracle's headers
(`Py_TARGET_ABI3T 0x030f0000`; `PyArg_ParseTuple`, `PyNumber_Add`, `Py_TYPE`, `Py_INCREF`,
`PyObject_Length`, `Py_BEGIN_CRITICAL_SECTION`, `Py_mod_gil`) gives the oracle's output on x2.

### 6.3 GIL hold time

Found by running each workload of `target/scratch/FreeThread/ftwork.py` (one task = a few
hundred ms of one kind of work) four times serially and on four threads, on CPython 3.15.2 and
x2, and sampling the workloads that scaled on CPython but not on x2 with `perf`:

- `os.urandom` held the GIL and filled a Rust buffer with 256-byte `getentropy` calls (4096
  system calls per MiB on Linux), then copied it into a fresh `bytes`. Now: one `getrandom(2)`
  per call on Linux (256-byte `getentropy` on macOS, as CPython), with the GIL released, straight
  into the result's payload (`bytes::from_filled`), `EINTR` retried after the signal handlers
  with the progress kept.
- `FileIO.readall` (`open(...).read()`) released the GIL around `read(2)` but read into a Rust
  vector and copied it into a fresh large `bytes` holding the GIL: `perf` put 11% of the run in
  that `memmove`'s page faults. Now it reads into the result's payload, sized from `fstat`, with
  the GIL released, and continues in a growing buffer only when the file outgrows the estimate.
- `zlib.decompress` releases the GIL around `inflate` but copies the Rust output vector into a
  fresh large `bytes` under the GIL (13% in page faults of that copy). Unlike CPython, whose
  `free` returns the previous result's block to glibc for reuse, x2's large objects get fresh
  mappings until a collection frees the old ones; that is the large-object allocator's
  recycling, not a GIL question (handed to the memory owners, §8).
- Pure-Python CPU work does not scale on threads in either implementation (×0.9–1.06), as
  expected under a GIL; an interpreter pool scales (§7).

## 7. Measurements

Linux x86-64 build box (Xeon w9-3495X, shared with other jobs), `x2-w37-linux` before stage 0,
four tasks, best of 2, `target/scratch/FreeThread/scale.py`:

| Workload | CPython serial / 4 threads / speed-up | x2 serial / 4 threads / speed-up |
|---|---|---|
| `cpu` (integer loop) | 0.682 / 0.745 s / ×0.92 | 0.189 / 0.179 s / ×1.06 |
| `objects` (dicts, lists) | 0.713 / 1.041 s / ×0.69 | 0.632 / 0.683 s / ×0.93 |
| `sha256` 1 MiB | 0.118 / 0.030 s / ×3.92 | 0.226 / 0.057 s / ×3.96 |
| `zlib_decompress` 1 MiB | 0.173 / 0.046 s / ×3.73 | 0.100 / 0.092 s / ×1.10 |
| `bz2_compress` | 0.403 / 0.103 s / ×3.93 | 0.395 / 0.095 s / ×4.14 |
| `urandom` 1 MiB | 0.401 / 0.101 s / ×3.97 | 0.635 / 0.720 s / ×0.88 → w39: 0.353 / 0.097 s / ×3.64 |
| `file_io` 1 MiB write + read | 0.040 / 0.012 s / ×3.37 | 0.052 / 0.034 s / ×1.57 → w39: 0.043 / 0.023 s / ×1.91 |
| `sleep` | 0.805 / 0.201 s / ×4.00 | 0.805 / 0.202 s / ×4.00 |
| `regex`, `json_dumps`, `sort` | ×1.02, ×0.78, ×0.92 | ×1.30, ×0.72, ×0.95 |

`→ w39` is `x2-w39-linux`, the first build with stage 0. `FileIO.readall` of a 1 MiB file
(`target/scratch/FreeThread/io_parts.py`, 200 reads): 0.073 → 0.057 s serial, four threads
×1.0 → ×1.3; CPython 0.016 s and ×2.8, the rest being x2's fresh pages per large result (§8).
No interpreter, call, attribute or allocation path changed, so the single-threaded kernels are
unaffected; `os.urandom(1 MiB)` itself got 44% faster (one system call instead of 4096).

CPU-bound Python on four threads versus a four-interpreter `InterpreterPoolExecutor` (workers
warmed, so interpreter start-up is excluded; x2-w38-linux, box load average ≈ 60):

| Workload | CPython serial / threads / interpreters | x2 serial / threads / interpreters |
|---|---|---|
| `cpu` | 0.684 s / ×0.99 / ×4.00 | 0.041 s / ×1.00 / ×3.43 |
| `objects` | 0.709 s / ×0.66 / ×2.76 | 0.581 s / ×0.63 / ×3.65 |

## 8. Open, and owners

- Large-object recycling (§6.3, `zlib.decompress` and every large temporary `bytes`): reuse
  freed large mappings instead of mapping fresh pages; memory owners (`gc` crate).
- Stage 1 (§4.1) is the first stage useful in the default build; it rewrites the one-pointer
  casts across `abi`, `objects`, `vm`, `jit` and `capi` and is not started (§9).

## 9. Original staging rationale (before FT1)

Stage 1 is safe only as a whole: every `Rt::from_thread`/`VmThread::from_thread` cast and every
machine-code `offset_of!(VmThread, …)` load must switch to the thread block's interpreter
pointer in one change, in files owned by most of the other agents, with both backends' machine
code adjusted; half of it does not compile or, worse, compiles and reads the wrong struct. Its
benefit under a GIL is the hand-off cost, which the measurements above do not show as a
bottleneck (CPU-bound threads scale ×0.9–1.06, the same as CPython). It is the first item of the
next step, with a measured hand-off cost as its acceptance test.
