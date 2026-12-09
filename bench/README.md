# Benchmarks

Each `bench/<name>.py` is a kernel; the same kernels also live in T7.

## Kernel format

- Self-contained, takes no arguments, imports nothing except `math` when needed.
- The work is inside a `main()` called at the bottom of the file.
- Prints one to three short lines derived from the result (a checksum or final value), so
  correctness can be compared. `bench.py` rejects a kernel that prints anything else.
- Deterministic: no clock, no unseeded randomness, no `id`/`hash` of strings, no printing of sets.
- Sized to run 0.4–1.0 s under CPython 3.15.2 (sized on 3.14.6; times are within noise) on the development machine; `bench.py` prints a note
  for a kernel outside that range.
- Ordinary, idiomatic Python of the kind the kernel is meant to stress.

## Measuring

```sh
cargo x bench                     # every kernel; oracle, the interpreter with each driver
cargo x bench fib nbody --metric=cpu --runs=10
cargo x bench --impls=oracle,nojit --require-faster=fib,nqueens --require-under=count_loop=5G
```

`cargo x bench` builds release `x2` and runs `corpus/tools/bench.py` under the oracle. For each
kernel it:

1. Runs the oracle once and checks the output has one to three lines; runs every `x2`
   configuration once and requires exactly the oracle's stdout and exit status 0. A kernel whose
   output differs is reported and not timed.
2. Runs each implementation `--runs` times, interleaving implementations so drift hits all of them
   alike, and keeps the **best value of `--metric`** and the **largest peak RSS** (the child's
   `ru_maxrss` from `wait4`, normalized to bytes). The first run of step 1 warms every cache, so
   no measured run pays for a cold code cache or, on macOS, for the page faults a cold run's
   instruction count includes.
3. Prints a table with the metric (and wall seconds beside it when the metric is not wall), RSS
   and the speedup over the oracle, plus the geometric-mean speedup per `x2` configuration.

`--metric` picks what a run costs:

- `instructions` (default): instructions retired by the process, counted by
  `corpus/tools/counters.py` (macOS: the whole task, user and kernel, from `proc_pid_rusage`;
  Linux: user mode only, `instructions:u` from `perf_event_open`, which on Linux also counts GNU
  `time`'s own few instructions, a constant; unlike `micro`, bench.py does not add kernel mode on
  Linux, so counts stay comparable with the gate baselines and thresholds recorded in
  `bench/history.jsonl`). One run reproduces within a fraction of a percent
  whatever else the machine is doing, so `--runs` defaults to 1. When counters do not work
  (another OS, `perf_event_paranoid`, no PMU in a VM) bench.py stops and says so; pass
  `--metric=cpu`.
- `cpu`: user + system time of the process; `wall`: elapsed time. Both default to 5 runs, best
  kept.

Instruction counts measure work, not speed: they do not see cache misses, branch mispredictions or
dependency chains. A ratio of counts between x2 and CPython is therefore a proxy for their speed
ratio, good for tracking a change and less so for an absolute claim; time with `--metric=cpu`
for that, as the gates do (CPU time leaves out the scheduler's waits that move wall time on a busy
machine). Only `instructions` counts: `wall` and `cpu` runs start uncounted, as before, so their
times stay comparable with gate thresholds and earlier history.

Implementations (`--impls`, comma separated): `oracle` (pinned CPython), `x2` and `default` (x2's
defaults, no flags: the tracing JIT and the baseline tier on), `nojit` (`--jit=off --baseline=off`,
the interpreter alone), `match` and `threaded` (the interpreter alone with `--driver=…`), `baseline`
(`--jit=off --baseline=on`), `jit` (`--jit=on --baseline=off`) and `x2-no-hot` (below).

