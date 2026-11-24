# 0121 — Frameless asyncio task steps: `Context.run` and `Task.__step` as continuation frames

Status: accepted; slices 1–4 built (see Slices).

## Context

Every `await` that really suspends returns to asyncio's event loop, and the loop resumes the
task through two native calls: `BaseEventLoop._run_once` pops a `Handle` and calls
`Handle._run`, whose `self._context.run(self._callback, *self._args)` is `Context.run`
(native, `builtins::stdlib::contextvars::context_run`), whose callback is the task's step
wrapper (`asyncio.rs` `step_wrapper_call` → `task_step_impl`), which resumes the coroutine with
`generator::resume_native_as` in a nested interpreter driver. On return the step's
bookkeeping (`handle_step_result`: `add_done_callback` on the awaited future, or
`loop.call_soon(step)` after a bare `yield`, or `set_result`) runs natively and may call
Python (`call_soon` is a Python method of `BaseEventLoop`).

Measured (Linux w36, M instructions, 100,000 task lifecycles of `gather` over
`asyncio.sleep(0)`): CPython 4,636, x2 `--jit=off` 7,491, `--jit=on` 7,150. The JIT gains
almost nothing because the recorder cannot follow either native call:

- inside an inlined `Handle._run`, `Context.run` is a `CALLG` (refused at inline depth > 0:
  `generic instruction in an inlined frame`, 104 aborts in `gather_10000`), so `_run_once`'s
  loop trace ends at `handle._run()` and is retired for its exits;
- a trace cannot resume the coroutine inside a native call: an exit inside the coroutine body
  would have to rebuild the Rust activations of `Context.run` and `__step` below it, which no
  exit can do, and the suspended-generator exit (ADR 0092, jit-ir.md §5.8: write the image
  back, re-execute the consumer) would re-run `Context.run` and `__step`'s prologue
  (`enter_task` raises when a task is already current; the context is already entered).

The interpreter pays for the same structure: a native floor capture, a nested driver and two
Rust frames per step.

## Decision (proposed)

Make both native calls *frameless* in the interpreter, so the whole step is ordinary frames on
the value stack, and then let the recorder inline them like any frame.

1. **`Context.run` of a Python callable** pushes the callee's frame above a continuation frame
   (`FrameKind::Cont`, a new `CONT_CONTEXT` kind next to `CONT_INIT`, vm/frame.rs) that holds
   the context; entering sets the thread's context, the continuation's return and unwind paths
   restore the previous one (`context_run`'s `exit` today). A native callable keeps the native
   path.
2. **A task step** (`TaskStepMethWrapper` called with no argument, from `Context.run` or
   directly) runs `task_step_impl`'s prologue natively and then pushes the coroutine as a
   `GEN` frame with a new resumer flag `INFO_TASK_RESUMER` (vm/generator.rs, beside
   `INFO_CALL_RESUMER`), its caller the frame that made the call. `deliver` for that flag hands
   a yield, a return or an exception to `handle_step_result`/`set_result`/`step_failed` and
   then returns `None` to the caller frame; where that bookkeeping calls Python
   (`loop.call_soon`), it is pushed as a frame too (the step's result is discarded through
   `CONT_DISCARD`).
3. **Recorder.** `Context.run(f, *args)` with a Python `f` is recorded as two helpers
   (enter, leave: no Python, no allocation that escapes) around an inlined call of `f`, its
   frame flagged as the `CONT_CONTEXT` continuation's callee (as `__init__` frames carry
   `FRAME_CONT` today); a task step of an exact native `Task` whose coroutine is an exact
   suspended coroutine is recorded as the prologue helper plus an inlined generator frame with
   consumer flags `INFO_TASK_RESUMER`: its exits are ADR 0117 running exits (the restore pushes
   the coroutine with the recorded flags, `push_traced` takes them as given), its `YIELD` of a
   future or `None` records the step-result bookkeeping as calls (`add_done_callback` native
   with a trace body, `call_soon` inlined). Running snapshots then also carry the
   continuation frame below the coroutine (a function-frame marker with `FRAME_CONT` and the
   context in its saved word), so `F` markers may precede `G` markers in that one shape; the
   verifier and `exit::restore` learn the order "F (cont) G … F".

## Soundness notes

- The interpreter's observable behaviour must not change: `Context.run` still raises
  `RuntimeError` for an entered context, `sys._getframe()` inside a step sees the coroutine's
  frame with the event loop's frames below it (CPython shows `Handle._run` and `_run_once`
  below the coroutine too; the native frames were invisible already), tracebacks of a failing
  step are unchanged (the task stores the exception; `__step` frames never appear in CPython's
  tracebacks either), and `sys.setrecursionlimit` counts the coroutine frame as before.
- Re-entrancy: a step is never resumed while running (`enter_task`'s check stays in the
  prologue helper, guarded by the recorder on the recorded state).
