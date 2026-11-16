# tier: 1
# features: slicing, slice, list
# expect: stdout
a = list(range(7))
a[::2] = [10, 20, 30, 40]
print(a)
a[5:0:-2] = [50, 60, 70]
print(a)
