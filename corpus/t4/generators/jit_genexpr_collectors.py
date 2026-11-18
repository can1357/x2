# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# tuple(), list() and str.join() over generator expressions in hot loops: lengths that
# change (none, one, many), items that escape or are dropped, a join item that is not a
# str, and more items than a recorded collection keeps.


def collect(n):
    words = ["a", "bb", "", "ccc", "dd", "e", "ff", "g", "hh", "i"]
    total = 0
    keep = []
    for i in range(n):
        xs = list(range(i % 5))
        t = tuple(x * 2 for x in xs)
        l = list(x + i for x in xs)
        j = "-".join(w for w in words[: i % 4])
        k = "".join(w for w in words[i % 3 : i % 3 + 6])
        total += len(t) + sum(l) + len(j) + len(k)
        if i % 97 == 0:
            keep.append((t, l, j, k))
    return total, keep[-2:]


def unusual(n):
    errors = 0
    sizes = 0
    for i in range(n):
        items = list(range(i % 40))
        big = list(x for x in items)
        sizes += len(big) + len(tuple(x for x in items))
        parts = ["p"] * (i % 12)
        sizes += len(",".join(p for p in parts))
        mixed = ["x", "y", i] if i % 50 == 49 else ["x", "y"]
        try:
            sizes += len("+".join(m for m in mixed))
        except TypeError as e:
            errors += 1
            last = str(e)
    return sizes, errors, last


print(collect(1500))
print(unusual(1500))
