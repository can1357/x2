# 0063 — Inlined Python calls in the recorder: limits and checks at trace entry

> **Superseded in part:** up-recursion and tail-recursion traces now exist (function-entry root traces, `docs/contracts/jit.md` §14 and §14.1); the eight-frame limit stays.

## Context

Phase 14 records Python calls into the callee (LuaJIT `lj_record_call`/`lj_record_ret`,
`docs/contracts/jit-ir.md` §5.7). The interpreter's call path performs per-call checks that
LuaJIT does not have: the recursion limit (`push_depth`), the stack room for the callee frame
(`ENTER`), and the high-water mark.

## Decision

- **Checks move to trace entry.** The recorder reports the deepest inline depth
  (`Finished::max_frames`) and the highest extent of any inlined frame
  (`Finished::max_top`). The latter is the callee base + frame size + the next frame's 4
  header words, for frames without snapshots of their own too. The engine enters a trace only
  when `th.depth + max_frames <= recursion_limit` and `BASE + max_top <= stack_end`. When
  either fails, the interpreter runs the code and raises where CPython would. Inside the
  trace, no call can therefore hit the limit; the exit restore raises the high-water mark for
  the frames it materialises.
- **Limits.** At most 8 inlined frames. At most 2 active frames of one function, counting
  the loop frame; a deeper recursion aborts the recording (`recursion`). LuaJIT's
  up-recursion/tail-recursion traces (a function trace looping on itself) wait for function
  traces.
- **Inlined frames never reload.** An inlined frame exists only in the trace (registers and
  the snapshots' frame markers), so the recorder refuses an `SLOAD` of its slots (`unbound slot
  in an inlined frame`). Parameters are bound by the call, locals set at `ENTER`, and
  temporaries written before read. `CALLG` inside an inlined frame aborts, as jit-ir.md §5.5
  requires.
- **Exact-arity calls only.** The callee is an exact `function` whose `fast_arity` equals the
  bound count, as the interpreter's `enter_exact` path pushes it (`FrameInfo` flags 0).
  Keyword calls, `*args` and generators stay `CALLG`/abort until their binding is recorded.

## Consequences

- Loops calling small Python functions record the whole body. An exit inside a callee
  rebuilds the interpreter frames from the snapshot's markers.
- A trace near the recursion limit is not entered, rather than raising inside it.

## Update (Nov 17): the limits measured

- **Measured, not lifted.** With call links into entry traces (jit.md §14.1) a call refused
  by the depth (8 inlined frames) or recursion (2 active frames of one function) limit links
  to the callee's entry trace instead of aborting. On x2-w11 neither limit is an abort reason
  on any of the 20 `bench/` kernels (`--jit-dump=trace`: 0 `call too deep`, 0 `recursion`).
  Micro kernels (`target/scratch/RecAsync/`): a 12-deep chain of small calls in a loop
  (`deep.py`) runs 2354 M against 3835 M with the JIT off (−39 %, entry traces and stitches past
  depth 8); mutual recursion `even`/`odd` to depth 6 (`mutual.py`) 960 M against 1668 M (−42 %)
  with 4 side-trace aborts `recursion` (blacklisted). Raising the limits would lengthen traces
  without removing an abort that costs a `bench/` kernel anything, so they stay.
