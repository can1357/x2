# tier: 6
# features: builtin_functions, builtins, zip, print, list, next, type
# expect: stdout
print(list(zip([1, 2], "a")), list(zip()))
z = zip([1, 2], "a", strict=True)
print(next(z))
try:
    next(z)
except ValueError as e:
    print(type(e).__name__)
