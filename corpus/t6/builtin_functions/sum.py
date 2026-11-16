# tier: 6
# features: builtin_functions, builtins, sum, print, type
# expect: stdout
print(sum([], 9), sum([True, False, 2]), sum([1, 2], 3+4j))
print(sum([1e16, 1.0, -1e16]))
try:
    sum(["a"], "")
except TypeError as e:
    print(type(e).__name__)
