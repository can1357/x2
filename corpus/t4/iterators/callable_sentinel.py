# tier: 4
# features: iterators
# expect: stdout
values = iter([1, 2, 0, 3])
x = iter(lambda: next(values), 0)
print(list(x), list(x))
print(next(values))
