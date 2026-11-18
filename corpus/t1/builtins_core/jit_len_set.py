# tier: 1
# features: set, jit
# expect: stdout
# `len()` of exact sets and frozensets in hot loops while the set grows and shrinks, an empty
# set, and a set subclass whose `__len__` is Python (its own result, not the count).


class Counted(set):
    def __len__(self):
        return 100 + super().__len__()


def main():
    s = set()
    f = frozenset(range(5))
    c = Counted({1, 2})
    total = 0
    for i in range(4000):
        if i % 3:
            s.add(i % 50)
        else:
            s.discard((i * 7) % 50)
        total += len(s) * 3 + len(f)
        if i % 500 == 0:
            s.clear()
        total += len(set()) + len(c)
    holders = [set(), {1}, frozenset({1, 2}), Counted(), {1, 2, 3}]
    for i in range(3000):
        total += len(holders[i % 5])
    print(total, len(s))


main()
