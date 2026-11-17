# tier: 1
# features: builtins, range, errors
# expect: stdout
for args in [(), (1, 2, 3, 4), (1.0,), ("a",), (0, 10, 0), (2**100,), (-5,), (10, 0, -3)]:
    try:
        r = range(*args)
        print(args, r, list(r[:5]), len(r) if abs(r.stop) < 10**6 else "big")
    except (TypeError, ValueError) as error:
        print(args, type(error).__name__ + ":", error)
r = range(0, 20, 3)
print(r.index(9), r.count(9), 9 in r, 10 in r, r[2:5], r == range(0, 19, 3))
try:
    r.index(10)
except ValueError as error:
    print("ValueError:", error)
