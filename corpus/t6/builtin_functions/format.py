# tier: 6
# features: builtin_functions, builtins, format, print, type
# expect: stdout
for x, spec in [(255, "#06x"), (-12, "+06d"), (1.25, ".1f"), ("猫", "^5")]:
    print(format(x, spec))
try:
    format(1, "bad")
except ValueError as e:
    print(type(e).__name__)
