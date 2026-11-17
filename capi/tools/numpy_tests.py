"""Run numpy's test modules one interpreter process each and compare x2 with CPython.

  numpy_tests.py run INTERP NUMPY_DIR OUT.json [--prelude CODE] [--timeout S]
                     [--deselect FILE] [--flag ARG ...] [MODULE ...]
      runs `pytest -q -rfE` on every `<NUMPY_DIR>/**/tests/test_*.py` (or the given modules,
      relative to NUMPY_DIR) under INTERP, one process per module, and writes
      {module: {"status": last pytest line, "counts": {...}, "failures": [FAILED/ERROR lines],
      "seconds": s}} to OUT.json; FILE lists `module::test-id  # reason` lines deselected on
      every interpreter (tests x2 cannot run by design, e.g. ones that start threads); each
      --flag is passed to INTERP before `-c` (e.g. `--flag=--jit=on`)
  numpy_tests.py compare CPYTHON.json X2.json [--markdown] [--require-all]
      per-module passed/failed counts of both runs, the modules where x2 matches CPython's
      passed count, and totals; with --require-all, exit 1 unless every module matches (x2
      passes as many tests as CPython, with no failures or errors): Gate 12

pytest must be importable by INTERP (PYTHONPATH). Gate 12's subsets are the modules listed by
`compare` as matching.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time

# Each module runs from an empty directory, so nothing in the caller's directory (a stray
# `re.py`, a numpy checkout) shadows the modules under test.
EMPTY_DIR = tempfile.mkdtemp(prefix="numpy-tests-")
COUNT = re.compile(r"(\d+) (passed|failed|errors?|skipped|xfailed|xpassed|deselected)")


def discover(numpy_dir):
    found = []
    for directory, _, files in os.walk(numpy_dir):
        if os.sep + "tests" not in directory + os.sep:
            continue
        for name in files:
            if name.startswith("test_") and name.endswith(".py"):
                found.append(os.path.relpath(os.path.join(directory, name), numpy_dir))
    return sorted(found)


def deselections(path):
    """{module: [test ids]} from a deselect file (`module::id  # reason` lines)."""
    found = {}
    if not path:
        return found
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            entry = line.split("#", 1)[0].strip()
            if entry:
                module, _, test = entry.partition("::")
                found.setdefault(module, []).append(test)
    return found


def run_module(interp, flags, numpy_dir, module, prelude, timeout, deselected):
    """(status line, FAILED/ERROR summary lines) of one pytest run.

    The root directory is the numpy package, so node ids (deselections, FAILED lines) read
    `_core/tests/test_x.py::test_y[param]` on every interpreter."""
    path = os.path.join(numpy_dir, module)
    options = ["-q", "-rfE", "-p", "no:cacheprovider", "--rootdir", numpy_dir]
    for test in deselected:
        options += ["--deselect", f"{module}::{test}"]
    code = (f"{prelude}\nimport sys, pytest\n"
            f"sys.exit(pytest.main({options + [path]!r}))")
    try:
        done = subprocess.run([interp, *flags, "-c", code], capture_output=True, text=True,
                              timeout=timeout, cwd=EMPTY_DIR)
    except subprocess.TimeoutExpired:
        return "TIMEOUT", []
    lines = [line for line in done.stdout.splitlines() if line.strip()]
    failures = [line[:300] for line in lines if line.startswith(("FAILED ", "ERROR "))]
    if lines and COUNT.search(lines[-1]):
        return lines[-1], failures
    errors = [line for line in done.stderr.splitlines() if line.strip()]
    status = (errors[-1] if errors else f"exit {done.returncode}") + f" (exit {done.returncode})"
    return status, failures


def counts_of(status):
    counts = {}
    for value, kind in COUNT.findall(status):
        counts["errors" if kind == "error" else kind] = int(value)
    return counts


def run(args):
    # Modules run from an empty directory: make relative paths absolute first.
    if os.sep in args.interp:
        args.interp = os.path.abspath(args.interp)
    args.numpy_dir = os.path.abspath(args.numpy_dir)
    modules = args.modules or discover(args.numpy_dir)
    deselect = deselections(args.deselect)
    results = {}
    for module in modules:
        start = time.time()
        status, failures = run_module(args.interp, args.flag, args.numpy_dir, module,
                                      args.prelude, args.timeout, deselect.get(module, []))
        results[module] = {"status": status, "counts": counts_of(status), "failures": failures,
                           "seconds": round(time.time() - start, 1)}
        print(f"{module}: {status}", flush=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(results, handle, indent=1, sort_keys=True)
    return 0


def compare(args):
    with open(args.cpython, encoding="utf-8") as handle:
        cpython = json.load(handle)
    with open(args.x2, encoding="utf-8") as handle:
        x2 = json.load(handle)
    rows, totals = [], {"cpython": 0, "x2": 0, "x2_failed": 0, "matching": 0}
    for module in sorted(set(cpython) | set(x2)):
        expected = cpython.get(module, {}).get("counts", {})
        actual = x2.get(module, {}).get("counts", {})
        bad = actual.get("failed", 0) + actual.get("errors", 0) + actual.get("error", 0)
        same = bool(actual) and bad == 0 and actual.get("passed", 0) == expected.get("passed", 0)
        totals["cpython"] += expected.get("passed", 0)
        totals["x2"] += actual.get("passed", 0)
        totals["x2_failed"] += bad
        totals["matching"] += same
        status = x2.get(module, {}).get("status", "not run")
        rows.append((module, expected.get("passed", 0), actual.get("passed", 0), bad,
                     "yes" if same else "", "" if actual else status))
    if args.markdown:
        print("| Module | CPython passed | x2 passed | x2 failed+errors | matches | x2 note |")
        print("|---|---|---|---|---|---|")
        for row in rows:
            note = row[5].replace("|", "\\|")
            print(f"| `{row[0]}` | {row[1]} | {row[2]} | {row[3]} | {row[4]} | {note} |")
    else:
        for row in rows:
            print(f"{row[0]:60} {row[1]:6} {row[2]:6} {row[3]:6} {row[4]:3} {row[5]}")
    print(f"\nmodules: {len(rows)}, matching: {totals['matching']}; passed: CPython "
          f"{totals['cpython']}, x2 {totals['x2']}; x2 failed+errors: {totals['x2_failed']}")
    if args.require_all and totals["matching"] != len(rows):
        return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    runner = commands.add_parser("run")
    runner.add_argument("interp")
    runner.add_argument("numpy_dir")
    runner.add_argument("out")
    runner.add_argument("modules", nargs="*")
    runner.add_argument("--prelude", default="")
    runner.add_argument("--timeout", type=float, default=900)
    runner.add_argument("--deselect", help="file of `module::test-id  # reason` lines")
    runner.add_argument("--flag", action="append", default=[],
                        help="interpreter option, repeatable (use --flag=--jit=on)")
    comparer = commands.add_parser("compare")
    comparer.add_argument("cpython")
    comparer.add_argument("x2")
    comparer.add_argument("--markdown", action="store_true")
    comparer.add_argument("--require-all", action="store_true")
    args = parser.parse_args()
    return run(args) if args.command == "run" else compare(args)


if __name__ == "__main__":
    sys.exit(main())
