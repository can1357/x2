"""Drive persistent interpreters for micro-benchmark implementations.

The parent sends each request (JSON metadata, then the source bytes) over a socket. Under a clock
(``cpu``, ``wall``) the child replies with two nanosecond durations it measured: compilation and
execution. ``cpu`` is the worker's user plus system time and that of the child processes it has
reaped (a multiprocessing pool's workers once joined), so programs that fork their work are
charged for it; ``wall`` is elapsed time. Counting ``instructions``, the parent reads the child's
counter (``counters.Live``) at the boundaries the child signals with an ``ACK`` byte, each time
blocking until the parent acknowledges with one: before compiling, after it, and, for a
self-timing program (``Program.timing``), at every call of its clock. Once execution has finished
and its output is flushed the child sends ``DONE`` instead, and the parent reads a last time.
Compilation is the count between the first two reads, execution the count from the second to the
last, and a self-timing program's timed region the count between its last two clock calls. Each
phase also carries a fixed overhead: one
handshake (the signal's write returning, the acknowledgement's read blocking; when kernel mode
is counted, the kernel's syscalls and context switches too) and the worker's own bookkeeping. An
empty program reads about 50k instructions per phase on macOS and 30k to 60k on Linux (15k to
45k counting user mode only): noise against a snippet's execution (hundreds of millions), a
visible share of a small program's compilation.
"""

import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from contextlib import ExitStack
from dataclasses import dataclass, field
from pathlib import Path

import bench
import counters
import oracle

CHILD = Path(__file__).resolve().with_name("micro_worker_child.py")
JS_CHILD = CHILD.with_name("micro_worker_child.cjs")
TIMINGS = struct.Struct("!QQ")  # parse+compile ns, exec ns, under a clock; only successful runs reply
ACK = b"\0"  # a phase boundary signalled by the child, and the parent's acknowledgement
DONE = b"\1"  # counting: execution finished and its output flushed, in place of TIMINGS
# Languages by the suffixes x2 compiles as each (`vm::program::is_ts_or_js_file`), the first one
# naming snippet files; a program with any other suffix is Python.
LANGS = {"py": (".py",), "js": (".js", ".mjs", ".cjs"), "ts": (".ts", ".mts", ".cts")}
# The upstream multiprocessing programs rely on children inheriting the parent's state (fork).
# On Linux CPython 3.13 forks by default; x2 keeps 3.15's forkserver default, and its PLB entry
# selects fork with this variable (ADR 0169). macOS's default spawn breaks the programs, so there
# every interpreter is told to fork.
X2_FORK = {"X2_MP_START_METHOD": "fork"}
FORK = ("import multiprocessing,runpy,sys;multiprocessing.set_start_method('fork');"
        "sys.argv={argv!r};runpy.run_path(sys.argv[0],run_name='__main__')")
# A cold-start row's reference point: the interpreter starting without ``site`` and running
# nothing, measured BARE_RUNS times (once when counting, which reproduces) per implementation.
BARE_START = ("-S", "-c", "pass")
BARE_RUNS = 5


@dataclass(frozen=True)
class Runtime:
    """A JavaScript runtime that checks and times JavaScript and TypeScript programs in the oracle
    column (``micro.py --js``), and how it runs with its JIT off: the reference for
    interpreter-only x2 implementations."""

    name: str
    jitless: str  # the JIT-off mode as tables and errors title it, after the runtime's name
    jitless_args: tuple[str, ...] = ()
    jitless_env: dict[str, str] = field(default_factory=dict)

    @property
    def executable(self) -> str | None:
        """The runtime on PATH, if any."""
        return shutil.which(self.name)


# JavaScript runtimes by ``--js`` name. Bun hands ``BUN_JSC_*`` variables to JavaScriptCore as
# options; ``useJIT=0`` leaves only its LLInt interpreter, with the RegExp JIT off as well.
RUNTIMES = {
    "node": Runtime("node", "--jitless", jitless_args=("--jitless",)),
    "bun": Runtime("bun", "with BUN_JSC_useJIT=0", jitless_env={"BUN_JSC_useJIT": "0"}),
}


