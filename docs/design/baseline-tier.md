# Baseline tier: a per-function template compiler

Status: design (step 1). Record: [ADR 0083](../adr/0083-baseline-template-tier.md). Code lives in
`crates/jit/src/baseline/`. This document fixes the machine state, the entry and exit protocols, the
inline-cache scheme and the interfaces with the trace engine and the interpreter. The step-2
implementation follows it.

## 1. Why

The tracing JIT wins on loops whose iterations take the same path. On polymorphic, branchy code it
gains little (`deltablue` ×1.07, `richards` ×1.34 over the interpreter at the time of writing; on
`target/x2-1912` richards with `--jit=on` ranged from 0.15 s to 0.49 s against 0.21 s without it).
`nqueens` and `generators` gain nothing. The interpreter is the floor for such code, and
it is already a good one: threaded `rust-preserve-none` handlers, a fast variant per opcode (D8),
monomorphic and 4-way polymorphic inline caches. What remains is the cost the interpreter cannot
remove: one indirect dispatch per instruction, operand decoding, cache-record addressing, and one
shared conditional branch per opcode that the branch predictor has to serve for every site.

### 1.1 Where the time goes (measured)

Measured on `target/x2-1912 --jit=off` (Apple M4 Max). The sample profiles came from `sample`, run
on a copy of each kernel that calls `main()` 12 times. The dynamic opcode counts came from
`--cache-stats`, whose counting table counts every executed opcode byte (then read from
`CacheStats::executions` with lldb; the report now prints them as `cache-stats op=` lines).

| kernel | bytecodes/run | CPU s | ns/bytecode | handler self time | runtime (objects, gc, helpers) |
|---|---|---|---|---|---|
| richards | 123 M | 0.21 | 1.71 | 73.6 % | 26 % |
| deltablue | 149 M | 0.40 | 2.68 | 41.9 % | 58 % |
| nqueens | 99 M | 0.33 | 3.34 | 48.0 % | 52 % |
| generators | 134 M | 0.37 | 2.76 | 91.1 % | 9 % |

The hot handlers. Self time is the share of the samples, cost is self time divided by executions:

| kernel | handler | self | executions | ns/execution |
|---|---|---|---|---|
| richards | LOAD_ATTR_POLY | 22.8 % | 20.0 M | 2.39 |
| | BR_FALSE / BR_TRUE / BR_CMP_VK | 17.5 % | 25.0 M | 1.23–1.70 |
| | LOAD_ATTR_DICT | 6.5 % | 15.1 M | 0.90 |
| | CALL_METHOD_PY_EXACT + ENTER + RETURN | 8.4 % | 4.7 M calls | 3.8 per call |
| | LOAD_METHOD_FUNC / _POLY | 6.8 % | 9.1 M | 1.16 / 2.78 |
| | STORE_ATTR_DICT, MOVE, JMP | 5.2 % | 16.4 M | 0.6–0.85 |
| deltablue | LOAD_ATTR_POLY / _DICT | 14.1 % | 32.9 M | 2.78 / 1.10 |
| | ITER_NEXT_LIST | 5.6 % | 13.4 M | 1.68 |
| | ENTER | 4.7 % | 7.7 M | 2.45 |
| | LOAD_METHOD_POLY / _FUNC | 6.8 % | 8.7 M | 2.80 / 3.62 |
| | (runtime) `list::reserve`, `frame::leave` (CONT/GEN returns), `CALL_*_NATIVE` | 25 % | | |
| nqueens | BR_CMP_VV (`in`/`not in` on sets, data-dependent) | 28.3 % | 17.0 M | 5.48 |
| | ITER_NEXT_RANGE | 6.9 % | 11.8 M | 1.94 |
| | set lookups (`objects::set::*`) | 25 % | | |
| generators | YIELD / ITER_NEXT_GEN (slot copy, F8) | 61.1 % | 24.9 M each | 5.72 / 3.35 |
| | BR_FALSE | 11.7 % | 13.0 M | 3.33 |

The richards ratios split the time as follows. The polymorphic attribute hit is a 4-entry search
that switches on each entry's form. A BR_* costs 1.2–1.7 ns although its work is a tag compare: the
shared branch inside the handler mispredicts. The dispatch itself is 4 instructions plus an
indirect branch.

### 1.2 Expected gain

The model: per-execution cost of the template that replaces each hot handler (straight-line code,
operands as immediates, per-site branches, IC plans baked in as immediates), against the measured
cost. Template costs are estimates for M4-class cores (0.1–0.2 ns for a load/store move, 0.3–0.5 ns
for a guarded int or attribute fast path, 1.0 ns for a 3–4-way polymorphic chain).

| kernel | saved | interpreter → baseline | speed-up over the interpreter |
|---|---|---|---|
| richards | ≈ 86 ms: POLY 28, branches 25, calls 11, DICT 7.5, methods 8, rest 7 | 0.21 → ≈ 0.125 s | **×1.5–1.8** |
| deltablue | ≈ 105 ms: attribute and method ICs 55, ENTER 15, ITER_NEXT_LIST 13, rest 22 | 0.40 → ≈ 0.30 s | **×1.25–1.4** |
| nqueens | ≈ 48 ms: ITER_NEXT_RANGE 16, the dispatch half of BR_CMP_VV 17, arithmetic 8, rest 7 | 0.33 → ≈ 0.28 s | **×1.1–1.25** |
| generators | ≈ 75 ms: per-site BR_FALSE 30, MODVK/ADDVK 15, dispatch half of YIELD/ITER_NEXT_GEN/SEND 30 | 0.37 → ≈ 0.30 s | **×1.1–1.3** |

The TODO's "floor about ×2" is reachable only where handler time dominates (richards). On deltablue,
nqueens and generators half of the time is runtime work (allocation, set lookups, the generator slot
copy of F8) that a template compiler does not remove. Those belong to the allocation and
typed-storage slices and to a later change of F8. Where traces still win (count loops, numeric
kernels), the trace takes over at the loop header (§9).

## 2. Principles

- **B1 Same frames.** Baseline code keeps the interpreter's frame layout exactly: the header words,
  every register in its slot, `KBASE` and the value stack as in the interpreter. At every
  instruction boundary the state is the interpreter's `(pc, BASE, slots, heap)`, so moving between
  baseline code and the interpreter at any boundary is a jump. There are no snapshots, no deopt
  metadata and no restore.
- **B2 Results land in slots.** Every template writes its results to their slots before the next
  instruction starts. Registers carry values only inside one template, and never across a call.
- **B3 Every instruction compiles.** Each instruction becomes either an inline template or a
  *generic step*: a call of the interpreter's own stepping entry for that one instruction
  (`x2_jit_step`, the trace JIT's `CALLG` helper). A function is therefore always fully compiled,
  correct by construction for every opcode, and templates are an optimisation added one opcode at a
  time.
- **B4 D8 for templates.** An inline fast path makes no visible effect (slot, heap, cache or thread
  write) before its last guard. A failed guard runs the generic step of the same instruction, which
  re-executes it from its first word in the interpreter, the quickening machinery included.
- **B5 Publish before calls.** Before any call that can allocate, raise or run Python, the template
  stores `th.pc` (the instruction start) and `th.base` (D2), so the collector (live tops), the
  unwinder, tracebacks, line numbers and frame objects see a baseline frame exactly as an
  interpreted one.
- **B6 No strong references in code.** Embedded object addresses are used only behind a guard on a
  never-reused version read from a live object (type version, `Function.version`, dict
  `keys_version`), as the interpreter's untraced cache fields are. Code objects with baseline code
  are held by the tier (§12).
- **B7 No native recursion per Python call.** Baseline-to-baseline calls and returns are jumps in
  one native activation. Native frames grow only where the interpreter's do (Rust→Python through
  `vm::call`, F5).

## 3. Code representation

```text
BaselineCode (Rust heap, owned by the tier, one per compiled code object)
  code:      Gc<Code>              held strongly while compiled (§12)
  start:     *const u8             first byte of the function's machine code
  words:     *const Ins            execution copy, word 0
  map:       Box<[u32]>            native offset from `start` per execution-copy word; 0 = no entry
  entry:     EntrySlot             the function-entry anchor slot (§9.1)
  osr:       per-loop-header EntrySlots, created on demand (§9.2)
  hooks:     per-anchor patch sites (prologue and loop-header hooks, §9.3)
  misses:    Cell<u32>             IC slow-path count since compilation (§7.4)
  version:   u8                    recompilations so far
```

