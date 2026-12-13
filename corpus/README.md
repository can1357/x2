# Corpus

Everything here is judged against one pinned reference interpreter, **the oracle**: CPython
`3.15.2`, named in [`ORACLE`](ORACLE). The tools in [`tools/`](tools) locate it with
`uv python find <pin>`, re-execute themselves under it when started with another Python, and refuse
to run if its `sys.version_info` differs from the pin. Expected outputs are produced by the oracle
and never edited by hand.

| Layer | Where | Compared | Command |
|---|---|---|---|
| T0 parse | `t0/` plus the oracle's stdlib | `x2 --dump=tokens\|ast\|ast-pos\|sym` against `oracles/dump.py` | `cargo x t0 [kinds]` |
| Vectors | `vectors/gen_*.py` | Rust unit tests over the generated JSON Lines | `cargo x vectors` |
| T1–T7 programs | `t1/` … `t7/` | stdout bytes, exit status, uncaught exception type | `cargo x corpus [tiers]` |

The Python tools need nothing but the oracle, so tests can be written, linted, blessed and checked
before any Rust is built. Each `cargo x` command below has a direct equivalent:
`python3 corpus/tools/<tool>.py …` with any Python 3, from any directory.

| `cargo x` | Tool |
|---|---|
| `corpus` | `tools/run.py` |
| `bless` | `tools/bless.py` |
| `lint` | `tools/lint.py` |
| `t0` | `tools/t0.py` |
| `bench` | `tools/bench.py` |

Every tool takes `--help`.

## Guest-language CLI regressions

Use [`crates/cli/tests/data/`](../crates/cli/tests/data/) for a CLI or runtime regression
that isn't a CPython corpus case. A leading `RUN:` comment makes a `.ts`, `.js`, `.mjs` or
`.py` file a Cargo integration test; imported helpers without directives are not tests.
Run `cargo test -p cli --test fixtures`, append a path substring to select cases, or pass
`-- --list` to list them. No Rust wrapper or registration step.

```ts
// RUN: %s
// STDOUT: 1
console.log(new Uint8Array([257])[0]);
// STDOUT: 255
console.log(new Uint8Array([-1])[0]);
```

Each `// STDOUT:` (Python: `# STDOUT:`) appends one literal line plus `\n` to the
expected output, in source order. Put it above the print or group several together.
One space after the colon is a separator; further spaces are output. `STDOUT:` alone
expects a blank line. The comparison is byte-exact, not a substring or pattern match.
For a long transcript, empty stream, or output without a final newline, use
`STDOUT-FILE: name.out` in the header instead. `STDERR: name.err` also takes a file.
Paths are relative to the fixture. Without an expectation the stream isn't checked. Exit status defaults to
zero; `EXIT: 1` expects an ordinary nonzero exit. Failures show the command and both streams.

- Each `RUN` is a separate `x2` invocation. Arguments split on ASCII whitespace **before**
  substitution, with no shell, quoting, or pipes. `%s` is the source path, `%S` its directory,
  `%t` a fresh temporary directory for that invocation. The working directory defaults to
  `%S`; set `CWD: %t` for cases that write files.
- `%tiers` at the start of `RUN` expands to interpreter only (`--jit=off --baseline=off`),
  forced baseline (`--jit=off --baseline=always`), and tracing (`--jit=on --jit-hotloop=4`).
  Use explicit `RUN` lines for any other matrix.
- Hash seed is `0`, Python bytecode writes are disabled. `ENV: NAME=value` sets a variable;
  `UNSET: NAME` removes an inherited one. `ONLY: macos linux` restricts discovery by OS
  (`native-unix` also includes Unix systems other than macOS and Linux, excluding Emscripten).
  `IGNORE: reason` keeps known failures visible to `--include-ignored`. On Unix each run
  gets a session of its own and 30 seconds; once it exits or the time runs out its process
  group is killed, with whatever it left running there.
- Use a `# RUN: %S/name.js` in a `.test` companion when source lines must stay unchanged or
  different invocations need different expectations. Keep native setup, PTYs, and
  comparisons between live processes in Rust rather than teaching the runner shell syntax.

## Program tests (T1–T7)

