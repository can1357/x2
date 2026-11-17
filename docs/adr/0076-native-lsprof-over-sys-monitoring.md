# 0076 — Native `_lsprof` over `sys.monitoring`

## Context

ADR 0043 left `_lsprof` out, so `cProfile`, `profiling.tracing`, `python -m cProfile` and
IPython's `%prun`/`%run -p` failed at import. CPython 3.15's `Modules/_lsprof.c` is built on
`sys.monitoring` (PEP 669), which x2 implements (ADR 0027): it claims tool 2
(`PROFILER_ID`) under the name `"cProfile"` and registers bound methods of the profiler as
the callbacks of PY_START/PY_RESUME/PY_THROW/PY_RETURN/PY_YIELD/PY_UNWIND/CALL/C_RETURN/C_RAISE.

## Decision

- `crates/builtins/src/stdlib/lsprof.rs` ports `_lsprof.c` and its clinic file:
  `Profiler(timer=None, timeunit=0.0, subcalls=True, builtins=True)` (subclassable, native
  payload), `enable`, `disable`, `clear`, `getstats`, the five `_*_callback` methods, and the
  `profiler_entry`/`profiler_subentry` struct sequences, with CPython's docstrings and
  messages (`cannot disable profiler in external timer`, `Exception ignored while calling
  _lsprof timer ...`, and `sys.monitoring`'s `tool 2 is already in use`, raised by calling
  the public `sys.monitoring.use_tool_id` exactly as CPython does).
- Entries are keyed by code-object identity, and builtins by their `MethodDef` (CPython's
  `m_ml`); a `method_descriptor` called with a receiver is converted to the bound builtin, so
  `list.append` and `[].append` share an entry. Labels follow `normalizeUserObj`:
  `<built-in method builtins.len>`, `<method 'append' of 'list' objects>`, `<module.name>`.
- The default timer is the monotonic clock behind `time.perf_counter`, in nanoseconds
  (factor `1e-9`); an external timer returns float seconds, or integer ticks scaled by
  `timeunit`. Its events are ignored while it runs (`activeTimers`).
- `sys.monitoring.set_events`/`set_local_events` follow CPython's `check_valid_event_set`:
  C_RETURN/C_RAISE are rejected only without CALL, and are then dropped from the stored set
  (CALL implies them), so `get_events` reports `CALL` alone. x2 rejected them always, which
  made `_lsprof.Profiler.enable()` fail.
- `select.kqueue` objects are invalidated in a forked child, as CPython's
  `kqueue_tracking_after_fork` does (a kqueue is not inherited across `fork(2)`): every
  `Kqueue` records the process's fork generation, which `posix`'s `after_fork_child` bumps,
  and a queue from an earlier generation reads as closed, `close()` is a no-op and dropping
  it closes nothing (`crates/builtins/src/stdlib/select/kqueue.rs`). Without it the
  `forkserver` start method failed in the server's `selector.close()` with `EBADF`, which
  `test_tracing_profiler`'s `test_process_forkserver_pickle` exercises.
- `_lsprof` is removed from `corpus/import_probe.xfail`, together with `cProfile`.

## Deviations

- `getstats()` lists entries and sub-entries in first-call order. CPython walks a rotating
  tree ordered by key address, an order no program can rely on; `pstats` ties may therefore
  print in a different (but deterministic) order.
- Entries the VM does not report: `with` on a native context manager runs `__enter__`/`__exit__`
  without the `CALL` event CPython 3.15 emits for its `LOAD_SPECIAL`+`CALL` sequence
  (`crates/vm/src/dunder.rs`, `exc.rs`), so `{method '__enter__' of '_io._IOBase' objects}`
  and its `__exit__` are missing (also for `sys.setprofile` and any `sys.monitoring` tool).
  `open.__module__` is `'builtins'` rather than `'_io'`, so `open` is labelled
  `{built-in method builtins.open}` instead of `{built-in method _io.open}`. Both are VM/io
  deviations, not `_lsprof`'s: IPython's `%run -p` lists 58 entries where CPython lists 60
  for the same script.
- The pure-Python `profile -o` dumps a key holding a code object (`simulate_call(cmd)`), which
  `marshal` writes since ADR 0079; `cProfile -o` keys are strings.
- No `POF_NOMEMORY`: Rust allocation failure aborts instead of the deferred `MemoryError`.
- Callables CPython implements in C but x2 implements in Python are profiled as Python
  functions (file/line labels instead of `{built-in method ...}`).

## Consequences

`cProfile`, `profiling.tracing`, `python -m cProfile`, and IPython's `%prun`, `%%prun` and
`%run -p` work. Any `sys.monitoring` tool may pass C_RETURN/C_RAISE together with CALL.
Forked children can use selectors created before the fork, as in CPython.

## Evidence

`test.test_profiling.test_tracing_profiler` (copied from CPython 3.15.2 with the `test`
package it needs): 30/30 as under the oracle, except `test_profile.ProfileTest.
test_output_file_when_changing_directory` (pure-Python `profile -o`, see above).

`corpus/t6/cprofile/*.py` (`# features: cprofile`, oracle-blessed: call counts, recursion
counts and labels, integer timers, the tool-id clash and `pstats` keys) and
`corpus/t6/select_mod/kqueue_after_fork.py` (a kqueue in a forked child reads as closed).
