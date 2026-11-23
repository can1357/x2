# 0180 — The `sys.monitoring` C API delivers to the public tools only

## Context

CPython 3.13 added a C API with which C code that runs Python-like functions reports
`sys.monitoring` events: `PyMonitoring_EnterScope` fills `PyMonitoringState.active` masks
from the interpreter's global per-event tool table, and `_PyMonitoring_Fire*Event` call the
registered callbacks of the tools in a mask (`Python/instrumentation.c`). numba 0.68.1's
dispatcher (`_dispatcher.cpp`, the 3.13+ path) uses it for every call of a jitted function
(`PY_START`, `PY_RETURN`, `RAISE`, `PY_UNWIND`); x2 declared the functions but exported none,
so `numba._dispatcher` did not load.

x2's `sys.monitoring` (`vm::monitoring`, `vm::trace`) keeps the same tool numbering. Tools
6 and 7 are the `sys.setprofile`/`sys.settrace` adapters, but they are per-thread event sets
translated to the legacy protocol from x2's shadow frame stack, not callbacks in the tool
table. In CPython, an event fired from C reaches those adapters, which then report the
innermost *Python* frame, not the C function's code-like object. CPython's global table has
entries only for the 16 ungrouped events: `EnterScope` for `C_RETURN`, `C_RAISE` or `BRANCH`
reads past it.

## Decision

1. `capi::monitoring` implements `PyMonitoring_EnterScope`/`ExitScope` and every
   `_PyMonitoring_Fire*Event` with CPython's semantics: argument layout, highest tool first,
   `DISABLE` handling, the exception events' pending exception, `StopIteration` construction
   and the errors. The vm side is `vm::monitoring::{scope_version, scope_tools, fire_from_c}`.
2. The version `EnterScope` compares is a new `MonitoringSets::version`. As CPython's global
   version, it moves when a public tool's global event set changes, when a tool is cleared or
   freed, and at `restart_events()`.
3. `active` masks hold public tools (0–5) only. Events fired from C do not reach the legacy
   adapters.
4. `C_RETURN`/`C_RAISE` masks follow `CALL`, which these events need in `set_events`; `BRANCH`
   means either branch direction. Event numbers past `BRANCH` raise `ValueError`.

## Consequences

- numba's dispatcher loads and reports jitted calls to `sys.monitoring` tools, as on CPython.
- A `sys.setprofile`/`sys.settrace` function does not see events numba (or any C code) fires
  through this API. On CPython, such a function would see spurious `'call'`/`'return'` events
  of the calling Python frame.
- `t_monitoring` checks the shared behaviour against CPython; it does not cover the deviations.

## Evidence

`capi/tests/t_monitoring.c`, `run_t_monitoring.py`; `docs/contracts/capi.md` §4.10, §15.
