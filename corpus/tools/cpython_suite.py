"""CPython's own test suite (``Lib/test`` at the pinned version) under the oracle and x2: the gate
of every unit of docs/roadmap/stdlib-in-rust.md.

Usage: cpython_suite.py [MODULE ...] [--x2 PATH] [--modes default,interp[,noleaves]]
                        [--jobs N] [--stall S] [--timeout S] [--use RESOURCES] [--update]

``Lib/test`` of the CPython source release named by ``corpus/ORACLE`` is fetched once into
``target/corpus-cache/cpython/<pin>/`` (the tarball's SHA-256 is pinned in ``SOURCES``) and only
the ``test`` package is unpacked, so x2's own library modules are not shadowed. Each module runs
under the oracle and under x2 in each mode of ``--modes``: ``default`` (x2's defaults),
``interp`` (``--jit=off --baseline=off``), ``noleaves`` (the defaults with
``-X x2_leaves=off``, and ``X2_LEAVES=off`` for the interpreters tests start;
docs/contracts/builtins.md "Leaf accelerators") and ``noports`` (the defaults with
``-X native_stdlib=off``, and ``X2_NATIVE_STDLIB=off`` for the interpreters tests start: the
library's sources instead of its ports, ADR 0217). A run is
``cpython_suite_child.py``: ``unittest`` loads ``test.<MODULE>`` and streams every test's start,
result (subtests one by one) and stop, from a scratch working directory with the ``test``
package on ``PYTHONPATH``, ``test.support.use_resources`` from ``--use`` (default none, as
``python -m test`` without ``-u``) and the corpus tests' environment (no inherited ``PYTHON*``
or ``X2_*`` settings, ``PYTHONHASHSEED=0``).

A run that prints nothing for ``--stall`` seconds is killed, and one that dies is restarted:
the test that was running (else the last one started, whose signal handler or thread can end
the run after it stopped) is recorded as a ``<timeout>`` or ``<crash>`` event under its ID, and
the next attempt leaves out every test already started, so one hang does not hide the rest of
the module. ``--timeout`` bounds a module's attempts in one configuration.

IDs are normalized (memory addresses to ``0x?``, the scratch directory to ``<cwd>``, a
``@test_<pid>_tmp`` name to ``@test_?_tmp``) and compared with the oracle's. A difference is an
ID whose x2 outcome is a failure (``fail``, ``error`` or an unexpected success) where the
oracle's is not, an x2 ``<timeout>``/``<crash>`` event the oracle does not have at the same
test, ``<module-skip>`` where the oracle ran the module, or ``<load-error>`` when x2 could not
load it. Tests the oracle ran and x2 skipped or never reached are reported as coverage, not
as differences. ``corpus/cpython_suite/<MODULE>.remainder`` lists the differences x2 still has,
one ID per line (``#`` comments), each optionally after ``[MODE] `` when it occurs in that mode
only. A difference missing from the module's remainder file fails the run (exit 1); a listed
one that no longer occurs is reported as fixed. ``--update`` rewrites the remainder files of
the modules run with the differences found (keeping their header comments). With no MODULE,
every module with a remainder file runs.

Each run's events and output stay in ``target/cpython-suite/<MODULE>/<CONFIG>.{jsonl,log}``.
"""

import argparse
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

import corpus_cache
import oracle

# SHA-256 of ``Python-<pin>.tar.xz`` from python.org for each CPython version ``corpus/ORACLE``
# has named.
SOURCES = {"3.15.2": "8b5536d280142ecf6cdfe15d12a21ba1c65e300bbf7b28a8d0cdb849575797de"}
CHILD = Path(__file__).resolve().with_name("cpython_suite_child.py")
REMAINDERS = oracle.CORPUS / "cpython_suite"
RESULTS = oracle.ROOT / "target" / "cpython-suite"
# x2's flags in each ``--modes`` entry.
MODES = {
    "default": (),
    "interp": ("--jit=off", "--baseline=off"),
    "noleaves": ("-X", "x2_leaves=off"),
    "noports": ("-X", "native_stdlib=off"),
}
# Environment entries of each mode: ``noleaves`` and ``noports`` also reach the interpreters
# the tests start.
MODE_ENV = {"noleaves": {"X2_LEAVES": "off"}, "noports": {"X2_NATIVE_STDLIB": "off"}}
BAD = frozenset({"fail", "error", "xpass"})
# Attempts per module and configuration: the first run and the restarts after hangs and crashes.
MAX_ATTEMPTS = 25
POLL = 0.5
HEADER = re.compile(r"^\[(\w+)\] (.*)$")
# A subtest's ID: its test's dotted ID, then `` (params)`` or `` [message]``.
SUBTEST = re.compile(r"^([\w.]+\.\w+) [(\[]")
ADDRESS = re.compile(r"0x[0-9a-fA-F]+")
TESTFN = re.compile(r"@test_\d+_tmp")


