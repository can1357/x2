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
- The interfaces with the engine, the assembler and frame roots, and the VM crate (the
  `kbase[-9]` word and the flags) are fixed in §15 of the design document.

## Consequences

- Correctness rests on B1–B5 of the design document. Every corpus mode runs with
  `--baseline=always` and `--baseline-stress` (random moves between tiers at every transfer and
  back edge), and a run with templates disabled isolates the transfer machinery.
- The trace engine keeps recording hot loops. A trace installed at a header or entry of compiled
  code is reached through a patchable hook in the baseline code. Traces whose side exits dominate
  can be retired in favour of the baseline floor (an engine policy).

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
  live in the activation frame at `[rsp]` (72 bytes, keeping `rsp` 16-byte aligned at every
  `call`). Branches are `rel32`; the runtime stubs are linked by patching the field.

## The tier with the tracing JIT (2026-11-18, w28–w30-linux)

- The engine records a function-entry trace before the tier compiles a function, and anchors
  a loop for the tier only when its header is blacklisted or the code is compiled already
  (`Engine::entry_trip`, `loop_trip`). An entry or header the trace engine gives up
  (blacklisted) trips once more and goes to the tier (`Engine::park`). w28-linux,
  `--jit=on` → `--jit=on --baseline=on`: fib +116 % → 0.0 %, binary_trees +68 % → 0.0 %;
  w30: fannkuch +16 % → +0.1 %.
- A compiled caller enters a callee's function-entry trace from its call template (the
  `enter_trace` stub with the callee's word 0) instead of leaving for the interpreter's
  anchor and coming back through a re-entry anchor: raytrace's blacklisted `trace` paid
  163 k round trips of about 650 instructions (+7.7 % with the tier on w30).
- Call plans hold Python functions and class `__init__`s weakly: the compiler never reads
  through them; the class-call template reads `__init__`'s arity and frame size at run time
  after the live class's guards.
- A call site that is also a re-entry point carries an anchor byte; the execution-byte guard
  then compares the byte the anchor saved (`anchored_byte`). deltablue's 1 M
  `all(genexpr)` calls missed their template on every call before.
- Canonical `GET_ITEM`/`SET_ITEM` (sites the interpreter did not specialise: slices) are
  generic steps; the templates serve the quickened list, tuple, str and dict forms.

- With the JIT on, function entries arm at the JIT's threshold (`vm::hot::rearm`), not at
  `--baseline-hotfunc`: the earlier entry trips recorded entry traces at other moments and
  changed the trace set (richards +2.0 %, json_encode +1.1 %). The transfer stub enters a
  function-entry trace at a callee's word 0 itself, so traced callees of compiled code return
  through the transfer. w33-linux, `--jit=on` → `--jit=on --baseline=on`: every kernel within
  +0.3 % (raytrace +7.7 % → +0.1 %); arm64 x2-w32: equal on every kernel.
- Code size (x86-64, deltablue, w36-linux): 94 hot bytes per bytecode word (177 with the slow
  paths). Short branches and a constant pool (`[rip]` operands; arm64 literal loads) took 4 %
  off the hot code; the tier still has 1.6× the interpreter's L1 instruction-cache misses
  (408 M against 248 M) for −22 % instructions and −12 % cycles.

- Generic steps call one shared runtime stub (`Far::Run`, `Far::RunHeader`) that loads the
  quick-run handler, saves BASE/KBASE, calls it and restores the tier's registers; a function
  keeps two address computations and a call per generic run. deltablue on w38-linux: 103 KB
  → 83 KB of code, 94 → 89 hot bytes per bytecode word. `perf stat -r 5`, `--jit=off` vs
  `--jit=off --baseline=on` (cycles; L1 i-cache misses): deltablue −17 % (244 M → 419 M),
  richards −34 % (9 M → 30 M), raytrace −34 % (41 M → 91 M), json_encode −3.6 % (246 M →
  328 M).
