# tier: 6
# features: list_methods, list, copy
# expect: stdout
x = [[1], 2]
y = x.copy()
y[0].append(3)
y.append(4)
print(x, y, x is y, x[0] is y[0])
