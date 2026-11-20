#!/usr/bin/env python3
"""Sweep one-shot GC allocation ordinals over a Python script and stop at the first failure."""

import argparse
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys


MAX_ORDINAL = (1 << 64) - 1
FIXED_ENV = {"PYTHONHASHSEED": "0", "X2_CODE_CACHE": "0"}
STATUS = re.compile(rb"gc-at ordinal=([0-9]+) allocations=([0-9]+) fired=(true|false)")


def replay(command: list[str]) -> str:
    env = [f"{key}={value}" for key, value in FIXED_ENV.items()]
    return shlex.join(["env", *env, *command]) + " </dev/null"


def run(
    command: list[str], env: dict[str, str], timeout: float, ordinal: int, *, expect_fired: bool
) -> bytes | None:
    try:
        result = subprocess.run(
            command, env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout
        )
        stderr = result.stderr
        if result.returncode == 0:
            lines = [line for line in stderr.splitlines() if line.startswith(b"gc-at ordinal=")]
            status = STATUS.fullmatch(lines[0]) if len(lines) == 1 else None
            if status is None or status[1] != str(ordinal).encode():
                reason = f"missing or invalid gc-at stats for allocation {ordinal}"
            elif (status[3] == b"true") != expect_fired:
                allocations = status[2].decode("ascii")
                if expect_fired:
                    reason = f"allocation {ordinal} not reached ({allocations} allocations)"
                else:
                    reason = f"control unexpectedly collected at allocation {ordinal}"
            else:
                return result.stdout
        else:
            reason = f"exit status {result.returncode}"
    except subprocess.TimeoutExpired as error:
        reason = f"timed out after {timeout:g} s"
        stderr = error.stderr
    except OSError as error:
        reason = str(error)
        stderr = None
    print(f"{reason}: {replay(command)}", file=sys.stderr)
    if stderr:
        print(stderr.decode(errors="backslashreplace"), end="", file=sys.stderr)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("x2", type=Path, help="path to the x2 executable")
    parser.add_argument("script", type=Path, help="script to run in a fresh interpreter each time")
    parser.add_argument("--start", type=int, default=1, help="first allocation ordinal (default: 1)")
    parser.add_argument("--stop", type=int, required=True, help="last allocation ordinal, inclusive")
    parser.add_argument(
        "--flags", default="--jit=off --baseline=off", help="x2 flags (default: %(default)s)"
    )
    parser.add_argument("--timeout", type=float, default=30, help="seconds per run (default: 30)")
    args = parser.parse_args()
    if not 1 <= args.start <= args.stop < MAX_ORDINAL:
        parser.error(f"require 1 <= start <= stop < {MAX_ORDINAL}")
    if not 0 < args.timeout < float("inf"):
        parser.error("timeout must be positive and finite")
    try:
        flags = shlex.split(args.flags)
    except ValueError as error:
        parser.error(str(error))

    env = {**os.environ, **FIXED_ENV}
    prefix = [str(args.x2.resolve()), "--gc-verify", "--gc-stats", *flags]
    script = str(args.script.resolve())
    # Disable ordinary pacing even in the reference run. This ordinal will not be reached.
    control = [*prefix, f"--gc-at={MAX_ORDINAL}", script]
    expected = run(control, env, args.timeout, MAX_ORDINAL, expect_fired=False)
    if expected is None:
        return 1
    for ordinal in range(args.start, args.stop + 1):
        command = [*prefix, f"--gc-at={ordinal}", script]
        actual = run(command, env, args.timeout, ordinal, expect_fired=True)
        if actual is None:
            return 1
        if actual != expected:
            print(f"stdout differs from the control: {replay(command)}", file=sys.stderr)
            return 1
    print(f"gc-at: {args.start}..{args.stop} passed ({args.stop - args.start + 1} exercised)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
