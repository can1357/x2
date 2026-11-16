# tier: 1
# features: slicing, slice, list, bigint
# expect: stdout
a = [0, 1, 2, 3]
n = 10**100
print(a[-n:n], a[n:-n:-1], a[::n], a[::-n])
