# tier: 1
# features: sets, set
# expect: stdout
a = frozenset([1, 2])
b = frozenset([2.0, True])
print(a == b, hash(a) == hash(b))
d = {a: "ok"}
print(d[b], sorted(a | {3}), type(a | {3}).__name__, type({3} | a).__name__)
