# tier: 1
# features: numbers, float
# expect: stdout
p = float("inf")
print(p, -p, p + 1, 1 / p, 1 / -p)
print(p * 0, p - p, p == float("Infinity"))
