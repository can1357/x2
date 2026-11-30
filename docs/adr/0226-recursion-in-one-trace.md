# 0226 — Recursion in one trace: re-entrant function traces with native calls and returns

Status: rejected. The design passed four review rounds and stages 1–3 were built (IR ops and
IR interpreter, recorder, arm64 lowering); the arm64 checkpoint measured a slowdown, so none of
it landed. The record stays for the measurements below.

## Measured

Apple M4, best of 7 runs (`bench.py`), one arm64 build with `X2_JIT_FUNCTRACE` off and on, the
unroll depth 3. Output was identical to `--jit=off` for every program in both languages.

| program | off (Mcyc) | on (Mcyc) | on, without dead-root clearing and flush check |
|---|---|---|---|
| merkletrees 15, Python | 208 | 242–252 | 235 |
| merkletrees 15, JavaScript | 208 | 228–241 | 224 |
| binarytrees 15, Python | 116 | 163–167 | 160 |
| binarytrees 15, JavaScript | 177 | 188–190 | 186 |
| fib(30), Python | 43 | 45–46 | 45 |
| fib(30), JavaScript | 64 | 61–62 | 62 |

Retired instructions rose 25–40%. The target was merkletrees Python faster by at least 5 ms.

One `CALLREC` at the unroll boundary in `fib` assembled to about 95 instructions before the
re-guards after it:

- checks: the poll halfword, `th.jit_inhibit`, the engine's flush flag (an absolute address),
  `th.depth` plus every frame against the limit, the root's extent against `th.stack_end` and
  the native floor, about 25;
- the write-back of the caller's slots and the headers of the two inlined frames and the
  callee's, with their 64-bit constants built by `movz`/`movk`, about 30;
- `UNBOUND` locals, the high-water mark and `th.depth`, about 8;
- clearing dead roots before the call, about 10;
- the activation push, the call stub, `RETREC`'s identity, frame-object and kind guards and
  pop, about 25;
- after the return: BASE, the result store, the frame-object test of every committed frame and
  `th.depth`, about 10.

Every register is lost across the call, so the caller reloads its live values from spill
slots, and the callee may have changed globals, so the dict and function version guards are
emitted again after it.

The link web this design replaces costs less than §Consequences estimated. Its call link
already writes the same frames back. Its return link and the stitch at the resume pc (the
return-word and caller-base guards, the result store, the stitch's slot loads with type
checks, the same re-guards) add about 60–80 instructions per boundary, not 150–250. A native
call and return in place of that web adds about 40–50 instructions per boundary instead of
saving them. Dropping the dead-root clearing and the flush check recovered only 7–17 Mcyc on
merkletrees.

## Context

A non-tail recursion (merkletrees' `make` and `cal_hash`, binarytrees, `fib`, tree walks in
either language) runs today as a web of traces joined through memory (contracts/jit.md §14.1,
ADR 0162). The entry trace inlines the recursion `UPREC_DEPTH` deep; at that depth a self call
is a *call link* that writes the caller's frame and jumps to the entry again; every return is a
*return link* into a *stitch* trace at the caller's resume pc, which starts from the frame in
memory: it reloads `self` and the locals, re-guards their types, shapes and versions, and then
continues the caller. Each linked call pays a call-link tail, a return-link tail, the stitch's
entry and its reloads and guards.

