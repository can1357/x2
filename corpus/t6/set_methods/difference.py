# tier: 6
# features: set_methods, set, frozenset, difference
# expect: stdout
for cls in [set, frozenset]:
    a = cls([1, 2, 3])
    result = a.difference([2, 3, 3], frozenset([3, 4]))
    print(type(result).__name__, sorted(result), sorted(a))
