# tier: 1
# features: sets, set
# expect: stdout
print({1} < {1, 2}, {1} <= {1}, {1} < {1}, {1, 2} > {2})
print({1}.isdisjoint({2}), {1}.issubset([1, 2]), {1, 2}.issuperset([2]))
print({1} == frozenset([1]), {1} == [1])
