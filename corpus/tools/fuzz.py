"""Differentially fuzz x2 with a seeded, terminating Python grammar.

Examples (also available as ``cargo x fuzz ...``)::

    python3 corpus/tools/fuzz.py --count 1000 --seed 42 --level 5 --driver threaded
    python3 corpus/tools/fuzz.py --impl=oracle --count 300 --level 6

x2 runs the interpreter alone (``--jit=off --baseline=off``) unless ``--mode``, ``--jit``,
``--jit-stress`` or ``--baseline`` say otherwise, as in ``run.py``.

Levels add to their predecessors:
  1: int/bigint/float/bool/str expressions, comparisons, variables, if/while/for.
  2: lists, tuples, dicts, slices, comprehensions, f-strings and string methods.
  3: defaults, keywords, *args/**kwargs, closures/nonlocal, recursion, lambdas.
  4: classes, inheritance/super, properties and arithmetic/comparison dunders.
  5: builtin/custom exceptions, deliberately invalid operations, except/finally.
  6: generators, yield from/return/send, generator expressions, custom iterators.

Every original program has 20–80 lines and prints intermediate results. Loops,
recursion, container sizes and expression depth are bounded. Before x2 sees a
program (including a shrink candidate), CPython must compile it and finish
successfully with identical results under hash seeds 0 and 1. Invalid programs
are discarded, not counted. The case seeds and generation order do not depend
on --jobs. A failure directory contains the source, raw outputs, expectations,
execution metadata, reproduction commands and a line-minimal reduced source.
"""

import argparse
import json
import math
import os
import random
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

import oracle
from fuzz_gen import generate
from run import X2_FLAGS, MODES, command, short_diff
from testfile import Expectation, source_hash

MAX_ATTEMPTS = 100


def same(left: oracle.Outcome, right: oracle.Outcome) -> bool:
    """Compare exactly the corpus's stdout/status/uncaught-type contract."""
    return (left.timed_out, left.stdout, left.exit, left.exception) == (
        right.timed_out, right.stdout, right.exit, right.exception)


def reference(path: Path, timeout: float) -> oracle.Outcome | None:
    """Accept only syntactically valid, successful, hash-seed-independent programs."""
    try:
        compile(path.read_bytes(), str(path), "exec")
    except (SyntaxError, ValueError):
        return None
    outcomes = [oracle.run_program([sys.executable, oracle.rel(path)], oracle.child_env(seed), timeout)
                for seed in ("0", "1")]
    first = outcomes[0]
    if first.timed_out or first.exit != 0 or first.exception is not None or not same(*outcomes):
        return None
    return first


def shrink(path: Path, cmd: list[str], timeout: float) -> tuple[oracle.Outcome, oracle.Outcome]:
    """Delete line chunks until no individual line can be removed while preserving a valid divergence."""
    lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
    granularity = 2
    while lines:
        size = math.ceil(len(lines) / granularity)
        for start in range(0, len(lines), size):
            candidate = lines[:start] + lines[start + size:]
            path.write_text("".join(candidate), encoding="utf-8")
            expected = reference(path, timeout)
            if expected is None:
                continue
            actual = oracle.run_program([*cmd, oracle.rel(path)], oracle.child_env(), timeout)
            if not same(expected, actual):
                lines = candidate
                granularity = max(2, granularity - 1)
                break
        else:
            if granularity >= len(lines):
                break
            granularity = min(len(lines), granularity * 2)
            continue
        continue
    path.write_text("".join(lines), encoding="utf-8")
    expected = reference(path, timeout)
    if expected is None:
        raise RuntimeError("a previously accepted shrink candidate became invalid")
    actual = oracle.run_program([*cmd, oracle.rel(path)], oracle.child_env(), timeout)
    if same(expected, actual):
        raise RuntimeError("the implementation divergence did not reproduce after shrinking")
    return expected, actual


def save_outcomes(path: Path, expected: oracle.Outcome, actual: oracle.Outcome) -> None:
    """Persist raw stdout/stderr and corpus-format oracle evidence beside a source."""
    path.with_suffix(".out").write_bytes(Expectation(
        source_hash(path), expected.exit, expected.exception, expected.stdout).encode())
    metadata = {}
    for label, outcome in (("oracle", expected), ("impl", actual)):
        path.with_suffix(f".{label}.stdout").write_bytes(outcome.stdout)
        path.with_suffix(f".{label}.stderr").write_bytes(outcome.stderr)
        metadata[label] = {"exit": outcome.exit, "exception": outcome.exception,
                           "timed_out": outcome.timed_out, "seconds": outcome.seconds}
    path.with_suffix(".results.json").write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")


@dataclass
class Result:
    """One requested fuzz case, including discarded generation attempts and evidence."""

    index: int
    discarded: int
    status: str
    detail: str = ""


