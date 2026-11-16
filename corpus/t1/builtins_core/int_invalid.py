# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    int('1.2')
except ValueError as e:
    print(type(e).__name__)
