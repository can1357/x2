"""The pinned reference interpreter: locate it, run under it, and run programs the same way for every tool.

The pin lives in ``corpus/ORACLE``. Every tool calls :func:`ensure` first: when the
current interpreter is not the pinned CPython, it locates the pin with
``uv python find <pin>`` and re-executes itself there; if that interpreter still
does not report the pinned version, the tool refuses to run.
"""

import os
import re
import signal
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import cachestats
import gcstats

ROOT = Path(__file__).resolve().parents[2]
CORPUS = ROOT / "corpus"
PIN_FILE = CORPUS / "ORACLE"
REEXEC_MARK = "X2_TOOLS_REEXEC"


def die(message: str) -> None:
    """Print ``message`` as a tool error and exit with status 2."""
    print(f"error: {message}", file=sys.stderr)
    sys.exit(2)


def pin() -> str:
    """The pinned CPython version string, e.g. ``3.15.2``."""
    text = PIN_FILE.read_text(encoding="utf-8").strip()
    if not re.fullmatch(r"\d+\.\d+\.\d+", text):
        die(f"{PIN_FILE} must hold one version like 3.15.2, found {text!r}")
    return text


def locate() -> str:
    """Path of the pinned interpreter according to ``uv python find``."""
    try:
        found = subprocess.run(
            ["uv", "python", "find", pin()], capture_output=True, text=True, check=False
        )
    except FileNotFoundError:
        die("`uv` is not on PATH; it is needed to locate the pinned CPython (corpus/ORACLE)")
    if found.returncode != 0 or not found.stdout.strip():
        die(f"`uv python find {pin()}` failed: {found.stderr.strip() or 'no interpreter'}; "
            f"install it with `uv python install {pin()}`")
    return found.stdout.strip()


def default_interrupts() -> None:
    """Undo the ``SIGINT``/``SIGQUIT`` ignore a shell gives background jobs (``cmd &``).

    Programs inherit an ignored disposition, and Python then installs no ``KeyboardInterrupt``
    handler: ``_thread.interrupt_main()`` would do nothing, so a program's outcome would depend
    on how the tool was started. Programs get the dispositions of a foreground run instead.
    """
    if signal.getsignal(signal.SIGINT) == signal.SIG_IGN:
        signal.signal(signal.SIGINT, signal.default_int_handler)
    if signal.getsignal(signal.SIGQUIT) == signal.SIG_IGN:
        signal.signal(signal.SIGQUIT, signal.SIG_DFL)


def ensure() -> None:
    """Make sure this process is the uv-pinned CPython (``locate()``), re-executing under it if needed."""
    exe = locate()
    if os.path.realpath(sys.executable) == os.path.realpath(exe):
        default_interrupts()
        return
    if os.environ.get(REEXEC_MARK):
        die(f"re-executed under {exe} (the uv pin for CPython {pin()}), but this process runs "
            f"{sys.executable}; refusing to run")
    os.environ[REEXEC_MARK] = "1"
    os.execv(exe, [exe, sys.argv[0], *sys.argv[1:]])


def child_env(hash_seed: str = "0") -> dict[str, str]:
    """Environment for a program under test: no inherited ``PYTHON*`` settings, fixed hash seed, UTF-8 I/O."""
    env = {key: value for key, value in os.environ.items()
           if not key.startswith("PYTHON") and key != REEXEC_MARK}
    env.update(
        PYTHONHASHSEED=hash_seed,
        PYTHONUTF8="1",
        PYTHONDONTWRITEBYTECODE="1",
        PYTHONNOUSERSITE="1",
    )
    return env


def rel(path: Path) -> str:
    """``path`` relative to the repository root when it lies inside it."""
    try:
        return str(path.resolve().relative_to(ROOT))
    except ValueError:
        return str(path)


@dataclass
class Outcome:
    """What one program run produced."""

    stdout: bytes
    stderr: bytes
    exit: int
    seconds: float
    timed_out: bool

    @property
    def exception(self) -> str | None:
        """Type of the uncaught exception reported on stderr, if any."""
        return exception_type(self.stderr) if self.exit != 0 and not self.timed_out else None


def run_program(cmd: list[str], env: dict[str, str], timeout: float) -> Outcome:
    """Run ``cmd`` from the repository root with empty stdin and capture everything.

    ``cmd`` runs in a process group of its own, SIGKILLed once it exits or times out, so what
    it leaves behind (a server, a pool worker, a child spinning forever) dies with it rather
    than living on orphaned. Processes that start a group or session of their own escape.
    """
    start = time.perf_counter()
    with subprocess.Popen(cmd, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, process_group=0) as proc:
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
            timed_out = False
        except subprocess.TimeoutExpired as expired:
            # The output so far; reading on could block on a survivor outside the group.
            stdout, stderr, timed_out = expired.stdout or b"", expired.stderr or b"", True
        finally:
            # The group outlives its leader while any member runs; an empty group is gone.
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
    return Outcome(stdout, stderr, -1 if timed_out else proc.returncode,
                   time.perf_counter() - start, timed_out=timed_out)


TRACEBACK = "Traceback (most recent call last):"
GROUP_TRACEBACK = "  + Exception Group Traceback (most recent call last):"
GROUP_PREFIX = "  | "
TYPE_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*(\.[A-Za-z_][A-Za-z0-9_]*)*")
EXCEPTION_SUFFIXES = ("Error", "Exception", "Warning", "Interrupt", "Exit", "Iteration", "Group")


def exception_type(stderr: bytes) -> str | None:
    """Type name of the uncaught exception in a CPython-format traceback on ``stderr``.

    The exception line is the first unindented line after the last top-level
    ``Traceback`` header (lines of an exception-group traceback lose their
    ``  | `` prefix first). Messages spanning lines and ``__notes__`` follow that
    line, so they do not confuse the search. Without any header, the last line
    counts when it reads ``Name: message`` or the name looks like an exception
    class, so ``sys.exit("text")`` is not mistaken for one. ``x2 --cache-stats``
    and ``--gc-stats`` report lines are ignored.
    """
    lines = [line for line in stderr.decode("utf-8", "replace").splitlines()
             if not (cachestats.is_stats_line(line) or gcstats.is_stats_line(line))]
    start, prefix = None, ""
    for index, line in enumerate(lines):
        if line == TRACEBACK:
            start, prefix = index, ""
        elif line == GROUP_TRACEBACK:
            start, prefix = index, GROUP_PREFIX
    if start is None:
        tail = [line for line in lines if line.strip()]
        if not tail or tail[-1][0].isspace():
            return None
        name, colon, _ = tail[-1].partition(":")
        if TYPE_NAME.fullmatch(name) and (colon or name.endswith(EXCEPTION_SUFFIXES)):
            return name
        return None
    for line in lines[start + 1:]:
        if prefix:
            if not line.startswith(prefix):
                continue
            line = line[len(prefix):]
        if line and not line[0].isspace():
            name = line.partition(":")[0]
            return name if TYPE_NAME.fullmatch(name) else None
    return None
