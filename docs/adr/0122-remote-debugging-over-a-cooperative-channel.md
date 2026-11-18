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
   `/tmp/x2-<uid>/<pid>` (`<uid>` is the target's real user id) in a directory the listener
   creates with mode 0700 and refuses when it is a symbolic link, not owned by the user or open
   to group or others. A listener thread (no Python thread state, 64 KiB stack) binds and
   listens off the main thread, then answers each connection on a thread of its own. A
   connection whose peer (`SO_PEERCRED`/`getpeereid`) is neither the same user nor root is
   closed unanswered. The socket is close-on-exec and (macOS) unlinked at interpreter exit; a
   forked child (`os.fork`, `os.forkpty`, `PyOS_AfterFork_Child`) closes the inherited socket and
   starts its own listener under its own pid. A stale macOS socket file (a process killed by a
   signal) refuses connections; each new listener removes the files of pids that no longer
   exist.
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
   replaces an unexecuted one, as CPython's buffer does) and raises `POLL_SIGNAL` on the main
   interpreter's poll word; the main thread services it like a signal (a non-main holder hands
   the GIL over, as for signal handlers) at its next poll and, as `run_remote_debugger_script`:
   audit event `cpython.remote_debugger_script` `(path,)`, `io.open_code(path)`, `read()`,
   `close()`, `exec(source, ns, ns)` with a fresh dict (file name `<string>`), every failure
   reported through `sys.unraisablehook` with CPython's messages. The script's frame is pushed
   on top of the interrupted frame, so `sys._getframe(1)` is the frame the main thread was
   running (what `pdb.attach` needs). Like CPython, a main thread blocked in a system call or
   a lock runs the script only once it polls again.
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
  the trace has published (`sys._getframe`'s view), and no sample observes a collection in
  progress (no `<GC>` frames; `gc=True` is accepted).
- **Cost to the target.** Each sample costs the target one GIL hand-off (two context switches,
  a few microseconds) and, for a thread inside a JIT trace, a trace exit; CPython's sampler
  costs the target nothing. Sampling at 10 kHz slows a CPU-bound target measurably;
  `--blocking` (`pause_threads`) costs nothing extra.
- `THREAD_STATUS_GIL_REQUESTED` is never reported (x2 does not record which parked threads
  wait for the GIL). `is_python_process(pid)` is true only for x2 targets (it opens the
  channel); `get_child_pids` reads `/proc` (Linux) or `proc_listallpids`/`proc_pidinfo`
  (macOS) as CPython does. `get_stats()` reports requests (`memory_reads`), reply bytes
  (`memory_bytes_read`), decoded frames (`frames_read_from_memory`) and samples; the cache
  counters stay 0 (no client-side frame cache). `debug`, `gc` and `cache_frames` are accepted
  and change nothing.
- Not provided yet: the binary profile format (`BinaryWriter`, `BinaryReader`,
  `zstd_available`: `profiling.sampling --binary` and `replay`) and the remote GC statistics
  (`get_gc_stats`, `GCMonitor`, `GCStatsInfo`).
- Tasks are grouped under the thread whose running event loop owns them, and under thread 0
  when their loop is not running (CPython: under the thread that created them, thread 0 after
  it exited).
- Only the main interpreter is reported; subinterpreters' threads are not (CPython lists every
  interpreter).
- Targets in another mount namespace (a private `/tmp`) are unreachable.

## Consequences

- `python -m profiling.sampling run|attach`, `python -m asyncio ps|pstree PID`, the asyncio REPL
  and `pdb -p PID` work between x2 processes of the same user on macOS and Linux.
- Every command-line process runs one extra OS thread, invisible to Python (`threading`,
  `sys._current_frames`, the fork warning count Python thread states), and owns one socket
  file. Start-up pays one `pthread_create` on the main thread; the directory, socket and
  `listen` calls run on the listener thread.
- The interpreter's hot paths are unchanged: `service_poll` (slow path) gains the mailbox check
  under the existing `POLL_SIGNAL` branch.
