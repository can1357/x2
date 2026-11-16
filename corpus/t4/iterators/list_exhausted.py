# tier: 4
# features: iterators
# expect: stdout
a = [1]
x = iter(a)
print(list(x))
a.append(2)
print(list(x))
