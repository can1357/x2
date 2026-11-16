"""T0: compare x2's front-end dumps with the oracle's on the CPython stdlib and corpus/t0.

Usage: t0.py [KIND ...] [--files PATH ...] [--x2 PATH] [--jobs N] [--show N] [--min-mibs X]

KIND is tokens, ast, ast-pos or sym (default: all four). For each file,
``x2 --dump=KIND FILE`` must print exactly what
``corpus/oracles/dump.py --kind KIND FILE`` prints under the pinned CPython.
Files: every ``.py`` under ``sysconfig.get_path('stdlib')`` except
``site-packages``, plus every ``.py`` under ``corpus/t0`` (or ``--files``).
Reference dumps are cached in ``target/corpus-cache/t0/<version>-<dump.py hash>/<kind>/<source sha256>``.
Front-end throughput comes from x2's in-process measurement,
``x2 --parse-throughput FILE...`` (decode and parse, no process start-up or
dump formatting), over the compared files outside ``corpus/t0``, in batches that
fit the OS argument limit. The last line is ``t0-summary <json>``. Exit 1 on any
mismatch, or when throughput is below ``--min-mibs``.
"""

import argparse
import hashlib
import json
import os
import subprocess
import sys
import sysconfig
import threading
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

import oracle

KINDS = ("tokens", "ast", "ast-pos", "sym")
DUMP = oracle.CORPUS / "oracles" / "dump.py"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "t0"
TIMEOUT = 120.0
SHOWN_CHARS = 160
THROUGHPUT_PREFIX = "parse-throughput "
# Room left in the argument list for the environment and the command itself.
ARG_MARGIN = 64 * 1024


@dataclass
class Verdict:
    """The comparison of one file under one kind."""

    path: Path
    kind: str
    ok: bool
    detail: str


STDLIB = Path(sysconfig.get_path("stdlib"))


def shown(path: Path) -> str:
    """A short name for a file: ``Lib/…`` inside the stdlib, else relative to the repository."""
    if path.is_relative_to(STDLIB):
        return f"Lib/{path.relative_to(STDLIB)}"
    return oracle.rel(path)


def default_files() -> list[Path]:
    """The stdlib sources (without site-packages) and the corpus T0 files."""
    files = []
    for folder, dirs, names in os.walk(STDLIB):
        dirs[:] = sorted(d for d in dirs if d != "site-packages")
        files += [Path(folder) / name for name in sorted(names) if name.endswith(".py")]
    files += sorted((oracle.CORPUS / "t0").rglob("*.py"))
    return files


def selected_files(paths: list[str]) -> list[Path]:
    """Files named on the command line, directories expanded."""
    files = []
    for name in paths:
        path = Path(name) if Path(name).exists() else oracle.ROOT / name
        if path.is_dir():
            files += sorted(path.rglob("*.py"))
        elif path.is_file():
            files.append(path)
        else:
            oracle.die(f"no such file or directory: {name}")
    return files


def reference(path: Path, data: bytes, kind: str, cache: Path) -> bytes:
    """The oracle's dump of ``path``, from the cache when present."""
    entry = cache / kind / hashlib.sha256(data).hexdigest()
    if entry.exists():
        return entry.read_bytes()
    done = subprocess.run([sys.executable, str(DUMP), "--kind", kind, str(path)], cwd=oracle.ROOT,
                          env=oracle.child_env(), capture_output=True, timeout=TIMEOUT, check=False)
    if done.returncode != 0:
        tail = done.stderr.decode(errors="replace").strip().splitlines()[-1:]
        raise RuntimeError(f"dump.py exited {done.returncode}: {' '.join(tail)}")
    entry.parent.mkdir(parents=True, exist_ok=True)
    temporary = entry.with_name(f".{entry.name}.{os.getpid()}.{threading.get_ident()}.tmp")
    temporary.write_bytes(done.stdout)
    temporary.replace(entry)
    return done.stdout