- A generic run at a word that may carry an anchor byte runs the opcode byte the anchor
  saved at that moment (the `run_header` stub asks `anchored_byte`): with the canonical byte
  an anchored `ITER_NEXT` header re-specialised on every step (Interp2: `for x in gen` 723
  instructions per element with the tier against 349 without, w38-linux), and a byte fixed at
  compile time ran a stale quickened handler against a requickened site record (Fuzz2,
  w39–w41-linux: a subclass attribute that newly shadowed the base's kept the old value).

## Default policy revisited (2026-11-18, w26-linux)

**Decision (user, 2026-11-18 04:20; ADR 0166): `--jit=on` and `--baseline=on` are both the
default.** The tier takes the code the JIT declines (the entry trip prefers an entry trace when the JIT is on,
see "The tier with the tracing JIT"), and everything with `--jit=off`. `--jit=off` and
`--baseline=off` stay as explicit switches; `--record` turns the JIT off (its text recorder takes
every trip). The defaults live in `vm::program::parse_command_line`
(`vm::program::TIERS_BY_DEFAULT`: on for arm64 and x86-64, the instruction sets the `jit` crate
has backends for, off elsewhere); `VmConfig::default()` (embedders, unit tests) keeps both off.
Tools and gates name their tiers: `run.py --mode=interp|baseline|jit|tiers|default` (default
`interp`), `bench.py` implementations `nojit`, `baseline`, `jit` and `default`/`x2`; Gates 3–9
and 11 run the interpreter alone, Gate 12's numpy smoke test and subsets run the interpreter, the
JIT alone (subsets) and the defaults. Start-up records nothing: `-c pass` retires 58.69 M
instructions with both tiers on against 58.89 M with both off (w37-linux, best of 3). Verified on
the pair w82-linux (twin w88-linux) + x2-w48 (ADR 0166, "Evidence").

The proposal and measurements that led there:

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

## Default policy (2026-11-18, x2-w20; superseded by "Default policy revisited")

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

## Iteration, generator and exception templates (2026-11-18, w43–w48-linux)

The kernels the tier left flat got the templates their functions lacked (design §17):
`ITER_NEXT_NATIVE` (dict leaves without a publish, `enumerate`/`zip`/`dict.items` rows
written into the loop body's `UNPACK` without a tuple), `isinstance` (`NATIVE_ISINSTANCE`),
the generator resume (`ITER_NEXT_GEN`, `SEND` of an exact generator, `SEND` over a list or
tuple iterator) and suspension (`YIELD` for `ITER_NEXT_GEN`, plain `SEND` and `next()`
resumers, a compile-time slot count), `BUILD_LIST`/`BUILD_TUPLE`, and `EXC_ENTER`/`EXC_LEAVE`/
`EXC_MATCH`. Per element against `--baseline=off` (w45-linux, M instructions / 10 M):
`for x in gen` 348 → 251, `for k, v in d.items()` 205 → 187, `for k in d` 125 → 114,
`isinstance` 246 → 75, `enumerate` 389 → 337, `zip` 484 → 433.

**Exception-handler templates.** Baseline4 measured them under 1% on exceptions_hot while
the kernel's `main` got the "interpret" verdict. Compiled (`--baseline=always`, w45) its
loop ran 9 M `EXC_*` generic steps (3 M each), about 2% of the kernel at the run cost, and
the verdict could not pay for them. With the templates the verdict compiles `main`:
exceptions_hot −7.4% instructions, −11% cycles with the tier alone (w48-linux, was +0.1%).
The decision: the three opcodes have templates; `RERAISE`, `RAISE` and the unwinder stay
generic (they run once per raise, which costs thousands of instructions anyway).

**Hot-code size.** Call templates keep only the exact-function push hot (the `NoSelf` and
bound-method pushes moved to the cold section); a single attribute plan guards with one
compare-and-branch and falls into its hit; the heap-value check is one compare against a pool
constant; the tier-allowed check reads `VmThread::baseline_allowed` from TH directly. deltablue
went from 89.9 to 74.6 hot bytes per instruction word (w45 → w47). Its L1-icache misses stay
1.9× the interpreter's (w48: 356 M against 185 M; json_encode 1.24×), so deltablue's cycles
drop only 3% for 29% fewer instructions: two thirds of the tier's misses are in the runtime
and in the quick-run handler copies a generic run executes (a second copy of every handler
beside the threaded one), and 1.4% of the cycles in `Engine::saved_byte`, the anchored-word
lookup of generic runs at call return addresses. Closing that gap needs the generic runs to
share the threaded handlers' code, not smaller templates.

**`MAKE_FUNCTION` (w52-linux).** deltablue's remaining generic steps were 1.03 M
`MAKE_FUNCTION`s (the `all(genexpr)` generator functions, right after calls, so each also
paid the anchored-word lookup of a generic run at a return address). The template calls
`baseline::make_function` with the instruction published.

**Final table (w54-linux; instructions min of 3, cycles and L1-icache misses min of 9
interleaved runs on a box at load ~110; tier alone against the interpreter):**

| kernel | instructions | cycles | icache misses (on/off) |
|---|---|---|---|
| attr_access | −17.6% | −22.3% | 1.04× |
| binary_trees | −41.9% | −40.9% | 0.79× |
| chaos | −20.9% | −24.2% | 0.37× |
| count_loop | −49.1% | −44.4% | 0.99× |
| deltablue | −28.9% | −20.0% | 1.73× |
| dict_churn | −17.6% | −15.6% | 0.97× |
| exceptions_hot | −7.6% | −5.5% | 1.34× |
| fannkuch | −7.9% | −5.9% | 1.07× |
| fib | −43.9% | −46.6% | 1.00× |
| float_ops | −28.2% | −26.3% | 0.72× |
| generators | −34.1% | −31.4% | 1.50× |
| json_encode | −26.5% | −19.1% | 1.27× |
| list_comprehension | −14.4% | −7.1% | 1.19× |
| method_calls | −30.9% | −31.9% | 1.03× |
| nbody | −22.0% | −13.2% | 1.83× |
| nqueens | −23.9% | −18.5% | 0.82× |
| raytrace | −35.7% | −31.6% | 1.63× |
| richards | −47.9% | −41.2% | 3.14× |
| spectral_norm | −23.1% | −32.6% | 1.34× |
| str_concat | −13.0% | −0.6% | 8.30× |

No kernel is slower in instructions or cycles; the defaults (`--jit=on --baseline=on`)
equal the JIT alone within 0.2% (json_encode 1.1% below it). The floor is the
L1-icache: a generic run executes the quick-run copy of each handler beside the threaded
copy the interpreter uses, so code mixing templates with generic runs (str_concat's
`FORMAT_VALUE`/`BUILD_STR`/string `+`, raytrace's dunder arithmetic, richards) misses up to
4× more and gains in cycles less than in instructions. Removing it means generic runs that
share the threaded handlers (one handler body, the stop check folded into the dispatch),
or templates for those opcodes; neither is part of this ADR. str_concat is the extreme:
its loop is mostly `FORMAT_VALUE`, `BUILD_STR`, `%` and string `+` generic runs, so it gains
13% in instructions and nothing in cycles (8.3× the misses).

**With the JIT (w59–w60-linux).** json_encode lost 4.7% cycles to the JIT alone with both
tiers on (pinned A/B, equal instructions): the tier compiled `quote`, whose loop already ran
as a trace, and every interpreted call (389 k) then went through a tier transition and the
trace entry from a back edge. The compile-or-interpret rule now ignores the instructions of
traced loops (a `JLOOP` at the header) and gives code with a traced loop no entry anchor
(compiled callers still call it through its record): the defaults went to 4.4% below the
JIT alone (2508 against 2622 M cycles, transitions 522 k → 134 k). Method templates now
also take immediate `int`/float receivers (`i.to_bytes()`: 897 → 556 instructions per call
with the tier alone, interpreter 679).

**Final state (w62-linux, arm64 x2-w45).** Instructions with the tier alone against the
interpreter: −8% (exceptions_hot, fannkuch) to −49% (count_loop), generators −33%,
dict_churn −15%, deltablue −29%; cycles lower on every kernel (pinned A/B for the kernels a
loaded box left within noise: fannkuch −6.8%, str_concat −2.2%, nbody −9.4%, chaos −16.9%);
defaults equal the JIT alone within 0.1%. A loop trip of code already compiled is judged by
that loop's own instructions before its header is anchored (a module compiled for its first
comprehension ran every later loop's `LOAD_NAME`/`STORE_NAME` as generic steps: ints_struct
+10% with the defaults, +1.4% now; the rest is the module frame running the remainder of its
body in compiled code). The L1-icache floor above stays open (TODO "Baseline tier:
L1-icache floor").
