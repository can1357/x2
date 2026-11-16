# tier: 4
# features: iterators
# expect: stdout
a = {'a': 1, 'b': 2}
x = iter(a.values())
print(next(x))
a['b'] = 9
print(list(x))