- `kbase[-9]` (new K-block header word, `Code::baseline()`/`set_baseline`) holds `&BaselineCode`, or
  null. The transfer routine reads it with one load off `KBASE`. The word is untraced and null in
  `replace`/stand-in copies: a copied code object never inherits machine code.
- `map` is dense: every instruction start of the code has an entry, so the unwinder's handler
  targets, generator resume points, return points and loop headers all have one. A `WIDE` prefix
  maps to its instruction's code; the core word has no entry.
- Machine code lives in the tier's own `McodeArea` (§12), laid out per function as the hot part in
  bytecode order, then the cold part (slow paths, PIC chains, hook stubs).

## 4. Machine state and activations

### 4.1 Pinned registers

| | arm64 | x86-64 |
|---|---|---|
| BASE | x21 | r13 |
| KBASE | x22 | r14 |
| Dispatch table, 0 in trampoline mode | x23 | activation frame |
| TH | x24 | r15 (rdi at handler boundaries) |
| Shared tier block | x19 | rbx |
| Interpreter pointer | x27 | activation frame |

Both entry modes load the interpreter pointer once from TH. On arm64 generic runs restore it
from the activation frame after a handler returns. On x86-64 it stays in that frame so direct
entry does not clobber the caller's `rbp`. Poll, cached recursion limit, eligibility,
and handled exception fields remain thread-relative; the Latin-1 singleton array is
interpreter-relative. Ordinary C helper calls preserve the pinned registers.

### 4.2 Activations

An *activation* is one native entry into baseline code. It has a native frame (96 bytes on arm64, 72 on x86-64) saving the tier and handler state and lasts until the code
leaves to the interpreter. Calls, returns, unwinding and generator switches between compiled
functions stay inside one activation (B7).

- **Direct entry** (threaded driver): the anchor handler tail-calls the slot's `direct` entry with
  the handler registers, as for traces (`jit_api::claim`, docs/contracts/jit.md §10.7). The
  baseline direct stub pushes the native frame, raises the tier's `running` count and jumps to
  `slot.mcode`. The driver's return address stays in the frame, so an exit word is returned with
  `ret`.
- **Trampoline entry** (`--driver=match`, `JitEngine::enter`, the trace engine's timed entries):
  `x2_baseline_enter(th, pc, base) -> u64` (C ABI, per ISA, in `baseline/entry.rs`) saves the
  callee-saved registers, sets x23 = 0 and jumps to `map[pc]`. Exits return
  `EXIT_CONTINUE`/`EXIT_RAISE`/a driver word through it.

### 4.3 Exits

All exits go through two per-area stubs:

- **`exit_continue`** (state at the published or register boundary `pc`, BASE). In direct mode it
  restores `lr`, lowers `running`, loads the instruction, sets `x20 = pc + 1`, `x25 = ins`,
  `x22 = kbase_of(BASE)` and branches to `dispatch[op]`: the interpreter continues with the
  thread's current table, so a recording or tracing table installed in place is honoured. In
  trampoline mode it publishes `(pc, BASE)` and returns `EXIT_CONTINUE`.
- **`exit_word`** (a driver exit word: a value returned out of an `ENTRY` frame, `ERR`, or a trace's
  `EXIT_RAISE`/value word). In direct mode it tail-calls `vm::jit_api::jit_resume` with the word in
  place of `pc`, which handles Resume, Raise and Exit exactly as after a trace. In trampoline mode
  it returns the word.

## 5. Templates

### 5.1 Classes

1. **Inline** (no call on the fast path): `MOVE`, `LOAD_CONST`, `LOAD_SMALLINT`, `LOAD_NONE`,
   `LOAD_BOOL`, `LOAD_COMMON_CONST`, `CLEAR`, `JMP`, `BR_TRUE`/`BR_FALSE` (bool, None, int; other
   values take the generic step), `BR_CMP_VV`/`_VK` (int×int, float×float, `IS`/`IS_NOT`; the
   comparison id is a compile-time constant, so the `MASK[id]` test of bytecode.md folds into one
   conditional branch per site), `NOT`, `IS`/`IS_NOT`, int and float `ADD`/`SUB`/`MUL` in the VV,
   VK, KV and in-place forms (V4 overflow check), `ITER_NEXT_RANGE`, `ITER_NEXT_LIST`,
   `GET_ITEM_LIST_INT`, `GET_ITEM_TUPLE_INT`, `SET_ITEM_LIST_INT`, `RETURN`/`RETURN_NONE` (PY and ENTRY frames
   without a frame object; §8.2), `ENTER`.
2. **Inline cache** (§7): `LOAD_ATTR_SLOT`, `_DICT`, `_CLASS`, `_POLY`, `STORE_ATTR_SLOT`, `_DICT`,
   `LOAD_METHOD_FUNC`, `_POLY`, `LOAD_GLOBAL_CACHED`.
3. **Calls** (§8): `CALL_PY_EXACT`, `CALL_METHOD_PY_EXACT` inline. Every other call form takes the
   generic step and then the transfer.
4. **Generic step**: everything else, including every canonical (unquickened or despecialised)
   form, `WIDE`, native calls, allocation, exceptions, `YIELD`/`SEND`/`RESUME`, imports.

A generic step is:

```text
    add  x2, x22, #pc_offset        ; pc = KBASE + constant: the execution copy follows the K block
    mov  x0, x24 ; mov x1, x21 (arm64 order: th, pc, base)
    bl   x2_baseline_step          ; = x2_jit_step, then the tier's mode check
    cbnz x0, transfer_or_exit       ; 0: completed, next boundary is the fall-through in this frame
```

`x2_baseline_step(th, pc, base)` (tier, Rust) calls `vm::jit_api::x2_jit_step` and returns 0
when the step exited with `STEP_EXIT`, `th.base == base`, `th.pc` is the fall-through and the tier
still allows baseline code. Otherwise it returns 1 (transfer to the published boundary, §8.3) or
the driver word ORed with a tag (exit). Every mode change (tracing on, a recording start, a flush
request) therefore takes effect at the next boundary after the helper that caused it.

### 5.2 Slow paths

Each inline template that can fail has a cold stub: it publishes nothing itself (the generic step
publishes), runs the generic step of its own instruction and branches back to the next
instruction's code, or to the transfer. Cold stubs raise `BaselineCode.misses` (§7.4).

Cold work that does not depend on the site lives once in the shared runtime block (`Cold`):
`Bigint` and `Concat` take the instruction's address and the destination's frame offset in fixed
registers, check the tags, publish, call `js::bigint_binop` / `js::concat`, store the result and
return a status (continue, generic step, tier switched off; a raise leaves through the function's
one `EXIT_RAISE` label); `IcMiss` and `Misses` count misses and ask for a recompile at
`RECOMPILE_MISSES`, and are always followed by a generic step that reloads all state. A site keeps
only its operand set-up and the status dispatch. The stubs clobber x0–x5, x9–x11, x16, x17 and LR
on arm64; rax, rcx, rdx, rsi, rdi and r8–r11 on x86-64.

### 5.3 Back edges, polls and hot counters

A taken backward jump (`JMP`, `BR_*`, `ITER_NEXT*`) does what `slow::poll_after!` does: it loads
the loop header's counter (`kbase[-7]`, mask `kbase[-8]`; the slot index is a compile-time constant
per header), and with one branch tests `counter == 1 || th.poll != 0` **before** the
instruction's effect. When neither holds it stores `counter - 1` and jumps. Otherwise the cold
path runs the generic step of the back-edge instruction. The interpreter then ticks, trips and
services the poll (GC request, signals, async exceptions, collector queues) with its own code, so
counters, trips and safepoints behave exactly as interpreted. `ENTER` ticks the entry counter the
same way (`kbase[-8]` bits 32..48).

## 6. ENTER and frames

The full entry (baseline→baseline calls) runs `ENTER`'s work inline: a stack check
`BASE + framesize <= th.stack_end` (generic step otherwise, which raises), the high-water mark
(`note_top`), `UNBOUND` stores to slots `clear_start..nlocals` (unrolled up to 8, then a loop), and
the entry-counter tick. Anchor entries (`claim` with `slot.entry`) already did `ENTER`'s work
(`jit_api::enter_frame`) and enter at instruction 1, as a function-entry trace does. The prologue
starts with the patchable trace hook (§9.3).

