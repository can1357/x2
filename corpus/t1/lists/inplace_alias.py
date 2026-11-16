# tier: 1
# features: lists, list
# expect: stdout
a = [1, 2]
b = a
a += [3]
print(a, b, a is b)
a *= 2
print(a, b)
a *= 0
print(a, b)
