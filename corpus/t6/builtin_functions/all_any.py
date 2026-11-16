# tier: 6
# features: builtin_functions, builtins, all_any, print, all, any
# expect: stdout
for values in [[], [0], [1, 0, 2], [1, 2]]:
    print(all(values), any(values))
def values():
    yield 0
    print("second")
    yield 1
print(all(values()), any(values()))
