# tier: 1
# features: enumerate, loops, jit
# expect: stdout
# enumerate over a fresh tuple or list inside a hot loop: unrolled inner loops, side exits
# in the middle of a row, a break that leaves the iterator half used, and escaping iterators.


def advance(rows, scale):
    total = 0.0
    for a, b in rows:
        for k, d in enumerate((a, b, a - b)):
            total += k * d * scale
    return total


def first_negative(rows):
    found = []
    for row in rows:
        it = enumerate([row[0], -row[1], row[0] + 1])
        for k, d in it:
            if d < 0:
                break
        found.append((k, d, next(it, None)))
    return found


def keep(rows):
    kept = []
    for a, b in rows:
        kept.append(enumerate((a, b)))
    return [list(e) for e in kept[:3]] + [next(kept[-1])]


def zipped(rows):
    total = 0.0
    for a, b in rows:
        for x, y in zip((a, b, 1), [b, a]):
            total += x * y
    return total, list(zip(*rows[:2]))


rows = [(i * 0.5, i) for i in range(400)]
print(zipped(rows))
print(advance(rows, 2.0))
rows[300] = ("x", 1)
try:
    advance(rows, 2.0)
except TypeError as e:
    print(type(e).__name__, e)
rows[300] = (True, 2 ** 80)
print(advance(rows, 1.5))
print(first_negative([(i, i % 3) for i in range(300)])[:6])
print(keep(rows))
