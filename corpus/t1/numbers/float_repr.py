# tier: 1
# features: numbers, float
# expect: stdout
for x in (0.1, 1.0, 1e20, 1e-7, 1.2345678901234567, -0.0):
    print(repr(x), float(repr(x)) == x)
