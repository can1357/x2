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
  58.89 M with both off; arm64 x2-w35 116.08 M against 115.87 M (+0.19 %).
- Corpus on w38-linux in `interp`, `default`, `baseline`, `jit`, `tiers`, `jit --jit-stress`,
  `jit --gc-stress` and `default --gc-stress`: no failure specific to a tier mode; arm64 x2-w36:
  the six `--mode` runs; instructions with the defaults equal `--jit=on --baseline=off` within
  0.3 % on every kernel.
- Differential fuzzing (jitfuzz, w38-linux): 1,000 programs in twelve modes, one of them without
  tier flags: no finding.
- CPython's own test modules (420, the sweep lists of `docs/cpython-tests-status.md`) under the
  defaults against `--jit=off --baseline=off` (`target/scratch/Defaults/tiersweep.py`) found tier
  bugs the corpus and the fuzzer missed (codecs and mailbox in the tier, email headers and
  function `==` in the JIT); the sweep reruns on every candidate build
  (`target/scratch/Defaults/sweep-<build>.txt`).
