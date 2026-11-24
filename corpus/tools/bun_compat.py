"""Bun compatibility report for x2, per namespace (docs/roadmap/bun-compat.md "Measuring").

Usage: bun_compat.py [namespace ...] [--x2 PATH] [--jobs N] [--timeout S] [--file-timeout S]
                     [--files SUBSTRING] [--markdown PATH]

For each namespace (all of ``bun_suite.NAMESPACES`` when none is given):

- **Surface coverage**: ``bun_enum.mjs`` runs under x2 and lists the namespace's export
  paths with the algorithm of ``target/bun-api/runtime.ts``, which produced Bun's inventory
  (namespace ``import()``, depth 4, class prototype chains); they are compared with the paths
  ``target/bun-api/surface.json`` tags ``runtime``. Every runtime path x2 lacks is printed.
  (``target/bun-api/x2-enum.js`` uses ``require`` and depth 3, which misses ``default`` and
  the deeper paths Bun's inventory has.)
- **Test results**: every borrowed test file runs as Bun's CI (scripts/runner.node.ts) runs
  it, from the cached repository root: ``x2 test --timeout=30000 <absolute path>``, and a
  vendored Node test (``bun_suite.is_node_test``) as a script, ``x2 run <flags> <absolute
  path>`` (``node_test_command``). Exit status 0 is a pass; a file still running after
  ``--file-timeout`` seconds is killed and counted as ``timeout``. Each file runs in a session
  of its own, killed whole when the file's run ends or the report is interrupted, so no
  process its tests start outlives it. Files listed in
  ``corpus/bun/<namespace>.xfail`` are expected to fail (``xfail``); one that passes is
  reported as ``xpass``, a stale entry. Each file's output is kept in
  ``target/bun-compat/<namespace>/<path>.log``.

``--markdown PATH`` also writes the results as Markdown: per namespace the counts, the passing
files, and every other file with the first error line of its log (``failure_line``).

The exit status is 1 when a namespace's coverage is below 100%, a file fails or times out
unexpectedly or an xfail entry passes; else 0.
"""

import argparse
import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import unquote

import bun_suite
import oracle

SURFACE = oracle.ROOT / "target" / "bun-api" / "surface.json"
ENUMERATOR = Path(__file__).resolve().parent / "bun_enum.mjs"
LOGS = oracle.ROOT / "target" / "bun-compat"
# Bun's CI gives a test file's tests half the file's 60 s budget each.
PER_TEST_TIMEOUT_MS = 30_000
# The `// Flags:` of a Node test Bun's runner passes on (`resolutionGatingFlags`): those that
# decide which modules resolve. The runner drops the others (V8's and Node's).
GATING_FLAGS = {"--expose-internals", "--experimental-quic", "--experimental-stream-iter", "--no-warnings"}
ANSI = re.compile(r"\x1b\[[0-9;]*m")
# Node's sequential tests share `common.PORT`; they run one at a time.
SEQUENTIAL = threading.Lock()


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


def node_test_command(x2: Path, path: str) -> tuple[list[str], dict[str, str]]:
    """The command and the extra environment Bun's runner gives the vendored Node test
    ``path`` (scripts/runner.node.ts `runOneTest`): a script run with the gating flags of its
    first ``// Flags:`` line, or ``test`` when it uses ``node:test`` and is not merely a
    driver of ``node:test``'s ``run()``. Bun also passes ``--config=bunfig.node-test.toml``;
    for ``run`` it only turns off auto-install, which x2 lacks, and ``x2 run`` takes no
    ``--config``, so only ``test`` gets it."""
    absolute = bun_suite.CACHE / path
    text = absolute.read_text(encoding="utf-8", errors="replace")
    flags_line = re.search(r"^// Flags:[^\S\r\n]+(--[^\r\n]*)$", text, re.M)
    flags = [flag for flag in flags_line[1].split() if flag.split("=")[0] in GATING_FLAGS] if flags_line else []
    with_test = "needs-test" in path or "node:test" in text
    imports_run = bool(re.search(r"""\brun\b[^\n]*=\s*require\(['"]node:test['"]\)""", text)
                       or re.search(r"""import\s*{[^}]*\brun\b[^}]*}\s*from\s*['"]node:test['"]""", text))
    registers_at_column_zero = bool(re.search(r"^(?:test|it|describe|suite)\s*[.(]", text, re.M))
    registers_tests = bool(re.search(r"(?:^|[^.\w])(?:test|it|describe|suite)\s*[.(]", text, re.M))
    run_driver = imports_run and not registers_at_column_zero and (not registers_tests or "NODE_TEST_CONTEXT" in text)
    if run_driver and "needs-test" not in path:
        with_test = False
    if with_test:
        command = [str(x2), "test", f"--config={bun_suite.CACHE / 'bunfig.node-test.toml'}", str(absolute)]
    else:
        command = [str(x2), "run", *flags, str(absolute)]
    env = {"FORCE_COLOR": "0", "NO_COLOR": "1", "BUN_DEBUG_QUIET_LOGS": "1", "BUN_TEST_DRAIN_EVENT_LOOP": "1"}
    if "/sequential/" in path:
        env["BUN_FEATURE_FLAG_NO_ORPHANS"] = "1"
    return command, env


