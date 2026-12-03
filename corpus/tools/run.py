"""Run program tests under an implementation and compare with the blessed expectations.

Usage: run.py [TIER|PATH ...] [--impl x2|oracle] [--x2 PATH] [--driver match|threaded]
              [--mode interp|baseline|jit|tiers|default]
              [--gc-stress] [--gc-verify] [--no-quicken] [--deopt-stress] [--deopt-seed N]
              [--step-reenter] [--cache-stats] [--thread-stress] [--jit on|off] [--jit-stress]
              [--baseline off|on|always] [--x2-flag FLAG]
              [--hash-seed N]
              [--features TAG,TAG] [--strict] [--min-tests N] [--require-tiers]
              [--jobs N] [--timeout S]

A test passes when stdout bytes, exit status and uncaught exception type all
equal its ``.out`` file. ``# xfail:`` tests may fail; one that passes is an
unexpected XPASS. ``--strict`` (used by gates, implied by ``--impl oracle``)
treats xfail headers as absent. The last line printed is
``corpus-summary <json>`` for docs/STATUS.md; the same summary, with the date,
commit and whether whole tiers ran (``whole_tiers``: only tier targets, no
``--features``), is appended to ``corpus/summaries.jsonl``, which ``cargo x status``
reads (``--no-record`` skips that). Exit 1 on any unexpected result,
on an empty selection, when fewer than ``--min-tests`` tests were selected, or
(with ``--require-tiers``) when a tier named on the command line has no tests.
``--mode`` names the execution tiers, always with explicit flags since x2's own defaults
are ``--jit=on --baseline=on``: ``interp`` (the default: ``--jit=off --baseline=off``, the
interpreter alone), ``baseline`` (``--jit=off --baseline=on``), ``jit`` (``--jit=on
--baseline=off``), ``tiers`` (``--jit=on --baseline=on``) and ``default`` (no tier flags: the
binary's defaults). ``--jit``, ``--jit-stress`` and ``--baseline`` come after the mode's flags
and override them (``--jit-stress`` alone is the stressed JIT without the baseline tier).
The x2 flags are passed through unchanged. Every x2 run gets a pinned
``PYTHONHASHSEED`` (derived from the test's path, or ``--hash-seed N``) and,
under ``--jit-stress``, a pinned ``X2_JIT_STRESS_SEED``; each FAIL/TIMEOUT
prints them, with the command line and the rest of the child's ``PYTHON*``/``X2_*``
environment (``env -u`` for inherited variables it drops), as a ``replay:`` line. A test tagged with a
library feature (``LIBRARY_FEATURES``: output that is a property of a system library, such
as the exact bytes zlib deflates to) runs only when x2 reports the same library value as
the oracle; otherwise it is a ``skip`` with both values, never a failure. Under ``--cache-stats`` the report
x2 prints to stderr is summed over all tests and printed per site kind; it never
takes part in the comparison.

Under ``--impl x2`` a second pass reruns, with ``-X x2_leaves=off`` after the other x2 flags,
every selected Python test that imports a module x2 owns in ``lib/`` (a package counts when
it holds one, a submodule when it lies in one): with the ``_x2_*`` leaf accelerators refused,
the owned modules run their Python reference code and must print the same expectations
(docs/contracts/builtins.md, "Leaf accelerators"). Its results are reported apart, marked
``[x2_leaves=off]``, and summed under ``leaves_off`` in the summary; an unexpected one fails
the run like any other. ``--no-leaves-pass`` skips it.
"""

import argparse
import ast
import difflib
import json
import os
import re
import shlex
import sys
import zlib
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

import cachestats
import oracle
from testfile import (Expectation, ExpectationError, HeaderError, discover, expectation_path,
                      parse_header, source_hash, tier_of)

X2_FLAGS = ("--gc-stress", "--gc-verify", "--no-quicken", "--deopt-stress", "--step-reenter", "--cache-stats",
             "--thread-stress")
# Modes that make every program much slower get a longer default per-test timeout.
SUMMARIES = oracle.ROOT / "corpus" / "summaries.jsonl"
SLOW_FLAGS = ("--gc-stress", "--gc-verify", "--deopt-stress", "--jit-stress", "--thread-stress")
# The tier flags of each ``--mode`` (x2's defaults are ``--jit=on --baseline=on``).
MODES = {"interp": ("--jit=off", "--baseline=off"), "baseline": ("--jit=off", "--baseline=on"),
         "jit": ("--jit=on", "--baseline=off"), "tiers": ("--jit=on", "--baseline=on"), "default": ()}
