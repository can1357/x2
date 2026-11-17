# tier: 1
# features: tuples, slicing, unpacking
# expect: stdout
t = tuple(range(8))
print(t[2:6:2], t[::-3], t[100:], t[:0])
a, *b, c = t[1:6]
print(a, b, c)
first, second = t[:2]
print(first, second)
try:
    x, y = t[:3]
except ValueError as error:
    print("ValueError:", error)
try:
    x, y, z = t[:2]
except ValueError as error:
    print("ValueError:", error)
try:
    p, *q, r = ()
except ValueError as error:
    print("ValueError:", error)