def check(index: int, seed: int, args: argparse.Namespace, cmd: list[str], work: Path) -> Result:
    """Generate and validate one case, compare the implementation, then save and shrink failures."""
    discarded = 0
    try:
        path = work / f"case-{index}.py"
        seeds = random.Random(seed)
        for attempt in range(MAX_ATTEMPTS):
            case_seed = seed if attempt == 0 else seeds.getrandbits(64)
            path.write_text(generate(case_seed, args.level), encoding="utf-8")
            expected = reference(path, args.timeout)
            if expected is not None:
                break
            discarded += 1
        else:
            return Result(index, discarded, "ERROR", f"no valid program after {MAX_ATTEMPTS} attempts; seed={seed}")
        actual = oracle.run_program([*cmd, oracle.rel(path)], oracle.child_env(), args.timeout)
        if same(expected, actual):
            return Result(index, discarded, "pass")
        failures = oracle.ROOT / "target/fuzz/failures"
        failures.mkdir(parents=True, exist_ok=True)
        directory = Path(tempfile.mkdtemp(prefix=f"level{args.level}-seed{case_seed}-", dir=failures))
        original = directory / "original.py"
        original.write_bytes(path.read_bytes())
        save_outcomes(original, expected, actual)
        reproduction = {"seed": case_seed, "level": args.level, "index": index,
                        "master_seed": args.seed, "timeout": args.timeout,
                        "oracle": [sys.executable, oracle.rel(original)],
                        "implementation": [*cmd, oracle.rel(original)]}
        (directory / "reproduce.json").write_text(json.dumps(reproduction, indent=2) + "\n", encoding="utf-8")
        detail = [f"seed={case_seed} saved {oracle.rel(directory)}"]
        if expected.stdout != actual.stdout:
            detail.append(short_diff(expected.stdout, actual.stdout))
        if actual.timed_out:
            detail.append(f"implementation timed out after {args.timeout:g}s")
        if expected.exit != actual.exit or expected.exception != actual.exception:
            detail.append(f"exit/exception: oracle={expected.exit}/{expected.exception}, "
                          f"implementation={actual.exit}/{actual.exception}")
        reduced = directory / "reduced.py"
        reduced.write_bytes(original.read_bytes())
        # Run candidates in the work directory so failed reductions never overwrite saved evidence.
        candidate = work / f"shrink-{index}.py"
        candidate.write_bytes(original.read_bytes())
        try:
            reduced_expected, reduced_actual = shrink(candidate, cmd, args.timeout)
        except (OSError, RuntimeError) as error:
            detail.append(f"shrink error (original evidence retained): {error}")
        else:
            reduced.write_bytes(candidate.read_bytes())
            save_outcomes(reduced, reduced_expected, reduced_actual)
            detail.append(f"reduced {len(original.read_text(encoding='utf-8').splitlines())} -> "
                          f"{len(reduced.read_text(encoding='utf-8').splitlines())} lines")
        return Result(index, discarded, "FAIL", "\n".join(detail))
    except (OSError, RuntimeError) as error:
        return Result(index, discarded, "ERROR", str(error))


def positive_int(text: str) -> int:
    """Parse a strictly positive count so accidental empty fuzz runs cannot pass."""
    value = int(text)
    if value <= 0:
        raise argparse.ArgumentTypeError("must be positive")
    return value


def positive_seconds(text: str) -> float:
    """Parse a finite positive timeout for every child process."""
    value = float(text)
    if not math.isfinite(value) or value <= 0:
        raise argparse.ArgumentTypeError("must be finite and positive")
    return value


def main() -> int:
    """Run the seeded parallel fuzz campaign and emit a machine-readable summary."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--count", type=positive_int, default=100)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--level", type=int, choices=range(1, 7), default=1)
    parser.add_argument("--jobs", type=positive_int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=positive_seconds, default=5.0)
    parser.add_argument("--impl", choices=("x2", "oracle"), default="x2")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--driver", choices=("match", "threaded"))
    parser.add_argument("--mode", choices=tuple(MODES), default="interp",
                        help="execution tiers as in run.py (default interp: --jit=off --baseline=off)")
    for flag in X2_FLAGS:
        parser.add_argument(flag, action="store_true")
    parser.add_argument("--jit", choices=("on", "off"), help="run x2 with --jit=on or --jit=off (after --mode's flags)")
    parser.add_argument("--jit-stress", action="store_true", help="run x2 with --jit-stress")
    parser.add_argument("--baseline", choices=("off", "on", "always"),
                        help="run x2 with --baseline=off|on|always (after --mode's flags)")
    args = parser.parse_args()
    cmd, flags = command(args)
    rng = random.Random(args.seed)
    seeds = [rng.getrandbits(64) for _ in range(args.count)]
    work_root = oracle.ROOT / "target/fuzz/work"
    work_root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="campaign-", dir=work_root) as temporary:
        work = Path(temporary)
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            results = list(pool.map(lambda item: check(item[0], item[1], args, cmd, work), enumerate(seeds)))
    for result in results:
        if result.status != "pass":
            print(f"{result.status} case={result.index}\n    " + result.detail.replace("\n", "\n    "))
    failures = sum(result.status == "FAIL" for result in results)
    errors = sum(result.status == "ERROR" for result in results)
    discarded = sum(result.discarded for result in results)
    passed = sum(result.status == "pass" for result in results)
    print(f"fuzz level={args.level} seed={args.seed}: {passed}/{args.count} passed, "
          f"{failures} divergences, {errors} errors, {discarded} discarded")
    summary = {"impl": "cpython-" + oracle.pin() if args.impl == "oracle" else "x2",
               "flags": flags, "seed": args.seed, "level": args.level, "total": args.count,
               "valid": args.count - errors, "passed": passed, "divergences": failures,
               "errors": errors, "discarded": discarded}
    print("fuzz-summary " + json.dumps(summary, separators=(",", ":"), sort_keys=True))
    return int(bool(failures or errors))


if __name__ == "__main__":
    sys.exit(main())
