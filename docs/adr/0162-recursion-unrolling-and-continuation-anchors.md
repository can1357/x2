# 0162 — Recursion unrolled in every trace (three deep, five since the amendment), and through continuation anchors

## Context

Tree recursion (PLB merkletrees and binarytrees, `bench/fib.py`, `bench/binary_trees.py`) ran
as chains of small traces: an entry trace unrolled one level and closed with an up-recursion
link (`recunroll` = 2, as LuaJIT); every other self call of a side or continuation trace was a
call link into the entry trace, and every return a return link into a stitch trace at the
caller's resume pc (contracts/jit.md §14.1). Each link writes a frame (four header words, the
live slots boxed, room and recursion-limit checks) and the trace it enters loads and guards
the same values again. On x86-64 (precise instruction samples, merkletrees 15 after the truth
tests were inlined): the link tails were 25.5 % of the machine code's instructions, the
`SLOAD`/`UNBOX`/`type.version`/`hdr.aux` guards that re-establish what the linking trace knew
most of another 47 %; the JIT's code was 66 % of the run.

Two rules made the chains longer than the recursion needs:

- `Recorder::push` linked *any* recursive call whose function had an entry trace
  (`active > 0`), so only the entry trace itself unrolled a level. A side trace that had just
  taken the base-case exit of the left child still pushed a frame for the right child and
  jumped to the entry trace, which left through the same base-case exit again.
- A recording closed at every anchor byte, also at the anchor of a stitch trace in
  straight-line code (the continuation armed after a call or a return). In merkletrees'
  `cal_hash` the `Return` tail of `get_hash`'s entry trace arms the `ADDVV` after the second
  `get_hash()`; later traces that inline both calls stopped there, boxed both ints into the
  frame and linked into a trace that loaded and tag-checked them.

## Decision

1. **A self call is inlined below the unroll depth in every kind of trace.** `push` links
   (`Link::Call`) only when the function already runs `UPREC_DEPTH` times in the recording
   (or the call is refused, or the callee has a loop); in generator bodies nothing changes
   (`call link in a generator body`).
2. **`MAX_RECURSION` = `UPREC_DEPTH` = 3** (LuaJIT: 2). A trace covers the two bottom levels
   of a tree recursion, seven nodes of a binary tree, without a frame.
3. **The anchor of a stitch trace outside loop headers closes no recording that falls into
   it** (`Recorder::continuation`): the instruction is recorded from its saved byte, like an
   armed anchor's. Loop anchors, an anchor reached by a backward jump and a recording's own
   start close as before.

No semantics change: the same instructions are recorded, in longer traces.

## Measurements

x86-64 (Xeon w9-3495X), `--jit=on --baseline=off`, instructions:u in millions; "before" has
the truth-test lowering and the retired-root link rules.

| program | before | 1 | 1+3 | 1+3, depth 3 | depth 4 |
|---|---|---|---|---|---|
| PLB merkletrees 15 | 2774 | 2606 | 2406 | 2201 | 2046 |
| PLB binarytrees 15 | 1148 | 1003 | 1003 | 834 | 693 |
| `bench/fib.py` | 3108 | 2481 | 2381 | 1964 | 1576 |
| `bench/binary_trees.py` | 2001 | 1756 | 1721 | 1568 | 1458 |

The other 18 `bench/` kernels move by at most 1 % at depth 3 (dict_churn −9.8 %). Machine code
for merkletrees: 54 KB at depth 2, 113 KB at 3, 200 KB at 4. Depth 4 is not chosen: the code
doubles again for a gain that the best-of-seven cycle counts on the (loaded) box did not show
(merkletrees 623 M cycles at 3, 616 M at 4; fib 388 M at 3, 433 M at 4).

## Consequences

- Recursive code compiles more and larger traces (merkletrees: 40 traces, 54 KB → 47
  traces, 113 KB); `--jit-maxmcode` and the trace limits bound it as before.
- Stitch traces whose anchors are now recorded through stay installed and are still entered
  from the interpreter and from links; their code is duplicated in the longer traces.
- What remains per linked call (a frame written by the tail, the callee's entry guards) is
  unchanged; passing proven types across a link needs a link ABI between traces and is not
  part of this decision.

## Amendment (2026-11-30): the unroll depth is 5

`MAX_RECURSION` = `UPREC_DEPTH` = 5. Measured on Apple M4 (arm64), release build, best of
seven cycle counts (`time -l`) in two rounds, depth 3 against 5 (an environment-tunable build
used only for the measurement):

| program | depth 3 cycles | depth 5 cycles | instructions 3 → 5 |
|---|---|---|---|
| PLB binarytrees 15, Python | 116–118 M | 100–103 M (−13 %) | 634 → 400 M |
| PLB binarytrees 15, JavaScript | 174–175 M | 161–163 M (−7 %) | 840 → 565 M |
| PLB merkletrees 15, Python | 215–217 M | 212–215 M (≤ 2 %) | 1083 → 860 M |
| PLB merkletrees 15, JavaScript | 203–205 M | 202–203 M (≤ 2 %) | 1030 → 759 M |
| `fib(30)`, Python / JavaScript | 41–42 / 60–66 M | 39–41 / 59–60 M | 166 → 141 / 236 → 205 M |

Depth 4 lies between; depths 6 and 7 are worse than 3 on merkletrees (230 and 260 M cycles:
compilation and code size). Machine code at depth 5: merkletrees 95 KB in 64 traces (26 KB in
49 at depth 3), binarytrees 33 KB in 49 (14 KB in 32). x86-64 was not re-measured for this
amendment; the table above is arm64 only. The per-node cost that remains in merkletrees is the
linked calls and return-link stitches themselves, which ADR 0226 addresses.

