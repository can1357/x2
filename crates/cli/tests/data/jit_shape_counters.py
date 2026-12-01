# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: counters ok

# Counter loops whose keys miss, then hit, then miss again: `defaultdict(int)` and `Counter`
# subscription and `d.get(k, 0) + 1`, int and str keys, one loop counting through a short
# inner loop over (dict, mask) pairs. Compiled code counts misses with one step and inlines
# hits once a loop's keys start hitting, so these loops stay in their traces. Values that are
# not small ints, a changed default factory and a patched `__missing__` still count as Python
# does.
from collections import Counter, defaultdict

N = 24000


def key(i):
    # Every 8000 iterations, 2000 fresh keys, then 6000 repeats of them.
    return i % 2000 + (i // 8000) * 2000


def keys():
    return [key(i) for i in range(N)]


def reference(items):
    counts = {}
    for item in items:
        if item in counts:
            counts[item] = counts[item] + 1
        else:
            counts[item] = 1
    return counts


def by_default(items):
    counts = defaultdict(int)
    for item in items:
        counts[item] += 1
    return counts


def by_counter(items):
    counts = Counter()
    for item in items:
        counts[item] += 1
    return counts


def by_get(items):
    counts = {}
    for item in items:
        counts[item] = counts.get(item, 0) + 1
    return counts


def bases():
    # A pseudo-random sequence of four letters.
    state, out = 1, []
    for _ in range(N):
        state = (state * 1103515245 + 12345) & 0x7FFFFFFF
        out.append(state >> 16 & 3)
    return out


# Masks of 8, 10 and 12 bases: keys are new at first, then repeat more and more often.
MASKS = (0xFFFF, 0xFFFFF, 0xFFFFFF)


def nested(items):
    pairs = tuple((defaultdict(int), mask) for mask in MASKS)
    bits = 0
    for item in items:
        bits = (bits * 4 + item) & 0xFFFFFFF
        for counts, mask in pairs:
            counts[bits & mask] += 1
    return [dict(counts) for counts, _ in pairs]


def nested_reference(items):
    out = [{}, {}, {}]
    bits = 0
    for item in items:
        bits = (bits * 4 + item) & 0xFFFFFFF
        for counts, mask in zip(out, MASKS):
            counts[bits & mask] = counts[bits & mask] + 1 if bits & mask in counts else 1
    return out


def odd_values(items):
    # Values a counter step must leave to Python: a big int, a float, a bool.
    counts = defaultdict(int)
    counts[0] = 2**80
    counts[1] = 0.5
    counts[2] = True
    for item in items:
        counts[item % 7] += 1
    return counts


def changed_factory(items):
    counts = defaultdict(int)
    for index, item in enumerate(items):
        if index == len(items) // 2:
            counts.default_factory = lambda: 100
        counts[item] += 1
    return counts


class Patched(Counter):
    pass


def patched_missing(items):
    counts = Patched()
    for index, item in enumerate(items):
        if index == len(items) // 2:
            Patched.__missing__ = lambda self, key: 1000
        counts[item] += 1
    return counts


def main():
    ints = keys()
    texts = ["k%d" % item for item in ints]
    for items in (ints, texts):
        expected = reference(items)
        assert dict(by_default(items)) == expected
        assert dict(by_counter(items)) == expected
        assert by_get(items) == expected
    small = bases()
    assert nested(small) == nested_reference(small)
    odd = dict(odd_values(ints))
    tally = reference([item % 7 for item in ints])
    assert odd[0] == 2**80 + tally[0] and type(odd[0]) is int
    assert odd[1] == 0.5 + tally[1] and type(odd[1]) is float
    assert odd[2] == 1 + tally[2] and type(odd[2]) is int
    assert all(odd[k] == tally[k] for k in range(3, 7))
    half = len(ints) // 2
    first = reference(ints[:half])
    grown = dict(changed_factory(ints))
    for item, count in reference(ints[half:]).items():
        assert grown[item] == first.get(item, 100) + count
    patched = dict(patched_missing(ints))
    for item, count in reference(ints[half:]).items():
        assert patched[item] == first.get(item, 1000) + count
    print("counters ok")


main()
