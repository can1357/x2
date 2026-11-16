# tier: 1
# features: tuples, tuple
# expect: stdout
a = ([1], 2)
a[0].append(3)
print(a)
b = a * 2
b[0].append(4)
print(a, b)
