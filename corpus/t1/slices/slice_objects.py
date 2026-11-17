# tier: 1
# features: slicing, slice
# expect: stdout
s = slice(1, 10, 2)
print(s, s.start, s.stop, s.step, s == slice(1, 10, 2), s.indices(5))
print(slice(5), slice(None), slice("a", "b"))
try:
    slice()
except TypeError as error:
    print("TypeError:", error)
try:
    s.indices(-1)
except ValueError as error:
    print("ValueError:", error)
try:
    s.start = 3
except AttributeError as error:
    print("AttributeError:", error)
print([1, 2, 3][slice(None, None, -1)], "abc"[slice(1, None)])
print(slice(1, 2) < slice(1, 3), sorted([slice(2), slice(1)], key=lambda x: x.stop))
