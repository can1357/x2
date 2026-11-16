# tier: 1
# features: unpacking, errors
# expect: stdout
try:
    a, b = [1, 2, 3]
except ValueError as e:
    print(type(e).__name__)
