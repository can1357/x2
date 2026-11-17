# tier: 1
# features: py315, comprehensions, unpacking, set
# expect: stdout
# PEP 798: a starred element in a set comprehension unions the iterables.
words = ["apple", "pear", "plum"]
letters = {*w for w in words}
print(sorted(letters))
print(len({*w for w in words}), len(set("".join(words))))
print(sorted({*range(n) for n in range(5)}))
print({*x for x in []} == set(), type({*x for x in []}).__name__)
# Duplicates across and within iterables collapse.
print(sorted({*t for t in [(1, 1, 2), (2, 3), (3, 1)]}))
# Hash/equality across numeric types: 1, 1.0 and True are one element.
mixed = {*t for t in [(1,), (1.0,), (True,), (2,)]}
print(len(mixed), sorted(mixed))
# Frozensets and dict views can be spliced.
print(sorted({*s for s in [frozenset({4, 5}), {6}.union({7}), {8: 0}.keys()]}))
# Filter clauses still apply per outer item.
print(sorted({*w.upper() for w in words if "p" in w[1:]}))