class Sessions:
    """The sessions of the test files running now (``run_file``). A test file's servers and
    fixtures can outlive it: one it never reaps, or one still running when the file times out,
    would keep a port, its output pipe or a CPU. A session of its own per file lets its run end
    with all of them; ``stop`` ends every running file when the report is interrupted."""

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._running: set[int] = set()
        self._stopped = False

    @contextlib.contextmanager
    def run(self, command: list[str], env: dict[str, str]) -> Iterator[subprocess.Popen[bytes]]:
        """Starts ``command`` from the cached repository root in a new session, its output
        (stdout and stderr) on a pipe; the whole session is killed on leaving the context.
        Raises ``RuntimeError`` once stopped, so no file starts after an interruption."""
        with self._lock:
            if self._stopped:
                raise RuntimeError("bun_compat interrupted")
            proc = subprocess.Popen(command, cwd=bun_suite.CACHE, env=env, stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
            self._running.add(proc.pid)
        with proc:
            try:
                yield proc
            finally:
                with self._lock:
                    self._running.discard(proc.pid)
                _kill_session(proc.pid)

    def stop(self) -> None:
        """Kills every running file's session and refuses new ones."""
        with self._lock:
            self._stopped = True
            for pid in self._running:
                _kill_session(pid)


def _kill_session(pid: int) -> None:
    # The leader's pid is the session's process group; an empty group is already gone.
    with contextlib.suppress(ProcessLookupError):
        os.killpg(pid, signal.SIGKILL)


SESSIONS = Sessions()


def run_file(x2: Path, path: str, serial: int, timeout: float, log: Path) -> tuple[str, str]:
    """Runs one test file (``serial`` tells it from the others, as Node's `TEST_SERIAL_ID`);
    ``(outcome, one-line summary)``, the outcome ``pass``, ``fail`` or ``timeout``."""
    if bun_suite.is_node_test(path):
        command, extra = node_test_command(x2, path)
        extra["TEST_SERIAL_ID"] = str(serial)
    else:
        command, extra = [str(x2), "test", f"--timeout={PER_TEST_TIMEOUT_MS}", str(bun_suite.CACHE / path)], {}
    start = time.perf_counter()
    with tempfile.TemporaryDirectory(prefix="buntmp-") as tmp, SESSIONS.run(command, child_env(tmp) | extra) as proc:
        try:
            output, _ = proc.communicate(timeout=timeout)
            status = proc.returncode
        except subprocess.TimeoutExpired as expired:
            output = expired.stdout or b""
            status = None
    seconds = time.perf_counter() - start
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_bytes(output)
    if status is None:
        return "timeout", f"timed out after {timeout:g} s"
    text = ANSI.sub("", output.decode("utf-8", "replace")).splitlines()
    counts = " ".join(line.strip() for line in text if re.fullmatch(r" ?\d+ (pass|fail|skip|todo|errors?)", line))
    return "pass" if status == 0 else "fail", f"exit {status}, {seconds:.1f} s{', ' + counts if counts else ''}"


def failure_line(log: Path) -> str:
    """The first line of a failed run's log that reports an error (a GitHub Actions `::error`
    annotation, which ``bun test`` prints instead of the error under ``GITHUB_ACTIONS``,
    decoded), else its last line."""
    lines = [line.strip() for line in ANSI.sub("", log.read_text(encoding="utf-8", errors="replace")).splitlines()]
    lines = [line for line in lines if line]
    for line in lines:
        annotation = re.match(r"::error (?:.*?,)?title=(.*?)::", line)
        if annotation:
            return unquote(annotation[1])
        if re.search(r"^(\(fail\)|error\b|panic|thread '.*' panicked)|\b\w*(Error|Exception|Message)\b(\s*\[\w+\])?:",
                     line, re.I):
            return line
    return lines[-1] if lines else "(no output)"


def report(namespace: str, args: argparse.Namespace, x2: Path) -> tuple[bool, list[str]]:
    """Prints one namespace's report; whether it is complete (no unexpected result), and the
    report as Markdown lines."""
    ok = True
    wanted = runtime_paths(namespace)
    have, error = x2_paths(x2, namespace, args.timeout)
    missing = [path for path in wanted if path not in have]
    covered = len(wanted) - len(missing)
    percent = 100.0 * covered / len(wanted) if wanted else 100.0
    surface = f"surface {covered}/{len(wanted)} ({percent:.1f}%)"
    print(f"{namespace}: {surface}")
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

    def one(item: tuple[int, str]) -> tuple[str, str, str]:
        serial, path = item
        with SEQUENTIAL if "/sequential/" in path else contextlib.nullcontext():
            outcome, summary = run_file(x2, path, serial, args.file_timeout, logs / f"{path}.log")
        return path, outcome, summary

    counts = {"pass": 0, "fail": 0, "timeout": 0, "xfail": 0, "xpass": 0}
    passing, failing = [], []
    with ThreadPoolExecutor(args.jobs) as pool:
        try:
            for path, outcome, summary in pool.map(one, enumerate(tests)):
                if path in expected:
                    mark = "xpass" if outcome == "pass" else "xfail"
                else:
                    mark = outcome
                counts[mark] += 1
                if outcome == "pass":
                    passing.append(f"- `{path}`")
                else:
                    why = summary if outcome == "timeout" else failure_line(logs / f"{path}.log")
                    failing.append(f"- `{path}` ({mark}, {summary}): {why}")
                if mark != "pass":
                    reason = f"  # {expected[path]}" if path in expected else ""
                    print(f"  {mark} {path} ({summary}){reason}")
        except BaseException:
            # The sessions are out of reach of the terminal's Ctrl+C: end them here, or the
            # pool would wait for every running and queued file.
            pool.shutdown(wait=False, cancel_futures=True)
            SESSIONS.stop()
            raise
    ok &= counts["fail"] == 0 and counts["timeout"] == 0 and counts["xpass"] == 0
    totals = (f"tests {len(tests)}: {counts['pass']} pass, {counts['fail']} fail, {counts['timeout']} timeout, "
              f"{counts['xfail']} xfail, {counts['xpass']} xpass")
    print(f"  {totals} (logs in {oracle.rel(logs)})")
    markdown = [f"## {namespace}", "", f"{surface}; {totals}", "",
                f"### Passing ({len(passing)})", "", *passing, "",
                f"### Not passing ({len(failing)})", "", *failing, ""]
    return ok, markdown


def main() -> int:
    # Termination unwinds as Ctrl+C does, so ``report`` kills the running files' sessions.
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, lambda signum, _frame: sys.exit(128 + signum))
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Bun compatibility report for x2.")
    parser.add_argument("namespaces", nargs="*", help=f"default: {', '.join(bun_suite.NAMESPACES)}")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--jobs", type=int, default=max(1, (os.cpu_count() or 4) // 2))
    parser.add_argument("--timeout", type=float, default=60.0, help="seconds for the surface probe")
    parser.add_argument("--file-timeout", type=float, default=180.0, help="seconds per test file")
    parser.add_argument("--files", help="only test files whose path contains this text")
    parser.add_argument("--markdown", help="also write the results as Markdown to this file")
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
    if args.markdown:
        markdown = Path(args.markdown)
        markdown.parent.mkdir(parents=True, exist_ok=True)
        header = [f"# Bun compatibility of `{x2}`", "",
                  f"Bun suite at {bun_suite.REV}; `bun_compat.py {' '.join(sys.argv[1:])}`", ""]
        markdown.write_text("\n".join(header + [line for _, lines in results for line in lines]),
                            encoding="utf-8")
    return 0 if all(ok for ok, _ in results) else 1


if __name__ == "__main__":
    sys.exit(main())
