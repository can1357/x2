# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    min([])
except ValueError as e:
    print(type(e).__name__)
