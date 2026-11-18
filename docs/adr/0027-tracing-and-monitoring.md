# 0027 — Tracing and monitoring on a stepping dispatch table

## Context

ADR 0012 omitted `sys.settrace`, `sys.setprofile` and `sys.monitoring`, which breaks
`doctest` (`bdb` reads `sys.monitoring.events` at import), `pdb`/`bdb`, `trace`, `profile`
and coverage tools. CPython 3.12+ implements both legacy hooks on PEP 669 instrumentation of
its own bytecode. x2's register bytecode has different instructions, offsets and line
placement, and PLAN.md D6 forbids per-instruction flag checks in the normal tables.

## Decision

- One event layer (`vm::trace`) delivers every PEP 669 event; `settrace` and `setprofile`
  are its tools 7 and 6, translated to the legacy protocol as CPython's `legacy_tracing.c`
  does (the global function returns the local one; `f_trace`, `f_trace_lines`,
  `f_trace_opcodes`; a raising trace or profile function is removed and its exception
  propagates). Tools are called highest id first (trace, profile, then 5..0).
- While any tool has events, the thread's drivers step one instruction at a time and call
  `trace::before_instruction` (a dispatch-table swap, D6); the unwinder calls three hooks.
  Events are derived from the instruction about to run, the previous instruction of the same
  frame and a shadow stack of frames (see `docs/contracts/vm.md` §12.1).
- Frame objects keep one identity per live frame while tracing is on, or after `f_trace`
  was assigned (so `bdb.set_trace`, which assigns `f_trace` before `settrace`, works).
- As in CPython, `sys.settrace`/`sys.setprofile` functions and the shadow stack are per
  thread (the per-thread `StateKey` `trace.roots`, `TraceState` in the swapped thread fields),
  while `sys.monitoring` tool names, callbacks and event sets are per interpreter
  (`trace.tools`, `VmThread::monitoring`). A change of a tool's event sets bumps a generation;
  `VmThread::switch_thread` ends with `trace::after_switch_in`, one compare unless the
  generation moved or `_settraceallthreads`/`_setprofileallthreads` wrote the parked thread's
  adapter, in which case stepping turns on or off there and the shadow stack is rebuilt before
  the thread's first event (Threads3, Nov 18).

## Deviations from CPython

- **Offsets and lines follow x2's code.** Offsets passed to callbacks are `2 * word offset`
  (`f_lasti` units), not CPython's byte offsets. `LINE`/`'line'` events fire for lines that
  have instructions in x2's code. The compiler emits CPython's line markers (`pass`, `try:`,
  constant expression statements, `if`/`elif`/`while` on a literal, a docstring-only
  function's `def` line, a `break`/`continue` jumping to the next instruction), so these
  match. Still different: `if c: break` / `if c: continue` whose jump the optimiser folds
  into the branch report no `break`/`continue` line, nor does an `if` body that is only
  `pass` followed by `else:` report its `pass` line (the jump over the `else` that carries
  it folds into the inverted branch; a lone `if x: pass` keeps it), a class body's implicit
  return has no
  line (`f_lineno` is `None` in its `'return'` event), and a multi-line expression may report
  one line.
  `JUMP`/`BRANCH_*` events describe x2's branches (a `while` or `for` loop tests at the
  bottom), so their count and offsets differ from CPython's. `RERAISE`/`EXCEPTION_HANDLED`
  pairs from CPython's internal cleanup handlers (for example around `finally` or inside a
  generator thrown into) follow x2's handler layout.
- **`f_lineno` jumps** are allowed only where they are sound for registers and the
  exception table: the target may not need more live temporaries than the current
  position and must lie in the same exception-table region. Refused jumps raise
  `ValueError` with CPython's message when one applies (`can't jump into the body of a for
  loop`, `can't jump into an 'except' block as there's no exception`) and otherwise
  `can't jump out of a 'try' or 'with' block`, which CPython would allow.
- **`f_locals`** of a traced function frame is a write-through `FrameLocalsProxy` (PEP 667,
  ADR 0044), as on CPython 3.13+; the earlier per-event snapshot is gone.
- **`STOP_ITERATION`** is reported for a `for` loop over a Python generator that returned
  and for `yield from`/`await` receiving a return; the legacy `'exception'` event is
  reported only for the latter, as observed in CPython 3.14.6.
- No `sys.settrace`/`sys.setprofile`/`sys.monitoring` audit events are raised.

## Consequences

- `doctest`, `bdb`/`pdb`, `trace`, `profile` and `sys.monitoring`-based coverage run.
- Tracing costs one native call per instruction and nothing when off; the JIT aborts trace
  recording on activation and records nothing while tracing.
