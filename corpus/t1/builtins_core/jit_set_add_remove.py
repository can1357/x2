# tier: 1
# features: sets, jit
# expect: stdout
# `add`, `remove` and `discard` on exact sets in hot loops: deleted slots and table
# compaction, `discard` of an absent key, and `remove` of an absent key raising `KeyError`.


def churn(n):
    columns, rising = set(), set()
    total = 0
    for i in range(n):
        c = i % 11
        u = (i * 7) % 23 - 11
        if c not in columns and u not in rising:
            columns.add(c)
            rising.add(u)
            total += len(columns) + len(rising)
        if len(columns) > 5:
            for k in sorted(columns):
                columns.discard(k)
            rising.discard(u)
            rising.discard(1000)
    return total, sorted(columns), sorted(rising)


def removal(n):
    s = set(range(8))
    caught = 0
    for i in range(n):
        k = i % 10
        try:
            s.remove(k)
        except KeyError as e:
            caught += 1
            last = e.args
        s.add(k % 8)
    return caught, last, sorted(s)


print(churn(3000))
print(removal(3000))
