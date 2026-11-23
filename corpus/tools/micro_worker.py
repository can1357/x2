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
from contextlib import ExitStack
from dataclasses import dataclass, field
from pathlib import Path

import bench
import oracle

CHILD = Path(__file__).resolve().with_name("micro_worker_child.py")
NODE_CHILD = CHILD.with_name("micro_worker_child.cjs")
TIMINGS = struct.Struct("!QQ")  # parse+compile ns, exec ns; only successful runs reply
# Languages by the suffixes x2 compiles as each (`vm::program::is_ts_or_js_file`), the first one
# naming snippet files; a program with any other suffix is Python.
LANGS = {"py": (".py",), "js": (".js", ".mjs", ".cjs"), "ts": (".ts", ".mts", ".cts")}
# The interpreter that checks and times each language in the oracle column.
REFERENCE = {"py": "cpython", "js": "node", "ts": "node"}
NODE = shutil.which("node")
NODE_NO_JIT = "--jitless"
# The upstream multiprocessing programs rely on children inheriting the parent's state (fork).
# On Linux CPython 3.13 forks by default; x2 keeps 3.15's forkserver default, and its PLB entry
# selects fork with this variable (ADR 0169). macOS's default spawn breaks the programs, so there
# every interpreter is told to fork.
X2_FORK = {"X2_MP_START_METHOD": "fork"}
FORK = ("import multiprocessing,runpy,sys;multiprocessing.set_start_method('fork');"
        "sys.argv={argv!r};runpy.run_path(sys.argv[0],run_name='__main__')")


@dataclass(frozen=True)
class Program:
    """A table row's script, arguments and worker settings."""

    name: str
    path: Path
    args: tuple[str, ...] = ()
    cwd: Path = oracle.ROOT
    env: dict[str, str] = field(default_factory=dict)
    fork_workers: bool = False
    fresh_worker: bool = False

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
    """A persistent worker for one implementation and reference interpreter."""

    def __init__(self, impl: bench.Impl, program: Program, metric: str,
                 node_jitless: bool = False) -> None:
        self.impl = impl
        self.program = program
        self.metric = metric
        self.node_jitless = node_jitless
        self.resources = ExitStack()

    def __enter__(self) -> "Worker":
        try:
            self.stdout = self.resources.enter_context(tempfile.TemporaryFile())
            self.stderr = self.resources.enter_context(tempfile.TemporaryFile())
            parent, child = socket.socketpair()
            with child:
                self.control = self.resources.enter_context(parent)
                fd = child.fileno()
                cmd = [*self.interpreter(), str(fd), self.metric]
                env = oracle.child_env()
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

    def interpreter(self) -> list[str]:
        """The worker script under its interpreter: node runs the oracle column of JavaScript and
        TypeScript programs, the Python worker runs everything else. node gets ``--jitless`` when
        serving as the reference for interpreter-only x2 implementations."""
        if self.impl.is_oracle and REFERENCE[self.program.lang] == "node":
            if NODE is None:
                raise WorkerError("no node", "node is not on PATH")
            return [NODE, *([NODE_NO_JIT] if self.node_jitless else []), str(NODE_CHILD)]
        return [*self.impl.cmd, str(CHILD)]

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
