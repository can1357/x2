# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# sorted(), set(), frozenset() and dict() over generator expressions in hot loops: keys that
# collide (1, 1.0, True), items that need Python or are refused, changing lengths.


def sorting(n):
    total = 0
    keep = []
    errors = 0
    for i in range(n):
        xs = [(i * 13 + k * 5) % 17 for k in range(i % 7)]
        s = sorted(x - 8 for x in xs)
        total += sum(s[:2]) if s else 0
        words = ["pear", "fig", "apple", "kiwi", "date"][: i % 6]
        w = sorted(word[::-1] for word in words)
        mixed = sorted(x / 2 if x % 2 else x for x in xs)
        if i % 300 == 0:
            keep.append((s, w, mixed))
        bad = ["a", 1] if i % 250 == 249 else ["a", "b"]
        try:
            total += len(sorted(b for b in bad))
        except TypeError as e:
            errors += 1
            last = str(e)
    return total, keep, errors, last


def hashing(n):
    total = 0
    keep = []
    errors = 0
    for i in range(n):
        xs = [(i + k) % 5 for k in range(i % 8)]
        s = set(x for x in xs)
        f = frozenset(x * 1.0 for x in xs)
        keys = set(k for k in [1, 1.0, True, None, "a", "a"][: i % 7])
        d = dict((x, x * x) for x in xs)
        e = dict((str(x), i) for x in range(i % 4))
        total += len(s) + len(f) + len(keys) + len(d) + sum(d.values()) + len(e)
        if i % 333 == 0:
            keep.append((sorted(s), sorted(f), len(keys), d, e))
        items = [[1], 2] if i % 300 == 299 else [1, 2]
        try:
            total += len(set(t for t in items))
        except TypeError as e:
            errors += 1
            last = str(e)
        pairs = [(1, 2), (3,)] if i % 280 == 279 else [(1, 2), (3, 4)]
        try:
            total += len(dict(p for p in pairs))
        except ValueError as e:
            errors += 1
            lastd = str(e)
    return total, keep, errors, last, lastd


print(sorting(1500))
print(hashing(1500))
