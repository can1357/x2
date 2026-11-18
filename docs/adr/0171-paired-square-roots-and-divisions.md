# 0171 — A trace computes independent square roots and divisions two at a time

## Context

After ADR 0161 (loop nests in one trace), the identity guards and the store deferral, the loop
of `nbody/2.py` is one straight trace of 653 machine instructions a step: 280 float
operations, among them ten square roots and ten divisions, one of each per pair of bodies.
It runs at the speed of scalar C written the same way (190 cycles a step against 172 to 185),
and at that speed the divider is busy 144 of the 190 cycles: `sqrtsd` and `divsd` go through
it one at a time, and everything else waits for them.

A divider runs both lanes of `sqrtpd`/`divpd` in about the time of one scalar operation. C
emulations of the trace with the same guards measured, on the reference machine: scalar 172
cycles a step; the square roots and the divisions packed two lanes wide and nothing else
changed, 143; four lanes (AVX2), 157 (worse: the 256-bit divider operations have half the
throughput). Packing everything, as the Rust entry does, gives 127, but needs vector values
throughout the compiler.

The emulations also showed that *where* the packed operations stand matters more than the
packing itself. Two interactions packed and left in place between the code of their pairs
took 203 cycles, more than the scalar trace: a step is longer than the processor's scheduler
holds, so the next pair's divider operation enters it only when the instructions waiting for
the current pair's result have left. The operations have to stand together, early.

## Decision

1. **Three IR operations with scalar results**: `FSQRT2 a b` and `FDIV2 (CARG n1 n2) (CARG d1
   d2)` compute two results in one packed machine operation and yield the first; `FHI`, which
   must directly follow, yields the second from the register's high lane. There is no vector
   type: a snapshot, a spill slot, the allocator and every other pass see `flt` values only.
   The vector exists between two adjacent instructions in one register.
2. **A pairing pass** (`opt::pair`, after narrowing and before sinking, at every trace end)
   replaces two `FPMATH sqrt` or two `flt` `DIV` of one part of a trace (pre-roll or body) by a
   paired operation, when the second does not depend on the first and what it is computed
   from can be made available at the pair's place: its operand chain (pure float arithmetic
   without guards) moves up in front of the pair. Later pairs move up behind the first one
   when their chains can.
3. **Nothing else moves.** Guards, loads, stores, calls and snapshots keep their order; the
   buffer is renumbered (`IrBuf::reorder`). An exit restores exactly what it restored before.
   An operation may now run before the guard that used to come first (the root of a negative
   number, a division by zero): it yields NaN or an infinity that nothing reads, the guard
   fails as before, and the interpreter raises `ValueError` or `ZeroDivisionError`.
4. **Same bits.** IEEE-754 square root and division are correctly rounded in each lane, so the
   results are those of the scalar operations.
5. x86-64 uses `sqrtpd`, `divpd`, `unpcklpd`, `pshufd` (SSE2, no VEX); AArch64 the two-lane
   `fsqrt`/`fdiv` and lane moves. `X2_JIT_NOPAIR` turns the pass off.

## Consequences

- `nbody/2.py` on the reference x86-64 machine: the loop goes from 189 to 149 cycles a step
  (the divider is busy 62 of them instead of 142), all ten square roots and ten divisions of
  a step in five `sqrtpd` and five `divpd`; 500 000 steps take 43.9 ms instead of 49.6 ms end
  to end. Recording and compiling the trace costs 0.5 ms more.
- The trace has more instructions (a step: 653 to 729): the chains' values and the results
  live longer, and with 16 `xmm` registers more of them pass through spill slots. Cycles, not
  instructions, are what the change buys.
- On Apple silicon the same trace gains 5 % (112 cycles a step against 118): those cores do
  not queue scalar divisions the way the x86-64 ones do. The pass runs there too, for one
  behaviour on both backends.
- `nbody/1.py` does not gain: each pair's distance is computed from list items loaded inside
  the pair's code, and a load does not move. (Its lists would first have to be recognised as
  the same objects from pair to pair.)
- Code whose square roots or divisions sit in a loop that is not unrolled (one per iteration)
  is unchanged; so is `spectral-norm`.
- The pass is the second one, after the loop optimisation, that rewrites the buffer; unlike
  that one it reorders instructions, which `IrBuf::reorder` confines to one place.
- A first version extracted the high lane with `movhlps`, which merges into its destination:
  every pair then waited for whatever last wrote that register. `FHI` avoids that dependency:
  the measured version copied the register before `unpckhpd`; `pshufd dst, src, 0xee` now
  copies the same high double directly.

## Alternatives rejected

- **Vector types in the IR** (general SLP): the right tool for packing whole pair
  interactions, but it changes the allocator, the snapshots, the spill slots and both
  backends; the measured gain over packing the divider operations alone is 16 cycles of 143.
- **Four lanes**: slower than two on the reference machine, and it needs VEX throughout.
- **Pairing in place** (no gathering): slower than no pairing, as measured above.
