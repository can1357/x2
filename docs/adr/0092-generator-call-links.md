# 0092 — Generator recursion through `yield from` runs on real frames with call and return links

## Context

`yield from` a fresh generator of the same code (nqueens' `solutions`, one generator per
board row) cannot be inlined: the recursion is unbounded, and an inlined generator body lives
in its object's image, not on the value stack. The root loop trace of the generator's own
loop covered only the path that does not recurse; every recursing path exited to the
interpreter, which made the call, resumed the child, entered the loop trace again, and at the
child's end returned through the interpreter. With side traces of non-fed generator code
allowed, the fragments (a stitch before the `SEND`, a path to the `YIELD`) made the tree 5%
slower than the interpreter, so they were refused and the loop trace was retired by the
short-run rule: the kernel ran interpreted (×0.99).

## Decision

- **Generator call link (`Link::GenCall`).** The fresh child body is recorded inline from its
  `ENTER` (a `SEND` into a `Created` generator already was). When it reaches a loop header with
  a live trace, the recording stops there: the object is suspended at the header as an exit
  would leave it, and the helper `gen_push` pushes it as the `SEND`'s `GEN` frame exactly as the
  interpreter's resume does (image copy, header, `Running`, handled entry linked, depth, and
  `th.base`). The tail writes the loop frame's last snapshot, loads BASE from `th.base` and
  jumps into the loop trace. A helper instead of an inline frame push keeps the push in one
  place (`vm::generator::push_traced`, next to `push_frame`) and the backends' change to one
  load; the exit restore needs no `GEN` frame markers, because the only failure point (no room,
  recursion limit) is before the push and exits inside the inlined body, whose generator
  marker re-executes the `SEND`.
- **Return link from a `GEN` frame.** The existing `DownRec` tail serves a generator frame
  resumed by a Python `SEND`: the recorder guards the info word (resumer kind) and the frame
  object, and `gen_retire` finishes the object before the tail pops the frame. The engine arms
  the `SEND`'s jump target as the continuation (as it arms a `Py` caller's resume pc).
- **Only recursion.** The call link is taken only for the loop frame's own code: a generator
  whose body yields back to its consumer soon is better inlined (the body's back edges
  unrolled), and recursion is the case inlining cannot cover.
- **Fragments stay refused.** Side and continuation recordings of non-fed generator code that
  end at a `YIELD` or would stitch before a call abort (`generator fragment`).
- **Fresh objects and returns in the IR.** A generator function's plain positional call is
  `gen_new` plus image stores (not `CALLG`), and an inlined body's `RETURN` finishes the object
  with two stores and continues as `deliver` does; both serve coroutines (`await` of a coroutine
  that never suspends) too.

## Consequences

- Recursion through `yield from` keeps the loop trace, the recursing path, the child's start
  and its return in machine code; only yields up the chain (one per solution) go through the
  interpreter.
- A `GEN` frame pushed by a trace is indistinguishable from the interpreter's: frame walks,
  tracebacks, `gi_running`, `gi_frame` and the recursion limit see the same state.
- `X2_JIT_NORECLINK` turns the call link off with the other recursion links.
