# tier: 1
# features: floats, power
# expect: stdout
inf, nan = float("inf"), float("nan")
for a, b in [(0.0, -1), (-8.0, 1 / 3), (2.0, 1024), (2.0, -1080), (-1.0, inf), (1.0, nan),
             (nan, 0), (inf, -1), (-inf, 3), (-inf, 2), (0.0, 0), (-2.0, 0.5), (10, -2)]:
    try:
        print(a, b, a ** b)
    except (ZeroDivisionError, OverflowError, ValueError) as error:
        print(a, b, type(error).__name__ + ":", error)
print(pow(2, -1), pow(-2, 3, 5), pow(3, -1, 7), (-8) ** (1 / 3) == (-8.0) ** (1 / 3))
try:
    pow(2, 3.0, 5)
except TypeError as error:
    print("TypeError:", error)
try:
    pow(2, -1, 4)
except ValueError as error:
    print("ValueError:", error)
