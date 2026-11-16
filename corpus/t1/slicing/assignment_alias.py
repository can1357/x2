# tier: 1
# features: slicing, slice, list
# expect: stdout
a = [0, 1, 2, 3]
a[1:3] = a
print(a)
a[::-1] = a
print(a)
