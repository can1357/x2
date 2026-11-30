# 0122 — Remote debugging (`sys.remote_exec`, `_remote_debugging`) over a cooperative channel

Status: accepted (Nov 18). Supersedes ADR 0043's "`profiling.sampling` stays unavailable" and
ADR 0047's "`remote_exec` stays absent".

## Context

CPython 3.14+ debugs and profiles a running interpreter from another process without the
target's help:

- `sys.remote_exec(pid, script)` (PEP 768) finds the target's `PyRuntime` section, follows the
  `_Py_DebugOffsets` it holds to the main thread state, writes the script path into that thread
  state's `remote_debugger_support` buffer, sets `debugger_pending_call` and an eval-breaker bit
  with `process_vm_writev`/`mach_vm_write`. The target's main thread runs the script at its next
  eval-breaker check (`_PyRunRemoteDebugger`, `Python/ceval_gil.c`).
- `_remote_debugging.RemoteUnwinder(pid)` reads the target's thread states, interpreter frames,
  code objects and asyncio task lists with `process_vm_readv`/`mach_vm_read` and rebuilds stack
  traces (`get_stack_trace`), asyncio task trees (`get_all_awaited_by`) and the running tasks'
  async stacks (`get_async_stack_trace`). `python -m profiling.sampling` samples it in a loop,
  `python -m asyncio ps|pstree PID` prints the trees, `pdb -p PID` attaches through
  `sys.remote_exec`, and `python -m asyncio` (the asyncio REPL) imports `asyncio.tools`, which
  imports `_remote_debugging` at module level (9 `test_repl` failures).

Neither mechanism transfers to x2: x2's interpreter state (NaN-boxed values, register frames on
a value stack, swapped thread slots, JIT traces) has no stable layout another process could
decode, and a layout description would have to follow every change of the VM. Permission rules
also differ by platform: CPython needs ptrace rights on Linux and the task port (root or an
entitlement) on macOS.

## Decision

x2 implements both interfaces for x2 targets over a **cooperative channel**: the target
answers requests itself at a safe point.

