# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    enumerate([], 1.5)
except TypeError as e:
    print(type(e).__name__)
