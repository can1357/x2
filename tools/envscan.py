#!/usr/bin/env python3
"""Run bench kernels under many environment sizes and compare stdout with the oracle.

    tools/envscan.py X2 [--flags="--jit=on --baseline=off"] [--sizes 0:160:5] [--jobs N]
                     [--env KEY=VALUE ...] [KERNEL ...]

The size of the environment block shifts the stack and with it the collector's schedule, so a
missing root or barrier that one layout hides shows up at another (the Nov 18 collector bug
crashed json_encode at 4 of about 40 sizes and passed the corpus, 13,000 fuzz programs and
numpy's gate). Each run gets a clean environment plus N dummy variables, `PYTHONHASHSEED=0`
and `X2_CODE_CACHE=0`; a non-zero exit or stdout that differs from the oracle's is a failure.
Exit status 1 when any run fails. Default kernels: every `bench/*.py`.
"""

import argparse
import concurrent.futures
import hashlib
import os
import pathlib
import platform
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "corpus" / "tools"))
import oracle  # noqa: E402  (the pinned CPython of corpus/ORACLE)

ORACLE = shutil.which("python3.15") if platform.system() == "Linux" else oracle.locate()


EXTRA_ENV: dict[str, str] = {}


def environment(extra: int) -> dict[str, str]:
    env = {
        **EXTRA_ENV,
        "PATH": "/usr/bin:/bin",
        "HOME": os.environ.get("HOME", "/"),
        "PYTHONHASHSEED": "0",
        "X2_CODE_CACHE": "0",
    }
    env.update({f"D{i}": f"xxxxxxxxxxxxxxxx{i}" for i in range(extra)})
    return env


def digest(argv: list[str], extra: int, timeout: float) -> str:
    """The run's verdict: a stdout hash, or `rc=N`/`timeout` when it did not finish cleanly."""
    try:
        done = subprocess.run(
            argv, env=environment(extra), capture_output=True, timeout=timeout, check=False
        )
    except subprocess.TimeoutExpired:
        return "timeout"
    if done.returncode:
        return f"rc={done.returncode}"
    return hashlib.sha256(done.stdout).hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("x2")
    parser.add_argument("kernels", nargs="*")
    parser.add_argument("--flags", default="", help="x2 flags; default: none (both tiers on)")
    parser.add_argument("--sizes", default="0:160:5", help="START:STOP:STEP of dummy variables")
    parser.add_argument("--jobs", type=int, default=2)
    parser.add_argument("--env", action="append", default=[], metavar="KEY=VALUE", help="extra variable for x2 and the oracle (repeatable)")
    parser.add_argument("--timeout", type=float, default=120)
    args = parser.parse_args()
    EXTRA_ENV.update(pair.split("=", 1) for pair in args.env)
    start, stop, step = (int(part) for part in args.sizes.split(":"))
    sizes = range(start, stop + 1, step)
    kernels = args.kernels or sorted(path.stem for path in (ROOT / "bench").glob("*.py"))
    failed = 0
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        for kernel in kernels:
            script = str(ROOT / "bench" / f"{kernel}.py")
            want = digest([ORACLE, script], 0, args.timeout)
            runs = pool.map(
                lambda n: digest([args.x2, *args.flags.split(), script], n, args.timeout), sizes
            )
            bad = [f"{n}:{got[:10]}" for n, got in zip(sizes, runs) if got != want]
            failed += len(bad)
            print(f"{kernel:20} {len(sizes) - len(bad)}/{len(sizes)} ok" + (f"  BAD {' '.join(bad[:8])}" if bad else ""), flush=True)
    print(f"envscan: {failed} failing runs over {len(kernels)} kernels x {len(sizes)} sizes")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
