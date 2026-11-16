# tier: 6
# features: builtin_functions, builtins, divmod, print, type
# expect: stdout
for a, b in [(-7, 3), (7, -3), (-7, -3), (7.5, 2.0), (-0.0, 2.0)]:
    print(divmod(a, b))
try:
    divmod(1, 0)
except ZeroDivisionError as e:
    print(type(e).__name__)