Tiers: **T1** expressions, numbers, strings, containers, control flow, functions,
closures, comprehensions. **T2** classes, MRO, descriptors, properties, dunders, `super`,
metaclasses, `__slots__`. **T3** exceptions, `finally`, `with`, chaining, groups. **T4**
generators, `yield from`, coroutines, async for/with with a tiny in-test event loop. **T5**
`match`, walrus, decorators, PEP 695, t-strings, deferred annotations. **T6** builtins and stdlib
modules. **T7** whole programs and the benchmark kernels.

A test is any `corpus/t<N>/**/*.py` whose name does not start with `_` (such files may be helper
modules). Its expectation file, `name.out`, sits next to it.

### Writing a test

The file opens with these lines, in this order:

```python
# tier: 2
# features: descriptors, property
# expect: stdout
```

- `# tier: N` must equal the tier directory.
- `# features:` is a comma-and-space separated list of lowercase tags (`a-z 0-9 _ . -`).
  `cargo x corpus --features=a,b` selects tests carrying any of the tags. In T6, tag a test with
  the module it covers (`json`, `heapq`, …); `cargo x gate 4` requires such tests for its module list.
- `# expect: stdout` means the program has no uncaught exception (it may still `sys.exit(n)`;
  the status is recorded). `# expect: error: TypeError` means it ends with that uncaught
  exception. Use the name CPython's traceback prints (`json.decoder.JSONDecodeError` for a class
  outside `builtins`/`__main__`).
- An optional fourth line, `# xfail: <reason>`, marks a test the implementation does not pass yet.

Then write one behaviour in at most 60 lines (T7 has no limit). Aim for edge cases: zero,
negative, empty, the immediate-int boundary (`2**46 - 1`, `2**46`, `-2**46`, `-2**46 - 1`), mixed
int/float, error paths, mutation during iteration, reentrancy from `__eq__`/`__hash__`/`__index__`.
Exception messages are compared only when the program prints them; print them deliberately when
the message is the behaviour under test. Uncaught exceptions are compared by type only.

### Admission rules

`bless` admits a test only if all of these hold:

1. **Lint** (`tools/lint.py`, AST based) finds nothing:
   - header lines missing or malformed, tier header not matching the directory, more than 60 lines
     outside T7, a syntax error;
   - `id()`;
   - `hash(x)` unless `x` is a numeric literal or the call is an operand of a comparison
     (`hash(a) == hash(b)` is fine; printing a str hash is not);
   - `is`/`is not` with a number or string operand (literal, f-string, arithmetic, or a call such as
     `int()`/`str()`/`len()`);
   - `sys.getrefcount`, `sys.getsizeof`, defining `__del__`, importing `gc`, `weakref`,
     `_weakref`, `tracemalloc` or `secrets`;
   - wall-clock time: `time.time`/`perf_counter`/`monotonic`/`process_time`/`sleep`/… ,
     `datetime.now`/`today`/`utcnow`, `time.localtime()`/`ctime()`/`asctime()`/`gmtime()` without
     an argument, `os.times`;
   - randomness without a seed: any `random.<function>` call unless the file calls
     `random.seed(<value>)`, `random.Random()` or `random.seed()` without an argument,
     `random.SystemRandom`, `os.urandom`, `uuid.uuid1`/`uuid4`; process ids (`os.getpid`);
   - printing a set or frozenset directly (`print(s)`, `str(s)`, `f"{s}"`, `"%s" % s`,
     `"{}".format(s)`, or inside a printed list/tuple/dict), or exposing set iteration order
     (`for x in s`, `list(s)`, `tuple(s)`, `"".join(s)`, `s.pop()`, a list/dict comprehension or
     a generator not consumed by `sorted`/`sum`/`min`/`max`/`any`/`all`/`len`/`set`). The lint
     tracks names assigned from set expressions; print `sorted(s)` instead.
2. Three runs under the oracle with `PYTHONHASHSEED` = `0`, `1` and `random` give identical
   stdout, exit status and exception type. This catches str-hash-order dependence the lint cannot
   see (for example a set passed through a function parameter).
