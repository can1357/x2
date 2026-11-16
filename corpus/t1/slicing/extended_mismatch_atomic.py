# tier: 1
# features: slicing, slice, list
# expect: stdout
a = [0, 1, 2, 3]
try:
    a[::2] = [9]
except ValueError as e:
    print(type(e).__name__, a)
try:
    a[1:1:2] = [9]
except ValueError as e:
    print(type(e).__name__, a)
