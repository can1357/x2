# tier: 6
# features: builtin_functions, builtins, reversed_sorted, print, list, sorted, reversed, range
# expect: stdout
print(list(reversed("猫😀")), list(reversed(range(5))))
print(sorted([("a", 2), ("b", 1), ("c", 2)], key=lambda x: x[1], reverse=True))
