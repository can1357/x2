# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    iter(1)
except TypeError as e:
    print(type(e).__name__)
