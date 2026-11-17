# tier: 1
# features: py315, frozendict, hash
# expect: stdout
# frozendict compares equal to dicts with the same items, order ignored.
fd = frozendict(a=1, b=2)
print(fd == {"b": 2, "a": 1}, {"a": 1, "b": 2} == fd, fd != {"a": 1})
print(fd == frozendict(b=2, a=1), fd == frozendict(a=1), fd == [("a", 1), ("b", 2)])
print(frozendict() == {}, frozendict({1: 1.0}) == {1.0: 1})
# Hash ignores insertion order and equals across equal frozendicts.
print(hash(fd) == hash(frozendict(b=2, a=1)))
print(hash(frozendict({1: "x"})) == hash(frozendict({1.0: "x"})))
# The hash is the hash of the frozenset of items.
print(hash(fd) == hash(frozenset(fd.items())), hash(frozendict()) == hash(frozenset()))
# Hashing requires hashable values; equality does not.
print(frozendict(a=[1]) == frozendict(a=[1]))
for value in ([1], {2}, {"k": 3}):
    try:
        hash(frozendict(v=value)) == 0
    except TypeError as exc:
        print("TypeError", exc)
# Ordering comparisons are not defined.
for op in ("<", "<=", ">", ">="):
    try:
        eval(f"fd {op} fd")
    except TypeError as exc:
        print("TypeError", exc)
# NaN values: identity shortcut makes a frozendict equal to itself.
nan = float("nan")
n1 = frozendict(x=nan)
# Equal-by-identity NaN values only: whether two separately created NaNs are one object is
# an implementation detail (x2 floats are immediates).
print(n1 == n1, n1 == frozendict(x=nan))
print(hash(frozendict(i=2**46)) == hash(frozendict(i=2**46)))
