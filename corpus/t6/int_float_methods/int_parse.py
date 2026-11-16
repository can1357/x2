# tier: 6
# features: int_float_methods, int
# expect: stdout
for s, base in [("  -1_000  ", 10), ("0xff", 0), ("0b1_0", 0), ("010", 0), ("١٢", 10), ("z", 36), ("_1", 10), ("1__0", 10)]:
    try:
        print(int(s, base))
    except ValueError as e:
        print(type(e).__name__)
