# tier: 1
# features: numbers, float
# expect: stdout
print(0.0, -0.0, repr(-0.0), -0.0 == 0.0)
print(-0.0 * 2, -0.0 + -0.0, abs(-0.0))
print((-0.0).hex(), (0.0).hex())