1. **Channel.** Every x2 process started from the command line (the `x2` binary; embedded
   interpreters do not) listens on a Unix-domain stream socket: on Linux the abstract socket
   `@x2-debug-<pid>` (no file; it disappears with the process), on macOS the file
   `/tmp/x2-<uid>/<pid>` (`<uid>` is the target's real user id) in a directory the process
   creates with mode 0700 and refuses when it is a symbolic link, not owned by the user or open
   to group or others. The main thread completes socket setup before returning to Python
   code, so setup does not race the program for descriptors. A listener thread (no Python
   thread state, 64 KiB stack) waits for readiness with `poll` on the socket, then accepts
   without blocking. An idle blocking `accept` on Linux reserves a descriptor that `fstat`
   reports as free but `dup2` cannot claim (`EBUSY`). Each accepted connection is handled
   in blocking mode on its own thread. These threads start with every signal blocked, so a
   signal sent to the process reaches a Python thread or stays pending (`signal.sigpending`),
   as in CPython, which has no such thread. A connection whose peer (`SO_PEERCRED`/`getpeereid`)
   is neither the same user nor root is closed unanswered. The socket is close-on-exec and
   (macOS) unlinked at interpreter exit; a forked child (`os.fork`, `os.forkpty`,
   `PyOS_AfterFork_Child`) closes the inherited socket and binds a new one under its own pid
   before the child hooks run. If socket setup or thread creation fails, the process continues
   without a listener. A stale macOS socket file (a process killed by a signal) refuses
   connections; the socket setup removes the files of pids that no longer exist.
   Requests and replies are length-prefixed binary messages (see
   `crates/builtins/src/stdlib/remote_debugging/channel.rs` and `crates/vm/src/remote.rs`): a
   hello carrying the target's pid,
   version and remote-debug flag, then exec, stack, awaited-by, async-stack, pause and resume
   requests.
2. **Permission checks** (CPython's, adapted): the client must be the target's user or root
   (CPython: ptrace rights / the task port). `PYTHON_DISABLE_REMOTE_DEBUG` (any value, ignored
   under `-E`/`-I`) or `-X disable-remote-debug` (CPython's spelling) makes
   `sys.is_remote_debug_enabled()` false; such a target refuses `remote_exec` with CPython's
   `RuntimeError("Remote debugging is not enabled in the remote process")`, and a caller with
   it disabled raises `RuntimeError("Remote debugging is not enabled")`, as CPython. Stack and
   task inspection stays available, as CPython's memory reads do not depend on the flag.
3. **`sys.remote_exec(pid, script)`** follows `sys_remote_exec_impl`: `os.fsencode` of
   `script`, audit event `sys.remote_exec` `(pid, script)`, the `access(R_OK)` checks
   (`FileNotFoundError("Script file does not exist")`, `PermissionError("Script file cannot
   be read")`), `ValueError("Debugger script path is too long")` at 512 bytes, then the exec
   request. The target's listener stores the path in a one-entry mailbox (a later request
   replaces an unexecuted one, as CPython's buffer does) and raises its own poll bit,
   `POLL_REMOTE`, on the main interpreter's poll word. Only eval-breaker checks run the script
   (`VmThread::service_eval_breaker`: back edges, `SEND`, entry-counter trips, JIT trace exits),
   never a native's signal check (`service_poll`, CPython's `PyErr_CheckSignals`); another
   thread leaves the bit to the main thread, whose switch-in raises it again. The main thread
   then runs, as `run_remote_debugger_script`:
   audit event `cpython.remote_debugger_script` `(path,)`, `io.open_code(path)`, `read()`,
   `close()`, `exec(source, ns, ns)` with a fresh dict (file name `<string>`), every failure
   reported through `sys.unraisablehook` with CPython's messages. The script's frame is pushed
   on top of the interrupted frame, so `sys._getframe(1)` is the frame the main thread was
   running (what `pdb.attach` needs). As in CPython, a main thread blocked in `time.sleep`, a
   lock, `Event.wait`, `join`, `select` or a read is not interrupted: the script runs at the
   first eval-breaker check after the call returns (corpus `remote_exec_blocked.py`, blessed
   against the oracle). Deviation: CPython also checks after every C call returns, x2 only
   at its poll sites (back edges, `SEND`/`yield`, function-entry counter trips, JIT trace
   exits), so straight-line code after a blocking call may run before the script does, and a
   program that ends without reaching a poll site never runs it. Running it from a native's
   signal check instead (as signal handlers run) made it re-enter the I/O layer (`print`
   inside the script during the target's own `print`: "reentrant call inside
   TextIOWrapper").
4. **Inspection.** For a stack, task or pause request the listener takes the interpreter's GIL
   as an *inspector* (`Gil::inspect`: it asks the holder to drop the GIL at once instead of
   after a switch interval, holds it without installing a thread state, and releases it without
   touching the C API lock of ADR 0113). With the GIL held every Python thread is parked at a
   safe point with its frames published, and nothing allocates or collects; the listener walks
   the thread registry (`vm::remote`: the active slot for the last holder, the saved slots for
   the others), the frames' code objects and positions, generator `await` chains and the
   `_asyncio` task registry, reading only, and encodes the result into Rust memory; it never
   runs Python in the target. `pause_threads()` keeps the GIL until `resume_threads()` or until
   the connection closes.
5. **Result shapes** are CPython's: `InterpreterInfo(interpreter_id, threads)`,
   `ThreadInfo(thread_id, status, frame_info)` (native thread ids, newest thread first; only the
   main thread unless `all_threads`, only the thread that held the GIL when the request arrived
   with `only_active_thread`), `FrameInfo(filename, LocationInfo(lineno, end_lineno,
   col_offset, end_col_offset), co_qualname, opcode)`, `TaskInfo`, `CoroInfo`, `AwaitedInfo`
   (one per thread, then thread 0), with CPython's status bits (`MAIN_THREAD`, `HAS_GIL`,
   `HAS_EXCEPTION`, `ON_CPU`/`UNKNOWN` from the OS in CPU and ALL modes) and mode filtering.
   `native=True` adds CPython's `<native>` frame (file `~`) below every frame a native caller
   entered. `opcodes=True` reports the CPython 3.15 opcode of the instruction as `dis` presents
   it (ADR 0094).
6. **x2 ↔ CPython.** An x2 client finds no x2 socket for a CPython (or any other) process
   and raises `RuntimeError("Can't attach to process <pid>: it runs CPython, and x2 attaches
   only to x2 processes")` when the target's executable is a `python*` binary, else CPython's
   `RuntimeError("Failed to find the PyRuntime section in process <pid> on <platform>
   platform")` with "x2 debugging channel" for "PyRuntime section"; a pid that does not exist
   raises the same error at attach time and `ProcessLookupError` once attached (the sampler's
   end-of-target signal). A socket the caller may not open raises `PermissionError`. CPython
   clients attaching to x2 fail in CPython's own way (no `PyRuntime` section).

## Deviations

- **Safe-point sampling.** A sample is taken when the GIL changes hands, not at an arbitrary
  instruction. A thread blocked in a release point (I/O, `time.sleep`, a lock) is sampled where
  it blocked, exactly as CPython; a thread running Python is sampled at its next poll: a taken
  backward branch, `SEND`/`yield`, a function-entry counter trip, a JIT trace's loop guard or
  exit, or a release point. Straight-line code between polls is attributed to the next poll
  site (typically the loop header or the next call), and a native function that runs long
  without releasing the GIL delays the sample until it returns, then reports the caller's
  line. Machine-code frames that a JIT trace inlined are reported as the interpreter frames
  the trace has published (`sys._getframe`'s view). No sample observes the collector's own
  marking or sweeping (it runs without a safe point); with `gc=True` the `<GC>` frame marks
  the frame that started the finalizers and weak-reference callbacks running at the sample
  (`VmThread::gc_frame`, CPython's `gcstate->frame`), so collector-driven Python is
  attributed as on CPython.
- **Cost to the target.** Each sample costs the target one GIL hand-off (two context switches,
  a few microseconds) and, for a thread inside a JIT trace, a trace exit; CPython's sampler
  costs the target nothing. Sampling at 10 kHz slows a CPU-bound target measurably;
  `--blocking` (`pause_threads`) costs nothing extra.
- `THREAD_STATUS_GIL_REQUESTED` is never reported (x2 does not record which parked threads
  wait for the GIL). `is_python_process(pid)` is true only for x2 targets (it opens the
  channel); `get_child_pids` reads `/proc` (Linux) or `proc_listallpids`/`proc_pidinfo`
  (macOS) as CPython does. `get_stats()` reports requests (`memory_reads`), reply bytes
  (`memory_bytes_read`), decoded frames (`frames_read_from_memory`) and samples; the cache
  counters stay 0. With `cache_frames=True` the client reuses the previous sample's
  `FrameInfo` objects for the frames that equal it, counted from the outermost (CPython
  reuses them by frame address). `debug` is accepted and changes nothing.
- The binary profile format (`BinaryWriter`, `BinaryReader`, `zstd_available`) is a port of
  CPython's `binary_io_*.c`, file for file identical.
- GC statistics (`get_gc_stats`, `GCMonitor.get_gc_stats`, `GCStatsInfo`): a `GC_STATS`
  request returns each interpreter's collection log (`gc::CollectionLog`: CPython's rings of
  11 generation-0 and 3 + 3 older records of running totals, written at the end of every
  collection). Minor collections are generation 0 and major ones generation 2, or 1 for an
  explicit `gc.collect(1)`; `ts_start`/`ts_stop` are `time.perf_counter_ns()` values;
  `uncollectable` is always 0; `candidates` and `duration` are `gc.get_stats()`'s (a major's
  marking slices count toward its duration); `heap_size` is the objects allocated and not yet
  freed when the collection started. With `all_interpreters=True` the subinterpreters'
  records come first (newest first), as with stack traces.
- Tasks are grouped under the thread whose running event loop owns them, and under thread 0
  when their loop is not running (CPython: under the thread that created them, thread 0 after
  it exited).
- Only the main interpreter is reported; subinterpreters' threads are not (CPython lists every
  interpreter).
- Targets in another mount namespace (a private `/tmp`) are unreachable.

## Post-native-call poll experiment (Nov 18)

Decision: keep the eval-breaker schedule in §3. An isolated interpreter prototype polled
after committing a native call's result and publishing its continuation. For a script posted
during `os.read`, the baseline ran the following Python statement first. The prototype ran
the remote script first, preserved the read result across `gc.collect()`, and with profiling
called `c_return` before the script. Neither interrupted the blocked read.

On matched Linux release builds, three `perf stat -e instructions:u` runs of 2,000,000 calls
measured an extra **1.0 instruction/call** for a positional call, **2.0** for a method,
**9.0** with a keyword and **15.0** for `*args`; the no-native-call control changed by less
than 0.01 instruction/iteration. These are interpreter measurements, not JIT costs. The
prototype did not cover all slots, recording or machine-code calls. It was not applied.

## Consequences

- `python -m profiling.sampling run|attach`, `python -m asyncio ps|pstree PID`, the asyncio REPL
  and `pdb -p PID` work between x2 processes of the same user on macOS and Linux.
- Every command-line process runs one extra OS thread, invisible to Python (`threading`,
  `sys._current_frames`, the fork warning count Python thread states), and owns one socket
  file. Start-up pays for socket setup (including the macOS directory scan) and one
  `pthread_create` on the main thread.
- The interpreter's hot paths are unchanged: the eval-breaker slow paths call
  `service_eval_breaker` (`service_poll` plus one bit test), and a main-thread switch-in tests
  one flag.

## Update (ADR 0215): binding on the listener thread

The main thread now only creates the socket's descriptor (close-on-exec, non-blocking; so it
still never races the program for descriptors, and a forked child closes it as before) and
starts the listener thread, which creates the macOS directory, binds and listens. Interpreter
exit waits for a bind in progress and removes the bound socket file as before. Since a target
binds after it starts, an inspector that finds no socket for a process younger than one second
retries until the process is that old, and the inspector, not the target, removes the stale
socket files of processes that no longer exist (targets open no directory at start-up).
