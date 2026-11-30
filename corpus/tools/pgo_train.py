"""Training workload of ``cargo x pgo``: runs an x2 build over programs in every execution tier.

Usage: pgo_train.py --x2 PATH [--jobs N] [--timeout S]

An instrumented x2 (``-Cprofile-generate``) adds the branch and call counts of every process it
runs to its profile; ``cargo x pgo`` merges them and builds the optimised binary from them. It
runs, each as ``x2 [TIER FLAGS] FILE``:

- every ``bench/micro/`` snippet, Python and JavaScript, and the ``bench/`` kernels but
  ``HELD_OUT``, under each of ``run.MODES``' four tier settings: the interpreter alone, the
  baseline tier, the tracing JIT, both;
- then every corpus program test through ``run.py``, under the interpreter alone and under
  both tiers, for breadth: code that no training run reaches is optimised as cold.

The ``HELD_OUT`` kernels stay out of the profile, so ``bench.py`` on them measures the optimised
binary on programs it was not trained on. Output is discarded. A kernel or snippet that exits
non-zero or times out is listed, but its counts up to then stay in the profile and the run goes
on: a program x2 gets wrong is the corpus's and ``micro``'s concern, not the profile's. For the
same reason ``run.py``'s verdicts on the corpus show only in its summary line.
"""

import argparse
import os
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from oracle import ROOT
from run import MODES

BENCH = ROOT / "bench"
# Kernels kept out of the training set: the held-out check of a profile-optimised build.
HELD_OUT = ("chaos", "deltablue", "nqueens", "raytrace", "richards")
TIERS = ("interp", "baseline", "jit", "tiers")


def programs() -> list[Path]:
    """The micro snippets and the kernels the workload trains on."""
    snippets = sorted([*BENCH.glob("micro/*.py"), *BENCH.glob("micro/*.js")])
    kernels = sorted(path for path in [*BENCH.glob("*.py"), *BENCH.glob("*.js")]
                     if path.stem not in HELD_OUT)
    return snippets + kernels


def run_one(x2: str, tier: str, program: Path, timeout: float) -> str | None:
    """Runs ``program`` under ``tier``; a description of the failure, or None."""
    cmd = [x2, *MODES[tier], str(program)]
    try:
        done = subprocess.run(cmd, cwd=program.parent, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.PIPE, timeout=timeout)
    except subprocess.TimeoutExpired:
        return f"{program.relative_to(ROOT)} [{tier}]: timed out after {timeout:g} s"
    if done.returncode != 0:
        tail = done.stderr.decode(errors="replace").strip().splitlines()[-3:]
        return f"{program.relative_to(ROOT)} [{tier}]: exit {done.returncode}\n    " + "\n    ".join(tail)
    return None


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--x2", required=True, help="the x2 binary to train")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 4)
    parser.add_argument("--timeout", type=float, default=600, help="per program run, seconds (default 600)")
    args = parser.parse_args()
    x2 = str(Path(args.x2).resolve())

    start = time.monotonic()
    runs = [(tier, program) for program in programs() for tier in TIERS]
    with ThreadPoolExecutor(args.jobs) as pool:
        failures = [failure for failure in pool.map(lambda run: run_one(x2, *run, args.timeout), runs) if failure]
    print(f"pgo_train: {len(runs)} benchmark runs in {time.monotonic() - start:.0f} s", flush=True)
    for failure in failures:
        print(f"  FAILED {failure}", flush=True)

    for tier in ("interp", "tiers"):
        start = time.monotonic()
        done = subprocess.run([sys.executable, str(ROOT / "corpus/tools/run.py"), "--x2", x2, "--mode", tier,
                               "--no-record", "--jobs", str(args.jobs)],
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        summary = next((line for line in reversed(done.stdout.decode(errors="replace").splitlines())
                        if line.startswith("corpus-summary")), "no corpus-summary line")
        print(f"pgo_train: corpus [{tier}] in {time.monotonic() - start:.0f} s: {summary}", flush=True)


if __name__ == "__main__":
    main()
