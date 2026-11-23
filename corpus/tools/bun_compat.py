"""Bun compatibility report for x2, per namespace (docs/roadmap/bun-compat.md "Measuring").

Usage: bun_compat.py [namespace ...] [--x2 PATH] [--jobs N] [--timeout S] [--file-timeout S]
                     [--files SUBSTRING]

For each namespace (all of ``bun_suite.NAMESPACES`` when none is given):

- **Surface coverage**: ``bun_enum.mjs`` runs under x2 and lists the namespace's export
  paths with the algorithm of ``target/bun-api/runtime.ts``, which produced Bun's inventory
  (namespace ``import()``, depth 4, class prototype chains); they are compared with the paths
  ``target/bun-api/surface.json`` tags ``runtime``. Every runtime path x2 lacks is printed.
  (``target/bun-api/x2-enum.js`` uses ``require`` and depth 3, which misses ``default`` and
  the deeper paths Bun's inventory has.)
- **Test results**: every borrowed test file runs as Bun's CI runs it, from the cached
  repository root: ``x2 test --timeout=30000 <absolute path>``. Exit status 0 is a pass.
  Files listed in ``corpus/bun/<namespace>.xfail`` are expected to fail (``xfail``); one that
  passes is reported as ``xpass``, a stale entry. Each file's output is kept in
  ``target/bun-compat/<namespace>/<path>.log``.

The exit status is 1 when a namespace's coverage is below 100%, a file fails unexpectedly or
an xfail entry passes; else 0.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import bun_suite
import oracle

SURFACE = oracle.ROOT / "target" / "bun-api" / "surface.json"
ENUMERATOR = Path(__file__).resolve().parent / "bun_enum.mjs"
LOGS = oracle.ROOT / "target" / "bun-compat"
# Bun's CI gives a test file's tests half the file's 60 s budget each.
PER_TEST_TIMEOUT_MS = 30_000


def runtime_paths(namespace: str) -> list[str]:
    """The export paths ``surface.json`` tags ``runtime`` for ``namespace``."""
    if not SURFACE.is_file():
        oracle.die(f"{oracle.rel(SURFACE)} is missing (the Bun API inventory)")
    module = json.loads(SURFACE.read_text(encoding="utf-8"))["modules"].get(namespace)
    if module is None:
        oracle.die(f"{oracle.rel(SURFACE)} has no module {namespace!r}")
    return sorted({item["path"] for item in module["items"] if "runtime" in item["sources"]})


def x2_paths(x2: Path, namespace: str, timeout: float) -> tuple[set[str], str | None]:
    """The export paths x2 has for ``namespace``, or an error description."""
    # From a directory of its own: x2's importer would also see the files beside the script.
    with tempfile.TemporaryDirectory() as directory:
        script = Path(directory) / ENUMERATOR.name
        shutil.copyfile(ENUMERATOR, script)
        try:
            done = subprocess.run([str(x2), str(script), namespace], cwd=directory,
                                  env=child_env(), stdin=subprocess.DEVNULL, capture_output=True,
                                  timeout=timeout, check=False)
        except subprocess.TimeoutExpired:
            return set(), f"bun_enum.mjs timed out after {timeout:g} s"
    for line in done.stdout.decode("utf-8", "replace").splitlines():
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        if record.get("module") == namespace:
            if not record.get("loaded"):
                return set(), f"cannot load: {record.get('error')}"
            return set(record["paths"]), None
    tail = done.stderr.decode("utf-8", "replace").strip().splitlines()[-1:]
    return set(), f"bun_enum.mjs exit status {done.returncode}: {' '.join(tail)}"


def child_env(tmp: str | None = None) -> dict[str, str]:
    """The environment of a test run, as Bun's CI gives one (scripts/runner.node.ts
    `spawnBun`/`spawnBunTest`): forced colors, GitHub Actions annotations, `CI`, Bun's testing
    feature flag and a temporary directory of its own; the switches that would change Bun's
    reporter for an AI agent removed."""
    env = oracle.child_env()
    for name in ("AGENT", "CLAUDECODE", "REPL_ID", "NO_COLOR", "BUILDKITE"):
        env.pop(name, None)
    env.update(
        FORCE_COLOR="1",
        GITHUB_ACTIONS="true",
        CI="true",
        BUN_FEATURE_FLAG_INTERNAL_FOR_TESTING="1",
        BUN_DEBUG_QUIET_LOGS="1",
        BUN_GARBAGE_COLLECTOR_LEVEL="1",
        BUN_RUNTIME_TRANSPILER_CACHE_PATH="0",
        BUN_DISABLE_SLOW_FILESYSTEM_WARNING="1",
    )
    if tmp is not None:
        env.update(TMPDIR=tmp, BUN_TMPDIR=tmp, TEST_TMPDIR=tmp)
    return env


def run_file(x2: Path, path: str, timeout: float, log: Path) -> tuple[bool, str]:
    """Runs one test file; ``(passed, one-line summary)``."""
    command = [str(x2), "test", f"--timeout={PER_TEST_TIMEOUT_MS}", str(bun_suite.CACHE / path)]
    start = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="buntmp-") as tmp:
        try:
            done = subprocess.run(command, cwd=bun_suite.CACHE, env=child_env(tmp), stdin=subprocess.DEVNULL,
                                  stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout, check=False)
            output = done.stdout
            status = done.returncode
        except subprocess.TimeoutExpired as expired:
            output = expired.stdout or b""
            status = None
    seconds = time.perf_counter() - start
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_bytes(output)
    if status is None:
        return False, f"timed out after {timeout:g} s"
    text = re.sub(r"\x1b\[[0-9;]*m", "", output.decode("utf-8", "replace")).splitlines()
    counts = " ".join(line.strip() for line in text if re.fullmatch(r" ?\d+ (pass|fail|skip|todo|errors?)", line))
    return status == 0, f"exit {status}, {seconds:.1f} s{', ' + counts if counts else ''}"


def report(namespace: str, args: argparse.Namespace, x2: Path) -> bool:
    """Prints one namespace's report; whether it is complete (no unexpected result)."""
    ok = True
    wanted = runtime_paths(namespace)
    have, error = x2_paths(x2, namespace, args.timeout)
    missing = [path for path in wanted if path not in have]
    covered = len(wanted) - len(missing)
    percent = 100.0 * covered / len(wanted) if wanted else 100.0
    print(f"{namespace}: surface {covered}/{len(wanted)} ({percent:.1f}%)")
    if error is not None:
        print(f"  surface error: {error}")
    for path in missing:
        print(f"  missing {path}")
    ok &= not missing and error is None

    files = bun_suite.fetch(namespace)
    bun_suite.install(files)
    tests = [path for path in files["tests"] if args.files is None or args.files in path]
    expected = bun_suite.xfails(namespace)
    unknown = [path for path in expected if path not in files["tests"]]
    for path in unknown:
        print(f"  stale xfail entry (no such test file): {path}")
    ok &= not unknown
    logs = LOGS / namespace.replace(":", "-")

    def one(path: str) -> tuple[str, bool, str]:
        passed, summary = run_file(x2, path, args.file_timeout, logs / f"{path}.log")
        return path, passed, summary

    counts = {"pass": 0, "fail": 0, "xfail": 0, "xpass": 0}
    with ThreadPoolExecutor(args.jobs) as pool:
        for path, passed, summary in pool.map(one, tests):
            if path in expected:
                mark = "xpass" if passed else "xfail"
            else:
                mark = "pass" if passed else "fail"
            counts[mark] += 1
            if mark != "pass":
                reason = f"  # {expected[path]}" if path in expected else ""
                print(f"  {mark} {path} ({summary}){reason}")
    ok &= counts["fail"] == 0 and counts["xpass"] == 0
    print(f"  tests {len(tests)}: {counts['pass']} pass, {counts['fail']} fail, "
          f"{counts['xfail']} xfail, {counts['xpass']} xpass (logs in {oracle.rel(logs)})")
    return ok


def main() -> int:
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Bun compatibility report for x2.")
    parser.add_argument("namespaces", nargs="*", help=f"default: {', '.join(bun_suite.NAMESPACES)}")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 4) // 2))
    parser.add_argument("--timeout", type=float, default=60.0, help="seconds for the surface probe")
    parser.add_argument("--file-timeout", type=float, default=180.0, help="seconds per test file")
    parser.add_argument("--files", help="only test files whose path contains this text")
    args = parser.parse_args()
    x2 = Path(args.x2)
    if not x2.is_absolute():
        x2 = oracle.ROOT / x2
    if not x2.is_file():
        oracle.die(f"no x2 binary at {x2}")
    namespaces = args.namespaces or list(bun_suite.NAMESPACES)
    for namespace in namespaces:
        if namespace not in bun_suite.NAMESPACES:
            oracle.die(f"unknown namespace {namespace!r}; known: {', '.join(bun_suite.NAMESPACES)}")
    results = [report(namespace, args, x2) for namespace in namespaces]
    return 0 if all(results) else 1


if __name__ == "__main__":
    sys.exit(main())
