# 0024 — `faulthandler`, `_tracemalloc`, `mmap`, `_scproxy`, `syslog`, `_multiprocessing` and `_uuid` on x2's runtime

> **Updated Nov 23:** `PyMem_Raw*` allocations on the tracing thread are included in domain 0.

## Context

The unmodified stdlib and common tools import four native modules that x2 lacked:
`faulthandler` (test runners, `-X faulthandler`), `_tracemalloc` (`tracemalloc.py`, and
`warnings`, which consults it), `mmap` and, on macOS, `_scproxy` (`urllib.request`).
Each one is built on interpreter facilities that differ from CPython's.

## Decision

**`faulthandler`** (`crates/builtins/src/stdlib/faulthandler.rs`) is CPython's module with
the same output format, byte for byte, for a single interpreter thread:
- The dump is written without allocating. It walks the frame chain from the published
  `th.base`/`th.pc` through the frame headers (`vm::frame::caller_of`), escapes strings as
  `_Py_DumpASCII` does and stops after 100 frames.
- x2 runs one mutator per interpreter, so "all threads" is the current thread.
- The fatal handler runs on an alternate signal stack. Before writing, it resets the
  signal to the default disposition, then raises the signal again. CPython instead
  re-raises with the disposition that `enable()` replaced; the outcome differs only when a
  non-default handler (such as Rust's stack-overflow reporter) was installed before.
- `dump_traceback_later`'s watchdog thread reads the interpreter's frames while the
  interpreter runs, as CPython's does. The test helpers `_read_null`, `_stack_overflow` and
  `_fatal_error_c_thread` are not provided.

**`_tracemalloc`** (`tracemalloc.rs` over `vm::tracemalloc`) traces allocations:
- `start()` installs a heap allocation observer (`gc::AllocObserver`). While it is installed
  each cursor refill grants one slot, so every allocation (inlined JIT fast paths included)
  takes the slow path, which reports it; the sweep reports the death of objects allocated
  meanwhile (they get the release bit). Without tracing the fast path is unchanged.
- Each allocation records its requested size and the traceback of the published Python frames
  (`start(nframe)` frames, innermost first), keyed `(domain 0, header address)`;
  successful `PyMem_Raw*` allocations on the tracing thread are also recorded in domain 0.
  A successful resize updates the trace, an unsuccessful one leaves it alone, and free
  removes it. `PyTraceMalloc_Track` adds blocks in other domains. `_get_traces()`,
  `_get_object_traceback()`, `take_snapshot()` and domain filters see them.
- Current and peak are exact sums over the traces; memory is counted as freed when a
  collection frees it, not at `del`. Out-of-line storage (list items, dict tables) is traced
  as its own block. Allocations CPython serves from freelists are traced in x2.
- `get_tracemalloc_memory()` estimates the trace tables' size.
- `is_tracing`, `start(nframe)` with CPython's validation, `stop`, `clear_traces`,
  `get_traceback_limit` and `reset_peak` behave as in CPython.

**`mmap`** (`mmap.rs`):
- `resize()` exists only where `mremap(2)` does (Linux). On macOS it raises CPython's
  `SystemError: mmap: resizing not available--no mremap()`.
- The type defines `__iter__`, so that iteration yields one-byte `bytes`, as CPython's
  `sq_item` does. x2 has no separate sequence-item slot, so `__iter__` appears in
  `dir(mmap.mmap)`.

**`_scproxy`** reads the system configuration through SystemConfiguration and
CoreFoundation, which are not linked. The first call `dlopen`s both frameworks from the
dyld shared cache and resolves every symbol into a table kept for the life of the process,
so a process that never asks for proxies does not load them (each framework costs start-up
time and resident memory; CPython's `_scproxy` is a separate extension loaded on import).
Values of an unexpected Core Foundation type count as absent.

## Consequences

- A traceback dumped by `faulthandler` matches CPython's for the same program.
- `tracemalloc` snapshots show allocation sites; tracing slows allocation down, as in CPython.

## Addendum: `syslog`, `_multiprocessing`, `_uuid`

- **`syslog`** follows `syslogmodule.c`, including the C `int` arithmetic of `LOG_MASK` and
  `LOG_UPTO` (shift counts modulo 32). It also reproduces CPython 3.14.6's
  `LOG_MASK(-1)`, which raises `SystemError: error return without exception set`.
- **`_multiprocessing.SemLock`** uses POSIX named semaphores. On macOS a timed acquire polls
  as CPython's `sem_timedwait_save` does, `_get_value` raises `NotImplementedError`, and
  `flags` reports `HAVE_BROKEN_SEM_GETVALUE`.
  `multiprocessing.Process`, `Pipe` and the locks work with the `fork` and `spawn` start
  methods. `Queue` and `Pool` did not: they start helper threads. Superseded Nov 17 by
  ADR 0088 (OS threads under a GIL): `Queue`, `SimpleQueue`, `Pool`, `ThreadPool` and
  `concurrent.futures.ProcessPoolExecutor` work under `fork`, `forkserver` and `spawn`;
  blocking semaphore waits release the GIL. Where CPython frees an object the moment its last
  reference goes (a `multiprocessing.heap` block, a `Finalize`-registered semaphore made at import
  time in a child), x2 frees it at the next collection (ADR 0009), which CPython's
  `test_multiprocessing_*` observes in four tests (`docs/cpython-tests-status.md`).
- **`_uuid`** exists only on macOS, where libSystem has `uuid_generate_time` (but not
  `uuid_generate_time_safe`): `generate_time_safe()` returns the UUID with a `None` status
  and `has_uuid_generate_time_safe` is 0. Linux keeps the function in `libuuid`, which x2
  does not link, so `uuid.py` falls back to its Python generators.
- **`datetime` and `zoneinfo`** run on `_pydatetime` and the pure-Python `zoneinfo`.
  Two reprs differ from CPython's C modules: `IsoCalendarDate(...)` instead of
  `datetime.IsoCalendarDate(...)`, and `ZoneInfo(key=...)` instead of
  `zoneinfo.ZoneInfo(key=...)`.

## Addendum (Nov 17): several threads (ADR 0088)
"All threads" is now every thread registered with the interpreter that set up faulthandler
(`OWNER_THREADS`, newest first as CPython's thread list), each under `Thread 0x…` or, for the
thread whose `pthread_self()` received the signal or called `dump_traceback`, `Current thread
0x…`; the watchdog marks none current. Parked threads are dumped from their saved frame words,
read racily from signal handlers as CPython reads its thread list. `_fatal_error_c_thread` is
still not provided.

## Addendum (Nov 18): "Extension modules:" after a fatal signal
The fatal handler ends with CPython's `_Py_DumpExtensionModules` line, walking `sys.modules`
and `sys.stdlib_module_names` without allocating. CPython lists modules with a `PyModuleDef`;
x2 counts a module as an extension when it has a spec and its loader is `BuiltinImporter` (the
native modules) or an `ExtensionFileLoader` (C extensions). The native modules x2 has where
CPython has Python source (`_sysconfigdata_*`) or nothing (`_x2`) are listed when imported.
