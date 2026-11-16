# tier: 1
# features: comprehensions, list
# expect: stdout
print([(i, j) for i in [2, 0, 1] for j in range(i)])
