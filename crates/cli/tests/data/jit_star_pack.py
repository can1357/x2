# RUN: %tiers %s
# STDOUT: ok
# `*` unpacking into list displays and calls in hot loops: the lists a trace builds from
# lists and tuples it made itself are new lists of their items, never the sources, which
# stay as they were and may be changed and captured afterwards.

def g(*args):
    return args


def run():
    kept = []
    total = 0
    for i in range(500):
        head = [i, i + 1]
        joined = [*head, *(i, "t"), *head]
        assert joined == [i, i + 1, i, "t", i, i + 1], joined
        assert joined is not head
        joined.append("x")
        head.append("h")
        assert head == [i, i + 1, "h"] and len(joined) == 7
        packed = g(*[i, 2], *(3,), *head)
        assert packed == (i, 2, 3, i, i + 1, "h"), packed
        twice = [*head, *head]
        assert twice == head + head
        if i % 100 == 0:
            kept.append((joined, lambda: twice))
        total += len(joined) + len(packed)
        if i == 250:
            head = (i, "switched")
            mixed = [*head, *[i]]
            assert mixed == [i, "switched", i]
    assert total == 500 * 13, total
    assert [len(j) + len(f()) for j, f in kept] == [13] * 5
    return "ok"


print(run())
