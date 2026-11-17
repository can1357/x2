# 0062 — The loop optimiser: copy-substitution without int/float conversion

## Context

`crates/jit/src/opt/loop_.rs` ports LuaJIT's `lj_opt_loop.c` (`docs/design/jit-study.md`
§1.6). It unrolls the recorded iteration by copy-substitution into a pre-roll, `LOOP`, a body,
and `PHI`s. x2 differs from LuaJIT in four relevant ways:

- the recorder ends a trace with an explicit poll;
- slots hold boxed `Value`s, which the IR sees as `val` or typed refs;
- a `CALLG` can write any slot behind the trace's back;
- Python's `int` and `float` are distinct types.

## Decision

- **No int↔float fix-up.** LuaJIT patches a loop-carried value that turned from int to number
  (or back) with a `CONV`, because both are Lua numbers. In Python the type is observable:
  `type(x)`, `repr`, and integer semantics. Any loop-carried type change is a type
  instability (`LJ_TRERR_TYPEINS`), including a bool that flips (`true` ↔ `false` are
  distinct IR types after the recorder's exact-value specialisation).
- **No re-recording on instability** (superseded by ADR 0090: root loops now record up to 4
  more iterations). LuaJIT undoes the optimisation and records one more
  iteration (`instunroll`). x2 undoes it and keeps the plain trace: one iteration that exits
  to the header through the loop snapshot, with `POLL` after it. A trace for such a loop
  still runs one iteration per entry. Unrolling by recording again needs the recorder to
  continue past the header; that belongs with Phase 14's trace linking (a side trace or
  re-entry at the header serves the same loops).
- **`SLOAD` forwarding is explicit.** LuaJIT routes body `SLOAD`s through FOLD's `fwd_sload`,
  which reads the recorder's slot map. x2's optimiser takes the slot's value from the loop
  snapshot, so the pass is a pure IR transformation that tests can drive from text. A slot the
  loop snapshot omits is unchanged by the iteration: it is either unmodified or holds an
  `UNBOX` of its own load. The value is adapted to the recorded load's type with `BOX` or a
  guarded `UNBOX`; any other mismatch is an instability.
- **`CALLG` reloads.** After a body `CALLG`, and for unlisted slots when the pre-roll has a
  `CALLG`, a body `SLOAD` is emitted again, raw (never CSE'd). In both cases the interpreter
  may have written the slot in memory since the pre-roll's load.
- **The poll is in the body.** The body ends with a copy of the loop snapshot (header pc,
  substituted values) and `POLL`; the pre-roll has no poll. A pending signal or a GC request
  leaves at the header with the iteration's state, as the interpreter's back-edge poll does.
- **Guard hoisting under `--jit-stress`.** An invariant guard exists only in the pre-roll.
  Stress modes that fail guards or refuse entries can therefore exit there, but never in the
  body for an invariant check. Exits through copied snapshots restore the same frame as
  iterating the plain trace would; the differential tests check this. Exit counters are per
  snapshot, so a hot exit in the body is a different snapshot from its pre-roll twin.

## Consequences

- Loops whose slots keep their types run as pre-roll + body. FOLD/CSE removes invariant
  loads, type guards and computations from the body.
- Type-unstable loops still get a trace, one iteration per entry, until Phase 14 can link
  them.
- `Finished::plain` keeps the unoptimised trace for differential tests and debugging.

## Update (Nov 17): re-recording type-unstable loops

- **Built** (ADR 0090, `record/unstable.rs`): a root loop recording whose loop optimisation
  fails with `TypeInstability` records up to 4 more iterations through its header (LuaJIT
  `instunroll`) and closes as soon as the header types match the entry, so a loop whose types
  repeat with a period of up to 5 gets one `LOOP` over the period. It stops early when an extra
  iteration ends with the same header types as the previous one (a type that changed once
  cannot converge). Side, entry and stitch traces are unchanged.
- **Measured** (instructions retired, `X2_CODE_CACHE=0`, `target/scratch/RecAsync/`): an
  `int`/`float`-alternating loop (`unstable.py`) 448 M (w11, a one-iteration trace retired as
  "shorter than entering costs") → 221 M (w13/w14, `LOOP` over two iterations; 432 M with the
  JIT off); aborts 1 → 0. No `bench/` kernel has a type-unstable root loop; on w14 the only
  unstable one (`exceptions_hot`) came from a wide-int accumulator rule since removed.
- **Not built, measured not worth it:** a separate root trace per new type at the anchor
  ("re-record after N exits on the same type guard"). A loop whose type changes once and
  stays (`drift.py`: `int` for half the run, then `float`) already runs −43 % against the JIT
  off: the header guard's exit grows a side trace that links back to the root (LuaJIT's
  mechanism), and period-k alternation is covered by the unrolled recording above.
