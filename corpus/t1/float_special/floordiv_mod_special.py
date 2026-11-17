# tier: 1
# features: floats, floor_division, modulo
# expect: stdout
inf, nan = float("inf"), float("nan")
for a, b in [(7.5, 2), (-7.5, 2), (7.5, -2), (1, inf), (-1, inf), (inf, 2), (0.0, -1),
             (-0.0, 1), (5, -inf), (nan, 1), (1e308, 1e-308)]:
    try:
        print(a, b, a // b, a % b, divmod(a, b))
    except (ZeroDivisionError, OverflowError) as error:
        print(a, b, type(error).__name__ + ":", error)
for a, b in [(1.0, 0.0), (1, 0.0), (0.0, 0)]:
    try:
        a // b
    except ZeroDivisionError as error:
        print("ZeroDivisionError:", error)
    try:
        a % b
    except ZeroDivisionError as error:
        print("ZeroDivisionError:", error)
