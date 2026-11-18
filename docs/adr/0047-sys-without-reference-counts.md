# 0047 — `sys` introspection without reference counts or pymalloc

## Context

CPython 3.15's `sys` has functions that expose its memory manager: `getrefcount`,
`_is_immortal`, `getallocatedblocks`, `_debugmallocstats`, `_clear_type_cache`,
`_clear_internal_caches`, `_current_frames`, `_current_exceptions`, `_dump_tracelets`,
`sys._jit`, `remote_exec`. Libraries call some of them unconditionally: hypothesis calls
`sys.getrefcount` at import unless it detects PyPy or GraalPy. x2 has a tracing collector, no
reference counts and no pymalloc.

## Decision

- `sys.getrefcount(obj)` returns CPython 3.15's immortal count, 3221225472, for the objects
  CPython keeps immortal and x2 can recognise: `None`, `True`, `False`, `Ellipsis`,
  `NotImplemented`, ints from -5 to 256, `()`, `''`, one-character Latin-1 strings, `b''` and
  single bytes, and static (non-heap) types. Everything else reports 2, the count of an object
  bound to one name plus the argument. `sys._is_immortal` uses the same rule.
- `getallocatedblocks()` is the number of heap objects allocated and not yet collected.
- `_clear_internal_caches()` does nothing (x2's caches validate their own guards);
  `_clear_type_cache()` emits CPython's `DeprecationWarning` and does nothing.
- `_current_frames()` / `_current_exceptions()` map the one interpreter thread's
  `_thread.get_ident()` to its calling frame / the exception being handled (or `None`).
- `_debugmallocstats()` prints nothing. `_dump_tracelets(outpath)` writes the empty graph
  CPython writes with its JIT off. `sys._jit.is_available()` is `True` (x2's tracing JIT),
  `is_enabled()` reflects `--jit=on`, `is_active()` is `False` (a native call never runs inside
  a trace).
- `remote_exec` stays absent: x2 cannot run code injected from another process.
  (Superseded by ADR 0122: `sys.remote_exec` over x2's cooperative channel.)

Messages, text signatures and docstrings are the oracle's.

## Consequences

- Code that checks exact reference counts sees fixed values: a temporary passed directly
  (CPython 3.15: 1), an object bound to several names, a module or a class (CPython: its real
  count) all report 2. CPython's statically allocated identifier strings and code constants are
  immortal there but report 2 here.
- `sys._debugmallocstats()` output is empty.

## Evidence

Probed on 3.15.2: `getrefcount` of `None`, `True`, small ints, `()`, `''`, `'x'`, `b''`,
`Ellipsis`, `NotImplemented`, `int`, `str` is 3221225472; `getrefcount(object())` is 1 and of a
named object 2; `_is_immortal` of a large int, a heap class, `chr(1000)` and a `sys.intern`ed
runtime string is `False`; argument errors; the `_clear_type_cache` warning; `_dump_tracelets`
output with the JIT off; `sys._jit` functions and docstrings (`crates/builtins/tests/stdlib_warnings.rs`).

## Addendum (Nov 17): several threads (ADR 0088)
`_current_frames()`/`_current_exceptions()` now cover every registered thread
(`traceback::{current_frames, current_exceptions}`). The caller's frame is live; a parked
thread's frames are detached frame objects linked through `f_back` (live frame objects belong
to the frame registry of the thread running them), so their `f_lineno` is where the thread
parked and a function frame's `f_locals` shows no slots. A live frame object another thread made
(`tb_frame` of a parked thread's handled exception) reads its position from that thread's stack.
