# Agent notes

## Profiling and optimisation loops

Start with the existing `target/release/x2`. Warm a small kernel, inspect the code it made,
change one thing and measure again in the same script. Use Python `_jit` and `_x2` or
JavaScript `x2:jit` and `x2:code` (camelCase except switch strings). Contract:
[docs/contracts/jit.md §10.9](docs/contracts/jit.md#109-script-side-introspection-adr-0204)
and [docs/contracts/builtins.md](docs/contracts/builtins.md#bytecode-assembly-and-counters-adr-0204).

| Old loop | In the script |
|---|---|
| Rerun for each `X2_JIT_NO*` setting or rebuild to disable a pass | `_jit.opt("noside", "-fold")`; reverse with `"-noside", "+fold"`. Use `_jit.flush()` between arms: installed traces don't change when options do. |
| Bisect with `X2_JIT_TRACEMAX` / `X2_JIT_SKIPTRACE` | `_jit.opt("tracemax=40", "skiptrace=17")`. These use the cumulative `_jit.stats()["installed"]`, which a flush doesn't reset. Add that count for relative install numbers; use a fresh process when the exact cold install order matters. |
| Run `--jit-dump=ir,asm` and extract one trace | Set `_jit.retain("ir,asm")` **before** recording. Find the trace with `_jit.trace_at(fn, pc)` or `_jit.traces_of(fn)`; use `Trace.ir()` (`True` for before loop optimisation), `Trace.render()`, `Trace.info()` and `Trace.exits()`. The last two report e.g. `bytes`, `runs` and each exit's `pc` and `count`. |
| Filter `[jit]` from `--jit-dump=trace` or `cargo x profile` | Call `_jit.events()` before the run to enable the queue, then drain it; filter `kind`, `code` or `trace` as present. Or `_jit.attach(callback, "abort,install,exit")` to receive events at VM polls. Use `Trace.exits()` for exit counts and resume PCs, not as a sampled profile. |
| Hand-edit the recorder or optimiser, rebuild and dump the result | `_jit.capture(fn, pc)` trips that loop header (a word offset; omit it for entry). `_jit.captured()` drains the result: `ir` and `plain`, or `abort` on failure. To try an IR edit, capture with a third argument `True` to install too, retain `ir`, then use `Trace.reinstall(text)` on the live root. |
| Rebuild the compiler to try one bytecode variation | `_x2.dis(fn, file=...)` → edit the listing → `_x2.assemble(text)` and `_x2.function_of(code)`. Or `_x2.patch(fn, {pc: instruction})` for same-word-length canonical edits; it rebinds `fn.__code__`. The new code starts cold. |
| Run `cargo x ops` or step native code just to count instructions | `_x2.measure(fn, n1, n2)` gives instructions per iteration by subtracting two runs; warm the same tier first. Use `_x2.instructions()` deltas for a custom measurement window. These don't give the executed PC sequence. |
| Run another process just to select or check the baseline tier | `_jit.compile_baseline(fn)` and `_jit.tier(fn)`; for an interpreter run use `--baseline=off` with `_jit.off(fn)`: under a baseline tier a hot loop is compiled where it runs, and `drop_baseline` only lasts until then. `tier(fn)` describes the next entry, not a loop reached later: check `_jit.trace_at(fn, pc)` for a loop trace or `_jit.tier_here()` inside the measured code. |
| Use samply or `cargo x profile` to find hot native PCs or helper time | Keep the external sampler; use the in-script APIs above for the follow-up trace experiment. |

**Compare a switch and inspect the resulting trace.**

```sh
target/release/x2 --jit=on --baseline=off --jit-hotloop=50 - <<'PY'
import _jit as jit

def body(n):
    i = total = 0
    while i < n:
        total += (i + 0) & 3
        i += 1
    return total

jit.opt('noentry', 'nofast', 'noside')
jit.retain('ir,asm')
for switch in ('+fold', '-fold'):
    jit.opt(switch)
    jit.flush()
    jit.events()  # enable capture and clear earlier events
    assert body(4000) == 6000
    event = next(e for e in jit.events()
                 if e['kind'] == 'install' and e['code'] is body.__code__)
    t = jit.trace(event['trace'])
    print(switch, t.ir(True).count(' ADDOV '), t.info()['bytes'], len(t.exits()))
    assert t.render().startswith('=== ')
PY
```

**Capture and replace a root.** Remove one overflow check only for this bounded workload.

```sh
target/release/x2 --jit=on --baseline=off --jit-hotloop=50 - <<'PY'
import _jit as jit
from _x2 import code_info

def body(n):
    i = total = 0
    while i < n:
        total += (i + 0) & 3
        i += 1
    return total

jit.opt('noentry', 'nofast', 'noside')
jit.retain('ir')
pc, = code_info(body)['loops']
jit.capture(body, pc, True)
assert body(4000) == 6000
capture = jit.captured()
t = jit.trace_at(body, pc)
text = capture['ir']
edit = text.replace('> int ADDOV', 'int ADD', 1)
assert edit != text
new = t.reinstall(edit)
assert body(4000) == 6000 and new.id != t.id
print(capture['link'], t.info()['bytes'], new.info()['bytes'], body(4000))
PY
```

**Assemble a bytecode variant and count instructions by tier.** Requires an instruction counter.

```sh
target/release/x2 --jit=on --baseline=on --jit-hotloop=50 - <<'PY'
import io
import _jit as jit
import _x2 as code

def body(n):
    i = total = 0
    while i < n:
        total += i & 3
        i += 1
    return total

listing = io.StringIO()
code.dis(body, file=listing)
text = listing.getvalue()
edit = text.replace('IADDVV r2, r2, r3', 'ISUBVV r2, r2, r3')
assert edit != text
variant = code.function_of(code.assemble(edit))
jit.opt('noentry', 'nofast', 'noside')
jit.off(variant)
jit.drop_baseline(variant)
assert body(4000) == 6000 and variant(4000) == -6000

# With a baseline tier a hot loop is compiled where it runs, whatever `tier(fn)` said
# before the call: an interpreter number needs a `--baseline=off` run with `jit.off(fn)`.
jit.compile_baseline(variant)
assert jit.tier(variant) == 'baseline' and jit.baseline(variant) is not None
print('baseline', round(code.measure(variant, 20000, 100000), 1))

jit.drop_baseline(variant)
jit.on(variant)
assert variant(4000) == -6000
pc, = code.code_info(variant)['loops']
assert jit.trace_at(variant, pc).kind == 'loop'
print('loop trace', round(code.measure(variant, 20000, 100000), 1))
PY
```

Rebuild for actual Rust changes or build-time switches, not for options the API exposes.
Side-trace reinstall isn't supported. Edited IR or bytecode can miscompile or crash even
if it passes the checks. Use the external tools below for sampled profiles, native
single-step sequences, cross-build or cross-runtime comparisons and anything the API
doesn't expose.

## Seeing what the JIT made

Listings and profiler hooks for the tracing JIT and the baseline tier. Full contract:
docs/contracts/jit.md §10.5 ("Listings", "Profiler hooks"); bench/README.md "Seeing what the JIT
made".

| V8 | x2 | Output |
|---|---|---|
| `--print-opt-code` | `--jit-dump=asm` | stdout: each trace and baseline function as installed |
| `--print-bytecode` | `--jit-dump=bc` (whole module: `--dump=bc FILE`) | stdout: a code object's bytecode before its first listing |
| `--trace-turbo` (IR) | `--jit-dump=ir` | stdout: each recorded trace's IR (`[jit] ir`) |
| `--trace-opt --trace-deopt` | `--jit-dump=trace` | stderr: `[jit]` events (start, abort, install, exits, retire, flush, summary) |
| `--perf-prof` | `--jit-perf` (`=jitdump`) | `/tmp/jit-<pid>.dump`, `/tmp/x2-jit-<pid>/*.txt`, `/tmp/marker-<pid>.txt` |
| `--perf-basic-prof` | `--jit-perf=map` | `/tmp/perf-<pid>.map` |
|`--prof` + `--prof-process`|`cargo x profile PROG --impls=jit` (`corpus/tools/profile.py`)|`target/profile/<time>/`: samply profile, listing, `[jit]` events and `--cpu-prof` profile per implementation; stdout: hottest frames, JIT/helper/GC split, hottest IR instructions per trace, helpers by call site, hottest native instructions of x2's hottest functions, hottest functions, event counts, busiest exits with their resume pc|
|(none)|`cargo x profile PROG --impls=nojit --what=steps`|`<program>.<impl>.steps.txt`: the executed instructions with disassembly and source lines; stdout: instructions and function entries per repeating machine-code lap, when detected|
|(none)|`cargo x ops [OP...] --js=bun` (`corpus/tools/ops.py`)|stdout: instructions (or with `--metric=cpu` user+system CPU ns) per iteration of one JavaScript operation (`m.get`, `o[k] = v`, `throw`, …) in each x2 tier and `--x2` build, against bun or node in the matching mode; bench/README.md "Cost per JavaScript operation"|

**Counting instructions, not samples.** `--what=steps` captures `--steps` native instructions
after `--warmup` seconds and exits. x2 steps itself on arm64 macOS and x86-64 Linux (glibc);
no debugger is needed. Use a program that stays in its hot loop past warm-up. The report looks
for a repeating machine-code lap, which can span several source-level iterations. Compare
builds with `--x2`. For sampled hot instructions instead, use the samply report's `native` section.

Kinds combine: `--jit-dump=asm,bc,ir,trace`. The trace stream stays on stderr because
`corpus/tools/jitfuzz.py`, `xtask` gates and the `jit_*` CLI tests parse it; never move it.

```sh
target/release/x2 --jit=on --jit-dump=asm,bc bench/str_concat.py > listing.txt
target/release/x2 --baseline=always --jit-dump=asm prog.py > listing.txt   # baseline tier
target/release/x2 --jit=on --jit-dump=trace prog.py 2>&1 >/dev/null | grep -v 'hot exit'
```

**Reading `--jit-dump=asm`.** `=== trace N loop at <qualname> (<file>:<line>) pc P: <bytes>
bytes at <address>`, then regions (`-- cold paths`, `-- body`, `-- tail and exit handler
call`, `-- exit stubs`). Promoted fast exits get their own listing (`trace N fast exit E`). Before the code each note applies to: `;; <file>:<line>  <source>`
when the line changes, `;; <pc> <line>  <BYTECODE>` and `;; exit N: pc P` for each snapshot,
`;; <IR line>` (`@x12 [sp+40]` register/spill allocation).
Branch targets are named: `; exit 12`, `; -> loop`, `; runtime transfer`. An IR instruction
with no code is noted where the next one's code starts. Embedded exit-stub words and literal
pools are marked as data. Elsewhere `.word`/`.byte` means `isa` could not decode those bytes:
check the machine encoding against the system assembler (`crates/isa/tests/goldens/`).

**Profiling JIT code with samply.**

```sh
samply record target/release/x2 --jit=on --jit-perf bench/nbody.py
samply record -s -n --unstable-presymbolicate -o p.json.gz -- target/release/x2 --jit=on --jit-perf --jit-dump=asm bench/nbody.py > listing.txt
```

Trace and baseline frames are named by their listing title (category "JIT"), the assembly view
shows per-instruction samples, and markers show each recording (`record trace N: ...`,
`abort at pc P: reason`) and flush. The source view maps samples to lines of the trace's IR
listing (`/tmp/x2-jit-<pid>/`); samply 0.13.1 serves no lines for jitdump code, a samply
built from git does. Helper time shows as native frames under the trace frame: walk each sample
up to its nearest JIT frame and look the return address up in the `--jit-dump=asm` listing of
the same run to find the IR instruction that called the helper (`cargo x profile` does this walk
and reports helpers by call site). On Linux:
`perf record -k mono ... --jit-perf`, then `perf inject -j -i perf.data -o jit.data`.

Writing the listing files costs time at each install: with hundreds of traces (deltablue) it
shows in the profile as `write`/`open`.

**Other levers.** `--jit-hotloop=N` (record sooner), `--jit-stress` / `--deopt-stress` (random
declines and guard failures), the `X2_JIT_NO*` triage knobs and `X2_JIT_TRACEMAX` /
`X2_JIT_SKIPTRACE` bisection (docs/contracts/jit.md §10.5 "Triage knobs").

## When x2 crashes

A fatal signal (`SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE`, `SIGTRAP`, `SIGABRT`, so also a Rust
panic) prints a report on stderr: the stack with Rust frames, JIT code (named as
`--jit-dump=asm` names it, with the exit a trace was heading for) and the Python/JavaScript
frames intertwined, the registers, the machine code around the pc (listing notes when the run
built listings), the bytecode the innermost guest frame runs. It saves
`$X2_CRASH_DIR/x2-crash-<pid>.dmp` (a minidump: `minidump-stackwalk --use-local-debuginfo`,
`lldb -c`) and `x2-crash-<pid>.jit.pb` (every JIT region with its code and disassembly,
traces, exits, baseline functions: `protoc --decode=x2.crash.Crash -I crates/cli/src/crash
crash.proto`); `X2_CRASH_DIR` defaults to the temporary directory. `X2_CRASH_HANDLER=0`
turns it off; `faulthandler.enable()` takes the signals over. Contract:
docs/adr/0203-crash-handler.md.

## Running programs by hand

Run anything that may start processes (Bun or Node test files, fixtures, servers, repros of
`child_process`, `net`, `http`, workers) under `tools/timeout.py`, never bare or under
`timeout`: those leave the servers and fixtures a program never reaps running as orphans that
hold ports and CPU. `tools/timeout.py DURATION COMMAND [ARG...]` works as `timeout` does (exit
status 124 when the time runs out; `0` means no limit) and also kills the program's whole
process group when it exits, times out or is interrupted. From another directory, give its path
in this checkout.

```sh
tools/timeout.py 20 target/release/x2 run test-http-agent.js
root=$PWD   # this checkout
cd target/corpus-cache/bun/*/test/js/node/test/parallel
for t in test-http-*.js; do "$root/tools/timeout.py" 30 "$root/target/release/x2" run "$t"; done
```

`corpus/tools/bun_compat.py` does the same for each test file it runs.
