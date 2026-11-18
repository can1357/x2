# tier: 4
# features: iterators, jit
# expect: stdout
# One iterator advanced by a `for` loop and by `next()` or an inner loop over the same object
# (or another name for it) in the body: every item is seen once, in order.


def skip_pairs(seq):
    it = iter(seq)
    other = it
    out = []
    for x in it:
        out.append(x * 10 + next(other, -1))
    return out


def chunks(seq):
    it = iter(seq)
    out = []
    for first in it:
        row = [first]
        for x in it:
            row.append(x)
            if len(row) == 3:
                break
        out.append(tuple(row))
    return out


def numbered(seq):
    it = iter(seq)
    return [(n, x, next(it, None)) for n, x in enumerate(it)]


def main():
    total = 0
    for i in range(500):
        data = list(range(i % 11))
        total += sum(skip_pairs(data))
        total += sum(sum(row) for row in chunks(tuple(data)))
        total += sum(n + x + (y or 0) for n, x, y in numbered(data))
    print(total)
    print(skip_pairs(range(7)), chunks(range(8)), numbered("abcde"))


main()
