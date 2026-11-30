# 0214 — Library gates: `-X x2_leaves=off`, cold-start micro rows and a versioned CPython suite runner

## Context

docs/roadmap/stdlib-in-rust.md moves the common case of library functions into Rust *leaves*
(`_x2_<module>` natives behind owned Python modules) and needs three gates before any unit
starts (P0): a way to run the library without its leaves, so the reference code stays tested and
outputs can be compared; micro rows for library operations and for cold imports, since the
plan's numbers came from throwaway scripts; and CPython's `Lib/test` run against the oracle, whose
previous harness lived in `target/scratch/` and was lost.

`cargo x micro` runs every row in a persistent worker that imports `json`, `multiprocessing`,
`resource` and their dependencies before any program, so an `import` row measured there is
partly warm. The uv build of the pinned CPython ships no `test` package.

## Decision

1. **`-X x2_leaves=off`** (also `X2_LEAVES=off`; `on`/`off` only, the option wins, `-E`
   ignores the variable) is parsed with the other `-X` options in `vm::program` into
   `Invocation::leaves_off`, carried by `builtins::InstallOptions::leaves_off` into the main
   interpreter and its subinterpreters. `crates/builtins/src/stdlib.rs` registers leaves through
   `register_leaf`, which leaves them out of the native-module table under the switch: importing
   one raises `ModuleNotFoundError`, and the owned modules' existing `except ImportError`
   fallbacks run the Python reference code. Natives needed unconditionally (`_x2`,
   `_x2_sqlite3`) are not leaves. `corpus/tools/run.py` reruns every Python corpus test that
   imports an owned module under the switch against the same expectations.
2. **Library micro rows.** `bench/micro/stdlib_<family>.py` hold the plan's 136 kernels in
   14 families, each kernel run once at a fixed size and returning a value for one printed
   checksum; `stdlib_<family>.js` hold the JavaScript table's operations.
3. **Cold-start rows.** A Python row named `import_*` (`micro_worker.Program.cold_start`) runs
   as `INTERPRETER FILE`, a process of its own per check and sample, with no worker; its cost is
   the process's (CPU, wall or instructions) beyond the least cost of the implementation's bare
   start `-S -c pass`, which equals the sum `-X importtime` reports: `site` plus the imports.
4. **`cargo x cpython-suite`** (`corpus/tools/cpython_suite.py`) fetches
   `Python-<pin>.tar.xz` through `corpus_cache` with a pinned SHA-256, unpacks only
   `Lib/test` (so x2's owned modules are not shadowed), and runs each module under the oracle
   and x2 (`default`, `interp`, `noleaves`) with `cpython_suite_child.py`, which streams every
   test's start, result (subtests one by one) and stop. A stalled or dead run is restarted
   without the tests it already started, its culprit recorded as `<timeout>`/`<crash>`.
   Normalized IDs whose x2 outcome is a failure the oracle does not have, and x2-only events,
   are differences; one not listed in `corpus/cpython_suite/<module>.remainder` fails the run.

## Evidence

On the HEAD binary of 2026-11-30 (macOS arm64), against the plan's figures from `bd765cbe41`:

- Cold rows (CPU, best of 9): `import_re` 4.9 ms (plan 5.2), `import_scripting` 18.6 ms (21.0),
  `import_asyncio` 28.5 ms (28.0), `import_logging` 12.8 ms (12.4); the bare-start
  subtraction matched `-X importtime` sums within 5% for `re`, `json`, the http-server set and
  `asyncio`, while whole-process CPU over-counted by 5–8 ms.
- A worker-based row could not have measured `json`: the worker imports it first.
- The 136 kernels, timed per kernel with the plan's own harness, agree with the rows' kernels
  within 15% for 133; all 14 family rows are within 15% of the sums of the plan's per-kernel
  times.
- `cargo x cpython-suite test_re test_json test_io test_email`: 0, 0, 29 tests (27 failing
  tests and 2 `<crash>` events in `test_io.test_signals`; 28 in interp) and 1 differences,
  against the plan's 0, 0, 28 and 1.
