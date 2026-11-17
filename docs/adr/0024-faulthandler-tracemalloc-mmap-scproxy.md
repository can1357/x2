# 0024 — `faulthandler`, `_tracemalloc`, `mmap`, `_scproxy`, `syslog`, `_multiprocessing` and `_uuid` on x2's runtime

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

**`_tracemalloc`** (`tracemalloc.rs`) does not record per-allocation tracebacks:
- `_get_object_traceback()` returns `None`, `_get_traces()` returns `[]`, and
  `tracemalloc.take_snapshot()` holds no traces.
- `get_traced_memory()` reports the heap bytes allocated and not yet freed since `start()`:
  the collector's `bytes_allocated - bytes_collected`, plus the bytes that live objects own
  outside the heap.
- Its peak is the largest value seen by `get_traced_memory()`/`reset_peak()`; transient
  peaks between two calls are not seen.
- Memory is counted as freed when a collection frees it, not at `del`.
- `get_tracemalloc_memory()` is 0.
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
- `tracemalloc` programs run, but report no allocation sites. The `warnings` module keeps
  printing its "Enable tracemalloc to get the object allocation traceback" hint, as CPython
  does while tracing is off.

## Addendum: `syslog`, `_multiprocessing`, `_uuid`

- **`syslog`** follows `syslogmodule.c`, including the C `int` arithmetic of `LOG_MASK` and
  `LOG_UPTO` (shift counts modulo 32). It also reproduces CPython 3.14.6's
  `LOG_MASK(-1)`, which raises `SystemError: error return without exception set`.
- **`_multiprocessing.SemLock`** uses POSIX named semaphores. On macOS a timed acquire polls
  as CPython's `sem_timedwait_save` does, `_get_value` raises `NotImplementedError`, and
  `flags` reports `HAVE_BROKEN_SEM_GETVALUE`.
  `multiprocessing.Process`, `Pipe` and the locks work with the `fork` and `spawn` start
  methods. `Queue` and `Pool` do not: they start helper threads, and x2 cannot create OS
  threads, so they raise `RuntimeError: can't start new thread`.
- **`_uuid`** exists only on macOS, where libSystem has `uuid_generate_time` (but not
  `uuid_generate_time_safe`): `generate_time_safe()` returns the UUID with a `None` status
  and `has_uuid_generate_time_safe` is 0. Linux keeps the function in `libuuid`, which x2
  does not link, so `uuid.py` falls back to its Python generators.
- **`datetime` and `zoneinfo`** run on `_pydatetime` and the pure-Python `zoneinfo`.
  Two reprs differ from CPython's C modules: `IsoCalendarDate(...)` instead of
  `datetime.IsoCalendarDate(...)`, and `ZoneInfo(key=...)` instead of
  `zoneinfo.ZoneInfo(key=...)`.
