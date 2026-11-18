# tier: 1
# features: range, generators, jit
# expect: stdout
# `range(...)` iterated in inlined callees and generator bodies of a hot loop: one to three
# arguments, negative steps, empty ranges, a zero step raising, bounds near the immediate-int
# limit (the fused helper refuses big ints), a range the callee keeps.


def triangle(n):
    return sum([k for k in range(n)])


def stepped(a, b, c):
    total = 0
    for k in range(a, b, c):
        total += k
    return total


def kept(n):
    r = range(n)
    total = 0
    for k in r:
        total += len(r) + k
    return total


def counts(n, row):
    if row == n:
        yield -1
        return
    for col in range(n):
        yield row * col


def big_bounds(i):
    big = 2**46
    return sum([k - big for k in range(big - 2, big + i % 3)])


def main():
    total = errors = 0
    last = None
    for i in range(3000):
        total += triangle(i % 9)
        total += stepped(10, i % 5, -(i % 3 + 1))
        total += stepped(i % 4, i % 7, 1)
        try:
            total += stepped(0, 6, (i % 4) - 1)
        except ValueError as e:
            errors += 1
            last = str(e)
        total += kept(i % 5)
        total += sum(counts(i % 6, i % 3))
        total += big_bounds(i)
    print(total, errors, last)


main()
