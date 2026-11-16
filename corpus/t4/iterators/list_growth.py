# tier: 4
# features: iterators
# expect: stdout
a = [1, 2]
x = iter(a)
print(next(x))
a.append(3)
print(list(x))