def reference(lang: str, js: str) -> str:
    """The interpreter that checks and times ``lang`` in the oracle column: ``cpython`` for Python,
    the ``RUNTIMES`` entry named ``js`` for JavaScript and TypeScript."""
    return "cpython" if lang == "py" else js


@dataclass(frozen=True)
class Program:
    """A table row's script, arguments and worker settings.

    ``timing`` reads a self-timing program's stdout: it returns the duration the program reports
    for its timed region, and the output left to check against the oracle's (without the varying
    durations). It raises ``WorkerError`` when the output reports none. The region's cost replaces
    the execution cost. The program must time itself with ``time.perf_counter_ns``, which the
    worker replaces while it runs: under ``cpu`` by the worker's CPU clock, so the reported
    duration is CPU time; counting instructions by a phase boundary, so the parent counts the
    region between the program's last two clock calls (the reported duration is then ignored).

    ``cold_start`` runs a Python program without any worker: each check and sample is a new
    process, ``INTERPRETER FILE ARGS``, so nothing the worker imported is warm. Its execution
    cost is the whole process's beyond the least cost of the implementation's bare start
    (``BARE_START``): ``site``, the program's imports and its work, what ``-X importtime``
    sums. It has no compilation cost.
    """

    name: str
    path: Path
    args: tuple[str, ...] = ()
    cwd: Path = oracle.ROOT
    env: dict[str, str] = field(default_factory=dict)
    fork_workers: bool = False
    fresh_worker: bool = False
    timing: Callable[[bytes], tuple[int, bytes]] | None = None
    cold_start: bool = False

    @property
    def lang(self) -> str:
        """The language x2 runs this program as, chosen by its suffix like ``x2 FILE`` does."""
        suffix = self.path.suffix.lower()
        return next((lang for lang, suffixes in LANGS.items() if suffix in suffixes), "py")

    def fresh_process(self, impl: bench.Impl) -> tuple[list[str], dict[str, str]]:
        """The arguments after ``impl``'s interpreter and the environment entries that run this
        program as a fresh process: ``FILE ARGS``, told to fork its workers when it needs fork."""
        argv = [str(self.path), *self.args]
        if self.fork_workers and sys.platform == "darwin":
            argv = ["-c", FORK.format(argv=argv)]
        fork = X2_FORK if self.fork_workers and not impl.is_oracle else {}
        return argv, {**self.env, **fork}


@dataclass(frozen=True)
class Sample:
    """One successful execution, with the cost of each phase in the worker's metric (nanoseconds
    or instructions) and raw stdout for oracle validation. Counting instructions, ``region_cost``
    is the count between a self-timing program's last two clock calls (None without any)."""

    parse_cost: int
    eval_cost: int
    stdout: bytes
    region_cost: int | None = None


class WorkerError(Exception):
    """A failed sample with a short table label and a diagnostic for the final report."""

    def __init__(self, short: str, detail: str) -> None:
        super().__init__(detail)
        self.short = short


