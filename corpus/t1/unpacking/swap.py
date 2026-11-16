# tier: 1
# features: unpacking, targets
# expect: stdout
a, b = [1], [2]
a, b = b, a
print(a, b)
