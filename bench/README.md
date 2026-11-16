# Benchmarks

Each `bench/<name>.py` is a kernel (PLAN.md §3.3); the same kernels also live in T7.

## Kernel format

- Self-contained, takes no arguments, imports nothing except `math` when needed.
- The work is inside a `main()` called at the bottom of the file.
- Prints one to three short lines derived from the result (a checksum or final value), so
  correctness can be compared. `bench.py` rejects a kernel that prints anything else.
- Deterministic: no clock, no unseeded randomness, no `id`/`hash` of strings, no printing of sets.
- Sized to run 0.4–1.0 s under CPython 3.14.6 on the development machine; `bench.py` prints a note
  for a kernel outside that range.
- Ordinary, idiomatic Python of the kind the kernel is meant to stress.

## Measuring

```sh
cargo x bench                     # every kernel; oracle, x2 --driver=match, x2 --driver=threaded
cargo x bench fib nbody --runs=10
cargo x bench --impls=oracle,x2 --require-faster=fib,nqueens --require-under=count_loop=0.22
```

`cargo x bench` builds release `x2` and runs `corpus/tools/bench.py` under the oracle. For each
kernel it:

1. Runs the oracle once and checks the output has one to three lines; runs every `x2`
   configuration once and requires exactly the oracle's stdout and exit status 0. A kernel whose
   output differs is reported and not timed.
2. Runs each implementation `--runs` times (default 5), interleaving implementations so drift hits
   all of them alike, and keeps the **best wall time** and the **largest peak RSS** (the child's
   `ru_maxrss` from `wait4`, normalized to bytes).
3. Prints a table with seconds, RSS and the speedup over the oracle, plus the geometric-mean
   speedup per `x2` configuration.

Implementations (`--impls`, comma separated): `oracle` (pinned CPython), `x2` (default driver),
`match` and `threaded` (`x2 --driver=…`). Program environment and working directory are the same
as for corpus tests (repository root, no inherited `PYTHON*` variables, `PYTHONHASHSEED=0`).

## Micro snippets and the live table

`bench/micro/<name>.py` are short probes of one feature each (calls, attribute access, generators,
f-strings, …). Like kernels they are deterministic and print one line, but they take 40–170 ms under
CPython, live outside T7, and never feed gates or `bench/history.jsonl`. `N` at the top of each
sets the size.

```sh
cargo x micro                          # every snippet: oracle, x2 --driver=match, x2 --driver=threaded
cargo x micro call attr_rw --runs=15   # chosen snippets
cargo x micro fib nbody                # names not found in bench/micro/ fall back to bench/ kernels
cargo x micro --metric=wall            # wall time instead of CPU time
```

`cargo x micro` builds release `x2` and runs `corpus/tools/micro.py`. On a terminal it draws one table
that fills in while it runs: a spinner on the cell being measured, a progress bar per row, and per x2
configuration the multiplier `×` (CPython time ÷ x2 time, above 1 when x2 is faster) with a bar on
a log scale, plus their geometric mean. Piped, it prints each row when it finishes.

How it measures:

1. An empty program runs first; its best time per implementation is that implementation's start-up,
   subtracted from every other result before multipliers are computed (start-up is a large share of
   a 50 ms snippet).
2. Each program runs once per implementation, and x2 must print exactly the oracle's stdout with
   exit status 0; a cell that differs shows `✗` and the details print after the table.
3. Each implementation runs `--runs` times (default 7), interleaved, and keeps its best.

The default metric is the child's CPU time (user + system from `wait4`). Other work on the machine
inflates wall time far more than CPU time, so multipliers stay comparable on a busy machine; the
status line warns when the load average exceeds half the CPUs. Status reports still cite
`cargo x bench` lines from the history file.

## History

Every measurement is appended to `bench/history.jsonl` as one JSON line (`--no-record` skips it):

```json
{"date":"2026-11-16T12:41:56+00:00","run":"20261116T124156Z-749cb4","commit":"0123abcd4567","tag":"gate5","impl":"x2","version":null,"flags":["--driver=threaded"],"kernel":"fib","seconds":0.210331,"rss_bytes":9437184,"runs":5}
```

`impl` is `cpython` (with `version`) or `x2` (with its `flags`). `rss_bytes` is the process's
peak resident set size (`ru_maxrss`). `gc` is `null` unless the run used `--gc-stats` (below). `run` groups the lines of one
invocation; `commit` is the git commit when the tree is a checkout; `tag` is the `--tag` label.
Every performance claim in a status report cites a line from this file.

## Thresholds

Gates assert performance with these options. Each applies to every `x2` configuration measured
and compares against the oracle measured in the same invocation, so `oracle` must be in `--impls`:

| Option | Fails when |
|---|---|
| `--require-faster=K1,K2` or `=all` | an `x2` best time is slower than the oracle's on a named kernel |
| `--require-under=KERNEL=SECONDS` (repeatable) | an `x2` best time on `KERNEL` exceeds `SECONDS` |
| `--require-geomean=X` | the geometric-mean speedup over the oracle is below `X`, or a kernel failed |
| `--baseline-tag=TAG` | no run tagged `TAG` exists in the history; otherwise prints the geometric-mean speedup over the latest such run |
| `--require-hit-rate=KIND=RATE` (repeatable; `0.9` or `90%`) | the suite-wide hit rate `hits / (hits + misses)` of site kind `KIND` (`attr`, `global`, `call`, `item`, `iter`) is below `RATE`, or the kind recorded no lookups |

`--no-quicken`, `--deopt-stress`, `--deopt-seed=N`, `--gc-stress` and `--gc-verify` are passed to
every `x2` configuration and recorded in its history `flags`. `--check-only` stops after the output
comparison (no timing, no history); Gate 7 runs `binary_trees float_ops raytrace deltablue
--impls=oracle,match,threaded --gc-verify --check-only`, kernels whose old generation is large
enough for real incremental marking slices. `--cache-stats` (implied by `--require-hit-rate`) adds, after the
timed runs, one untimed run per kernel and `x2` configuration with `x2 --cache-stats`, sums the
`cache-stats` lines it prints to stderr (format in `corpus/README.md`) over the suite and prints the
totals; the counting dispatch table that mode uses never affects the recorded times.

`--gc-stats` adds one untimed run per kernel and `x2` configuration with `x2 --gc-stats`, which
prints one line to stderr at exit:
`gc-stats minor=N major=N slices=N promoted=N peak_committed_bytes=N max_pause_us=N
total_pause_us=N pause_histogram=N,N,…` (bucket `i` counts pauses of `2**i` to `2**(i+1)` µs; the
first also counts shorter pauses, the last longer ones). The record is printed with a compact
histogram and stored as `gc` in that kernel's history line for the configuration. A missing or
malformed line fails the run. Gate 7 runs `--impls=oracle,x2 --tag=gate7 --gc-stats`.

Gate 5 runs `--impls=oracle,x2 --tag=gate5 --require-under=count_loop=0.22` (`count_loop.py`
runs 44,000,000 iterations, so 0.22 s is 5 ns/iteration) and
`--require-faster=fib,fannkuch,spectral_norm,nqueens`. Gate 6 requires `--require-faster=all`,
`--require-hit-rate` 0.9 for `attr`, `global` and `call`, and reports the speedup over
`--baseline-tag=gate5`; Gate 8 adds `--require-geomean=2.0`. If
`count_loop.py` changes its iteration count, update the threshold in `xtask/src/gate.rs`.
