"""Benchmark kernels: check results against the oracle, then measure time and peak RSS.

Usage: bench.py [KERNEL ...] [--impls oracle,match,threaded] [--x2 PATH] [--runs N]
                [--timeout S] [--tag TAG] [--no-record] [--baseline-tag TAG]
                [--require-faster K,K|all] [--require-under K=SECONDS ...] [--require-geomean X]
                [--no-quicken] [--deopt-stress] [--deopt-seed N]
                [--cache-stats] [--require-hit-rate KIND=RATE ...] [--gc-stats]

KERNEL is a name in ``bench/`` (``fib`` for ``bench/fib.py``; default: all).
Implementations: ``oracle`` (the pinned CPython), ``x2`` (default driver),
``match`` and ``threaded`` (``x2 --driver=…``). Every implementation must print
exactly the oracle's stdout first; then each runs ``--runs`` times, interleaved,
and the best wall time and the largest peak RSS are kept. One JSON line per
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
Every history line carries the process's peak RSS (``ru_maxrss``) as ``rss_bytes``.
"""

import argparse
import json
import math
import os
import subprocess
import sys
import tempfile
import threading
import time
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path

import cachestats
import gcstats
import oracle
from run import deopt_seed

BENCH = oracle.ROOT / "bench"
HISTORY = BENCH / "history.jsonl"
IMPLS = {"oracle": [], "x2": [], "match": ["--driver=match"], "threaded": ["--driver=threaded"]}
MAX_LINES = 3
SIZE_RANGE = (0.4, 1.0)


@dataclass
class Impl:
    """One implementation configuration under measurement."""

    name: str
    cmd: list[str]
    flags: list[str]
    seconds: dict[str, float] = field(default_factory=dict)
    rss: dict[str, int] = field(default_factory=dict)
    stats: cachestats.Totals = field(default_factory=dict)
    gc: dict[str, dict[str, int | list[int]]] = field(default_factory=dict)

    @property
    def is_oracle(self) -> bool:
        """Whether this is the reference interpreter."""
        return self.name == "oracle"

    @property
    def label(self) -> str:
        """Display name."""
        return "cpython" if self.is_oracle else " ".join(["x2", *self.flags])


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


def measure(cmd: list[str], timeout: float) -> Measurement:
    """Run ``cmd`` once, reporting wall time, the child's CPU time (user + system) and its peak resident set size in bytes."""
    with tempfile.TemporaryFile() as stderr:
        start = time.perf_counter()
        proc = subprocess.Popen(cmd, cwd=oracle.ROOT, env=oracle.child_env(), stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=stderr)
        killer = threading.Timer(timeout, proc.kill)
        killer.start()
        assert proc.stdout is not None
        stdout = proc.stdout.read()
        _, status, usage = os.wait4(proc.pid, 0)
        seconds = time.perf_counter() - start
        killer.cancel()
        proc.returncode = os.waitstatus_to_exitcode(status)
        proc.stdout.close()
        stderr.seek(0)
        errors = stderr.read()
    # ru_maxrss is in bytes on macOS and in KiB on Linux.
    rss = usage.ru_maxrss if sys.platform == "darwin" else usage.ru_maxrss * 1024
    return Measurement(stdout, errors, proc.returncode, seconds, usage.ru_utime + usage.ru_stime, rss,
                       timed_out=seconds >= timeout)


