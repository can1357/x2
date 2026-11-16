# tier: 1
# features: unpacking, errors
# expect: stdout
try:
    a, (b, c) = [1, [2]]
except ValueError as e:
    print(type(e).__name__)