@dataclass
class Run:
    """What one configuration of one module produced: an outcome per normalized ID, the events
    (``<timeout> ID``, ``<crash> ID``, ``<module-skip>``, ``<load-error>``) and a brief for each
    failure or event."""

    outcomes: dict[str, str] = field(default_factory=dict)
    briefs: dict[str, str] = field(default_factory=dict)
    events: set[str] = field(default_factory=set)
    attempts: int = 0
    seconds: float = 0.0

    def ran(self) -> int:
        """Tests and subtests with an outcome other than ``skip``."""
        return sum(outcome != "skip" for outcome in self.outcomes.values())


def tests(ids) -> int:
    """How many tests ``ids`` belong to, a subtest counting as its test."""
    return len({(match[1] if (match := SUBTEST.match(test_id)) else test_id) for test_id in ids})


def test_root() -> Path:
    """The directory holding the pinned release's ``test`` package, unpacked on first use."""
    pin = oracle.pin()
    sha256 = SOURCES.get(pin)
    if sha256 is None:
        oracle.die(f"no SHA-256 for Python-{pin}.tar.xz in cpython_suite.SOURCES; add the release's")
    cache = oracle.ROOT / "target" / "corpus-cache" / "cpython" / pin
    root = cache / "lib"
    if (root / "test" / "__init__.py").is_file():
        return root
    archive = corpus_cache.fetch(f"https://www.python.org/ftp/python/{pin}/Python-{pin}.tar.xz",
                                 cache / f"Python-{pin}.tar.xz", sha256)
    prefix = f"Python-{pin}/Lib/"
    with tempfile.TemporaryDirectory(dir=cache) as staging, tarfile.open(archive) as tar:
        members = []
        for member in tar.getmembers():
            if member.name.startswith(prefix + "test/"):
                member.name = member.name[len(prefix):]
                members.append(member)
        tar.extractall(staging, members=members, filter="data")
        shutil.rmtree(root, ignore_errors=True)
        Path(staging).rename(root)
    return root


def normalize(test_id: str, cwd: str) -> str:
    """``test_id`` without what changes from run to run: addresses, the scratch directory and
    ``test.support``'s per-process file names."""
    for directory in sorted({cwd, os.path.realpath(cwd)}, key=len, reverse=True):
        test_id = test_id.replace(directory, "<cwd>")
    return TESTFN.sub("@test_?_tmp", ADDRESS.sub("0x?", test_id))


def run_module(module: str, label: str, cmd: list[str], env: dict[str, str], use: str,
               stall: float, timeout: float) -> Run:
    """Run ``module`` under ``cmd`` until it finishes, restarting after hangs and crashes."""
    out_dir = RESULTS / module
    out_dir.mkdir(parents=True, exist_ok=True)
    events_path = out_dir / f"{label}.jsonl"
    log_path = out_dir / f"{label}.log"
    events_path.unlink(missing_ok=True)
    result = Run()
    started_all: list[str] = []
    deadline = time.monotonic() + timeout
    start = time.monotonic()
    with tempfile.TemporaryDirectory(prefix=f"cpython-suite-{module}-") as cwd, \
            open(log_path, "wb") as log:
        skip_path = Path(cwd).parent / f"{Path(cwd).name}.skip"
        try:
            while result.attempts < MAX_ATTEMPTS:
                result.attempts += 1
                skip_path.write_text("\n".join(started_all), encoding="utf-8")
                offset = events_path.stat().st_size if events_path.exists() else 0
                argv = [*cmd, str(CHILD), module, str(events_path), str(skip_path) if started_all else "-", use]
                log.write(f"$ {' '.join(argv)}\n".encode())
                log.flush()
                proc = subprocess.Popen(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=log,
                                        stderr=subprocess.STDOUT, start_new_session=True)
                killed = watch(proc, events_path, stall, deadline)
                status = proc.returncode
                events = read_events(events_path, offset)
                started = [event["start"] for event in events if "start" in event]
                stopped = {event["stop"] for event in events if "stop" in event}
                started_all += started
                for event in events:
                    if "id" in event:
                        test_id = normalize(event["id"], cwd)
                        result.outcomes[test_id] = event["outcome"]
                        if event["outcome"] in BAD:
                            result.briefs[test_id] = normalize(event.get("brief", ""), cwd)
                if any("module_skip" in event for event in events):
                    result.events.add("<module-skip>")
                    break
                if any(event.get("done") for event in events) and not killed and status == 0:
                    break
                # The test still running, else the last one started: a signal handler or a
                # thread it left behind can end the run after the test stopped.
                running = [test for test in started if test not in stopped] or started[-1:]
                kind = "<timeout>" if killed else "<crash>"
                if not running:
                    event = "<load-error>" if not started_all and not killed else kind
                    result.events.add(event)
                    result.briefs[event] = tail(log_path) if not killed else f"no progress for {stall:g}s"
                    break
                culprit = f"{kind} {normalize(running[-1], cwd)}"
                result.events.add(culprit)
                result.briefs[culprit] = (f"no progress for {stall:g}s" if killed
                                          else f"exit status {status}: {tail(log_path)}")
                if time.monotonic() >= deadline:
                    result.events.add("<timeout>")
                    result.briefs["<timeout>"] = f"module not finished after {timeout:g}s"
                    break
        finally:
            skip_path.unlink(missing_ok=True)
    result.seconds = time.monotonic() - start
    return result


