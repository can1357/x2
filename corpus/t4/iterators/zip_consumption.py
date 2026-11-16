# tier: 4
# features: iterators
# expect: stdout
a = iter([1, 2, 3])
b = iter([4])
print(list(zip(a, b)))
print(list(a))