Programs run with the timing environment every timing tool (`bench`, `micro`, `plb`, `plb-place`,
`profile`) gives x2 and its competitors alike (`bench.timing_env`): the corpus tests' (no inherited
`PYTHON*` variables, `PYTHONHASHSEED=0`) without the shell's settings that change how a runtime
behaves or how fast it runs: `X2_*`, `NODE_*`, `BUN_*`, `JSC_*`, `LUA_INIT*`, `MALLOC_*`, `Malloc*`,
`DENO_V8_FLAGS`, `UV_THREADPOOL_SIZE`, `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `JDK_JAVA_OPTIONS`,
`GODEBUG`, `GOGC`, `GOMAXPROCS`, `GOMEMLIMIT`, `LD_PRELOAD` and `DYLD_INSERT_LIBRARIES`. An exported
`PYTHONUNBUFFERED=1`, for one, makes every write a system call and doubles fasta's time. PATH, HOME,
locale and toolchain locations stay; what a tool sets on purpose (`X2_MP_START_METHOD=fork` for
PLB's pool programs, `BUN_JSC_useJIT=0`) is added on top. Kernels run from the repository root.

## Micro snippets and the live table

`bench/micro/<name>.py` are short probes of one feature each (calls, attribute access, generators,
f-strings, …). Like kernels they are deterministic and print one line, but they take 40–170 ms under
CPython, live outside T7, and never feed gates or `bench/history.jsonl`. `N` at the top of each
sets the size. `bench/micro/<name>.js` ports the probes that have a direct JavaScript analog (Map
for dict, BigInt for int, an options object for keyword arguments, …) with the same `N`; Python
library probes (`bisect`, `io`, `http`, `multiprocessing`, `fork`, slice stores, comprehensions)
have none.

```sh
cargo x micro                          # every default snippet: oracle, x2 --driver=match, x2 --driver=threaded
cargo x micro call attr_rw --runs=15   # chosen snippets
cargo x micro fib nbody                # names not found in bench/micro/ fall back to bench/ kernels
cargo x micro --metric=cpu            # CPU time (best of 7) instead of instructions retired
cargo x micro --metric=cpu --fast     # CPU time, one timed run after the check instead of 7
cargo x micro --fast                   # count the check run itself: cold, half the work
cargo x micro --lang=js                # the JavaScript snippets, against node
cargo x micro call closure --lang=py,js  # both languages, grouped: call.py, closure.py, call.js, closure.js
cargo x micro call.js prog.ts          # a name with a suffix or a path picks its own language
cargo x micro --plb --runs=1  # upstream Python suite
cargo x micro --plb --lang=js nbody    # upstream JavaScript suite (or problem), against node
cargo x micro call closure --lang=js --js=bun  # JavaScript against bun instead of node
cargo x micro --plb nbody/2 json-serde      # selected upstream variant and problem
cargo x micro --ben                    # ben-chmarks.com data structures at the published sizes (hours)
cargo x micro --ben --scale=0.1 btree  # one structure's ten cases at a tenth of its entries
cargo x micro --ben btree/get_hit      # one case
```

`--lang` (comma list of `py`, `js`, `ts`; default `py`) picks the languages. Python is checked and
timed against the pinned CPython, JavaScript and TypeScript against `node` from `PATH`, which runs
each program as `node FILE` would: a CommonJS module (`require`, `process.argv`), TypeScript with
its types stripped. `--js=bun` uses `bun` from `PATH` instead: the same CommonJS wrapper,
TypeScript through Bun's transpiler, and `BUN_JSC_useJIT=0` (JavaScriptCore's interpreter alone)
where node gets `--jitless`. x2 runs every language as `x2 FILE` does. With several languages
each one gets its own `frontend` and `geomean` rows, since their references differ.

`fork_exit` (the cost of `fork(2)`) and `big_list_slice_store` (page faults on fresh buffers) are
OS- and memory-bound, so the default run skips them (`NOT_DEFAULT` in `corpus/tools/micro.py`);
name them to run them.

**Library rows.** `bench/micro/stdlib_<family>.py` hold the 136 library kernels of
docs/roadmap/stdlib-in-rust.md, grouped by family (`io`, `os`, `serialize`, `re`, `binary`,
`collections`, `functools`, `text`, `datetime`, `numbers`, `types`, `runtime`, `threading`,
`net`): one loop per library operation, each run once at the size in the file's `KERNELS`
(about 8 ms under CPython 3.13, at most about 20 ms under x2 when the plan measured them), and
one printed checksum of a value each kernel returns. `stdlib_<family>.js` are the JavaScript
table's operations (console and `fs` in `io`, `JSON` in `serialize`, `path` in `os`, `Buffer`,
`TextEncoder` and `crypto` in `binary`, `URL` in `net`, `util` in `text`, and `events`, which
has no Python twin), sized at about 8 ms under bun; `stdlib_io.js` prints its console lines.
The roadmap's units quote these rows.

**Cold import rows.** `bench/micro/import_<set>.py` import the roadmap's import sets
(`http_server`, `asyncio`, `multiprocessing_pool`, `re`, `json_codecs_hashlib`, `logging`,
`unittest`, `scripting`) and print one line. A Python file named `import_*` is a cold-start row
(`micro_worker.Program.cold_start`): no worker, each check and sample is the program as a
process of its own, so nothing is imported before it, and the row's cost is the process's
beyond the implementation's bare start (`-S -c pass`): `site` and the imports, which is what
`-X importtime` sums. Time them with `cargo x micro import_re import_asyncio --metric=cpu`
(`--fast` for one run).

```sh
cargo x micro stdlib_io stdlib_re --metric=cpu                       # library rows against CPython
cargo x micro stdlib_net stdlib_binary --lang=js --js=bun --metric=wall
cargo x micro import_http_server import_asyncio --metric=cpu --runs=9
```

`cargo x micro` builds release `x2` and runs `corpus/tools/micro.py`. On a terminal it draws one table
that fills in while it runs: a spinner on the cell being measured, a progress bar per row, and per x2
configuration the multiplier `×` (CPython eval cost ÷ x2 eval cost, above 1 when x2 is faster)
with a bar on a log scale. The bars shrink to fit narrower terminals. On short terminals the live
view follows the active program; the complete table stays in scrollback when the run ends. Piped
output prints each program once as it finishes, without animation.

`--plb` runs the Python (and with `--lang=js`, node's JavaScript) programs from
[Programming Language Benchmarks](https://programming-language-benchmarks.vercel.app/python)
at a pinned revision, using the first timing input for each problem. A problem name selects all
its variants; `problem/variant` selects one. PLB's TypeScript programs target deno, so `--plb`
has no `ts`. Sources and fixtures are prepared on demand under
`target/corpus-cache/plb/` and reused offline. Multiprocessing programs use `fork` as in the
published Linux run. PLB defaults to CPU time, the worker's and that of the child processes it
has reaped, since a worker's instruction counter does not see children; `--plb` refuses
`--metric=instructions` for the programs that fork.

`--ben` runs the Python column of the
[Gemini 4 Neon language bench](https://ben-chmarks.com/gemini-neon): nine data structures
gemini-4-neon wrote, called by the site's own drivers (`corpus/tools/micro_ben.py` pins both by
SHA-256 and caches them under `target/corpus-cache/ben/`). Each of the 90 rows is one test case,
`structure/case`; a structure name selects its ten cases. Entry counts are the published ones
(400,000 to 4,000,000: tens of seconds per CPython sample, setup included) times `--scale`.
A driver times only its loop of operations, with `time.perf_counter_ns` after a `gc.collect()`,
and prints that duration beside checksums of the results: those rows show the timed region
instead of the execution time, and the checksums are checked against CPython's. The worker
stands in for the drivers' clock: counting instructions (the default), each call of
`perf_counter_ns` is a boundary at which the parent reads the counter, and the row counts the
timed repetition's region; under `--metric=cpu` the clock reads CPU time, so the drivers report
it; under `--metric=wall` they report their own elapsed time. Like the site,
each check and sample runs in a fresh process: a discarded warm-up repetition, then the timed
one, each on a freshly built structure, so no case inherits another's JIT state. Timing, `--runs`
defaults to the site's 2 timed repetitions; the site keeps their median, `micro` the best. Its
JavaScript drivers are ES modules, which the CommonJS node worker cannot run, so `--ben` has no
`js`.

How it measures:

1. Each persistent worker receives the same source bytes for each program. Its first run
   is a check, not a sample. Every check and timed run must succeed and match the checking
   CPython (or node) worker's stdout byte for byte.
   If a worker fails, the row keeps the failure and the next program gets a replacement worker.
2. Workers take turns for `--runs` rounds (see below for the defaults). Each sample measures
   `compile(source, …, "exec")` and `exec(code, …)` separately (JavaScript: x2's `TsFileLoader`
   compiling the file, node's `vm.compileFunction`; node's run lasts until its event loop
   drains). **Frontend** measures parsing and bytecode compilation. x2 also decodes the source
   bytes inside that interval; Node decodes before timing. Both can defer compilation of
   eligible inner JavaScript functions until first call. **Eval** runs the compiled code in
   a fresh `__main__` namespace. The interpreter and imported modules stay warm across programs.
   PLB's HTTP server and `--ben` are isolated: every check and sample starts a fresh process
   for each implementation, including Node/Bun in both JIT modes. This excludes prior imports and JIT
   warmup equally and stops any leftover server threads. Startup is outside both phases;
   this row measures cold HTTP execution, not warmed server throughput.
3. Each program row shows its least **eval** cost. The single **frontend** row sums each program's
   least parse+compile cost per runtime. It updates as programs finish; `×` on that row compares
   the CPython total to the x2 total over the same programs. `N failed` instead of a total means
   N finished rows failed or were skipped in that column, not that compilation itself failed.
   The geometric mean gives each benchmark equal weight when combining its
   eval speedup: a 2× speedup and a 0.5× slowdown cancel. It excludes failed or zero-cost evals
   and the frontend row. Neither phase includes startup, source transfer or collecting results.

Both phases use the same metric throughout a table. Everything but `--plb` defaults to
**instructions retired** by the worker process (`corpus/tools/counters.py`): every thread's,
user and kernel mode, on macOS and on Linux when the kernel allows counting kernel mode
(`perf_event_paranoid` ≤ 1, root or `CAP_PERFMON`), else user mode only; the table's title says
`user+kernel` or `user mode only`. Kernel mode carries the runtime's mmap, munmap, mprotect and
page-fault work (list_ops under turbo on the x86-64 box: 138M user-mode instructions, 205M with
kernel mode). The worker signals the start and end of
compilation over its control socket and blocks until the parent has read its counter; execution
ends when it reports done. One counted run reproduces to a fraction of a percent on x2's columns (node's
JIT, tiering up on other threads, drifts a little more), so `--runs` defaults to 1, and `--fast`
counts the check run itself, cold. Each phase carries a fixed overhead, about 50k instructions on
macOS and 30k–60k on Linux (15k–45k user mode only) for an empty program: noise against an eval,
a visible share of a small snippet's frontend. Child processes are not counted. Where `micro` refuses to count (no counter
access, e.g. `perf_event_paranoid` on Linux) it says so; pass `--metric=cpu`.

Comparing implementations by instructions is a proxy: it ignores how fast each instruction runs
(cache misses, branch mispredictions, dependency chains), and CPython, node and x2 spend theirs
differently. Use `--metric=cpu` (user + system time of the worker and of the child processes it
has reaped; the default for PLB) or `--metric=wall` (elapsed time) to time instead: both keep the
best of `--runs` (default 7; one
timed run after the check with `--fast`). Clock readings have finite resolution; very short
snippets can need a larger loop to give a useful eval ratio. Status reports still cite `cargo x
bench` lines from the history file.

## Standing on Programming Language Benchmarks

```sh
cargo x plb                       # every pinned problem, x2 with its defaults (as PLB runs it)
cargo x plb nbody lru --runs=3    # chosen problems
tools/remote.py cargo x plb       # on the x86-64 box, like PLB's Linux x86-64 runner
```

`cargo x plb` (`corpus/tools/plb_standing.py`) estimates the time PLB would publish for x2 and
compares it with the fastest V8 runtime (node or deno) and with LuaJIT. It reads the published
problem pages at the inputs `--plb` pins and measures x2's speedup over CPython twice: the `micro`
table above (warm eval wall time against the oracle, always `--metric=wall`, since the estimates
scale published wall-clock times), and end to end, the best wall time of `--runs`
fresh processes against a local CPython of PLB's minor version (`uv python install 3.13` when it is
missing). Like PLB, the end-to-end time counts startup, imports, child processes and teardown.
Each estimate is PLB's CPython time for the same program ÷ that speedup, best variant per problem;
the verdict's `×` is the rival's published time ÷ the end-to-end estimate. The harness
forks their workers. End to end, those programs need `fork` (fasta/5-m and knucleotide fail under
3.15's forkserver default, in CPython 3.15 too): CPython 3.13 forks by default on Linux, x2 runs
with `X2_MP_START_METHOD=fork` as its PLB entry would (ADR 0169), and on macOS, whose default
`spawn` breaks them, both are told to fork. Nothing is recorded.

`cargo x plb-place` (`corpus/tools/plb_place.py`) ranks x2 against every published entry, not just
V8 and LuaJIT, without scaling across machines:

```sh
cargo x plb-place                         # both languages, every pinned problem
cargo x plb-place --lang=py nsieve fasta  # chosen problems
cargo x plb-place --fresh                 # re-run the neighbours too
```

For each problem it runs x2's pinned programs as PLB does (fresh process, x2's defaults, best wall
time of `--runs` after a run whose output is kept as the reference), then binary-searches PLB's
published rows, sorted by time, by building and running the middle entry this machine has a
toolchain for (Go, Rust, C and C++ through clang, Zig, Java, Swift, Lua, LuaJIT, bun, deno,
node, and CPython of PLB's minor version), with the same timing and an output check. Entries that
fail to build, run or match drop out. The bracket is the published-rank window those runs prove;
`~rank` interpolates inside it with the bracketing entries' published ÷ local time, and `need ×` is
that estimate ÷ the published #10. Sources, builds and the neighbours' times live in
`target/plb-place/` (`--fresh` forgets the times); x2 is always measured again. Toolchains missing
here (Nim, Crystal, Dart, D, .NET, PyPy, …) widen brackets, and multi-threaded entries see this
machine's cores, not the runner's. x2 and every neighbour run with the timing environment
(see [Measuring](#measuring)).

## Cost per JavaScript operation

```sh
cargo x ops --js=bun                                  # every op, every tier, against bun
cargo x ops map set --tiers=baseline --js=bun         # ops named map.* and set.*, baseline tier only
cargo x ops arr --js=none --x2=../before/target/release/x2 --x2=target/release/x2   # two builds
tools/remote.py cargo x ops throw --js=bun            # x86-64 counts, through perf
cargo x ops JSON --metric=cpu --js=bun                # CPU nanoseconds instead of instructions
```

`cargo x ops` (`corpus/tools/ops.py`) prices one operation at a time: `t += m.get(1)`,
`a.push(i); a.pop()`, `o[key] = v`, `throw new Error("x")` and about forty more (`OPS`). Each op
runs as a `for` loop inside a function, once for 200,000 and once for 1,200,000 iterations, each in
a fresh process; the difference in instructions retired divided by the difference in
iterations is the cost of one iteration, the loop's own increment and compare included (the
`loop` row). Start-up, compilation and warm-up cancel. Counts come from `corpus/tools/counters.py`:
`proc_pid_rusage` on macOS (the whole task, kernel instructions included) and a user-mode
`perf_event_open` counter (`instructions:u`) on Linux. They do not depend on machine load, so two builds compare
reliably on a busy machine; each cell is the lower of two measurements, since JIT and collector
timing still move a count by a few instructions. A negative or near-zero count means the work left
the loop (the JIT hoisted or folded it).

Instructions do not show how fast they run: cache misses, long dependency chains and divisions
cost time, not instructions. `--metric=cpu` measures the process's user plus system CPU time
instead, from the same counted run's `wait4` usage (microsecond resolution), in nanoseconds per
iteration. A first pair at the
default sizes estimates each implementation's cost; the larger loop then grows until the
difference costs about `--seconds` (default 0.3) of CPU in the tier's fastest implementation and at
most four times that in its slowest, and each cell is the median of `--repeat` (default 5) pairs.
A full table takes about 20 minutes. On a loaded machine the instruction count of an op spreads
by 0.4–10% between measurements and its CPU time by 3–12% (more for ops of a nanosecond or two),
and CPU time also moves with clock speed and with whatever shares the core: compare builds within
one run, and prefer instructions for small differences between builds.

Rows are op × tier (`--tiers`, default `interp,baseline,jit,default`: x2 with
`--jit=off --baseline=off`, `--jit=off --baseline=on`, `--jit=on --baseline=off`, and no flags).
Columns are the `--x2` builds (repeatable; default `target/release/x2`), named by their checkout,
then the reference `--js` (`node`, the default, `bun`, or `none`). The reference runs each tier in
its closest mode: `interp` with its JIT off (`BUN_JSC_useJIT=0`, `node --jitless`), `baseline` with
only its baseline compiler (`BUN_JSC_useDFGJIT=0`: JavaScriptCore's LLInt and Baseline JIT;
`node --no-opt --no-maglev`: Ignition and Sparkplug), `jit` and `default` unrestricted. Every run's
output must match the reference's (the first build's with `--js=none`): a cell reads `WRONG` when
it does not and `FAILED` when the program fails.

To see where one op's instructions go, run its loop under `cargo x profile --what=steps` (below):
the lap it reports is one or a few iterations, instruction by instruction.

Where x2 stood on 2026-11-25 (x86-64 box, bun 1.4.4, instructions per iteration, x2 / bun in
the matching mode; `cargo x ops --js=bun`). Between implementations an instruction count is a
proxy for cost: one runtime's instructions need not run as fast as another's.

| op | interp | baseline | jit | default |
|---|---|---|---|---|
| `loop` | 83 / 59 | 24 / 15 | 3 / 14 | 3 / 14 |
| `call` | 264 / 259 | 107 / 81 | 6 / 16 | 6 / 15 |
| `int arith` | 313 / 175 | 75 / 56 | 22 / 27 | 22 / 27 |
| `obj.prop` | 160 / 147 | 51 / 43 | 5 / 21 | 6 / 22 |
| `new class` | 553 / 600 | 242 / 194 | 5 / 29 | 5 / 26 |
| `arr.push+pop` | 592 / 588 | 202 / 327 | 12 / 50 | 12 / 50 |
| `arr.includes` | 547 / 469 | 314 / 319 | 73 / 57 | 74 / 59 |
| `map.get` | 358 / 349 | 184 / 185 | 5 / 32 | 6 / 30 |
| `map.delete+set` | 743 / 790 | 455 / 664 | 263 / 489 | 263 / 491 |
| `str.charCodeAt` | 356 / 331 | 116 / 107 | 24 / 30 | 24 / 30 |
| `str +` (`"ab" + i`) | 661 / 1248 | 353 / 708 | 266 / 428 | 266 / 430 |
| `str concat` | 849 / 887 | 357 / 279 | 241 / 88 | 241 / 86 |
| `obj[key]=` | 340 / 540 | 106 / 114 | 44 / 62 | 51 / 63 |
| `absent in obj` | 425 / 464 | 142 / 107 | 40 / 58 | 38 / 59 |
| `Math.floor` | 447 / 360 | 183 / 152 | 17 / 25 | 18 / 27 |
| `bigint +` | 449 / 530 | 241 / 300 | 12 / 146 | 11 / 146 |
| `JSON.stringify` | 1539 / 1679 | 1212 / 1225 | 1259 / 1138 | 1260 / 1140 |
| `JSON.parse` | 2144 / 2164 | 1842 / 1931 | 1889 / 1855 | 1889 / 1855 |
| `gen for-of` | 405 / 1959 | 405 / 779 | 20 / 160 | 20 / 160 |
| `throw Error` | 3532 / 3613 | 3262 / 2934 | 2694 / 2684 | 2699 / 2677 |
| `throw subclass` | 6053 / 4612 | 5317 / 3405 | 4011 / 3057 | 4019 / 3056 |

x2's baseline tier still trails JavaScriptCore's on most single operations: each instruction
reloads its operands from the frame, and returns go through a shared stub. The JIT tier's
remaining gaps are data-dependent branches (`arr.includes` on small arrays, where every mismatch
leaves the trace for a side trace), string concatenation (JavaScriptCore builds ropes) and errors
(six allocations per `Error`).

## CPU and heap profiles

```sh
x2 --cpu-prof --cpu-prof-md bench/str_concat.py
x2 --heap-prof app.ts
x2 --heap-prof-md -e 'globalThis.cache = new Map()'
```

These flags work with Python and JavaScript/TypeScript VM programs. Put them before the
script or `-c`/`-e` code; for Bun commands, `BUN_OPTIONS` also accepts them. Reports go in
the working directory at exit. `x2 test --isolate` writes a separate profile for each
worker and the runner. Program stdout and exit status are unchanged, including
for `sys.exit()` and `process.exit()`. An immediate OS exit or a fatal signal bypasses
the exit hook.

- `--cpu-prof`: open `CPU.*.cpuprofile` in Chrome DevTools **Performance**. The profiler
  samples the main VM thread at safepoints: back edges and, while it runs, function entries,
  returns and yields, so a function without loops gets its own time, inlined into a trace or
  not. It does not unwind native calls or sample worker threads; use `samply` with
  `--jit-perf` for native stacks.
- `--cpu-prof-md`: read `CPU.*.md` for hot functions and their source locations. With both
  CPU flags, JSON and Markdown describe the same samples.
- `--heap-prof`: `Heap.*.heapprofile` is a V8-format snapshot of the live managed heap, not
  an allocation timeline or process RSS. Open it in DevTools **Memory** (rename it to
  `.heapsnapshot` if the file picker filters by extension).
  Node sizes include managed backing allocations as separate nodes, not off-heap buffers.
  References come from the collector and need not have a property name.
- `--heap-prof-md`: `Heap.*.md` lists live objects, sizes and references as Markdown.
  As in [Bun](https://bun.com/docs/project/benchmarking#heap-profiling), selecting both
  heap flags writes only Markdown.

## Seeing what the JIT made

To measure the instruction codecs separately from trace compilation, run
`cargo bench -p isa --bench isa`. Both architectures run on either host. Encoding writes to
caller-owned buffers; decoding the clang goldens is timed with and without formatting.

```sh
x2 --jit=on --jit-dump=asm,bc bench/str_concat.py > listing.txt   # V8 --print-code style
samply record target/release/x2 --jit=on --jit-perf bench/str_concat.py
```

`--jit-dump=asm` prints every trace and baseline function to stdout as it is installed: the
machine code disassembled, interleaved with the IR instruction each run of code came from, each
exit's resume pc with its bytecode and source line, and named branch targets (`; exit 12`,
`; -> loop`). `bc` adds each code object's bytecode, `ir` the recorder's IR; `trace` keeps the
event lines on stderr. `--jit-perf` makes samply attribute samples in JIT code: trace and
baseline frames are named by their title (category "JIT", or "Baseline"), the assembly view
shows per-instruction counts, the source view shows counts per line of the trace's IR listing
(this needs a samply built from git; 0.13.1 serves no lines for jitdump code), and the
timeline shows each recording and flush as a marker.

`cargo x profile` (`corpus/tools/profile.py`) does all of this in one go for programs chosen as
`cargo x micro` chooses them (names, paths, `--lang`, `--plb`):

```sh
cargo x profile call                          # bench/micro/call.py: the reference, then x2
cargo x profile method_call.js --lang=js --impls=oracle,jit,baseline
cargo x profile --plb nbody --what=samply     # samply only: no count, listing or --cpu-prof run
cargo x profile call --what=count             # instructions of one plain run, nothing else
cargo x profile loop.js --lang=js --impls=nojit --what=steps --warmup=2   # instructions per iteration, step by step
```

For each program and implementation of `--impls` (default `oracle,x2`) it records
`samply record --save-only --unstable-presymbolicate -- x2 <flags> --jit-perf FILE` into
`<program>.<impl>.json.gz` (plus its `.json.syms.json` symbol sidecar and `.out.txt`, the run's
output), then runs it once with no profiler flag and counts the instructions it retires
(`--what=count`, through `corpus/tools/counters.py`: the whole task with kernel instructions on
macOS, user mode on Linux), then runs the program again with `--jit-dump=asm,bc,ir,trace` into `.listing.txt`
(stdout) and `.trace.txt` (the `[jit]` events); the profile's trace numbers name the same traces
as that listing. One more run with `--cpu-prof --cpu-prof-md` (`--what=cpu`) leaves
`.cpuprofile` and `.cpu.md`; its sampler makes traces leave at their polls, so it runs alone.
`oracle` profiles the reference instead, CPython with `-X perf` or node with
`--perf-basic-prof`, so their Python or JavaScript functions show as frames (node's profile then
includes writing its map). Files go to
`target/profile/<time>/` (`--out DIR`). The report then lists, per run, the instruction count
(`count    1.24G instructions (one plain run)`), the CPU time split into
trace code, baseline code, helpers (native code below a JIT frame), GC (`gc` crate frames),
profiler hooks (the listings and files `--jit-perf` itself makes), the JIT compiler (recorder,
optimizer, assembler), frontend and interpreter, each with its estimated instructions (`≈`: its
share of the samples outside the profiler hooks, which the plain run does not run, times the
count); the hottest frames by self CPU time; the hottest
JIT frames and under each its hottest instructions: the IR instruction (bytecode instruction in
baseline code) its listing notes at the sampled address, read through the run's
`/tmp/jit-<pid>.dump` and `/tmp/x2-jit-<pid>/`, its source line and the native code it calls (a
sample below a JIT frame counts at the call instruction its return address follows); the native
code JIT code calls with its busiest call sites; the hottest functions of x2's binary by self
time with their hottest instructions (offset, disassembly, and source lines and inlined
functions when debug info is available); the program's hottest functions by `--cpu-prof` self
time, with the lines sampled in them; the event counts
(starts by kind, installs, aborts, fall backs and retirements by reason, flushes, the busiest
counted exits with the pc, bytecode instruction and source line each resumes at); and the
`samply load` command that opens the profile. Samples are weighted by thread CPU time, so idle
threads count nothing. samply samples by time only (it has no hardware-event sampling, and on
macOS it suspends the threads it samples), so a profile's totals move from run to run; the count
reproduces to a fraction of a percent, and builds compare by it from one profile run each.
Micro snippets run for milliseconds: raise `--rate` (default 4000 Hz; Linux caps it at
`/proc/sys/kernel/perf_event_max_sample_rate`) or `--iterations` for more samples, which refine
the split but not the count. Instructions compare implementations (`oracle` against x2) only as
a proxy for cost. On macOS samply records the
commands it launches without `samply setup` (which only matters for attaching with `--pid`).

`--what=steps` (opt-in) runs a separate process on arm64 macOS or x86-64 Linux (glibc).
After `--warmup` seconds (default 1), x2 single-steps its main thread for `--steps` instructions
(default 4000), writes `.steps.json` and exits without running the program's exit handlers.
Keep the program in its hot loop past warm-up. If the PC sequence repeats, the report counts
instructions and function entries for one machine-code lap; that lap need not match one source
iteration. `.steps.txt` lists the executed instructions and includes JIT listing notes or native
source locations when available. The native annotations use `nm` and `objdump` plus
`dsymutil`/`atos` on macOS or `addr2line` on Linux. Neither mode uses a debugger.

## On the x86-64 box

Run performance comparisons through `tools/remote.py`, for example
`tools/remote.py cargo x micro list_ops recursion --impls=oracle,nojit,jit --runs=15`.
Build and time the baseline, candidate and pinned CPython on that host; do not use a
local arm64 time as the baseline for an x86-64 speedup.

`tools/remote.py` mirrors the checkout's source to a remote host (Linux, x86-64), at the same
absolute path, and runs a command there in the directory matching the local one. Each call sends
only content the box has not seen, cargo stays incremental there, and a new ovnfs checkout starts
from a copy-on-write clone of the last synced tree, `target/` included. `--help` covers the rest.

```sh
tools/remote.py cargo x bench fib nbody --runs=10
tools/remote.py 'cargo build --release -p cli && python3 corpus/tools/run.py t1 --x2 target/release/x2 --no-record'
tools/remote.py --with target/hw.py python3 target/hw.py -n 3       # ignored files need --with
tools/remote.py --pull perf.data perf record -o perf.data target/release/x2 --jit=on bench/nbody.py
```

With `--jit-perf` the JIT describes its code to the profiler (docs/contracts/jit.md §10.5
"Profiler hooks"): on Linux, `perf record -k mono` then `perf inject -j -i perf.data -o jit.data`
names trace frames in `perf report`; `--jit-perf=map` writes `/tmp/perf-<pid>.map`, which
`perf report` reads without inject. Under VTune no flag is needed: it sets
`INTEL_JIT_PROFILER64` in what it launches, and x2 then reports its traces and baseline functions
to it (`--jit-perf=vtune`, module `x2-jit`, source view on the IR listings in `/tmp/x2-jit-<pid>/`),
workers of harnesses such as `micro.py` included:
`vtune -collect hotspots -knob sampling-mode=hw -r r1 -- python3 corpus/tools/micro.py`.

A run there that records into a synced file such as `bench/history.jsonl` changes only the box's
copy, and the next sync puts the local one back. Add `--pull bench/history.jsonl` to the same call to
keep the lines; it replaces the local file. The box has no `.git`, so those lines record no `commit`.

Generate ignored oracle outputs there rather than sending them: `tools/remote.py cargo x vectors`
before `cargo test -p objects --test vectors`. The oracle's results depend on the machine
(`docs/contracts/vectors.md`), and a `--with` path is written once, after which the box's copy is
its own.

## Profile-guided builds

```sh
cargo x pgo                     # target/<host>/pgo/x2
tools/remote.py cargo x pgo     # target/x86_64-unknown-linux-gnu/pgo/x2 on the box
python3 corpus/tools/micro.py --x2 target/x86_64-unknown-linux-gnu/pgo/x2
cargo x dist --pgo              # the installation, with that binary
```

`cargo x pgo` (`xtask/src/pgo.rs`) builds x2 optimised with a profile of its own runs:

1. an instrumented build (`-Cprofile-generate`, Cargo profile `pgo-gen`);
2. the training workload, `corpus/tools/pgo_train.py`: every `bench/micro/` snippet (Python and
   JavaScript) and the `bench/` kernels under the interpreter alone, the baseline tier, the
   tracing JIT and both, then the corpus program tests under the interpreter and under both
   tiers, so that code no benchmark reaches is not all laid out as cold;
3. `llvm-profdata merge` with rustc's LLVM major version: rustup's (`rustup component add
   llvm-tools`), else one named by `LLVM_PROFDATA` or found on `PATH` (Homebrew's `llvm@<N>`
   on macOS; Fedora 44's `llvm` is a version behind);
4. the optimised build (`-Cprofile-use`, Cargo profile `pgo`).

Both profiles are release with fat LTO in one codegen unit; the instrumented build must match the
optimised one, or the profile's per-function hashes do not match and LLVM drops their counts.
The run takes about 13 minutes on the box (two 6-minute builds, a minute of training). `cargo
build --release` never reads a profile, and the profile's file name carries its digest, so a new
profile rebuilds every crate. The binary keeps release's line tables: perf, samply and VTune
symbolise it, and `--jit-perf`, `--jit-dump=asm` and the crash handler work as on release.

`HELD_OUT` in `pgo_train.py` (`chaos`, `deltablue`, `nqueens`, `raytrace`, `richards`) stays out of
the training, so `bench.py` on those kernels shows what the profile gives programs it has not
seen. Against `cargo build --release` of the same commit on the box (CPU time, interleaved runs):

| | static | turbo |
|---|---|---|
| micro, CPU time geomean (`--metric=cpu --runs 3`, 3 rounds) | −12.3% | −15.5% |
| micro, instructions geomean | −3.8% | −9.6% |
| held-out kernels, CPU time geomean (`--runs 5`, 2 rounds) | −4.9% | −9.9% |
| micro worker frontend bound (`perf stat -M TopdownL1`) | 12.5% → 8.4% | 27.8% → 18.8% |

The profile alone, with release's 16 codegen units and no LTO, gave −8% and −12%; fat LTO in one
codegen unit without a profile −3% and −6%. BOLT over the profile-guided binary (`perf record -j
any,u`, `llvm-bolt -reorder-blocks=ext-tsp -reorder-functions=cdsort -split-functions`) gained
nothing measurable (±1%, the oracle's own drift) and is not a stage.

## History

Every measurement is appended to `bench/history.jsonl` as one JSON line (`--no-record` skips it):

```json
{"date":"2026-11-16T12:41:56+00:00","run":"20261116T124156Z-749cb4","commit":"0123abcd4567","tag":"gate5","impl":"x2","version":null,"flags":["--driver=threaded"],"kernel":"fib","metric":"instructions","instructions":2812374410,"seconds":0.210331,"cpu_seconds":0.208114,"rss_bytes":9437184,"runs":1,"gc":null}
```

`impl` is `cpython` (with `version`), `x2` (with its `flags`) or `x2-no-hot` (the counter-free
build, below). `metric` is the run's `--metric`; `instructions` is the fewest retired (`null` unless the metric
was `instructions`); `seconds` (best wall time) and `cpu_seconds` (least user + system time) are
recorded whatever the metric, so `seconds` keeps its meaning across all lines. Lines from before
`--metric` have only `seconds`. `rss_bytes` is the process's
peak resident set size (`ru_maxrss`). `gc` is `null` unless the run used `--gc-stats` (below). `run` groups the lines of one
invocation; `commit` is the git commit when the tree is a checkout; `tag` is the `--tag` label.
Every performance claim in a status report cites a line from this file.

## Thresholds

Gates assert performance with these options. Each applies to every `x2` configuration measured
and compares against the oracle measured in the same invocation, so `oracle` must be in `--impls`.
"Best", "speed" and "cost" below are by `--metric`. Gates that claim speed across different code
(x2 against the oracle, the JIT against the interpreter) pass `--metric=cpu`: their thresholds
are seconds and speedups calibrated against the oracle, and CPU time leaves out the scheduler's waits.
`cargo x gate 9`, which bounds what a change to the same interpreter costs, passes `--metric=instructions`:

| Option | Fails when |
|---|---|
| `--require-faster=K1,K2` or `=all` | an `x2` best cost exceeds the oracle's on a named kernel |
| `--require-under=KERNEL=LIMIT` (repeatable) | an `x2` best cost on `KERNEL` exceeds `LIMIT`: seconds, or under `instructions` a count (`5G`, `400M`, `750k`) |
| `--require-geomean=X` | the geometric-mean speedup over the oracle is below `X`, or a kernel failed |
| `--baseline-tag=TAG` | no run tagged `TAG` exists in the history, or the latest one did not record the metric (lines from before `--metric` have no `instructions`); otherwise prints the geometric-mean speedup over the latest such run |
| `--require-rss-at-most-oracle=K1,K2` or `=all` | an `x2` peak RSS (`ru_maxrss`, largest of the timed runs) exceeds the oracle's on a named kernel |
| `--require-variant-cost=X` (with `--variant=FLAG`) | an `x2` configuration's geometric-mean speed is below `1 - X` times that of its twin run with `FLAG` appended (no oracle needed) |
| `--require-geomean-within=IMPL:X` | an `x2` configuration's geometric-mean speed over the kernels both measured is below `1 - X` times that of implementation `IMPL` (no oracle needed) |
| `--require-hit-rate=KIND=RATE` (repeatable; `0.9` or `90%`) | the suite-wide hit rate `hits / (hits + misses)` of site kind `KIND` (`attr`, `global`, `call`, `item`, `iter`) is below `RATE`, or the kind recorded no lookups |

`--no-quicken`, `--deopt-stress`, `--deopt-seed=N`, `--gc-stress` and `--gc-verify` are passed to
every `x2` configuration and recorded in its history `flags`. `--check-only` stops after the output
comparison (no timing, no history); `cargo x gate 7` runs `binary_trees float_ops raytrace deltablue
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
malformed line fails the run. `cargo x gate 7` runs `--impls=oracle,nojit --metric=cpu --tag=gate7 --gc-stats`.

