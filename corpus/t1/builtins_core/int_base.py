# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    int(2, 10)
except TypeError as e:
    print(type(e).__name__)
