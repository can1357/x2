# 0117 — Exits that resume inside running generator frames: calls inside inlined generator bodies

## Context

A trace inlines a generator or coroutine body as a virtual frame whose slots live in the
object's image (jit-ir.md §5.8): an exit inside the body writes the image back, suspends the
object synthetically at the exit pc and re-executes the consumer's `ITER_NEXT`/`SEND`, which
resumes the body there. That works only because nothing but the body itself is above the
consumer. A Python call inside the body would need the generator to be a *running* frame on
the value stack with the callee's frame above it, which no exit can build, so the recorder
refuses it (`call in a generator body`, `Recorder::push`) and the step stitches before the
loop frame's `SEND`/`ITER_NEXT`.

That is the most common reason async code does not record (x2-w25, `--jit-dump=trace`): a
coroutine body that calls anything — `asyncio.Queue.put` (`self.full()`, `self.put_nowait()`),
`Lock.__aexit__` (`self.release()`), `Event.wait`, every awaited helper coroutine that calls a
method — ends at its first call, and the remaining fragment is retired by the short-run rule
(`queue_nowait`: main's loop trace retired after 64 runs of 24 model ns; `alock`: stitch at
`__aexit__`). Plain generators that call helpers hit the same wall (`generator fragment`
aborts in nqueens' side recordings).

## Decision

**Running snapshots.** A snapshot taken inside a function frame that the trace inlined above
inlined generator frames has the flag `SNAP_GEN_RUNNING` (ir/snap.rs) and the layout

    [deferred stores] [loop-frame entries] G1 [image entries] … Gk [image entries]
    F1 [stack entries] … Fn [stack entries]

- `G1 … Gk` are the generator markers as today (outermost first, `Gi+1` consumed by `Gi`'s
  body, image entries after each). Every generator marker, in both layouts, also records its
  consumer: word 1's slot field is the consuming instruction's A (`ret_dst`), word 2's flags
  are the `FrameInfo` flags of the `GEN` frame that instruction's resume pushes (`SEND`: 0;
  `ITER_NEXT`: `INFO_ITER_RESUMER`; a `next(g)` `CALL`: `INFO_CALL_RESUMER`; the last two plus
  `INFO_ITER_WIDE` with a `WIDE` prefix). Suspended
  snapshots ignore both.
- `F1 … Fn` are ordinary function frame markers of the frames inlined above `Gk`, with their
  stack entries (loop-BASE-relative slots, bounded by `topslot`). `F1.base_slot` is `Gk`'s
  frame base plus the call window; `Gi`'s frame base is its consumer's base plus the
  consumer's frame size plus `FRAME_HEADER_SLOTS` (the interpreter's `resume_in_driver` rule,
  which `push_gen_frame` already uses for the slot map).
- `depth` is `k + n`: the generator frames become real frames at the exit. `topslot` covers
  the innermost frame's live top and every generator frame's extent (base + frame size), and
  `Trace::new` counts a running snapshot's generator records in `max_frames`, so a root's
  entry check guarantees the room and the recursion depth the restore needs. Side-trace heads
  and floors check the recorder's own `max_top`/`max_frames` (`compile.rs` `need`,
  `Trace::floor`): the recorder counts the same extents (slice 2), which is what protects a
  side trace that holds a running snapshot.
- Function frame markers never precede generator markers in a running snapshot, and follow
  them only in one. A suspended snapshot (no flag) is unchanged.

