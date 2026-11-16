# tier: 1
# features: unpacking, targets
# expect: stdout
a = [0, 0]
i = 0
i, a[i] = 1, 8
print(i, a)
