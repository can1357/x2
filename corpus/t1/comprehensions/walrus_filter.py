# tier: 1
# features: comprehensions, walrus
# expect: stdout
print([y for x in [-2, 0, 3] if (y := x * 2) > 0])
print(y)
