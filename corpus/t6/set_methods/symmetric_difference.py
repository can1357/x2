# tier: 6
# features: set_methods, set, frozenset, symmetric_difference
# expect: stdout
for cls in [set, frozenset]:
    a = cls([1, 2, 3])
    result = a.symmetric_difference([2, 3, 3])
    print(type(result).__name__, sorted(result), sorted(a))
