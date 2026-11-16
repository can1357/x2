# tier: 1
# features: comprehensions, dict
# expect: stdout
print({(i, j): i + j for i in range(3) if i != 1 for j in range(i + 1) if j % 2 == 0})
