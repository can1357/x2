# tier: 1
# features: sets, jit
# expect: stdout
# `in` and `not in` on exact sets and frozensets in hot loops: int, bool, float and str keys,
# a key whose equality runs Python, and a set subclass with its own `__contains__`.


class Key:
    calls = 0

    def __init__(self, n):
        self.n = n

    def __hash__(self):
        return self.n

    def __eq__(self, other):
        Key.calls += 1
        return isinstance(other, Key) and other.n == self.n


class Odd(set):
    def __contains__(self, item):
        return item % 2 == 1


def membership(n):
    s = {0, 3, 5, 9, 12, -1, -2}
    f = frozenset({1.0, 2, "x", True})
    hits = 0
    for i in range(n):
        j = i % 16 - 2
        if j in s:
            hits += 1
        if j not in f:
            hits += 2
        if (j == 1) in f:
            hits += 4
        if "x" in f and "y" not in f:
            hits += 8
    return hits


def strange(n):
    s = {Key(1), Key(2), 3}
    odd = Odd({2, 4})
    found = 0
    for i in range(n):
        if i == n - 5:
            s.add(Key(i % 3))
        if (i % 4) in s:
            found += 1
        if i in odd:
            found += 10
    return found, Key.calls > 0


print(membership(3000))
print(strange(3000))
