"""Benchmark kernels: check results against the oracle, then measure their cost and peak RSS.

Usage: bench.py [KERNEL ...] [--impls oracle,match,threaded] [--x2 PATH]
                [--metric instructions|cpu|wall] [--runs N]
                [--timeout S] [--tag TAG] [--no-record] [--baseline-tag TAG]
                [--require-faster K,K|all] [--require-under K=LIMIT ...] [--require-geomean X]
                [--no-quicken] [--deopt-stress] [--deopt-seed N]
                [--cache-stats] [--require-hit-rate KIND=RATE ...] [--gc-stats]
                [--no-hot] [--require-rss-at-most-oracle K,K|all]
                [--variant FLAG ...] [--require-variant-cost FRACTION]
                [--x2-no-hot PATH] [--require-geomean-within IMPL:FRACTION]
                [--require-speedup-over IMPL:X:K,K|all ...] [--require-kernel-within IMPL:FRACTION]

KERNEL is a name in ``bench/`` (``fib`` for ``bench/fib.py``; default: all).
Implementations: ``oracle`` (the pinned CPython), ``x2`` and ``default`` (x2's defaults, no
flags: the JIT and the baseline tier on), ``nojit`` (``x2 --jit=off --baseline=off``: the
interpreter alone), ``match`` and ``threaded`` (the interpreter alone with ``--driver=…``),
``baseline`` (``x2 --jit=off --baseline=on``: the baseline tier alone), ``jit``
(``x2 --jit=on --baseline=off``: the tracing JIT alone), and ``x2-no-hot``: the binary at
``--x2-no-hot`` (default ``target/no-hot/release/x2``), built without hot counters
(``--cfg x2_no_hot`` in ``RUSTFLAGS``, ``CARGO_TARGET_DIR=target/no-hot``; see
``bench/README.md``), run as the interpreter alone. Every implementation must print
exactly the oracle's stdout first (a run that also warms every cache); then each runs
``--runs`` times, interleaved, and the best value of ``--metric`` and the largest peak
RSS are kept; every measured run must also print the oracle's stdout with exit status 0.
``--metric`` is ``instructions`` (default: instructions retired, counted by ``counters``;
one run reproduces within a fraction of a percent, so ``--runs`` defaults to 1), ``cpu``
(user + system time) or ``wall`` (``--runs`` defaults to 5 for both, and runs start as
before, uncounted). Every measured run yields wall and CPU time, and instructions under
``instructions``; the best of each is recorded. Dies when the metric is ``instructions``
and counters do not work. The table, speedups, geomeans and
every ``--require-*`` threshold but the RSS one compare the chosen metric (gates pass
``--metric=cpu`` where a threshold claims speed across different code, in seconds and speedups,
and ``--metric=instructions`` where it bounds the cost of a change to the same code). The x2 binaries'
paths and build times head the output; when one changes on disk during the run, measuring
stops, nothing is recorded and the exit status is 1. One JSON line per
measurement is appended to ``bench/history.jsonl``. Thresholds apply to every
x2 implementation measured and compare with the oracle measured in the same run.
``--no-quicken``, ``--deopt-stress`` and ``--deopt-seed=N`` are passed to every x2
implementation (and recorded in its flags). ``--cache-stats`` adds one untimed
run per kernel and x2 implementation with ``--cache-stats`` and sums the stderr
report over the suite; ``--require-hit-rate`` asserts a site kind's suite-wide
hit rate (``hits / (hits + misses)``) and implies ``--cache-stats``.
``--gc-stress`` and ``--gc-verify`` are passed to x2 likewise. ``--check-only``
compares outputs with the oracle and stops: no timing, no history (Gate 7 runs the
allocation-heavy kernels this way under ``--gc-verify``).
``--gc-stats`` adds one untimed run per kernel and x2 implementation with
``--gc-stats``; its heap report (pause histogram, peak committed bytes,
collection counts) is printed and stored as ``gc`` in that kernel's history line.
Every history line carries the process's peak RSS (``ru_maxrss``) as ``rss_bytes``. On
Linux a child's ``ru_maxrss`` starts at the forking process's high-water mark (this
script's), so runs go through GNU ``time`` (``/usr/bin/time -f %M``), whose own small
footprint is what its child inherits, and its report is the peak.
``--require-rss-at-most-oracle`` asserts that x2's peak RSS on each named kernel
(or ``all``) is at most the oracle's in the same run. ``--no-hot`` is passed to x2
like ``--no-quicken`` (hot counters never trip). ``--variant FLAG`` measures, next to
every x2 implementation, a twin with ``FLAG`` appended (recorded with its flags);
``--require-variant-cost=X`` asserts that each x2 implementation's geometric-mean
speed is at least ``1 - X`` times its twin's. ``--require-geomean-within=IMPL:X``
asserts that every other x2 implementation's geometric-mean speed is at least
``1 - X`` times IMPL's, over the kernels both measured (Gate 9:
``--impls=nojit,x2-no-hot --metric=instructions --require-geomean-within=x2-no-hot:0.02`` bounds what the
hot counters cost; ``--no-hot`` cannot, since it only stops counters from tripping).
``--require-speedup-over=IMPL:X:KERNELS`` asserts that every other x2 implementation is at
least X times faster than IMPL on each listed kernel (or ``all``), and
``--require-kernel-within=IMPL:FRACTION`` that every other x2 implementation costs at most
``1 + FRACTION`` times IMPL's on every kernel (Gate 13: ``--impls=nojit,jit --metric=cpu
--require-speedup-over=nojit:2:count_loop,nbody,... --require-kernel-within=nojit:0.02``).
``--require-under=KERNEL=LIMIT`` takes seconds, or with ``instructions`` a count (``400M``).
``--baseline-tag`` compares with the tagged run's recorded value of the same metric and fails
when that run did not record it (lines from before ``--metric`` hold only ``seconds``).
"""

