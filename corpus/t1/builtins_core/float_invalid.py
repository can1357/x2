# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    float('no')
except ValueError as e:
    print(type(e).__name__)
