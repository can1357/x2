# tier: 1
# features: lists, list
# expect: stdout
a = [[]] * 3
a[0].append(1)
print(a)
a[1] = []
print(a)