def first_difference(expected: bytes, actual: bytes) -> str:
    """The first differing line of two dumps."""
    want = expected.decode("utf-8", "backslashreplace").splitlines()
    have = actual.decode("utf-8", "backslashreplace").splitlines()
    for number in range(max(len(want), len(have))):
        a = want[number] if number < len(want) else "<end of output>"
        b = have[number] if number < len(have) else "<end of output>"
        if a != b:
            return (f"line {number + 1}:\n      oracle: {a[:SHOWN_CHARS]}\n"
                    f"      x2:    {b[:SHOWN_CHARS]}")
    return "outputs differ only in line endings or a missing final newline"


def compare(path: Path, kind: str, x2: str, cache: Path) -> Verdict:
    """Dump one file with both front ends and compare."""
    data = path.read_bytes()
    try:
        expected = reference(path, data, kind, cache)
    except (RuntimeError, subprocess.TimeoutExpired) as err:
        return Verdict(path, kind, ok=False, detail=f"oracle: {err}")
    try:
        done = subprocess.run([x2, f"--dump={kind}", str(path)], cwd=oracle.ROOT, env=oracle.child_env(),
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=TIMEOUT, check=False)
    except subprocess.TimeoutExpired:
        return Verdict(path, kind, ok=False, detail=f"x2 timed out after {TIMEOUT:g}s")
    if done.returncode != 0:
        tail = done.stderr.decode("utf-8", "backslashreplace").strip().splitlines()[-1:]
        return Verdict(path, kind, ok=False, detail=f"x2 exited {done.returncode}: {' '.join(tail)}")
    if done.stdout != expected:
        return Verdict(path, kind, ok=False, detail=first_difference(expected, done.stdout))
    return Verdict(path, kind, ok=True, detail="")


def batches(paths: list[str]) -> list[list[str]]:
    """Split ``paths`` into argument lists that fit the OS limit on exec arguments."""
    limit = max(ARG_MARGIN, os.sysconf("SC_ARG_MAX") - sum(len(k) + len(v) + 2 for k, v in os.environ.items())
                - ARG_MARGIN)
    groups: list[list[str]] = [[]]
    used = 0
    for path in paths:
        size = len(os.fsencode(path)) + 1 + 8  # the string, its NUL and the argv pointer
        if groups[-1] and used + size > limit:
            groups.append([])
            used = 0
        groups[-1].append(path)
        used += size
    return [group for group in groups if group]