DIFF_LINES = 12
UNEXPECTED = ("FAIL", "XPASS", "ERROR", "TIMEOUT")
# x2's own library modules (crates/vm/src/import/owned.rs), and the option of the second pass.
OWNED_LIB = oracle.ROOT / "lib"
LEAVES_OFF = ("-X", "x2_leaves=off")
# Features whose expected output belongs to a system library rather than to the interpreter:
# each maps to a program printing the library's identity under both interpreters.
LIBRARY_FEATURES = {
    "zlib-oracle-version": "import zlib; print(zlib.ZLIB_RUNTIME_VERSION)",
    "ndbm-oracle-library": "import _dbm; print(_dbm.library)",
    "readline-oracle-library": ("import readline; print(readline.backend, readline._READLINE_LIBRARY_VERSION, "
                                "hasattr(readline, 'append_history_file'))"),
    # `_tkinter` exists only where x2's build found Tcl/Tk (ADR 0124); Tcl 8 and 9 differ in
    # visible ways (string length of non-BMP characters), so the major versions must match.
    "tcl-oracle-major": "import tkinter; tkinter.Tcl(); print('Tcl', tkinter.TclVersion // 1)",
}


@dataclass
class Result:
    """The verdict on one test."""

    test: Path
    tier: int
    status: str
    detail: str
    stats: cachestats.Totals


def short_diff(expected: bytes, actual: bytes) -> str:
    """A unified diff of two stdouts cut to a few lines."""
    lines = list(difflib.unified_diff(
        expected.decode("utf-8", "backslashreplace").splitlines(keepends=True),
        actual.decode("utf-8", "backslashreplace").splitlines(keepends=True),
        "expected", "actual", n=1))
    shown = [line.rstrip("\n") if line.endswith("\n") else line + "  (no newline at end)" for line in lines]
    if not shown and expected != actual:
        shown = ["stdout differs only in line endings or trailing bytes"]
    if len(shown) > DIFF_LINES:
        shown = shown[:DIFF_LINES] + [f"... {len(shown) - DIFF_LINES} more diff lines"]
    return "\n".join(shown)


def test_seed(test: Path, salt: str) -> int:
    """A seed in ``[0, 2**32)`` derived from the test's repository path, stable across runs and machines."""
    return zlib.crc32(f"{salt}:{oracle.rel(test)}".encode())


def check(test: Path, cmd: list[str], strict: bool, timeout: float, args: argparse.Namespace) -> Result:
    """Run one test and judge it against its expectation."""
    tier = tier_of(test) or 0
    try:
        header = parse_header(test.read_text(encoding="utf-8"))
        expected = Expectation.decode(expectation_path(test).read_bytes())
    except HeaderError as err:
        return Result(test, tier, "ERROR", f"bad header: {err}", {})
    except FileNotFoundError:
        return Result(test, tier, "ERROR", "no expectation file; run `cargo x bless` on it", {})
    except ExpectationError as err:
        return Result(test, tier, "ERROR", f"unreadable expectation file: {err}", {})
    if expected.source != source_hash(test):
        return Result(test, tier, "ERROR", "test changed since it was blessed; run `cargo x bless` on it", {})
    env = oracle.child_env()
    replay = {}
    if args.impl == "x2":
        replay["PYTHONHASHSEED"] = str(args.hash_seed if args.hash_seed is not None else test_seed(test, "hash"))
        # Every closed recording's IR is verified before its install (release builds skip it).
        replay["X2_JIT_VERIFY"] = "1"
        if args.jit_stress:
            replay["X2_JIT_STRESS_SEED"] = str(test_seed(test, "jit-stress"))
        env.update(replay)
    argv = [*cmd, oracle.rel(test)]
    outcome = oracle.run_program(argv, env, timeout)
    # The child's environment differs from a shell's: spell out every PYTHON*/X2_* setting and what was dropped.
    unset = [f"-u {key}" for key in sorted(os.environ) if key not in env]
    pinned = [f"{key}={shlex.quote(value)}" for key, value in sorted(env.items()) if key.startswith(("PYTHON", "X2_"))]
    line = "replay: " + " ".join(["env", *unset, *pinned,
                                  *(shlex.quote(oracle.rel(Path(part)) if part == cmd[0] else part) for part in argv)])
    try:
        stats = cachestats.parse(outcome.stderr)
    except cachestats.StatsError as err:
        return Result(test, tier, "ERROR", f"--cache-stats report: {err}" + (f"\n{line}" if replay else ""), {})
    problems = []
    if outcome.timed_out:
        problems.append(f"timed out after {timeout:g}s")
    else:
        if outcome.exit != expected.exit:
            problems.append(f"exit status {outcome.exit}, expected {expected.exit}")
        if outcome.exception != expected.exception:
            problems.append(f"uncaught exception {outcome.exception or 'none'}, "
                            f"expected {expected.exception or 'none'}")
    if outcome.stdout != expected.stdout:
        problems.append(short_diff(expected.stdout, outcome.stdout))
    if problems and outcome.stderr.strip() and (outcome.exception != expected.exception or outcome.exit < 0):
        tail = [line for line in outcome.stderr.decode("utf-8", "backslashreplace").splitlines()
                if not cachestats.is_stats_line(line)][-3:]
        problems.append("stderr: " + "\n        ".join(tail))
    xfail = header.xfail if not strict else None
    if not problems:
        return Result(test, tier, "XPASS" if xfail else "pass", f"xfail reason was: {xfail}" if xfail else "", stats)
    if xfail:
        return Result(test, tier, "xfail", xfail, stats)
    if replay:
        problems.append(line)
    return Result(test, tier, "TIMEOUT" if outcome.timed_out else "FAIL", "\n".join(problems), stats)