## 7. Inline caches

### 7.1 From the quickened state

Compilation reads the execution copy's current byte at each site and the site's record in the
code's cache arrays (`kbase[-5..-1]`), and bakes the plan in as immediates:

- `LOAD_ATTR_DICT`: version V, inline index i →
  `ldr obj; heap-tag check; ldr type; ldr w version; cmp V; b.ne pic; ldr value, [obj + inline(i)];
  cmp UNBOUND; b.eq slow; str value`.
- `LOAD_ATTR_SLOT`: the same with the field offset (`INSTANCE_FIELDS` plans only; other families take
  the generic step).
- `LOAD_ATTR_CLASS` / `LOAD_METHOD_FUNC`: V plus the `NoDict` shadow check, then store the cached
  value (an immediate: B6, the version proves it alive). `LOAD_METHOD` also writes `R[A+2]` (F6).
  The shadow check reads the `__dict__` field in place: after an `Instance`'s inline capacity, or,
  for a builtin subclass instance (`dict`, `int`, `str`, `list`, `tuple`, `bytes`, `set`, an
  exception …), at the first `objects::instance::KNOWN_FIELDS` formula whose family (`hdr.kind`)
  and pinned word match, computed from the object's length word
  (`round_up(base + (count << shift), 8) + extra`). A representation no formula covers (a compact
  dict, a wide int, a prefix-backed str) takes the slow path. A native payload's fields follow its
  content size, read from its static operations table.
- `JS_GET_PROP` / `JS_LOAD_METHOD` with a single `TypedMember` way (a typed array or subclass
  instance's method or `length`/`byteLength`/`byteOffset`): the class version, the view flags (no
  replaced `[[Prototype]]`; a fixed, initialized view for metadata), an unset `__dict__` field or
  expando store, the kind prototype's keys version and parent link, then the pinned method staged
  with the receiver, or the live view field when the view lies inside its buffer.
- `JS_GET_PROP` / `JS_LOAD_METHOD` with a single `ArrayMember` way (an instance of a JS class
  extending `Array`): the class version, the header's own-properties flag clear, then the member of
  the class views (a constant) or the value in its `Array.prototype` slot under that dict's keys
  version (a method must still be the trained one, whose receiver binding was decided at compile
  time).
- `_POLY`: the `PolyAttr` entries become a compare chain on the loaded version, each arm its own
  baked plan (no per-entry form switch, no loop).
- `STORE_ATTR_DICT`/`_SLOT`: guard, store, then the inline `WATCH` barrier on the owner
  (`ldrb w, [obj, #8]; tbnz w, #0, barrier_stub`; x86-64 `test byte [obj+8], 1; jnz`), whose stub
  calls `helpers::BARRIER` (gc.md §(b)).
- `LOAD_GLOBAL_CACHED`: `ldr func(BASE[-2]); ldr globals; ldr keys_version; cmp G` (and the
  builtins dict's version when the name lives there), then a load through the baked entry-value
  address (`GlobalCache::slot`). Versions are globally unique, so a match proves the same live dict
  and layout even when one code object runs with several globals.

### 7.2 Soundness

Type versions and dict keys versions are never reused, and a plan is a function of (version,
name). A stale immediate can only miss, never pass wrongly, so baked plans need no invalidation.
This is the trace JIT's guard argument (docs/contracts/jit.md §4) and the interpreter's untraced
`cached` rule.

### 7.3 Misses

A miss runs the generic step: the interpreter runs the instruction as quickened, misses, counts it
(`quicken::miss`), re-specialises or reverts the site, and the step completes. Under
`--deopt-stress` every IC template is compiled with a call of the tier's coin (`VmThread`'s seeded
`deopt_coin`) before its guard. Heads take the slow path, so both paths are exercised mid-stream,
as the `STRESS` table does for quickened bytes.

### 7.4 Recompilation

When `misses` passes `RECOMPILE_MISSES` (1024) since the last compilation, or
`RECOMPILE_MISSES_PER_WORD` (8) per canonical word of a bigger function (the counter starts that
far below the threshold the templates check: a recompilation costs about the function's size),
the next slow path asks the tier to recompile the function from the current quickened state,
provided a site's execution-copy byte quickened to another form since. The new code replaces `kbase[-9]`, the anchor slots are re-pointed, and
the slow path leaves through the transfer, which picks up the new code at the next boundary. Old
code stays in the area until the next flush. Native return addresses into it can exist only in
helper calls of outer activations, which return into it safely. After 3 recompilations, sites that
keep missing are compiled as generic steps.

## 8. Calls, returns and transfers

### 8.1 Direct calls

`CALL_PY_EXACT` and `CALL_METHOD_PY_EXACT` follow the call cache: a guard on the live callee
(identity, then the `Function.version` read from it), the `NoSelf` shift of F6, `push_depth` inline
(`th.depth < th.recursion_limit`, else the generic step, which raises `RecursionError` in the
caller exactly as the interpreter does), the four header words of `enter_py` (caller base, `ret` =
the bytecode pc after the call with kind PY, func, info), then `BASE += window` and `KBASE =` the
callee's kbase. Then it jumps to the callee's full baseline entry when the callee code's
`kbase[-9]` is set (loaded at run time, so callees compiled or flushed later are picked up), else to
`exit_continue` at the callee's word 0. In the interpreter that word runs `ENTER` or the callee's
anchor. Argument binding beyond `fast_arity` stays in the binder (generic step).

On arm64 the jump to the callee is a `bl` whose link value is discarded. `RETURN` later computes
its target from the map and leaves with `ret xT`, so the return-address predictor's top entry (the
instruction after the `bl`) predicts it. An exit to the interpreter in between costs one
misprediction later. x86-64 uses `jmp`.

### 8.2 Returns

`RETURN` from a PY frame (kind bits of `BASE[-3]` = 0) inline: `pop_depth`, write the value to
`caller[ret_dst]`, `BASE = caller`, `pc = ret`, `KBASE = kbase_of(caller)`, frame-object flag check
(`INFO_FRAME_OBJECT` → generic step), then the transfer. An `ENTRY` without a frame object
pops the depth and leaves the activation with the boxed result as the driver exit word.
An unmaterialized constructor continuation returns the instance kept at `BASE[-5]`:
`CONT_INIT` requires a `None` result; JavaScript `new` (`CONT_JS_NEW`) takes this path for
`RETURN_NONE`. Its explicit `RETURN` goes through the VM, where a returned object replaces
the instance. The template checks the full extended id, not just its low nibble (also used
by `CONT_EMIT`). Both constructor frame kinds set `INFO_FRAME_OBJECT` when materialized,
so a compiled return leaves the frame intact for the VM to preserve its locals and `f_back`.
Unsupported continuations and generator returns also take the generic step.

On ordinary threaded dispatch a native caller at `JENTER` claims the installed slot and
uses its C ABI. A declined slot, tracing, counting or an instrumented entry handler keeps
the regular activation. A trace exit to an uninstrumented native `RETURN` can return its
restored value slot directly; other exits resume or unwind at the published instruction.

### 8.3 The transfer

The single place where control moves to another frame or to an unknown pc of the same frame
(after calls, returns, the unwinder, generator resumes and yields, and trace exits):

```text
transfer(pc, BASE):
  KBASE = kbase_of(BASE)                ; func(BASE[-2]).kbase
  bc = KBASE[-9]                        ; null: no baseline code
  if bc == 0 or !tier.allowed: exit_continue(pc)
  off = bc.map[(pc - bc.words) / 4]     ; 0: no entry
  if off == 0: exit_continue(pc)
  jump bc.start + off                   ; arm64: `ret xT` after a `bl` call, else `br`
```

About 10 instructions and one indirect branch, the same work as the interpreter's `RETURN` plus
dispatch. `tier.allowed` is a byte at `[x19]`, cleared while the trace engine records, while
tracing or monitoring is active and while a flush is pending.

## 9. Entry, OSR and tier-up

### 9.1 Function entry

