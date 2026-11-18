# 0114 — A native `am_send` step for awaitable iterators; recorded async-generator steps

## Context

`await fut` on an asyncio `Future` (or `Task`) drives the `FutureIter` its native
`__await__` returns. CPython steps it through `am_send`, which returns the result without an
exception (`PYGEN_RETURN`). x2 had no such slot: `SEND` called `FutureIter.__next__`, which
raised `StopIteration(result)`, and `SEND` caught it and read `.value` — an exception object,
a catch and an attribute lookup on every await of a done future (and on every wake-up of a
coroutine waiting on a future). The trace recorder could not record the `SEND` at all
("coroutine operation"), so loops over awaits never closed.

The async-generator recorder (ADR 0091) handled `async for` over an async generator whose hooks
were set up and which was registered for finalization; a fresh async generator per loop
iteration, its exhaustion, and explicit `asend()`/`__anext__()` calls aborted.

## Decision

- **`vm::coro::NativeSend`.** A module that installs a native awaitable iterator type
  registers, per type key, its `send` step (yielded / returned / error, CPython's `am_send`),
  a read-only `ready` test (sending `None` now returns without running Python or raising), the
  awaitable types whose native `__await__` returns it, and `awaited`/`await_ready`: the result
  `await x` gives at once for a ready awaitable (with the effects of `__await__` and the first
  send) and its read-only test. A process-wide registry of a few write-once slots (one entry
  per key; every interpreter registers the same functions for its own instance of the type; read
  without a lock)
  serves `SEND`'s slow path (`coro::send_iterator`), so a returned result never becomes an
  exception, and the JIT. `_asyncio` registers `FutureIter` (`iter_am_send`, which `__next__`
  now wraps; `Future` and `Task` as awaitables). Rejected: a new type slot in `objects` (every
  type pays a word for one native type) and special-casing `_asyncio` in the VM (the VM
  cannot depend on `builtins`).
- **Recorded awaits of native awaitables.** `await x` of an exact registered awaitable whose
  result is ready at recording, in the compiler's `GET_AWAITABLE`/`LOAD_NONE`/`SEND` shape, is
  the `await_ready` helper (its exact type guarded; `MISSING`, nothing done, exits before the
  `GET_AWAITABLE`): the iterator is never made and the `SEND` is recorded as its jump with the
  result, untyped (its readers unbox it by their own values). Between the two nothing may take
  a snapshot: the interpreter's register holds the iterator there, the slot map the result, so
  an exit at the `LOAD_NONE` or the `SEND` would resume `SEND` on the result (x2-w25 unboxed
  the result at the `SEND` as the iterator's type and exited there: `'int' object is not an
  iterator`). Otherwise `GET_AWAITABLE` is the `await_iter` helper; `SEND` of `None` into a registered
  iterator whose result is ready is the `native_send_ready` helper, which returns `MISSING`
  (nothing done, the trace exits before the `SEND`) when the result is not ready. A step that
  would yield suspends the frame and is not recorded.
- **Async-generator steps.** A fresh async generator's first step looks its hooks up through
  the `agen_hooks` helper (which may call `firstiter`) and its first recorded suspension
  registers it for finalization (`gen_register`), as the interpreter's `asend()` and
  `suspend` do. `asend(v)` and `__anext__()` calls on an exact async generator make the same
  sunk awaitable as `AITER_NEXT`, with `v` as its payload, which the inlined body receives in
  its send slot. The body's `RETURN` closes the object and raises `StopAsyncIteration` at the
  `SEND` through `raise_caught` into the loop frame's handler (the `async for`'s), the
  exception made by `agen_exhausted`. An `await` inside the body still ends the recording.
  The `SEND` driving an `athrow()`/`aclose()` awaitable is the interpreter's step (`CALLG`,
  its async generator resumed in a nested driver) in the loop frame (Nov 18, corpus
  `t4/async/agen_athrow_loop.py`); inside an inlined frame it ends the recording. Inlining
  the thrown-into body needs a frameless `athrow` resume in the interpreter, which
  `asend` has (`resume_from_asend`) and `athrow` does not.

## Consequences

- `await fut` of a done future costs one native call in the interpreter and two helper calls
  in a trace; asyncio code that waits on futures does not raise `StopIteration` on wake-up.
- Loops over awaits of done futures and over fresh async generators record and close.
- `FutureIter` keeps CPython 3.15's semantics: a done future's result is returned every time.