`cargo x gate 5` through `cargo x gate 9` measure the interpreter alone. `cargo x gate 5` runs `--impls=oracle,nojit --metric=cpu --tag=gate5 --require-under=count_loop=0.22` (`count_loop.py`
runs 44,000,000 iterations, so 0.22 s is 5 ns/iteration) and
`--require-faster=fib,fannkuch,spectral_norm,nqueens`. `cargo x gate 6` requires `--require-faster=all`,
`--require-hit-rate` 0.9 for `attr`, `global` and `call`, and reports the speedup over
`--baseline-tag=gate5`; gate 8 adds `--require-geomean=2.0` and `--require-rss-at-most-oracle=all`,
and runs `corpus/tools/instance_bytes.py` (peak-RSS bytes per live 4-attribute instance, x2 at
most the oracle's; its docstring defines the measurement). `cargo x gate 9` measures what the hot counters
cost (docs/contracts/jit.md §2) against a binary built without them:

```sh
RUSTFLAGS="--cfg x2_no_hot" CARGO_TARGET_DIR=target/no-hot cargo build --release -p cli
cargo x bench --impls=nojit,x2-no-hot --metric=instructions --tag=gate9 --require-geomean-within=x2-no-hot:0.02
```

Implementation `x2-no-hot` runs the binary given by `--x2-no-hot` (default
`target/no-hot/release/x2`) as the interpreter alone (`--jit=off --baseline=off`) and is recorded
in the history as `impl` `x2-no-hot`. Both binaries run the same interpreter but for the
counters, so the instructions they retire measure what the counters cost; one counted run per
kernel reproduces within about half a percent whatever the machine is doing, which the 20-kernel
geometric mean needs to resolve 2% (on wall time that took the best of 10).
`--no-hot` alone passes `--no-hot` to every `x2` configuration (counters keep counting but never
trip, so it does not measure their cost); `--variant=FLAG` (repeatable) measures every `x2`
configuration a second time with `FLAG` appended, recorded with its flags. If
`count_loop.py` changes its iteration count, update the threshold in `xtask/src/gate.rs`.
