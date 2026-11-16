# tier: 4
# features: iterators
# expect: stdout
a = [1, 2, 3, 4]
x = iter(a)
print(next(x))
del a[0]
print(list(x))
