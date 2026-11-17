# 0030 — Collector-driven callbacks wait while `gc.disable()` is in effect

## Context

Every weak-reference callback, `weakref.finalize` callback and `__del__` in x2 is
collector-driven (ADR 0009): a collection queues them and the next poll runs them. CPython runs
the ones caused by reference counts at once and the ones caused by cycles inside the
collector, which `gc.disable()` turns off. Library code relies on the latter:
`weakref.finalize._exitfunc` calls `gc.disable()` before it iterates the finalizer registry,
so no callback can change the registry under it. In x2 a callback queued by an earlier
collection ran at a poll inside that iteration, and the program ended with
`RuntimeError: dictionary changed size during iteration` printed as an ignored atexit
exception, where CPython prints nothing.

## Decision

While automatic collection is disabled, the poll service leaves the collector queues alone and
clears `Thread::POLL_WEAKREF`; `gc.enable()` raises it again, and `gc.collect()` and interpreter
exit service the queues directly, as before. (The gate is one test in
`vm::VmThread::service_poll`; the re-raise is one line in `gc.enable`.)

## Consequences

- No Python code runs from the collector while the program has disabled it, which is the
  guarantee CPython code that calls `gc.disable()` is written against.
- Difference: a callback for an object that became unreachable before `gc.disable()` runs at
  `gc.enable()`, `gc.collect()` or exit, where CPython would usually have run it at once
  (reference count) — the same class of timing difference ADR 0009 already accepts.
- Automatic collections do not run while disabled (the heap's triggers are gated), so nothing
  new is queued meanwhile except by an explicit `gc.collect()`, which services its own queue.

## Alternatives rejected

- Running queued callbacks before each `atexit` handler: fixes only the exit case; any other
  code that disables the collector around an iteration stays exposed.
- Making `finalize._exitfunc` robust: it is the unmodified oracle `Lib/` (PLAN §1).
