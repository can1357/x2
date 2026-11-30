# 0075 — Traceback frames keep their frames' locals, paid for at pop time

## Context

In CPython every traceback entry holds the frame object of the frame it was recorded in
(`PyTraceBack_Here` materialises it). When a frame with a frame object is popped,
`take_ownership` copies the frame's locals into the object and links `f_back` to the
caller's frame object. So `tb.tb_frame.f_locals` shows the arguments and locals a frame had
when the exception left it. A frame that caught the exception shows its locals as they are
when it returns. `f_back` walks the callers, and `f_lineno` is where the frame was: the call
an exception passed, or for a frame still running, the instruction it executes.

ADR 0044 made `tb_frame` a frame object built on first access, after the frame was gone: no
locals (a `NameError` snapshot excepted) and `f_back = None`. Debuggers and tracebacks that
read locals fail on that:
- `inspect.getargvalues(tb.tb_frame)` and `formatargvalues` raise `KeyError`, so IPython prints
  every function entry as `g(***failed resolving arguments***)`;
- IPython's `%xmode Verbose` shows no variables;
- `pdb.post_mortem` cannot `p n`.

x2 frames are register windows on the value stack and have no free header word for a frame
object. ADR 0044 rejected adding one (an ABI change for every push and for the JIT). The cost
of a raise must stay low: `bench/micro/try_except.py` raises and catches in one frame, and
`bench/micro/raise_frames.py` raises through four frames.

A first version made a frame object for every entry at raise time and had each popped frame
link its caller's. It cost 19% on `try_except` and doubled `raise_frames`.

## Decision

