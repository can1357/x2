# 0043 — Python 3.15 native modules m–z: profilers without `_lsprof`/`_remote_debugging`

## Context

CPython 3.15 adds the `profiling` package: `profiling.tracing` is the former `cProfile`
machinery over the C accelerator `_lsprof` (`cProfile` is now a thin wrapper around it),
and `profiling.sampling` is a statistical profiler that attaches to a running process
through `_remote_debugging` (reading another interpreter's memory via platform debugging
APIs). The pure-Python `profile` module is deprecated in favour of `profiling.tracing`.
x2 has never provided `_lsprof` (x2 3.14 could not import `cProfile` either) and has no
out-of-process introspection layer.

## Decision

- *Superseded for `_lsprof` by [ADR 0076](0076-native-lsprof-over-sys-monitoring.md): `_lsprof`,
  `cProfile` and `profiling.tracing` now work.* `_lsprof` and `_remote_debugging` stay absent. Importing them raises CPython's own
  `ModuleNotFoundError: Standard library module '_lsprof' was not found` (the 3.15 import
  system's message for an unbuilt stdlib module), so:
  - `import profiling` and `import profiling.sampling` succeed (pure Python);
  - `import profiling.tracing`, `import cProfile` and `python -m cProfile` fail at
    `import _lsprof`;
  - `python -m profiling.sampling ...` fails at `import _remote_debugging` before doing
    anything.
- `profile` (pure Python over `sys.setprofile`) and `pstats` keep working, with 3.15's
  `DeprecationWarning`.
- `mmap.mmap.set_name()` validates its argument like CPython (str, UTF-8, no NUL) and then
  raises `NotImplementedError: Annotation of mmap is not supported on this platform`, which
  is CPython's behaviour everywhere except Linux anonymous maps (`PR_SET_VMA_ANON_NAME`);
  x2 does not annotate mappings on Linux either.
- `mmap.mmap.resize` exists only where `mremap(2)` does (Linux), as in CPython 3.15.

## Consequences

Programs that profile themselves with `cProfile`/`profiling.tracing` fail with an explicit
import error instead of producing wrong statistics; `profile` remains available. A native
`_lsprof` built on `sys.monitoring` callbacks (ADR 0027) would make `profiling.tracing`
work; sampling would additionally need a remote-memory reader and is out of scope.
(Superseded for sampling by ADR 0122: `_remote_debugging` over a cooperative channel.)