class Worker:
    """A session for one implementation; isolated samples never touch its shared process."""

    def __init__(self, impl: bench.Impl, program: Program, metric: str, *, js: str,
                 jitless: bool = False) -> None:
        self.impl = impl
        self.program = program
        self.metric = metric
        self.js = js
        self.jitless = jitless
        self.resources = ExitStack()
        self.shared: _Process | None = None
        self.bare: int | None = None  # the least cost of BARE_START, once a cold row needed it

    def interpreter(self) -> tuple[list[str], dict[str, str]]:
        """The worker script under its interpreter, and the environment entries it adds: the ``js``
        runtime runs the oracle column of JavaScript and TypeScript programs, with its JIT off when
        ``jitless`` (the reference for interpreter-only x2 implementations); the Python worker
        runs everything else."""
        if not (self.impl.is_oracle and self.program.lang != "py"):
            return [*self.impl.cmd, str(CHILD)], {}
        runtime = RUNTIMES[self.js]
        executable = runtime.executable
        if executable is None:
            raise WorkerError(f"no {runtime.name}", f"{runtime.name} is not on PATH")
        if not self.jitless:
            return [executable, str(JS_CHILD)], {}
        return [executable, *runtime.jitless_args, str(JS_CHILD)], runtime.jitless_env

    def __enter__(self) -> "Worker":
        self.command, self.env = self.interpreter()
        return self

    def __exit__(self, *exc) -> None:
        self.resources.close()

    def sample(self, program: Program, source: bytes, timeout: float) -> Sample:
        """Start a new interpreter for each isolated check or measured run, outside the measured
        phases; a self-timing program's reported duration replaces its execution time."""
        if program.cold_start:
            return self.cold_sample(program, timeout)
        if program.fresh_worker:
            with _Process(self.command, self.env, self.metric) as fresh:
                got = fresh.sample(program, source, timeout)
        else:
            if self.shared is None:
                self.shared = self.resources.enter_context(_Process(self.command, self.env, self.metric))
            got = self.shared.sample(program, source, timeout)
        if program.timing is None:
            return got
        reported, stdout = program.timing(got.stdout)
        if self.metric != "instructions":
            return Sample(got.parse_cost, reported, stdout)
        if got.region_cost is None:
            raise WorkerError("no region", "the program never called time.perf_counter_ns twice")
        return Sample(got.parse_cost, got.region_cost, stdout, got.region_cost)

    def cold_sample(self, program: Program, timeout: float) -> Sample:
        """Run a ``cold_start`` program as a process of its own and charge it what it costs
        beyond the bare start, measured first when this worker has not yet done so."""
        if program.lang != "py":
            raise WorkerError("not Python", f"{program.name}: cold-start rows run Python programs only")
        env = {**bench.bench_env(self.impl), **program.env}
        if self.bare is None:
            self.bare = min(self.process_cost([*self.impl.cmd, *BARE_START], env, program.cwd, timeout)[0]
                            for _ in range(1 if self.metric == "instructions" else BARE_RUNS))
        cost, stdout = self.process_cost([*self.impl.cmd, str(program.path), *program.args], env,
                                         program.cwd, timeout)
        return Sample(0, max(0, cost - self.bare), stdout)

    def process_cost(self, cmd: list[str], env: dict[str, str], cwd: Path,
                     timeout: float) -> tuple[int, bytes]:
        """One run of ``cmd`` as its own process: its cost in this worker's metric
        (nanoseconds or instructions) and its stdout; a failed run is a ``WorkerError``."""
        run = bench.measure(cmd, timeout, env, cwd, count=self.metric == "instructions")
        if run.timed_out:
            raise WorkerError("timeout", f"{' '.join(cmd)} timed out after {timeout:g}s")
        if run.exit != 0:
            tail = run.stderr[-1000:].decode(errors="replace").strip()
            raise WorkerError(f"exit {run.exit}", f"{' '.join(cmd)} exited {run.exit}" +
                              (f": {tail}" if tail else ""))
        if self.metric == "instructions":
            assert run.instructions is not None
            return run.instructions, run.stdout
        return round((run.cpu if self.metric == "cpu" else run.seconds) * 1e9), run.stdout


