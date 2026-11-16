# tier: 1
# features: slicing, slice, list
# expect: stdout
a = [0, 1, 2, 3]
a[1:3] = [8, 9, 10]
print(a)
a[3:1] = [7]
print(a)
a[-100:100] = []
print(a)