def watch(proc: subprocess.Popen, events_path: Path, stall: float, deadline: float) -> bool:
    """Wait for ``proc``; kill its process group when the events file stops growing for
    ``stall`` seconds or ``deadline`` passes. Returns whether it was killed."""
    size, changed = -1, time.monotonic()
    while proc.poll() is None:
        now = time.monotonic()
        current = events_path.stat().st_size if events_path.exists() else 0
        if current != size:
            size, changed = current, now
        if now - changed >= stall or now >= deadline:
            kill(proc)
            return True
        time.sleep(POLL)
    kill(proc)  # what the run left behind dies with it
    return False


def kill(proc: subprocess.Popen) -> None:
    """SIGKILL ``proc``'s process group and reap ``proc``."""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait()


def read_events(path: Path, offset: int) -> list[dict]:
    """The complete JSON lines of ``path`` from byte ``offset`` on."""
    if not path.exists():
        return []
    with open(path, "rb") as stream:
        stream.seek(offset)
        lines = stream.read().split(b"\n")
    events = []
    for line in lines:
        try:
            events.append(json.loads(line))
        except ValueError:
            continue  # the last line of a killed run, cut short
    return events


def tail(log_path: Path) -> str:
    """The last non-empty output line of a run, for a brief."""
    lines = [line for line in log_path.read_bytes().decode("utf-8", "replace").splitlines() if line.strip()]
    return lines[-1][:300] if lines else ""


def differences(reference: Run, run: Run) -> dict[str, str]:
    """The differences of ``run`` from the oracle's ``reference``, each with its brief."""
    found = {}
    for test_id, outcome in run.outcomes.items():
        if outcome in BAD and reference.outcomes.get(test_id) not in BAD:
            found[test_id] = run.briefs.get(test_id, outcome)
    for event in run.events - reference.events:
        if event == "<module-skip>" and not reference.outcomes:
            continue
        found[event] = run.briefs.get(event, "")
    return found


def coverage(reference: Run, run: Run) -> tuple[int, int]:
    """Tests the oracle ran but ``run`` skipped, and those it has no outcome for."""
    skipped = missing = 0
    for test_id, outcome in reference.outcomes.items():
        if outcome == "skip":
            continue
        theirs = run.outcomes.get(test_id)
        skipped += theirs == "skip"
        missing += theirs is None
    return skipped, missing


def read_remainder(module: str) -> tuple[list[str], set[tuple[str | None, str]]]:
    """The comment lines and the ``(mode or None, ID)`` entries of ``module``'s remainder file."""
    path = REMAINDERS / f"{module}.remainder"
    comments, entries = [], set()
    if not path.exists():
        return comments, entries
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        if line.startswith("#"):
            comments.append(line)
            continue
        tagged = HEADER.match(line)
        entries.add((tagged[1], tagged[2]) if tagged else (None, line))
    return comments, entries