**Restore (`exit::restore`, Rust only).** As today: deferred stores, sunk objects and wide
ints first, with the loop frame published at `G1.resume` while every generator is still in its
pre-trace state (jit.md §10.4 unchanged); then the image entries of every marker, the image top
raised and the barrier (restore step 1, unchanged). Then, instead of step 2, outermost first,
each generator becomes the running frame its consumer's resume would push:
`vm::generator::push_traced` (ADR 0092's helper: image copied, header with `ret` = the word
after the consumer's instruction (`resume` + 2, + 3 with `INFO_ITER_WIDE`) and the recorded
`ret_dst`/flags, handled-exception entry linked, `Running`, depth counted); the first call is
given the room and frame count of the whole chain, so a failure (which the entry check rules
out) leaves nothing pushed and raises `SystemError`. Then the stack entries (the loop frame's
and the `F` frames'; written after the pushes, which copy images over the call windows), the `F` headers with `Gk`'s frame as the first caller and `Gk`'s code as the caller code,
`th.depth += n`, `note_top`, `th.pc`/`th.base` at the innermost `F`. The interpreter continues
inside the callee; returns go through `Gk`'s body and its `YIELD`/`RETURN` delivers to its
consumer exactly as after an interpreted resume. Each generator's record top is its body's
live top at its consuming instruction or (for `Gk`) at the call, and the record lists every
mapped image slot below it (the recorder's seeding), so step 1's §10.4 rule holds; `Gk` is
suspended at the call's return pc before the push (a pc of its own code). Nothing allocates
from the first push to the end of the restore. When materialising a sunk object fails, the
frames are built all the same and the exit raises in the innermost one, as with function
frames; when the chain does not fit (excluded by the entry checks) nothing is pushed, the
images stay written and the exit raises `SystemError` at the consumer.

**No fast blocks, no side traces.** `compile.rs` and both backends' fast-exit emitters already
refuse snapshots with both generator records and frames; such exits always run the Rust
restore. The engine already records no side trace from them (`recordable` needs no generator
records, `restore_side` and `seedable` need no frames); their exits count toward the retire
rules like any exit nothing can grow from (`exits keep leaving where nothing can grow`), which
is intended: a trace whose callee exits hot is not worth keeping. A later decision may seed
side traces with the running chain kept virtual.

**Recorder.** `push` (a Python call) is allowed when every inlined frame is a generator frame
and none is an async generator driven by an `async_generator_asend` (its resume protocol,
`INFO_ASEND_RESUMER`, is not built at exits). Inside the callee everything records as in any
inlined function frame, nested calls included, except:
- links (to an entry trace: `close_call`, up/down recursion, generator call links of ADR 0092)
  are refused: their tails write function frames only;
- `CALLG` stays refused in inlined frames; a helper that may raise (`ERRCHK`) stays refused
  in a generator body itself, but is recorded in a callee above it: its raise exit is a
  running exit, and the interpreter unwinds from the callee through the pushed bodies;
- the generators' objects say `Suspended` while their bodies run inlined, so a native read
  of a generator's state from a callee (`gi_running`, `gi_frame`, `gi_suspended`, ... through
  the `getset_get` helper) ends the recording while any generator frame is open (a generator
  resumed from a callee, `next(g)`/`send`, already does: `can_push_gen`, `CALLG`);
- a stitch still rolls back to the loop frame's consuming instruction (the whole step runs in
  the interpreter, as today).
`snapshot_parts` emits the running layout whenever a function frame is above a generator
frame, with `topslot` as above; the recorder's `max_top`/`max_frames` count the same extents.
`can_push_gen` is unchanged (no generator body is inlined above a function frame).

**Verifier and IR interpreter.** `ir/verify.rs` accepts the running layout (flag set, all
generator markers first, function markers after, their entries bounded by `topslot`, `depth`
= markers of both kinds) and rejects function markers after generator markers without the
flag. `ir/interp.rs` restores a running exit as `exit::restore` does. `asm/snap.rs` turns it into
an `ExitSnapshot` with `running: true`, `generators` and the `frames` above them.

**Invariants kept.** The determinism rule (jit.md §10.5): no new policy input. Deferred stores
(jit-ir.md §5.10): written first; the pushes allocate nothing on the collected heap. The
published-pc rule: unchanged before any allocation. Generator object invariants: inside the
trace the objects stay `Suspended`/`Created` and off the stack; after a running exit each is
`Running` with exactly the frame an interpreted resume and the recorded path would have left.