- **An entry names its frame; the frame object is made when `tb_frame` is read.** The
  unwinder records each entry with `traceback::new_entry_at`:
  - the entry holds the frame's frame object when the frame already has one, when a handler of
    the frame takes the exception (the frame goes on running; its object is made once and
    reused by every later entry of the frame), and for a generator's frame (its `gi_frame`);
  - any other entry keeps the frame's address. The unwinder pops that frame next, and first
    copies its fixed slots (the namespace of a module or class body) for the entry, with the
    caller's address (`traceback::keep_entry_locals`). The copies of the frames one
    unwinding pops share one list (`SlotCopies`, 16 inline slots, a new one when full); the
    entry records where its slots start. The caller's entry, recorded next, links the
    callee's entry to itself (the unwinder hands it over; across a native boundary the
    caller's address matches);
  - reading `tb_frame` makes the frame object: over the copied slots, at the entry's
    position, its `f_back` the frame of the caller's entry. The back links are followed
    outermost first, without recursion. An entry whose frame still runs (read from a trace
    function while it unwinds) gets the frame's live object.

  So a raise in a frame that catches it costs a registry check (the frame's flag, then the
  key of the last registry entry) and two stores. Each frame an exception leaves costs a copy
  of its slots into the shared list and a few stores; one list is allocated per unwinding. `except*`'s wrapper entry and the JIT's `raise_caught` record caught entries.
  An entry recorded without its frame (a lazy import's declaration site) gets a frame object
  without locals.
- **Popping hands a frame object its frame** (`release_frame_object`, ADR 0044's exit hook),
  with CPython's `take_ownership` effects: a copy of the fixed slots, the final position and
  the caller's frame object as `f_back`. The caller's object is made then, as CPython does. A
  frame that caught an exception keeps the locals it has when it returns.
  `frame.clear()` and `traceback.clear_frames()` drop the copy.
- **Final positions follow CPython's `RERAISE`.** A frame with a frame object notes where
  the exception it last recorded or re-raised (`raise`, a `RERAISE` caught again in the
  frame) was raised, in its registry entry (a generator's frame in its frame object). A frame left by a `RERAISE` that ends a `with` statement's exception path or a
  cleanup handler (a handler starting with `EXC_LEAVE`, or with `EXC_ENTER` and
  `WITH_EXIT`) ends there, as CPython's `RERAISE` with an oparg restores `lasti`. Any other
  instruction (the `RERAISE` ending a `finally` body, a `RETURN`) is the final position. The
  `RETURN` of a generator's frame and an exception leaving it hand the final slots (a copy,
  read as a popped frame's) and position to the generator's frame object, which then no
  longer belongs to the generator (`f_generator` is `None`), as CPython's `take_ownership`
  (`traceback::generator_finished`).
- **Running frames' positions and callers are read from the stack.** `f_lineno` of a running
  frame's object is the instruction the frame executes (the call it is in, below the
  innermost frame); while tracing, the tracer positions the objects it hands out, as before.
  `f_back` is the caller's frame object, made on access; `live_frame` makes one object, not
  the whole chain.
- **The registry** of running frames' objects is a list of `(key, frame object, raised at)`
  triples ordered by `BASE`, the key an immediate int of the address (bit 0 marking `CONT`
  frames, which are still counted). The frame being popped or recording an entry is the last
  entry: one key comparison, no hashing, no search.
- **`f_locals` order is CPython's `co_localsplusnames`**: `co_varnames`, then the cell
  variables that are not parameters (`co_cellvars` order), then the free variables. `locals()`
  uses the same order.
- **The JIT.** A `RAISE` in a frame the recorder inlined aborts the recording (`exception`),
  and the loop-frame call is stitched. The inlined frames' locals live in trace registers
  and must reach the traceback, which only the interpreter's frames provide. A raise in the
  loop frame itself stays in the trace. The helper becomes `RAISE_CAUGHT`
  (`vm::unwind::raise_caught`): it records the loop frame's caught entry. The `NameError`
  restriction is gone.

## Evidence

CPython 3.15.2 on the issue's repro gives `{'n': 3, 'k': 2, 'a': (4,), 'kw': {'q': 5}, 'z': 4}`,
its `ArgInfo`, and `({'n': 1, 'k': 1, 'a': (), 'kw': {}, 'z': 2}, {'inner': …, 'x': 10})`.

Further observations, all now asserted:
- `tb.tb_frame` of a frame that caught the exception and returned shows the final locals,
  `f_lineno` is the return line, and `f_back is sys._getframe()` of the caller;
- a frame object taken with `sys._getframe()` inside the raising frame is its `tb_frame`;
- each `tb_frame.f_back` is the next outer entry's `tb_frame`;
- a generator's `tb_frame` shows the locals and line of the raise, and `f_back` is `None`
  after it finished; a generator frame object after `return` shows the return line;
- a frame left through a `with` statement's exit ends on the call inside the `with`, a frame
  left through a `finally` ends on the `finally` body's last line, and a running caller's
  `f_lineno` is the line of its call;
- `traceback.clear_frames` leaves `{}`, and the executing module frame is skipped.

Tests:
- `corpus/t6/py315_traceback/tb_frame_locals_{args,final,loop,lines}.py`, blessed by the
  oracle; `loop` raises through inlined frames and in the loop frame of a hot loop, for the JIT
  modes; `lines` covers the positions;
- `crates/jit/tests/record.rs` (`compiled_raise_in_inlined_frames_matches_the_interpreter`
  adds the locals count per frame to its CPython-checked sums).

IPython 9.18.1 under `%xmode Context` and `Verbose` prints `g(n)`, `g(n=3)`,
`outer(a=1, key=3, *rest=(2,), **kw={'z': 4})` and the variable lines as CPython does.
`pdb.post_mortem` prints `n`, `m`, `where`, `up` and `args` as CPython does.

Speed: in-process timing (per iteration, a raise through 4 frames caught in a loop, and a
raise caught in its own frame; best of 7 runs of 100 000 iterations, three interleaved runs per
binary, release builds, machine under load). `x2-base` is the tree without this change.

| Design | Through 4 frames | Caught locally |
|---|---|---|
| CPython 3.15.2 | 242 ns | 56 ns |
| `x2-base` | 130 ns | 41 ns |
| frame object per entry at raise time (rejected) | 2.1x (hyperfine) | +19% (hyperfine) |
| entry copies its own slot list (rejected) | 178–181 ns (+37%) | 45–46 ns (+11%) |
| shared slot copies, registry keys (this decision) | 167–171 ns (+29%) | 46–47 ns (+13%) |

## Consequences

Speed:
- A raise caught in its own frame pays the registry check and two stores; the first one in a
  frame also makes its frame object.
- Each frame an exception leaves pays a copy of its slots into the unwinding's shared list;
  the frame objects are made only when Python reads `tb_frame`. A traceback keeps the whole
  shared list alive while any of its entries lives, never longer.
- A frame that caught an exception takes `RETURN`'s existing out-of-line path, which copies
  its slots and makes its caller's frame object. CPython's `take_ownership` does that only
  while something else still references the frame object; without reference counts x2 cannot
  tell, so it always does.
- Raises in inlined frames under the JIT leave the trace.

Deviations from CPython that remain:
- CPython hides inlined-comprehension variables that shadow a local (`CO_FAST_HIDDEN`).
- A frame left by an unmatched `except` clause ends on x2's position of its `RERAISE` (the
  `try` body's line), where CPython's is the `except` line.
- `f_back` of a frame popped without a frame object is the frame of the caller's traceback
  entry: `None` when the exception never reached its caller (native code caught it).
