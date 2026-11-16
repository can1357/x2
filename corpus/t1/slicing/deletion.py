# tier: 1
# features: slicing, slice, list
# expect: stdout
a = list(range(8))
del a[6:0:-2]
print(a)
del a[::2]
print(a)
del a[::-1]
print(a)