## Slices

1. Format, verifier, IR interpreter, `asm/snap.rs`, `ExitSnapshot::running`, the restore; no
   producer yet (nothing changes behaviour). Unit tests: a running exit restored by the IR
   interpreter; the verifier's accept/reject cases.
2. Recorder: calls above generator frames, link refusals, room and depth accounting, the
   running layout. Corpus tests (blessed): calls inside generator and coroutine bodies with
   exits at every depth of the callee, nested generators, `yield from` chains, exceptions
   raised by the callee and caught by the body or the consumer, `gi_running`/`gi_frame`
   inspected from the callee, `--gc-stress`. Kernels before/after: asyncio `queue_nowait`,
   `alock`, `tg`, generators, nqueens, deltablue.
3. Raise exits inside generator bodies themselves (`ERRCHK` in the body: a running snapshot
   without function frames, the raise unwinding in the innermost pushed body). Built
   (`Recorder::emit` takes `snapshot_layout(pc, true)` when every inlined frame is a body an
   exit can push and no inlined consumer or elided raise stands in for the state; the verifier
   accepts a flag-4 snapshot with generator markers alone; restore, `asm/snap.rs` and the IR
   interpreter needed nothing new). Tests: `t4/generators/gen_raise_escapes.py`,
   `gen_raise_handlers.py`, `t4/async/coro_raise_body.py`; 1,000 jitfuzz programs on
   w33-linux (seed 51173, 10 modes): no finding.
4. Links from inside generator bodies (Nov 18, in w54-linux / x2-w40). A call that needs a
   link (recursion, a callee with loops of its own) above bodies an exit can push
   (`Recorder::calls_run_at_exits`: bodies, then function frames only) ends the trace with
   its call or up-recursion link as before; `compile` gives such a link no tail when the last
   snapshot has generator markers (`gen_tail`): the trace leaves through that snapshot, whose
   running exit pushes the bodies and the callee's frame, and the interpreter enters the
   callee, whose own traces take over. (A tail that pushes the generator frames itself is not
   built: the backends' link tails write function frames only.) Tests:
   `t4/generators/gen_body_links.py`, `gen_body_link_raise.py`.
5. Handled exceptions of inlined bodies (Nov 18, same builds). A resumed body whose code has
   handlers guards its object's handled-exception entry empty on entry (`FLOAD gen.exc`, field
   64); the recording ends for an object suspended inside an `except` clause. Its `RETURN`
   is then recorded under the same rule as a fresh body's, and a `YIELD` in a try body (not
   in an `except` clause: the running frame's entry is empty at recording; not in a body a
   side trace seeded) is recorded with `suspend`'s finalizer registration (`gen.flags`
   guarded, else `gen_register`). Tests: `t4/generators/gen_return_handlers.py`,
   `gen_yield_try.py`, `t6/asyncio_native/task_step_return.py`. Effect (M insns, JIT, w50 →
   w54-linux): Queue put/get 751 → 649, Queue 758 → 711, TaskGroup 1061 → 1014.

Every slice is accepted only after 1,000 `jitfuzz` programs on a rolling build show no new
finding, besides the corpus in the four JIT modes: slice 2 first shipped pushing a generator
consumed by `next(g)` with `ITER_NEXT`'s frame flags (a quarter of the fuzz programs failed,
the corpus did not notice); `corpus/t4/generators/gen_next_body_calls.py` and
`gen_consumers_calls.py` now fail on such builds in every JIT mode.

## Consequences

- Coroutine and generator bodies that call Python functions record through the calls; an exit
  inside a callee costs one generator push per inlined generator (image copy) on top of
  today's restore.
- Native calls through `CALLG` in inlined frames (asyncio's `deque.append`/`popleft` in
  `Queue._put`/`_get`) still end the recording: a separate decision.