import argparse
import contextlib
import json
import math
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

import cachestats
import counters
import gcstats
import oracle
from run import deopt_seed

BENCH = oracle.ROOT / "bench"
GNU_TIME = Path("/usr/bin/time")
HISTORY = BENCH / "history.jsonl"
# The tier flags are explicit everywhere but in ``x2`` and ``default``: x2's defaults are
# ``--jit=on --baseline=on``.
INTERP = ["--jit=off", "--baseline=off"]
IMPLS = {"oracle": [], "x2": [], "default": [], "nojit": INTERP,
         "match": ["--driver=match", *INTERP], "threaded": ["--driver=threaded", *INTERP],
         "x2-no-hot": INTERP, "jit": ["--jit=on", "--baseline=off"],
         "baseline": ["--jit=off", "--baseline=on"],
         "static": INTERP, "turbo": ["--jit=on", "--baseline=on"]}
NO_HOT = "x2-no-hot"
MAX_LINES = 3
SIZE_RANGE = (0.4, 1.0)
# ``--metric`` choices and the history field holding each one's value (``seconds`` is wall time).
METRICS = {"instructions": "instructions", "cpu": "cpu_seconds", "wall": "seconds"}


@dataclass
class Impl:
    """One implementation configuration under measurement."""

    name: str
    cmd: list[str]
    flags: list[str]
    cost: dict[str, float] = field(default_factory=dict)  # per kernel: the best value of ``--metric``
    wall: dict[str, float] = field(default_factory=dict)  # per kernel: the best wall time
    cpu: dict[str, float] = field(default_factory=dict)  # per kernel: the least CPU time
    instructions: dict[str, int] = field(default_factory=dict)  # per kernel, when counted: the fewest
    rss: dict[str, int] = field(default_factory=dict)
    stats: cachestats.Totals = field(default_factory=dict)
    gc: dict[str, dict[str, int | list[int]]] = field(default_factory=dict)

    @property
    def is_oracle(self) -> bool:
        """Whether this is the reference interpreter."""
        return self.name == "oracle"

    @property
    def interpreter_only(self) -> bool:
        """Whether x2 runs with both the tracing JIT and baseline tier off
        (``--jit=off --baseline=off``): bytecode interpretation alone, like the reference
        interpreters with their own JIT disabled. Never true of the oracle column."""
        return not self.is_oracle and {"--jit=off", "--baseline=off"} <= set(self.flags)

    @property
    def label(self) -> str:
        """Display name."""
        return "cpython" if self.is_oracle else " ".join([self.history_name, *self.flags])

    @property
    def history_name(self) -> str:
        """The ``impl`` field of this implementation's history lines."""
        if self.is_oracle:
            return "cpython"
        return NO_HOT if self.name == NO_HOT else "x2"


@dataclass
class Measurement:
    """One timed run."""

    stdout: bytes
    stderr: bytes
    exit: int
    seconds: float
    cpu: float
    rss: int
    timed_out: bool
    instructions: int | None = None

    def value(self, metric: str) -> float:
        """This run's value of ``metric`` (a ``METRICS`` key)."""
        return {"instructions": self.instructions, "cpu": self.cpu, "wall": self.seconds}[metric]


class BinaryWatch:
    """The x2 binaries under measurement, and whether one changed on disk (mtime, inode or size) since the start."""

    def __init__(self, impls: list[Impl]) -> None:
        self.paths = sorted({Path(impl.cmd[0]) for impl in impls if not impl.is_oracle})
        self.start = {path: self.identity(path) for path in self.paths}

    @staticmethod
    def identity(path: Path) -> tuple[int, int, int] | None:
        """``path``'s mtime in nanoseconds, inode and size; None when it is gone."""
        try:
            info = path.stat()
        except FileNotFoundError:
            return None
        return info.st_mtime_ns, info.st_ino, info.st_size

    def header(self) -> list[str]:
        """One line per binary: its path and build (modification) time."""
        return [f"x2 binary {oracle.rel(path)} built {datetime.fromtimestamp(path.stat().st_mtime):%Y-%m-%d %H:%M:%S}"
                for path in self.paths]

    def changed(self) -> str | None:
        """Problem text naming the first binary that changed since the start, None when none did."""
        for path in self.paths:
            now = self.identity(path)
            if now != self.start[path]:
                def when(ident: tuple[int, int, int] | None) -> str:
                    return "gone" if ident is None else f"{datetime.fromtimestamp(ident[0] / 1e9):%H:%M:%S}"
                return (f"{oracle.rel(path)} changed during the run (mtime {when(self.start[path])} -> "
                        f"{when(now)}); refusing to time a swapped binary")
        return None


# Inherited settings that change what a timed runtime does or how fast it runs, beyond the
# ``PYTHON*`` variables ``oracle.child_env`` already drops: x2's own knobs (``X2_*``: JIT triage
# knobs, code cache, start method, stdlib override), Node's (``NODE_OPTIONS``, coverage, debug, compile
# cache), Bun's and JavaScriptCore's options, Deno's V8 flags, libuv's thread pool, Lua's start-up
# chunk, JVM options, Go's runtime settings, and allocator tuning or injected libraries.
UNTIMED_PREFIXES = ("X2_", "NODE_", "BUN_", "JSC_", "LUA_INIT", "MALLOC_", "Malloc")
UNTIMED = frozenset({"DENO_V8_FLAGS", "UV_THREADPOOL_SIZE", "JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS",
                     "JDK_JAVA_OPTIONS", "GODEBUG", "GOGC", "GOMAXPROCS", "GOMEMLIMIT", "LD_PRELOAD",
                     "DYLD_INSERT_LIBRARIES"})


