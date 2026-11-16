# tier: 6
# features: builtin_functions, builtins, enumerate, print, list
# expect: stdout
print(list(enumerate("ab", -2)))
print(list(enumerate([], 2**100)))
print(list(enumerate([1, 2], 2**100)))
