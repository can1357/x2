# tier: 6
# features: builtin_functions, builtins, filter_map, print, list, filter, map, range, type
# expect: stdout
print(list(filter(None, [0, 1, "", "a", [], [2]])))
print(list(filter(lambda x: x % 2, range(5))))
print(list(map(lambda x, y: x + y, [1, 2, 3], [10, 20])))
try:
    print(list(map(lambda x, y: x+y, [1], [2, 3], strict=True)))
except ValueError as e:
    print(type(e).__name__)