Measured on Apple M4, PLB merkletrees 15 (6.4 M nodes), samply at 4 kHz with `--jit-perf=map`:
60 % of the run is trace code; the stitch traces and their side traces take most of it (Python:
the stitch at `cal_hash` pc 18 alone 9.3 %, `make`'s stitches at pcs 10 and 14 10.3 %, their side
traces another 20 %), the entry traces 5.6 %. The stitch at `cal_hash` pc 18 is 73 IR
instructions. Deeper unrolling (ADR 0162's amendment, depth 5) cuts instructions by 20 % but
merkletrees cycles by at most 2 %.

## Decision

A *function trace* keeps a self call at the unroll boundary as a machine call into the trace's
own entry, on a real frame, and the function's return in a recursive activation as a machine
return into the caller's code after the call. Everything the interpreter relies on stays: real
frames on the value stack, exact deoptimization, the recursion limit, polls, invalidation, GC
rooting. Below the boundary the recursion is still inlined (ADR 0162), so the machine call
replaces exactly the link/return-link/stitch round trip.

### 1. IR: `CALLREC` and `RETREC` (jit-ir.md §5.13)

- `r = CALLREC f, frame` (guard; a collection point; a Python-running call for every pass):
  its snapshot is the state *before the call*, the one the call instruction's own guards
  (callee identity) take: the call's start pc (a `WIDE` prefix included), the window as the
  call reads it, the frame markers of the inlined frames around it. Every check of §6 fails
  through it with nothing written, so the interpreter makes the call itself and raises in the
  callee's language. `frame`, a `KI64` `ir::CallRecFrame`, describes the callee's frame: the
  window (its BASE above the innermost frame's), the result register, the caller's resume pc
  (the word after the X word) and the argument count. The recorder makes `CALLREC` only where
  the arguments bind to the parameters in place: a `CALL`, or a `CALL_METHOD` whose guarded
  method load resolves to the same function (the receiver is the first parameter, in the
  window as `LOAD_METHOD` left it; with `NO_SELF` the window starts one slot higher and the
  callee copy lands in a header word the push overwrites), with exact positional arity — no
  defaults applied, keywords, `*args`, `**kwargs`, keyword-only parameters, `CALL_EX`, JS
  `arguments`, rest parameters, an inserted JS `this` or a filled missing argument. The
  recorder checks it on the slot map: every parameter slot after binding is the slot as the
  call found it, or a load of it. So the write-back is the snapshot plus a plain `PY` frame
  header, the window slots its parameters and the other locals `UNBOUND` (a parameter cell's
  `MAKE_CELL` comes after `ENTER` and is recorded). Other recursive calls keep today's call
  link. It may stand inside inlined frames of
  the same function (§5 below). The result is the `Value` the activation returns.
- `RETREC v` (guard): the function's `RETURN` of `v`. In a recursive activation (the thread's
  activation record names this frame, §2) it returns into the `CALLREC`; otherwise — the
  outermost activation, or a trace entered by a link — it does nothing and the trace goes on to
  its ordinary `Return` tail (fast exit or return link). As a guard it fails, in a recursive
  activation only (exiting at the `RETURN`, so the interpreter returns), when the returning
  frame needs the interpreter's return: a frame object (`INFO_FRAME_OBJECT`) or a frame kind
  other than `Py`.
- Every pass treats `CALLREC` as it treats `CALLG` (`IrOp::writes_back`) and as a helper with
  `Effects::PYTHON | ALLOC`: forwarded loads, CSE'd guards, the recorder's guard caches,
  storage and buffer pointers (gc.md G2) and barrier elision all end at it; its snapshot's
  values escape (nothing sunk crosses it; a sunk object or wide int named by it is
  materialised or range-checked before the first store, as link tails do, jit.md §14.1); for
  `deps` it is a Python-running call, so guards after it are real guards (B4).

### 2. The activation record and its identity (B1, B2, M12)

A recursive activation owns a record on the native stack, linked from the thread:

```
[sp + 0 .. cap)   the tree's spill slots (cap: §4)
[sp + cap]        prev    (the thread's previous th.jit_act)
[sp + cap + 8]    callee_base (this activation's BASE)
[sp + cap + 16]   the return address into the caller's trace code
```

- `th.jit_act` (a new `abi::Thread` word) names the innermost record, or 0. `x2_jit_enter`
  saves it in its own frame, zeroes it (a trace entered from the trampoline is an outermost
  activation), and restores it on every return path; `vm::exec` saves and restores it per
  execution context (ADR 0179's stack switches), as it does the other per-thread machine
  state.
- `CALLREC` pushes a record (`sub sp, sp, #cap + 32` — keeping 16-byte alignment at spill slot
  0), stores `prev` and `callee_base`, sets `th.jit_act`, and calls a per-trace *call stub*:
  arm64 `bl stub` with `stub: str x30, [sp, #cap + 16]; b entry` (the return-address predictor
  stays balanced); x86-64 `call` pushes the return address, so the record keeps one word less
  and the stub re-aligns. On return it pops the record and restores `th.jit_act = prev`.
- Invariant: while `th.jit_act != 0`, only code of that activation's own tree runs at that sp
  (the tree's root and its side traces). Every deeper entry goes through `x2_jit_enter` or
  `x2_jit_enter_direct`, which save, zero and restore `th.jit_act` (both stubs, every return
  path, the fast-exit epilogue before it pops TH). Push order: `sub sp`, store the record, set
  `th.jit_act`; pop order: restore `th.jit_act`, `add sp`, so a signal or crash mid-push never
  sees `th.jit_act` naming an unwritten record.
- `RETREC v` returns natively only when `th.jit_act == sp + cap` (this tree's own layout) and
  the record's `callee_base == BASE`: arm64 `ldr x30, [sp, #cap + 16]; ret`, x86-64 `ret` after restoring rsp. Any other way
  into a function trace (the trampoline, a call or return link, a `Stop` or fast-tail link, a
  retired entry's redirect) leaves `th.jit_act` naming some other activation or 0, so its
  `RETREC` takes the ordinary `Return` tail.
- Every *link-out* tail of a function trace's tree (a call, return, `Stop` or fast-tail link,
  a loop-poll resume into another trace) exits instead of linking while `th.jit_act != 0`:
  another trace would run at this sp with its own spill area over the record and the outer
  activations' spill slots. In-tree jumps (to the tree's own side traces) are the only
  exception. The caller's BASE comes from the callee frame's
  `CALLER_BASE` word, as the interpreter's return takes it (vm `return_py`).

### 3. Leaving from inside a chain (B1, M8, M11)

Every exit path that today finds the trampoline frame by sp arithmetic — the exit handler's
non-resuming path, the unsink handler's failure path, the fast-exit epilogue, the x86-64
trampoline paths — finds it from the frame pointer instead:

- arm64: `x29` is the trampoline's frame record for the whole trace and is never allocated
  (`target::arm64`, `crash.rs` relies on it). The epilogues become `sub sp, x29, #64` and the
  pops. No activation writes `x29`.
- x86-64 (`rbp` is allocatable): `x2_jit_enter` saves the previous `th.jit_entry_sp`, sets its
  own, and restores it on every return path; the epilogues load `rsp` from it; `vm::exec`
  saves and restores it per context.

So an exit in any activation reaches the handler with that activation's sp (the snapshot's
spilled values are read there) and unwinds the whole chain. The innermost activation's frame is
restored as any exit's; every outer activation's frame was made complete at its `CALLREC`
(written back, with `RET_SLOT` = the interpreter resume pc after the call), so the interpreter
returns into each and continues it after its call — in the interpreter, or in the stitch trace
there if one exists (they remain, §8). A `Raise` exit does the same; the exception unwinds the
real frames. Cost: an exit at depth D abandons D native continuations, which then finish
outside the chain; recursion that raises routinely (exception-driven backtracking) is slower
than today and is not a target. `CALLREC` is refused inside an elided exception's handler window,
as call links are (jit.md §14.1).

### 4. Spill cap (B3)

A function trace's tree has a spill cap `cap`, fixed when the root installs and generous: the
larger of 32 slots and twice the root's spill area, at most 255 slots. Assembling a side trace
of the tree whose spill top would exceed `cap` fails with its own abort reason (`spill cap`,
counted); the engine then retires the root once and re-records it with the cap the side trace
needed, so a leaf path of another shape (merkletrees' leaf/node entry-guard side trace) does
not become an exit that abandons the chain at every leaf. Exit stubs and helpers write only
below the trace's spill top. Links out of an activation exit (§2). `adopt_links` moves links
into a retired function trace only to a function trace of the *same* cap (otherwise it cuts
them, exit 0); the `th.jit_act == sp + cap` check of §2 turns any mismatch into a `Return` tail
and then an exit.

### 5. Inlined frames and `th.depth` (M4)

`CALLREC` may stand inside inlined frames of the function (the unroll boundary at
`UPREC_DEPTH`): its write-back commits them as the call-link tail does (headers,
`th.depth += frames`). The callee can reach every committed frame (`sys._getframe(2)`,
`f_locals`), so after the native return `CALLREC` itself does, in this order: (1) publish
(resume pc, innermost committed frame's BASE) and test `INFO_FRAME_OBJECT` on the loop frame
and on every committed inlined frame, leaving through a `Sync` exit that restores nothing (the
frames are complete: the write-back plus `ret_dst`) when one is set — part of the op, so no
pass can move the test after the depth change; (2) lower `th.depth` by the committed inlined frames
(the callee's own frame was popped by its `RETREC`): they are virtual again; (3) guard the
result's type — a failure there is an ordinary exit, whose frame records commit the frames
again. So `th.depth`, the recursion limit and tracebacks see the interpreter's frames at every
point, and no frame object outlives a frame the trace makes virtual. A first version may
restrict `CALLREC` to depth 0 behind a flag; the merkletrees target needs the boundary form.

### 6. Checks before the call (M1, M7, M10, N4)

Every fallible check comes before the first store, failing through the call snapshot with
nothing written (the interpreter makes the call):

- the room and depth of everything the callee may commit: the callee trace's `link_in()`
  (extent, frames) from the callee frame's BASE, as a call link's check uses its target's
  (`compile.rs`): `base + extent <= th.stack_end` and `th.depth + committed + frames <=
  th.recursion_limit`, so frames an exit inside the callee pushes can never pass either;
- polls and inhibition: the low halfword of `th.poll` (`TRACE_POLL_BITS`: signals, the GIL,
  async exceptions, profiler samples, GC requests; `POLL_COLLECTED` only with `gc.callbacks`)
  and a separate thread word `th.jit_inhibit` (loop `POLL`s and fast exits keep testing the
  poll halfword alone). The engine sets it on a thread while that thread's own trace state is
  active (`sys.settrace`, `setprofile`: per thread, the same state that sets
  `JitLocal::inhibited`), while an interpreter-wide hook is active (`sys.monitoring`,
  `threading.settrace_all_threads`/`setprofile_all_threads`: a count on the interpreter, which
  threads started meanwhile copy at attach), or while a flush is pending, and clears it when
  none holds. A debugger on one thread does not slow the recursion of the others. So a whole
  recursion services Ctrl-C, hands the GIL over and stops making activations once tracing
  turns on; a thread parked inside an activation sees the word when it resumes (the GIL
  orders the write);
- the native-stack budget: `sp - (cap + 32) - margin > th.native_floor`, a new `abi::Thread`
  word kept in sync with `RtLocal`'s Rust recursion budget wherever that is set or re-anchored
  (`new_for_current_thread`, `anchor_native_stack`, subinterpreters). A chain may use at most
  half of the budget or 128 KiB below the interpreter's own needs, whichever is less, and the
  margin covers a signal frame, the exit state, `x2_jit_exit` and poll servicing (Python signal
  handlers and finalizers run there). At the floor the `CALLREC` exits like the other checks:
  the chain is abandoned, and the interpreter's call re-enters the trace from its own shallow
  sp with the full budget, so the next chunk again runs as native calls. Each floor hit costs
  the D abandoned continuations, finished outside the chain; with Python's default limit of
  1000 frames a chain stays far below half of an 8–16 MiB stack, so this matters for small
  thread stacks and deep JavaScript recursion;
- under `--jit-stress`, a seeded pseudo-random decline, exiting the same way: an xorshift
  word in `abi::Thread` (`jit_stress_rng`) that machine code steps, seeded per thread from
  `X2_JIT_STRESS_SEED` so runs reproduce per seed.

These exits are ordinary non-resuming exits carrying a static mark,
`trace::ExitSnapshot::polled` (today the handler infers a polled exit from `pending_poll() &
TRACE_POLL_BITS`): they feed no exit counter, hot exit or side trace (§10.5 "Determinism";
under `--jit-stress`, with `hotexit` 1, they would otherwise grow a side trace at every
`CALLREC`). The room, limit and floor exits are deterministic, so feeding no counter loses
nothing.

### 7. After the return (M2)

The caller's values come back from its activation's spill slots and registers, not from the
frame. The interpreter's frame model allows the callee to write any committed frame (PEP 667
`f_locals` is write-through while the frame runs): hence the frame-object guards of §5 before
anything else, on the loop frame and every committed inlined frame. The returning frame's
frame object is handled by `RETREC`'s own guard (§1).

Known slow paths: a callee that creates frame objects of its callers exits at every boundary
call — `warnings.warn` with a `stacklevel`, `logging` with `stack_info`, `inspect.stack()`,
`sys._getframe(n)`. This is correct, and as fast as the interpreter.

### 8. Recording (M5, M6)

- A function-trace recording starts at a function entry whose code calls itself — a plain call
  (`make(d - 1)`) or a method call that resolves to the same function on another receiver
  (`self.left.cal_hash()`, JS `this.left.check()`), resolved and guarded as the inliner
  resolves calls (§1 lists what binds in place). Functions with loops, generators, coroutines, written cells,
  `sys.settrace`, and `CONT_*` frames keep today's mechanism. Recursion through a closure cell
  and JS bindings that are not globals are a later extension.
- The recorder refuses a self call whose resume word is the target of one of the code's
  exception-table entries (a shared `finally` laid out after the call): the rule below could
  not tell a return from an unwind landing on the same pc.
- At the self call at the unroll boundary the recorder emits `CALLREC` and lets the
  interpreter run the call while the recording table stays installed: the recorder sees every
  instruction of the subtree and answers `Skip` (each runs its threaded handler, unrecorded).
  Under the recording table anchors run their saved instruction (no trace entry, no baseline
  tier), so no return route — a return link, a fast-entry slot, a stitch trace at the resume
  word — can carry the recorded frame on without the recorder seeing it: there is no anchor to
  arm, no BASE to match and no suspended state to go stale. The first instruction at the
  recorded frame's depth (`th.depth`) decides: the resume word in the recorded frame's BASE
  resumes the recording; any other (a handler of the recorded frame after an exception), or a
  shallower depth (the frame unwound), aborts it. On resuming, a frame object on any frame
  the recording knows (the loop frame, each inlined frame) aborts it too: the callee may have
  written their locals, so the slot map would be stale. Invariant: every way back into an
  interpreter frame dispatches through the thread's installed table. Baseline code can still
  run under the recording table (an entry trip for a function the JIT gave up, aarch64's
  JS-region OSR in `loop_trip`), but only in frames deeper than the recorded one, and it
  returns into interpreted frames through that table. The budget counts the instructions the
  recording table runs; nested drivers and baseline code run unseen and unbounded, and cannot
  resume the recorded frame. A budget, `CALLREC_SUBTREE_MAX` interpreted
  instructions, bounds the subtree: past it the recording aborts (its own counted reason) and
  the program goes on with the normal dispatch state at once. The subtree under one boundary
  call is small where an entry counter trips (a depth-first recursion trips near its leaves),
  and a recording abandoned there costs at most the budget. While it runs `Engine::recording`
  blocks recordings on every thread, and a GIL handoff aborts it (recording never spans one,
  jit.md §10.5.1; threaded programs that switch often finish long subtree recordings rarely).
  The engine is one per interpreter, touched only under its GIL (§10.5.1); an engine shared by
  subinterpreters with their own GILs would need a lock for `Engine::recording` and this mode.
- After the return the recorder re-guards what the call may have changed (deps that were
  pending become guards; the caller's frame-object guard, §7; the result's type) and records
  on. A function-trace recording records through stitch anchors at its own `CALLREC` resume
  pcs instead of stopping there.

### 9. Crash handler, profilers (M9)

The arm64 crash rule stays correct because activations never write `x29`; native
frame-pointer walkers (samply, perf `--call-graph fp`, Instruments) show a whole chain as the
trampoline's one frame (documented; jitdump has no unwind records). The x86-64 crash rule learns
the record chain (`th.jit_act`): a pc inside a function trace with `th.jit_act` set unwinds
through the records, and a `ret` there is `RETREC`'s, not the fast-exit epilogue's. The saved
words added to the trampoline frames change `crash.rs`'s frame constants (`ENTER_FRAME`,
`DIRECT_LR_SLOT`, `SPILL_TO_RETURN`, `DIRECT_RETURN_BELOW`), which move with them.

### 10. GC (N1)

The collector is non-moving and scans the native stack conservatively, parked threads from
their low mark and greenlet copies whole (gc.md). Each activation clears its dead spill slots
before its collecting calls, `CALLREC` before the call; with the cap, a level holds at most
`cap + 32` bytes of possibly stale words, and a minor collection scans depth × that.

### 11. Tests (M10)

`--deopt-stress` poisons interpreter caches and fails no trace guard, so the plan adds a
seeded forced-exit mode for guards and `CALLREC` (`X2_JIT_STRESS_SEED`). Tests, each in both
languages where it applies: exits at every depth (forced); `RecursionError`/`RangeError` at the
limit with the interpreter's traceback depth; the native-stack fallback at 10 000 frames (JS)
and on a 256 KiB thread; `--gc-stress` and `--gc-verify` during a chain; `--thread-stress`; a
greenlet switch inside an activation; `sys.settrace` and `sys.monitoring` turned on by a helper
mid-recursion; a write to the caller's `f_locals`; the callee changing a class (invalidation);
`--jit-maxmcode=1` flush and retirement during a chain; a raise through nested activations
caught at several levels; Ctrl-C (`SIGINT`) during a deep recursion; the native floor on a
256 KiB thread with its exits counted; in the boundary form, `RecursionError` at the
interpreter's depth and `sys._getframe(2).f_locals` written by the callee; a side trace refused
for the cap (and the re-recorded root); a helper that runs another function trace inside an
activation (a nested trampoline); an entry redirected by `adopt_links` while a chain runs; a
link-out jump inside an activation followed by a return link; x86-64 `rsp` alignment at spill
slot 0 after `call`; a pre-check exit at a `WIDE` call and at the calls that keep the call
link (`CALL_METHOD`, `CALL_KW`), with the interpreter's result and traceback; a recording whose
subtree returns through a return link and through a fast-entry slot into an existing stitch
(the recording table runs neither); an exception caught in the recorded frame during the
subtree; a `finally` right after the self call; an `f_locals` write during a recording; a JS
callee using `arguments`, rest parameters or defaults called with the exact count; a greenlet
switch inside the recorded subtree; a loop with a JS baseline region inside the subtree
(aarch64); the subtree budget; another thread tracing while this one recurses (no slowdown).

## Consequences

- Cost model per linked call, against today's call link + return link + stitch: the call-link
  write-back and header (unchanged), five checks (room, depth, poll word, native floor, stress
  off), the record push and the stub, the return (identity, frame-object and `ret_dst` writes),
  the frame-object guards of every committed frame and the re-guards of what the callee may
  change (the caller's `self` type and shape before its next attribute load); the link-out
  test (`th.jit_act`) is paid only by link tails, not per call. Estimate [INFERENCE, to be measured]:
  30–45 instructions, 10–15 cycles per linked call, where today's round trip is 150–250
  instructions. With the boundary form (§5) a linked call happens once per 2^(depth) nodes; at
  depth 5 a call commits four inlined frames, whose frame-object guards add 4 loads and tests.
  merkletrees 15: −6 to −10 ms (Python), −5 to −8 ms (JavaScript), lower than the first revision's
  −10 to −15 because of the re-guards and checks the review added. A depth-0-only version, one
  machine call per node and no inlining, would cost about what today's unrolled web does and
  is not worth shipping alone.
- New: IR ops `CALLREC`/`RETREC` and `ir::CallRecFrame`, `abi::Thread` words `jit_act`,
  `jit_inhibit`, `jit_stress_rng`, `jit_entry_sp` (x86-64) and `native_floor`, the activation
  record and call stub, frame-pointer epilogues, the per-tree spill cap, subtree recording, the
  stress decline, `ExitSnapshot::polled`, the crash rule.
- Up-recursion links, return links and stitches remain for everything a function trace does not
  cover, and as the fallback at the native limit and after any abandoned chain.

## Plan (as proposed; stages 1–3 were built and dropped)

1. IR ops, verifier, IR interpreter (activations as a Rust recursion with its own native-stack
   check, N6), docs.
2. Recorder: subtree recording under the recording table, function-trace recording,
   re-guards, stitch anchors (behind `X2_JIT_FUNCTRACE` until stage 3 can assemble it).
3. arm64: activation record, call stub, frame-pointer epilogues, spill cap, checks, crash rule;
   the tests of §11 for arm64.
4. x86-64: `jit_entry_sp`, epilogues, record, crash rule; the same tests.
5. Cross-function `CALLREC` (mutual recursion) and closure/JS-binding recursion.
