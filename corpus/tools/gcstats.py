"""``x2 --gc-stats`` output: the heap statistics line x2 prints to stderr at exit (docs/contracts/gc.md (e)).

Format, one line::

    gc-stats minor=<int> major=<int> slices=<int> promoted=<int> peak_committed_bytes=<int> max_pause_us=<int> total_pause_us=<int> pause_histogram=<int>,<int>,...

``pause_histogram`` bucket ``i`` counts pauses of ``2**i`` to ``2**(i+1)`` µs
(bucket 0 also counts shorter ones, the last also longer ones). The line is never
part of the compared program output; uncaught-exception detection skips it.
"""

import re

PREFIX = "gc-stats "
COUNTERS = ("minor", "major", "slices", "promoted", "peak_committed_bytes", "max_pause_us", "total_pause_us")
LINE = re.compile(r"gc-stats((?: \w+=\S+)+)")


class StatsError(Exception):
    """A missing or malformed ``gc-stats`` line."""


def is_stats_line(line: str) -> bool:
    """Whether a stderr line is the ``--gc-stats`` report."""
    return line.startswith(PREFIX)


def parse(stderr: bytes) -> dict[str, int | list[int]]:
    """The one ``gc-stats`` record of a run: the counters plus ``pause_histogram`` as a list."""
    lines = [line for line in stderr.decode("utf-8", "replace").splitlines() if is_stats_line(line)]
    if len(lines) != 1:
        raise StatsError(f"expected one `gc-stats` line on stderr, found {len(lines)}")
    found = LINE.fullmatch(lines[0].rstrip())
    if found is None:
        raise StatsError(f"malformed line {lines[0]!r}")
    fields = dict(item.split("=", 1) for item in found.group(1).split())
    try:
        record: dict[str, int | list[int]] = {name: int(fields[name]) for name in COUNTERS}
        record["pause_histogram"] = [int(count) for count in fields["pause_histogram"].split(",")]
    except (KeyError, ValueError) as err:
        raise StatsError(f"line {lines[0]!r} lacks an integer field {err}") from err
    return record


def histogram(buckets: list[int]) -> str:
    """Compact text of the non-empty buckets, e.g. ``<2us:40 4-8us:3``."""
    parts = []
    for index, count in enumerate(buckets):
        if not count:
            continue
        low, high = 1 << index, 1 << (index + 1)
        if index == 0:
            label = f"<{high}us"
        elif index == len(buckets) - 1:
            label = f">={low}us"
        else:
            label = f"{low}-{high}us"
        parts.append(f"{label}:{count}")
    return " ".join(parts) or "no pauses"
