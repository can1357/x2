# 0089 — Subinterpreters: one `VmThread` per interpreter, run on the calling thread

## Context

ADR 0071 §1 refused subinterpreters ("state x2 does not have"). CPython 3.15 ships
`concurrent.interpreters` (PEP 734) over `_interpreters`, `_interpqueues` and `_interpchannels`;
numpy's `TestSubinterpreterTeardown`, `test_datetime`'s subinterpreter case and
`InterpreterPoolExecutor` need them. The inventory in `docs/design/subinterpreters.md` §4 shows that
x2's core has no hidden current runtime: every operation receives `&mut Rt`, and a `VmThread`
already owns a heap, builtin types, intern table, modules, JIT engine and (ADR 0088) a GIL and
thread registry. The process-global state is the C API binding, the signal bridge, `faulthandler`,
`syslog`, `socket`'s default timeout and the GIL module's TLS.

## Decision

1. **An interpreter is a `VmThread`.** A subinterpreter is a second boxed `VmThread` with its own
   heap, types, intern table and GIL: CPython's isolated configuration. No object is shared between
   heaps; values cross as owned Rust data (`XiData`), converted in the source interpreter and built
   in the target.
2. **Process registry** in `crates/vm/src/interpreters.rs`: ids (main 0, then 1, 2, … never
   reused), `whence`, config, running flag, reference counts; it owns subinterpreters until
   `destroy` or the main interpreter's exit (which warns
   `RuntimeWarning: remaining subinterpreters; close them with Interpreter.close()` and destroys
   them, as CPython).
3. **Run on the calling OS thread.** `exec`/`call`/`destroy` release the caller's GIL
   (`allow_threads`), attach the OS thread to the target (its existing state for this OS thread,
   else a new foreign state), run, detach and re-take the caller's GIL, as CPython's thread-state
   swap. One entry per interpreter at a time (`InterpreterError: interpreter already running`).
4. **Main-interpreter-only state, as CPython:** signal handlers and wake-up fd, `faulthandler`
   (refused in isolated subinterpreters), `syslog.openlog`/`closelog`, the line editor and the
   modules CPython refuses (`_tracemalloc`, `_suggestions`, `readline`, `_curses`,
   `_curses_panel`, `_tkinter`). `socket.setdefaulttimeout` becomes per interpreter.
5. **C API: main interpreter only for now.** `capi::init` never binds a subinterpreter;
   `_imp.create_dynamic` in a subinterpreter raises CPython's
   `ImportError: module X does not support loading in subinterpreters` before opening the library.
   Per-interpreter C API is batch S5 of the design.
6. Supersedes ADR 0071 §1 for the Python-level API; its C-level part (`Py_NewInterpreter*`
   returning NULL/an error, `Py_EndInterpreter` fatal) stands until S5.

Deviations from CPython: builtin type objects are per interpreter (`id(int)` differs); a legacy
config's `gil='shared'` and `use_main_obmalloc=True` are reported but every interpreter has its own
GIL and heap; multi-phase C extensions declaring per-interpreter-GIL support are refused in
subinterpreters until S5 (`_decimal` and `_elementtree` fall back to their Python modules).

## Consequences

`concurrent.interpreters` imports and runs on x2 without changes. Each subinterpreter costs a full
interpreter start-up (builtin types, `site`): its RSS and time are recorded in `TODO.md` §2 against
CPython's 2.7 MiB and 3.5 ms. Threads running different interpreters run in parallel once TODO §1
lands, since every interpreter has its own GIL.
