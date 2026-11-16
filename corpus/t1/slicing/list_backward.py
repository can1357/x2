# tier: 1
# features: slicing, slice, list
# expect: stdout
a = list(range(7))
for start in (-6, 1):
    for stop in (-1, 6):
        print(start, stop, a[start:stop:-2])
print(a[::-2], a[100:-100:-2], a[-100:100:-2])
