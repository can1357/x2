# A `defaultdict(int)` counter over `str` keys it already holds: equal strings, not the
# stored objects. Each `d[x] += 1` is an inline probe and store in the loop's trace, with no
# call for the step (`jit_trace_shapes.rs`).
from collections import defaultdict

items = list(map(str, range(200))) * 100
counts = defaultdict(int)
counts.update(dict.fromkeys(map(str, range(200)), 0))


def count(items, counts):
    for item in items:
        counts[item] += 1


count(items, counts)
print(len(counts), counts["0"], counts["199"], sum(counts.values()))
