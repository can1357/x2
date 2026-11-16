# tier: 1
# features: int, float, arithmetic, compare
# expect: stdout
print(1 + 2.5, 3 - 0.5, 2 * 1.5, 7 / 2, 8 / 4, -7 / 2)
print(7 // 2.0, -7 // 2.0, 7 % -2.0, -7.5 % 2)
print(2 ** -1, 2.0 ** 3, (-8) ** (1 / 3) == (-8) ** (1 / 3))
print(1 == 1.0, 2**53 + 1 == float(2**53 + 1), 2**53 + 1 > float(2**53))
print(10**20 == 1e20, 10**20 < 1e20 + 1, 10**400 > 1e308)
print(0.1 + 0.2, 0.1 + 0.2 == 0.3, 1e16 + 1, 1 / 3)
print(int(2.9), int(-2.9), round(2.5), round(3.5), round(-0.5))
print(float(2**46), float(2**46 - 1) == 2**46 - 1, 2**46 + 0.5)
print(True + 1, True * 2.5, False - 1.0)
print(min(1, 1.0), max(2.0, 2), sum([1, 2.5, 3]))
print(divmod(7, 2), divmod(-7, 2.0), divmod(7.5, -2))
print(abs(-0.0), -0.0, 0.0 == -0.0, 1e300 * 1e10, -1e300 * 1e10)
print(float("nan") == float("nan"), float("inf") > 10**1000)
print(3 * 0.1, 1.1 * 3, 1e-7, 1e22, 1e16, 123456789.0 * 10)
