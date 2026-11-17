# 0083 — Baseline tier: a per-function template compiler that keeps interpreter frames

## Context

The tracing JIT helps little on polymorphic, branchy code (deltablue ×1.07, richards ×1.34 over the
interpreter), and not at all on nqueens and generators. Profiles of `--jit=off` runs
(`docs/design/baseline-tier.md` §1) put 42–91 % of the time in handler bodies. That time goes to
the indirect dispatch, operand decoding, cache-record addressing, polymorphic cache searches, and
one shared conditional branch per opcode that mispredicts across sites. Contracts in play: frames
F1–F8, dispatch D2/D5/D8, anchors and `EntrySlot`s (docs/contracts/jit.md §10), one machine-code
area per engine (§10.3).

## Decision

- Add a baseline tier in `crates/jit/src/baseline/`. It compiles a whole code object from its
  quickened execution copy into machine code, one template per instruction. Every instruction is
  either an inline template or a call of the interpreter's stepping entry (`x2_jit_step`) for
  that instruction, so every function compiles completely.
- **Identical frames.** Baseline code keeps the interpreter's frame layout and writes every result
  to its slot before the next instruction. Entering or leaving at any instruction boundary is
  therefore a jump: no snapshots and no restore. This deviates from the usual baseline JIT (its own
  frames plus deopt metadata), which this interpreter's fixed value stack and boundary-state
  property (jit-room.md item 2) make unnecessary.
- **Entry through existing anchors.** A compiled function is entered through a `JENTER` anchor
  whose `EntrySlot` belongs to the tier. A running interpreted frame moves over at a loop trip
  through a `JLOOP` anchor with a tier slot. The engine keeps one anchor table, with an entry kind
  `Trace(id) | Baseline`. The interpreter dispatch gains no new byte and no new check.
- **Activations.** Code is entered by tail call from a threaded handler (the trace JIT's direct
  entry) or through a C trampoline. Calls and returns between compiled functions are jumps inside
  one native activation. All inter-frame control goes through one transfer routine, which reads
  the code's new `kbase[-9]` word (`&BaselineCode`, null when there is none) and a per-thread
  `allowed` flag.
- **Inline caches** bake the quickened plan as immediates guarded by never-reused versions (type
  version, `Function.version`, dict `keys_version`). Misses run the interpreter's step. Repeated
  misses recompile the function, at most 3 times.
- **Recording, tracing and monitoring run in the interpreter.** The engine clears `allowed` while
  it records or while tracing is active, and compiled code leaves at the next boundary after the
  helper that changed the mode.
- **A second machine-code area.** The tier owns its own `McodeArea` (`--baseline-maxmcode`,
  default 16 MiB), flushed independently and only when no activation runs. This deviates from
  "one area per engine": trace flushes must not discard baseline code, and the reverse. The areas
  never branch into each other.
- Flags: `--baseline=off|on|always`, `--baseline-hotfunc=N` (default 100), `--baseline-stress`.
  The tier is off with `--step-reenter`, `--record` and `--cache-stats`. No decision depends on an
  address, so `--jit-stress` runs stay reproducible.

## Evidence

- `target/x2-1912 --jit=off`, with `sample` and the `--cache-stats` opcode counts: richards runs
  123 M bytecodes at 1.71 ns each. `LOAD_ATTR_POLY` costs 2.39 ns per execution (22.8 % of the
  time) and BR_* 1.2–1.7 ns (17.5 %). deltablue runs 149 M at 2.68 ns, with 41.9 % in handlers.
  The template-cost model (design §1.2) predicts ×1.5–1.8 on richards, ×1.25–1.4 on deltablue and
  ×1.1–1.3 on nqueens and generators.
- `x2_jit_step` already runs exactly one instruction and publishes the next boundary. Traces use
  it as `CALLG`, which shows that the generic step preserves interpreter semantics, quickening,
  unwinding and frame pushes included.
- VmJit (engine) and VmCore (asm, frame roots) reviewed the interfaces. P15Vm agreed to the
  `kbase[-9]` word and the flags.

## Consequences

- Correctness rests on B1–B5 of the design document. Every corpus mode runs with
  `--baseline=always` and `--baseline-stress` (random moves between tiers at every transfer and
  back edge), and a run with templates disabled isolates the transfer machinery.
- The trace engine keeps recording hot loops. A trace installed at a header or entry of compiled
  code is reached through a patchable hook in the baseline code. Traces whose side exits dominate
  can be retired in favour of the baseline floor (VmJit policy).

## Default policy (2026-11-17, x2-w16)

Recommendation: keep `--baseline=off` as the default for now.

- **For:** on arm64 with `--jit=off` the tier removes 36.9 % of the instructions of
  count_loop, 26.5 % of fib, 7.2–7.3 % of attr_access and chaos, 5.1 % of binary_trees, and
  2.8–3.0 % of richards, raytrace and nbody. The corpus passes in every baseline mode
  (`--baseline=always` plain, `--jit on`, `--baseline-stress`) on arm64. Generic runs halved
  the per-step overhead (19 → 10 instructions).
- **Against:** on x2-w16 deltablue runs 11.2 % more instructions, str_concat 8.3 % more,
  float_ops and spectral_norm 1.1–1.2 % more, and nqueens and generators gain nothing
  (generator code is not compiled). x86-64 has no backend (`SUPPORTED = false`), so the
  flag is a no-op there. The goal (no kernel slower, ≥10 % fewer instructions on richards,
  deltablue, raytrace, method_calls and nqueens) is not met.
- **Flip it** when a frozen build shows no kernel above the interpreter on arm64 and the
  x86-64 port passes the corpus; until then `--baseline=on` stays opt-in.