def make_impls(spec: str, x2_arg: str, x2_flags: tuple[str, ...] = ()) -> list[Impl]:
    """The implementations in the comma list ``spec``, running ``x2_arg`` (relative to the root) for x2.

    ``x2_flags`` follow each x2 implementation's own flags.

    Dies on an unknown or empty list, or when an x2 implementation is named and the binary is missing.
    """
    names = [name.strip() for name in spec.split(",") if name.strip()]
    unknown = [name for name in names if name not in IMPLS]
    if unknown or not names:
        oracle.die(f"unknown implementation {', '.join(unknown)}; choose from {', '.join(IMPLS)}")
    x2 = Path(x2_arg) if Path(x2_arg).is_absolute() else oracle.ROOT / x2_arg
    if any(name != "oracle" for name in names) and not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli`")
    impls = []
    for name in names:
        flags = [] if name == "oracle" else [*IMPLS[name], *x2_flags]
        impls.append(Impl(name, [sys.executable] if name == "oracle" else [str(x2), *flags], flags))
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


def check_outputs(path: Path, impls: list[Impl], timeout: float) -> list[str]:
    """Run each implementation once and compare its stdout with the oracle's; returns problems."""
    shown = oracle.rel(path)
    want = measure([sys.executable, str(path)], timeout)
    if want.exit != 0 or want.timed_out:
        return [f"{shown}: the oracle exited {want.exit}: "
                + want.stderr.decode(errors="replace").strip()[-300:]]
    lines = want.stdout.decode("utf-8", "replace").splitlines()
    if not 1 <= len(lines) <= MAX_LINES:
        return [f"{shown}: a kernel prints one to {MAX_LINES} lines; the oracle printed {len(lines)}"]
    problems = []
    for impl in impls:
        if impl.is_oracle:
            continue
        got = measure([*impl.cmd, str(path)], timeout)
        if got.timed_out:
            problems.append(f"{shown} [{impl.label}]: timed out after {timeout:g}s")
        elif got.exit != 0 or got.stdout != want.stdout:
            problems.append(mismatch(shown, impl, got, want))
    return problems


def mismatch(shown: str, impl: Impl, got: Measurement, want: Measurement) -> str:
    """Problem text for a run of ``shown`` whose exit status or stdout differs from the oracle's ``want``."""
    def printed(run: Measurement) -> str:
        return repr(run.stdout.decode("utf-8", "backslashreplace")[:200])

    message = f"{shown} [{impl.label}]: exit {got.exit}, printed {printed(got)}, expected {printed(want)}"
    if got.exit:
        message += f"; stderr: {got.stderr.decode(errors='replace').strip()[-200:]}"
    return message


def time_kernel(path: Path, impls: list[Impl], runs: int, timeout: float) -> list[str]:
    """Best-of-``runs`` wall time and peak RSS per implementation, runs interleaved across implementations."""
    problems = []
    name = path.stem
    for _ in range(runs):
        for impl in impls:
            got = measure([*impl.cmd, str(path)], timeout)
            if got.exit != 0 or got.timed_out:
                problems.append(f"{oracle.rel(path)} [{impl.label}]: a timed run exited {got.exit}")
                continue
            impl.seconds[name] = min(impl.seconds.get(name, math.inf), got.seconds)
            impl.rss[name] = max(impl.rss.get(name, 0), got.rss)
    return problems


def geomean(values: list[float]) -> float:
    """Geometric mean of positive numbers."""
    return math.exp(sum(math.log(v) for v in values) / len(values)) if values else math.nan


def baseline(tag: str) -> dict[tuple[str, tuple[str, ...], str], float]:
    """Seconds per (impl, flags, kernel) from the latest history run carrying ``tag``."""
    if not HISTORY.exists():
        return {}
    records = [json.loads(line) for line in HISTORY.read_text(encoding="utf-8").splitlines() if line.strip()]
    tagged = [record for record in records if record.get("tag") == tag]
    if not tagged:
        return {}
    run = tagged[-1]["run"]
    return {(r["impl"], tuple(r["flags"]), r["kernel"]): r["seconds"] for r in tagged if r["run"] == run}


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Check and time benchmark kernels.")
    parser.add_argument("kernels", nargs="*", help="kernel names (default: all of bench/*.py)")
    parser.add_argument("--impls", default="oracle,match,threaded", help=f"comma list of {', '.join(IMPLS)}")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--runs", type=int, default=5, help="timed runs per implementation (best is kept)")
    parser.add_argument("--timeout", type=float, default=300.0)
    parser.add_argument("--tag", help="label stored with each history line (e.g. gate5)")
    parser.add_argument("--no-record", action="store_true", help="do not append to bench/history.jsonl")
    parser.add_argument("--baseline-tag", help="report geometric-mean speedup over the latest run with this tag")
    parser.add_argument("--require-faster", default="", help="kernels (or `all`) where x2 must be at least as fast as the oracle")
    parser.add_argument("--require-under", action="append", default=[], metavar="KERNEL=SECONDS",
                        help="x2 must finish KERNEL within SECONDS (best run)")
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
    args = parser.parse_args()

    x2_flags = tuple(flag for flag in ("--no-quicken", "--deopt-stress", "--gc-stress", "--gc-verify")
                      if getattr(args, flag[2:].replace("-", "_")))
    if args.deopt_seed is not None:
        x2_flags += (f"--deopt-seed={args.deopt_seed}",)
    impls = make_impls(args.impls, args.x2, x2_flags)
    stats = args.cache_stats or bool(args.require_hit_rate)
    if stats and all(impl.is_oracle for impl in impls):
        oracle.die("--cache-stats and --require-hit-rate need an x2 implementation in --impls")
    thresholds = args.require_faster or args.require_under or args.require_geomean is not None
    if thresholds and not any(impl.is_oracle for impl in impls):
        oracle.die("thresholds compare with the oracle; include it in --impls")

    paths = kernels(args.kernels)
    if args.check_only:
        if thresholds or stats or args.gc_stats or args.tag or args.baseline_tag:
            oracle.die("--check-only measures nothing; drop thresholds, stats, --tag and --baseline-tag")
        problems = [problem for path in paths for problem in check_outputs(path, impls, args.timeout)]
        for problem in problems:
            print(f"error: {problem}")
        labels = ", ".join(impl.label for impl in impls if not impl.is_oracle)
        print(f"check-only: {len(paths)} kernels, {labels}: {len(problems)} mismatches")
        return 1 if problems else 0
    problems = []
    for path in paths:
        found = check_outputs(path, impls, args.timeout)
        problems += found
        if not found:
            problems += time_kernel(path, impls, max(1, args.runs), args.timeout)
            if stats:
                problems += collect_stats(path, impls, args.timeout)
            if args.gc_stats:
                problems += collect_gc(path, impls, args.timeout)
    if not args.no_record:
        record(impls, args)
    problems += table(impls, paths, args)
    problems += check_thresholds(impls, paths, args)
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
        for kernel, seconds in impl.seconds.items():
            lines.append(json.dumps({
                "date": now.isoformat(timespec="seconds"), "run": run, "commit": commit, "tag": args.tag,
                "impl": "cpython" if impl.is_oracle else "x2",
                "version": oracle.pin() if impl.is_oracle else None,
                "flags": impl.flags, "kernel": kernel, "seconds": round(seconds, 6),
                "rss_bytes": impl.rss[kernel], "runs": max(1, args.runs),
                "gc": impl.gc.get(kernel),
            }, separators=(",", ":")))
    if lines:
        with HISTORY.open("a", encoding="utf-8") as history:
            history.write("\n".join(lines) + "\n")
        print(f"recorded {len(lines)} measurements in {oracle.rel(HISTORY)} as run {run}")


def table(impls: list[Impl], paths: list[Path], args: argparse.Namespace) -> list[str]:
    """Print times, RSS, speedups and the baseline comparison; returns problems."""
    oracle_impl = next((impl for impl in impls if impl.is_oracle), None)
    print(f"{'kernel':20}" + "".join(f"{impl.label:>36}" for impl in impls))
    for path in paths:
        kernel = path.stem
        cells = []
        for impl in impls:
            if kernel not in impl.seconds:
                cells.append(f"{'-':>36}")
                continue
            speed = ""
            if oracle_impl and not impl.is_oracle and kernel in oracle_impl.seconds:
                speed = f" x{oracle_impl.seconds[kernel] / impl.seconds[kernel]:.2f}"
            cells.append(f"{impl.seconds[kernel]:9.3f}s {impl.rss[kernel] / (1 << 20):7.1f}MiB{speed:>7}".rjust(36))
        print(f"{kernel:20}" + "".join(cells))
        if oracle_impl and kernel in oracle_impl.seconds and not (
                SIZE_RANGE[0] <= oracle_impl.seconds[kernel] <= SIZE_RANGE[1]):
            print(f"  note: {kernel} takes {oracle_impl.seconds[kernel]:.3f}s under CPython; "
                  f"kernels are sized for {SIZE_RANGE[0]}-{SIZE_RANGE[1]}s")
    if oracle_impl:
        for impl in impls:
            if not impl.is_oracle:
                common = [k for k in impl.seconds if k in oracle_impl.seconds]
                mean = geomean([oracle_impl.seconds[k] / impl.seconds[k] for k in common])
                print(f"geomean speedup of {impl.label} over cpython: x{mean:.3f} ({len(common)} kernels)")
    if not args.baseline_tag:
        return []
    base = baseline(args.baseline_tag)
    problems = []
    for impl in impls:
        key = "cpython" if impl.is_oracle else "x2"
        ratios = [base[(key, tuple(impl.flags), k)] / s for k, s in impl.seconds.items()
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
    limits = {}
    for item in args.require_under:
        kernel, _, seconds = item.partition("=")
        try:
            limits[kernel] = float(seconds)
        except ValueError:
            problems.append(f"--require-under wants KERNEL=SECONDS, got {item!r}")
    for kernel in sorted((faster | limits.keys()) - selected):
        problems.append(f"threshold names kernel {kernel!r}, which was not run")
    for impl in x2s:
        for kernel in sorted(faster & selected):
            mine, theirs = impl.seconds.get(kernel), oracle_impl.seconds.get(kernel) if oracle_impl else None
            if mine is None or theirs is None:
                problems.append(f"{kernel} [{impl.label}]: no measurement to compare")
            elif mine > theirs:
                problems.append(f"{kernel} [{impl.label}]: {mine:.3f}s is slower than cpython's {theirs:.3f}s")
        for kernel, limit in sorted(limits.items()):
            mine = impl.seconds.get(kernel)
            if kernel in selected and (mine is None or mine > limit):
                shown = "no measurement" if mine is None else f"{mine:.3f}s"
                problems.append(f"{kernel} [{impl.label}]: {shown}, required at most {limit:g}s")
        if args.require_geomean is not None and oracle_impl:
            common = [k for k in impl.seconds if k in oracle_impl.seconds]
            mean = geomean([oracle_impl.seconds[k] / impl.seconds[k] for k in common])
            if not common or len(common) < len(selected) or not mean >= args.require_geomean:
                problems.append(f"[{impl.label}]: geomean speedup x{mean:.3f} over {len(common)}/{len(selected)} "
                                f"kernels, required x{args.require_geomean:g} over all")
    return problems


if __name__ == "__main__":
    sys.exit(main())
