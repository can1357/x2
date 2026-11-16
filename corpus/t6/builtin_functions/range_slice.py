# tier: 6
# features: builtin_functions, builtins, range_slice, range, print, list, len, slice, type
# expect: stdout
r = range(10, -5, -3)
print(list(r), list(r[::-1]), r[-1], len(r), 4 in r)
print(range(0) == range(2, 2))
print(slice(None, None, -1).indices(5))
try:
    range(1, 2, 0)
except ValueError as e:
    print(type(e).__name__)
