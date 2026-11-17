# tier: 1
# features: floats, ints, comparisons
# expect: stdout
big = 2**53 + 1
print(big == float(big), big > float(big), float(big) == 2**53)
print(2**1000 > float("inf"), -2**1000 < float("-inf"), 2**1000 < 1e308 * 10)
nan = float("nan")
print(nan == nan, nan != nan, 1 < nan, [nan] == [nan], nan in [nan])
print(0.0 == -0.0, 1 == 1.0 == True, hash(1) == hash(1.0) == hash(True))
print(sorted([3, 2.5, True, -0.0, 0]), max(1, 1.0), min(1.0, 1))
try:
    float(2**1100)
except OverflowError as error:
    print("OverflowError:", error)
print(2**1100 > 1e308, 10**400 // 10**399 == 10)
