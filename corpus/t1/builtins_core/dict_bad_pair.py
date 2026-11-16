# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    dict([(1, 2, 3)])
except ValueError as e:
    print(type(e).__name__)
