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

## x86-64 port (2026-11-18, x2-w25)

The bar for porting held on x2-w25 (arm64, `--jit=off` against `--jit=off --baseline=on`,
instructions retired): richards −29.3 %, raytrace −23.3 %, nqueens −13.4 %, method_calls
−11.1 %, deltablue −10.8 %; every other kernel faster or flat except fannkuch +0.3 %. fannkuch
has 725 k template misses: `GET_ITEM_K` with a slice constant (`perm[:]`) compiled the int-index
template, which can never hit. A constant key that is not an int now compiles as a generic step.

Decision: **two hand-written backends over one shared, target-independent half**, not a shared
template description.

- `baseline/plan.rs` holds what does not depend on the ISA: the layout constants the templates
  read, the generic-run analysis (`Runs`), the attribute plans (`plans`, `Hit`), the
  arithmetic forms (`Arith`, `Form`) and the quickening rules. Both backends decide the same
  instructions as templates from it, so the template set cannot drift.
- `baseline/arm64.rs` and `baseline/x64.rs` each hand-write the templates and the runtime stubs
  (entry, trampoline, exits, transfer, the helper stubs). A shared template description (an IR
  lowered per ISA) would have meant rewriting the tuned arm64 tier that the corpus already
  passes and that its counts are measured on, for templates that are mostly a dozen
  instructions whose best shape differs per ISA (`ccmp`, `cbz`/`tbz`, load pairs on arm64;
  memory operands, `cmov`, `idiv`'s fixed registers on x86-64). The cost of the choice is one
  more template to write per new opcode; `plan.rs` keeps the decisions in one place.
- x86-64 register plan (System V): the shared block `rbx`, BASE `r13`, KBASE `r14`, TH `r15`,
  all callee-saved, so they survive the C helpers. The threaded handlers'
  `rust-preserve-none` registers are pc `r12`, BASE `r13`, KBASE `r14`, table `r15`, th `rdi`,
  ins `rsi`; a generic step and an exit move TH and the table into place. The dispatch table
  (0 in a trampoline activation), the quick-step table and the generic step's saved BASE/KBASE
  live in the activation frame at `[rsp]` (56 bytes, keeping `rsp` 16-byte aligned at every
  `call`). Branches are `rel32`; the runtime stubs are linked by patching the field.

## Default policy revisited (2026-11-18, w26-linux)

Proposal: **`--baseline=on` becomes the default while the tracing JIT is off** (the default
today); `--jit=on` keeps the tier off until function-entry traces link into baseline code
(design §9.3, E2).

- **Tier alone** (`--jit=off` → `--jit=off --baseline=on`, instructions, w26-linux x86-64):
  count_loop −47 %, fib −42 %, richards −39 %, binary_trees −37 %, raytrace −29 %,
  spectral_norm −23 %, float_ops −23 %, nqueens −22 %, method_calls −21 %, chaos −20 %,
  json_encode −20 %, deltablue −18 %, attr_access −16 %, str_concat −11 %, nbody −11 %,
  list_comprehension −7 %, fannkuch −6 %; generators, dict_churn, exceptions_hot within
  ±0.1 %. arm64 (x2-w25) agrees except fannkuch +0.3 %, fixed after w25. The corpus passes
  in every baseline mode on arm64, macOS-x64 and Linux with no failure beyond plain.
- **Wall time** (w26-linux, best of 5, Xeon w9-3495X under load; speed-up over CPython 3.15
  for `--jit=off` → `--jit=off --baseline=on`): geomean x1.55 → x1.90 (20 kernels); fib
  x1.68 → x3.26, method_calls x1.51 → x2.06, richards x1.92 → x2.66, spectral_norm x1.47 →
  x2.23, count_loop x3.31 → x5.69, binary_trees x2.22 → x3.20; deltablue x0.96 → x0.99 (its
  −18 % instructions buy 4 % wall); no kernel slower. `--jit=on` is x5.12.
- **Tier with the JIT** (`--jit=on` → `--jit=on --baseline=on`): fib +116 %, binary_trees
  +68 %, fannkuch +16 %, richards +14 %, deltablue +9 %, nbody +7 %, json_encode +3 %; the rest
  within ±0.3 %. Two causes:
  - The entry trip compiles baseline code and the tier owns the function's entry anchor
    (`Engine::baseline_trip`), so no function-entry trace is ever recorded: the recursive
    kernels (fib, binary_trees) lose the trace that carries them.
  - A loop trace inside a compiled function is entered from the back-edge's `enter_trace`
    helper, and every call of that function from a trace or the interpreter pays a tier
    activation: nbody's `advance` (134,900 calls, ~840 instructions each), richards'
    `Handler.run` and `Worker.run` (366,583 activations).
  Until §9.3's `link_trace` exists and the entry trip prefers an entry trace when the JIT is
  on, the two tiers do not compose.
- **Flat kernels** compile nothing: the cost model's verdict is "interpret" for every function
  (`--jit-dump=trace`). Forced compilation (`--baseline=always`) shows why: generators run
  ITER_NEXT_GEN 36.8 M, YIELD 28.1 M, SEND 9.7 M generic steps (+24 % instructions forced);
  dict_churn SET_ITEM_DICT 19.8 M, GET_ITEM_DICT 14.4 M, ITER_NEXT_NATIVE 4.9 M, DEL_ITEM
  4.8 M (+9 %); exceptions_hot EXC_ENTER/EXC_MATCH/EXC_LEAVE 1.8 M each, RAISE 1.2 M and 1.2 M
  re-entries after each raise (−2 %). Templates for exact-dict get/set and generator resume
  are what these need.

## Default policy (2026-11-18, x2-w20)

Recommendation: keep `--baseline=off` as the default; `--baseline=on` stays opt-in.

- **For.** With `--jit=off` on arm64 the tier cuts instructions retired on count_loop by 37.0 %,
  fib 26.5 %, method_calls 10.3 %, richards 9.4 %, chaos 7.6 %, attr_access 7.3 %,
  binary_trees 5.9 %, nbody 3.1 % and raytrace 2.1 %. Ten other kernels are within ±0.6 %.
  The corpus passes with `--baseline=always` alone, with `--jit on` and with
  `--baseline-stress`; the only failures also fail without the flag. Generic runs brought the
  per-run overhead down to 12 instructions on a micro loop (19 per step before).
- **Against.** Three kernels run more instructions: json_encode +7.2 %, deltablue +4.0 % and
  spectral_norm +1.1 %. Two causes:
  - A generic instruction costs 30–45 instructions more than interpreted at kernel level,
    against 12 on the micro loop.
  - A compiled function that calls an interpreted one finishes its body interpreted, because
    the interpreter's return has no way back into compiled code, and its later calls pay tier
    transitions. deltablue makes 2.9 M of them.
  The goal is not met: nqueens gains nothing (generator code is not compiled), and deltablue
  and raytrace are far from 10 % better. The x86-64 port is described in "x86-64 port" above.
- **Flip the default** when a frozen build shows no kernel above the interpreter on arm64 with
  the tier on, and the x86-64 port passes the corpus in every baseline mode.
