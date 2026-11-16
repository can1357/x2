# tier: 1
# features: tuples, tuple
# expect: stdout
print((1, 2) < (1, 3), (1,) < (1, 0), () < (0,))
print((True, 2.0) == (1, 2), (1,) == [1])
