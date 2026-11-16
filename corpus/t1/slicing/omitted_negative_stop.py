# tier: 1
# features: slicing, slice, list
# expect: stdout
a = [0, 1, 2, 3]
print(a[::-1], a[:-1:-1], a[-1::-1], a[-1:-1:-1])
print(a[3:None:-1], a[3:-5:-1])
