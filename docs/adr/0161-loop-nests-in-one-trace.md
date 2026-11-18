# 0161 — A nest of short loops is recorded in the trace of the loop around it

## Context

A tracing JIT anchors a trace where a loop first gets hot: the innermost loop. When that loop
makes a handful of iterations each time it is entered (a loop over the five bodies of `nbody`,
over the three components of a vector, over a row of a small matrix), every pass of the loop
around it enters the inner trace, leaves it through its exhaustion guard and continues in a
side trace or the interpreter. `nbody/2.py` ran as eight traces a step: 2 691 machine
instructions and 993 cycles, of which 280 instructions are its arithmetic. The trace boundaries
cost the state written back at each one, the guards repeated after it, an interpreter round
trip for the call of `advance`, and a `range` iterator allocated per inner loop (20 % of the run
time in the allocation helpers, 6 % in the collector).

The recorder could already unroll an inner `for` loop whose iterator has few items left
(`small_trip`), but only in the root loop's own frame, and only when the outer loop happened to
be recorded at all.

## Decision

1. **Unrolling in inlined callees.** A root loop recording follows the back edges of a `for`
   loop in a function it inlines when the loop's iterator has fewer than `LOOP_UNROLL` (15)
   items left counting the edges already followed, as it does for a loop of its own frame.
   Each unrolled `ITER_NEXT` keeps its guard, so the trip counts are speculated, not assumed:
   another count leaves the trace there.
2. **The first hot trip goes to the enclosing loop.** When the hot counter of a `for` loop
   trips and the loop is short (its iterator has fewer than `LOOP_UNROLL` items left, and
   fewer than that in all when the iterator tells how many it has handed out), the engine
   does not record it. It arms the counter of the innermost loop around it (in the same code,
   else in the caller when the call is inside a loop; never a module or class body) to trip
   at its next back edge (`Engine::defer_to_enclosing`), and that loop is recorded as a
   *nest* (`TraceStart::nest`): the short loops unrolled into one loop trace. A header hands
   its trip over once; a short enclosing loop hands it on in turn, so the nest's root is the
   first loop that is long, or has no loop around it. `X2_JIT_NONEST` turns this off.
   - A nest is one straight loop or nothing. Its recording aborts where another recording
     would end early (a call it cannot inline, an unroll limit, a link into another loop's
     trace, a loop that does not close), and it starts at a back edge where the root's own
     iterator still has an item, so the recorded pass closes the loop.
   - When a guard inside one of the unrolled loops of an installed nest turns hot (its trip
     count varies, or a branch in its body), the nest is retired instead of growing a side
     trace there: each such side trace would repeat the rest of the unrolled nest. A guard
     of the root loop's own body grows a side trace as in any trace.
   - When a nest fails either way, the loops that handed it their trips are recorded at
     their next back edge (`Engine::nest_failed`): one with loops of its own inside as a
     nest in turn, an innermost one as an ordinary loop. So the largest part of the nest
     that is one straight loop becomes one trace, and the loops around it are then recorded
     as before, linking into it. A failed attempt costs one recording and the abort's usual
     penalty for the root's header.
3. **Virtual `range` iterators.** `iter(range(a, b))` of immediate ints, the `range` dead after
   the `GET_ITER` (the existing fusion of the two instructions, in the loop frame or an inlined one), is `NEWITER` of kind 2: a fresh `range_iterator` of step 1 whose current value and
   remaining count (`max(b - a, 0)`, the difference overflow-guarded) are field stores. The
   loop's steps forward from those stores, so with constant bounds the counter folds to
   constants; the sink pass removes the iterator, and an exit that needs it rebuilds it
   (`SunkKind::RangeIter`: `range::exhausted_iter` plus the stores). Unsunk, it is the
   `new_iter` helper on the iterator type's constant. Other steps keep the `range_iter` helper.

## Consequences

- `nbody/2.py` (500 000 steps, Linux x86-64, `--jit=on`): 187 ms → 69 ms end to end; a step is
  one pass of one trace: 1 305 instructions and 290 cycles instead of 4 835 and 993. The trace
  log is one deferral per loop and one recording instead of twelve traces.
- The benchmark kernels with nests that do not flatten whole keep their trace structure or
  improve it, because the inner loops no longer get traces of their own by the luck of which
  counter trips first. User instructions with the nests against `X2_JIT_NONEST=1` on the
  same build (`--jit=on`, Linux x86-64): `bench/nbody` 1 291 M → 1 108 M, `nqueens` 4 548 M →
  3 848 M, `raytrace` 1 226 M → 1 123 M, `fannkuch` 1 431 M → 1 412 M; `deltablue` 3 525 M →
  3 762 M (its planner loop's nest is retired when a constraint list changes length; cycles
  912 M → 918 M); the others within 0.5 %.
- A flattened nest is a large trace (534 exits, 20 KiB for `nbody/2.py`); recording it takes
  about 5 ms. A nest that fails costs its recording (at most `MAX_INSTRUCTIONS` bytecodes) per
  level.
- A recording that needs more than 255 spill slots still aborts (`nbody/1.py`'s nest on
  x86-64): its loops then get their own traces as before.
