# tier: 1
# features: builtins_core, zip
# expect: stdout
try:
    print(list(zip([1, 2], [3], strict=True)))
except ValueError as e:
    print(type(e).__name__)
