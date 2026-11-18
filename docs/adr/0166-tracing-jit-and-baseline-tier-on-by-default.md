# 0166 — The tracing JIT and the baseline tier are on by default

## Context

Until Nov 18 `x2` ran the interpreter alone unless `--jit=on` (the tracing JIT, ADR 0060) or
`--baseline=on` (the template tier, ADR 0083) was given. Both pass the corpus in every mode on
arm64 and Linux x86-64, the tier serves the code the JIT declines (ADR 0083, "The tier with the
tracing JIT"), and `--jit=on --baseline=on` equals `--jit=on` on every kernel. The user decided
(Nov 18, 04:20) that both become the default. Every tool, gate and test that ran x2 without
naming the tiers meant "the interpreter"; after the flip each of them would silently have
measured or tested something else.

## Decision

- **Command line.** `vm::program::parse_command_line` starts from `--jit=on --baseline=on` when
  `vm::program::TIERS_BY_DEFAULT` holds: on for arm64 and x86-64, the instruction sets the `jit`
  crate has backends for; elsewhere both stay off. `--jit=off` and `--baseline=off` are explicit
  switches, as before. `--record` turns the JIT off (its text recorder takes every trip, and the
  JIT's loop threshold would change which loops it records). `--help` says "on by default".
  `sys._jit.is_enabled()` reports the configured value.
- **Embedders and unit tests.** `VmConfig::default()` keeps both off: it is what C API embedding
  and the crates' tests start from, and none of them registers an engine.
- **Start-up** records nothing (`JitEngine::set_recording_allowed`, unchanged).
- **Tools and gates name their tiers.** `corpus/tools/run.py` and `fuzz.py`:
  `--mode=interp|baseline|jit|tiers|default`, default `interp` (`--jit=off --baseline=off`);
  `--jit`, `--jit-stress` and `--baseline` follow the mode's flags and override them, so every
  older command line keeps its meaning. `capi/tools/test.py` takes the same `--mode`.
  `corpus/tools/bench.py`: `x2` and `default` run with no flags, `nojit`, `match`, `threaded` and
  `x2-no-hot` run the interpreter alone, `jit` is `--jit=on --baseline=off`, `baseline` is
  `--jit=off --baseline=on`. Gates 3–9 and 11 test and measure the interpreter alone
  (`--mode=interp`, `nojit`); the JIT gates use `--mode=jit`. `target/insn.py` configurations
  must name their flags.

## Evidence

- Start-up (`-c pass`, instructions, best of 3): w37-linux 58.69 M with both tiers on against
  58.89 M with both off; arm64 x2-w35 116.08 M against 115.87 M (+0.19 %); arm64 x2-w37
  115.93 M against 116.00 M. Start-up records no trace (`cli` test `jit_startup`, run with no
  flags and with the JIT alone).
- Rehearsal pair w62-linux + arm64 x2-w45 (both after the Nov 18 rooting fixes in
  `deliver_join` and `end_task_step`): corpus in eleven modes on Linux and six on arm64
  (2091/2091) with no failure of the build's own; C suite 51/51, Cython 4/4, abi3 5/5; numpy's
  gate 137/137 modules in the interpreter, JIT-alone and default modes; jitfuzz with every tier
  mode plus one without tier flags: 4,640 programs (w62) and 5,060 (x2-w45), no correctness
  finding;
  `tools/envscan.py` (20 kernels at 33 environment sizes) clean with the defaults and with the
  interpreter; instructions with the defaults equal `--jit=on --baseline=off` within 0.3 % on
  every kernel.
- CPython's own test modules (all 420 of the sweep lists in `docs/cpython-tests-status.md`)
  under the defaults against `--jit=off --baseline=off` (`target/scratch/Defaults/tiersweep.py`)
  found tier bugs the corpus and the fuzzer missed: function `==` folded to its recorded outcome
  in traces (test_inspect), wrong codec stream output, doubled mailbox writes, pickle failures
  (tier) and repeated email header text (JIT); all fixed, and w62-linux shows no real difference
  (`target/scratch/Defaults/sweep-w62-linux.txt`). The sweep reruns on every candidate build.
- Final pair: Linux w82-linux (pinned `target/frozen/keep-w82-linux`) with its same-tree twin
  w88-linux (`keep-w88-linux`), and arm64 x2-w48, after the Nov 18 JIT root fixes (call links,
  exits and side-trace heads) and the macOS scratch-allocator fix (x2-w47 is not citable). The
  420-module sweep on w82 shows no real difference (`target/scratch/Defaults/sweep-w82-linux.txt`);
  `tools/envscan.py` has no failing run with the defaults, the interpreter,
  `--jit=on --baseline=off --gc-verify`, or the defaults with `--gc-verify` (w82, w88, x2-w48).
  Corpus: w88 2102/2104 in eleven modes and 2103/2105 with `--mode=jit --gc-verify`, no
  unexpected result; x2-w48 2105/2105 in seven modes. C suite 51/51, Cython 4/4, abi3 5/5 on
  both; numpy's gate 137/137 modules in three modes on w82 (50,673 tests) and on x2-w48
  (49,222 tests). jitfuzz with every tier mode, no tier flags and `--gc-verify`: w82 2,000,
  w88 5,000, x2-w47 1,000, x2-w48 500 programs, no finding.
- Open on the tree and outside this verdict: the collector test
  `a_rooted_child_of_a_rescued_object_is_promoted` fails on Linux (passes on macOS).