def throughput(x2: str, files: list[Path]) -> tuple[dict[str, float], str | None]:
    """Combined ``x2 --parse-throughput`` result over ``files``: (totals, error)."""
    totals = {"bytes": 0.0, "files": 0.0, "seconds": 0.0}
    for group in batches([str(path) for path in files]):
        try:
            done = subprocess.run([x2, "--parse-throughput", *group], cwd=oracle.ROOT, env=oracle.child_env(),
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=TIMEOUT * 10, check=False)
        except subprocess.TimeoutExpired:
            return totals, "x2 --parse-throughput timed out"
        lines = done.stdout.decode("utf-8", "replace").splitlines()
        if done.returncode != 0 or len(lines) != 1 or not lines[0].startswith(THROUGHPUT_PREFIX):
            tail = " ".join(done.stderr.decode("utf-8", "replace").strip().splitlines()[-1:])
            return totals, (f"x2 --parse-throughput exited {done.returncode} printing {lines[:2]!r}; "
                            f"expected one `parse-throughput mib_per_s=… bytes=… files=… seconds=…` line. {tail}")
        try:
            fields = dict(item.split("=", 1) for item in lines[0][len(THROUGHPUT_PREFIX):].split())
            for key in totals:
                totals[key] += float(fields[key])
        except (KeyError, ValueError) as err:
            return totals, f"cannot parse {lines[0]!r}: {err}"
    return totals, None


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Compare x2 front-end dumps with the oracle's (T0).")
    parser.add_argument("kinds", nargs="*", help=f"dump kinds: {', '.join(KINDS)} (default: all)")
    parser.add_argument("--files", nargs="+", default=[], help="only these files or directories")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--show", type=int, default=20, help="failures to print per kind (default 20)")
    parser.add_argument("--min-mibs", type=float, default=0.0,
                        help="fail if `x2 --parse-throughput` reports fewer MiB/s than this")
    args = parser.parse_args()
    kinds = list(dict.fromkeys(args.kinds)) or list(KINDS)
    unknown = [kind for kind in kinds if kind not in KINDS]
    if unknown:
        oracle.die(f"unknown dump kind {', '.join(unknown)}; choose from {', '.join(KINDS)}")
    if not DUMP.exists():
        oracle.die(f"{oracle.rel(DUMP)} is missing; T0 needs the oracle dump script")
    x2 = Path(args.x2) if Path(args.x2).is_absolute() else oracle.ROOT / args.x2
    if not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli`")
    files = selected_files(args.files) if args.files else default_files()
    dump_hash = hashlib.sha256(DUMP.read_bytes()).hexdigest()[:16]
    cache = CACHE / f"{oracle.pin()}-{dump_hash}"
    jobs = [(path, kind) for kind in kinds for path in files]
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        verdicts = list(pool.map(lambda job: compare(job[0], job[1], str(x2), cache), jobs))
    corpus_t0 = (oracle.CORPUS / "t0").resolve()
    measured = [path for path in files if not path.resolve().is_relative_to(corpus_t0)]
    speed = throughput(str(x2), measured) if measured else None
    return report(verdicts, kinds, speed, args)


def report(verdicts: list[Verdict], kinds: list[str], speed: tuple[dict[str, float], str | None] | None,
           args: argparse.Namespace) -> int:
    """Print failures, per-kind counts, throughput and the summary line; return the exit status."""
    counts = {kind: {"passed": 0, "total": 0} for kind in kinds}
    for kind in kinds:
        failures = [v for v in verdicts if v.kind == kind and not v.ok]
        for verdict in failures[:args.show]:
            print(f"FAIL [{kind}] {shown(verdict.path)}\n    {verdict.detail}")
        if len(failures) > args.show:
            print(f"... {len(failures) - args.show} more [{kind}] failures")
    for verdict in verdicts:
        counts[verdict.kind]["total"] += 1
        counts[verdict.kind]["passed"] += verdict.ok
    print("t0")
    for kind, count in counts.items():
        print(f"  {kind}: {count['passed']}/{count['total']} passed")
    summary: dict[str, object] = {"kinds": counts}
    status = 0 if all(c["passed"] == c["total"] and c["total"] for c in counts.values()) else 1
    if speed is None:
        print("  throughput: not measured (no compared file outside corpus/t0)")
        if args.min_mibs:
            print("error: --min-mibs needs files outside corpus/t0 to measure")
            status = 1
    elif speed[1] is not None:
        print(f"error: throughput: {speed[1]}")
        status = 1
    else:
        totals = speed[0]
        mibs = totals["bytes"] / (1 << 20) / totals["seconds"] if totals["seconds"] else 0.0
        print(f"  throughput (x2 --parse-throughput): {mibs:.2f} MiB/s ({totals['bytes']:.0f} bytes "
              f"parsed in {totals['seconds']:.3f} s over {totals['files']:.0f} files)")
        summary["ast_mib_per_s"] = round(mibs, 3)
        if mibs < args.min_mibs:
            print(f"error: throughput {mibs:.2f} MiB/s is below the required {args.min_mibs:g} MiB/s")
            status = 1
    print("t0-summary " + json.dumps(summary, separators=(",", ":"), sort_keys=True))
    return status


if __name__ == "__main__":
    sys.exit(main())
