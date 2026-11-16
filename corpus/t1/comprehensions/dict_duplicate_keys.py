# tier: 1
# features: comprehensions, dict
# expect: stdout
print({x % 2: x for x in range(5)})