3. stdout contains no default object repr (`<… at 0x…>`).
4. The outcome matches the `# expect:` header, and every run finishes within the timeout
   (default 60 s).

Rejected tests are reported with the reason; their `.out` file, if any, is left alone (and `run`
then reports it as stale).

Tests may be added, but blessed ones are never edited or deleted.

### Expectation file format

`name.out` is written only by `bless`:

```text
x2-expect 1
source <sha256 of name.py, lowercase hex>
exit <exit status>
exception <uncaught exception type, or ->
stdout <N>
<exactly N raw stdout bytes, then end of file>
```

The five header lines are ASCII, each ending in `\n`. The payload is stdout byte for byte, so it
holds anything (no trailing newline, NUL bytes, invalid UTF-8); readers reject a file whose payload
length is not `N`. `source` ties the expectation to the exact test text: a test edited after
blessing is reported as stale until it is blessed again.

### How programs are run

Both the oracle and `x2` run as `<interpreter> [flags] corpus/tN/…/name.py` from the repository
root with empty stdin, every inherited `PYTHON*` variable removed, `PYTHONHASHSEED=0` (bless
varies it), `PYTHONUTF8=1`, `PYTHONDONTWRITEBYTECODE=1` and `PYTHONNOUSERSITE=1`.

The uncaught exception type is read from stderr: the first unindented line after the last
`Traceback (most recent call last):` header (or after `  + Exception Group Traceback (most recent
call last):`, with the `  | ` prefix removed) is `Type: message` or `Type`. Notes and multi-line
messages come after that line, so they do not interfere. `x2` should print CPython's traceback
shape; if it prints no header at all, the last stderr line counts when it reads `Type: message` or
the name ends like an exception class (`…Error`, `…Exception`, `…Warning`, …).

### Running

```sh
cargo x corpus                          # every tier, x2 built in release
cargo x corpus 1 3 --driver=threaded --gc-stress
cargo x corpus t2 --features=property,descriptors
cargo x corpus corpus/t1/int_boundary.py
cargo x corpus --impl=oracle            # harness self-check: must be 100%
```