def write_remainder(module: str, comments: list[str], found: dict[str, dict[str, str]]) -> None:
    """Rewrite ``module``'s remainder file with the differences ``found`` per mode: an ID found
    in every mode run once, untagged, otherwise once per mode with its ``[MODE]`` tag."""
    modes = list(found)
    ids = sorted({test_id for differences in found.values() for test_id in differences})
    lines = comments or [f"# {module}: differences from CPython {oracle.pin()} x2 still has "
                         "(corpus/tools/cpython_suite.py)."]
    for test_id in ids:
        where = [mode for mode in modes if test_id in found[mode]]
        if len(where) == len(modes):
            lines.append(test_id)
        else:
            lines += [f"[{mode}] {test_id}" for mode in where]
    REMAINDERS.mkdir(parents=True, exist_ok=True)
    (REMAINDERS / f"{module}.remainder").write_text("\n".join(lines) + "\n", encoding="utf-8")


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="CPython's Lib/test under the oracle and x2, compared by test ID.")
    parser.add_argument("modules", nargs="*", help="test modules (test_re); default: those with a remainder file")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--modes", default="default,interp",
                        help=f"comma list of x2 modes from {', '.join(MODES)} (default default,interp)")
    parser.add_argument("--jobs", type=int, default=4, help="runs at a time (default 4)")
    parser.add_argument("--stall", type=float, default=120.0,
                        help="seconds without a new event before a run counts as hung (default 120)")
    parser.add_argument("--timeout", type=float, default=900.0,
                        help="seconds for all attempts of one module in one configuration (default 900)")
    parser.add_argument("--use", default="", help="test.support resources to enable, comma separated (default none)")
    parser.add_argument("--update", action="store_true", help="rewrite the remainder files with the differences found")
    args = parser.parse_args()
    modes = [mode.strip() for mode in args.modes.split(",") if mode.strip()]
    if not modes or any(mode not in MODES for mode in modes):
        parser.error(f"--modes wants a comma list of {', '.join(MODES)}")
    modules = args.modules or sorted(path.stem for path in REMAINDERS.glob("*.remainder"))
    if not modules:
        parser.error(f"no modules named and no remainder files in {oracle.rel(REMAINDERS)}")
    x2 = Path(args.x2) if Path(args.x2).is_absolute() else oracle.ROOT / args.x2
    if not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli` "
                   "(or use `cargo x cpython-suite`, which builds it)")
    root = test_root()
    env = {key: value for key, value in oracle.child_env().items() if not key.startswith("X2_")}
    env["PYTHONPATH"] = str(root)
    configs = {"oracle": [sys.executable], **{mode: [str(x2), *MODES[mode]] for mode in modes}}
    envs = {label: {**env, **MODE_ENV.get(label, {})} for label in configs}
    lock = threading.Lock()
    done = {}

    def one(task: tuple[str, str]) -> None:
        module, label = task
        run = run_module(module, label, configs[label], envs[label], args.use, args.stall, args.timeout)
        with lock:
            done[task] = run

    tasks = [(module, label) for module in modules for label in configs]
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        list(pool.map(one, tasks))
    return report(modules, modes, done, args.update)


def report(modules: list[str], modes: list[str], done: dict[tuple[str, str], Run], update: bool) -> int:
    """Print each module's comparison; return 1 when a difference is not in its remainder."""
    new_total = 0
    for module in modules:
        reference = done[(module, "oracle")]
        skipped = sum(outcome == "skip" for outcome in reference.outcomes.values())
        oracle_bad = sum(outcome in BAD for outcome in reference.outcomes.values())
        ran = [test_id for test_id, outcome in reference.outcomes.items() if outcome != "skip"]
        state = (f"oracle {tests(ran)} tests run ({len(ran)} results with subtests), {skipped} skipped"
                 + (f", {oracle_bad} failing" if oracle_bad else "")
                 + "".join(f", {event}" for event in sorted(reference.events)))
        comments, listed = read_remainder(module)
        found = {}
        parts = []
        news = []
        for mode in modes:
            run = done[(module, mode)]
            found[mode] = differences(reference, run)
            new = {test_id: brief for test_id, brief in found[mode].items()
                   if (None, test_id) not in listed and (mode, test_id) not in listed}
            cover_skip, cover_missing = coverage(reference, run)
            note = f"{mode}: {len(found[mode])} differences in {tests(found[mode])} tests"
            if new:
                note += f" ({len(new)} new)"
            if cover_skip or cover_missing:
                note += f"; coverage: {cover_skip} skipped, {cover_missing} not run"
            parts.append(note)
            news += [(mode, test_id, brief) for test_id, brief in sorted(new.items())]
        fixed = []
        for mode, test_id in sorted(listed, key=lambda entry: (entry[1], entry[0] or "")):
            relevant = modes if mode is None else [mode] if mode in modes else []
            if relevant and all(test_id not in found[run_mode] for run_mode in relevant):
                fixed.append(f"[{mode}] {test_id}" if mode else test_id)
        print(f"{module}: {state} · " + " · ".join(parts))
        for mode, test_id, brief in news:
            print(f"  new [{mode}] {test_id}" + (f": {brief}" if brief else ""))
        for entry in fixed:
            print(f"  fixed {entry}")
        if update:
            write_remainder(module, comments, found)
        else:
            new_total += len(news)
    print(f"results in {oracle.rel(RESULTS)}/<module>/<config>.{{jsonl,log}}")
    return 1 if new_total else 0


if __name__ == "__main__":
    sys.exit(main())