def owned_modules() -> frozenset[str]:
    """Dotted names of the Python modules x2 owns: every ``.py`` file below ``lib/`` but the
    JavaScript library's ``lib/ts`` and ``__main__`` scripts, a package by its ``__init__``."""
    names = set()
    for path in OWNED_LIB.rglob("*.py"):
        parts = list(path.relative_to(OWNED_LIB).with_suffix("").parts)
        if parts[0] == "ts" or parts[-1] == "__main__":
            continue
        if parts[-1] == "__init__":
            parts.pop()
        names.add(".".join(parts))
    return frozenset(names)


def imports_owned(test: Path, owned: frozenset[str]) -> bool:
    """Whether the Python test ``test`` imports, by an absolute ``import`` or ``from`` statement
    anywhere in its source, an owned module, a package holding one, or a submodule of one."""
    if test.suffix != ".py":
        return False
    try:
        tree = ast.parse(test.read_bytes(), str(test))
    except (SyntaxError, ValueError):
        return False
    imported = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module and not node.level:
            imported.add(node.module)
            imported.update(f"{node.module}.{alias.name}" for alias in node.names)
    return any(name == module or module.startswith(name + ".") or name.startswith(module + ".")
               for name in imported for module in owned)


def command(args: argparse.Namespace) -> tuple[list[str], list[str]]:
    """The command prefix for the chosen implementation, and the mode flags for the summary."""
    tiers = MODES[getattr(args, "mode", "interp")]
    flags = [*tiers]
    flags += ([f"--driver={args.driver}"] if args.driver else []) + [
        flag for flag in X2_FLAGS if getattr(args, flag[2:].replace("-", "_"))]
    jit = getattr(args, "jit", None)
    if jit:
        flags.append(f"--jit={jit}")
    if getattr(args, "jit_stress", False):
        flags.append("--jit-stress")
    tier = getattr(args, "baseline", None)
    if tier:
        flags.append(f"--baseline={tier}")
    seed = getattr(args, "deopt_seed", None)
    if seed is not None:
        flags.append(f"--deopt-seed={seed}")
    flags += getattr(args, "x2_flag", None) or []
    if args.impl == "oracle":
        if flags[len(tiers):]:
            oracle.die(f"{' '.join(flags[len(tiers):])} only apply to --impl=x2")
        return [sys.executable], []
    x2 = Path(args.x2)
    if not x2.is_absolute():
        x2 = oracle.ROOT / x2
    if not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli` "
                   "(or use `cargo x corpus`, which builds it)")
    return [str(x2), *flags], flags


def deopt_seed(text: str) -> str:
    """Validate a ``--deopt-seed`` value (an unsigned 64-bit integer, decimal or ``0x`` hex), keeping its spelling."""
    try:
        value = int(text, 0)
    except ValueError:
        value = -1
    if not 0 <= value < 1 << 64:
        raise argparse.ArgumentTypeError(f"expected an unsigned 64-bit integer, got {text!r}")
    return text


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Run corpus program tests and compare with expectations.")
    parser.add_argument("targets", nargs="*", help="tiers (1-7 or t1-t7), files or directories; default all")
    parser.add_argument("--impl", choices=("x2", "oracle"), default="x2")
    parser.add_argument("--x2", default="target/release/x2", help="interpreter binary (default target/release/x2)")
    parser.add_argument("--driver", choices=("match", "threaded"))
    parser.add_argument("--mode", choices=tuple(MODES), default="interp",
                        help="execution tiers: interp (default; --jit=off --baseline=off), baseline "
                             "(--jit=off --baseline=on), jit (--jit=on --baseline=off), tiers (--jit=on "
                             "--baseline=on) or default (no tier flags: x2's defaults)")
    for flag in X2_FLAGS:
        parser.add_argument(flag, action="store_true")
    parser.add_argument("--jit", choices=("on", "off"), help="run x2 with --jit=on or --jit=off (after --mode's flags)")
    parser.add_argument("--jit-stress", action="store_true",
                        help="run x2 with --jit-stress (the JIT on, thresholds of 2, every guard taken once)")
    parser.add_argument("--baseline", choices=("off", "on", "always"),
                        help="run x2 with --baseline=off|on|always (after --mode's flags)")
    parser.add_argument("--deopt-seed", type=deopt_seed, metavar="N",
                        help="seed of --deopt-stress's guard poisoning (decimal or 0x hex), passed to x2")
    parser.add_argument("--x2-flag", action="append", metavar="FLAG",
                        help="pass FLAG to x2 unchanged (repeatable), e.g. --x2-flag=--baseline=always")
    parser.add_argument("--hash-seed", type=int, metavar="N",
                        help="PYTHONHASHSEED for every x2 run (default: one derived from each test's path)")
    parser.add_argument("--features", default="", help="only tests tagged with any of these comma-separated tags")
    parser.add_argument("--strict", action="store_true", help="ignore `# xfail:` headers (gates use this)")
    parser.add_argument("--min-tests", type=int, default=1, help="fail if fewer tests are selected (default 1)")
    parser.add_argument("--require-tiers", action="store_true",
                        help="fail if a tier named in the targets has no selected test (gates use this)")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--no-record", action="store_true", help="do not append to corpus/summaries.jsonl")
    parser.add_argument("--no-leaves-pass", action="store_true",
                        help="skip the second x2 pass, under -X x2_leaves=off, over tests that import "
                             "modules x2 owns in lib/")
    parser.add_argument("--timeout", type=float, default=None,
                        help="seconds per test (default 30, or 300 with --gc-stress, --gc-verify, --deopt-stress, --jit-stress or --thread-stress)")
    args = parser.parse_args()
    cmd, flags = command(args)
    if args.timeout is None:
        # Stress mode collects at every allocation, so run time grows with the live heap:
        # a program that imports much of the standard library needs minutes, not seconds.
        args.timeout = 300.0 if any(flag in flags for flag in SLOW_FLAGS) else 30.0
    strict = args.strict or args.impl == "oracle"
    tests = discover(args.targets)
    wanted = {tag.strip() for tag in args.features.split(",") if tag.strip()}
    if wanted:
        selected = []
        for test in tests:
            try:
                tags = set(parse_header(test.read_text(encoding="utf-8")).features)
            except HeaderError:
                tags = wanted
            if tags & wanted:
                selected.append(test)
        tests = selected
    skipped = library_skips(tests, cmd) if args.impl == "x2" else {}
    leaves_tests = []
    if args.impl == "x2" and not args.no_leaves_pass:
        owned = owned_modules()
        leaves_tests = [test for test in tests if test not in skipped and imports_owned(test, owned)]
    with ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        results = list(pool.map(
            lambda test: Result(test, tier_of(test) or 0, "skip", skipped[test], {}) if test in skipped
            else check(test, cmd, strict, args.timeout, args), tests))
        leaves_off = list(pool.map(
            lambda test: check(test, [*cmd, *LEAVES_OFF], strict, args.timeout, args), leaves_tests))
    return report(results, args, flags, leaves_off)


