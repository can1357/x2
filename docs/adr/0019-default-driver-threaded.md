# 0019 — The threaded driver is the default

## Context

PLAN.md §2.5 builds two drivers from the same handler bodies:
- **threaded**: `extern "rust-preserve-none"` handlers that `become` the next one through a
  dispatch table;
- **match**: a `loop { match }`.

`--driver=match|threaded` selects one at start-up. The prototype loop could not tell them apart,
so PLAN leaves the choice to the Phase 5 gate, by benchmark ("Threaded driver assumed faster —
unmeasured — Gate 5 decides").

## Evidence

Round-2 release build, ratios oracle time / x2 time (higher is faster), from
`docs/phase5-report.md`:

| Kernel | Threaded | Match | Threaded / match |
|---|---|---|---|
| count_loop | 5.21 | 3.90 | 1.34 |
| attr_access | 2.61 | 2.16 | 1.21 |
| fib | 2.19 | 1.57 | 1.39 |
| binary_trees | 2.10 | 1.70 | 1.24 |
| richards | 1.87 | 1.48 | 1.26 |
| spectral_norm | 1.86 | 1.29 | 1.44 |
| method_calls | 1.74 | 1.32 | 1.32 |
| chaos | 1.63 | 1.46 | 1.12 |
| exceptions_hot | 1.52 | 1.35 | 1.13 |
| nqueens | 1.51 | 1.29 | 1.17 |
| raytrace | 1.50 | 1.25 | 1.20 |
| generators | 1.41 | 1.15 | 1.23 |
| fannkuch | 1.39 | 1.12 | 1.24 |
| list_comprehension | 1.32 | 1.10 | 1.20 |
| nbody | 1.32 | 1.11 | 1.19 |
| dict_churn | 1.27 | 1.07 | 1.19 |
| float_ops | 1.24 | 1.10 | 1.13 |
| str_concat | 1.16 | 0.98 | 1.18 |
| deltablue | 1.11 | 0.91 | 1.22 |
| json_encode | 0.93 | 0.80 | 1.16 |
| **geomean** | **1.61** | **1.32** | **1.22** |

Threaded is faster on every kernel, by 12–44%. Counting loop, measured directly over 44 M
iterations: threaded 2.7–3.6 ns/iteration, match 3.9–4.1, CPython 15–16.

In the assembly (`target/asm2/threaded-*.s`), the threaded fast handlers for moves, constants,
jumps, arithmetic, branches, range/list iteration, global loads and item reads are leaf code
without a stack frame. They keep `pc`, `base`, `kbase`, `dispatch`, `th` and the instruction in
the six preserve-none argument registers and end in one indirect branch.

The match loop does the same work inside one function. It pays for:
- the shared `match` jump table, a single indirect branch for all opcodes, which predicts worse;
- register pressure across 200 inlined bodies;
- spills around the out-of-line generic paths.

## Decision

`Driver::Threaded` is the default for `x2` and for `VmConfig::default()`. The match driver
stays as follows:
- **Reference and fallback.** It is built and tested in every mode (corpus in all modes on both
  drivers, `--driver=match`), and it is the driver for hosts or toolchains without
  `rust-preserve-none` or guaranteed tail calls.
- **Under its own speed gate.** It must stay within ~15–30% of threaded on call-heavy kernels and
  never regress below its previous round. A round that regresses it is fixed, as round 2 fixed
  round 1's.

`--step-reenter`, `--cache-stats` and `--deopt-stress` keep their dispatch-table forms in the
threaded driver and their `STEP`/`COUNT`/`DEOPT` instantiations in the match driver.

## Consequences

- Benchmarks and the Gate 6/8 figures are reported on the threaded driver. The match column is
  kept beside them in every report.
- Handler-shape rules (D4, D8) are checked on the threaded handlers' assembly: no frame on the
  fast path, no `csel` on the PC, ending in `br`.
- JIT (Phase 9): trace exits re-enter through the threaded table, which is the canonical entry
  (`dispatch::execute`).

## Alternatives rejected

- **Match as default.** It is slower on every kernel, and its speed depends on how LLVM lays out
  one very large function, which has already regressed once (round 1).
- **Choosing per platform at run time.** Both drivers already exist and are selectable. Nothing
  measured favours match on any target we build.
