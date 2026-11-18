# tier: 4
# features: iterators, zip, jit
# expect: stdout
# `zip` over the same iterator more than once in a hot loop (pairs from one stream): tuple,
# list and range iterators, three aliases, an alias mixed with another iterator, and a loop
# whose trace was recorded with distinct iterators before aliased ones arrive.


def pairs(seq):
    it = iter(seq)
    return [k + v for k, v in zip(it, it)]


def triples(seq):
    it = iter(seq)
    return [a * 100 + b * 10 + c for a, b, c in zip(it, it, it)]


def mixed(seq):
    it = iter(seq)
    return [a - b - c for a, b, c in zip(it, range(50), it)]


def either(a, b):
    total = 0
    for x, y in zip(a, b):
        total = total * 3 + x - y
    return total


def main():
    t = tuple(range(12))
    names = ("-a", "1", "-b", "2", "-c", "3")
    out = []
    for i in range(400):
        d = {}
        it = iter(names)
        for key, value in zip(it, it):
            d[key] = value
        out.append(len(d))
        out.append(sum(pairs(t[: i % 12])))
        out.append(sum(pairs(list(range(i % 9)))))
        out.append(sum(triples(t)))
        out.append(sum(mixed(t)))
        r = iter(range(i % 10))
        out.append(sum(x * y for x, y in zip(r, r)))
        shared = iter(t)
        out.append(either(iter(t), iter(t)) if i < 300 else either(shared, shared))
    print(d)
    print(sum(out), out[-7:])


main()
