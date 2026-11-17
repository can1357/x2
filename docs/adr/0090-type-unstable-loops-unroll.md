# 0090 — Type-unstable root loops record more iterations (supersedes part of 0062)

## Context

ADR 0062 kept a type-unstable loop (a loop-carried value whose type changes around the
recorded iteration: `int` ↔ `float`, a bool that flips) as a plain one-iteration trace: each
entry runs one iteration and exits to the header through the loop snapshot. The engine then
retires such a trace ("trace runs are shorter than entering costs"), so the loop runs in the
interpreter. ADR 0062 deferred re-recording because the recorder could not continue past the
header.

## Decision

- **Unroll on instability (LuaJIT `instunroll`).** When a root loop recording reaches its
  header and the loop optimisation fails with `TypeInstability`, the recorder restores the IR,
  `pc` and `needsnap` saved before the attempt (the optimisation, DCE, narrowing and sinking
  work on a copy that is dropped) and records the next iteration through the header
  (`record::unstable::close_root`; the "inner loop" abort does not apply to that back edge).
  At the header again it tries once more. A loop whose types repeat with period *k* ≤ 5 closes
  with one `LOOP` over *k* iterations; past `INSTUNROLL` = 4 extra iterations the trace stays
  plain, now with every recorded iteration before the `POLL`.
- **Root loops only.** Side, entry and stitch traces close at the header with a link, as
  before.
- **Bounded by the recording limits.** The extra iterations count against
  `MAX_INSTRUCTIONS` and the trace length; the memory optimiser keeps no state about the
  dropped IR (it walks the buffer's chains), and `Opt::failed` is only read by tests.

## Consequences

- A loop alternating `int` and `float` (or flipping a bool) gets a looping trace instead of a
  retired one-iteration trace.
- A loop whose type changes once and then stays (an accumulator that turned `float` in the
  recorded iteration) still records 4 extra iterations before keeping the plain trace; the
  next recording starts from the stable type.
- Measured on `target/scratch/RecAsync/unstable.py` (see TODO.md §7).
