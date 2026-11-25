# 0209 — Thread-directed wake-up for `_x2.interrupt` (`SIGURG` kicks)

## Context

ADR 0206 interrupts a subinterpreter's `_interpreters.exec`/`call` thread at its next poll and
wakes it from x2's blocking natives through `WaitWord`s and a lazy wake-up pipe. Three kinds of
blocking stayed out of reach, so an eval kernel hosted as a subinterpreter could hang its host's
cancel request:

- C code blocked in a system call with the GIL released (`Py_BEGIN_ALLOW_THREADS`): a C
  extension reading a pipe or a socket, a `ctypes` foreign call.
- x2 natives that block in libc without a wake-up descriptor: `fcntl.flock`/`lockf` and
  `os.lockf` waiting for another holder, `open` of a FIFO, `_multiprocessing` semaphores,
  `signal.pause`.
- `os.system`, which waits inside libc `system()` unless the interpreter has private OS state
  (ADR 0207).

A blocking system call only returns early when a signal handler runs on the blocked thread. ADR
0206 §4 rejected `pthread_kill` for fear of user handlers, races and spurious `EINTR` in C code;
this ADR addresses each.

## Decision

1. **The kick: `SIGURG` sent to one thread (`pal::signal::kick`).**
   - `SIGURG`'s default action ignores it and programs rarely handle it; the Go runtime preempts
     goroutines with it for the same reasons. No x2 component (libuv included) uses it.
   - `kick::send(target)` installs x2's handler on first use (`SA_SIGINFO | SA_ONSTACK`, no
     `SA_RESTART`, so the interrupted call fails with `EINTR`), counts one outstanding kick in
     the target's slot and calls `pthread_kill`. Nothing is installed until an interrupt first
     needs a kick, so processes that never interrupt a blocked thread keep `SIGURG`'s original
     disposition.
   - The handler takes one outstanding kick of the receiving thread (a fixed table of 256 slots
     keyed by `pthread_self()`, claimed under a lock, freed by their own thread with
     `kick::forget_current` once every kick arrived) and returns. Any other delivery goes to the
     forwarded disposition, read through a sequence lock: a Python handler from
     `signal.signal(SIGURG, h)` (the `_signal` bridge), a C handler, or `SIG_DFL`/`SIG_IGN`,
     which ignore it. x2's kicks therefore never reach a Python handler, and a real `SIGURG`
     still runs `h` in the main interpreter.
   - `kick::sigaction` replaces `sigaction(2)` for `SIGURG` once the handler is installed: it
     reads and writes the forwarded disposition and leaves the OS one alone. `_signal`
     (`signal`, `getsignal`'s startup snapshot, `siginterrupt`, finalization and teardown) and
     `PyOS_getsig`/`PyOS_setsig` go through it, so `signal.getsignal(SIGURG)` stays `SIG_DFL`
     until a program sets it.

2. **Arming (`StopSignal::arm_kick`/`disarm_kick`, `VmThread::arm_interrupt_kick`).**
   - A thread arms its `KeyboardInterrupt` stop (ADR 0206) only around blocking calls that
     `EINTR` ends and whose callers then service polls. Under the stop's `kick` lock it records
     `pthread_self()`; it disarms under the same lock before its thread can end, so a held lock
     keeps the handle valid for `pthread_kill`.
   - Threads `_x2.interrupt` cannot target (the main interpreter, `threading` threads, idle
     interpreters) have no `KeyboardInterrupt` stop and arm nothing; `Worker.terminate`'s
     `SystemExit` stop is never armed.
   - Armed regions:
     - C code: `PyEval_SaveThread` (and `PyEval_ReleaseThread`, `PyEval_ReleaseLock`,
       `PyGILState_Release`, which call it) arms; `PyEval_RestoreThread` disarms. A
       `PyGILState_Release` that hands the GIL back to an x2 native's own release (`borrowed`)
       does not arm.
     - x2 natives: `release::interruptible` is `released` with the kick armed. `release::syscall`
       (PEP 475's retry loop: `fcntl.flock`/`lockf`/`fcntl`, `open`, Linux `sigwaitinfo` and
       every other caller) uses it, as do `os.lockf`, `_multiprocessing`
       semaphore waits, `signal.pause` and `ctypes` foreign calls.
   - `os.lockf` now runs the poll service on `EINTR` before raising `OSError`, as CPython's
     `PyErr_SetFromErrno` runs `PyErr_CheckSignals`; a pending interrupt (or a handler's
     exception) wins.

3. **Sending and resending.**
   - `StopSignal::trigger` (now `self: &Arc<Self>`) marks the stop pending, writes the wake pipe
     (ADR 0206), then kicks the armed target if any. A target that arms while its stop is
     already pending registers itself instead.
   - Either way the stop joins the kicker's list: one thread (`x2-interrupt-kick`, started on
     first use, restarted lazily in a forked child) resends a kick every 50 ms to each listed
     stop that is still pending and armed, and drops the others. A kick that lands just before
     the target enters its system call is thus repeated within 50 ms; resending ends once the
     target attaches (disarms) or the stop is consumed.

