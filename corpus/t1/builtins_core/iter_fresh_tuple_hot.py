# tier: 1
# features: iterators, tuples, enumerate, loops, jit
# expect: stdout
# Loops over iterators of tuples and lists built in the same hot loop (a sunk enumerate holds
# one): side exits mid-iteration, breaks that leave a half-used iterator alive, exhausted
# iterators observed later, and items of every kind.


def unrolled(rows):
    total = 0.0
    for a, b in rows:
        for x in (a, b, a * b):
            total += x
        for k, d in enumerate([a, -b]):
            total += k * d
    return total


def leftovers(rows):
    out = []
    for a, b in rows:
        it = iter((a, b, a + b, None))
        for x in it:
            if x is None or x > 50:
                break
        out.append((x, next(it, "end"), list(it)))
    return out[:4] + out[-2:]


def exhausted(n):
    its = []
    for i in range(n):
        it = iter([i, i + 1])
        for _ in it:
            pass
        its.append(it)
    return [list(it) for it in its[:2]], next(its[-1], "done")


rows = [(i * 0.5, i % 4) for i in range(500)]
print(unrolled(rows))
rows[250] = (1, "s")
try:
    unrolled(rows)
except TypeError as e:
    print(type(e).__name__, e)
rows[250] = (True, 2 ** 70)
print(unrolled(rows))
print(leftovers([(i, i % 7) for i in range(300)]))
print(exhausted(300))
