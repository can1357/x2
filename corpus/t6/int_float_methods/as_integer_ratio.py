# tier: 6
# features: int_float_methods, int, float, as_integer_ratio
# expect: stdout
for x in [0, -2**100, 0.0, -0.0, 0.1, 1.5, 2**-1074]:
    print(x.as_integer_ratio())
for x in [float("inf"), float("nan")]:
    try:
        x.as_integer_ratio()
    except (OverflowError, ValueError) as e:
        print(type(e).__name__)
