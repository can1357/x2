# tier: 4
# features: lists, dicts, sets, jit
# expect: stdout
# Stores and loads through two names for the same list, dict or set in a hot loop (`a[i] =
# b[j]` with `a is b`, `d1[k] = d2[k] + 1` with `d1 is d2`, set add/remove/membership through
# aliases), alternating with distinct containers.


def shift(a, b, n):
    for i in range(n - 1):
        a[i] = b[i + 1]
    return a


def bump(d1, d2, keys):
    for k in keys:
        d1[k] = d2[k] + 1
    return d1


def toggle(s1, s2, n):
    hits = 0
    for i in range(n):
        if i in s2:
            s1.discard(i)
        else:
            s1.add(i)
        hits += (i in s2) + len(s1)
    return hits


def main():
    total = 0
    keys = ["x", "y", "z", "x"]
    for i in range(600):
        same = list(range(8))
        other = list(range(8))
        total += sum(shift(same, same, 8)) + sum(shift(other, list(range(10, 18)), 8))
        d = {"x": 1, "y": 2, "z": 3}
        e = {"x": 1, "y": 2, "z": 3}
        total += sum(bump(d, d, keys).values()) + sum(bump(e, dict(e), keys).values())
        s = {1, 3}
        total += toggle(s, s, 6) + toggle({1, 3}, {2}, 6)
    print(total, shift(list("abcde"), list("abcde"), 5), bump(d, d, keys), sorted(s))


main()
