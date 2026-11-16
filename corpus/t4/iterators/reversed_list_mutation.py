# tier: 4
# features: iterators
# expect: stdout
a = [1, 2, 3]
x = reversed(a)
print(next(x))
a[1] = 8
a.append(4)
print(list(x))
