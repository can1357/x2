# tier: 1
# features: tuples, tuple
# expect: stdout
a = (0, True, 1.0, 2, 1)
print(a.count(1), a.index(1), a.index(1, 2), a.index(1, -1))
