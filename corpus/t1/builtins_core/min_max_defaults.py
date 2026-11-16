# tier: 1
# features: builtins_core, min
# expect: stdout
print(min([], default=7), max([], default=None))
print(min(3, -2, 5), max(3, -2, 5))