class _Process:
    """One live benchmark interpreter, its control and output descriptors, and when counting
    instructions its counter."""

    def __init__(self, command: list[str], env: dict[str, str], metric: str) -> None:
        self.command = command
        self.env = env
        self.metric = metric
        self.resources = ExitStack()
        self.counter: counters.Live | None = None

    def __enter__(self) -> "_Process":
        try:
            self.stdout = self.resources.enter_context(tempfile.TemporaryFile())
            self.stderr = self.resources.enter_context(tempfile.TemporaryFile())
            parent, child = socket.socketpair()
            with child:
                self.control = self.resources.enter_context(parent)
                fd = child.fileno()
                cmd = [*self.command, str(fd), self.metric]
                env = {**bench.timing_env(), **self.env}
                self.proc = subprocess.Popen(cmd, cwd=oracle.ROOT, env=env,
                                             stdin=subprocess.DEVNULL, stdout=self.stdout, stderr=self.stderr,
                                             pass_fds=(fd,), start_new_session=True)
                self.resources.callback(self._stop)
                if self.metric == "instructions":
                    self.counter = self.resources.enter_context(
                        counters.Live(self.proc.pid, kernel=counters.kernel_countable()))
        except OSError as exc:
            self.resources.close()
            raise WorkerError("worker error", f"cannot start worker: {exc}") from exc
        except BaseException:
            self.resources.close()
            raise
        return self

    def _stop(self) -> None:
        # A timed-out program can have children of its own holding open FDs or burning CPU.
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.proc.wait()

    def __exit__(self, *exc) -> None:
        self.resources.close()

    def _exchange(self, program: Program, source: bytes, deadline: float) -> tuple[int, int, int | None]:
        def remaining() -> float:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError
            return left

        def receive(size: int) -> bytes:
            data = bytearray()
            while len(data) < size:
                self.control.settimeout(remaining())
                chunk = self.control.recv(size - len(data))
                if not chunk:
                    raise EOFError
                data.extend(chunk)
            return bytes(data)

        try:
            metadata = json.dumps({"path": str(program.path.resolve()), "args": program.args,
                                   "cwd": str(program.cwd.resolve()), "env": program.env,
                                   "fork_workers": program.fork_workers,
                                   "fresh_worker": program.fresh_worker,
                                   "timed_region": program.timing is not None}).encode()
            self.control.settimeout(remaining())
            self.control.sendall(len(metadata).to_bytes(8, "big") + metadata)
            self.control.settimeout(remaining())
            self.control.sendall(len(source).to_bytes(8, "big") + source)
            if self.counter is None:
                return *TIMINGS.unpack(receive(TIMINGS.size)), None
            # Compilation's start and end, then any clock calls of a self-timing program, each
            # with the child blocked on our ACK; then DONE.
            counts = []
            while True:
                boundary = receive(1)
                counts.append(self.counter.read())
                if boundary == DONE:
                    break
                if boundary != ACK:
                    raise WorkerError("worker error", f"unexpected worker signal {boundary!r}")
                self.control.sendall(ACK)
            if len(counts) < 3:
                raise WorkerError("worker error", f"worker finished after {len(counts) - 1} boundaries")
            clocks = counts[2:-1]
            region = clocks[-1] - clocks[-2] if len(clocks) >= 2 else None
            return counts[1] - counts[0], counts[-1] - counts[1], region
        except (EOFError, ConnectionError):
            status = self.proc.wait(timeout=remaining())
            self.stderr.seek(max(0, os.fstat(self.stderr.fileno()).st_size - 1000))
            tail = self.stderr.read().decode(errors="replace").strip()
            raise WorkerError(f"exit {status}", f"worker exited {status} without timings" +
                              (f": {tail}" if tail else "")) from None

    def sample(self, program: Program, source: bytes, timeout: float) -> Sample:
        """Run a source once, bounding execution and the protocol exchange."""
        try:
            parse_cost, eval_cost, region_cost = self._exchange(program, source, time.monotonic() + timeout)
            self.stdout.seek(0)
            output = self.stdout.read(os.fstat(self.stdout.fileno()).st_size)
            # The child flushed both streams before replying and is awaiting its next command.
            for stream in (self.stdout, self.stderr):
                stream.seek(0)
                stream.truncate()
            return Sample(parse_cost, eval_cost, output, region_cost)
        except (TimeoutError, subprocess.TimeoutExpired):
            self.resources.close()
            raise WorkerError("timeout", f"worker timed out after {timeout:g}s") from None
        except OSError as exc:
            self.resources.close()
            raise WorkerError("worker error", f"worker I/O failed: {exc}") from exc
        except BaseException:
            self.resources.close()
            raise
