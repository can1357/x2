# 0196 — JS async generator `next()` calls and promise jobs resume frames without nested drivers

## Context

JS async functions and async generators are only ever resumed by the `asyncfn` driver from
Rust. A `for await` step in JS async code is now one `YIELD … JS_AWAIT_NEXT` whose request
goes straight to the awaiting driver and whose serving is a tail call (no native nesting per
pipeline stage), but two paths still entered a nested interpreter activation (a native floor
capture and a fresh dispatch loop) per resumption:

- An explicit `ag.next(v)` call (PLB's `coro-prime-sieve` filters with
  `(await ch.next()).value`; `async_generator.js` primes the pipeline the same way) was
  `CALL_METHOD_NATIVE` → `ag_next` → `enqueue` → `drain` → `resume` → `generator::send` →
  `resume_native_as` → `frame::run_nested`, nesting one activation per chained stage (up to
  10 k native frames, with a conservative native-stack scan per collection that grew with the
  depth; `RESUME_STACK_RESERVE` deferred requests near the end of the native stack).
- Every microtask that resumed a frame (an `await`'s continuation, a `DIRECT` request's
  answer) ran `host::run_job` → `promise::run_job` → `asyncfn::step` → `send` → `run_nested`:
  one activation per job.

Baseline code also paid an entry and an exit per resumption at loop headers and re-entry
points that reach a coroutine's or async generator's `YIELD`, which has no template.

## Decision

- **`ag.next(v?)` on an idle async generator runs the generator's frame in the caller's
  driver.** The `CALL_METHOD_NATIVE` flag `AUX_ASYNC_NEXT` (the wrapper's `next` method), in
  the generic variant, serves the request when the wrapper has no request pending and is not
  started or suspended at a `yield`, and no recording, tracing or monitoring is active: the
  request's promise is made and queued inline, the state becomes `EXEC`, and the raw
  generator's `GEN` frame is pushed above the caller with `INFO_JS_ASYNC_RESUMER`, the wrapper
  kept in the call window's spare header word (`task_saved_slot`, as a task step keeps its
  context). Whatever leaves the frame (a plain yield, an `await` or `for await` step, a
  return, or an exception through the unwinder's `async_next_unwound`) is finished exactly as
  `drain`, `resume` and `serve_tail` finish a native resumption (`finish_next_in_driver`), and
  the call gives the promise and continues after itself; an uncatchable exception raises at
  the call. Anything else, or a frame that does not fit, takes the native call unchanged. The
  baseline tier leaves these sites to the interpreter.
- **One persistent driver runs the microtasks that resume frames.** In the microtask phase of
  a checkpoint, an `Await` or fulfilled `AwaitValue` reaction or a `Resume` job whose driver's
  frame is suspended (a driver promise's coroutine, or the raw generator of an async generator
  serving a request) starts `generator::run_job_driver`: one nested driver whose bottom frame
  is that object's `GEN` frame with `INFO_NATIVE_RESUMER | INFO_JOB_RESUMER` and the driver in
  one saved word below its header. Leaving the frame finishes the microtask as `step` would
  (`job_left`: an `await`/`for await` step subscribes the driver, anything else settles it)
  and then, unless an exit is requested or a recording or a tracing function is active,
  goes on with the microtasks that follow (`host::next_job_resumption`): any other job runs
  natively in its own context, as the host's loop runs it, and the next such resumption is
  popped and its frame pushed in the same place without leaving the dispatch loop (a frame
  that does not fit stays queued for the host's loop). A completion error, or the error of a job
  run in between, leaves the driver with `ERR` and the host reports it as that job's error.
  Microtasks run in the same order as before: the host's loop would have popped the same
  job next. That loop saves the context and logical stack of the checkpoint's starter once
  for the phase, not per job.
- **`done` and `value` are interned once** at install for `for await` steps.
- **Baseline anchors.** A loop header or re-entry point of a coroutine or async generator
  whose straight-line path reaches a `YIELD` within eight instructions (in JS a `SEND` counts:
  an awaited promise always suspends) gets no OSR slot, except under `--baseline=always`.

## Consequences

- An explicit `next()` pipeline of async generators runs at constant native-stack depth, and
  a checkpoint's microtasks from the first frame-resuming one on cost one activation instead
  of one per resumption, however they interleave with other jobs.
- The JIT is unchanged: a recording sees the native `next` call, and loops whose header sits
  on a `YIELD` are still given up at their first recording ("empty trace"). Inlining `await`
  in traces needs virtual promises and is not attempted.
- Python asyncio tasks already step in the driver (ADR 0121), `async for` over Python async
  generators too (ADR 0091), and Python `g.send(x)` / `g.__next__()` resume in the driver
  (`AUX_GENERATOR_STEP`); Python coroutines driven by the JS host now also run in the job
  driver.
- New `FrameInfo` flags: `INFO_JS_ASYNC_RESUMER` (1 << 9) and `INFO_JOB_RESUMER` (1 << 10); a
  job driver's frame keeps one saved word below its header (`JOB_SAVED_SLOTS`), which the
  collector reports with it. The JIT's return-continuation test treats
  `INFO_JS_ASYNC_RESUMER` frames as returning into a call, not a `SEND`.
