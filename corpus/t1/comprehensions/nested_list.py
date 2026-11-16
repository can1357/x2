# tier: 1
# features: comprehensions, list
# expect: stdout
print([[i * 10 + j for j in range(i)] for i in range(4)])
