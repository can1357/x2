"""Record the oracle's behaviour for program tests as ``.out`` expectation files.

Usage: bless.py [TIER|PATH ...] [--jobs N] [--timeout SECONDS]      (default: every tier)

A test is admitted only if it passes the lint, runs under the pinned CPython
three times with PYTHONHASHSEED=0, 1 and random with identical stdout, exit
status and uncaught exception type, prints no default object repr
(``<… at 0x…>``), finishes within the timeout, and matches its ``# expect:``
header. Admitted tests get ``name.out`` (format: testfile.py); rejected tests
keep whatever expectation they had, which ``run.py`` then reports as stale.
On a platform other than the primary one (macOS), ``name.out`` stays as it is:
a test whose oracle outcome differs from it gets ``name.<sys.platform>.out``
(``name.linux.out``), and one whose outcome equals it loses that file.
Exit 1 when any test is rejected.
"""

import argparse
import difflib
import os
import re
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import oracle
from lint import lint_file
from testfile import (PRIMARY_PLATFORM, Expectation, ExpectationError, discover, parse_header,
                      platform_expectation_path, source_hash)

HASH_SEEDS = ("0", "1", "random")
DEFAULT_REPR = re.compile(rb"<[^<>\n]* at 0x[0-9A-Fa-f]+>")


def first_difference(left: bytes, right: bytes) -> str:
    """The first differing stdout line of two runs, for a rejection message."""
    a = left.decode("utf-8", "backslashreplace").splitlines()
    b = right.decode("utf-8", "backslashreplace").splitlines()
    for number, (x, y) in enumerate(zip(a, b), 1):
        if x != y:
            return f"line {number}: {x!r} vs {y!r}"
    return f"one output has {abs(len(a) - len(b))} extra lines" if len(a) != len(b) else "trailing bytes differ"


def bless(test: Path, timeout: float) -> tuple[str, str]:
    """Admit or reject one test; returns (status, detail) with status new/updated/unchanged/REJECT."""
    problems = lint_file(test)
    if problems:
        return "REJECT", "lint:\n  " + "\n  ".join(problems)
    header = parse_header(test.read_text(encoding="utf-8"))
    source = source_hash(test)
    cmd = [sys.executable, oracle.rel(test)]
    runs = [oracle.run_program(cmd, oracle.child_env(seed), timeout) for seed in HASH_SEEDS]
    for seed, run in zip(HASH_SEEDS, runs):
        if run.timed_out:
            return "REJECT", f"timed out after {timeout:g}s with PYTHONHASHSEED={seed}"
    first = runs[0]
    for run in runs:
        default_repr = DEFAULT_REPR.search(run.stdout)
        if default_repr:
            return "REJECT", (f"stdout contains a default object repr "
                              f"{default_repr.group().decode(errors='replace')!r}; "
                              "addresses differ between implementations (PLAN §3.2)")
    for seed, run in zip(HASH_SEEDS[1:], runs[1:]):
        if run.stdout != first.stdout:
            return "REJECT", (f"stdout differs between PYTHONHASHSEED=0 and {seed} "
                              f"({first_difference(first.stdout, run.stdout)}); "
                              "the output depends on str/bytes hash order or other per-run state")
        if (run.exit, run.exception) != (first.exit, first.exception):
            return "REJECT", (f"outcome differs between PYTHONHASHSEED=0 and {seed}: "
                              f"exit {first.exit}/{first.exception} vs {run.exit}/{run.exception}")
    if header.error is None and first.exception is not None:
        return "REJECT", (f"`# expect: stdout` but the oracle raised an uncaught {first.exception}:\n  "
                          + "\n  ".join(first.stderr.decode(errors="replace").splitlines()[-6:]))
    if header.error is not None and first.exception != header.error:
        found = f"uncaught {first.exception}" if first.exception else f"no uncaught exception (exit {first.exit})"
        return "REJECT", f"`# expect: error: {header.error}` but the oracle produced {found}"
    outcome = Expectation(source, first.exit, first.exception, first.stdout)
    expectation = outcome.encode()
    out = test.with_suffix(".out")
    if sys.platform != PRIMARY_PLATFORM and out.exists():
        try:
            primary = Expectation.decode(out.read_bytes())
        except ExpectationError:
            primary = None
        specific = platform_expectation_path(test)
        if primary is not None and (primary.exit, primary.exception, primary.stdout) == (
                outcome.exit, outcome.exception, outcome.stdout):
            if not specific.exists():
                return "unchanged", ""
            specific.unlink()
            return "updated", f"{oracle.rel(specific)} removed: the outcome equals {oracle.rel(out)}"
        out = specific
    previous = out.read_bytes() if out.exists() else None
    if previous == expectation:
        return "unchanged", ""
    temporary = out.with_name(f".{out.name}.{os.getpid()}.tmp")
    temporary.write_bytes(expectation)
    temporary.replace(out)
    if previous is None:
        return "new", ""
    detail = "\n  ".join(difflib.unified_diff(
        previous.decode("utf-8", "backslashreplace").splitlines(),
        expectation.decode("utf-8", "backslashreplace").splitlines(), "old", "new", lineterm="", n=0))
    return "updated", detail


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Bless corpus program tests against the pinned CPython.")
    parser.add_argument("targets", nargs="*", help="tiers (1-7 or t1-t7), files or directories")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=float, default=60.0, help="seconds per run (default 60)")
    args = parser.parse_args()
    tests = discover(args.targets)
    if not tests:
        print("bless: no tests selected", file=sys.stderr)
        return 1
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        results = list(pool.map(lambda test: bless(test, args.timeout), tests))
    counts: dict[str, int] = {}
    for test, (status, detail) in zip(tests, results):
        counts[status] = counts.get(status, 0) + 1
        if status != "unchanged":
            print(f"{status:9} {oracle.rel(test)}")
            if detail:
                print(f"  {detail}")
    summary = ", ".join(f"{counts.get(key, 0)} {key}" for key in ("new", "updated", "unchanged", "REJECT"))
    print(f"bless: {len(tests)} tests: {summary.replace('REJECT', 'rejected')}")
    return 1 if counts.get("REJECT") else 0


if __name__ == "__main__":
    sys.exit(main())