def library_skips(tests: list[Path], cmd: list[str]) -> dict[Path, str]:
    """The tests carrying a library feature whose library differs between x2 and the oracle, with why."""
    tagged: dict[Path, set[str]] = {}
    for test in tests:
        try:
            tags = set(parse_header(test.read_text(encoding="utf-8")).features) & LIBRARY_FEATURES.keys()
        except HeaderError:
            continue
        if tags:
            tagged[test] = tags
    reasons = {}
    for tag in set().union(*tagged.values()):
        probe = LIBRARY_FEATURES[tag]
        found = [oracle.run_program([*argv, "-c", probe], oracle.child_env(), 60.0) for argv in ([sys.executable], cmd)]
        ours, theirs = (run.stdout.decode("utf-8", "replace").strip() if run.exit == 0 else "unavailable"
                        for run in (found[1], found[0]))
        if ours != theirs:
            reasons[tag] = f"{tag}: x2's library reports {ours!r}, the oracle's {theirs!r}"
    return {test: "; ".join(reasons[tag] for tag in sorted(tags) if tag in reasons)
            for test, tags in tagged.items() if tags & reasons.keys()}


def report(results: list[Result], args: argparse.Namespace, flags: list[str],
           leaves_off: list[Result]) -> int:
    """Print failures, per-tier counts and the summary line; return the exit status.
    ``leaves_off`` holds the second pass's results, reported apart."""
    unexpected = [result for result in results if result.status in UNEXPECTED]
    leaves_unexpected = [result for result in leaves_off if result.status in UNEXPECTED]
    for result, mark in [*((result, "") for result in unexpected),
                         *((result, " [x2_leaves=off]") for result in leaves_unexpected)]:
        print(f"{result.status} {oracle.rel(result.test)}{mark}")
        if result.detail:
            print("    " + result.detail.replace("\n", "\n    "))
    for result in results:
        if result.status == "skip":
            print(f"skip {oracle.rel(result.test)} ({result.detail})")
    tiers: dict[str, dict[str, int]] = {}
    for result in results:
        counts = tiers.setdefault(f"t{result.tier}", {"passed": 0, "total": 0, "xfail": 0, "xpass": 0, "skip": 0})
        counts["total"] += 1
        counts["passed"] += result.status == "pass"
        counts["xfail"] += result.status == "xfail"
        counts["xpass"] += result.status == "XPASS"
        counts["skip"] += result.status == "skip"
    label = "oracle" if args.impl == "oracle" else " ".join(["x2", *flags])
    print(f"corpus [{label}]")
    for tier, counts in sorted(tiers.items()):
        extra = "".join(f", {counts[key]} {key}" for key in ("xfail", "xpass", "skip") if counts[key])
        print(f"  {tier.upper()}: {counts['passed']}/{counts['total']} passed{extra}")
    passed = sum(counts["passed"] for counts in tiers.values())
    print(f"  total: {passed}/{len(results)} passed, {len(unexpected)} unexpected")
    leaves_passed = sum(result.status == "pass" for result in leaves_off)
    if leaves_off:
        print(f"  -X x2_leaves=off: {leaves_passed}/{len(leaves_off)} passed, "
              f"{len(leaves_unexpected)} unexpected")
    stats: cachestats.Totals = {}
    for result in results:
        cachestats.add(stats, result.stats)
    if "--cache-stats" in flags:
        print("  cache stats over all tests:" if stats else "  cache stats: x2 printed no `cache-stats` lines")
        for line in cachestats.table(stats):
            print(f"    {line}")
    problems = []
    if len(results) < args.min_tests:
        problems.append(f"only {len(results)} tests selected, at least {args.min_tests} required")
    if args.require_tiers:
        named = {f"t{target.lstrip('tT')}" for target in args.targets if re.fullmatch(r"[tT]?[1-7]", target)}
        problems += [f"tier {tier.upper()} has no selected tests" for tier in sorted(named - tiers.keys())]
    for problem in problems:
        print(f"error: {problem}")
    summary = {
        "impl": "cpython-" + oracle.pin() if args.impl == "oracle" else "x2",
        "flags": flags,
        "mode": args.mode,
        "strict": args.strict or args.impl == "oracle",
        "features": sorted(tag for tag in args.features.split(",") if tag),
        "tiers": tiers,
        "passed": passed,
        "total": len(results),
        "unexpected": len(unexpected),
        "leaves_off": {"passed": leaves_passed, "total": len(leaves_off),
                       "unexpected": len(leaves_unexpected)},
    }
    if "--cache-stats" in flags:
        summary["cache_stats"] = cachestats.summary(stats)
    print("corpus-summary " + json.dumps(summary, separators=(",", ":"), sort_keys=True))
    if not args.no_record:
        record(summary, args)
    return 1 if unexpected or leaves_unexpected or problems else 0


def record(summary: dict, args: argparse.Namespace) -> None:
    """Append ``summary`` with its date, commit and scope to ``SUMMARIES``."""
    from datetime import UTC, datetime

    from bench import git_commit

    whole = not summary["features"] and all(re.fullmatch(r"[tT]?[1-7]", target) for target in args.targets)
    line = {**summary, "date": datetime.now(UTC).isoformat(timespec="seconds"), "commit": git_commit(),
            "whole_tiers": whole}
    with SUMMARIES.open("a", encoding="utf-8") as history:
        history.write(json.dumps(line, separators=(",", ":"), sort_keys=True) + "\n")


if __name__ == "__main__":
    sys.exit(main())
