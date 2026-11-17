# 0091 — `async for` steps resume the async generator in the consumer's driver

## Context

`async for` over an async generator compiles to `AITER_NEXT` (which calls `__anext__` and
gets an `async_generator_asend` awaitable) and a `SEND` delegation loop over that awaitable.
`SEND` handled only exact generators and coroutines in place (`resume_from_send`); for the
awaitable it took the protocol path: `asend.__next__` resumed the async generator in a nested
driver (`resume_native`), a plain `yield` became a `StopIteration(value)` that the awaitable
raised and `SEND` caught and unpacked. Every item cost an exception object, a nested driver
activation and an attribute lookup, and the trace recorder, which follows the interpreter
instruction by instruction in one driver, could not record the step at all.

## Decision

- **`SEND` pushes the async generator's frame.** When the delegate is an exact
  `async_generator_asend` that is not closed and its async generator is suspended (or created,
  with `None` to send) and not running (on the awaitable's first step: no `ASYNC_RUNNING`),
  `SEND` (generic variant) acquires it as `asend_send` does (first step: `ASYNC_RUNNING` set, the
  awaitable `ACTIVE`; the payload is sent when `None` was) and pushes the `GEN` frame with
  `INFO_ASEND_RESUMER` (and `INFO_ITER_WIDE` for a `WIDE` `SEND`). Anything else, a frame that
  does not fit or the recursion limit, takes the protocol path unchanged, which raises where
  CPython does.
- **Leaving the frame applies `async_result`.** `deliver` (generic variants only; `YIELD`'s
  fast variant bails for such a frame) finds the awaitable in the resuming `SEND`'s B: a yield
  at a delegated `YIELD` (an `await` inside the async generator) writes `SEND`'s A and falls
  through, the awaitable staying active; a plain yield completes the step (`ASYNC_RUNNING`
  cleared, awaitable closed) and continues at `SEND`'s jump target with the value in A; a
  return closes the async generator (`ASYNC_CLOSED`), completes the step and raises
  `StopAsyncIteration` at the `SEND` (published first). An exception leaving the frame is
  finished by the unwinder (PEP 479 first), then `generator::asend_unwound` closes the async
  generator for `StopAsyncIteration`/`GeneratorExit` and completes the step.
- **No `StopIteration` is created** for a plain yield, so `sys.settrace` sees no `exception`
  event and `sys.monitoring` no `STOP_ITERATION` in the consumer, as in CPython.

## Consequences

- `async for` and async comprehensions over async generators run without nested drivers,
  and the recorder can follow a step (recorded in a later batch).
- `athrow`, `aclose`, `asend` driven from Rust (`send()` on the awaitable) and every
  non-plain case keep the protocol path.
