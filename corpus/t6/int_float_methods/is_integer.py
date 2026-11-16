# tier: 6
# features: int_float_methods, int, float, is_integer
# expect: stdout
for x in [0, -3, 2**100, 0.0, -0.0, 1.5, 1e100, float("inf"), float("nan")]:
    print(x.is_integer())
