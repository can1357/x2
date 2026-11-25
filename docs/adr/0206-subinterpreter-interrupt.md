# 0206 — Subinterpreter interruption (`_x2.interrupt`)

## Context

Hosting multiple eval kernels as subinterpreters in one `x2` process requires cancelling a
running kernel from the host without sending a process-wide `SIGINT` to the main interpreter.
ADR 0194 §4 added a cross-thread stop request (`VmThread::set_stop_request`) so
`node:worker_threads`' `Worker.terminate()` raises `SystemExit(1)` at a worker's next poll,
including out of JIT traces, a parked JS event loop and `Atomics.wait`. Python subinterpreters
need the same capability for `KeyboardInterrupt`, plus wake-ups out of x2's blocking Python
natives (`time.sleep`, `_thread` locks/conditions/events/joins, `queue`, `select`/`poll`/
`kqueue`/`epoll`/`selectors`, `socket` I/O, `os.waitpid`/`wait*`/`subprocess`, blocking pipe
reads/writes, and `_interpqueues`/`_interpchannels`).

## Decision

1. **Public x2-only API: `_x2.interrupt(id, /)`.**
   - Raises `KeyboardInterrupt` in the thread running the outermost active
     `_interpreters.exec`/`call` in interpreter `id` (the earliest entry still running) at that
     thread's next poll, JIT traces included.
   - Returns `True` if a running thread was signalled, or `False` if interpreter `id` is idle
     (leaving nothing pending to fire on a later `exec`/`call`).
   - Raises `_interpreters.InterpreterNotFoundError` for unknown ids (and the same
     `TypeError`/`OverflowError`/`ValueError` validation as `_interpreters` for invalid id
     arguments), and `RuntimeError` when `id` names the caller's own interpreter.
   - Calling `_x2.interrupt(0)` from a subinterpreter returns `False`: the main interpreter is
     not entered through `_interpreters.exec`/`call`, and its `SIGINT` handling is unchanged.
   - Threads started inside the subinterpreter with `threading` are never targeted, matching
     `SIGINT` going only to the main thread.

2. **Generalized stop-request machinery (`vm::threads::StopKind`, `StopSignal`).**
   - `VmLocal.stop` holds one optional `Arc<StopSignal>` per `StopKind`
     (`SystemExit` for `Worker.terminate`, sticky until removed; `KeyboardInterrupt` for
     `_x2.interrupt`, one-shot and consumed when delivered). Keeping separate slots ensures a
     JS worker running inside a subinterpreter does not clobber the interpreter's interrupt
     slot, and consuming `KeyboardInterrupt` on delivery lets `except KeyboardInterrupt:` /
     `finally:` blocks (including `subprocess.run`'s `kill()` + `wait()` cleanup) run normally
     without re-raising.
   - `POLL_ASYNC_EXC` stays inside `Thread::TRACE_POLL_BITS`, so baseline and tracing JIT loops
     exit immediately into `VmThread::service_poll`. `service_poll` clears `POLL_ASYNC_EXC`
     only when it reaches the async-exception branch (not at the top of `service_poll`), so an
     early error from collector queues or signals cannot drop a pending stop request.

3. **Active entry tracking in `vm::interpreters`.**
   - Each subinterpreter `Entry` records its active `enter` calls (`Vec<ActiveEntry>`, earliest
     first), allocated when `enter` claims the interpreter and removed under `REGISTRY` before
     `threads::finish` frees the `ThreadState`. Publishing the `Arc<StopSignal>` at claim time
     eliminates any race between `_interpreters.is_running(id)` returning `True` and the thread
     attaching its `ThreadState`.
   - `interpreters::interrupt` triggers `active.first()`'s `StopSignal`, sets `POLL_ASYNC_EXC`
     on the attached thread's poll word, and calls `gil::wake_signal` on its `WaitWord`—all
     under `REGISTRY` without taking the target's GIL. `destroy()` does not register an active
     entry.

4. **Waking blocking natives without process-global OS signals.**
   - **`VmThread::park` waits** (`time.sleep`, `_thread.Lock`/`RLock`, `threading.Condition`/
     `Event`/`Thread.join`, `queue.Queue`, `_queue.SimpleQueue`, `_imp.acquire_lock`, and
     `_interpqueues`' Python wait loop): `park` checks any installed `StopSignal::is_pending()`
     alongside `POLL_SIGNAL` and returns `Wait::Interrupted` when woken by `gil::wake_signal`.
     `_thread::after_wait` likewise services pending stops.
   - **Blocking POSIX syscalls** (`select.select`, `select.poll`, `select.kqueue`,
     `select.epoll`, `selectors`, `socket` I/O including blocking `recv`/`send`/`accept`/
     `connect`, `os.waitpid`/`wait`/`wait3`/`wait4`/`waitid`/`subprocess`, and blocking
     `posix::fd` `read`/`write`): each `StopSignal` lazily opens a non-blocking, close-on-exec
     wake-up pipe only when a targeted thread enters a blocking POSIX syscall. Non-blocking
     `exec`s, the main interpreter, and `threading` threads never open a pipe and take the
     original unmodified path.
     - `select.select` and `select.poll` include the wake pipe's read end directly.
     - `select.kqueue` (after applying non-empty `changelist` with zero timeout), `select.epoll`,
       `socket` readiness waits (including blocking sockets and temporary non-blocking
       `connect`), and blocking descriptor `read`/`write` wait via
       `poll([target_fd, wake_fd])`.
     - Blocking `os.waitpid(pid > 0, 0)` (used by `subprocess.Popen.wait` / `subprocess.run`)
       waits on `kqueue(EVFILT_PROC | NOTE_EXIT, wake_fd)` on macOS and `pidfd_open` + `poll`
       on Linux; `waitpid(pid <= 0)` and `wait`/`wait3`/`wait4`/`waitid` probe with `WNOHANG`
       between `VmThread::park` sleeps (1–20 ms backoff, woken immediately via `WaitWord`).
     - `_interpchannels`' blocking `send` already services polls between 20 ms condition
       variable slices and checks polls before enqueueing.
   - **Why a wake pipe for these natives:** they wait in `poll`/`kevent` already, so a
     descriptor wakes them without signals. Calls that only a signal ends (C code with the GIL
     released, `fcntl.flock`/`lockf`, `os.system`) are ended by ADR 0209's thread-directed
     `SIGURG` kicks, which swallow x2's own deliveries, resend against signal-before-syscall
     races and go only to threads that armed them.

5. **C extensions with the GIL released** (amended by ADR 0209).
   - A system call that C code blocks in with the GIL released fails with `EINTR` when the
     thread is interrupted (ADR 0209), and `PyErr_CheckSignals` in the extension's retry loop
     raises the `KeyboardInterrupt`. CPU-bound C code, and C code that retries `EINTR` without
     calling `PyErr_CheckSignals`, runs until it returns to a VM poll.

## Consequences

- Host runtimes can cancel a busy or blocked subinterpreter kernel with `_x2.interrupt(id)`
  and reuse the subinterpreter immediately afterwards, without affecting the main interpreter
  or sibling subinterpreters.
- Main-interpreter behaviour, `SIGINT` handling, `node:worker_threads`' `Worker.terminate()`,
  and CPython 3.15 compatibility for `_interpreters` stay unchanged.
- Non-blocking or park-only subinterpreter workloads pay zero file descriptors; blocking POSIX
  syscalls in a subinterpreter lazily allocate one pipe per active `enter` call and close it on
  exit.