- jit.md §10.4 holds: the coroutine object is `Running` only once its frame exists; inside a
  trace it stays `Suspended` as for every inlined body; exits write its image then push it.

## As built

- **Task steps (slice 2, built first).** `call::call_ex_from_frame` asks `_asyncio`'s hooks
  (`vm::generator::TaskStepHooks`, installed with `VmThread::set_task_step_hooks`): `probe`
  recognises `Context.run(step)` (or `Context.run(wakeup, fut)` with an exact future finished
  with a result) of a native task whose coroutine is an exact `Created`/`Suspended` coroutine,
  the task pending with no cancellation request, its loop running and no task current; the
  frame must fit. `enter` makes the context current (`contextvars::run_enter`, no list),
  handles the wake-up's future, `enter_task`, clears `_fut_waiter`, and returns the previous
  context, which the `CALL_EX` keeps in one of its spare header words
  (`generator::task_saved_slot`, never its A). The coroutine is pushed as a `GEN` frame with
  `INFO_TASK_RESUMER` (+ `INFO_ITER_WIDE`); its yield/return (`deliver_task`) or escaping
  exception (`task_unwound`, from the unwinder) calls `finish`: `task_step_impl`'s tail,
  `leave_task`, `Context.run`'s exit; the `CALL_EX` then gives `None` or raises at itself.
  Anything else (no hooks, a Python `Task` subclass's own step, `throw`, no room) takes the
  native path unchanged. `abandon` undoes `enter` for a JIT exit that leaves the coroutine
  suspended (slice 4).
- **`Context.run` of a Python function (slice 1).** `call::context_run_from_frame`: the
  context not entered, `f` an exact non-resumable function taking exactly the `*args` (at
  most 8), no keywords: `f` runs as a `CONT_CONTEXT` frame (`vm::frame`, id 12) keeping the
  previous context in its saved word; `return_cont` and the unwinder exit the context
  (`vm::frame::ContextHooks`, installed by `_contextvars`). On the native fallback the
  previous context is a scratch GC root for the duration of the callback: replacing the
  thread's current context can otherwise leave it reachable only from a Rust local.
- **Recorder (slice 3).** `record/calls.rs::context_run`: the same `CALL_EX`, every guard
  first, then the `CONTEXT_ENTER` helper (row 107, guarded `NE MISSING`), then `f`'s frame
  inlined above the caller's top (`AboveResult::Context`, `InlineFrame::context`, one saved
  word); its `RETURN` calls `CONTEXT_EXIT` (row 108). Exits rebuild the `CONT_CONTEXT` frame
  (FrameData flags `CONT_CONTEXT | FRAME_CONT`). Links, elided raises, `raise_through`, inner
  closes, consumer marks and side traces are refused while such a frame is open.

## Slices

1. `CONT_CONTEXT` in the interpreter. Built (w43-linux); corpus
   `t6/asyncio_native/context_run_frames.py`; 1,000 jitfuzz programs on w43: no finding.
2. `INFO_TASK_RESUMER` in the interpreter. Built (w41-linux); corpus
   `t6/asyncio_native/task_steps.py`, `task_step_errors.py`; arm64 x2-w35 `test_asyncio`
   `test_tasks` 1,133 / `test_futures` 189 ok in `--jit=off`, `--jit=on`, `--jit-stress`;
   1,000 jitfuzz programs on w41: no finding of this slice (four baseline-tier class-mutation
   findings, `cmutb`, belong to the baseline tier).
3. Recorder: `Context.run` of a Python callee inlined. Built; corpus
   `t6/asyncio_native/context_run_traced.py`.
4. Recorder: task steps inlined. Built: `calls::task_step` (rows 109–111: probe, every
   guard, then enter), the coroutine a generator body above the inlined `Handle._run`
   (suspended snapshots with function-frame markers before the generator markers;
   `exit::restore` abandons the step and the interpreter runs the `CALL_EX` again), its
   `YIELD`/`RETURN` calling the step's `finish` (`Recorder::finish_task_step`). A body that
   returns after an earlier step (the result to the Task, its callbacks scheduled by
   `finish`) is recorded since w53: a resumed body whose code has handlers guards its
   handled-exception entry empty on entry (`gen.exc`), and `YIELD`s in try bodies are
   recorded (asyncio's `Queue.get`/`put`). Calls and raising helpers in a task-step body above
   inlined frames are refused; corpus `t6/asyncio_native/task_step_traced.py`,
   `task_step_return.py`.

## Consequences

- The interpreter saves a native floor, a nested driver and two Rust frames per step.
- With slices 3–4, `_run_once`'s loop records through `Handle._run`, the step and the
  coroutine's body up to its next real suspension, which is where the time goes in
  `gather`, `TaskGroup` and `Queue` with suspending producers.
