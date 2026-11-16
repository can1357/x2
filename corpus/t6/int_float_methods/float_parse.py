# tier: 6
# features: int_float_methods, float
# expect: stdout
for s in [" -0.0 ", "1_2.5_0", "1e+3", "Infinity", "-INF", "NaN", "١.٥", "1__0", "0x1p0"]:
    try:
        print(float(s))
    except ValueError as e:
        print(type(e).__name__)