4. **Raising from C: `PyErr_CheckSignals` and `PyOS_InterruptOccurred`.**
   - `PyErr_CheckSignals` on a thread with a pending `KeyboardInterrupt` stop requests
     `POLL_ASYNC_EXC` and services polls: it raises `KeyboardInterrupt`, consumes the stop and
     returns -1. C extensions call it in their `EINTR` loops, so `read` → `EINTR` →
     `Py_END_ALLOW_THREADS` → `PyErr_CheckSignals` ends the call. Elsewhere it is unchanged.
   - `PyOS_InterruptOccurred` returns 1 for a pending stop of the calling thread and consumes it
     (the caller raises `KeyboardInterrupt` itself), besides SIGINT on the main thread.

5. **`os.system` in an interruptible thread.** On a thread with an interrupt signal (an
   `_interpreters.exec`/`call` thread of a subinterpreter), as with private OS state, `os.system`
   spawns `/bin/sh -c <command>` with `posix_spawn` (on every platform; ADR 0207's Linux
   `fork` path is gone) and waits with ADR 0206's interruptible `waitpid`. The status encoding is
   `system()`'s. When it can be interrupted the shell leads its own process group
   (`POSIX_SPAWN_SETPGROUP`); an interrupt `SIGKILL`s the group, reaps the shell and raises
   `KeyboardInterrupt`. The main interpreter keeps libc `system()`.

## Consequences

- `_x2.interrupt` ends C code blocked in a system call, `fcntl.flock`/`lockf`, `os.lockf`,
  FIFO opens, `_multiprocessing` semaphores, `signal.pause`, `ctypes` calls and `os.system`
  within milliseconds (50 ms when the kick races the call), and the subinterpreter runs the next
  `exec` normally.
- Main-interpreter behaviour is unchanged: it arms nothing, and `SIGURG` keeps its disposition
  until some subinterpreter is interrupted while armed. After that, `SIGURG` is caught
  process-wide, so a real `SIGURG` interrupts blocking calls on whichever thread receives it
  (x2 natives retry them per PEP 475).
- What still runs until it returns:
  - CPU-bound C code with the GIL released, and C code that retries `EINTR` without calling
    `PyErr_CheckSignals` (or checks nothing at all). The pending interrupt is raised at the next
    poll after it returns.
  - libc calls that retry `EINTR` internally: `getaddrinfo` (`socket.getaddrinfo`), glibc's
    `sigwait`, and `termios.tcdrain`, which x2 does not arm.
- A kick in flight to a thread that blocks `SIGURG` with `pthread_sigmask` stays outstanding:
  that thread's next real `SIGURG` is swallowed instead. A real `SIGURG` that coalesces with an
  outstanding kick is lost, as POSIX coalesces pending signals.
- Code that calls `sigaction(SIGURG)` itself (`faulthandler.register(SIGURG)`, libuv signal
  watchers, C extensions bypassing `PyOS_setsig`) replaces x2's handler; kicks then reach that
  handler.
- `os.system` in an interruptible thread runs the shell in a background process group: a
  command reading from a controlling terminal stops with `SIGTTIN`.