When a code object's entry counter trips (`--baseline-hotfunc`, default 100, or 512 for a
two-tier JavaScript/TypeScript CLI target per jit.md §10.1; the counter's
threshold while baseline is on), the engine compiles it and installs `BaselineCode.entry` as the
code's function-entry anchor: `JENTER` patched over `ENTER` with the existing `patch_anchor`, and
the slot with `direct` = the baseline direct stub, `enter` = `x2_baseline_enter`, `entry = true`,
`frames = 0`, `extent = framesize + 4`, `untimed = u32::MAX`. Interpreted callers enter through
the anchor (`claim` does the room and depth checks and `ENTER`'s work). Compiled callers jump
directly (§8.1). The function that tripped continues in the interpreter until its next loop trip
or call. `--baseline=always` compiles every materialised code object at its first `ENTER` by default.
An explicit `--baseline-hotfunc=N` delays those trips until the `N`th entry without enabling
the compile-or-interpret cost gate. This separates hot-set size from the admission verdict.
A full machine-code area is retired on the next baseline trip, using the same
unpatch-before-release protocol as an explicit flush. Parked and running activations
keep the old code alive. Evicted function entries rearm, so cold startup code cannot
permanently strand a hotter working set beyond the configured cap. A single oversized
body (over half the area) does not evict the rest merely for failing to fit.

### 9.2 OSR at loop headers

A frame already running interpreted code (a module body, a `main()` that was called once) moves to
baseline code at a loop trip. When the engine does not start a recording at the trip (tracing off,
the loop penalised or blacklisted, or the tier prefers it, §9.4), it compiles the function if
needed and installs a `JLOOP` anchor at the header whose slot (`entry = false`) points at
`map[header]`. The next arrival at the header enters baseline code. By B1 this needs no state
conversion. In the other direction, any boundary can leave (`exit_continue`).

### 9.3 Traces inside baseline code

With both tiers on, the first hot function entry or hot loop installs the method's
baseline floor. A body-entry anchor at word 1 leaves `ENTER` free to tick the trace
threshold, and an existing trace at word 1 keeps priority. Compiled callers enter the
baseline prologue, which checks the code object's **live entry-trace slot** before
clearing the frame. Back edges check the header byte for `JLOOP`. A declined trace
continues in the baseline template; a completed trace transfers using its restored PC
and base, including when it exited into an inlined callee or its caller.

A baseline body/OSR/return slot uses `JBASE`: the interpreter enters the floor there,
whereas a compiled transfer simply follows its PC map. Arming a stitch replaces
that byte (and clears the baseline fast slot) with `JSTITCH`. Compiled returns,
call fall-through and generic runs hand a stitch back to the driver's anchor:
arrivals train the continuation and then enter its trace. A side recording can start
at a floor-only PC; the floor is not a trace link target.

A trace entered from the interpreter can also resume baseline code at a non-anchor
instruction. After materialization the driver looks up the *current* baseline record and
PC map, not a native return address saved before a possible recompile or flush. No
`ENTER` work is repeated. An existing anchor, instrumentation, a pending CPU sample,
stress, missing map entry or insufficient stack room preserves interpreter dispatch.
`--jit-dump=trace` reports actual entries into traces from baseline code and resumes of a
baseline PC map from trace exits.

### 9.4 Policy

- Baseline compilation is cheap: one pass over the bytecode, about 10–20 machine words per
  instruction, budget ≤ 100 ns per instruction. Everything hot gets it.
- Loops still trip their counters in baseline code (§5.3), so the trace engine keeps recording hot
  loops as before. A recording runs in the interpreter (§10.3). When the trace is installed,
  baseline code enters it at the header hook.
- When a trace takes side exits on a large share of its entries and links no side traces for them
  (the polymorphic case), the engine retires and blacklists it, because baseline code is the floor
  it would otherwise fall back to. The engine (`engine.rs`) sets the thresholds from measurements on
  richards/deltablue/chaos/raytrace in step 2.
- `--baseline=off`, `on` (the command line's default since Nov 18, ADR 0083), `always`;
  `--baseline-hotfunc=N`; `--baseline-maxmcode=MiB` (default 16); `--baseline-stress` (§13).
  Baseline is forced off with
  `--step-reenter`, `--record` and `--cache-stats` (those count or step every interpreted
  instruction). It works with `--jit=off`: the engine is then registered with tracing disabled.

## 10. Exceptions, tracing, recording

### 10.1 Exceptions, tracebacks, line numbers

Inline fast paths never raise. Every raising path is a generic step, so the exception is created
and unwound by the interpreter's own code (`settle` inside the step) from the published pc. The
step returns with the handler's boundary published (transfer: the handler pc has a map entry), or
with `ERR` from an `ENTRY` frame (`exit_word`). Tracebacks are `(code, pc)` pairs taken from the
published pc and the frames' `ret` words, which are bytecode pcs exactly as in the interpreter.
Line numbers come from the position table at those pcs. Frame objects (PEP 667) read and write
slots, which hold the current values at every boundary (B2).

### 10.2 `sys.settrace`, `sys.setprofile`, `sys.monitoring`

Switching tracing on happens inside a helper (a native call). `set_tracing` refreshes the dispatch
table and calls `JitEngine::inhibit`, which clears `tier.allowed`. The helper's step then returns
non-zero, the transfer sees `allowed == 0`, and `exit_continue` dispatches the next instruction
through the `TRACING` table, before anything else runs. Anchors do not enter while the `TRACING`
or `STEPPING` table is installed. Compiled frames lower on the stack resume through the transfer,
which also checks `allowed`. `resume` sets it again.

### 10.3 The trace recorder

The recorder must see every bytecode, so recordings run in the interpreter. The recording starts
inside the trip's helper (the back-edge generic step). The engine clears `tier.allowed` when its
recorder starts and sets it when it finishes or aborts. The back edge's step returns non-zero, and
`exit_continue` dispatches the loop header through the `RECORDING` table. Calls made while
recording hit `JENTER` anchors, which the `RECORDING` table runs as their saved instruction, so
callees are recorded inline as today. An anchor whose slot belongs to the baseline tier is not a
trace: the recorder treats it as an ordinary instruction (like an armed stitch anchor) and does not
close or link the recording there.

## 11. Generators and coroutines

A generator's frame is a `GEN` frame on the value stack with the interpreter layout (F8), so its
compiled code is the same kind of code. Resume points (the instruction after each `YIELD`, a
re-executed `SEND`, the handler targets of `throw`) are instruction starts and have map entries.
The common resumes and suspensions (`ITER_NEXT_GEN`, `SEND`, `YIELD`) are templates (§17,
"Generator code"): they copy the slots (a suspension with a compile-time count), push or pop
the `GEN` frame, and the transfer continues in the generator's or the consumer's compiled code.
The other cases take the generic step: the interpreter does the same and publishes the next
boundary.

## 12. Code lifetime, budget, flushing

- Each tier owns a separate `McodeArea` (`--baseline-maxmcode`, default 16 MiB). It is
  bump-allocated like the trace area and never shares branches with it (calls between them are
  absolute). Separate lifetimes are the reason: a trace flush must not discard baseline code, and
  the reverse.
- Size: richards has 25 code objects and 525 instructions, deltablue 31 and 692. At about 64
  bytes per instruction (hot template plus cold stub) that is under 50 KB. A function above 16 K
  instructions is not compiled.
- Capacity eviction: on pressure, score contiguous batches of whole functions by the number
  of new interpreter slot claims since the previous sweep. Retire the least active batch
  large enough for the failed body and at least one eighth of the budget. Only its anchors
  and records are unlinked; their bytes (including obsolete versions) can be overwritten
  once all running and parked activations have left. Other bodies and runtime stubs stay put.
- Explicit engine flush: it clears every `kbase[-9]`, unpatches the tier's
  anchors and frees the area, but only when no activation is running (`running == 0`). While one
  runs, the flush is pending: `allowed` is cleared, so every activation leaves at its next
  transfer or helper, and the last exit flushes (the engine's `flush_pending`/`release_pending`
  pattern). Hot functions are compiled again at their next trips.
- Roots: the tier reports its compiled `Code` objects as strong roots (as the trace engine keeps
  the code objects traces start in) and releases them at a flush. Code holds no other heap
  reference (B6).

## 13. Testing

- **Corpus with the tier forced on**: every corpus mode (`--driver=threaded|match`, `--gc-stress`,
  `--gc-verify`, `--no-quicken`, `--deopt-stress` with several `--deopt-seed`s, `--jit=on`,
  `--jit-stress`) with `--baseline=always`. `corpus/tools/run.py` gets `--baseline on|off|always`
  and `--baseline-stress`. Output must match the oracle byte for byte.
- **`--baseline-stress`**: at every transfer and every back edge the tier's seeded coin decides
  between baseline code and `exit_continue`, and OSR anchors are installed at every loop header at
  its first trip. Frames therefore move in and out at every kind of boundary (call, return,
  unwind, resume, yield, back edge). Run with `--baseline=always` and in every corpus mode.
- **All-generic build check**: `X2_BASELINE_TEMPLATES=0` (the tier's test switch, read once)
  compiles every instruction as a generic step. The corpus must pass in it too, which separates
  bugs in the activation and transfer machinery from template bugs.
- **Unit tests** (`crates/jit/tests/baseline.rs`): per template, a program run under
  `--baseline=always` with values at the edges (int overflow at ±2^46, float NaN and signed zero
  comparisons, `UNBOUND` attribute slots, polymorphic receivers past `POLY_WAYS`, class mutation
  between calls (version change), recursion limit reached in compiled code, `KeyboardInterrupt`
  through `th.poll` in a compiled loop, generator `throw`/`close` into compiled generators,
  `sys.settrace` switched on and off inside a compiled function, a recording started from compiled
  code, an area flush while activations run (tiny `--baseline-maxmcode`), `exec` of one code
  object with two globals dicts). The map and code layout get golden tests per ISA.
- **x86-64**: the same corpus runs under `arch -x86_64` with `target/…-x64`.
- **Measures**: `python3 target/hw.py --x2 <bin> richards deltablue nqueens generators` and
  `corpus/tools/micro.py --impls oracle,nojit,jit` with `--baseline=on`, against §1.2. Also compile
  time per instruction and code bytes per instruction (`--jit-dump`-style stats line).

## 14. Risks

- **Polymorphic sites stay polymorphic.** A 4-way chain still mispredicts when the receiver type
  at a site alternates without a pattern. The richards estimate assumes the predictor learns the
  per-site sequence. If it does not, the POLY saving halves and richards lands near ×1.4.
- **Runtime-bound kernels.** deltablue, nqueens and generators spend about half their time outside
  handlers. The tier alone does not reach the ×2 floor there.
- **Mode-change latency.** Correctness under tracing and recording depends on every mode change
  happening inside a helper that returns through the step check. A path that changes modes
  without a helper (a signal handler setting `sys.settrace`: it runs at a poll, which is a
  generic step) must be audited. The stress runs exercise it.
- **Anchor arbitration** between baseline slots and traces at the same `ENTER` or header lives in
  the engine (`engine.rs`). A mistake there shows up as wrong trips or recordings. Tests: the jit corpus
  modes with `--baseline=on`.
- **Recompile churn** on sites that flip between forms: bounded by the recompile limit (3).
- **Code size on large programs** under `--baseline=always` (stdlib start-up): measured in step 2.
  When start-up compile time shows, `always` compiles at the second entry.
- **x86-64 and Rosetta**: the trampoline and direct-stub conventions must match `rust-preserve-none`
  on both ISAs. They are read from the existing `entry/{arm64,x64}.rs`, and the first x64 run
  confirms them.

## 15. Interfaces

### JIT engine (`engine.rs`, see ADR 0083)

- E1 `Engine` owns `Option<baseline::Tier>`. `install_with` registers an engine when
  `config.jit || config.baseline != Off`. With `--jit=off`, trips never record.
- E2 `entry_trip`: compile if absent, then install the tier's entry slot as the function-entry
  anchor. A later function-entry trace is linked through `tier.link_trace(code, 0, slot)` instead
  of replacing the baseline anchor.
- E3 `loop_trip`: when not recording, install a `JLOOP` anchor with `tier.osr_slot(code, header)`.
  A trace installed at a header of compiled code takes the anchor and calls `tier.link_trace`; its
  removal calls `tier.unlink_trace`.
- E4 `enter` on a baseline slot calls `tier.enter(th, pc, base)`.
- E5 `inhibit`/`resume`, recorder start/finish/abort: `tier.set_allowed`.
- E6 `report_roots` → `tier.report_roots`; `flush`/`release_pending` → `tier.flush` (deferred
  while `running > 0`).
- E7 The tier has its own `McodeArea`.
- E8 The retire-on-exit-ratio policy (§9.4); settled in the engine when the measurements exist.

The engine's conditions:
- `Tier` sits behind one `Option` field. `Engine::enter`'s trace path is untouched when it is
  `None`.
- Anchor bookkeeping stays in the engine's one table (`state.anchors`, `patch_anchor`/
  `unpatch_anchor`, `forget_anchor`, `anchor_cache`), with an entry kind `Trace(id) | Baseline`
  instead of a parallel map, so `retire`/`flush`/`decline_once` see one table. When a trace that
  replaced a baseline anchor goes away, its unpatch restores the baseline slot, not the saved byte.
- The structural progress rule holds: an exit that resumes at its tree's root anchor declines
  the next entry there once. A baseline OSR entry at that header does not count as running the
  instruction.
- Baseline's return words are the `EXIT_*` words. `NOT_ENTERED` means the interpreter runs the
  instruction.
- E5 hooks sit where `inhibited` flips and where recordings start and end (`ended_recording`).
  E6 flushes at `free_code` with the `running`/`flush_pending` pattern.
- `--jit-stress` stays deterministic: no decision depends on an address.
- The baseline work makes these hooks itself, as small additive edits in `engine.rs`.

### Recorder (`record/*`)

- An anchor with a baseline slot is recorded as its saved instruction (§10.3).

### VM crate (`crates/vm/src/*`; the baseline work makes these changes)

- `code.rs`: `kbase[-9]` header word, `Code::baseline`/`set_baseline`, `KBASE_BASELINE_SLOT`. It
  is untraced and null in replaced and stand-in copies.
- `state.rs`/`program.rs`: `VmConfig::{baseline, baseline_hotfunc, baseline_stress,
  baseline_maxmcode}`, the flags and help lines, and the forced-off combinations. A `pub` access
  to the deopt coin for the tier. `hot::rearm` uses `baseline_hotfunc` for entry counters while
  baseline is on. A case in `vm/tests/program.rs`.

### Assembler and frame roots

- None. Baseline frames are interpreter frames, so `report_stack` is unchanged. The tier uses the
  `emit::{arm64,x64}` encoders read-only and nothing from `asm/*`.

### Corpus tools

- `run.py --baseline on|off|always`, `--baseline-stress`.

## 16. Implementation order (step 2)

1. The `kbase[-9]` word and the config flags. `baseline/{mod,area,entry,map}.rs`: the area, the
   direct and trampoline entries, the exits, the transfer, and every instruction as a generic
   step. Engine hooks E1, E2, E4–E6. Then the corpus under `--baseline=always` and
   `--baseline-stress` in all modes. This proves B1 to B3.
2. Inline templates by profile weight: branches and compares, moves and constants, int and float
   arithmetic, back edges with counters, `ENTER`/`RETURN`, direct calls.
3. IC templates: DICT/SLOT/CLASS, then POLY chains and methods, globals, stores with the barrier;
   misses and recompilation.
4. OSR anchors (E3), trace hooks (§9.3), the trace retire policy in the engine.
5. x86-64 backend of each template; the corpus under `arch -x86_64`.
6. Measure against §1.2. Enable `--baseline=on` by default only when every mode passes and no
   kernel regresses.

## 17. As built (arm64)

Where the implementation (crates/jit/src/baseline/) refines the design above:

- **Generic runs.** A run of consecutive instructions without a template goes to the
  interpreter in one call. The compiler emits ARM64 templates once, deferring generic
  entries and misses to the cold section until the *stop* word after each run is known.
  Shared runtime stubs dispatch run outcomes and frame returns. The cold
  sequence (`Compiler::quick_step`) calls the first instruction's handler from
  `vm::jit_api::quick_run_table()` (`dispatch::QUICK_RUN`) with the interpreter's own
  registers and the stop address in the `dispatch` argument. Each quick-run handler runs its
  instruction (fast variant, generic variant on a bail, the pending poll, the unwinder) and
  tail-calls the next one while control stays in the run: same frame, pc at or after its own
  second word and before the stop, `VmThread::baseline_allowed` still set. Otherwise it
  publishes the boundary and returns `STEP_EXIT` (or the driver word). Back in machine code
  the tier's registers come back from the activation frame. A handler that reaches the stop
  in the same frame with the tier allowed returns `RUN_STOP` without publishing (one `cmn`
  in machine code continues at the stop); anything else publishes and returns `STEP_EXIT`
  (the transfer) or a driver word. Every
  generic instruction keeps its own entry (a run started at it, for transfers into the
  middle of a run), followed by a branch to the stop. A template's slow path runs its
  instruction together with the generic run that follows it. Anchor bytes inside a run run
  their saved instruction (`run_anchor`). `jit::baseline::step`, the Rust form
  (`x2_jit_step` plus the checks), runs one instruction at a time and only under
  `--baseline-stress`, where it flips the stress coin.
- **Miss counting in runs.** Canonical quickenable instructions count their executions as
  inline-cache misses. A run entry adds the number of such instructions from it to the stop
  (a constant), and crossing `RECOMPILE_MISSES` calls `recompile` before the instruction runs.
- **Refusal rule.** A code object stays interpreted unless its templates save more than its
  generic runs cost: `runs × RUN_COST + further run instructions × RUN_STEP_COST (+
  TRANSITION_COST) < templates × TEMPLATE_GAIN (+ TRANSITION_COST)` (22, 10, 60, 6 machine
  instructions; kernel-level costs measured on x2-w17, where a generic instruction cost 31
  more than interpreted on dict_churn and about 45 on deltablue, against 12 per run on a
  micro loop, less the 9 that `RUN_STOP` saves). A tie stays interpreted. A `RERAISE` counts
  as no generic step (it runs only while an exception propagates; the restore code of every
  inlined comprehension ends with one); other handler code counts (exceptions_hot runs its
  handlers on every iteration). A loop trip (OSR) counts only the loops
  around the tripping header (all instructions when there are none; other loops may not
  have run yet, so their sites are canonical), and its refusal holds for that header only.
  A loop trip of code already compiled (for another loop or its entry) is judged the same
  way before its header gets an anchor, from the record's generic instructions
  (`Record::generic`): a module body compiled for its first comprehension no longer runs
  every later loop's `LOAD_NAME`/`STORE_NAME` as generic steps (ints_struct with the JIT
  on: +10% on w60-linux).
  An entry trip counts every instruction, because a frequently called function runs its
  set-up code on every call (x2-w15/16 compiled deltablue's small comprehension functions
  by their loops: +11.3%). Neither counts the instructions of a loop whose header carries a
  trace's anchor (`JLOOP`): they run in the trace whatever tier the function runs in. Code
  with such a loop is not compiled for an interpreted caller at all: the interpreter enters
  the trace at the loop header's anchor directly, while compiled code would add a tier
  transition and a trace entry from its back edge per call (json_encode's `quote` with the
  JIT on: 389 k transitions per run, +4.7% cycles at equal instructions on w54-linux); a
  compiled caller's entry trip still compiles it. When the caller of
  the tripping entry runs interpreted, every
  call pays `TRANSITION_COST` (the anchor's claim and activation frame, the return's transfer
  and `exit_continue`) on the cost side; when the caller is compiled, staying interpreted
  would cost the caller that much per call, so it counts on the saving side (the callees of
  compiled functions are compiled eagerly). An `ENTRY` from native code has neither debit
  nor credit: either tier is entered as a new driver activation. A refusal that only the caller's tier caused is
  not remembered: the code's entry counter restarts at `RETRY_ENTRIES` (1024), and trips from
  interpreted callers refuse it again without compiling (`State::deferred`) until one comes
  from a compiled caller. A code object compiled by a loop trip anchors its entry for an
  interpreted caller only when its whole-code verdict (`Record::entry_verdict`) also pays the
  transition. A generator frame resumed from Rust (`INFO_NATIVE_RESUMER`: `next()`, `all`,
  `sum`) counts as an interpreted caller (deltablue's `all(v.stay for v in inputs)` entered
  1 M short generators through the anchor). `--baseline=always` ignores the rule. `--jit-dump=trace` prints
  `[baseline] compile|interpret NAME: …, cost C+T, saving S+T, generic […]`.
- **No anchor in front of a generic `YIELD`.** A coroutine's or async generator's `YIELD` has
  no template, so a loop header or re-entry point whose straight-line path reaches one within
  eight instructions (the header of a loop around an `await`, the return point of the call
  before one; in JS a `SEND` counts, its promise always suspends) gets no OSR slot
  (`yields_at_once`, ADR 0196): entering there paid two transitions per resumption for a few
  instructions (async_generator: 1 M entries and exits). Such loops stay interpreted (not under `--baseline=always`); a sync
  generator's `YIELD` keeps its template, so its anchors are unaffected.
- **Hot counters without tracing.** With `--jit=off` the engine parks (`u16::MAX`) the entry
  counter of a code object whose entry is already the tier's anchor and the loop counter of a
  header the tier anchored or refused: their trips would only cost compiled and interpreted
  code a service call every few hundred passes (+0.1% on generators and dict_churn,
  x2-w23).
- **Re-entry after calls.** A compiled function that calls an interpreted one would continue
  interpreted after the return. After compiling or recompiling a code object the engine
  anchors the tier's entry slots (`osr_slot`, a stitch byte like the OSR anchors) at the
  return address of every call instruction (`CALL`, `CALL_KW`, `CALL_METHOD`, `CALL_EX` and
  their forms) whose instruction has a template (`Tier::reentry_points`,
  `Engine::baseline_reentry`): the interpreter's `RETURN` dispatches that word and the anchor
  enters the caller's machine code there, publishing the boundary as `claim` does. A return
  address whose instruction is a generic step gets no anchor (a generic run reaching it would
  look up the saved byte); a run that starts at an anchored return address after a
  recompilation runs the canonical word, as at loop headers. deltablue's tier switches went
  from 2.16 M to 0.44 M (x2-w21).
- **Re-entry after a JS suspension and from Rust.** A JS coroutine or async generator
  resumed by the job driver or `next()` continues at the word after its `YIELD` (for a
  raw-item `for await` step also after the skipped `JMP`); the engine anchors those words with
  body slots too (`Reentry::Resume`), so a resumed frame enters the machine code there instead
  of interpreting until its next call returns. A bound JS function called from Rust (promise
  jobs, timers, listeners, getters) whose code has a record enters the record's compiled
  `ENTER` from `dispatch::execute` (`BaselineEntry::NativeCall`) even while its word 0 still
  counts toward an entry trace; a loop or stitch trace anchored at word 1 keeps the entry.
- **JS instance properties.** A monomorphic `JS_GET_PROP`/`JS_SET_PROP` inline-field plan
  uses the same version, bounds, unset-slot and write-barrier checks as a Python instance
  access. A `JS_LOAD_METHOD` class-method plan checks the version and instance shadow
  before staging the function and receiver. Other JS PIC actions keep their JS lookup
  paths; a cold miss reexecutes the original opcode without having changed a slot.
- **JS `+` with a string and `ToString` of an int.** The `JS_BINOP`/`JS_BINOP_K` `+`
  template's cold path, when either operand is an exact string, calls `js::concat`
  (`js_runtime::js_concat_primitive`) with the instruction published; it returns `MISSING`
  before anything ran for an operand that needs `ToPrimitive`, which takes the generic
  step. `JS_UNARY` `TOSTRING` of an immediate int calls `js::int_to_string`
  (`string::from_i64`) the same way instead of the generic step.
- **Execution bytes through anchors.** The compiler reads each instruction's quickened form
  from a snapshot of the execution copy in which an anchor byte is replaced by the saved byte
  the engine keeps (`exec_bytes`); before, a recompilation compiled anchored loop headers
  from their canonical form (deltablue ran 1.95 M canonical `LOAD_ATTR` and 1 M `LOAD_METHOD`
  steps that way on x2-w20).
- **Back edges** complete their instruction first. They then tick the header's hot counter
  as `slow::poll_after!` does (x86-64: one `sub word [counter], 1`), and when it trips or a
  poll is pending they call `baseline::service`, which runs `vm::hot::service` with the
  latch published (a raise leaves with `EXIT_RAISE`). Re-running a completed `ITER_NEXT`
  would advance the iterator twice.
- **Traces from baseline code.** With the trace engine (`--jit`, `Input::loop_traces`) every
  back edge compares the header's execution-copy byte with `JLOOP`. On a match it calls
  `baseline::enter_trace`, which enters the trace through `jit_api::fast_enter` or
  `JitEngine::enter`. A decline continues in baseline code; `EXIT_CONTINUE` takes the
  transfer. Without it no anchor byte can appear, and back edges jump to the header. For
  the same reason a x86-64 `RETURN` then looks the caller's return address up in its record's
  map inline instead of jumping to the runtime transfer.
- **Anchors.** Function entries use `JENTER` (`AnchorKind::Entry`). OSR anchors at loop
  headers use the stitch byte (`AnchorKind::Stitch`), because a `JLOOP` byte would make the
  trace hook above re-enter the tier's own anchor. Both are entries of the engine's anchor
  table with trace id `BASELINE_ANCHOR`. A trace installed there removes the baseline
  anchor first and patches its own byte, and a trace flush keeps baseline anchors. The
  recorder records through them like armed stitch anchors.
- **Templates.**
  - Moves and constants; `JMP`; `BR_TRUE`/`BR_FALSE` and `NOT` (bool, `None`, int, exact
    list and tuple lengths).
  - `BR_CMP_VV`/`_VK`: identity on any values; orderings on int×int exactly, and on any
    int/float mix with `fcmp`, using the ordered-false NaN condition codes.
  - Add/sub/mul/truediv in every form: ints with overflow checks, int/float mixes in double
    precision, truediv by zero to the slow path. Both backends keep add/sub/mul results shifted
    by 17 so signed 64-bit overflow is exactly payload overflow. Arm64 reboxes with `extr`;
    on x86-64 a single `imul; jo` checks the product.
  - Int `&`, `|`, `^`, `%`, `//`, `<<` (no lost bit), `>>` (counts 0..63); negative
    counts, zero divisors and overflows take the slow path. Both backends operate on the boxed
    bits for `&`, `|`, `^`: the first two preserve the common int tag; XOR restores it afterward.
  - `GET_ITEM`/`GET_ITEM_K` on exact lists and tuples, and on exact inline one-byte-wide
    strings (the shared one-character string, as `string::char_at`); `SET_ITEM` on exact unwatched,
    unsorted lists.
  - `ITER_NEXT_LIST`/`_RANGE`.
  - JS named and indexed accesses share five machine-code probes per area. Exact dicts
    keep separate guarded state pinned to the compiled record: a string-shape
    ID and inline index, or a unique keys version and value-slot address. The latter
    never crosses receivers. Shapeless embedded string tables also accept a first-bucket
    identity hit; descriptor or lazy-import storage never takes this path. An own-method
    hit reloads the current function and its receiver flags, not a bound-method value.
    Array slots need an exact dense array with no type-local flags and an in-bounds,
    nonnegative immediate index. Writes that may need a barrier, sorting bookkeeping,
    descriptor checks or lazy-import invalidation use the runtime probe. Its miss executes
    the original instruction at its own PC. A warmed present string-shape or certified
    plain-table get, known function method window or dense-array element is emitted inline;
    other layouts use the smaller shared stub. An element site whose only way is a string
    index (`aux == 2`) reads a one-byte string's shared one-character string inline; one
    whose first way is a literal's string-keyed entry finds a computed string key among
    the literal's template keys by identity (`dict::get_identical`) and reads or overwrites
    the receiver's inline value (a store bails before a barrier or a generic heap value).
    Primitive `typeof` results use an area-wide tag table of already-interned strings;
    non-uniform object tags never train the table.
  - `JS_BINOP`/`JS_BINOP_K` with `in`: a string key with a cached hash and an exact dict
    without the metadata bit probe the dict's compact one-byte-index key table (a literal's
    template's), then `Object.prototype`'s, as `dict::find_fast` would, comparing keys by
    identity. An equal hash on another key, any other table or the global object calls
    `js::has_in` (`js_cache::has_property_hit`, nothing published); its first call publishes
    `Object.prototype` and the global object in `Shared::js_in_words`. Other operands,
    `TypeError`s included, take the generic step.
  - JS positional calls share exact-arity frame-push stubs; warmed exact windows can
    transfer directly from the call site. A prepared simple JS
    callee accepts the correct `this` slot and missing/excess positional arguments;
    the transfer enters its baseline record directly. Rest/arguments objects, generators
    and non-functions retain the generic binder. Cell references/stores share the
    descriptor's slot/closure layout, and `MAKE_CELL` can consume a zeroed GC grant;
    on a grant miss no slot has been changed.
  - Attribute caches: `LOAD_ATTR_DICT`/`_CLASS`/`_POLY`, `LOAD_METHOD_FUNC`/`_POLY` (with
    the `NoDict` shadow check), `STORE_ATTR_DICT` overwrites, `LOAD_GLOBAL_CACHED`.
  - `CALL`/`CALL_METHOD` and their `PY_EXACT` forms for exact-arity Python functions,
    `RETURN`, `ENTER`. A compiled callee is entered directly at its `ENTER` code
    (`Record::entry`, read at run time through the callee's `kbase[-9]`); a callee without
    machine code continues in the interpreter at its word 0.
  - `CALL_METHOD_NATIVE` with a receiver window (not `list.append`): the site's live
    guards (callee identity, window word, receiver type version), then
    the site's paired native entry/ABI called with the instruction published (the
    descriptor fallback remains for plans without a direct entry); `ERR` leaves
    with `EXIT_RAISE`, a call that switched the tier off continues in the interpreter.
  - Constructor continuations (`CONT_INIT`, `CONT_JS_NEW`) return the saved instance as
    described in §8.2. A binary operator's special method returning anything but
    `NotImplemented` (`CONT_OPERATOR` without the comparison bit) sends the result to the
    instruction's destination, as in `frame::return_cont`.
  - `NOP`, `RESUME`; `LOAD_CELL` (a frame slot's cell or a closure entry; an empty cell raises in the
    generic step).
  - `==`/`!=` of two exact strings inside `BR_CMP`: identity, lengths, one code unit of width
    one each, or two computed hashes decide, as `quick_string_equality`.
  - `in`/`not in` inside `BR_CMP` with an exact dict, set or frozenset container: a call of
    `baseline::membership` (`dict::lookup_fast`/`set::lookup_fast`; no allocation, no
    Python, nothing published); keys those do not settle take the generic step.
  - Calls of C helpers with the instruction published as `slow!` publishes it (`ERR` leaves
    with `EXIT_RAISE`, a call that switched the tier off continues in the interpreter after
    the instruction): `GET_ITER` of an exact list, tuple, str, dict or a `range`
    (`baseline::get_iter`, `container::iter`; a generator is its own iterator, no call), and `LIST_APPEND`/`list.append` growth
    (`baseline::list_append`).
  - `CALL_NATIVE` of a class with a `CLASS_PY_INIT` plan whose `__init__` takes exactly the
    arguments: live class guards (identity, metatype and class versions, cached `__init__`),
    room and recursion limit, `baseline::allocate_instance` with the pc published, then the
    `CONT_INIT` frame built in the window as `call::class_from_frame` does and `__init__`'s
    entry. For `NATIVE_JS_NEW_CLASS`, the callee must be this interpreter's `JsNew` intrinsic,
    and the first argument (not the callee) is the cached class. The template checks the live
    JS initializer and its exact positional arity, allocates with the remaining arguments,
    and keeps the receiver below a `CONT_JS_NEW` header as `call::js_new_from_frame` does.
    Other JS constructor plans and argument binding use the VM. Every native-call template
    also checks that the execution copy still holds the opcode it was compiled from (a
    requickened site reuses its record's fields).
  - Arithmetic with a constant operand that is no number (`"%s" % x`, `a + ":"`) is a
    generic step: its template could never hit.
  - JS numbers (`JS_BINOP`, `JS_BINOP_K`, `JS_BR_CMP`, `JS_UNARY` `++`/`--`): a numeric
    constant operand (`plan::NumK`) is checked and unboxed at compile time and is no
    register load: an int constant is an immediate (or pool) operand of the add, sub,
    `imul`, compare, mask, shift count or divisor, a float constant a pool `movsd`/`ldr d`.
    The int path stays in the hot section and stores its own result; the float path (and,
    for a strict compare, the string and identity cases) is cold. A branch to the code that
    follows is omitted. `x % k` (k a nonzero int) divides inline; a zero remainder of a
    negative dividend is `-0`. `++`/`--` add `1 << 17` to the shifted payload; floats and
    overflow call the leaf. x86-64 reboxes a shifted result with `shrd` from the checked
    operand's tag (arm64: `extr`).
  - Strict equality with a string constant: identity, another type, the constant's length
    or (when the constant's hash is computed) a computed hash decide inline, the rest calls
    `js::strict_eq`.
  - Two JS BigInt operands of an arithmetic, bitwise or shift `JS_BINOP` (both `OBJ`):
    `js::bigint_binop` (`js_runtime::js_bigint_operator`, as the interpreter's slow path)
    with the instruction published; `MISSING` (no JS BigInts) takes the generic step and
    `ERR` raises (the shared `MISS` has `ERR`'s bits, so it cannot mean a decline here).
  - Allocation from the size-class cursor (gc.md "Inline allocation in compiled code"):
    `BUILD_DICT_SHAPE` with a prepared template, `BUILD_TUPLE` with a nonempty tuple that
    fits a size class, and `BUILD_LIST` with a nonempty list whose items fit inline. JS
    arrays use the same exact list layout; elisions and spreads are separate operations.
    An `OBJ` value (which may be a lazy import) or an empty contiguous grant calls the
    corresponding no-GC helper (`try_build_shape`, `try_build_tuple` or `try_build_list`).
    If that helper declines, the constructor runs with the instruction published. Empty
    tuples retain their canonical identity. Empty lists, lists needing a separate buffer
    and tuples too large for a size class go directly to their constructors.
  - The receiver of a class call (`CALL_NATIVE` class plans) also allocates inline. Its
    layout is per call site, a `NewPlan` in the record filled by
    `allocate_instance_planned` after an allocation for the live class it
    proved (an `Instance` without trailing fields or `__del__`, not abstract, whose
    `object.__new__` accepts the call's arguments); the template allocates while the called
    class's version equals the plan's (versions are never reused), else calls the helper.
  - `CALL_NATIVE` of a cached builtin function (the `NATIVE_FUNCTION`, `len` and `ord`
    plans, live guards on callee, plan and poison): `len` of an exact str, list or tuple and
    `ord` of a one-byte character inline, else `native_cached` with the pc published. The
    `NATIVE_ISINSTANCE` plan of a two-argument call answers `type(value) is cls` for two
    plain heap objects inline, then `isinstance_cached` (no publish: it reads types only),
    and only the cases it leaves open call the native body. The `NATIVE_JS_CONTROL` plan
    (the JS control helper) calls `native_cached`, which answers a dense array's
    `BindStart` and `ArrayIntact` without the helper (`js_runtime::control_quick`, as the
    interpreter's hit).
  - `ITER_NEXT_NATIVE`: a dict iterator's leaf steps first (`baseline::dict_leaf`, nothing
    published: `dict::next_leaf`, and a forward item iterator's row into a fused two-target
    `UNPACK`), then `baseline::iter_native` with the instruction published, as the handler's
    generic variant: rows of `enumerate`/`zip` written straight into the loop body's
    `UNPACK` when the site's fusion verdict is "item dead" at compile time (an unknown
    verdict compiles the unfused form: the item, then the `UNPACK`), else the native next
    body; a raise leaves with `EXIT_RAISE`, a step that switched the tier off continues in
    the interpreter where its outcome leads, an iterator without a native body counts a
    miss and takes the generic step.
  - `ITER_NEXT_STR` over an exact, inline, one-byte-wide string: the runtime's shared
    one-character strings (`Singletons::latin1_chars`, reached from TH).
  - `CALL_METHOD_NATIVE` also for a `NoSelf` window (a module function such as `math.sqrt`:
    the empty receiver slot and an unpoisoned site, arguments after the slot) and for
    `list.append` on an exact list (the `LIST_APPEND` template).
  - `EXC_ENTER`/`EXC_LEAVE` on the thread's top handled-exception entry, as
    `VmThread::set_top_handled` (an entry owned by a watched object takes the generic step
    for the barrier); `EXC_MATCH` calls `baseline::exc_match` (`exc::exception_matches`) with
    the instruction published; `MAKE_FUNCTION` calls `baseline::make_function` (the handler's
    `make_function`: the frame's globals and builtins, the window's optional inputs and
    closure cells) with the instruction published.
  - Attribute, method and native-method templates take immediate `int` and float receivers
    too: the receiver's type is the `int` or `float` type (constants), whose version the
    site's guard compares as for a heap receiver (`i.to_bytes()` missed on every call
    before: 897 against the interpreter's 676 instructions per call, w58-linux).
  - Layout: a call template's hot code is the exact-function push (with the receiver in the
    window for `CALL_METHOD`); the `NoSelf` window and the bound-method pushes are in the
    cold section. A single attribute plan guards with one compare-and-branch to the slow
    path and falls into its hit; the last hit of a chain falls through to the store.
  - Stores into an object with `WATCH` take the generic step only for heap values (gc.md (b):
    a proven immediate needs no barrier).
  - Everything else, every miss and every `--deopt-stress` call site take the generic step.
- **x86-64**: `baseline/x64.rs` declines (`SUPPORTED = false`) until the port. The port starts
  once arm64 shows a win on a frozen build; it mirrors `arm64.rs` with the register
  map of §4.1.
- **Diagnostics**: `--jit-dump=trace` prints one `[baseline] compile NAME: N words, B
  bytes, generic [pc:OP …]` line per compiled code object, and at the flush the activations
  entered from the interpreter and the exits (`[baseline] transitions`), then the step
  counts.
- **Published state at helper calls** (the collector keeps only the registers in the
  collector set of the published `th.pc`):
  - Generic runs publish what the interpreter's handlers publish (`slow!` inside the
    handler); `step` publishes (instruction start, frame) before the interpreter runs that
    instruction.
  - `enter_trace` publishes (loop header, frame), a boundary.
  - `recompile` publishes nothing before it compiles (no Python, no heap allocation) and
    then publishes (instruction start, frame) for the transfer.
  - `service` follows `slow::poll_after!` exactly: it publishes what the interpreter
    publishes at a completed backward jump. When the VM changes that rule (publish the jump
    target), `service` changes with it.
  - Inline templates never allocate or poll, and never run with a stale published state
    across a call.
- **Generator code** is compiled like any other code under the refusal rule (x2-w20 kept
  it interpreted). Resume and suspension are templates mirroring the handlers' fast
  variants (`generator::resume_in_driver`, `suspend`):
  - `ITER_NEXT_GEN` and `SEND` of an exact generator that is created or suspended with at
    most `LEAF_SLOTS` (16) image slots: the stack room and recursion limit checked, its
    `GEN` frame pushed above the frame's top (the image copied in a loop, the sent value
    in the send slot, the header with `INFO_ITER_RESUMER` or no flags, the object's
    handled-exception entry linked, the high-water mark, the state `Running`), then the
    transfer to the resume point (`entry + pc`). A finished generator exhausts the loop
    (`SEND`: `None` and the jump); `SEND` with `None` sent steps an exact list or tuple
    iterator inline; a pending poll, a running generator and anything else take the
    generic step.
  - `YIELD` (narrow) in code with the `GENERATOR` flag whose live top is at most
    `LEAF_SLOTS`: when the frame's `FrameInfo` flags are exactly those of an
    `ITER_NEXT_GEN`, a plain `SEND` or a `next()` call, the object has no frame object and
    no `WATCH` bit, and (when a handler covers the `YIELD`) is already registered for
    finalization, the live slots go back into the image with a compile-time count (`image_top`,
    `pc` — the `SEND` before a delegated `YIELD` —, `yield_pc`, `send_slot`, `Suspended`),
    the handled-exception entry is unlinked, the depth drops, the value goes to the
    resumer's destination, and the transfer continues after the `SEND` or call, or at the
    `ITER_NEXT_GEN`'s loop body after counting the consumer's loop at the body and the poll
    (`baseline::service` with the `ITER_NEXT_GEN` published as the latch, as
    `count_consumer_loop`). A `YIELD` feeding a native consumer (`sum`, `consume`), the
    other resumers and the other cases take the generic step.
  - The `GEN` frame's `RETURN` takes the generic step (its kind bits), and `ENTER` of a
    generator's first resume is the ordinary template.
- **Recompilation**: inline-cache slow paths count misses in the record. At 1024 the code is
  compiled again from the current quickened state (at most 3 times). The record, its slots
  and `kbase[-9]` stay put and are updated to point at the new code; old code stays in the
  area until the next flush (native return addresses may still point into it).
