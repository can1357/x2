# tier: 1
# features: lists, list
# expect: stdout
a = [[1], 2]
b = a
c = a.copy()
a[0].append(3)
a[1] = 4
print(a, b, c, a is b, a is c)
