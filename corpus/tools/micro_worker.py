"""Drive persistent interpreters for micro-benchmark implementations."""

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
import oracle

CHILD = Path(__file__).resolve().with_name("micro_worker_child.py")
JS_CHILD = CHILD.with_name("micro_worker_child.cjs")
TIMINGS = struct.Struct("!QQ")  # parse+compile ns, exec ns; only successful runs reply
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
    for its timed region, which replaces the execution time, and the output left to check against
    the oracle's (without the varying durations). It raises ``WorkerError`` when the output
    reports none.
    """

    name: str
    path: Path
    args: tuple[str, ...] = ()
    cwd: Path = oracle.ROOT
    env: dict[str, str] = field(default_factory=dict)
    fork_workers: bool = False
    fresh_worker: bool = False
    timing: Callable[[bytes], tuple[int, bytes]] | None = None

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
    """One successful execution, with phase durations and raw stdout for oracle validation."""

    parse_ns: int
    eval_ns: int
    stdout: bytes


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
        """Start a new interpreter for each isolated check or timed run, outside the clocks; a
        self-timing program's reported duration replaces its execution time."""
        if program.fresh_worker:
            with _Process(self.command, self.env, self.metric) as fresh:
                got = fresh.sample(program, source, timeout)
        else:
            if self.shared is None:
                self.shared = self.resources.enter_context(_Process(self.command, self.env, self.metric))
            got = self.shared.sample(program, source, timeout)
        if program.timing is None:
            return got
        eval_ns, stdout = program.timing(got.stdout)
        return Sample(got.parse_ns, eval_ns, stdout)


class _Process:
    """One live benchmark interpreter and its control and output descriptors."""

    def __init__(self, command: list[str], env: dict[str, str], metric: str) -> None:
        self.command = command
        self.env = env
        self.metric = metric
        self.resources = ExitStack()

    def __enter__(self) -> "_Process":
        try:
            self.stdout = self.resources.enter_context(tempfile.TemporaryFile())
            self.stderr = self.resources.enter_context(tempfile.TemporaryFile())
            parent, child = socket.socketpair()
            with child:
                self.control = self.resources.enter_context(parent)
                fd = child.fileno()
                cmd = [*self.command, str(fd), self.metric]
                env = {**oracle.child_env(), **self.env}
                self.proc = subprocess.Popen(cmd, cwd=oracle.ROOT, env=env,
                                             stdin=subprocess.DEVNULL, stdout=self.stdout, stderr=self.stderr,
                                             pass_fds=(fd,), start_new_session=True)
                self.resources.callback(self._stop)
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

    def _exchange(self, program: Program, source: bytes, deadline: float) -> tuple[int, int]:
        def remaining() -> float:
            left = deadline - time.monotonic()
            if left <= 0:
                raise TimeoutError
            return left

        try:
            metadata = json.dumps({"path": str(program.path.resolve()), "args": program.args,
                                   "cwd": str(program.cwd.resolve()), "env": program.env,
                                   "fork_workers": program.fork_workers,
                                   "fresh_worker": program.fresh_worker}).encode()
            self.control.settimeout(remaining())
            self.control.sendall(len(metadata).to_bytes(8, "big") + metadata)
            self.control.settimeout(remaining())
            self.control.sendall(len(source).to_bytes(8, "big") + source)
            reply = bytearray()
            while len(reply) < TIMINGS.size:
                self.control.settimeout(remaining())
                chunk = self.control.recv(TIMINGS.size - len(reply))
                if not chunk:
                    raise EOFError
                reply.extend(chunk)
            return TIMINGS.unpack(reply)
        except (EOFError, ConnectionError):
            status = self.proc.wait(timeout=remaining())
            self.stderr.seek(max(0, os.fstat(self.stderr.fileno()).st_size - 1000))
            tail = self.stderr.read().decode(errors="replace").strip()
            raise WorkerError(f"exit {status}", f"worker exited {status} without timings" +
                              (f": {tail}" if tail else "")) from None

    def sample(self, program: Program, source: bytes, timeout: float) -> Sample:
        """Run a source once, bounding execution and the protocol exchange."""
        try:
            parse_ns, eval_ns = self._exchange(program, source, time.monotonic() + timeout)
            self.stdout.seek(0)
            output = self.stdout.read(os.fstat(self.stdout.fileno()).st_size)
            # The child flushed both streams before replying and is awaiting its next command.
            for stream in (self.stdout, self.stderr):
                stream.seek(0)
                stream.truncate()
            return Sample(parse_ns, eval_ns, output)
        except (TimeoutError, subprocess.TimeoutExpired):
            self.resources.close()
            raise WorkerError("timeout", f"worker timed out after {timeout:g}s") from None
        except OSError as exc:
            self.resources.close()
            raise WorkerError("worker error", f"worker I/O failed: {exc}") from exc
        except BaseException:
            self.resources.close()
            raise
