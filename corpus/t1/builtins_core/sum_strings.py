# tier: 1
# features: builtins_core, errors
# expect: stdout
try:
    sum(['a', 'b'])
except TypeError as e:
    print(type(e).__name__)