def timing_env() -> dict[str, str]:
    """Environment of every timed child, x2 or competitor: ``oracle.child_env()`` without
    ``UNTIMED_PREFIXES`` and ``UNTIMED``, so the caller's shell (``PYTHONUNBUFFERED=1`` makes
    every write a system call; ``X2_JIT_NOSIDE`` turns side traces off) cannot change what is
    timed. PATH, HOME, locale and toolchain locations stay; a tool overlays what it sets on purpose.
    """
    return {key: value for key, value in oracle.child_env().items()
            if not key.startswith(UNTIMED_PREFIXES) and key not in UNTIMED}


def bench_env(impl: "Impl") -> dict[str, str]:
    """Child environment for a timed run of ``impl``.

    The oracle reads its installation's ``.pyc`` files and must not write new ones into the
    repository. x2 keeps its code cache outside the source tree, so it may write it: both then
    run with warm caches, which :func:`time_kernel`'s untimed first run guarantees.
    """
    env = timing_env()
    if not impl.is_oracle:
        del env["PYTHONDONTWRITEBYTECODE"]
    return env


def measure(cmd: list[str], timeout: float, env: dict[str, str] | None = None,
            cwd: Path = oracle.ROOT, count: bool = False) -> Measurement:
    """Run ``cmd`` once in ``cwd``, reporting wall time, the child's CPU time (user + system), its peak
    resident set size in bytes and, with ``count``, the instructions it retired (see ``counters``)."""
    linux = sys.platform == "linux"
    if linux and not os.access(GNU_TIME, os.X_OK):
        oracle.die(f"{GNU_TIME} (GNU time) is needed to measure peak RSS on Linux; install the `time` package")
    with tempfile.TemporaryFile() as stderr, tempfile.NamedTemporaryFile("r") as report:
        launcher = [str(GNU_TIME), "--format=%M", f"--output={report.name}"] if linux else []
        popen = {"cwd": cwd, "env": env or timing_env(), "stdout": subprocess.PIPE, "stderr": stderr,
                 "start_new_session": linux}
        start = time.perf_counter()
        # On Linux the run is GNU time's child: a session of its own lets a timeout kill both. Counted,
        # GNU time is the process counted from its exec, and the count includes its own few
        # instructions besides its child's: a constant, the same for every implementation.
        proc = (counters.launch([*launcher, *cmd], **popen) if count
                else subprocess.Popen([*launcher, *cmd], stdin=subprocess.DEVNULL, **popen))
        def kill_session() -> None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)

        killer = threading.Timer(timeout, kill_session if linux else proc.kill)
        killer.start()
        assert proc.stdout is not None
        stdout = proc.stdout.read()
        if count:
            reaped = counters.reap(proc)
            usage, instructions = reaped.usage, reaped.instructions
        else:
            _, status, usage = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
            instructions = None
        seconds = time.perf_counter() - start
        killer.cancel()
        proc.stdout.close()
        stderr.seek(0)
        errors = stderr.read()
        rss = usage.ru_maxrss
        if linux:
            # GNU time's report: the child's ru_maxrss in KiB on the last line, after a "Command
            # exited with non-zero status N" or "Command terminated by signal N" line; nothing
            # when a timeout killed GNU time too.
            lines = report.read().splitlines()
            rss = int(lines[-1]) * 1024 if lines and lines[-1].isdigit() else 0
            if lines and lines[0].startswith("Command terminated by signal "):
                proc.returncode = -int(lines[0].rsplit(" ", 1)[1])
    return Measurement(stdout, errors, proc.returncode, seconds, usage.ru_utime + usage.ru_stime, rss,
                       timed_out=seconds >= timeout, instructions=instructions)