`run.py` options: `--impl=x2|oracle`, `--x2=PATH` (default `target/release/x2`),
`--mode=interp|baseline|jit|tiers|default` (the execution tiers, always as explicit flags since
x2's defaults are `--jit=on --baseline=on`: `interp`, the default, is `--jit=off --baseline=off`,
the interpreter alone; `baseline` is `--jit=off --baseline=on`; `jit` is `--jit=on
--baseline=off`; `tiers` is `--jit=on --baseline=on`; `default` passes no tier flag; `--jit=on|off`,
`--jit-stress` and `--baseline=off|on|always` follow the mode's flags and override them),
`--driver=match|threaded`, `--gc-stress`, `--gc-verify`, `--no-quicken`, `--deopt-stress`, `--deopt-seed=N`,
`--step-reenter`, `--cache-stats` (all passed to `x2` unchanged and listed in the summary's
`flags`), `--features=a,b`, `--strict` (ignore `# xfail:`; gates use it, `--impl=oracle` implies
it), `--min-tests=N`, `--require-tiers` (each tier named must have tests), `--jobs=N` (default: CPU
count), `--timeout=S` (default 30 per test, 300 with `--gc-stress`, `--gc-verify` or
`--deopt-stress`). Each test runs in a process group of its own, SIGKILLed when the test exits or
times out, so the processes it leaves behind die with it.

With `--cache-stats`, x2 prints its inline-cache report to stderr at exit, one line per site kind:
`cache-stats kind=<attr|global|call|item|iter|js-binop> specialised=N failed=N hits=N misses=N
despecialised=N disabled=N hit_rate=R`, then one line per opcode the interpreter executed:
`cache-stats op=NAME executions=N`. These lines never take part in the comparison (stdout is
compared, and exception detection skips them); `run.py` sums the kind lines over all tests, prints the
per-kind totals and hit rates, and adds them to the summary as `cache_stats`. A malformed
`cache-stats` line makes the test an `ERROR`.

Results: `pass`; `FAIL` (with a short unified diff of stdout and any exit/exception mismatch, plus
the stderr tail when the process crashed or raised the wrong exception); `TIMEOUT`; `ERROR`
(missing, malformed or stale expectation, bad header); `xfail` (an xfail test failing, expected);
`XPASS` (an xfail test passing — remove its `# xfail:` line). Any `FAIL`, `TIMEOUT`, `ERROR` or
`XPASS`, or an empty selection, makes the exit status 1. Per-tier counts are printed, and the last
line is one machine-readable record (`cargo x status` reads the copies in `corpus/summaries.jsonl`):

```text
corpus-summary {"features":[],"flags":["--driver=match","--gc-stress"],"impl":"x2","passed":20,"strict":false,"tiers":{"t1":{"passed":10,"total":10,"xfail":0,"xpass":0},…},"total":20,"unexpected":0}
```

### Bless and lint

```sh
cargo x lint                 # every tier; also reports .out files with no test
cargo x bless corpus/t2/my_test.py
cargo x bless 1 2 3
```

`bless` prints `new`, `updated` (with the diff of the expectation) or `REJECT` with the reason per
file and exits 1 if anything was rejected.

## T0: front-end dumps

`cargo x t0 [tokens] [ast] [ast-pos] [sym]` (default all four) runs, for every `.py` under the
oracle's `sysconfig.get_path('stdlib')` except `site-packages` and every `.py` under `corpus/t0/`:

```sh
x2 --dump=<kind> FILE
python3.15 corpus/oracles/dump.py --kind <kind> FILE
```

and requires byte-identical output (a syntax error is the single line `SyntaxError line=<n>` on
both sides). Oracle dumps are cached in
`target/corpus-cache/t0/<pin>-<dump.py sha256 prefix>/<kind>/<source sha256>`, so a changed
`dump.py` or source file is re-dumped. The report gives per-kind pass counts, the first differing
line of each failing file (`--show=N` per kind, default 20), and front-end throughput in MiB/s.
Throughput comes from x2's in-process measurement, `x2 --parse-throughput FILE…`, which decodes
and parses every file five times and prints one line,
`parse-throughput mib_per_s=<float> bytes=<int> files=<int> seconds=<float>`; process start-up
and dump formatting are excluded. It runs over the compared files outside `corpus/t0/` (the stdlib
set by default), split into batches that fit the OS argument limit; batches are combined by summing
`bytes` and `seconds`. The figure appears in the report and as `ast_mib_per_s` in the summary;
`--min-mibs=X` fails below X (`cargo x gate 1` uses 20), and also fails when nothing outside `corpus/t0/`
was compared. `--files PATH…` restricts the file set. The last line is `t0-summary <json>`.

## Batched miscompile search

```sh
cargo x jitfuzz --x2 target/release/x2 --seed 0 --count 1024
cargo x jitfuzz --list
cargo x jitfuzz --x2 target/release/x2 --exhaustive
cargo x jitfuzz --exhaustive --mode oracle
cargo x jitfuzz --family generators --mode jit --coverage --count 120
cargo x jitfuzz --family async --mode stress --count 12
cargo x jitfuzz --mode oracle --count 256
cargo x jitfuzz --lang py --family delegate --gen 42
```

`cargo x jitfuzz` generates paired Python and TypeScript programs. Consecutive seeds cycle
through the primary families listed by `--list`. Each primary alternates between running alone
and feeding a second operation. Its partners rotate through every family in every other group
before repeating, in both orders over a campaign. Families in a group share local names, so they
never appear together. `--family NAME` isolates one family or cycles through one group.

`--exhaustive` replaces `--count` with a finite sweep: every selected family in a `for` loop,
a `while` loop, an iterator consumer and a suspended generator (an async generator for async
families). Each runs alone. In tracing modes, every kernel must have a recorded native entry
for **each** requested language and mode. Missing entries fail the sweep and print the family,
form and seed. Use `--exhaustive --gen SEED` with the original `--seed` and `--family` and
one `--lang` to reproduce a cell. To vary operands and branches without changing the matrix,
change `--seed`. `--mode oracle` runs the same matrix without requiring traces.

- `generators`: stateful sequences of next, send, throw, close and restart (`--family protocol`),
  interleaved `send`/`next(value)`, recursive `yield from`/`yield*` and return
  values, injected exceptions, yielding in `finally`, early close, partially consumed pipelines,
  mutations of yielded objects, reentrant operations and cleanup that itself suspends.
- `async`: suspension and rejection, async generator sends, early closure and async iteration.
  Includes async disposal and competing continuations. Python drives `__await__` with
  `send`; TypeScript awaits each kernel before starting the next. Neither uses timers.
- `calls`, `heap`, `flow`: argument binding, callbacks and user-defined conversions, method
  replacement, aliasing and escape, sparse and typed arrays, iterators, exception suppression,
  destructuring and Unicode iteration.
- `strings`, `consumers`: UTF-16 slicing, case expansion, regex cursors and callbacks,
  mutation during iteration, shared iterator exhaustion, short circuits and nested sorting.
- `numbers`, `core`: signed division, wide integers, NaN, signed zero, rounding and precision
  boundaries, float32 and subnormal values, multi-limb arithmetic and simpler hot loops.

A Rust evaluator predicts two digests (observed effects and register history) and the final
registers. Only feedback and observations are narrowed to 31 bits. `--mode oracle` checks both
emitters and the evaluator against pinned CPython and Bun on `PATH` without running x2.
The normal search needs neither external interpreter.

By default, the search checks both languages against the evaluator in the interpreter, forced
baseline, tracing JIT and combined tiers. `--mode interp|baseline|jit|tiers` selects one.
`--mode stress` runs seeded JIT entry, baseline and deoptimization stress separately.
`--mode gc` collects at every allocation; use small batches and a longer timeout.
`--coverage` reads x2's trace summaries in tracing modes. It distinguishes kernels with
installed traces from those with a slow or fast entry, and lists primary families for which
no kernel entry was observed. A helper trace alone does not count. This measures entry into
kernel code, not whether every operation in that kernel compiled. Both `--coverage` and
`--exhaustive` treat an IR verifier rejection as a finding even when execution falls back
to the interpreter and all output matches.
`--count` is per language; seeds start at `--seed` and increase by one regardless of `--jobs`
or `--batch`. Each child runs one batch (64 kernels by default) under one mode, with a
`--timeout` in seconds. Use `--batch 1` for a fresh VM per kernel. Without `--x2` the command
builds the release binary.

Wrong output, a verifier finding, an abnormal exit or a timeout saves the original source,
expected output, stdout, stderr and `replay.txt` under `target/jitfuzz/*.finding/original/`.
For non-timeouts the search also tries each half in fresh processes and saves a reproducing
smaller batch under `reduced/` when possible. Use `--gen SEED` with `--lang py` or `--lang ts`
and the original family and sweep options to print an individual kernel. Keep the saved batch
and replay command for failures that depend on earlier kernels or the stress seed.

## Vectors

`cargo x vectors` runs every `corpus/vectors/gen_<name>.py` under the oracle with no arguments and
stores its stdout as `corpus/vectors/out/<name>.jsonl` (ignored by git), deleting outputs whose
generator is gone. Rust unit tests read those files; the schema is in
[`docs/contracts/vectors.md`](../docs/contracts/vectors.md). Gates from 2 on regenerate them
before the package tests.

## Gates

`cargo x gate N` runs the declarative table in `xtask/src/gate.rs`:
for every package in scope, `cargo build`, `cargo test`, `cargo clippy` and
`cargo check --target x86_64-unknown-linux-gnu` with warnings denied; then the gate's corpus
matrix (`--strict --require-tiers`, once per driver × mode), T0 kinds, vector regeneration and
benchmark thresholds; then every earlier gate's steps. A requirement whose tool does not exist yet
fails with a message naming what is missing. Away from x86-64 Linux, the check needs the cross C
toolchain (a GCC for `x86_64-unknown-linux-gnu` with its glibc sysroot, found on `PATH` or through
`CC_x86_64_unknown_linux_gnu`) and that sysroot passed to bindgen's libclang through
`BINDGEN_EXTRA_CLANG_ARGS_x86_64_unknown_linux_gnu`; the sweep looks for them first. `cargo x gate 0` is
`cargo test -p abi`, the lint over all tiers and `corpus --impl=oracle` at 100%.
