"""Bytes per instance of a 4-attribute class, x2 against the oracle (Gate 8).

Usage: instance_bytes.py [--x2 PATH] [--count N] [--runs R]

What is compared: the growth of the process's peak resident set size (``ru_maxrss``)
between a run that keeps ``N`` live instances of a plain class with four attributes set
in ``__init__`` and a run of the same program that keeps none, divided by ``N``. The
attributes all hold ``None`` (a shared singleton in both implementations), so only the
instance itself, its attribute storage, its allocator or collector overhead and the
list slot that keeps it alive (8 bytes in both) are counted. The best (smallest) of
``R`` runs per configuration is used.

Why this is fair: it is what the process actually pays, measured the same way for both,
including everything ``sys.getsizeof`` leaves out (CPython's GC pre-header and its
inline-values block, pymalloc rounding; x2's slot rounding and heap headroom), and the
program never touches ``__dict__``, so CPython keeps its inline values without
materialising a dict (its normal state), and x2 keeps its fixed fields. ``sys.getsizeof``
of one instance on each side is printed for reference (on x2 it is the real size; on
CPython it does not include the GC pre-header or the dict a ``__dict__`` access would
create, so it cannot be compared directly). Passes when x2's bytes per instance are at
most the oracle's.
"""

import argparse
import os
import sys
import tempfile
from pathlib import Path

import oracle
from bench import measure

PROGRAM = """\
import sys
N = int(sys.argv[1])
class P:
    def __init__(self, a, b, c, d):
        self.a = a
        self.b = b
        self.c = c
        self.d = d
keep = [None] * N
for i in range(N):
    keep[i] = P(None, None, None, None)
print(sys.getsizeof(P(None, None, None, None)))
"""


def peak(cmd: list[str], script: str, count: int, runs: int) -> tuple[int, str]:
    """Smallest peak RSS over ``runs`` runs of ``script`` keeping ``count`` instances, and its stdout."""
    best = None
    out = ""
    for _ in range(runs):
        result = measure([*cmd, script, str(count)], timeout=300.0)
        if result.exit != 0:
            oracle.die(f"{' '.join(cmd)} failed: {result.stderr.decode(errors='replace')}")
        best = result.rss if best is None else min(best, result.rss)
        out = result.stdout.decode().strip()
    assert best is not None
    return best, out


def main() -> int:
    """Command-line entry point."""
    oracle.ensure()
    parser = argparse.ArgumentParser(description="Compare bytes per 4-attribute instance with the oracle.")
    parser.add_argument("--x2", default="target/release/x2")
    parser.add_argument("--count", type=int, default=1_000_000)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    x2 = Path(args.x2) if Path(args.x2).is_absolute() else oracle.ROOT / args.x2
    if not os.access(x2, os.X_OK):
        oracle.die(f"{oracle.rel(x2)} does not exist; build it with `cargo build --release -p cli`")
    with tempfile.TemporaryDirectory() as tmp:
        script = str(Path(tmp) / "instance_bytes_program.py")
        Path(script).write_text(PROGRAM, encoding="utf-8")
        sizes = {}
        for label, cmd in (("cpython", [sys.executable]), ("x2", [str(x2)])):
            empty, _ = peak(cmd, script, 0, args.runs)
            full, getsizeof = peak(cmd, script, args.count, args.runs)
            sizes[label] = (full - empty) / args.count
            print(f"{label:8} {sizes[label]:8.1f} bytes/instance "
                  f"(peak RSS {empty / (1 << 20):.1f} -> {full / (1 << 20):.1f} MiB, sys.getsizeof {getsizeof})")
    if sizes["x2"] > sizes["cpython"]:
        print(f"error: x2 uses {sizes['x2']:.1f} bytes per instance, cpython {sizes['cpython']:.1f}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
