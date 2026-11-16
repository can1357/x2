# tier: 1
# features: numbers, bigint, float
# expect: stdout
n = 2**100 + 55
print(round(n), round(n, -2), round(n, 2))
print(round(1234.5, -2), round(1.25, 1))