def make_impls(spec: str, x2_arg: str, x2_flags: tuple[str, ...] = (),
               no_hot_arg: str = "target/no-hot/release/x2") -> list[Impl]:
    """The implementations in the comma list ``spec``, running ``x2_arg`` (relative to the root) for x2
    and ``no_hot_arg`` for ``x2-no-hot``.

    ``x2_flags`` follow each x2 implementation's own flags.

    Dies on an unknown or empty list, or when an x2 implementation is named and its binary is missing.
    """
    names = [name.strip() for name in spec.split(",") if name.strip()]
    unknown = [name for name in names if name not in IMPLS]
    if unknown or not names:
        oracle.die(f"unknown implementation {', '.join(unknown)}; choose from {', '.join(IMPLS)}")
    x2 = Path(x2_arg) if Path(x2_arg).is_absolute() else oracle.ROOT / x2_arg
    no_hot = Path(no_hot_arg) if Path(no_hot_arg).is_absolute() else oracle.ROOT / no_hot_arg
    if any(name not in ("oracle", NO_HOT) for name in names) and not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli`")
    if NO_HOT in names and not os.access(no_hot, os.X_OK):
        oracle.die(f"{oracle.rel(no_hot)} does not exist; build the counter-free x2 as bench/README.md says")
    impls = []
    for name in names:
        flags = [] if name == "oracle" else [*IMPLS[name], *x2_flags]
        binary = no_hot if name == NO_HOT else x2
        impls.append(Impl(name, [sys.executable] if name == "oracle" else [str(binary), *flags], flags))
    return impls


def collect_stats(path: Path, impls: list[Impl], timeout: float) -> list[str]:
    """One untimed ``--cache-stats`` run per x2 implementation, added to its suite totals; returns problems."""
    problems = []
    for impl in impls:
        if impl.is_oracle:
            continue
        got = measure([*impl.cmd, "--cache-stats", str(path)], timeout)
        if got.exit != 0 or got.timed_out:
            problems.append(f"{oracle.rel(path)} [{impl.label} --cache-stats]: exited {got.exit}")
            continue
        try:
            found = cachestats.parse(got.stderr)
        except cachestats.StatsError as err:
            problems.append(f"{oracle.rel(path)} [{impl.label} --cache-stats]: {err}")
            continue
        if not found:
            problems.append(f"{oracle.rel(path)} [{impl.label} --cache-stats]: no `cache-stats` lines on stderr")
        cachestats.add(impl.stats, found)
    return problems


def collect_gc(path: Path, impls: list[Impl], timeout: float) -> list[str]:
    """One untimed ``--gc-stats`` run per x2 implementation, kept per kernel; returns problems."""
    problems = []
    for impl in impls:
        if impl.is_oracle:
            continue
        got = measure([*impl.cmd, "--gc-stats", str(path)], timeout)
        if got.exit != 0 or got.timed_out:
            problems.append(f"{oracle.rel(path)} [{impl.label} --gc-stats]: exited {got.exit}")
            continue
        try:
            impl.gc[path.stem] = gcstats.parse(got.stderr)
        except gcstats.StatsError as err:
            problems.append(f"{oracle.rel(path)} [{impl.label} --gc-stats]: {err}")
    return problems


def hit_rate_problems(impls: list[Impl], requirements: list[str]) -> list[str]:
    """Check ``KIND=RATE`` requirements (RATE in 0..1, or a percentage like 90%) against suite totals."""
    problems = []
    for item in requirements:
        kind, _, text = item.partition("=")
        try:
            rate = float(text.removesuffix("%")) / (100 if text.endswith("%") else 1)
        except ValueError:
            problems.append(f"--require-hit-rate wants KIND=RATE, got {item!r}")
            continue
        for impl in impls:
            if impl.is_oracle:
                continue
            counters = impl.stats.get(kind)
            have = cachestats.hit_rate(counters) if counters else None
            if have is None:
                problems.append(f"[{impl.label}]: no `{kind}` cache lookups recorded over the suite")
            elif have < rate:
                problems.append(f"[{impl.label}]: `{kind}` hit rate {have * 100:.2f}% over the suite, "
                                f"required {rate * 100:g}%")
    return problems


def kernels(names: list[str]) -> list[Path]:
    """Kernel files selected by name; all of ``bench/*.py`` when none are named."""
    if not names:
        found = sorted(BENCH.glob("*.py"))
        if not found:
            oracle.die("bench/ has no kernels")
        return found
    paths = []
    for name in names:
        path = BENCH / f"{name.removesuffix('.py')}.py"
        if not path.exists():
            oracle.die(f"no kernel {path.relative_to(oracle.ROOT)}")
        paths.append(path)
    return paths


def git_commit() -> str | None:
    """The current commit, if the repository is a git checkout."""
    try:
        done = subprocess.run(["git", "rev-parse", "--short=12", "HEAD"], cwd=oracle.ROOT,
                              capture_output=True, text=True, check=False)
    except FileNotFoundError:
        return None
    if done.returncode != 0:
        return None
    return done.stdout.strip() or None


def check_outputs(path: Path, impls: list[Impl], timeout: float) -> tuple[list[str], Measurement]:
    """Run each implementation once and compare its stdout with the oracle's; returns problems and the oracle's run."""
    shown = oracle.rel(path)
    want = measure([sys.executable, str(path)], timeout)
    if want.exit != 0 or want.timed_out:
        return [f"{shown}: the oracle exited {want.exit}: "
                + want.stderr.decode(errors="replace").strip()[-300:]], want
    lines = want.stdout.decode("utf-8", "replace").splitlines()
    if not 1 <= len(lines) <= MAX_LINES:
        return [f"{shown}: a kernel prints one to {MAX_LINES} lines; the oracle printed {len(lines)}"], want
    problems = []
    for impl in impls:
        if impl.is_oracle:
            continue
        got = measure([*impl.cmd, str(path)], timeout)
        if got.timed_out:
            problems.append(f"{shown} [{impl.label}]: timed out after {timeout:g}s")
        elif got.exit != 0 or got.stdout != want.stdout:
            problems.append(mismatch(shown, impl, got, want))
    return problems, want


def mismatch(shown: str, impl: Impl, got: Measurement, want: Measurement) -> str:
    """Problem text for a run of ``shown`` whose exit status or stdout differs from the oracle's ``want``."""
    def printed(run: Measurement) -> str:
        return repr(run.stdout.decode("utf-8", "backslashreplace")[:200])

    message = f"{shown} [{impl.label}]: exit {got.exit}, printed {printed(got)}, expected {printed(want)}"
    if got.exit:
        message += f"; stderr: {got.stderr.decode(errors='replace').strip()[-200:]}"
    return message


def time_kernel(path: Path, impls: list[Impl], runs: int, timeout: float, want: Measurement,
                watch: BinaryWatch, metric: str, count: bool) -> list[str]:
    """Best-of-``runs`` value of ``metric``, wall time, CPU time, instructions (with ``count``) and
    peak RSS per implementation, runs interleaved across implementations.

    One unmeasured run per implementation comes first, so no measured run pays for filling a cold
    code cache (x2's is keyed to the binary and starts empty after every build) or, on macOS,
    for the page faults whose kernel instructions a cold run's count includes. A measured run
    must exit 0 with the oracle's stdout ``want`` to count; when an x2 binary changes on disk
    measuring stops with that problem.
    """
    problems = []
    name = path.stem
    for impl in impls:
        measure([*impl.cmd, str(path)], timeout, bench_env(impl))
    for _ in range(runs):
        for impl in impls:
            got = measure([*impl.cmd, str(path)], timeout, bench_env(impl), count=count)
            if swapped := watch.changed():
                return [*problems, swapped]
            if got.exit != 0 or got.timed_out:
                problems.append(f"{oracle.rel(path)} [{impl.label}]: a timed run exited {got.exit}")
                continue
            if got.stdout != want.stdout:
                problems.append("a timed run: " + mismatch(oracle.rel(path), impl, got, want))
                continue
            impl.cost[name] = min(impl.cost.get(name, math.inf), got.value(metric))
            impl.wall[name] = min(impl.wall.get(name, math.inf), got.seconds)
            impl.cpu[name] = min(impl.cpu.get(name, math.inf), got.cpu)
            if got.instructions is not None:
                impl.instructions[name] = min(impl.instructions.get(name, got.instructions), got.instructions)
            impl.rss[name] = max(impl.rss.get(name, 0), got.rss)
    return problems


def geomean(values: list[float]) -> float:
    """Geometric mean of positive numbers."""
    return math.exp(sum(math.log(v) for v in values) / len(values)) if values else math.nan


def baseline(tag: str, metric: str) -> tuple[dict[tuple[str, tuple[str, ...], str], float], str | None]:
    """The value of ``metric`` per (impl, flags, kernel) from the latest history run carrying ``tag``,
    or a problem when that run did not record it (lines older than ``--metric`` hold ``seconds`` only)."""
    if not HISTORY.exists():
        return {}, None
    records = [json.loads(line) for line in HISTORY.read_text(encoding="utf-8").splitlines() if line.strip()]
    tagged = [record for record in records if record.get("tag") == tag]
    if not tagged:
        return {}, None
    run = tagged[-1]["run"]
    key = METRICS[metric]
    lines = [r for r in tagged if r["run"] == run]
    if any(r.get(key) is None for r in lines):
        return {}, (f"the latest `{tag}` run in bench/history.jsonl ({run}) did not record `{key}`, "
                    f"so it cannot be compared by {metric}; pass --metric=cpu or --metric=wall")
    return {(r["impl"], tuple(r["flags"]), r["kernel"]): r[key] for r in lines}, None


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Check and time benchmark kernels.")
    parser.add_argument("kernels", nargs="*", help="kernel names (default: all of bench/*.py)")
    parser.add_argument("--impls", default="oracle,match,threaded", help=f"comma list of {', '.join(IMPLS)}")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--metric", choices=METRICS, default="instructions",
                        help="what a run costs: instructions retired (default), CPU time or wall time")
    parser.add_argument("--runs", type=int,
                        help="measured runs per implementation, best kept (default 1 with instructions, else 5)")
    parser.add_argument("--timeout", type=float, default=300.0)
    parser.add_argument("--tag", help="label stored with each history line (e.g. gate5)")
    parser.add_argument("--no-record", action="store_true", help="do not append to bench/history.jsonl")
    parser.add_argument("--baseline-tag", help="report geometric-mean speedup over the latest run with this tag")
    parser.add_argument("--require-faster", default="", help="kernels (or `all`) where x2 must be at least as fast as the oracle")
    parser.add_argument("--require-under", action="append", default=[], metavar="KERNEL=LIMIT",
                        help="x2's best run of KERNEL is at most LIMIT: seconds, or with "
                             "--metric=instructions a count such as 400M")
    parser.add_argument("--require-geomean", type=float, help="minimum geometric-mean speedup of x2 over the oracle")
    parser.add_argument("--no-quicken", action="store_true", help="pass --no-quicken to x2")
    parser.add_argument("--deopt-stress", action="store_true", help="pass --deopt-stress to x2")
    parser.add_argument("--gc-stress", action="store_true", help="pass --gc-stress to x2")
    parser.add_argument("--gc-verify", action="store_true", help="pass --gc-verify to x2")
    parser.add_argument("--check-only", action="store_true",
                        help="only compare every implementation's output with the oracle's: no timing, no history")
    parser.add_argument("--deopt-seed", type=deopt_seed, metavar="N", help="pass --deopt-seed=N to x2")
    parser.add_argument("--cache-stats", action="store_true",
                        help="sum x2's --cache-stats report over the suite (extra untimed runs)")
    parser.add_argument("--gc-stats", action="store_true",
                        help="record x2's --gc-stats heap report (pause histogram, peak committed bytes) per kernel")
    parser.add_argument("--require-hit-rate", action="append", default=[], metavar="KIND=RATE",
                        help="suite-wide hit rate of a site kind (attr, global, call, item, iter); implies --cache-stats")
    parser.add_argument("--no-hot", action="store_true", help="pass --no-hot to x2 (hot counters never trip)")
    parser.add_argument("--require-rss-at-most-oracle", default="", metavar="K,K|all",
                        help="kernels (or `all`) where x2's peak RSS must be at most the oracle's")
    parser.add_argument("--variant", action="append", default=[], metavar="FLAG",
                        help="also measure every x2 implementation with FLAG appended")
    parser.add_argument("--require-variant-cost", type=float, metavar="FRACTION",
                        help="each x2 implementation's geomean speed is at least (1 - FRACTION) x its --variant twin's")
    parser.add_argument("--x2-no-hot", default="target/no-hot/release/x2",
                        help="the counter-free x2 binary the `x2-no-hot` implementation runs")
    parser.add_argument("--require-geomean-within", metavar="IMPL:FRACTION",
                        help="every other x2 implementation's geomean speed is at least (1 - FRACTION) x IMPL's")
    parser.add_argument("--require-speedup-over", action="append", default=[], metavar="IMPL:X:K,K|all",
                        help="every other x2 implementation is at least X times faster than IMPL on each kernel")
    parser.add_argument("--require-kernel-within", metavar="IMPL:FRACTION",
                        help="every other x2 implementation takes at most (1 + FRACTION) x IMPL's time on every kernel")
    args = parser.parse_args()
    if args.runs is None:
        args.runs = 1 if args.metric == "instructions" else 5
    args.runs = max(1, args.runs)

    x2_flags = tuple(flag for flag in ("--no-quicken", "--deopt-stress", "--gc-stress", "--gc-verify", "--no-hot")
                      if getattr(args, flag[2:].replace("-", "_")))
    if args.deopt_seed is not None:
        x2_flags += (f"--deopt-seed={args.deopt_seed}",)
    impls = make_impls(args.impls, args.x2, x2_flags, args.x2_no_hot)
    within = parse_within(args.require_geomean_within, impls)
    twins = [(impl, Impl(impl.name, [*impl.cmd, flag], [*impl.flags, flag]))
             for flag in args.variant for impl in impls if not impl.is_oracle]
    impls += [twin for _, twin in twins]
    if args.require_variant_cost is not None and not twins:
        oracle.die("--require-variant-cost needs --variant and an x2 implementation in --impls")
    stats = args.cache_stats or bool(args.require_hit_rate)
    if stats and all(impl.is_oracle for impl in impls):
        oracle.die("--cache-stats and --require-hit-rate need an x2 implementation in --impls")
    thresholds = (args.require_faster or args.require_under or args.require_geomean is not None
                  or args.require_rss_at_most_oracle)
    if thresholds and not any(impl.is_oracle for impl in impls):
        oracle.die("thresholds compare with the oracle; include it in --impls")

    paths = kernels(args.kernels)
    if args.check_only:
        if thresholds or stats or args.gc_stats or args.tag or args.baseline_tag:
            oracle.die("--check-only measures nothing; drop thresholds, stats, --tag and --baseline-tag")
        problems = [problem for path in paths for problem in check_outputs(path, impls, args.timeout)[0]]
        for problem in problems:
            print(f"error: {problem}")
        labels = ", ".join(impl.label for impl in impls if not impl.is_oracle)
        print(f"check-only: {len(paths)} kernels, {labels}: {len(problems)} mismatches")
        return 1 if problems else 0
    # Only the instructions metric counts: wall and cpu runs keep the plain launch (no counting
    # shim), so their times stay comparable with gate thresholds and earlier history.
    count = args.metric == "instructions"
    if count and (missing := counters.unavailable()):
        oracle.die(f"{missing}; pass --metric=cpu to time the kernels instead")
    watch = BinaryWatch(impls)
    for line in watch.header():
        print(line)
    problems = []
    for path in paths:
        found, want = check_outputs(path, impls, args.timeout)
        problems += found
        if not found:
            problems += time_kernel(path, impls, args.runs, args.timeout, want, watch, args.metric, count)
            if swapped := watch.changed():
                print(f"error: {swapped}")
                return 1
            if stats:
                problems += collect_stats(path, impls, args.timeout)
            if args.gc_stats:
                problems += collect_gc(path, impls, args.timeout)
    if not args.no_record:
        record(impls, args)
    problems += table(impls, paths, args)
    problems += check_thresholds(impls, paths, args)
    problems += variant_problems(twins, args.require_variant_cost)
    if within is not None:
        problems += within_problems(impls, *within)
    problems += speedup_problems(impls, paths, args.require_speedup_over)
    if args.require_kernel_within is not None:
        problems += kernel_within_problems(impls, args.require_kernel_within, args.metric)
    if stats:
        for impl in impls:
            if not impl.is_oracle:
                print(f"cache stats of {impl.label} over the suite:")
                for line in cachestats.table(impl.stats):
                    print(f"  {line}")
        problems += hit_rate_problems(impls, args.require_hit_rate)
    for impl in impls:
        for kernel, heap in impl.gc.items():
            print(f"gc {kernel} [{impl.label}]: minor={heap['minor']} major={heap['major']} "
                  f"slices={heap['slices']} peak_committed={heap['peak_committed_bytes'] / (1 << 20):.1f}MiB "
                  f"max_pause={heap['max_pause_us']}us pauses: {gcstats.histogram(heap['pause_histogram'])}")
    for problem in problems:
        print(f"error: {problem}")
    return 1 if problems else 0


def record(impls: list[Impl], args: argparse.Namespace) -> None:
    """Append one history line per measurement."""
    now = datetime.now(UTC)
    run = f"{now.strftime('%Y%m%dT%H%M%SZ')}-{os.urandom(3).hex()}"
    commit = git_commit()
    lines = []
    for impl in impls:
        for kernel in impl.cost:
            lines.append(json.dumps({
                "date": now.isoformat(timespec="seconds"), "run": run, "commit": commit, "tag": args.tag,
                "impl": impl.history_name,
                "version": oracle.pin() if impl.is_oracle else None,
                "flags": impl.flags, "kernel": kernel, "metric": args.metric,
                "instructions": impl.instructions.get(kernel), "seconds": round(impl.wall[kernel], 6),
                "cpu_seconds": round(impl.cpu[kernel], 6),
                "rss_bytes": impl.rss[kernel], "runs": args.runs,
                "gc": impl.gc.get(kernel),
            }, separators=(",", ":")))
    if lines:
        with HISTORY.open("a", encoding="utf-8") as history:
            history.write("\n".join(lines) + "\n")
        print(f"recorded {len(lines)} measurements in {oracle.rel(HISTORY)} as run {run}")


def show(metric: str, value: float) -> str:
    """A value of ``metric`` for messages: an instruction count (``412.3M``) or seconds (``0.210s``)."""
    return counters.human(value) if metric == "instructions" else f"{value:.3f}s"


def table(impls: list[Impl], paths: list[Path], args: argparse.Namespace) -> list[str]:
    """Print each kernel's cost by ``--metric`` (with wall time beside it when the metric is not
    wall), RSS, speedups and the baseline comparison; returns problems."""
    oracle_impl = next((impl for impl in impls if impl.is_oracle), None)
    metric = args.metric
    width = 36 if metric == "wall" else 46
    noun = {"instructions": "instructions retired", "cpu": "CPU time", "wall": "wall time"}[metric]
    print(f"metric: {noun}, best of {args.runs} run{'s' if args.runs > 1 else ''}; ratios compare {noun}")
    print(f"{'kernel':20}" + "".join(f"{impl.label:>{width}}" for impl in impls))
    for path in paths:
        kernel = path.stem
        cells = []
        for impl in impls:
            if kernel not in impl.cost:
                cells.append(f"{'-':>{width}}")
                continue
            speed = ""
            if oracle_impl and not impl.is_oracle and kernel in oracle_impl.cost:
                speed = f" x{oracle_impl.cost[kernel] / impl.cost[kernel]:.2f}"
            wall = "" if metric == "wall" else f" {impl.wall[kernel]:6.3f}s"
            cells.append(f"{show(metric, impl.cost[kernel]):>10}{wall} {impl.rss[kernel] / (1 << 20):7.1f}MiB"
                         f"{speed:>7}".rjust(width))
        print(f"{kernel:20}" + "".join(cells))
        if oracle_impl and kernel in oracle_impl.wall and not (
                SIZE_RANGE[0] <= oracle_impl.wall[kernel] <= SIZE_RANGE[1]):
            print(f"  note: {kernel} takes {oracle_impl.wall[kernel]:.3f}s under CPython; "
                  f"kernels are sized for {SIZE_RANGE[0]}-{SIZE_RANGE[1]}s")
    if oracle_impl:
        for impl in impls:
            if not impl.is_oracle:
                common = [k for k in impl.cost if k in oracle_impl.cost]
                mean = geomean([oracle_impl.cost[k] / impl.cost[k] for k in common])
                print(f"geomean speedup of {impl.label} over cpython: x{mean:.3f} ({len(common)} kernels)")
    if not args.baseline_tag:
        return []
    base, unusable = baseline(args.baseline_tag, metric)
    if unusable:
        return [unusable]
    problems = []
    for impl in impls:
        key = impl.history_name
        ratios = [base[(key, tuple(impl.flags), k)] / s for k, s in impl.cost.items()
                  if (key, tuple(impl.flags), k) in base]
        if not ratios:
            problems.append(f"no `{args.baseline_tag}` baseline in bench/history.jsonl for {impl.label}")
            continue
        print(f"geomean speedup of {impl.label} over the `{args.baseline_tag}` baseline: "
              f"x{geomean(ratios):.3f} ({len(ratios)} kernels)")
    return problems


def check_thresholds(impls: list[Impl], paths: list[Path], args: argparse.Namespace) -> list[str]:
    """Evaluate --require-* options against the measurements."""
    oracle_impl = next((impl for impl in impls if impl.is_oracle), None)
    x2s = [impl for impl in impls if not impl.is_oracle]
    problems = []
    selected = {path.stem for path in paths}
    faster = selected if args.require_faster == "all" else {
        name.strip() for name in args.require_faster.split(",") if name.strip()}
    metric = args.metric
    limits = {}
    for item in args.require_under:
        kernel, _, limit = item.partition("=")
        scale = {"k": 1e3, "M": 1e6, "G": 1e9}.get(limit[-1:], 1) if metric == "instructions" else 1
        try:
            limits[kernel] = float(limit[:-1] if scale != 1 else limit) * scale
        except ValueError:
            problems.append(f"--require-under wants KERNEL=LIMIT, got {item!r}")
    for kernel in sorted((faster | limits.keys()) - selected):
        problems.append(f"threshold names kernel {kernel!r}, which was not run")
    lean = selected if args.require_rss_at_most_oracle == "all" else {
        name.strip() for name in args.require_rss_at_most_oracle.split(",") if name.strip()}
    for kernel in sorted(lean - selected):
        problems.append(f"threshold names kernel {kernel!r}, which was not run")
    for impl in x2s:
        for kernel in sorted(lean & selected):
            mine, theirs = impl.rss.get(kernel), oracle_impl.rss.get(kernel) if oracle_impl else None
            if mine is None or theirs is None:
                problems.append(f"{kernel} [{impl.label}]: no RSS measurement to compare")
            elif mine > theirs:
                problems.append(f"{kernel} [{impl.label}]: peak RSS {mine / (1 << 20):.1f}MiB exceeds "
                                f"cpython's {theirs / (1 << 20):.1f}MiB")
        for kernel in sorted(faster & selected):
            mine, theirs = impl.cost.get(kernel), oracle_impl.cost.get(kernel) if oracle_impl else None
            if mine is None or theirs is None:
                problems.append(f"{kernel} [{impl.label}]: no measurement to compare")
            elif mine > theirs:
                problems.append(f"{kernel} [{impl.label}]: {show(metric, mine)} exceeds cpython's "
                                f"{show(metric, theirs)}")
        for kernel, limit in sorted(limits.items()):
            mine = impl.cost.get(kernel)
            if kernel in selected and (mine is None or mine > limit):
                shown = "no measurement" if mine is None else show(metric, mine)
                problems.append(f"{kernel} [{impl.label}]: {shown}, required at most {show(metric, limit)}")
        if args.require_geomean is not None and oracle_impl:
            common = [k for k in impl.cost if k in oracle_impl.cost]
            mean = geomean([oracle_impl.cost[k] / impl.cost[k] for k in common])
            if not common or len(common) < len(selected) or not mean >= args.require_geomean:
                problems.append(f"[{impl.label}]: geomean speedup x{mean:.3f} over {len(common)}/{len(selected)} "
                                f"kernels, required x{args.require_geomean:g} over all")
    return problems


def variant_problems(twins: list[tuple[Impl, Impl]], cost: float | None) -> list[str]:
    """Print each x2 implementation's geomean speed relative to its ``--variant`` twin; check ``cost``."""
    problems = []
    for impl, twin in twins:
        common = [k for k in impl.cost if k in twin.cost]
        if not common:
            problems.append(f"[{impl.label}] vs [{twin.label}]: no common measurements")
            continue
        ratio = geomean([twin.cost[k] / impl.cost[k] for k in common])
        print(f"geomean speed of {impl.label} relative to {twin.label}: x{ratio:.4f} ({len(common)} kernels)")
        if cost is not None and not ratio >= 1.0 - cost:
            problems.append(f"[{impl.label}]: x{ratio:.4f} of [{twin.label}]'s speed, "
                            f"required at least x{1.0 - cost:.4f}")
    return problems


def parse_within(spec: str | None, impls: list[Impl]) -> tuple[Impl, float] | None:
    """The reference implementation and fraction of ``--require-geomean-within=IMPL:FRACTION``.

    Dies when the value is malformed, IMPL is not an x2 implementation in ``impls``, or no other x2
    implementation is measured.
    """
    if spec is None:
        return None
    name, _, fraction = spec.partition(":")
    try:
        cost = float(fraction)
    except ValueError:
        oracle.die(f"--require-geomean-within wants IMPL:FRACTION, got {spec!r}")
    reference = next((impl for impl in impls if impl.name == name and not impl.is_oracle), None)
    if reference is None:
        oracle.die(f"--require-geomean-within: {name!r} is not an x2 implementation in --impls")
    if not any(impl is not reference and not impl.is_oracle for impl in impls):
        oracle.die("--require-geomean-within needs another x2 implementation in --impls")
    return reference, cost


def within_problems(impls: list[Impl], reference: Impl, cost: float) -> list[str]:
    """Print every other x2 implementation's geomean speed relative to ``reference``; check ``cost``."""
    problems = []
    for impl in impls:
        if impl is reference or impl.is_oracle:
            continue
        common = [k for k in impl.cost if k in reference.cost]
        if not common:
            problems.append(f"[{impl.label}] vs [{reference.label}]: no common measurements")
            continue
        ratio = geomean([reference.cost[k] / impl.cost[k] for k in common])
        print(f"geomean speed of {impl.label} relative to {reference.label}: x{ratio:.4f} ({len(common)} kernels)")
        if not ratio >= 1.0 - cost:
            problems.append(f"[{impl.label}]: x{ratio:.4f} of [{reference.label}]'s speed, "
                            f"required at least x{1.0 - cost:.4f}")
    return problems


def x2_reference(impls: list[Impl], name: str, option: str) -> Impl:
    """The x2 implementation ``name`` of ``impls``; dies when it is missing or alone."""
    reference = next((impl for impl in impls if impl.name == name and not impl.is_oracle), None)
    if reference is None:
        oracle.die(f"{option}: {name!r} is not an x2 implementation in --impls")
    if not any(impl is not reference and not impl.is_oracle for impl in impls):
        oracle.die(f"{option} needs another x2 implementation in --impls")
    return reference


def speedup_problems(impls: list[Impl], paths: list[Path], specs: list[str]) -> list[str]:
    """Check every ``--require-speedup-over=IMPL:X:KERNELS``: per kernel, other x2 implementations
    are at least X times faster than IMPL."""
    problems = []
    selected = {path.stem for path in paths}
    for spec in specs:
        name, _, rest = spec.partition(":")
        factor_text, _, kernel_text = rest.partition(":")
        try:
            factor = float(factor_text)
        except ValueError:
            oracle.die(f"--require-speedup-over wants IMPL:X:KERNELS, got {spec!r}")
        reference = x2_reference(impls, name, "--require-speedup-over")
        wanted = selected if kernel_text == "all" else {k.strip() for k in kernel_text.split(",") if k.strip()}
        for kernel in sorted(wanted - selected):
            problems.append(f"threshold names kernel {kernel!r}, which was not run")
        for impl in impls:
            if impl is reference or impl.is_oracle:
                continue
            for kernel in sorted(wanted & selected):
                base, mine = reference.cost.get(kernel), impl.cost.get(kernel)
                if base is None or mine is None:
                    problems.append(f"{kernel} [{impl.label}]: no measurement to compare with {reference.label}")
                    continue
                ratio = base / mine
                print(f"speedup of {impl.label} over {reference.label} on {kernel}: x{ratio:.2f}")
                if not ratio >= factor:
                    problems.append(f"{kernel} [{impl.label}]: x{ratio:.2f} over [{reference.label}], "
                                    f"required x{factor:g}")
    return problems


def kernel_within_problems(impls: list[Impl], spec: str, metric: str) -> list[str]:
    """Check ``--require-kernel-within=IMPL:FRACTION``: no kernel of another x2 implementation
    costs more than ``1 + FRACTION`` times IMPL's by ``metric``."""
    name, _, fraction = spec.partition(":")
    try:
        cost = float(fraction)
    except ValueError:
        oracle.die(f"--require-kernel-within wants IMPL:FRACTION, got {spec!r}")
    reference = x2_reference(impls, name, "--require-kernel-within")
    problems = []
    for impl in impls:
        if impl is reference or impl.is_oracle:
            continue
        for kernel, base in sorted(reference.cost.items()):
            mine = impl.cost.get(kernel)
            if mine is None:
                problems.append(f"{kernel} [{impl.label}]: no measurement to compare with {reference.label}")
            elif mine > base * (1.0 + cost):
                problems.append(f"{kernel} [{impl.label}]: {show(metric, mine)} is more than {cost:.0%} above "
                                f"[{reference.label}]'s {show(metric, base)}")
    return problems


if __name__ == "__main__":
    sys.exit(main())
