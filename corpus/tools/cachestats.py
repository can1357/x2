"""``x2 --cache-stats`` output: parse the per-site-kind lines x2 prints to stderr at exit, and sum them.

Format (docs/contracts/caches.md §5), one line per site kind, then one per opcode the interpreter
executed, each starting with ``cache-stats ``::

    cache-stats kind=<attr|global|call|item|iter|js-binop> specialised=<int> failed=<int> hits=<int> misses=<int> despecialised=<int> disabled=<int> hit_rate=<float|nan>
    cache-stats op=<NAME> executions=<int>

``hit_rate`` is informational; totals recompute it from ``hits`` and ``misses``. Opcode lines are
checked, not summed.
These lines are never part of the compared program output: stdout is untouched
and the uncaught-exception detection skips them.
"""

import re

PREFIX = "cache-stats "
COUNTERS = ("specialised", "failed", "hits", "misses", "despecialised", "disabled")
KINDS = ("attr", "global", "call", "item", "iter", "js-binop")
LINE = re.compile(r"cache-stats kind=([\w-]+)((?: \w+=\S+)*)")
OP_LINE = re.compile(r"cache-stats op=\w+ executions=\d+")

Totals = dict[str, dict[str, int]]


class StatsError(Exception):
    """A malformed ``cache-stats`` line."""


def is_stats_line(line: str) -> bool:
    """Whether a stderr line belongs to the ``--cache-stats`` report."""
    return line.startswith(PREFIX)


def parse(stderr: bytes) -> Totals:
    """Counters per site kind from one run's stderr; raises StatsError on a malformed stats line."""
    totals: Totals = {}
    for line in stderr.decode("utf-8", "replace").splitlines():
        if not is_stats_line(line) or OP_LINE.fullmatch(line.rstrip()):
            continue
        found = LINE.fullmatch(line.rstrip())
        if found is None:
            raise StatsError(f"malformed line {line!r}")
        fields = dict(item.split("=", 1) for item in found.group(2).split())
        try:
            counters = {name: int(fields[name]) for name in COUNTERS}
        except (KeyError, ValueError) as err:
            raise StatsError(f"line {line!r} lacks an integer {err}") from err
        add(totals, {found.group(1): counters})
    return totals


def add(into: Totals, more: Totals) -> None:
    """Add the counters of ``more`` to ``into``."""
    for kind, counters in more.items():
        slot = into.setdefault(kind, dict.fromkeys(COUNTERS, 0))
        for name, value in counters.items():
            slot[name] += value


def hit_rate(counters: dict[str, int]) -> float | None:
    """``hits / (hits + misses)``, or None when the kind never executed a quickened opcode."""
    lookups = counters["hits"] + counters["misses"]
    return counters["hits"] / lookups if lookups else None


def table(totals: Totals) -> list[str]:
    """Readable lines, one per site kind, in contract order."""
    kinds = [kind for kind in KINDS if kind in totals] + sorted(set(totals) - set(KINDS))
    lines = []
    for kind in kinds:
        counters = totals[kind]
        rate = hit_rate(counters)
        shown = "-" if rate is None else f"{rate * 100:.2f}%"
        lines.append(f"{kind:8} hit rate {shown:>8}  " + " ".join(f"{name}={counters[name]}" for name in COUNTERS))
    return lines


def summary(totals: Totals) -> dict[str, dict[str, float | int | None]]:
    """JSON-ready totals with the recomputed hit rate."""
    return {kind: {**counters, "hit_rate": hit_rate(counters)} for kind, counters in sorted(totals.items())}
