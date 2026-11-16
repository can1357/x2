# tier: 6
# features: builtin_functions, builtins, min_max, print, min, max, type
# expect: stdout
print(min(3, -1, 2), max([], default=7))
print(min(["ab", "cd", "x"], key=len), max(["ab", "cd"], key=len))
try:
    min([])
except ValueError as e:
    print(type(e).__name__)
