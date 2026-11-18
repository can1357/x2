# tier: 1
# features: range, jit
# expect: stdout
# `for k in range(...)` inside hot loops, where the trace makes the iterator straight from the
# ints: one to three arguments, negative and changing steps, empty ranges, a zero step that
# raises, bounds near the immediate-int limit, and a range kept in a variable (not fused).


def loops(n):
    total = 0
    errors = 0
    for i in range(n):
        for k in range(3):
            total += k * i
        for k in range(i % 4, i % 7):
            total -= k
        for k in range(10, i % 5, -(i % 3 + 1)):
            total += k
        step = (i % 4) - 1
        try:
            for k in range(0, 6, step):
                total += 1
        except ValueError as e:
            errors += 1
            last = str(e)
        r = range(i % 3)
        for k in r:
            total += len(r)
    return total, errors, last


def edges(n):
    big = 2**46
    total = 0
    for i in range(n):
        for k in range(big - 2, big + i % 3):
            total += k - big
        for k in range(-big - 1, -big + 1):
            total += 1
    return total


print(loops(3000))
print(edges(2000))
